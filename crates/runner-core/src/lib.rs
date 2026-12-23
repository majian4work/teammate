//! Minimal persistent PTY/ConPTY session host (`teammate-runner`) core.
//!
//! Deliberately avoids SQLite, Mesh networking, and GUI dependencies.
//! Keeps a bounded ring buffer with monotonic byte offsets and exposes a dedicated local IPC
//! endpoint so `teammated` can upgrade online and re-attach without killing live processes or
//! losing buffered terminal output.

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use teammate_protocol::{
    PROTOCOL_VERSION, RunnerInfo, RunnerRequest, RunnerResponse, is_compatible_version, read_frame,
    write_frame,
};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};

/// Default bounded output ring buffer per session (2 MiB) to keep memory footprint tiny.
pub const DEFAULT_RING_CAPACITY: usize = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("pty error: {0}")]
    Pty(String),
    #[error("protocol error: {0}")]
    Protocol(#[from] teammate_protocol::ProtocolError),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Metadata written to `<runners_dir>/<runner_id>.json` so a restarted or upgraded `teammated`
/// can rediscover and re-attach every live `teammate-runner` seamlessly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerDescriptor {
    pub runner_id: String,
    pub session_id: String,
    pub endpoint: String,
    pub pid: u32,
    pub command: String,
    pub working_dir: String,
}

/// Bounded ring buffer tracking a monotonic stream byte offset for lossless reconnect/re-attach.
#[derive(Debug)]
pub struct OutputRingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
    start_offset: u64,
    end_offset: u64,
}

impl OutputRingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(64 * 1024)),
            capacity: capacity.max(1024),
            start_offset: 0,
            end_offset: 0,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        for &b in data {
            if self.buf.len() >= self.capacity {
                self.buf.pop_front();
                self.start_offset += 1;
            }
            self.buf.push_back(b);
            self.end_offset += 1;
        }
    }

    pub fn read_since(&self, since_offset: u64) -> (Vec<u8>, u64) {
        if since_offset >= self.end_offset {
            return (Vec::new(), self.end_offset);
        }
        let skip = since_offset.saturating_sub(self.start_offset) as usize;
        let data: Vec<u8> = self.buf.iter().skip(skip).copied().collect();
        (data, self.end_offset)
    }

    pub fn start_offset(&self) -> u64 {
        self.start_offset
    }

    pub fn end_offset(&self) -> u64 {
        self.end_offset
    }
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub runner_id: String,
    pub session_id: String,
    pub program: String,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
}

struct SharedPtyState {
    ring: OutputRingBuffer,
    running: bool,
    exit_code: Option<i32>,
}

pub struct PtySessionHost {
    runner_id: String,
    session_id: String,
    command_display: String,
    working_dir: String,
    child_pid: u32,
    state: Arc<Mutex<SharedPtyState>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
}

