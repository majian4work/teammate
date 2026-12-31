//! Per-runner loopback HTTP/1.1 endpoint (`POST /hook`, `/mcp`) and L2 Agent Bridge.
//!
//! Design invariants (Epoch 1 §4):
//! - Bound strictly to `127.0.0.1:0` with a runner-generated per-runner bearer token that
//!   lives for the entire lifetime of the runner (>= agent lifetime).
//! - 100% content-agnostic: never parses MCP JSON payloads or vendor hook schemas.
//! - Transparently forwards `/mcp` HTTP requests/responses (including streaming bodies and SSE)
//!   over L2 frames tagged with `stream_id`, preserving headers (`Mcp-Session-Id`,
//!   `Mcp-Protocol-Version`, etc.).
//! - During `tmated` restarts:
//!   - `/hook` events enqueue into a bounded FIFO queue (evicting oldest when full) and
//!     immediately return `200 {}` so agents are never blocked; `tmated` drains them on re-attach.
//!   - `/mcp` requests wait up to `mcp_wait_timeout` (~30 s) for `tmated` to re-attach,
//!     returning HTTP 503 with a clean JSON-RPC error on timeout.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tmate_domain::new_id;
use tmate_protocol::{AgentBridgeDaemonFrame, AgentBridgeRunnerFrame, read_frame, write_frame};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot, watch};

pub const DEFAULT_HOOK_QUEUE_CAPACITY: usize = 256;
pub const DEFAULT_MCP_WAIT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_HOOK_SYNC_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;
const HTTP_BODY_CHUNK_SIZE: usize = 32 * 1024;

#[derive(Debug, Clone)]
pub struct AgentBridgeConfig {
    pub hook_queue_capacity: usize,
    pub mcp_wait_timeout: Duration,
    pub hook_sync_timeout: Duration,
}

