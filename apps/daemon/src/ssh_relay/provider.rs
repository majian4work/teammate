use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tmate_domain::DynamicCredentialKind;
use tmate_protocol::MeshFrame;

use super::{
    MAX_PROVIDER_CONNS_PER_PEER, PROVIDER_IDLE_CLOSE_MS, ProviderConn, SIGN_TIMEOUT, agent, now_ms,
    proto,
};
use crate::TmatedEngine;

impl TmatedEngine {
    pub(crate) fn ssh_provider_serving(&self) -> bool {
        self.user_settings
            .read()
            .expect("user_settings lock")
            .doc
            .dynamic_cred(DynamicCredentialKind::SshAgent)
            .is_some_and(|s| s.enabled)
            && self.local_cred_available(DynamicCredentialKind::SshAgent)
    }

    /// Handle one relayed agent message from an authenticated, paired peer.
    pub(crate) async fn handle_ssh_agent_relay_frame(
        &self,
        peer_node_id: &str,
        conn_id: String,
        seq: u64,
        msg: Vec<u8>,
    ) -> MeshFrame {
        let reply = self.ssh_provider_reply(peer_node_id, &conn_id, &msg).await;
        MeshFrame::SshAgentRelayResult {
            conn_id,
            seq,
            msg: reply,
        }
    }

    /// The consumer closed `conn_id`: drop its agent connection and remember the `Close`, so a
    /// `Relay` for it that arrives later (on another stream) never reopens one.
    pub(crate) fn handle_ssh_agent_close_frame(&self, peer_node_id: &str, conn_id: &str) {
        let key = (peer_node_id.to_string(), conn_id.to_string());
        let removed = {
            let mut map = self
                .ssh_relay
                .provider_conns
                .lock()
                .expect("ssh relay lock");
            self.ssh_relay
                .closed_conns
                .lock()
                .expect("ssh relay lock")
                .mark(key.clone(), now_ms());
            map.remove(&key)
        };
        if let Some(conn) = removed {
            conn.close();
        }
    }

    /// Drop a provider connection after a local failure; the consumer may retry on it.
    fn drop_provider_conn(&self, peer_node_id: &str, conn_id: &str) {
        let removed = self
            .ssh_relay
            .provider_conns
            .lock()
            .expect("ssh relay lock")
            .remove(&(peer_node_id.to_string(), conn_id.to_string()));
        if let Some(conn) = removed {
            conn.close();
        }
    }

    pub(crate) fn close_all_ssh_provider_conns(&self) {
        let drained: Vec<Arc<ProviderConn>> = self
            .ssh_relay
            .provider_conns
            .lock()
            .expect("ssh relay lock")
            .drain()
            .map(|(_, c)| c)
            .collect();
        for conn in drained {
            conn.close();
        }
    }

