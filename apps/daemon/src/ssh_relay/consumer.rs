use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tmate_domain::{DynamicCredentialKind, SshHostKeyMapping};
use tmate_protocol::MeshFrame;
use tokio::io::{AsyncRead, AsyncWrite};

use super::{
    CONSUMER_IDLE_TIMEOUT, FRAME_IO_TIMEOUT, IDENTITIES_TIMEOUT, MAX_CONSUMER_CONNS, SIGN_TIMEOUT,
    agent, inject, proto,
};
use crate::TmatedEngine;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    Local,
    Node(String),
}

/// State of one local client connection on the aggregating endpoint.
struct ConsumerConn {
    conn_id: String,
    seq: u64,
    routes: HashMap<Vec<u8>, Route>,
    /// Providers that answered for this connection (session-bind targets).
    participants: BTreeSet<String>,
    /// Every provider a relay frame was sent to, recorded *before* sending so a cancelled or
    /// timed-out request still gets its `SshAgentClose`.
    contacted: BTreeSet<String>,
    /// Total budget for one sign request across every fallback provider.
    sign_budget: Duration,
    local: Option<agent::AgentStream>,
}

/// Per-connection I/O bounds (constants in production; short in tests).
#[derive(Debug, Clone, Copy)]
struct ConnLimits {
    idle: Duration,
    frame: Duration,
    sign: Duration,
}

const CONN_LIMITS: ConnLimits = ConnLimits {
    idle: CONSUMER_IDLE_TIMEOUT,
    frame: FRAME_IO_TIMEOUT,
    sign: SIGN_TIMEOUT,
};

/// Whether an inherited `SSH_AUTH_SOCK` value is a relay endpoint of this instance, from any
/// activation (Windows: same `<base>-` prefix, case-insensitive; Unix: the fixed socket).
fn is_relay_endpoint(value: &str, prefix: &str) -> bool {
    if cfg!(windows) {
        value.len() >= prefix.len()
            && value.is_char_boundary(prefix.len())
            && value[..prefix.len()].eq_ignore_ascii_case(prefix)
    } else {
        value == prefix
    }
}

/// Append identities to an aggregated answer while it stays within the agent message cap.
fn push_identity_capped(
    ids: &mut Vec<proto::Identity>,
    size: &mut usize,
    blob: Vec<u8>,
    comment: Vec<u8>,
) -> bool {
    let add = 8 + blob.len() + comment.len();
    if *size + add > proto::MAX_AGENT_MSG {
        return false;
    }
    *size += add;
    ids.push((blob, comment));
    true
}

/// Host → key mappings for the pane `ssh_config`, first provider in `providers` wins per host.
/// Only the given (usable) providers contribute, so `IdentitiesOnly yes` never pins a host to
/// an offline node's key.
fn ssh_mappings_for(
    doc: &tmate_domain::SharedUserSettingsDoc,
    providers: &[String],
) -> Vec<SshHostKeyMapping> {
    let mut out: Vec<SshHostKeyMapping> = Vec::new();
    for node in providers {
        if let Some(p) = doc.node_presence(node) {
            for m in &p.ssh_host_keys {
                if !out.iter().any(|o| o.host_pattern == m.host_pattern) {
                    out.push(m.clone());
                }
            }
        }
    }
    out
}

impl TmatedEngine {
    /// Whether the aggregating socket should exist: the switch is on and at least one usable
    /// remote provider exists (online, publishing presence, advertising the relay capability).
    /// Without one, a local agent stays native and no socket is injected.
    pub(crate) fn ssh_consumer_should_be_active(&self) -> bool {
        let servers = self.store.list_servers().unwrap_or_default();
        let guard = self.user_settings.read().expect("user_settings lock");
        if !guard
            .doc
            .dynamic_cred(DynamicCredentialKind::SshAgent)
            .is_some_and(|s| s.enabled)
        {
            return false;
        }
        !self.ssh_remote_providers(&guard.doc, &servers).is_empty()
    }

    /// Usable remote SSH providers in routing order: online right now, publishing presence,
    /// and advertising the `ssh_agent_relay` L3 capability.
    pub(crate) fn ssh_remote_providers(
        &self,
        doc: &tmate_domain::SharedUserSettingsDoc,
        servers: &[tmate_domain::ServerRecord],
    ) -> Vec<String> {
        doc.ordered_remote_providers(DynamicCredentialKind::SshAgent, &self.node_id, |n| {
            servers.iter().any(|s| {
                s.node_id.as_deref() == Some(n)
                    && s.status == tmate_domain::ServerStatus::Online
                    && s.capabilities
                        .has_mesh_capability(tmate_domain::MESH_CAP_SSH_AGENT_RELAY)
            })
        })
        .into_iter()
        .filter(|n| doc.node_presence(n).is_some())
        .collect()
    }

    fn ssh_relay_mappings(&self) -> Vec<SshHostKeyMapping> {
        let servers = self.store.list_servers().unwrap_or_default();
        let guard = self.user_settings.read().expect("user_settings lock");
        ssh_mappings_for(&guard.doc, &self.ssh_remote_providers(&guard.doc, &servers))
    }