impl Default for AgentBridgeConfig {
    fn default() -> Self {
        Self {
            hook_queue_capacity: DEFAULT_HOOK_QUEUE_CAPACITY,
            mcp_wait_timeout: DEFAULT_MCP_WAIT_TIMEOUT,
            hook_sync_timeout: DEFAULT_HOOK_SYNC_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
struct QueuedHook {
    seq: u64,
    query: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    queued_at_ms: i64,
}

#[derive(Debug)]
struct HookResponseData {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct ActiveDaemonBridge {
    id: u64,
    tx: mpsc::UnboundedSender<AgentBridgeRunnerFrame>,
}

struct BridgeState {
    daemon: Option<ActiveDaemonBridge>,
    hook_queue: VecDeque<QueuedHook>,
    dropped_hooks: u64,
    mcp_streams: HashMap<u64, mpsc::UnboundedSender<AgentBridgeDaemonFrame>>,
    hook_waiters: HashMap<u64, oneshot::Sender<HookResponseData>>,
}

/// Loopback HTTP server + L2 forwarding state owned by a single `tmate-runner`.
pub struct RunnerAgentBridge {
    addr: SocketAddr,
    token: String,
    config: AgentBridgeConfig,
    next_bridge_id: AtomicU64,
    next_stream_id: AtomicU64,
    next_hook_seq: AtomicU64,
    state: Mutex<BridgeState>,
    daemon_attached: Notify,
    shutdown_tx: watch::Sender<bool>,
}

impl RunnerAgentBridge {
    /// Bind `127.0.0.1:0`, generate a per-runner bearer token, and spawn the HTTP accept loop.
    pub fn start(config: AgentBridgeConfig) -> std::io::Result<Arc<Self>> {
        let std_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        std_listener.set_nonblocking(true)?;
        let addr = std_listener.local_addr()?;
        let token = format!("{}-{}", new_id("rtok"), new_id("k"));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let bridge = Arc::new(Self {
            addr,
            token,
            config: AgentBridgeConfig {
                hook_queue_capacity: config.hook_queue_capacity.max(1),
                mcp_wait_timeout: config.mcp_wait_timeout,
                hook_sync_timeout: config.hook_sync_timeout,
            },
            next_bridge_id: AtomicU64::new(1),
            next_stream_id: AtomicU64::new(1),
            next_hook_seq: AtomicU64::new(1),
            state: Mutex::new(BridgeState {
                daemon: None,
                hook_queue: VecDeque::new(),
                dropped_hooks: 0,
                mcp_streams: HashMap::new(),
                hook_waiters: HashMap::new(),
            }),
            daemon_attached: Notify::new(),
            shutdown_tx,
        });

        let listener = TcpListener::from_std(std_listener)?;
        let server_bridge = Arc::clone(&bridge);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _peer)) => {
                                let b = Arc::clone(&server_bridge);
                                tokio::spawn(async move {
                                    let _ = b.handle_http_connection(stream).await;
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });

        Ok(bridge)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn hook_url(&self) -> String {
        format!("http://{}/hook", self.addr)
    }

    pub fn mcp_url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn queued_hook_count(&self) -> usize {
        self.state
            .lock()
            .expect("agent bridge state lock")
            .hook_queue
            .len()
    }

    pub fn dropped_hook_count(&self) -> u64 {
        self.state
            .lock()
            .expect("agent bridge state lock")
            .dropped_hooks
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    /// Install `tx` as the active daemon bridge and enqueue the queued-hook replay (FIFO; tmated
    /// replies with `HookAck`) under the same lock, so a live hook arriving right after the bridge
    /// is installed can never overtake older replayed hooks.
    fn install_daemon_bridge(&self, id: u64, tx: mpsc::UnboundedSender<AgentBridgeRunnerFrame>) {
        let mut st = self.state.lock().expect("agent bridge state lock");
        for hook in st.hook_queue.iter() {
            let _ = tx.send(AgentBridgeRunnerFrame::HookEvent {
                seq: hook.seq,
                query: hook.query.clone(),
                headers: hook.headers.clone(),
                body: hook.body.clone(),
                queued_at_ms: hook.queued_at_ms,
                expects_response: false,
            });
        }
        st.daemon = Some(ActiveDaemonBridge { id, tx });
    }

    /// Attach a `tmated` L2 IPC stream to serve transparent MCP forwarding and drain queued hooks.
    pub async fn serve_bridge_stream<S>(&self, stream: S)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let bridge_id = self.next_bridge_id.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::unbounded_channel::<AgentBridgeRunnerFrame>();

        self.install_daemon_bridge(bridge_id, tx.clone());

        // Wake any MCP requests waiting for `tmated` to re-attach.
        self.daemon_attached.notify_waiters();

        let (mut reader, mut writer) = tokio::io::split(stream);

        let write_loop = async {
            while let Some(frame) = rx.recv().await {
                if write_frame(&mut writer, &frame).await.is_err() {
                    break;
                }
            }
        };

        let read_loop = async {
            while let Ok(frame) = read_frame::<_, AgentBridgeDaemonFrame>(&mut reader).await {
                self.dispatch_daemon_frame(frame);
            }
        };

        tokio::select! {
            _ = write_loop => {}
            _ = read_loop => {}
        }

        // Clean up active bridge if we are still the current generation.
        let mut st = self.state.lock().expect("agent bridge state lock");
        if st.daemon.as_ref().is_some_and(|d| d.id == bridge_id) {
            st.daemon = None;
            // Drop in-flight stream senders so already-delivered MCP handlers fail with
            // unknown-outcome error (-32000 / 503) instead of replaying non-idempotent calls.
            st.mcp_streams.clear();
            // Drop sync hook waiters so HTTP callers immediately fail open with `{}`.
            st.hook_waiters.clear();
        }
    }

    fn dispatch_daemon_frame(&self, frame: AgentBridgeDaemonFrame) {
        let mut st = self.state.lock().expect("agent bridge state lock");
        match frame {
            AgentBridgeDaemonFrame::HttpResponseHead { stream_id, .. }
            | AgentBridgeDaemonFrame::HttpResponseBody { stream_id, .. }
            | AgentBridgeDaemonFrame::HttpResponseError { stream_id, .. } => {
                let done = matches!(
                    &frame,
                    AgentBridgeDaemonFrame::HttpResponseHead {
                        end_of_stream: true,
                        ..
                    } | AgentBridgeDaemonFrame::HttpResponseBody {
                        end_of_stream: true,
                        ..
                    } | AgentBridgeDaemonFrame::HttpResponseError { .. }
                );
                if let Some(tx) = st.mcp_streams.get(&stream_id) {
                    let _ = tx.send(frame);
                }
                if done {
                    st.mcp_streams.remove(&stream_id);
                }
            }
            AgentBridgeDaemonFrame::HookResponse {
                seq,
                status,
                headers,
                body,
            } => {
                st.hook_queue.retain(|h| h.seq != seq);
                if let Some(waiter) = st.hook_waiters.remove(&seq) {
                    let _ = waiter.send(HookResponseData {
                        status,
                        headers,
                        body,
                    });
                }
            }
            AgentBridgeDaemonFrame::HookAck { seq } => {
                st.hook_queue.retain(|h| h.seq != seq);
            }
            AgentBridgeDaemonFrame::Unknown => {}
        }
    }

    async fn handle_http_connection(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let Some(req) = read_http_request(&mut stream).await? else {
            return Ok(());
        };

        // Strict per-runner bearer token verification on every request.
        let expected_auth = format!("Bearer {}", self.token);
        let auth_ok = req
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v.trim() == expected_auth);
        if !auth_ok {
            return write_http_response(
                &mut stream,
                401,
                "Unauthorized",
                &[("Content-Type", "application/json")],
                br#"{"error":"invalid or missing bearer token"}"#,
            )
            .await;
        }

        let (path, query) = match req.target.split_once('?') {
            Some((p, q)) => (p.to_string(), Some(q.to_string())),
            None => (req.target.clone(), None),
        };

        // Strip Authorization (already verified) and any forgeable X-Tmate-Pane-Id header.
        let forward_headers: Vec<(String, String)> = req
            .headers
            .into_iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("authorization")
                    && !k.eq_ignore_ascii_case("x-tmate-pane-id")
            })
            .collect();

        if path == "/hook" {
            if !req.method.eq_ignore_ascii_case("POST") {
                return write_http_response(
                    &mut stream,
                    405,
                    "Method Not Allowed",
                    &[("Content-Type", "application/json")],
                    br#"{"error":"only POST is supported on /hook"}"#,
                )
                .await;
            }
            return self
                .handle_hook_http(&mut stream, query, forward_headers, req.body)
                .await;
        }

        if path == "/mcp" || path.starts_with("/mcp/") {
            return self
                .handle_mcp_http(
                    &mut stream,
                    req.method,
                    path,
                    query,
                    forward_headers,
                    req.body,
                )
                .await;
        }

        write_http_response(
            &mut stream,
            404,
            "Not Found",
            &[("Content-Type", "application/json")],
            br#"{"error":"unknown path"}"#,
        )
        .await
    }

    async fn handle_hook_http(
        &self,
        stream: &mut TcpStream,
        query: Option<String>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> std::io::Result<()> {
        let seq = self.next_hook_seq.fetch_add(1, Ordering::Relaxed);
        let queued_at_ms = chrono::Utc::now().timestamp_millis();

        let sync_rx = {
            let mut st = self.state.lock().expect("agent bridge state lock");
            while st.hook_queue.len() >= self.config.hook_queue_capacity {
                st.hook_queue.pop_front();
                st.dropped_hooks = st.dropped_hooks.saturating_add(1);
            }
            st.hook_queue.push_back(QueuedHook {
                seq,
                query: query.clone(),
                headers: headers.clone(),
                body: body.clone(),
                queued_at_ms,
            });

            if let Some(daemon_tx) = st.daemon.as_ref().map(|d| d.tx.clone()) {
                let (resp_tx, resp_rx) = oneshot::channel();
                st.hook_waiters.insert(seq, resp_tx);
                if daemon_tx
                    .send(AgentBridgeRunnerFrame::HookEvent {
                        seq,
                        query,
                        headers,
                        body,
                        queued_at_ms,
                        expects_response: true,
                    })
                    .is_ok()
                {
                    Some(resp_rx)
                } else {
                    st.hook_waiters.remove(&seq);
                    None
                }
            } else {
                None
            }
        };

        let awaited = sync_rx.is_some();
        let mut peer = None;
        if let Some(rx) = sync_rx {
            let wait = tokio::time::timeout(self.config.hook_sync_timeout, rx);
            tokio::pin!(wait);
            let resp = loop {
                tokio::select! {
                    r = &mut wait => break r.ok().and_then(Result::ok),
                    hangup = watch_agent_peer(stream), if peer.is_none() => {
                        peer = Some(hangup);
                        if hangup == PeerHangup::Abandoned {
                            break None;
                        }
                    }
                }
            };
            if peer.is_none() && resp.is_some() {
                peer = poll_agent_peer(stream);
            }
            if peer == Some(PeerHangup::Abandoned) {
                // The agent is gone: release the reports now instead of after the timeout.
                self.state
                    .lock()
                    .expect("agent bridge state lock")
                    .hook_waiters
                    .remove(&seq);
                self.report_delivery(AgentBridgeRunnerFrame::HookDelivery {
                    seq,
                    delivered: false,
                });
                return Ok(());
            }
            if let Some(resp) = resp {
                let header_refs: Vec<(&str, &str)> = resp
                    .headers
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let result = write_http_response(
                    stream,
                    resp.status,
                    http_reason(resp.status),
                    &header_refs,
                    &resp.body,
                )
                .await;
                // A half-closed peer may still read the reply, but it may also have left:
                // keep the reports unread (a repeat beats a loss).
                self.report_delivery(AgentBridgeRunnerFrame::HookDelivery {
                    seq,
                    delivered: result.is_ok() && peer.is_none(),
                });
                return result;
            }
        }

        // Daemon is offline, restarting, or timed out: hook stays safely in bounded queue
        // and agent receives immediate `{}` so it is never blocked.
        {
            let mut st = self.state.lock().expect("agent bridge state lock");
            st.hook_waiters.remove(&seq);
        }
        if awaited {
            // A late `HookResponse` is discarded; tell tmated nothing it computed arrived.
            self.report_delivery(AgentBridgeRunnerFrame::HookDelivery {
                seq,
                delivered: false,
            });
        }
        write_http_response(
            stream,
            200,
            "OK",
            &[("Content-Type", "application/json")],
            b"{}",
        )
        .await
    }

    async fn handle_mcp_http(
        &self,
        stream: &mut TcpStream,
        method: String,
        path: String,
        query: Option<String>,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> std::io::Result<()> {
        let deadline = Instant::now() + self.config.mcp_wait_timeout;

        loop {
            // 1. Wait until a daemon L2 bridge is attached (or deadline expires).
            let (stream_id, daemon_tx, mut resp_rx) = loop {
                let notified = self.daemon_attached.notified();
                {
                    let mut st = self.state.lock().expect("agent bridge state lock");
                    if let Some(daemon_tx) = st.daemon.as_ref().map(|d| d.tx.clone()) {
                        let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
                        let (tx, rx) = mpsc::unbounded_channel();
                        st.mcp_streams.insert(stream_id, tx);
                        break (stream_id, daemon_tx, rx);
                    }
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return write_mcp_timeout_error(stream).await;
                }
                let _ = tokio::time::timeout(remaining, notified).await;
            };

            // 2. Send transparent HTTP head + chunked body frames to tmated over L2.
            let body_empty = body.is_empty();
            let send_ok = daemon_tx
                .send(AgentBridgeRunnerFrame::HttpRequestHead {
                    stream_id,
                    method: method.clone(),
                    path: path.clone(),
                    query: query.clone(),
                    headers: headers.clone(),
                    end_of_stream: body_empty,
                })
                .is_ok();
            if !send_ok {
                self.remove_mcp_stream(stream_id);
                if Instant::now() >= deadline {
                    return write_mcp_timeout_error(stream).await;
                }
                continue;
            }

            if !body_empty {
                let total = body.len();
                let mut offset = 0;
                let mut body_ok = true;
                while offset < total {
                    let end = (offset + HTTP_BODY_CHUNK_SIZE).min(total);
                    let is_last = end == total;
                    if daemon_tx
                        .send(AgentBridgeRunnerFrame::HttpRequestBody {
                            stream_id,
                            chunk: body[offset..end].to_vec(),
                            end_of_stream: is_last,
                        })
                        .is_err()
                    {
                        body_ok = false;
                        break;
                    }
                    offset = end;
                }
                if !body_ok {
                    // Request head was already delivered to the bridge; do NOT replay
                    // non-idempotent tool calls to a subsequent daemon instance.
                    self.remove_mcp_stream(stream_id);
                    return write_mcp_restart_unknown_outcome(stream, &body).await;
                }
            }

            // 3. Wait for response head (within remaining timeout budget) while watching the
            //    agent side: a reset cancels the call at once so tmated stops waiting.
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut peer = None;
            let first = {
                let wait = tokio::time::timeout(remaining, resp_rx.recv());
                tokio::pin!(wait);
                loop {
                    tokio::select! {
                        r = &mut wait => break Some(r),
                        hangup = watch_agent_peer(stream), if peer.is_none() => {
                            peer = Some(hangup);
                            if hangup == PeerHangup::Abandoned {
                                break None;
                            }
                        }
                    }
                }
            };
            if peer.is_none() && matches!(first, Some(Ok(Some(_)))) {
                peer = poll_agent_peer(stream);
            }
            let Some(first) = first.filter(|_| peer != Some(PeerHangup::Abandoned)) else {
                // Nobody can read the reply: tmated stops waiting and releases its reports.
                let _ = daemon_tx.send(AgentBridgeRunnerFrame::HttpRequestCancel { stream_id });
                self.remove_mcp_stream(stream_id);
                return Ok(());
            };
            let first_frame = match first {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    // Daemon disconnected after the request was already delivered to the bridge.
                    // Never replay to the next daemon (may execute non-idempotent tools twice).
                    self.remove_mcp_stream(stream_id);
                    return write_mcp_restart_unknown_outcome(stream, &body).await;
                }
                Err(_) => {
                    let _ = daemon_tx.send(AgentBridgeRunnerFrame::HttpRequestCancel { stream_id });
                    self.remove_mcp_stream(stream_id);
                    return write_mcp_timeout_error(stream).await;
                }
            };

            match first_frame {
                AgentBridgeDaemonFrame::HttpResponseError {
                    status, message, ..
                } => {
                    let payload = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": serde_json::Value::Null,
                        "error": { "code": -32000, "message": message }
                    });
                    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
                    return write_http_response(
                        stream,
                        status,
                        http_reason(status),
                        &[("Content-Type", "application/json")],
                        &bytes,
                    )
                    .await;
                }
                AgentBridgeDaemonFrame::HttpResponseHead {
                    status,
                    reason,
                    headers: resp_headers,
                    end_of_stream,
                    ..
                } => {
                    let result = write_forwarded_response(
                        stream,
                        status,
                        &reason,
                        &resp_headers,
                        end_of_stream,
                        &mut resp_rx,
                    )
                    .await;
                    // Written to the socket is not "read by the agent"; after a half-close it is
                    // not even reachable, so such reports stay unread.
                    let _ = daemon_tx.send(AgentBridgeRunnerFrame::HttpDelivery {
                        stream_id,
                        delivered: result.is_ok() && peer.is_none(),
                    });
                    return result;
                }
                _ => {
                    return write_mcp_timeout_error(stream).await;
                }
            }
        }
    }