impl PtySessionHost {
    pub fn spawn(spec: SpawnSpec) -> Result<Self, RunnerError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: spec.rows.max(8),
                cols: spec.cols.max(20),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| RunnerError::Pty(e.to_string()))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        for arg in &spec.args {
            cmd.arg(arg);
        }
        let resolved_dir = expand_tilde(&spec.working_dir);
        if resolved_dir.exists() {
            cmd.cwd(&resolved_dir);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| RunnerError::Pty(e.to_string()))?;
        let child_pid = child.process_id().unwrap_or(0);
        let killer = child.clone_killer();

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| RunnerError::Pty(e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| RunnerError::Pty(e.to_string()))?;

        let state = Arc::new(Mutex::new(SharedPtyState {
            ring: OutputRingBuffer::new(DEFAULT_RING_CAPACITY),
            running: true,
            exit_code: None,
        }));

        // Background PTY reader thread feeding the bounded ring buffer.
        let reader_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name(format!("pty-read-{}", spec.runner_id))
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut st = reader_state.lock().expect("pty state lock");
                            st.ring.push(&buf[..n]);
                        }
                        Err(_) => break,
                    }
                }
            })?;

        // Background child waiter thread updating exit status cleanly.
        let waiter_state = Arc::clone(&state);
        std::thread::Builder::new()
            .name(format!("pty-wait-{}", spec.runner_id))
            .spawn(move || {
                let code = child.wait().ok().map(|status| status.exit_code() as i32);
                let mut st = waiter_state.lock().expect("pty state lock");
                st.running = false;
                st.exit_code = code;
            })?;

        let command_display = if spec.args.is_empty() {
            spec.program.clone()
        } else {
            format!("{} {}", spec.program, spec.args.join(" "))
        };

        Ok(Self {
            runner_id: spec.runner_id,
            session_id: spec.session_id,
            command_display,
            working_dir: spec.working_dir.to_string_lossy().to_string(),
            child_pid,
            state,
            writer: Arc::new(Mutex::new(writer)),
            master: Arc::new(Mutex::new(pair.master)),
            killer: Arc::new(Mutex::new(Some(killer))),
        })
    }

    pub fn info(&self) -> RunnerInfo {
        let st = self.state.lock().expect("pty state lock");
        RunnerInfo {
            runner_id: self.runner_id.clone(),
            session_id: self.session_id.clone(),
            pid: self.child_pid,
            command: self.command_display.clone(),
            working_dir: self.working_dir.clone(),
            running: st.running,
            exit_code: st.exit_code,
            total_bytes_written: st.ring.end_offset(),
            ring_start_offset: st.ring.start_offset(),
        }
    }

    pub fn read_output(&self, since_offset: u64) -> RunnerResponse {
        let st = self.state.lock().expect("pty state lock");
        let (data, next_offset) = st.ring.read_since(since_offset);
        RunnerResponse::Output {
            next_offset,
            data,
            exited: !st.running,
            exit_code: st.exit_code,
        }
    }

    pub fn write_input(&self, data: &[u8]) -> Result<(), RunnerError> {
        let mut w = self.writer.lock().expect("pty writer lock");
        w.write_all(data)?;
        w.flush()?;
        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), RunnerError> {
        let master = self.master.lock().expect("pty master lock");
        master
            .resize(PtySize {
                rows: rows.max(4),
                cols: cols.max(10),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| RunnerError::Pty(e.to_string()))
    }

    pub fn terminate(&self) {
        if let Some(mut killer) = self.killer.lock().expect("killer lock").take() {
            let _ = killer.kill();
        }
    }

    pub fn handle_request(&self, req: RunnerRequest) -> (RunnerResponse, bool) {
        match req {
            RunnerRequest::Hello { protocol_version } => {
                if !is_compatible_version(protocol_version) {
                    return (
                        RunnerResponse::Error {
                            message: format!("incompatible protocol version {protocol_version}"),
                        },
                        false,
                    );
                }
                (
                    RunnerResponse::HelloAck {
                        protocol_version: PROTOCOL_VERSION,
                        runner_id: self.runner_id.clone(),
                    },
                    false,
                )
            }
            RunnerRequest::GetInfo => (RunnerResponse::Info(self.info()), false),
            RunnerRequest::ReadOutput { since_offset } => (self.read_output(since_offset), false),
            RunnerRequest::WriteInput { data } => match self.write_input(&data) {
                Ok(()) => (RunnerResponse::Ok, false),
                Err(e) => (
                    RunnerResponse::Error {
                        message: e.to_string(),
                    },
                    false,
                ),
            },
            RunnerRequest::Resize { cols, rows } => match self.resize(cols, rows) {
                Ok(()) => (RunnerResponse::Ok, false),
                Err(e) => (
                    RunnerResponse::Error {
                        message: e.to_string(),
                    },
                    false,
                ),
            },
            RunnerRequest::Terminate => {
                self.terminate();
                (RunnerResponse::Ok, true)
            }
        }
    }
}

fn expand_tilde(path: &std::path::Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if s == "~" || s.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        if let Some(home) = home {
            return if s == "~" { home } else { home.join(&s[2..]) };
        }
    }
    path.to_path_buf()
}

/// Serve a single connected `teammated` control stream against a live `PtySessionHost`.
pub async fn serve_runner_stream<S>(
    host: Arc<PtySessionHost>,
    mut stream: S,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    while let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await {
        let (resp, should_exit) = host.handle_request(req);
        if write_frame(&mut stream, &resp).await.is_err() {
            break;
        }
        if should_exit {
            let _ = shutdown_tx.send(true);
            break;
        }
    }
}

