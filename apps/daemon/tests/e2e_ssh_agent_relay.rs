//! Two-node SSH agent relay: a consumer without its own agent reaches the provider's agent
//! through the aggregating socket, only allowlisted messages cross the Mesh, and switching the
//! relay off removes the socket.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::DynamicCredentialKind;
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

const KEY_BLOB: &[u8] = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x04mock";
const SIGNATURE: &[u8] = b"mock-signature";

fn put_string(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(body);
    out
}

async fn read_frame(stream: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).await?;
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut body).await?;
    Ok(body)
}

/// Minimal agent: answers identities and sign requests, FAILURE for everything else, and counts
/// every message it receives so the test can prove what crossed the Mesh.
fn spawn_mock_agent(path: &Path, received: Arc<AtomicUsize>, unexpected: Arc<AtomicUsize>) {
    spawn_agent_with(path, &[KEY_BLOB], SIGNATURE, received, unexpected);
}

fn spawn_agent_with(
    path: &Path,
    keys: &'static [&'static [u8]],
    signature: &'static [u8],
    received: Arc<AtomicUsize>,
    unexpected: Arc<AtomicUsize>,
) {
    let listener = UnixListener::bind(path).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let received = received.clone();
            let unexpected = unexpected.clone();
            tokio::spawn(async move {
                while let Ok(msg) = read_frame(&mut stream).await {
                    received.fetch_add(1, Ordering::SeqCst);
                    let reply = match msg.first() {
                        Some(11) => {
                            let mut b = vec![12u8];
                            b.extend_from_slice(&(keys.len() as u32).to_be_bytes());
                            for key in keys {
                                put_string(&mut b, key);
                                put_string(&mut b, b"mock@provider");
                            }
                            b
                        }
                        Some(13) => {
                            let mut b = vec![14u8];
                            put_string(&mut b, signature);
                            b
                        }
                        _ => {
                            unexpected.fetch_add(1, Ordering::SeqCst);
                            vec![5u8]
                        }
                    };
                    if stream.write_all(&frame(&reply)).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

async fn start_engine(root: &Path, name: &str) -> (Arc<TmatedEngine>, TmateClient) {
    let data = root.join("d");
    let ipc = default_ipc_endpoint(&data, true);
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data.clone(),
        config_dir: root.join("c"),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some(name.into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    tokio::spawn(run_daemon(engine.clone()));
    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc,
        data_dir: Some(data),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    (engine, client)
}

async fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..100 {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

async fn agent_request(stream: &mut UnixStream, body: &[u8]) -> Vec<u8> {
    stream.write_all(&frame(body)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), read_frame(stream))
        .await
        .expect("agent reply in time")
        .unwrap()
}

struct RelayPair {
    engine_a: Arc<TmatedEngine>,
    client_a: TmateClient,
    engine_b: Arc<TmatedEngine>,
    client_b: TmateClient,
}

impl RelayPair {
    /// Pair a provider (`a`, agent at `agent_path`) with a consumer (`b`, no agent of its own),
    /// switch the relay on from the provider, and wait for the consumer socket.
    async fn start(root_a: &Path, root_b: &Path, agent_path: &Path) -> Self {
        let (engine_a, client_a) = start_engine(root_a, "provider").await;
        let (engine_b, client_b) = start_engine(root_b, "consumer").await;
        engine_a.set_local_ssh_agent_path(Some(agent_path.to_path_buf()));
        engine_b.set_local_ssh_agent_path(None);
        engine_b.set_local_cred_availability_override(DynamicCredentialKind::SshAgent, Some(false));
        tokio::time::sleep(Duration::from_millis(150)).await;

        let (token, mesh_addr_a) = client_a.create_join_token().await.unwrap();
        client_b.join_peer(mesh_addr_a, token).await.unwrap();
        let _ = client_a.sync_mesh_now().await.unwrap();

        client_a
            .toggle_dynamic_credential(DynamicCredentialKind::SshAgent, true)
            .await
            .unwrap();
        engine_a.sync_peer_envs(true).await;
        engine_b.sync_peer_envs(true).await;
        engine_b.reconcile_ssh_relay().await;

        let sock = engine_b.ssh_relay_sock_path();
        assert!(
            wait_for(|| sock.exists()).await,
            "consumer socket should appear at {}",
            sock.display()
        );
        Self {
            engine_a,
            client_a,
            engine_b,
            client_b,
        }
    }
}

#[tokio::test]
async fn consumer_without_agent_signs_through_provider_and_only_allowlisted_messages_cross() {
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let mock_path: PathBuf = tmp_a.path().join("agent.sock");
    let received = Arc::new(AtomicUsize::new(0));
    let unexpected = Arc::new(AtomicUsize::new(0));
    spawn_mock_agent(&mock_path, received.clone(), unexpected.clone());

    let pair = RelayPair::start(tmp_a.path(), tmp_b.path(), &mock_path).await;
    let (engine_a, client_a, engine_b, client_b) = (
        &pair.engine_a,
        &pair.client_a,
        &pair.engine_b,
        &pair.client_b,
    );
    let sock = engine_b.ssh_relay_sock_path();
    assert!(
        !engine_a.ssh_relay_sock_path().exists(),
        "provider with its own agent and no other provider must not run a consumer socket"
    );
    let script_b = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(
        script_b.contains(&format!("export SSH_AUTH_SOCK='{}'", sock.display())),
        "consumer login shells should point SSH_AUTH_SOCK at the relay, got: {script_b}"
    );

    let mut stream = UnixStream::connect(&sock).await.unwrap();

    // Identities come from the provider's agent.
    let answer = agent_request(&mut stream, &[11]).await;
    assert_eq!(answer[0], 12, "identities answer expected, got {answer:?}");
    assert_eq!(&answer[1..5], &1u32.to_be_bytes());
    assert!(
        answer.windows(KEY_BLOB.len()).any(|w| w == KEY_BLOB),
        "provider key must be listed"
    );

    // A sign request for that key is routed to the provider and audited there.
    let mut sign = vec![13u8];
    put_string(&mut sign, KEY_BLOB);
    put_string(&mut sign, b"data-to-sign");
    sign.extend_from_slice(&0u32.to_be_bytes());
    let signed = agent_request(&mut stream, &sign).await;
    assert_eq!(signed[0], 14, "sign response expected, got {signed:?}");
    assert!(signed.windows(SIGNATURE.len()).any(|w| w == SIGNATURE));

    // Key management never crosses the Mesh.
    let mut add = vec![17u8];
    put_string(&mut add, b"ssh-ed25519");
    let refused = agent_request(&mut stream, &add).await;
    assert_eq!(refused, vec![5u8]);
    let lock = agent_request(&mut stream, &[22, 0, 0, 0, 0]).await;
    assert_eq!(lock, vec![5u8]);
    assert_eq!(
        unexpected.load(Ordering::SeqCst),
        0,
        "non-allowlisted messages must never reach the provider agent"
    );
    assert!(received.load(Ordering::SeqCst) >= 2);
    drop(stream);

    let audit = client_a.list_audit_log(50).await.unwrap();
    assert!(
        audit.iter().any(|e| e.action == "ssh_agent.sign"),
        "provider must audit relayed signatures"
    );

    // Switching the relay off removes the socket and restores the login-shell variable.
    client_b
        .toggle_dynamic_credential(DynamicCredentialKind::SshAgent, false)
        .await
        .unwrap();
    engine_b.reconcile_ssh_relay().await;
    assert!(
        wait_for(|| !sock.exists()).await,
        "consumer socket must be removed once the relay is off"
    );
    let script_b_off = engine_b
        .cred_proxy_state
        .read()
        .unwrap()
        .render_dotenv_shell_script();
    assert!(
        !script_b_off.contains("export SSH_AUTH_SOCK='"),
        "relay socket must not be exported once off, got: {script_b_off}"
    );
    assert!(
        script_b_off.contains("TMATE_ORIG_SSH_AUTH_SOCK"),
        "already-open shells must get their original agent back, got: {script_b_off}"
    );
}

fn has_tool(name: &str) -> bool {
    std::process::Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Real OpenSSH tools on the consumer list and sign with a key that only lives in the
/// provider's `ssh-agent`, while adding keys through the relay is refused.
#[tokio::test]
async fn real_openssh_tools_list_and_sign_through_the_relay() {
    if !["ssh-agent", "ssh-add", "ssh-keygen"]
        .iter()
        .all(|t| has_tool(t))
    {
        eprintln!("skipping: OpenSSH client tools not installed");
        return;
    }
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let keys = tempdir().unwrap();
    let agent_sock = tmp_a.path().join("agent.sock");
    let mut agent = tokio::process::Command::new("ssh-agent")
        .arg("-D")
        .arg("-a")
        .arg(&agent_sock)
        .stdout(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    assert!(wait_for(|| agent_sock.exists()).await, "ssh-agent socket");

    let key = keys.path().join("id_relay");
    let run = |cmd: &str, args: &[&str], sock: &Path| {
        std::process::Command::new(cmd)
            .args(args)
            .env("SSH_AUTH_SOCK", sock)
            .env_remove("SSH_ASKPASS")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    let key_s = key.to_str().unwrap();
    assert!(
        run(
            "ssh-keygen",
            &["-q", "-t", "ed25519", "-N", "", "-f", key_s],
            &agent_sock
        )
        .status
        .success()
    );
    assert!(run("ssh-add", &["-q", key_s], &agent_sock).status.success());
    // The consumer side only ever has the public half.
    let private = std::fs::read(&key).unwrap();
    std::fs::remove_file(&key).unwrap();

    let pair = RelayPair::start(tmp_a.path(), tmp_b.path(), &agent_sock).await;
    let sock = pair.engine_b.ssh_relay_sock_path();
    let pub_key = format!("{key_s}.pub");
    let sock_c = sock.clone();
    let pub_c = pub_key.clone();
    let data = keys.path().join("payload");
    std::fs::write(&data, b"relay me").unwrap();
    let data_c = data.clone();
    let (listed, signed, added) = tokio::task::spawn_blocking(move || {
        let listed = run("ssh-add", &["-L"], &sock_c);
        let signed = run(
            "ssh-keygen",
            &[
                "-Y",
                "sign",
                "-n",
                "file",
                "-f",
                &pub_c,
                data_c.to_str().unwrap(),
            ],
            &sock_c,
        );
        let priv_path = data_c.with_file_name("id_again");
        std::fs::write(&priv_path, &private).unwrap();
        std::fs::set_permissions(
            &priv_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o600),
        )
        .unwrap();
        let added = run("ssh-add", &["-q", priv_path.to_str().unwrap()], &sock_c);
        (listed, signed, added)
    })
    .await
    .unwrap();

    let pub_line = std::fs::read_to_string(&pub_key).unwrap();
    let pub_blob = pub_line.split_whitespace().nth(1).unwrap();
    assert!(
        listed.status.success() && String::from_utf8_lossy(&listed.stdout).contains(pub_blob),
        "ssh-add -L through the relay: {listed:?}"
    );
    assert!(signed.status.success(), "ssh-keygen -Y sign: {signed:?}");
    assert!(data.with_extension("sig").exists());
    assert!(
        !added.status.success(),
        "adding a key through the relay must be refused: {added:?}"
    );
    let _ = agent.kill().await;
}

/// Key blobs listed in an identities answer, in order.
fn listed_keys(answer: &[u8]) -> Vec<Vec<u8>> {
    assert_eq!(answer[0], 12, "identities answer expected, got {answer:?}");
    let n = u32::from_be_bytes(answer[1..5].try_into().unwrap());
    let mut pos = 5;
    let mut take = || {
        let len = u32::from_be_bytes(answer[pos..pos + 4].try_into().unwrap()) as usize;
        let out = answer[pos + 4..pos + 4 + len].to_vec();
        pos += 4 + len;
        out
    };
    (0..n)
        .map(|_| {
            let key = take();
            let _comment = take();
            key
        })
        .collect()
}

fn sign_request(key: &[u8]) -> Vec<u8> {
    let mut sign = vec![13u8];
    put_string(&mut sign, key);
    put_string(&mut sign, b"data");
    sign.extend_from_slice(&0u32.to_be_bytes());
    sign
}

/// Two providers: keys are merged preferred-first and deduplicated, signatures are routed to
/// the provider that listed the key, and an unreachable provider fails fast instead of hanging.
#[tokio::test]
async fn consumer_merges_two_providers_routes_by_key_and_fails_fast_when_one_drops() {
    const K_A: &[u8] = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x02ka";
    const K_C: &[u8] = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x02kc";
    const K_SHARED: &[u8] = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x02ks";
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let tmp_c = tempdir().unwrap();
    let count = || Arc::new(AtomicUsize::new(0));
    let agent_a = tmp_a.path().join("agent.sock");
    let agent_c = tmp_c.path().join("agent.sock");
    // C lists the shared key first; the merged order must still follow provider order.
    spawn_agent_with(&agent_a, &[K_A, K_SHARED], b"sig-from-a", count(), count());
    spawn_agent_with(&agent_c, &[K_SHARED, K_C], b"sig-from-c", count(), count());

    let pair = RelayPair::start(tmp_a.path(), tmp_b.path(), &agent_a).await;
    let (engine_c, client_c) = start_engine(tmp_c.path(), "provider-c").await;
    engine_c.set_local_ssh_agent_path(Some(agent_c));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (token, mesh_addr_c) = client_c.create_join_token().await.unwrap();
    pair.client_b.join_peer(mesh_addr_c, token).await.unwrap();
    let _ = pair.client_b.sync_mesh_now().await.unwrap();
    pair.engine_b.sync_peer_envs(true).await;
    engine_c.sync_peer_envs(true).await;
    pair.engine_b.sync_peer_envs(true).await;
    pair.engine_b.reconcile_ssh_relay().await;

    let sock = pair.engine_b.ssh_relay_sock_path();
    let mut stream = UnixStream::connect(&sock).await.unwrap();
    let mut keys = Vec::new();
    for _ in 0..40 {
        keys = listed_keys(&agent_request(&mut stream, &[11]).await);
        if keys.len() == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        keys,
        vec![K_A.to_vec(), K_SHARED.to_vec(), K_C.to_vec()],
        "preferred provider first, duplicates dropped"
    );
    let from_a = agent_request(&mut stream, &sign_request(K_SHARED)).await;
    assert!(from_a.windows(10).any(|w| w == b"sig-from-a"), "{from_a:?}");
    let from_c = agent_request(&mut stream, &sign_request(K_C)).await;
    assert!(from_c.windows(10).any(|w| w == b"sig-from-c"), "{from_c:?}");

    // C becomes unreachable (address no longer answers) while still marked online.
    let mut rec_c = pair
        .engine_b
        .store
        .list_servers()
        .unwrap()
        .into_iter()
        .find(|s| s.node_id.as_deref() == Some(engine_c.node_id.as_str()))
        .unwrap();
    rec_c.mesh_addr = Some("127.0.0.1:1".into());
    pair.engine_b.store.upsert_server(&rec_c).unwrap();

    let started = std::time::Instant::now();
    let failed = agent_request(&mut stream, &sign_request(K_C)).await;
    assert_eq!(failed, vec![5u8]);
    let mut fresh = UnixStream::connect(&sock).await.unwrap();
    let keys = listed_keys(&agent_request(&mut fresh, &[11]).await);
    assert_eq!(keys, vec![K_A.to_vec(), K_SHARED.to_vec()]);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "unreachable provider must not stall the agent: {:?}",
        started.elapsed()
    );
}

/// A key route cached by `list identities` is re-checked before signing: once the provider is
/// offline or no longer advertises the relay capability, the sign fails fast without reaching it.
#[tokio::test]
async fn cached_route_is_rechecked_before_signing() {
    const K: &[u8] = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x02kr";
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let agent_a = tmp_a.path().join("agent.sock");
    let received = Arc::new(AtomicUsize::new(0));
    spawn_agent_with(
        &agent_a,
        &[K],
        b"sig-from-a",
        received.clone(),
        Arc::new(AtomicUsize::new(0)),
    );
    let pair = RelayPair::start(tmp_a.path(), tmp_b.path(), &agent_a).await;
    let rec_a = || {
        pair.engine_b
            .store
            .list_servers()
            .unwrap()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(pair.engine_a.node_id.as_str()))
            .unwrap()
    };
    let original = rec_a();

    let mut stream = UnixStream::connect(pair.engine_b.ssh_relay_sock_path())
        .await
        .unwrap();
    assert_eq!(
        listed_keys(&agent_request(&mut stream, &[11]).await),
        vec![K.to_vec()]
    );
    let ok = agent_request(&mut stream, &sign_request(K)).await;
    assert!(ok.windows(10).any(|w| w == b"sig-from-a"), "{ok:?}");

    let mut no_cap = original.clone();
    no_cap
        .capabilities
        .mesh_capabilities
        .retain(|c| c != tmate_domain::MESH_CAP_SSH_AGENT_RELAY);
    let mut offline = original.clone();
    offline.status = tmate_domain::ServerStatus::Offline;
    for (what, rec) in [("capability dropped", no_cap), ("offline", offline)] {
        pair.engine_b.store.upsert_server(&rec).unwrap();
        let before = received.load(Ordering::SeqCst);
        let started = std::time::Instant::now();
        let failed = agent_request(&mut stream, &sign_request(K)).await;
        assert_eq!(failed, vec![5u8], "{what}: cached route must not sign");
        assert_eq!(
            received.load(Ordering::SeqCst),
            before,
            "{what}: the provider must not be contacted"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{what}: fail fast"
        );
        pair.engine_b.store.upsert_server(&original).unwrap();
    }
}

/// Active settings sync attributes the reply to the node the mTLS session authenticated, not to
/// a server record's slug: a presence entry B merely relays can never be taken as B's own.
#[tokio::test]
async fn active_sync_attributes_presence_to_the_authenticated_peer() {
    const PHANTOM: &str = "node-phantom";
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let agent_a = tmp_a.path().join("agent.sock");
    let count = || Arc::new(AtomicUsize::new(0));
    spawn_agent_with(&agent_a, &[KEY_BLOB], SIGNATURE, count(), count());
    let pair = RelayPair::start(tmp_a.path(), tmp_b.path(), &agent_a).await;

    // B's document carries an owner-stamped presence for a node A has never authenticated.
    let presence = tmate_domain::NodeCredPresence {
        available: [(DynamicCredentialKind::SshAgent, true)].into(),
        ..Default::default()
    };
    let stamp = tmate_domain::LwwStamp::new(
        tmate_domain::HlcTimestamp {
            wall_ms: i64::MAX / 2,
            logical: 0,
            node_id: PHANTOM.into(),
        },
        PHANTOM,
        PHANTOM,
    );
    pair.engine_b
        .user_settings
        .write()
        .unwrap()
        .doc
        .node_creds
        .insert(PHANTOM.into(), tmate_domain::LwwEntry::set(presence, stamp));

    // A paired record for B's address whose node id is not known yet and whose slug equals the
    // phantom node id.
    let mut spoof = pair
        .engine_a
        .store
        .list_servers()
        .unwrap()
        .into_iter()
        .find(|s| s.node_id.as_deref() == Some(pair.engine_b.node_id.as_str()))
        .unwrap();
    spoof.id = PHANTOM.into();
    spoof.node_id = None;
    pair.engine_a.store.upsert_server(&spoof).unwrap();
    pair.engine_a.sync_peer_envs(true).await;

    let us = pair.engine_a.user_settings.read().unwrap();
    assert!(
        us.doc.node_presence(PHANTOM).is_none(),
        "B's reply must not be attributed to the record slug"
    );
}

/// Outbound credential and signing traffic is pinned to the NodeId the business logic chose, not
/// to whichever paired node an address maps to now: after provider A's record is rebound to
/// provider C's address, a sign routed to A fails without reaching C, settings sync for A's
/// record is not taken as done, and a direct send to the wrong identity is refused.
#[tokio::test]
async fn outbound_sends_are_pinned_to_the_chosen_node_after_address_rebinding() {
    const K: &[u8] = b"\x00\x00\x00\x0bssh-ed25519\x00\x00\x00\x02kp";
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let tmp_c = tempdir().unwrap();
    let agent_a = tmp_a.path().join("agent.sock");
    let agent_c = tmp_c.path().join("agent.sock");
    let signs_a = Arc::new(AtomicUsize::new(0));
    let signs_c = Arc::new(AtomicUsize::new(0));
    spawn_agent_with(
        &agent_a,
        &[K],
        b"sig-from-a",
        signs_a.clone(),
        Arc::new(AtomicUsize::new(0)),
    );
    spawn_agent_with(
        &agent_c,
        &[K],
        b"sig-from-c",
        signs_c.clone(),
        Arc::new(AtomicUsize::new(0)),
    );

    let pair = RelayPair::start(tmp_a.path(), tmp_b.path(), &agent_a).await;
    let (engine_c, client_c) = start_engine(tmp_c.path(), "provider-c").await;
    engine_c.set_local_ssh_agent_path(Some(agent_c));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let (token, mesh_addr_c) = client_c.create_join_token().await.unwrap();
    pair.client_b.join_peer(mesh_addr_c, token).await.unwrap();
    let _ = pair.client_b.sync_mesh_now().await.unwrap();
    pair.engine_b.sync_peer_envs(true).await;
    engine_c.sync_peer_envs(true).await;
    pair.engine_b.sync_peer_envs(true).await;
    pair.engine_b.reconcile_ssh_relay().await;

    let node_a = pair.engine_a.node_id.clone();
    let node_c = engine_c.node_id.clone();
    let record = |node: &str| {
        pair.engine_b
            .store
            .list_servers()
            .unwrap()
            .into_iter()
            .find(|s| s.node_id.as_deref() == Some(node))
            .unwrap()
    };
    let addr_c = record(&node_c).mesh_addr.unwrap();

    let mut stream = UnixStream::connect(pair.engine_b.ssh_relay_sock_path())
        .await
        .unwrap();
    let mut keys = Vec::new();
    for _ in 0..40 {
        keys = listed_keys(&agent_request(&mut stream, &[11]).await);
        if !keys.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(keys, vec![K.to_vec()]);
    let ok = agent_request(&mut stream, &sign_request(K)).await;
    assert!(ok.windows(10).any(|w| w == b"sig-from-a"), "{ok:?}");

    // A's record now points at C's address and sorts after C's record, so an address lookup
    // finds C first.
    let mut rebound = record(&node_a);
    pair.engine_b.store.remove_server(&rebound.id).unwrap();
    rebound.id = format!("zz-{}", rebound.id);
    rebound.mesh_addr = Some(addr_c.clone());
    pair.engine_b.store.upsert_server(&rebound).unwrap();
    assert!(record(&node_c).id < rebound.id);

    // 1. The cached route to A must not be served by C.
    let before_c = signs_c.load(Ordering::SeqCst);
    let failed = agent_request(&mut stream, &sign_request(K)).await;
    assert_eq!(failed, vec![5u8], "a sign meant for A must not succeed");
    assert_eq!(
        signs_c.load(Ordering::SeqCst),
        before_c,
        "C's agent must never receive a request meant for A"
    );

    // 2. Settings sync for A's record cannot complete against C.
    pair.engine_b
        .user_settings
        .write()
        .unwrap()
        .peer_doc_sync_rev
        .clear();
    pair.engine_b.sync_peer_envs(true).await;
    let synced = pair
        .engine_b
        .user_settings
        .read()
        .unwrap()
        .peer_doc_sync_rev
        .clone();
    assert!(
        !synced.contains_key(&rebound.id),
        "sync with A must not be recorded as done through C: {synced:?}"
    );
    assert!(
        synced.contains_key(&record(&node_c).id),
        "C itself still syncs: {synced:?}"
    );

    // 3. Direct sends: a wrong or unknown identity is refused.
    let ping = tmate_protocol::MeshFrame::SyncUserSettings {
        doc: Box::default(),
    };
    assert!(
        pair.engine_b
            .mesh
            .send_frame_to_node(&addr_c, Some(&node_a), &ping)
            .await
            .is_err()
    );
    assert!(
        pair.engine_b
            .mesh
            .send_frame_to_node(&addr_c, Some(""), &ping)
            .await
            .is_err()
    );
    assert!(
        pair.engine_b
            .mesh
            .send_frame_to_node(&addr_c, Some(&node_c), &ping)
            .await
            .is_ok()
    );
}
