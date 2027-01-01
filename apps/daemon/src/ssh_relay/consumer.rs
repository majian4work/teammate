#![cfg_attr(not(unix), allow(dead_code))]

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::time::Duration;

use tmate_domain::{DynamicCredentialKind, SshHostKeyMapping};
use tmate_protocol::MeshFrame;

use super::{IDENTITIES_TIMEOUT, SIGN_TIMEOUT, agent, inject, proto};
use crate::TmatedEngine;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Route {
    Local,
    Node(String),
}

/// State of one local client connection on the aggregating socket.
struct ConsumerConn {
    conn_id: String,
    seq: u64,
    routes: HashMap<Vec<u8>, Route>,
    participants: BTreeSet<String>,
    local: Option<agent::AgentStream>,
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
        if !cfg!(unix) {
            return false;
        }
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
        let sock = self.ssh_relay_sock_path();
        if active && !was_active {
            match self.start_ssh_consumer_listener() {
                Ok(tx) => {
                    let mut h = self.ssh_relay.consumer.lock().expect("ssh relay lock");
                    h.shutdown = Some(tx);
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to start SSH agent relay socket");
                    return;
                }
            }
        } else if !active && was_active {
            if let Some(tx) = self
                .ssh_relay
                .consumer
                .lock()
                .expect("ssh relay lock")
                .shutdown
                .take()
            {
                let _ = tx.send(true);
            }
            if let Some(dir) = sock.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        {
            let mut h = self.ssh_relay.consumer.lock().expect("ssh relay lock");
            h.active = active;
            h.mappings = mappings.clone();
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
            let next_gen = {
                let mut proxy = self
                    .cred_proxy_state
                    .write()
                    .expect("cred proxy state lock");
                proxy.set_ssh_agent_relay(active.then(|| sock.to_string_lossy().to_string()));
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

    /// Launch-time env + pane ssh dir for a new local pane (Unix only).
    pub(crate) fn ssh_relay_launch_env(
        &self,
        pane_id: &str,
        env_vars: &mut std::collections::BTreeMap<String, String>,
    ) {
        if !cfg!(unix) {
            return;
        }
        let data_dir = &self.config.data_dir;
        let bin_dir = inject::pane_ssh_bin_dir(data_dir, pane_id);
        env_vars.insert(
            "TMATE_SSH_BIN_DIR".to_string(),
            bin_dir.to_string_lossy().to_string(),
        );
        let sock = self.ssh_relay_sock_path();
        let inherited = env_vars
            .get("SSH_AUTH_SOCK")
            .cloned()
            .or_else(|| std::env::var("SSH_AUTH_SOCK").ok())
            .filter(|s| !s.is_empty() && std::path::Path::new(s) != sock);
        if let Some(orig) = inherited {
            env_vars.insert("TMATE_ORIG_SSH_AUTH_SOCK".to_string(), orig);
        }
        if !self.ssh_consumer_active() {
            return;
        }
        let mappings = self
            .ssh_relay
            .consumer
            .lock()
            .expect("ssh relay lock")
            .mappings
            .clone();
        if inject::materialize_pane_ssh_dir(
            data_dir,
            pane_id,
            &mappings,
            dirs::home_dir().as_deref(),
        )
        .is_err()
        {
            return;
        }
        env_vars.insert(
            "SSH_AUTH_SOCK".to_string(),
            sock.to_string_lossy().to_string(),
        );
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

    #[cfg(unix)]
    fn start_ssh_consumer_listener(&self) -> std::io::Result<tokio::sync::watch::Sender<bool>> {
        use std::os::unix::fs::PermissionsExt;
        let sock = self.ssh_relay_sock_path();
        let dir = sock.parent().expect("sock dir").to_path_buf();
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock)?;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
        let engine = self
            .self_weak
            .get()
            .and_then(|w| w.upgrade())
            .ok_or_else(|| std::io::Error::other("engine not initialized"))?;
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let weak = Arc::downgrade(&engine);
        drop(engine);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let Some(engine) = weak.upgrade() else { break };
                        let stop = rx.clone();
                        tokio::spawn(async move {
                            engine.serve_ssh_consumer_conn(stream, stop).await;
                        });
                    }
                }
            }
        });
        Ok(tx)
    }

    #[cfg(not(unix))]
    fn start_ssh_consumer_listener(&self) -> std::io::Result<tokio::sync::watch::Sender<bool>> {
        Err(std::io::Error::other(
            "SSH agent relay consumer is Unix-only in this release",
        ))
    }

    #[cfg(unix)]
    async fn serve_ssh_consumer_conn(
        self: Arc<Self>,
        mut stream: tokio::net::UnixStream,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        let n = self.ssh_relay.next_conn.fetch_add(1, Ordering::SeqCst) + 1;
        let mut conn = ConsumerConn {
            conn_id: format!("sshc-{}-{n}", self.instance_id),
            seq: 0,
            routes: HashMap::new(),
            participants: BTreeSet::new(),
            local: None,
        };
        // Stopping the listener also ends accepted connections, including ones parked in a
        // read or waiting on a relayed reply.
        loop {
            if *stop.borrow() {
                break;
            }
            let served = tokio::select! {
                _ = stop.changed() => None,
                r = async {
                    let msg = match proto::read_msg(&mut stream).await {
                        Ok(Some(m)) => m,
                        _ => return None,
                    };
                    let reply = self.ssh_consumer_handle(&mut conn, &msg).await;
                    proto::write_msg(&mut stream, &reply).await.ok()
                } => r,
            };
            if served.is_none() {
                break;
            }
        }
        drop(stream);
        conn.local = None;
        for node in conn.participants {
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
            } if c == conn_id && s == seq && !msg.is_empty() => Some(msg),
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

    async fn ssh_consumer_identities(
        &self,
        conn: &mut ConsumerConn,
        seq: u64,
        msg: &[u8],
    ) -> Vec<u8> {
        let providers = self.online_ssh_providers();
        let conn_id = conn.conn_id.clone();
        let remote = async {
            let mut set = tokio::task::JoinSet::new();
            let Some(engine) = self.self_weak.get().and_then(|w| w.upgrade()) else {
                return Vec::new();
            };
            for (idx, node) in providers.iter().enumerate() {
                let engine = Arc::clone(&engine);
                let node = node.clone();
                let conn_id = conn_id.clone();
                let msg = msg.to_vec();
                set.spawn(async move {
                    let r = engine
                        .ssh_relay_msg(&conn_id, seq, &node, &msg, IDENTITIES_TIMEOUT)
                        .await;
                    (idx, node, r)
                });
            }
            let mut out = Vec::new();
            while let Some(Ok(r)) = set.join_next().await {
                out.push(r);
            }
            out.sort_by_key(|(idx, _, _)| *idx);
            out
        };
        let (local, remote) = tokio::join!(
            self.ssh_local_roundtrip(conn, msg, IDENTITIES_TIMEOUT),
            remote
        );
        let mut seen: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut ids = Vec::new();
        conn.routes.clear();
        if let Some(ans) = local.as_deref().and_then(proto::parse_identities_answer) {
            for (blob, comment) in ans {
                if seen.insert(blob.clone()) {
                    conn.routes.insert(blob.clone(), Route::Local);
                    ids.push((blob, comment));
                }
            }
        }
        for (_, node, reply) in remote {
            let Some(ans) = reply.as_deref().and_then(proto::parse_identities_answer) else {
                continue;
            };
            conn.participants.insert(node.clone());
            for (blob, comment) in ans {
                if seen.insert(blob.clone()) {
                    conn.routes.insert(blob.clone(), Route::Node(node.clone()));
                    ids.push((blob, comment));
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
                let conn_id = conn.conn_id.clone();
                self.ssh_relay_msg(&conn_id, seq, &node, msg, SIGN_TIMEOUT)
                    .await
                    .unwrap_or_else(proto::failure)
            }
            None => {
                let local = self.ssh_local_roundtrip(conn, msg, SIGN_TIMEOUT).await;
                if is_sig(&local) {
                    return local.unwrap_or_else(proto::failure);
                }
                let conn_id = conn.conn_id.clone();
                for node in self.online_ssh_providers() {
                    let r = self
                        .ssh_relay_msg(&conn_id, seq, &node, msg, SIGN_TIMEOUT)
                        .await;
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
        let mut ok = matches!(
            self.ssh_local_roundtrip(conn, msg, IDENTITIES_TIMEOUT)
                .await
                .as_deref(),
            Some([proto::SSH_AGENT_SUCCESS])
        );
        let conn_id = conn.conn_id.clone();
        for node in targets {
            let r = self
                .ssh_relay_msg(&conn_id, seq, &node, msg, IDENTITIES_TIMEOUT)
                .await;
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

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use tmate_domain::{
        DynamicCredSetting, DynamicCredentialKind, HlcTimestamp, LwwStamp, NodeCredPresence,
        ServerCapabilities, ServerRecord, ServerStatus, SharedUserSettingsPatch, SshHostKeyMapping,
    };
    use tokio::io::AsyncReadExt;

    use crate::{DaemonConfig, TmatedEngine};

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
        let stop = engine.start_ssh_consumer_listener().unwrap();
        let mut client = tokio::net::UnixStream::connect(engine.ssh_relay_sock_path())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.send(true).unwrap();
        let mut buf = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(3), client.read(&mut buf))
            .await
            .expect("accepted connection must be closed when the listener stops");
        assert_eq!(read.unwrap(), 0);
    }
}