    fn provider_conn(&self, peer_node_id: &str, conn_id: &str) -> Option<Arc<ProviderConn>> {
        let map_arc = Arc::clone(&self.ssh_relay.provider_conns);
        let mut map = map_arc.lock().expect("ssh relay lock");
        let key = (peer_node_id.to_string(), conn_id.to_string());
        if let Some(c) = map.get(&key) {
            return Some(Arc::clone(c));
        }
        if self
            .ssh_relay
            .closed_conns
            .lock()
            .expect("ssh relay lock")
            .contains(&key, now_ms())
        {
            return None;
        }
        let per_peer = map.keys().filter(|(p, _)| p == peer_node_id).count();
        if per_peer >= MAX_PROVIDER_CONNS_PER_PEER {
            return None;
        }
        let conn = Arc::new(ProviderConn {
            stream: tokio::sync::Mutex::new(None),
            last_used_ms: now_ms().into(),
            closed: false.into(),
            cancel: tokio::sync::Notify::new(),
        });
        map.insert(key.clone(), Arc::clone(&conn));
        drop(map);
        // Idle reaper lives exactly as long as the connection; no background task otherwise.
        let weak = Arc::downgrade(&conn);
        let map_for_task = Arc::clone(&self.ssh_relay.provider_conns);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(
                    (PROVIDER_IDLE_CLOSE_MS / 4).max(10) as u64
                ))
                .await;
                let Some(c) = weak.upgrade() else { break };
                if now_ms() - c.last_used_ms.load(Ordering::SeqCst) < PROVIDER_IDLE_CLOSE_MS {
                    continue;
                }
                let mut map = map_for_task.lock().expect("ssh relay lock");
                if map.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &c)) {
                    map.remove(&key);
                    c.close();
                }
                break;
            }
        });
        Some(conn)
    }

    async fn ssh_provider_reply(&self, peer_node_id: &str, conn_id: &str, msg: &[u8]) -> Vec<u8> {
        if conn_id.is_empty() || conn_id.len() > 128 || !proto::is_relay_allowed(msg) {
            return proto::failure();
        }
        if !self.ssh_provider_serving() {
            self.close_all_ssh_provider_conns();
            return proto::failure();
        }
        let Some(path) = self.local_ssh_agent_path() else {
            return proto::failure();
        };
        let Some(conn) = self.provider_conn(peer_node_id, conn_id) else {
            return proto::failure();
        };
        conn.last_used_ms.store(now_ms(), Ordering::SeqCst);
        let cancelled = conn.cancel.notified();
        tokio::pin!(cancelled);
        cancelled.as_mut().enable();
        // The timeout covers waiting for the connection lock too.
        let fut = async {
            let mut guard = conn.stream.lock().await;
            // Re-validate after waiting: a request queued behind another one must not reach
            // the agent once the relay was switched off or this connection was closed.
            if conn.is_closed() || !self.ssh_provider_serving() {
                return Err(std::io::Error::other("ssh agent relay connection closed"));
            }
            let res = async {
                if guard.is_none() {
                    *guard = Some(agent::connect(&path).await?);
                }
                let stream = guard.as_mut().expect("agent stream");
                agent::roundtrip(stream, msg).await
            }
            .await;
            if res.is_err() {
                *guard = None;
            }
            res
        };
        let result = tokio::select! {
            r = tokio::time::timeout(SIGN_TIMEOUT, fut) => r.unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "ssh agent timed out",
                ))
            }),
            _ = &mut cancelled => Err(std::io::Error::other("ssh agent relay connection closed")),
        };
        conn.last_used_ms.store(now_ms(), Ordering::SeqCst);
        match result {
            Ok(reply) => {
                if proto::msg_type(msg) == Some(proto::SSH_AGENTC_SIGN_REQUEST)
                    && proto::msg_type(&reply) == Some(proto::SSH_AGENT_SIGN_RESPONSE)
                {
                    let label = self.ssh_peer_label(peer_node_id);
                    self.record_audit(&label, "ssh_agent.sign", conn_id, "1 signature");
                }
                reply
            }
            Err(e) => {
                tracing::debug!(peer = %peer_node_id, error = %e, "ssh agent relay failed");
                self.drop_provider_conn(peer_node_id, conn_id);
                proto::failure()
            }
        }
    }

    fn ssh_peer_label(&self, node_id: &str) -> String {
        self.store
            .list_servers()
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(node_id))
            .map(|s| format!("peer:{}", s.id))
            .unwrap_or_else(|| format!("peer:{node_id}"))
    }
}

#[cfg(test)]
mod close_marker_tests {
    use crate::{DaemonConfig, TmatedEngine};