    /// Bring the consumer socket, shell-script slot, and per-pane ssh dirs in line with the
    /// current settings / presence. Cheap when nothing changed.
    pub async fn reconcile_ssh_relay(&self) {
        let _serial = self.ssh_relay.reconcile_lock.lock().await;
        if !self.ssh_provider_serving() {
            self.close_all_ssh_provider_conns();
        }
        let active = self.ssh_consumer_should_be_active();
        let mappings = if active {
            self.ssh_relay_mappings()
        } else {
            Vec::new()
        };
        let (was_active, mappings_changed) = {
            let h = self.ssh_relay.consumer.lock().expect("ssh relay lock");
            (h.active, h.mappings != mappings)
        };
        if active == was_active && !mappings_changed {
            return;
        }
        // `active`, `endpoint`, and `mappings` always change together under one lock, so a
        // launch never sees an active relay without its endpoint (or the reverse).
        let mut endpoint = None;
        if active && !was_active {
            match self.start_ssh_consumer_listener() {
                Ok((tx, ep)) => {
                    let mut h = self.ssh_relay.consumer.lock().expect("ssh relay lock");
                    h.shutdown = Some(tx);
                    h.endpoint = Some(ep.clone());
                    h.active = true;
                    h.mappings = mappings.clone();
                    endpoint = Some(ep);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to start SSH agent relay socket");
                    return;
                }
            }
        } else if !active && was_active {
            let tx = {
                let mut h = self.ssh_relay.consumer.lock().expect("ssh relay lock");
                h.active = false;
                h.endpoint = None;
                h.mappings.clear();
                h.shutdown.take()
            };
            if let Some(tx) = tx {
                let _ = tx.send(true);
            }
            // The Windows pipe disappears with its last instance; only Unix has a socket dir.
            #[cfg(unix)]
            if let Some(dir) = self.ssh_relay_sock_path().parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        if active == was_active {
            self.ssh_relay
                .consumer
                .lock()
                .expect("ssh relay lock")
                .mappings = mappings.clone();
        }
        let data_dir = self.config.data_dir.clone();
        if active {
            let home = dirs::home_dir();
            for pane in self.live_local_pane_ids() {
                let _ =
                    inject::materialize_pane_ssh_dir(&data_dir, &pane, &mappings, home.as_deref());
            }
        } else {
            inject::remove_all_pane_ssh_dirs(&data_dir);
        }
        if active != was_active {
            let sock = endpoint.map(|p| p.to_string_lossy().to_string());
            let prefix = self.ssh_relay_sock_prefix();
            let next_gen = {
                let mut proxy = self
                    .cred_proxy_state
                    .write()
                    .expect("cred proxy state lock");
                proxy.set_ssh_agent_relay_with_prefix(sock, prefix);
                let g = proxy.dotenv_generation.saturating_add(1);
                proxy.dotenv_generation = g;
                g
            };
            let _ = crate::platform::write_dotenv_gen_file(&self.config.data_dir, next_gen);
            self.record_audit(
                "local",
                "ssh_agent.relay_socket",
                &self.node_id,
                if active { "active" } else { "inactive" },
            );
        }
    }

    pub(crate) fn ssh_consumer_active(&self) -> bool {
        self.ssh_relay
            .consumer
            .lock()
            .expect("ssh relay lock")
            .active
    }

    /// Launch-time env + pane ssh dir for a new local pane. Unix: `SSH_AUTH_SOCK` + `PATH`
    /// wrappers adding `-F`. Windows: `SSH_AUTH_SOCK` (the owner-only pipe) + `TMATE_SSH_CONFIG`
    /// for the PowerShell `ssh`/`scp`/`sftp` functions; `PATH` is left untouched.
    pub(crate) fn ssh_relay_launch_env(
        &self,
        pane_id: &str,
        env_vars: &mut std::collections::BTreeMap<String, String>,
    ) {
        let data_dir = &self.config.data_dir;
        let bin_dir = inject::pane_ssh_bin_dir(data_dir, pane_id);
        if cfg!(windows) {
            env_vars.insert(
                "TMATE_SSH_CONFIG".to_string(),
                inject::pane_ssh_config_path(data_dir, pane_id)
                    .to_string_lossy()
                    .to_string(),
            );
        } else {
            env_vars.insert(
                "TMATE_SSH_BIN_DIR".to_string(),
                bin_dir.to_string_lossy().to_string(),
            );
        }
        let prefix = self.ssh_relay_sock_prefix();
        let inherited = env_vars
            .get("SSH_AUTH_SOCK")
            .cloned()
            .or_else(|| std::env::var("SSH_AUTH_SOCK").ok())
            .filter(|s| !s.is_empty() && !is_relay_endpoint(s, &prefix));
        if let Some(orig) = inherited {
            env_vars.insert("TMATE_ORIG_SSH_AUTH_SOCK".to_string(), orig);
        }
        // Snapshot, materialize and commit the endpoint under the lock `off` flips state under
        // (before it closes the pipe and removes the pane dirs): either this launch precedes the
        // off and its dir and env are reverted with the rest, or it sees the relay off; a closed
        // activation's files or endpoint are never handed out. Only the exact listening endpoint
        // is ever injected, never the bare base name.
        let h = self.ssh_relay.consumer.lock().expect("ssh relay lock");
        let sock = match (&h.endpoint, h.active) {
            (Some(ep), true) => ep.clone(),
            _ => return,
        };
        #[cfg(test)]
        tests::launch_seam(tests::LaunchStage::Snapshot);
        let materialized = inject::materialize_pane_ssh_dir(
            data_dir,
            pane_id,
            &h.mappings,
            dirs::home_dir().as_deref(),
        );
        if materialized.is_err() {
            return;
        }
        #[cfg(test)]
        tests::launch_seam(tests::LaunchStage::EnvCommit);
        env_vars.insert(
            "SSH_AUTH_SOCK".to_string(),
            sock.to_string_lossy().to_string(),
        );
        drop(h);
        if cfg!(windows) {
            return;
        }
        let base_path = env_vars
            .get("PATH")
            .cloned()
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let bin = bin_dir.to_string_lossy().to_string();
        let new_path = if base_path.is_empty() {
            bin
        } else {
            format!("{bin}:{base_path}")
        };
        env_vars.insert("PATH".to_string(), new_path);
    }

    fn live_local_pane_ids(&self) -> Vec<String> {
        self.store
            .list_panes()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| self.is_local_server_id(&p.server_id) && p.status.is_live())
            .map(|p| p.id)
            .collect()
    }