    /// Report a delivery outcome to the attached daemon, if any.
    fn report_delivery(&self, frame: AgentBridgeRunnerFrame) {
        let st = self.state.lock().expect("agent bridge state lock");
        if let Some(d) = st.daemon.as_ref() {
            let _ = d.tx.send(frame);
        }
    }

    fn remove_mcp_stream(&self, stream_id: u64) {
        let mut st = self.state.lock().expect("agent bridge state lock");
        st.mcp_streams.remove(&stream_id);
    }
}

/// How the agent side of a request connection went away while its response was pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerHangup {
    /// EOF: the agent may only have shut down its write half and still read the reply.
    HalfClosed,
    /// Reset or socket error: nobody can read the reply any more.
    Abandoned,
}

/// Resolve once the agent's connection shows EOF or an error; pending forever while it stays
/// open. One request per connection, so extra bytes (pipelining) are discarded.
async fn watch_agent_peer(stream: &TcpStream) -> PeerHangup {
    let mut scratch = [0u8; 512];
    loop {
        if stream.readable().await.is_err() {
            return PeerHangup::Abandoned;
        }
        match stream.try_read(&mut scratch) {
            Ok(0) => return PeerHangup::HalfClosed,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => return PeerHangup::Abandoned,
        }
    }
}

/// Non-blocking check right before writing a reply: catches a hangup that raced with it.
fn poll_agent_peer(stream: &TcpStream) -> Option<PeerHangup> {
    let mut scratch = [0u8; 512];
    match stream.try_read(&mut scratch) {
        Ok(0) => Some(PeerHangup::HalfClosed),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(_) => Some(PeerHangup::Abandoned),
    }
}