/// Serve `teammate-runner` on its dedicated local IPC endpoint (Unix socket on Unix, Named Pipe on Windows).
#[cfg(unix)]
pub async fn run_runner_ipc_server(
    host: Arc<PtySessionHost>,
    endpoint: &str,
    descriptor_path: Option<&Path>,
) -> Result<(), RunnerError> {
    let sock_path = PathBuf::from(endpoint);
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = tokio::net::UnixListener::bind(&sock_path)?;

    if let Some(desc_path) = descriptor_path {
        if let Some(parent) = desc_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let info = host.info();
        let desc = RunnerDescriptor {
            runner_id: info.runner_id,
            session_id: info.session_id,
            endpoint: endpoint.to_string(),
            pid: std::process::id(),
            command: info.command,
            working_dir: info.working_dir,
        };
        std::fs::write(desc_path, serde_json::to_vec_pretty(&desc)?)?;
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&host);
                        let tx = shutdown_tx.clone();
                        tokio::spawn(async move {
                            serve_runner_stream(h, stream, tx).await;
                        });
                    }
                    Err(e) => {
                        tracing::warn!("runner accept error: {e}");
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    let _ = std::fs::remove_file(&sock_path);
    if let Some(desc_path) = descriptor_path {
        let _ = std::fs::remove_file(desc_path);
    }
    Ok(())
}

#[cfg(windows)]
pub async fn run_runner_ipc_server(
    host: Arc<PtySessionHost>,
    endpoint: &str,
    descriptor_path: Option<&Path>,
) -> Result<(), RunnerError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    if let Some(desc_path) = descriptor_path {
        if let Some(parent) = desc_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let info = host.info();
        let desc = RunnerDescriptor {
            runner_id: info.runner_id,
            session_id: info.session_id,
            endpoint: endpoint.to_string(),
            pid: std::process::id(),
            command: info.command,
            working_dir: info.working_dir,
        };
        std::fs::write(desc_path, serde_json::to_vec_pretty(&desc)?)?;
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(endpoint)?;

    loop {
        tokio::select! {
            conn_res = server.connect() => {
                conn_res?;
                let connected = server;
                server = ServerOptions::new().create(endpoint)?;
                let h = Arc::clone(&host);
                let tx = shutdown_tx.clone();
                tokio::spawn(async move {
                    serve_runner_stream(h, connected, tx).await;
                });
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    if let Some(desc_path) = descriptor_path {
        let _ = std::fs::remove_file(desc_path);
    }
    Ok(())
}

/// Client helper used by `teammated` to send a single request to a live `teammate-runner`
/// (works seamlessly both for newly spawned runners and re-attached runners after online upgrade!).
pub async fn send_runner_request(
    endpoint: &str,
    req: &RunnerRequest,
) -> Result<RunnerResponse, RunnerError> {
    #[cfg(unix)]
    {
        let mut stream = tokio::net::UnixStream::connect(endpoint).await?;
        write_frame(&mut stream, req).await?;
        let resp: RunnerResponse = read_frame(&mut stream).await?;
        Ok(resp)
    }
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        let mut stream = ClientOptions::new().open(endpoint)?;
        write_frame(&mut stream, req).await?;
        let resp: RunnerResponse = read_frame(&mut stream).await?;
        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn ring_buffer_tracks_monotonic_offsets_under_eviction() {
        let mut ring = OutputRingBuffer::new(1024);
        ring.push(&vec![b'a'; 1000]);
        ring.push(&vec![b'b'; 500]);
        assert_eq!(ring.end_offset(), 1500);
        assert_eq!(ring.start_offset(), 476);

        let (tail, next) = ring.read_since(1490);
        assert_eq!(tail.len(), 10);
        assert!(tail.iter().all(|&b| b == b'b'));
        assert_eq!(next, 1500);
    }

    #[tokio::test]
    async fn pty_host_executes_command_and_retains_output_for_reattach() {
        let dir = tempdir().unwrap();
        let (program, args) = if cfg!(windows) {
            (
                "powershell.exe".to_string(),
                vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    "Write-Output 'hello-teammate'".into(),
                ],
            )
        } else {
            (
                "/bin/sh".to_string(),
                vec!["-c".into(), "echo hello-teammate".into()],
            )
        };

        let host = PtySessionHost::spawn(SpawnSpec {
            runner_id: "run-test".into(),
            session_id: "sess-test".into(),
            program,
            args,
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 80,
            rows: 24,
        })
        .unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;
        match host.read_output(0) {
            RunnerResponse::Output {
                data, next_offset, ..
            } => {
                let text = String::from_utf8_lossy(&data);
                assert!(
                    text.contains("hello-teammate"),
                    "unexpected pty output: {text:?}"
                );
                assert!(next_offset > 0);
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }
}