    /// Start the aggregating endpoint. At most [`MAX_CONSUMER_CONNS`] clients are served at
    /// once; stopping the returned watch ends the accept loop and every accepted connection.
    /// Also returns the endpoint it listens on (Windows: a new random pipe name every start).
    fn start_ssh_consumer_listener(
        &self,
    ) -> std::io::Result<(tokio::sync::watch::Sender<bool>, std::path::PathBuf)> {
        let engine = self
            .self_weak
            .get()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| std::io::Error::other("engine not initialized"))?;
        let weak = Arc::downgrade(&engine);
        drop(engine);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONSUMER_CONNS));
        let endpoint: std::path::PathBuf;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sock = self.ssh_relay_sock_path();
            endpoint = sock.clone();
            let dir = sock.parent().expect("sock dir").to_path_buf();
            std::fs::create_dir_all(&dir)?;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            let _ = std::fs::remove_file(&sock);
            let listener = tokio::net::UnixListener::bind(&sock)?;
            std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
            tokio::spawn(async move {
                let mut rx = rx;
                loop {
                    let permit = tokio::select! {
                        _ = rx.changed() => break,
                        p = Arc::clone(&permits).acquire_owned() => p.expect("semaphore open"),
                    };
                    let stream = tokio::select! {
                        _ = rx.changed() => break,
                        accepted = listener.accept() => match accepted {
                            Ok((stream, _)) => stream,
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                continue;
                            }
                        },
                    };
                    let Some(engine) = weak.upgrade() else { break };
                    let stop = rx.clone();
                    tokio::spawn(async move {
                        engine
                            .serve_ssh_consumer_conn(stream, stop, CONN_LIMITS)
                            .await;
                        drop(permit);
                    });
                }
            });
        }
        #[cfg(windows)]
        {
            let name = self.next_relay_pipe_name();
            endpoint = std::path::PathBuf::from(&name);
            let pipe = super::win_pipe::OwnerOnlyPipe::new(name, MAX_CONSUMER_CONNS + 1)?;
            // Fails when anyone already owns the name: never inject a pipe we do not control.
            let first = pipe.create(true)?;
            tokio::spawn(async move {
                let mut rx = rx;
                let mut server = first;
                loop {
                    let permit = tokio::select! {
                        _ = rx.changed() => break,
                        p = Arc::clone(&permits).acquire_owned() => p.expect("semaphore open"),
                    };
                    let connected = tokio::select! {
                        _ = rx.changed() => break,
                        r = server.connect() => r,
                    };
                    // Always create the replacement before releasing the current instance so
                    // the name never lapses while the relay is active (no squatting window).
                    let next = loop {
                        match pipe.create(false) {
                            Ok(s) => break Some(s),
                            Err(e) => {
                                tracing::warn!(error = %e, "SSH agent relay pipe instance");
                                tokio::select! {
                                    _ = rx.changed() => break None,
                                    _ = tokio::time::sleep(Duration::from_millis(200)) => {}
                                }
                            }
                        }
                    };
                    let Some(next) = next else { break };
                    let current = std::mem::replace(&mut server, next);
                    if connected.is_err() {
                        continue;
                    }
                    let Some(engine) = weak.upgrade() else { break };
                    let stop = rx.clone();
                    tokio::spawn(async move {
                        engine
                            .serve_ssh_consumer_conn(current, stop, CONN_LIMITS)
                            .await;
                        drop(permit);
                    });
                }
            });
        }
        Ok((tx, endpoint))
    }

    /// A fresh `<base>-<random>` pipe name for this activation.
    #[cfg(windows)]
    fn next_relay_pipe_name(&self) -> String {
        #[cfg(test)]
        if let Some(forced) = self
            .ssh_relay
            .pipe_name_override
            .lock()
            .expect("ssh relay lock")
            .take()
        {
            return forced;
        }
        super::win_pipe::activation_pipe_name(&super::win_pipe::pipe_name(&self.config.data_dir))
    }

    async fn serve_ssh_consumer_conn<S: AsyncRead + AsyncWrite + Unpin + Send>(
        self: Arc<Self>,
        mut stream: S,
        mut stop: tokio::sync::watch::Receiver<bool>,
        limits: ConnLimits,
    ) {
        let n = self.ssh_relay.next_conn.fetch_add(1, Ordering::SeqCst) + 1;
        let mut conn = ConsumerConn {
            conn_id: format!("sshc-{}-{n}", self.instance_id),
            seq: 0,
            routes: HashMap::new(),
            participants: BTreeSet::new(),
            contacted: BTreeSet::new(),
            sign_budget: limits.sign,
            local: None,
        };
        // EOF, an idle or stalled client, an oversized frame, a slow reader, and stopping the
        // listener all end here: the in-flight request is dropped (cancelled) and every
        // contacted provider gets `Close`.
        loop {
            if *stop.borrow() {
                break;
            }
            let served = tokio::select! {
                _ = stop.changed() => None,
                r = async {
                    let msg = match proto::read_msg_timed(&mut stream, limits.idle, limits.frame).await {
                        Ok(Some(m)) => m,
                        _ => return None,
                    };
                    let reply = self.ssh_consumer_handle(&mut conn, &msg).await;
                    tokio::time::timeout(limits.frame, proto::write_msg(&mut stream, &reply))
                        .await
                        .ok()?
                        .ok()
                } => r,
            };
            if served.is_none() {
                break;
            }
        }
        drop(stream);
        conn.local = None;
        let mut close_to = conn.contacted;
        close_to.extend(conn.participants);
        for node in close_to {
            let frame = MeshFrame::SshAgentClose {
                conn_id: conn.conn_id.clone(),
            };
            let engine = Arc::clone(&self);
            tokio::spawn(async move {
                let _ = engine
                    .ssh_relay_send(&node, frame, Duration::from_secs(5))
                    .await;
            });
        }
    }

    /// Send a relay frame to `node_id` if it is online; `None` on offline / timeout / error or
    /// when the peer at its address cannot prove `node_id` in the mTLS handshake.
    async fn ssh_relay_send(
        &self,
        node_id: &str,
        frame: MeshFrame,
        timeout: Duration,
    ) -> Option<MeshFrame> {
        let srv = self
            .store
            .list_servers()
            .ok()?
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(node_id))?;
        let addr = self.peer_mesh_addr(&srv.id)?;
        tokio::time::timeout(
            timeout,
            self.mesh.send_frame_to_node(&addr, Some(node_id), &frame),
        )
        .await
        .ok()?
        .ok()
    }

    async fn ssh_relay_msg(
        &self,
        conn_id: &str,
        seq: u64,
        node_id: &str,
        msg: &[u8],
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        let frame = MeshFrame::SshAgentRelay {
            conn_id: conn_id.to_string(),
            seq,
            msg: msg.to_vec(),
        };
        match self.ssh_relay_send(node_id, frame, timeout).await? {
            MeshFrame::SshAgentRelayResult {
                conn_id: c,
                seq: s,
                msg,
            } if c == conn_id
                && s == seq
                && !msg.is_empty()
                && msg.len() <= proto::MAX_AGENT_MSG =>
            {
                Some(msg)
            }
            _ => None,
        }
    }

    async fn ssh_local_roundtrip(
        &self,
        conn: &mut ConsumerConn,
        msg: &[u8],
        timeout: Duration,
    ) -> Option<Vec<u8>> {
        if !self.local_cred_available(DynamicCredentialKind::SshAgent) {
            return None;
        }
        let path = self.local_ssh_agent_path()?;
        let fut = async {
            if conn.local.is_none() {
                conn.local = Some(agent::connect(&path).await.ok()?);
            }
            agent::roundtrip(conn.local.as_mut()?, msg).await.ok()
        };
        let res = tokio::time::timeout(timeout, fut).await.ok().flatten();
        if res.is_none() {
            conn.local = None;
        }
        res
    }

    fn online_ssh_providers(&self) -> Vec<String> {
        let servers = self.store.list_servers().unwrap_or_default();
        let guard = self.user_settings.read().expect("user_settings lock");
        self.ssh_remote_providers(&guard.doc, &servers)
    }

    async fn ssh_consumer_handle(&self, conn: &mut ConsumerConn, msg: &[u8]) -> Vec<u8> {
        if !self.ssh_consumer_active() {
            return proto::failure();
        }
        conn.seq += 1;
        let seq = conn.seq;
        match proto::msg_type(msg) {
            Some(proto::SSH_AGENTC_REQUEST_IDENTITIES) if msg.len() == 1 => {
                self.ssh_consumer_identities(conn, seq, msg).await
            }
            Some(proto::SSH_AGENTC_SIGN_REQUEST) => self.ssh_consumer_sign(conn, seq, msg).await,
            Some(proto::SSH_AGENTC_EXTENSION)
                if proto::extension_name(msg).as_deref() == Some(proto::EXT_SESSION_BIND) =>
            {
                self.ssh_consumer_session_bind(conn, seq, msg).await
            }
            _ => self
                .ssh_local_roundtrip(conn, msg, SIGN_TIMEOUT)
                .await
                .unwrap_or_else(proto::failure),
        }
    }

    /// Fan `msg` out to `providers` concurrently, each bounded by `timeout`. Callers record the
    /// providers in `ConsumerConn::contacted` before awaiting this.
    async fn ssh_fan_out(
        &self,
        conn_id: &str,
        seq: u64,
        msg: &[u8],
        providers: &[String],
        timeout: Duration,
    ) -> Vec<(String, Option<Vec<u8>>)> {
        let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
            return Vec::new();
        };
        let mut set = tokio::task::JoinSet::new();
        for (idx, node) in providers.iter().enumerate() {
            let engine = Arc::clone(&engine);
            let node = node.clone();
            let conn_id = conn_id.to_string();
            let msg = msg.to_vec();
            set.spawn(async move {
                let r = engine
                    .ssh_relay_msg(&conn_id, seq, &node, &msg, timeout)
                    .await;
                (idx, node, r)
            });
        }
        let mut out = Vec::new();
        while let Some(Ok(r)) = set.join_next().await {
            out.push(r);
        }
        out.sort_by_key(|(idx, _, _)| *idx);
        out.into_iter().map(|(_, n, r)| (n, r)).collect()
    }

    async fn ssh_consumer_identities(
        &self,
        conn: &mut ConsumerConn,
        seq: u64,
        msg: &[u8],
    ) -> Vec<u8> {
        let providers = self.online_ssh_providers();
        conn.contacted.extend(providers.iter().cloned());
        let conn_id = conn.conn_id.clone();
        let (local, remote) = tokio::join!(
            self.ssh_local_roundtrip(conn, msg, IDENTITIES_TIMEOUT),
            self.ssh_fan_out(&conn_id, seq, msg, &providers, IDENTITIES_TIMEOUT)
        );
        let mut seen: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut ids = Vec::new();
        // Header: u32 length + type byte + u32 count.
        let mut size = 9;
        conn.routes.clear();
        if let Some(ans) = local.as_deref().and_then(proto::parse_identities_answer) {
            for (blob, comment) in ans {
                if seen.insert(blob.clone())
                    && push_identity_capped(&mut ids, &mut size, blob.clone(), comment)
                {
                    conn.routes.insert(blob, Route::Local);
                }
            }
        }
        for (node, reply) in remote {
            let Some(ans) = reply.as_deref().and_then(proto::parse_identities_answer) else {
                continue;
            };
            conn.participants.insert(node.clone());
            for (blob, comment) in ans {
                if seen.insert(blob.clone())
                    && push_identity_capped(&mut ids, &mut size, blob.clone(), comment)
                {
                    conn.routes.insert(blob, Route::Node(node.clone()));
                }
            }
        }
        proto::build_identities_answer(&ids)
    }

    async fn ssh_consumer_sign(&self, conn: &mut ConsumerConn, seq: u64, msg: &[u8]) -> Vec<u8> {
        let Some(blob) = proto::sign_request_key_blob(msg) else {
            return proto::failure();
        };
        let is_sig = |r: &Option<Vec<u8>>| {
            r.as_deref().and_then(proto::msg_type) == Some(proto::SSH_AGENT_SIGN_RESPONSE)
        };
        match conn.routes.get(&blob).cloned() {
            Some(Route::Local) => self
                .ssh_local_roundtrip(conn, msg, SIGN_TIMEOUT)
                .await
                .unwrap_or_else(proto::failure),
            Some(Route::Node(node)) => {
                // The route was cached when the key was listed; the provider may have gone
                // offline or dropped the relay capability since.
                if !self.online_ssh_providers().contains(&node) {
                    return proto::failure();
                }
                conn.contacted.insert(node.clone());
                let conn_id = conn.conn_id.clone();
                self.ssh_relay_msg(&conn_id, seq, &node, msg, SIGN_TIMEOUT)
                    .await
                    .unwrap_or_else(proto::failure)
            }
            None => {
                // Unknown key: try local then each provider, all within one sign budget so
                // fallbacks never stack up to N × 60 s.
                let deadline = tokio::time::Instant::now() + conn.sign_budget;
                let local = self.ssh_local_roundtrip(conn, msg, conn.sign_budget).await;
                if is_sig(&local) {
                    return local.unwrap_or_else(proto::failure);
                }
                let conn_id = conn.conn_id.clone();
                for node in self.online_ssh_providers() {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    conn.contacted.insert(node.clone());
                    let r = self.ssh_relay_msg(&conn_id, seq, &node, msg, left).await;
                    if is_sig(&r) {
                        conn.participants.insert(node.clone());
                        conn.routes.insert(blob, Route::Node(node));
                        return r.unwrap_or_else(proto::failure);
                    }
                }
                proto::failure()
            }
        }
    }

    async fn ssh_consumer_session_bind(
        &self,
        conn: &mut ConsumerConn,
        seq: u64,
        msg: &[u8],
    ) -> Vec<u8> {
        let online = self.online_ssh_providers();
        let targets: Vec<String> = if conn.participants.is_empty() {
            online
        } else {
            online
                .into_iter()
                .filter(|n| conn.participants.contains(n))
                .collect()
        };
        conn.contacted.extend(targets.iter().cloned());
        let conn_id = conn.conn_id.clone();
        let (local, remote) = tokio::join!(
            self.ssh_local_roundtrip(conn, msg, IDENTITIES_TIMEOUT),
            self.ssh_fan_out(&conn_id, seq, msg, &targets, IDENTITIES_TIMEOUT)
        );
        let mut ok = matches!(local.as_deref(), Some([proto::SSH_AGENT_SUCCESS]));
        for (node, r) in remote {
            if r.as_deref() == Some(&[proto::SSH_AGENT_SUCCESS]) {
                ok = true;
                conn.participants.insert(node);
            }
        }
        if ok {
            proto::success()
        } else {
            proto::failure()
        }
    }
}
#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use tmate_domain::{
        DynamicCredSetting, DynamicCredentialKind, HlcTimestamp, LwwStamp, NodeCredPresence,
        ServerCapabilities, ServerRecord, ServerStatus, SharedUserSettingsPatch, SshHostKeyMapping,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{ConnLimits, ConsumerConn};
    use crate::ssh_relay::{SIGN_TIMEOUT, inject, proto};
    use crate::{DaemonConfig, TmatedEngine};

    #[cfg(unix)]
    type Client = tokio::net::UnixStream;
    #[cfg(windows)]
    type Client = tokio::net::windows::named_pipe::NamedPipeClient;

    async fn connect(path: &Path) -> Client {
        #[cfg(unix)]
        {
            tokio::net::UnixStream::connect(path).await.unwrap()
        }
        #[cfg(windows)]
        {
            // ERROR_PIPE_BUSY: the listener is between instances.
            for _ in 0..100 {
                match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
                    Ok(c) => return c,
                    Err(e) if e.raw_os_error() == Some(231) => {
                        tokio::time::sleep(Duration::from_millis(20)).await
                    }
                    Err(e) => panic!("open {}: {e}", path.display()),
                }
            }
            panic!("relay pipe stayed busy")
        }
    }

    /// An agent that accepts connections and never answers.
    fn hanging_agent(dir: &Path) -> PathBuf {
        #[cfg(unix)]
        {
            let path = dir.join("hang.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((s, _)) = listener.accept().await {
                    held.push(s);
                }
            });
            path
        }
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let name = format!(
                r"\\.\pipe\tmate-test-hang-{}",
                dir.file_name().unwrap().to_string_lossy()
            );
            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)
                .unwrap();
            let next_name = name.clone();
            tokio::spawn(async move {
                let mut held = Vec::new();
                while server.connect().await.is_ok() {
                    let next = ServerOptions::new().create(&next_name).unwrap();
                    held.push(std::mem::replace(&mut server, next));
                }
            });
            PathBuf::from(name)
        }
    }

    thread_local! {
        static LAUNCH_SEAM: std::cell::RefCell<Option<LaunchHook>> =
            const { std::cell::RefCell::new(None) };
    }

    type LaunchHook = Box<dyn FnMut(LaunchStage)>;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum LaunchStage {
        /// After the relay snapshot, before the pane dir is materialized.
        Snapshot,
        /// After materialization, right before `SSH_AUTH_SOCK` is written into the pane env.
        EnvCommit,
    }

    /// Test seam inside `ssh_relay_launch_env`'s critical section.
    pub(super) fn launch_seam(stage: LaunchStage) {
        LAUNCH_SEAM.with(|h| {
            if let Some(f) = h.borrow_mut().as_mut() {
                f(stage);
            }
        });
    }

    /// Switch the relay on with one online, relay-capable provider `node` that has no mesh
    /// address, so every frame sent to it fails fast; the local agent is unavailable.
    fn enable_with_provider(engine: &TmatedEngine, node: &str) {
        let me = engine.node_id.clone();
        {
            let mut guard = engine.user_settings.write().unwrap();
            guard.doc.apply_patch(
                SharedUserSettingsPatch {
                    dynamic_creds: [(
                        DynamicCredentialKind::SshAgent,
                        DynamicCredSetting {
                            enabled: true,
                            ..Default::default()
                        },
                    )]
                    .into(),
                    ..Default::default()
                },
                stamp(&me, 500),
            );
        }
        publish(engine, node, &[("github.com", "key-x")]);
        put_server(engine, node, true, true);
        engine.set_local_cred_availability_override(DynamicCredentialKind::SshAgent, Some(false));
    }

    fn test_conn(sign_budget: Duration) -> ConsumerConn {
        ConsumerConn {
            conn_id: "sshc-test-1".into(),
            seq: 0,
            routes: HashMap::new(),
            participants: BTreeSet::new(),
            contacted: BTreeSet::new(),
            sign_budget,
            local: None,
        }
    }

    fn sign_req(blob: &[u8]) -> Vec<u8> {
        let mut m = vec![proto::SSH_AGENTC_SIGN_REQUEST];
        for s in [blob, b"data".as_slice()] {
            m.extend_from_slice(&(s.len() as u32).to_be_bytes());
            m.extend_from_slice(s);
        }
        m.extend_from_slice(&0u32.to_be_bytes());
        m
    }

    async fn engine(dir: &std::path::Path) -> std::sync::Arc<TmatedEngine> {
        TmatedEngine::initialize(DaemonConfig {
            data_dir: dir.join("d"),
            config_dir: dir.join("c"),
            ipc_endpoint: dir.join("t.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("cons".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .unwrap()
    }

    fn stamp(node: &str, wall_ms: i64) -> LwwStamp {
        LwwStamp::new(
            HlcTimestamp {
                wall_ms,
                logical: 0,
                node_id: node.to_string(),
            },
            node.to_string(),
            "test",
        )
    }

    fn publish(engine: &TmatedEngine, node: &str, keys: &[(&str, &str)]) {
        let presence = NodeCredPresence {
            available: [(DynamicCredentialKind::SshAgent, true)].into(),
            ssh_host_keys: keys
                .iter()
                .map(|(h, k)| SshHostKeyMapping {
                    host_pattern: h.to_string(),
                    public_key: k.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut guard = engine.user_settings.write().unwrap();
        guard.doc.set_node_presence(presence, stamp(node, 1000));
    }

    fn put_server(engine: &TmatedEngine, node: &str, online: bool, relay_cap: bool) {
        engine
            .store
            .upsert_server(&ServerRecord {
                id: node.to_string(),
                node_id: Some(node.to_string()),
                display_name: node.to_string(),
                status: if online {
                    ServerStatus::Online
                } else {
                    ServerStatus::Offline
                },
                capabilities: ServerCapabilities {
                    mesh_capabilities: if relay_cap {
                        vec![tmate_domain::MESH_CAP_SSH_AGENT_RELAY.to_string()]
                    } else {
                        Vec::new()
                    },
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
    }

    fn mapped(engine: &TmatedEngine) -> Vec<(String, String)> {
        engine
            .ssh_relay_mappings()
            .into_iter()
            .map(|m| (m.host_pattern, m.public_key))
            .collect()
    }

    fn pair(h: &str, k: &str) -> (String, String) {
        (h.to_string(), k.to_string())
    }

    #[tokio::test]
    async fn only_online_relay_capable_providers_activate_and_feed_pane_mappings() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        engine.set_local_cred_availability_override(DynamicCredentialKind::SshAgent, Some(true));
        {
            let me = engine.node_id.clone();
            let mut guard = engine.user_settings.write().unwrap();
            guard.doc.apply_patch(
                SharedUserSettingsPatch {
                    dynamic_creds: [(
                        DynamicCredentialKind::SshAgent,
                        DynamicCredSetting {
                            enabled: true,
                            preferred_node_id: Some("node-pref".into()),
                            ..Default::default()
                        },
                    )]
                    .into(),
                    ..Default::default()
                },
                stamp(&me, 500),
            );
        }
        publish(&engine, "node-pref", &[("github.com", "key-pref")]);
        publish(
            &engine,
            "node-other",
            &[("github.com", "key-other"), ("gitlab.com", "key-gl")],
        );
        publish(&engine, "node-old", &[("bitbucket.org", "key-old")]);

        // Local agent, no usable remote provider: stay native, no socket.
        assert!(!engine.ssh_consumer_should_be_active());
        engine.set_local_cred_availability_override(DynamicCredentialKind::SshAgent, Some(false));
        // No local agent and still no usable remote provider: nothing to inject either.
        assert!(!engine.ssh_consumer_should_be_active());

        // A peer without the relay capability never qualifies, even when online.
        put_server(&engine, "node-old", true, false);
        assert!(!engine.ssh_consumer_should_be_active());
        assert!(mapped(&engine).is_empty());

        put_server(&engine, "node-pref", true, true);
        put_server(&engine, "node-other", true, true);
        assert!(engine.ssh_consumer_should_be_active());
        assert_eq!(
            mapped(&engine),
            vec![pair("github.com", "key-pref"), pair("gitlab.com", "key-gl")]
        );

        // Preferred provider goes offline: its key must not pin github.com any more.
        put_server(&engine, "node-pref", false, true);
        assert_eq!(
            mapped(&engine),
            vec![
                pair("github.com", "key-other"),
                pair("gitlab.com", "key-gl")
            ]
        );

        put_server(&engine, "node-other", false, true);
        assert!(!engine.ssh_consumer_should_be_active());
        assert!(mapped(&engine).is_empty());
    }

    #[tokio::test]
    async fn stopping_the_listener_ends_connections_blocked_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let (stop, sock) = engine.start_ssh_consumer_listener().unwrap();
        let mut client = connect(&sock).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(true).unwrap();
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(3), client.read(&mut buf))
            .await
            .expect("accepted connection must be closed when the listener stops");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    }

    /// Serve one in-memory client that first sends `prefix`; returns whether the relay closed
    /// the connection within `within`.
    async fn closes_within(
        engine: &Arc<TmatedEngine>,
        limits: ConnLimits,
        prefix: &[u8],
        within: Duration,
    ) -> bool {
        let (mut client, server) = tokio::io::duplex(1024);
        let (_stop_tx, stop) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(Arc::clone(engine).serve_ssh_consumer_conn(server, stop, limits));
        client.write_all(prefix).await.unwrap();
        tokio::time::timeout(within, task).await.is_ok()
    }

    #[tokio::test]
    async fn idle_stalled_and_oversized_clients_are_disconnected() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let short = Duration::from_millis(150);
        let long = Duration::from_secs(60);
        let limits = |idle, frame| ConnLimits {
            idle,
            frame,
            sign: SIGN_TIMEOUT,
        };
        let wait = Duration::from_secs(5);
        assert!(
            closes_within(&engine, limits(short, long), &[], wait).await,
            "idle client"
        );
        assert!(
            closes_within(&engine, limits(long, short), &[0, 0, 0, 8, 11], wait).await,
            "client stalled mid-frame"
        );
        let oversized = ((proto::MAX_AGENT_MSG + 1) as u32).to_be_bytes();
        assert!(
            closes_within(&engine, limits(long, long), &oversized, wait).await,
            "frame above 256 KiB"
        );
        // Control: a connected, quiet client inside its limits is kept.
        assert!(!closes_within(&engine, limits(long, long), &[], Duration::from_millis(500)).await);
    }

    #[tokio::test]
    async fn providers_are_recorded_for_close_before_any_request_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        enable_with_provider(&engine, "node-x");
        engine.ssh_relay.consumer.lock().unwrap().active = true;

        let mut conn = test_conn(SIGN_TIMEOUT);
        let reply = engine
            .ssh_consumer_handle(&mut conn, &[proto::SSH_AGENTC_REQUEST_IDENTITIES])
            .await;
        assert_eq!(proto::parse_identities_answer(&reply), Some(Vec::new()));
        assert!(conn.participants.is_empty(), "node-x never answered");
        assert!(
            conn.contacted.contains("node-x"),
            "a provider that never answered must still get Close"
        );

        let mut conn = test_conn(SIGN_TIMEOUT);
        let reply = engine.ssh_consumer_handle(&mut conn, &sign_req(b"k")).await;
        assert_eq!(reply, proto::failure());
        assert!(conn.contacted.contains("node-x"));
    }

    #[tokio::test]
    async fn unknown_key_sign_fallbacks_share_one_total_budget() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        enable_with_provider(&engine, "node-x");
        engine.ssh_relay.consumer.lock().unwrap().active = true;
        // A local agent that never answers eats the whole budget…
        engine.set_local_ssh_agent_path(Some(hanging_agent(dir.path())));
        engine.set_local_cred_availability_override(DynamicCredentialKind::SshAgent, Some(true));

        let mut conn = test_conn(Duration::from_millis(300));
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            engine.ssh_consumer_handle(&mut conn, &sign_req(b"k")),
        )
        .await
        .expect("sign must finish within its budget, not 60 s per fallback");
        assert_eq!(reply, proto::failure());
        // …so no provider gets a fresh 60 s after it.
        assert!(!conn.contacted.contains("node-x"), "{:?}", conn.contacted);
    }

    #[tokio::test]
    async fn launch_env_points_panes_at_the_relay_only_while_it_listens() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        enable_with_provider(&engine, "node-x");
        engine.reconcile_ssh_relay().await;
        assert!(engine.ssh_consumer_active());
        let sock = engine.ssh_relay_sock_path().to_string_lossy().to_string();

        let mut env = BTreeMap::from([
            ("PATH".to_string(), "base".to_string()),
            ("SSH_AUTH_SOCK".to_string(), "user-agent".to_string()),
        ]);
        engine.ssh_relay_launch_env("pane-1", &mut env);
        assert_eq!(env["SSH_AUTH_SOCK"], sock);
        assert_eq!(env["TMATE_ORIG_SSH_AUTH_SOCK"], "user-agent");
        #[cfg(windows)]
        {
            assert_eq!(env["PATH"], "base", "Windows never reroutes PATH");
            assert!(Path::new(&env["TMATE_SSH_CONFIG"]).is_file());
            assert!(!env.contains_key("TMATE_SSH_BIN_DIR"));
        }
        #[cfg(unix)]
        assert!(env["PATH"].ends_with(":base"));

        // Provider gone: the relay stops and new panes keep the user's own agent.
        put_server(&engine, "node-x", false, true);
        engine.reconcile_ssh_relay().await;
        assert!(!engine.ssh_consumer_active());
        let mut env = BTreeMap::from([("SSH_AUTH_SOCK".to_string(), "user-agent".to_string())]);
        engine.ssh_relay_launch_env("pane-2", &mut env);
        assert_eq!(env["SSH_AUTH_SOCK"], "user-agent");
        #[cfg(windows)]
        {
            let mut gone = false;
            for _ in 0..40 {
                if !super::super::win_pipe::pipe_exists(Path::new(&sock)) {
                    gone = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(gone, "relay pipe disappears when switched off");
        }
    }

    #[tokio::test]
    async fn launch_injects_only_the_exact_listening_endpoint_never_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let base = engine.ssh_relay_sock_path();
        let set = |active: bool, ep: Option<&str>| {
            let mut h = engine.ssh_relay.consumer.lock().unwrap();
            h.active = active;
            h.endpoint = ep.map(PathBuf::from);
        };
        // Torn states a launch could observe if `active` and `endpoint` were read separately.
        for (active, ep) in [(true, None), (false, Some("ep-1"))] {
            set(active, ep);
            let mut env = BTreeMap::new();
            engine.ssh_relay_launch_env("pane-1", &mut env);
            assert!(
                !env.contains_key("SSH_AUTH_SOCK"),
                "{active} {ep:?}: {env:?}"
            );
        }
        set(true, Some("ep-2"));
        let mut env = BTreeMap::new();
        engine.ssh_relay_launch_env("pane-1", &mut env);
        assert_eq!(env["SSH_AUTH_SOCK"], "ep-2");
        assert_ne!(Path::new(&env["SSH_AUTH_SOCK"]), base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn launches_racing_relay_toggles_never_see_a_torn_state() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        enable_with_provider(&engine, "node-x");
        let base = engine.ssh_relay_sock_path().to_string_lossy().to_string();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let launcher = {
            let (engine, stop) = (Arc::clone(&engine), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut env = BTreeMap::new();
                    engine.ssh_relay_launch_env("pane-r", &mut env);
                    if let Some(s) = env.remove("SSH_AUTH_SOCK") {
                        seen.push(s);
                    }
                }
                seen
            })
        };
        let mut endpoints = Vec::new();
        for i in 0..20 {
            put_server(&engine, "node-x", i % 2 == 0, true);
            engine.reconcile_ssh_relay().await;
            if let Some(ep) = engine.ssh_relay.consumer.lock().unwrap().endpoint.clone() {
                endpoints.push(ep.to_string_lossy().to_string());
            }
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let seen = launcher.join().unwrap();
        for s in &seen {
            // Windows listens on a fresh per-activation pipe, never the base name; Unix listens
            // on the fixed base socket itself.
            #[cfg(windows)]
            assert_ne!(s, &base, "the never-listened base is never injected");
            #[cfg(unix)]
            assert_eq!(s, &base, "Unix injects the fixed listening socket");
            assert!(
                endpoints.contains(s),
                "{s} was not an activation's endpoint"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_off_racing_a_launch_never_leaves_a_rebuilt_pane_dir_or_a_closed_endpoint() {
        for stage in [LaunchStage::Snapshot, LaunchStage::EnvCommit] {
            let dir = tempfile::tempdir().unwrap();
            let engine = engine(dir.path()).await;
            enable_with_provider(&engine, "node-x");
            engine.reconcile_ssh_relay().await;
            assert!(engine.ssh_consumer_active());
            let live = engine
                .ssh_relay
                .consumer
                .lock()
                .unwrap()
                .endpoint
                .clone()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let raced = Arc::new(std::sync::Mutex::new(None));
            {
                let (engine, raced, rt) = (
                    Arc::clone(&engine),
                    Arc::clone(&raced),
                    tokio::runtime::Handle::current(),
                );
                LAUNCH_SEAM.with(|h| {
                    *h.borrow_mut() = Some(Box::new(move |at| {
                        if at != stage {
                            return;
                        }
                        // Switch off here and give it every chance to commit first.
                        put_server(&engine, "node-x", false, true);
                        let (engine, rt, done_tx) =
                            (Arc::clone(&engine), rt.clone(), done_tx.clone());
                        let off = std::thread::spawn(move || {
                            rt.block_on(engine.reconcile_ssh_relay());
                            let _ = done_tx.send(());
                        });
                        let waited = done_rx.recv_timeout(Duration::from_millis(500));
                        *raced.lock().unwrap() = Some((off, waited));
                    }));
                });
            }
            let mut env = BTreeMap::new();
            engine.ssh_relay_launch_env("pane-z", &mut env);
            LAUNCH_SEAM.with(|h| *h.borrow_mut() = None);
            let (off, waited) = raced.lock().unwrap().take().expect("off was raced in");
            assert_eq!(
                waited,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout),
                "{stage:?}: off committed inside the launch critical section"
            );
            off.join().unwrap();
            assert!(!engine.ssh_consumer_active());
            assert_eq!(
                env.get("SSH_AUTH_SOCK"),
                Some(&live),
                "{stage:?}: launch preceding the off hands out only the endpoint live then"
            );
            assert!(
                !inject::pane_ssh_dir(&engine.config.data_dir, "pane-z").exists(),
                "{stage:?}: an off racing the launch left a rebuilt pane ssh dir"
            );
            // Once the off has committed, a launch never hands out the closed endpoint.
            let mut after = BTreeMap::new();
            engine.ssh_relay_launch_env("pane-y", &mut after);
            assert!(!after.contains_key("SSH_AUTH_SOCK"), "{stage:?}: {after:?}");
            assert!(!inject::pane_ssh_dir(&engine.config.data_dir, "pane-y").exists());
        }
    }

    #[tokio::test]
    async fn a_daemon_that_never_activates_still_restores_old_relay_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        assert!(!engine.ssh_consumer_active());
        let store = engine.cred_proxy_state.read().unwrap();
        #[cfg(windows)]
        {
            let script = store.render_dotenv_pwsh_script();
            assert!(
                script.contains(&format!("StartsWith('{}'", engine.ssh_relay_sock_prefix())),
                "{script}"
            );
            assert!(!script.contains("$env:SSH_AUTH_SOCK = '"), "{script}");
        }
        #[cfg(unix)]
        {
            let script = store.render_dotenv_shell_script();
            assert!(script.contains(&*engine.ssh_relay_sock_path().to_string_lossy()));
            assert!(!script.contains("export SSH_AUTH_SOCK='"), "{script}");
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn relay_pipe_is_owner_only_and_a_second_owner_cannot_start() {
        use std::os::windows::io::AsRawHandle;

        use super::super::win_pipe;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        let (stop, name) = engine.start_ssh_consumer_listener().unwrap();
        assert!(
            name.to_string_lossy()
                .starts_with(&engine.ssh_relay_sock_prefix())
        );
        let client = connect(&name).await;
        let sid = win_pipe::current_user_sid().unwrap();
        let sddl = win_pipe::handle_owner_and_dacl_sddl(client.as_raw_handle() as _).unwrap();
        let tok = win_pipe::sddl_sid_token(&sid).unwrap();
        assert_eq!(sddl, format!("O:{tok}D:P(A;;FA;;;{tok})"));
        *engine.ssh_relay.pipe_name_override.lock().unwrap() =
            Some(name.to_string_lossy().to_string());
        assert!(
            engine.start_ssh_consumer_listener().is_err(),
            "a second listener must not join an existing pipe"
        );
        stop.send(true).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn squatted_pipe_name_keeps_the_relay_off_and_injects_nothing() {
        use tokio::net::windows::named_pipe::ServerOptions;
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        enable_with_provider(&engine, "node-x");
        assert!(engine.ssh_consumer_should_be_active());
        let name = format!("{}squatted", engine.ssh_relay_sock_prefix());
        let _squatter = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap();
        *engine.ssh_relay.pipe_name_override.lock().unwrap() = Some(name);
        engine.reconcile_ssh_relay().await;
        assert!(!engine.ssh_consumer_active());
        let mut env = BTreeMap::new();
        engine.ssh_relay_launch_env("pane-1", &mut env);
        assert!(!env.contains_key("SSH_AUTH_SOCK"), "{env:?}");
    }

    #[cfg(windows)]
    async fn wait_pipe_gone(name: &Path) -> bool {
        for _ in 0..40 {
            if !super::super::win_pipe::pipe_exists(name) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// Off → on never reuses the released name: a pane still holding the old one cannot reach a
    /// later activation by accident (same-user squatting is outside the pipe's boundary).
    #[cfg(windows)]
    #[tokio::test]
    async fn each_activation_listens_on_a_fresh_pipe_name() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path()).await;
        enable_with_provider(&engine, "node-x");
        engine.reconcile_ssh_relay().await;
        let first = engine.ssh_relay_sock_path();
        let _c = connect(&first).await;

        put_server(&engine, "node-x", false, true);
        engine.reconcile_ssh_relay().await;
        assert!(!engine.ssh_consumer_active());
        assert!(wait_pipe_gone(&first).await, "old pipe released");
        assert_ne!(
            engine.ssh_relay_sock_path(),
            first,
            "nothing keeps handing out a released name"
        );
        put_server(&engine, "node-x", true, true);
        engine.reconcile_ssh_relay().await;
        assert!(engine.ssh_consumer_active());
        let second = engine.ssh_relay_sock_path();
        assert_ne!(first, second, "a new activation needs a new name");
        assert!(super::super::win_pipe::pipe_exists(&second));
        assert!(!super::super::win_pipe::pipe_exists(&first));
        let _c2 = connect(&second).await;
        let suffix = |p: &Path| {
            p.to_string_lossy()
                .strip_prefix(&engine.ssh_relay_sock_prefix())
                .map(str::len)
        };
        assert_eq!(suffix(&second), Some(24), "96 random bits");
        let script = engine
            .cred_proxy_state
            .read()
            .unwrap()
            .render_dotenv_pwsh_script();
        assert!(script.contains(&*second.to_string_lossy()));
        assert!(
            script.contains(&format!("StartsWith('{}'", engine.ssh_relay_sock_prefix())),
            "shells treat every activation's pipe as ours"
        );

        // A pane launched from one that still holds the older name keeps it as ours, not as
        // the user's original agent to restore later.
        let mut env = BTreeMap::from([(
            "SSH_AUTH_SOCK".to_string(),
            first.to_string_lossy().to_uppercase(),
        )]);
        engine.ssh_relay_launch_env("pane-3", &mut env);
        assert!(!env.contains_key("TMATE_ORIG_SSH_AUTH_SOCK"), "{env:?}");
        assert_eq!(env["SSH_AUTH_SOCK"], second.to_string_lossy());
    }
}