/// Write a forwarded HTTP response (head plus streamed body frames) to the agent.
async fn write_forwarded_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    resp_headers: &[(String, String)],
    end_of_stream: bool,
    resp_rx: &mut mpsc::UnboundedReceiver<AgentBridgeDaemonFrame>,
) -> std::io::Result<()> {
    if end_of_stream {
        let refs: Vec<(&str, &str)> = resp_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        return write_http_response(stream, status, reason, &refs, &[]).await;
    }

    // Check if Content-Length is already specified or if we should stream via chunked encoding (SSE / streaming body).
    let has_content_length = resp_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n");
    for (k, v) in resp_headers {
        if k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_content_length {
        head.push_str("Transfer-Encoding: chunked\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    while let Some(chunk_frame) = resp_rx.recv().await {
        match chunk_frame {
            AgentBridgeDaemonFrame::HttpResponseBody {
                chunk,
                end_of_stream,
                ..
            } => {
                if !chunk.is_empty() {
                    if has_content_length {
                        stream.write_all(&chunk).await?;
                    } else {
                        let prefix = format!("{:x}\r\n", chunk.len());
                        stream.write_all(prefix.as_bytes()).await?;
                        stream.write_all(&chunk).await?;
                        stream.write_all(b"\r\n").await?;
                    }
                    stream.flush().await?;
                }
                if end_of_stream {
                    break;
                }
            }
            AgentBridgeDaemonFrame::HttpResponseError { .. } => break,
            _ => {}
        }
    }

    if !has_content_length {
        stream.write_all(b"0\r\n\r\n").await?;
        stream.flush().await?;
    }
    Ok(())
}

async fn write_mcp_timeout_error(stream: &mut TcpStream) -> std::io::Result<()> {
    let body = br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"tmated unavailable (timed out waiting for daemon re-attach)"}}"#;
    write_http_response(
        stream,
        503,
        "Service Unavailable",
        &[("Content-Type", "application/json")],
        body,
    )
    .await
}