    #[tokio::test]
    async fn close_blocks_reopening_that_conn_but_local_failures_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let engine = TmatedEngine::initialize(DaemonConfig {
            data_dir: dir.path().join("d"),
            config_dir: dir.path().join("c"),
            ipc_endpoint: dir.path().join("t.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("prov".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .unwrap();
        // Close before any Relay for the connection arrived.
        engine.handle_ssh_agent_close_frame("peer-x", "c1");
        assert!(engine.provider_conn("peer-x", "c1").is_none());
        // Close of a live connection: removed, and not reopened by a late Relay.
        assert!(engine.provider_conn("peer-x", "c2").is_some());
        engine.handle_ssh_agent_close_frame("peer-x", "c2");
        assert!(engine.provider_conn("peer-x", "c2").is_none());
        // Other connections and other peers reusing the id are unaffected.
        assert!(engine.provider_conn("peer-x", "c3").is_some());
        assert!(engine.provider_conn("peer-y", "c1").is_some());
        // A local agent failure only drops the connection; the consumer may retry on it.
        engine.drop_provider_conn("peer-x", "c3");
        assert!(engine.provider_conn("peer-x", "c3").is_some());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tmate_domain::{
        DynamicCredSetting, DynamicCredentialKind, HlcTimestamp, LwwStamp, SharedUserSettingsPatch,
    };
    use tmate_protocol::MeshFrame;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use crate::{DaemonConfig, TmatedEngine};

    fn spawn_counting_agent(path: &std::path::Path, seen: Arc<AtomicUsize>) {
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut len = [0u8; 4];
                    while s.read_exact(&mut len).await.is_ok() {
                        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
                        if s.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        seen.fetch_add(1, Ordering::SeqCst);
                        // Empty identities answer.
                        let reply = [0, 0, 0, 5, 12, 0, 0, 0, 0];
                        if s.write_all(&reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
    }

    fn set_ssh_enabled(engine: &TmatedEngine, enabled: bool, wall_ms: i64) {
        let mut guard = engine.user_settings.write().unwrap();
        guard.doc.apply_patch(
            SharedUserSettingsPatch {
                dynamic_creds: std::collections::BTreeMap::from([(
                    DynamicCredentialKind::SshAgent,
                    DynamicCredSetting {
                        enabled,
                        ..Default::default()
                    },
                )]),
                ..Default::default()
            },
            LwwStamp::new(
                HlcTimestamp {
                    wall_ms,
                    logical: 0,
                    node_id: engine.node_id.clone(),
                },
                engine.node_id.clone(),
                "test",
            ),
        );
    }

    async fn reply_type(engine: &TmatedEngine, msg: &[u8]) -> u8 {
        match engine
            .handle_ssh_agent_relay_frame("peer-x", "c1".into(), 1, msg.to_vec())
            .await
        {
            MeshFrame::SshAgentRelayResult { msg, seq, .. } => {
                assert_eq!(seq, 1);
                msg[0]
            }
            other => panic!("unexpected frame {other:?}"),
        }
    }

    #[tokio::test]
    async fn provider_forwards_only_allowlisted_messages_and_only_while_switched_on() {
        let dir = tempfile::tempdir().unwrap();
        let engine = TmatedEngine::initialize(DaemonConfig {
            data_dir: dir.path().join("d"),
            config_dir: dir.path().join("c"),
            ipc_endpoint: dir.path().join("t.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("prov".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .unwrap();
        let agent_path = dir.path().join("agent.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        spawn_counting_agent(&agent_path, seen.clone());
        engine.set_local_ssh_agent_path(Some(agent_path));

        // Switched off: nothing reaches the agent.
        assert_eq!(reply_type(&engine, &[11]).await, 5);
        assert_eq!(seen.load(Ordering::SeqCst), 0);

        set_ssh_enabled(&engine, true, 1000);
        assert_eq!(reply_type(&engine, &[11]).await, 12);
        assert_eq!(seen.load(Ordering::SeqCst), 1);

        // Add identity, remove all identities, lock, unknown extension: refused locally.
        for msg in [
            &[17u8, 0, 0, 0, 0][..],
            &[19u8][..],
            &[22u8, 0, 0, 0, 0][..],
            &[27u8, 0, 0, 0, 3, b'f', b'o', b'o'][..],
        ] {
            assert_eq!(reply_type(&engine, msg).await, 5, "{msg:?}");
        }
        assert_eq!(seen.load(Ordering::SeqCst), 1);

        set_ssh_enabled(&engine, false, 2000);
        assert_eq!(reply_type(&engine, &[11]).await, 5);
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }

    /// `Close` and `Relay` ride different streams: a `Relay` that arrives after its `Close` must
    /// be refused without ever reaching the agent.
    #[tokio::test]
    async fn relay_arriving_after_its_close_never_reaches_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let engine = TmatedEngine::initialize(DaemonConfig {
            data_dir: dir.path().join("d"),
            config_dir: dir.path().join("c"),
            ipc_endpoint: dir.path().join("t.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("prov".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .unwrap();
        let agent_path = dir.path().join("agent.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        spawn_counting_agent(&agent_path, seen.clone());
        engine.set_local_ssh_agent_path(Some(agent_path));
        set_ssh_enabled(&engine, true, 1000);

        engine.handle_ssh_agent_close_frame("peer-x", "c1");
        assert_eq!(reply_type(&engine, &[11]).await, 5);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(seen.load(Ordering::SeqCst), 0);
        assert!(engine.ssh_relay.provider_conns.lock().unwrap().is_empty());
    }

    /// Agent that counts each request on arrival and only answers once the test grants a
    /// permit, so a second request can be parked behind the first on the same connection.
    fn spawn_gated_agent(
        path: &std::path::Path,
        seen: Arc<AtomicUsize>,
        gate: Arc<tokio::sync::Semaphore>,
    ) {
        let listener = tokio::net::UnixListener::bind(path).unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let (seen, gate) = (seen.clone(), gate.clone());
                tokio::spawn(async move {
                    let mut len = [0u8; 4];
                    while s.read_exact(&mut len).await.is_ok() {
                        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
                        if s.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        seen.fetch_add(1, Ordering::SeqCst);
                        gate.acquire().await.unwrap().forget();
                        let reply = [0, 0, 0, 5, 12, 0, 0, 0, 0];
                        if s.write_all(&reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
    }

    #[tokio::test]
    async fn queued_requests_never_reach_the_agent_after_close_or_switch_off() {
        let dir = tempfile::tempdir().unwrap();
        let engine = TmatedEngine::initialize(DaemonConfig {
            data_dir: dir.path().join("d"),
            config_dir: dir.path().join("c"),
            ipc_endpoint: dir.path().join("t.sock").to_string_lossy().into_owned(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            sandbox_mode: true,
            node_name: Some("prov".into()),
            runner_binary: None,
            repo_root_hint: None,
        })
        .await
        .unwrap();
        let agent_path = dir.path().join("agent.sock");
        let seen = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        spawn_gated_agent(&agent_path, seen.clone(), gate.clone());
        engine.set_local_ssh_agent_path(Some(agent_path));
        set_ssh_enabled(&engine, true, 1000);

        let send = |conn: &'static str, seq: u64| {
            let engine = engine.clone();
            tokio::spawn(async move {
                match engine
                    .handle_ssh_agent_relay_frame("peer-x", conn.into(), seq, vec![11])
                    .await
                {
                    MeshFrame::SshAgentRelayResult { msg, .. } => msg[0],
                    other => panic!("unexpected frame {other:?}"),
                }
            })
        };
        let wait_seen = |n: usize| {
            let seen = seen.clone();
            async move {
                for _ in 0..100 {
                    if seen.load(Ordering::SeqCst) >= n {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("agent never saw request #{n}");
            }
        };

        // Close frame while a second request is queued behind an in-flight one.
        let first = send("c1", 1);
        wait_seen(1).await;
        let queued = send("c1", 2);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        engine.handle_ssh_agent_close_frame("peer-x", "c1");
        gate.add_permits(1);
        let _ = first.await.unwrap();
        assert_eq!(
            queued.await.unwrap(),
            5,
            "queued request must fail after Close"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(seen.load(Ordering::SeqCst), 1);

        // Switch off while a second request is queued (no Close frame at all).
        let first = send("c2", 1);
        wait_seen(2).await;
        let queued = send("c2", 2);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        set_ssh_enabled(&engine, false, 2000);
        gate.add_permits(1);
        let _ = first.await.unwrap();
        assert_eq!(
            queued.await.unwrap(),
            5,
            "queued request must fail once switched off"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }
}