async fn write_mcp_restart_unknown_outcome(
    stream: &mut TcpStream,
    request_body: &[u8],
) -> std::io::Result<()> {
    const MSG: &str = "teammate daemon restarted; request outcome unknown";
    if let Ok(req_json) = serde_json::from_slice::<serde_json::Value>(request_body)
        && req_json.get("jsonrpc").is_some()
    {
        let id = req_json
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32000,
                "message": MSG
            }
        });
        let bytes = serde_json::to_vec(&payload).unwrap_or_default();
        return write_http_response(
            stream,
            503,
            "Service Unavailable",
            &[("Content-Type", "application/json")],
            &bytes,
        )
        .await;
    }
    write_http_response(
        stream,
        503,
        "Service Unavailable",
        &[("Content-Type", "text/plain; charset=utf-8")],
        MSG.as_bytes(),
    )
    .await
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> std::io::Result<Option<ParsedHttpRequest>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "http headers too large",
            ));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head_str.lines();
    let Some(req_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().unwrap_or(0).min(MAX_HTTP_BODY_BYTES);
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
            headers.push((key, val));
        }
    }

    let mut remainder = buf[header_end + 4..].to_vec();
    let body = if is_chunked {
        read_chunked_body(stream, &mut remainder).await?
    } else {
        while remainder.len() < content_length {
            let to_read = (content_length - remainder.len()).min(tmp.len());
            let n = stream.read(&mut tmp[..to_read]).await?;
            if n == 0 {
                break;
            }
            remainder.extend_from_slice(&tmp[..n]);
        }
        remainder.truncate(content_length);
        remainder
    };

    Ok(Some(ParsedHttpRequest {
        method,
        target,
        headers,
        body,
    }))
}

async fn read_chunked_body(stream: &mut TcpStream, buf: &mut Vec<u8>) -> std::io::Result<Vec<u8>> {
    let mut decoded = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut cursor = 0usize;

    loop {
        // Ensure we have the chunk-size line ending in \r\n.
        let line_end = loop {
            if let Some(pos) = buf[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + pos;
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(decoded);
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_line = String::from_utf8_lossy(&buf[cursor..line_end]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16).unwrap_or(0);
        cursor = line_end + 2;
        if chunk_size == 0 {
            break;
        }
        if decoded.len().saturating_add(chunk_size) > MAX_HTTP_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "chunked body too large",
            ));
        }
        while buf.len() < cursor + chunk_size + 2 {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let end = (cursor + chunk_size).min(buf.len());
        decoded.extend_from_slice(&buf[cursor..end]);
        cursor = (end + 2).min(buf.len());
    }

    Ok(decoded)
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut resp = format!("HTTP/1.1 {status} {reason}\r\n");
    let mut has_content_length = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if k.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_content_length {
        resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    resp.push_str("Connection: close\r\n\r\n");
    stream.write_all(resp.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "OK",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn raw_http_post(
        addr: SocketAddr,
        path: &str,
        token: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: &str,
    ) -> (u16, String) {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(body);
        s.write_all(req.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp).to_string();
        let (head, body_out) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        (status, body_out.to_string())
    }

    #[tokio::test]
    async fn rejects_missing_or_wrong_token_with_401() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig::default()).unwrap();
        let addr = bridge.addr();

        let (s1, _) = raw_http_post(addr, "/hook", None, &[], "{}").await;
        assert_eq!(s1, 401);

        let (s2, _) = raw_http_post(addr, "/mcp", Some("wrong-token"), &[], "{}").await;
        assert_eq!(s2, 401);

        bridge.shutdown();
    }

    #[tokio::test]
    async fn offline_hook_queue_returns_200_immediately_and_bounds_fifo_capacity() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig {
            hook_queue_capacity: 3,
            hook_sync_timeout: Duration::from_millis(200),
            mcp_wait_timeout: Duration::from_millis(200),
        })
        .unwrap();
        let addr = bridge.addr();
        let tok = bridge.token().to_string();

        // Send 5 hooks while no daemon is attached; all must return 200 {} immediately.
        for i in 1..=5 {
            let (status, body) = raw_http_post(
                addr,
                "/hook?agent=copilot",
                Some(&tok),
                &[("X-Tmate-Pane-Id", "forged-pane")],
                &format!(r#"{{"n":{i}}}"#),
            )
            .await;
            assert_eq!(status, 200);
            assert_eq!(body, "{}");
        }
        assert_eq!(bridge.queued_hook_count(), 3);

        // Attach a mock daemon over in-memory duplex stream and verify oldest 2 were evicted
        // (only 3, 4, 5 drained in FIFO order) and forged X-Tmate-Pane-Id was stripped.
        let (runner_side, mut daemon_side) = tokio::io::duplex(64 * 1024);
        let bridge_clone = Arc::clone(&bridge);
        let serve_task = tokio::spawn(async move {
            bridge_clone.serve_bridge_stream(runner_side).await;
        });

        let mut drained = Vec::new();
        for _ in 0..3 {
            let frame: AgentBridgeRunnerFrame = read_frame(&mut daemon_side).await.unwrap();
            match frame {
                AgentBridgeRunnerFrame::HookEvent {
                    seq, headers, body, ..
                } => {
                    assert!(
                        headers
                            .iter()
                            .all(|(k, _)| !k.eq_ignore_ascii_case("x-tmate-pane-id")
                                && !k.eq_ignore_ascii_case("authorization")),
                        "sensitive/forged headers must be stripped: {headers:?}"
                    );
                    drained.push(String::from_utf8(body).unwrap());
                    write_frame(&mut daemon_side, &AgentBridgeDaemonFrame::HookAck { seq })
                        .await
                        .unwrap();
                }
                other => panic!("expected HookEvent, got {other:?}"),
            }
        }
        assert_eq!(
            drained,
            vec![r#"{"n":3}"#, r#"{"n":4}"#, r#"{"n":5}"#],
            "bounded FIFO queue must evict oldest entries first"
        );

        drop(daemon_side);
        let _ = serve_task.await;
        assert_eq!(bridge.queued_hook_count(), 0);
        bridge.shutdown();
    }

    async fn attach_mock_daemon(
        bridge: &Arc<RunnerAgentBridge>,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
        let (runner_side, daemon_side) = tokio::io::duplex(64 * 1024);
        let b = Arc::clone(bridge);
        let task = tokio::spawn(async move {
            b.serve_bridge_stream(runner_side).await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        (daemon_side, task)
    }

    #[tokio::test]
    async fn sync_hook_reports_delivery_only_when_response_reached_agent() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig {
            hook_queue_capacity: 8,
            hook_sync_timeout: Duration::from_millis(300),
            mcp_wait_timeout: Duration::from_millis(300),
        })
        .unwrap();
        let (mut daemon, task) = attach_mock_daemon(&bridge).await;
        let (addr, tok) = (bridge.addr(), bridge.token().to_string());

        // In time: the agent gets the daemon's body and tmated hears `delivered: true`.
        let t = tok.clone();
        let req = tokio::spawn(async move {
            raw_http_post(addr, "/hook?agent=copilot", Some(&t), &[], "{}").await
        });
        let seq = match read_frame::<_, AgentBridgeRunnerFrame>(&mut daemon)
            .await
            .unwrap()
        {
            AgentBridgeRunnerFrame::HookEvent {
                seq,
                expects_response: true,
                ..
            } => seq,
            other => panic!("expected sync HookEvent, got {other:?}"),
        };
        write_frame(
            &mut daemon,
            &AgentBridgeDaemonFrame::HookResponse {
                seq,
                status: 200,
                headers: vec![],
                body: br#"{"ctx":1}"#.to_vec(),
            },
        )
        .await
        .unwrap();
        assert_eq!(req.await.unwrap(), (200, r#"{"ctx":1}"#.to_string()));
        match read_frame::<_, AgentBridgeRunnerFrame>(&mut daemon)
            .await
            .unwrap()
        {
            AgentBridgeRunnerFrame::HookDelivery { seq: s, delivered } => {
                assert_eq!((s, delivered), (seq, true));
            }
            other => panic!("expected HookDelivery, got {other:?}"),
        }

        // Too late: the agent already got `{}`, so tmated hears `delivered: false`.
        let req = tokio::spawn(async move {
            raw_http_post(addr, "/hook?agent=copilot", Some(&tok), &[], "{}").await
        });
        let seq = match read_frame::<_, AgentBridgeRunnerFrame>(&mut daemon)
            .await
            .unwrap()
        {
            AgentBridgeRunnerFrame::HookEvent { seq, .. } => seq,
            other => panic!("expected HookEvent, got {other:?}"),
        };
        assert_eq!(req.await.unwrap(), (200, "{}".to_string()));
        match read_frame::<_, AgentBridgeRunnerFrame>(&mut daemon)
            .await
            .unwrap()
        {
            AgentBridgeRunnerFrame::HookDelivery { seq: s, delivered } => {
                assert_eq!((s, delivered), (seq, false));
            }
            other => panic!("expected HookDelivery, got {other:?}"),
        }

        drop(daemon);
        let _ = task.await;
        bridge.shutdown();
    }

    #[tokio::test]
    async fn mcp_response_reports_delivery_after_write() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig::default()).unwrap();
        let (mut daemon, task) = attach_mock_daemon(&bridge).await;
        let (addr, tok) = (bridge.addr(), bridge.token().to_string());
        let req = tokio::spawn(async move {
            raw_http_post(addr, "/mcp", Some(&tok), &[], r#"{"jsonrpc":"2.0","id":1}"#).await
        });
        let stream_id = loop {
            match read_frame::<_, AgentBridgeRunnerFrame>(&mut daemon)
                .await
                .unwrap()
            {
                AgentBridgeRunnerFrame::HttpRequestHead {
                    stream_id,
                    end_of_stream: true,
                    ..
                }
                | AgentBridgeRunnerFrame::HttpRequestBody {
                    stream_id,
                    end_of_stream: true,
                    ..
                } => break stream_id,
                _ => {}
            }
        };
        write_frame(
            &mut daemon,
            &AgentBridgeDaemonFrame::HttpResponseHead {
                stream_id,
                status: 200,
                reason: "OK".into(),
                headers: vec![("Content-Length".into(), "2".into())],
                end_of_stream: false,
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut daemon,
            &AgentBridgeDaemonFrame::HttpResponseBody {
                stream_id,
                chunk: b"ok".to_vec(),
                end_of_stream: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(req.await.unwrap(), (200, "ok".to_string()));
        match read_frame::<_, AgentBridgeRunnerFrame>(&mut daemon)
            .await
            .unwrap()
        {
            AgentBridgeRunnerFrame::HttpDelivery {
                stream_id: s,
                delivered,
            } => assert_eq!((s, delivered), (stream_id, true)),
            other => panic!("expected HttpDelivery, got {other:?}"),
        }
        drop(daemon);
        let _ = task.await;
        bridge.shutdown();
    }

    async fn send_raw_request(addr: SocketAddr, path: &str, token: &str, body: &str) -> TcpStream {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        s
    }

    async fn next_runner_frame(daemon: &mut tokio::io::DuplexStream) -> AgentBridgeRunnerFrame {
        tokio::time::timeout(Duration::from_secs(2), read_frame(daemon))
            .await
            .expect("runner frame in time")
            .unwrap()
    }

    async fn await_request_end(daemon: &mut tokio::io::DuplexStream) -> u64 {
        loop {
            match next_runner_frame(daemon).await {
                AgentBridgeRunnerFrame::HttpRequestHead {
                    stream_id,
                    end_of_stream: true,
                    ..
                }
                | AgentBridgeRunnerFrame::HttpRequestBody {
                    stream_id,
                    end_of_stream: true,
                    ..
                } => return stream_id,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn agent_reset_releases_hook_and_mcp_waits_without_waiting_for_timeouts() {
        let long = Duration::from_secs(30);
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig {
            hook_queue_capacity: 8,
            hook_sync_timeout: long,
            mcp_wait_timeout: long,
        })
        .unwrap();
        let (mut daemon, task) = attach_mock_daemon(&bridge).await;
        let (addr, tok) = (bridge.addr(), bridge.token().to_string());

        // Hook: the agent resets the connection while tmated is still computing.
        let agent = send_raw_request(addr, "/hook?agent=copilot", &tok, "{}").await;
        let seq = match next_runner_frame(&mut daemon).await {
            AgentBridgeRunnerFrame::HookEvent { seq, .. } => seq,
            other => panic!("expected HookEvent, got {other:?}"),
        };
        agent.set_zero_linger().unwrap();
        drop(agent);
        match next_runner_frame(&mut daemon).await {
            AgentBridgeRunnerFrame::HookDelivery { seq: s, delivered } => {
                assert_eq!((s, delivered), (seq, false));
            }
            other => panic!("expected early HookDelivery, got {other:?}"),
        }

        // MCP: an abandoned inbox wait is cancelled at once, not after the call budget.
        let agent = send_raw_request(addr, "/mcp", &tok, r#"{"jsonrpc":"2.0","id":1}"#).await;
        let stream_id = await_request_end(&mut daemon).await;
        agent.set_zero_linger().unwrap();
        drop(agent);
        match next_runner_frame(&mut daemon).await {
            AgentBridgeRunnerFrame::HttpRequestCancel { stream_id: s } => assert_eq!(s, stream_id),
            other => panic!("expected HttpRequestCancel, got {other:?}"),
        }

        drop(daemon);
        let _ = task.await;
        bridge.shutdown();
    }

    #[tokio::test]
    async fn half_closed_agent_still_gets_the_reply_but_it_is_never_counted_delivered() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig {
            hook_queue_capacity: 8,
            hook_sync_timeout: Duration::from_secs(30),
            mcp_wait_timeout: Duration::from_secs(30),
        })
        .unwrap();
        let (mut daemon, task) = attach_mock_daemon(&bridge).await;
        let (addr, tok) = (bridge.addr(), bridge.token().to_string());

        let mut agent = send_raw_request(addr, "/hook?agent=copilot", &tok, "{}").await;
        let seq = match next_runner_frame(&mut daemon).await {
            AgentBridgeRunnerFrame::HookEvent { seq, .. } => seq,
            other => panic!("expected HookEvent, got {other:?}"),
        };
        agent.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        write_frame(
            &mut daemon,
            &AgentBridgeDaemonFrame::HookResponse {
                seq,
                status: 200,
                headers: vec![],
                body: br#"{"ctx":1}"#.to_vec(),
            },
        )
        .await
        .unwrap();
        let mut resp = Vec::new();
        agent.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).ends_with(r#"{"ctx":1}"#));
        match next_runner_frame(&mut daemon).await {
            AgentBridgeRunnerFrame::HookDelivery { seq: s, delivered } => {
                assert_eq!((s, delivered), (seq, false));
            }
            other => panic!("expected HookDelivery, got {other:?}"),
        }

        let mut agent = send_raw_request(addr, "/mcp", &tok, r#"{"jsonrpc":"2.0","id":1}"#).await;
        let stream_id = await_request_end(&mut daemon).await;
        agent.shutdown().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        write_frame(
            &mut daemon,
            &AgentBridgeDaemonFrame::HttpResponseHead {
                stream_id,
                status: 200,
                reason: "OK".into(),
                headers: vec![("Content-Length".into(), "2".into())],
                end_of_stream: false,
            },
        )
        .await
        .unwrap();
        write_frame(
            &mut daemon,
            &AgentBridgeDaemonFrame::HttpResponseBody {
                stream_id,
                chunk: b"ok".to_vec(),
                end_of_stream: true,
            },
        )
        .await
        .unwrap();
        let mut resp = Vec::new();
        agent.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).ends_with("ok"));
        match next_runner_frame(&mut daemon).await {
            AgentBridgeRunnerFrame::HttpDelivery {
                stream_id: s,
                delivered,
            } => assert_eq!((s, delivered), (stream_id, false)),
            other => panic!("expected HttpDelivery, got {other:?}"),
        }

        drop(daemon);
        let _ = task.await;
        bridge.shutdown();
    }

    #[tokio::test]
    async fn bridge_install_enqueues_replay_before_any_live_hook() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig {
            hook_queue_capacity: 8,
            hook_sync_timeout: Duration::from_millis(200),
            mcp_wait_timeout: Duration::from_millis(200),
        })
        .unwrap();
        let addr = bridge.addr();
        let tok = bridge.token().to_string();
        for i in 1..=2 {
            let (status, _) = raw_http_post(
                addr,
                "/hook?agent=copilot",
                Some(&tok),
                &[],
                &format!(r#"{{"n":{i}}}"#),
            )
            .await;
            assert_eq!(status, 200);
        }

        let (tx, mut rx) = mpsc::unbounded_channel();
        bridge.install_daemon_bridge(1, tx);
        // The replay must already be in the channel the instant the bridge becomes visible to
        // live hooks; nothing can be interleaved ahead of it.
        let mut replayed = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            match frame {
                AgentBridgeRunnerFrame::HookEvent { body, .. } => {
                    replayed.push(String::from_utf8(body).unwrap());
                }
                other => panic!("expected HookEvent, got {other:?}"),
            }
        }
        assert_eq!(replayed, vec![r#"{"n":1}"#, r#"{"n":2}"#]);

        let live = tokio::spawn(async move {
            raw_http_post(addr, "/hook?agent=copilot", Some(&tok), &[], r#"{"n":3}"#).await
        });
        match rx.recv().await.expect("live hook frame") {
            AgentBridgeRunnerFrame::HookEvent { body, .. } => {
                assert_eq!(String::from_utf8(body).unwrap(), r#"{"n":3}"#);
            }
            other => panic!("expected HookEvent, got {other:?}"),
        }
        let _ = live.await;
        bridge.shutdown();
    }

    #[tokio::test]
    async fn mcp_returns_503_jsonrpc_error_when_daemon_offline_past_timeout() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig {
            hook_queue_capacity: 8,
            hook_sync_timeout: Duration::from_millis(200),
            mcp_wait_timeout: Duration::from_millis(120),
        })
        .unwrap();

        let (status, body) = raw_http_post(
            bridge.addr(),
            "/mcp",
            Some(bridge.token()),
            &[],
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        )
        .await;
        assert_eq!(status, 503);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["error"]["code"], -32000);
        assert!(
            parsed["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("tmated")
        );
        bridge.shutdown();
    }

    #[tokio::test]
    async fn in_flight_mcp_does_not_replay_after_bridge_drop_and_returns_minus_32000() {
        let bridge = RunnerAgentBridge::start(AgentBridgeConfig {
            hook_queue_capacity: 8,
            hook_sync_timeout: Duration::from_millis(200),
            mcp_wait_timeout: Duration::from_secs(5),
        })
        .unwrap();

        let (runner_side_1, mut daemon_side_1) = tokio::io::duplex(64 * 1024);
        let b1 = Arc::clone(&bridge);
        let t1 = tokio::spawn(async move {
            b1.serve_bridge_stream(runner_side_1).await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let addr = bridge.addr();
        let tok = bridge.token().to_string();
        let req_task = tokio::spawn(async move {
            raw_http_post(
                addr,
                "/mcp",
                Some(&tok),
                &[],
                r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"tmate_team_post"}}"#,
            )
            .await
        });

        // Daemon 1 receives the delivered request head + body, then crashes/drops without replying.
        let head: AgentBridgeRunnerFrame = read_frame(&mut daemon_side_1).await.unwrap();
        let end_of_stream = match head {
            AgentBridgeRunnerFrame::HttpRequestHead { end_of_stream, .. } => end_of_stream,
            other => panic!("expected HttpRequestHead, got {other:?}"),
        };
        if !end_of_stream {
            let body_frame: AgentBridgeRunnerFrame = read_frame(&mut daemon_side_1).await.unwrap();
            assert!(matches!(
                body_frame,
                AgentBridgeRunnerFrame::HttpRequestBody {
                    end_of_stream: true,
                    ..
                }
            ));
        }
        drop(daemon_side_1);
        let _ = t1.await;

        // Immediately attach daemon 2 to verify the already-delivered request is NOT replayed.
        let (runner_side_2, mut daemon_side_2) = tokio::io::duplex(64 * 1024);
        let b2 = Arc::clone(&bridge);
        let t2 = tokio::spawn(async move {
            b2.serve_bridge_stream(runner_side_2).await;
        });

        let (status, resp_body) = tokio::time::timeout(Duration::from_secs(2), req_task)
            .await
            .expect("in-flight request must fail immediately after bridge drop")
            .unwrap();
        assert_eq!(status, 503);
        let parsed: serde_json::Value = serde_json::from_str(&resp_body).unwrap();
        assert_eq!(parsed["id"], 42);
        assert_eq!(parsed["error"]["code"], -32000);
        assert!(
            parsed["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("request outcome unknown")
        );

        // Daemon 2 must NOT receive any replayed frame.
        let replayed = tokio::time::timeout(
            Duration::from_millis(120),
            read_frame::<_, AgentBridgeRunnerFrame>(&mut daemon_side_2),
        )
        .await;
        assert!(
            replayed.is_err(),
            "already-delivered MCP request must never be replayed to daemon 2"
        );

        drop(daemon_side_2);
        let _ = t2.await;
        bridge.shutdown();
    }
}
