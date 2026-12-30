//! Verifies `AddCustomServer { verify_ssh: true }` rejects unreachable hosts and duplicates
//! without writing anything to `servers.toml` or SQLite.

use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

#[tokio::test]
async fn verify_ssh_failure_and_duplicates_leave_servers_toml_unchanged() {
    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: None,
        repo_root_hint: None,
    };

    let engine = TmatedEngine::initialize(cfg).await.unwrap();
    let daemon_task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(120)).await;

    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc.clone(),
        data_dir: Some(data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });

    let servers_toml = config_dir.join("servers.toml");
    assert!(!servers_toml.exists());

    // 1. Unreachable host with verify_ssh = true must fail and write nothing.
    let err = client
        .add_custom_server_with_verify(
            "bad-host".into(),
            "bad-host".into(),
            "tmate-unreachable-verify-test.invalid".into(),
            Some("nobody".into()),
            Some(22),
            None,
            None,
            true,
        )
        .await
        .expect_err("unreachable SSH host must be rejected when verify_ssh=true");
    assert!(
        !err.to_string().is_empty(),
        "expected non-empty error detail"
    );
    assert!(
        !servers_toml.exists(),
        "servers.toml must not be created when verify_ssh fails"
    );
    let list = client.list_servers().await.unwrap();
    assert!(
        list.iter().all(|s| s.id != "bad-host"),
        "failed verify_ssh must not insert a server record into SQLite"
    );

    // 2. Seed an existing server (verify_ssh = false) and snapshot servers.toml bytes.
    client
        .add_custom_server(
            "gpu-lab".into(),
            "gpu-lab".into(),
            "10.0.0.88".into(),
            Some("ml".into()),
            Some(2222),
            None,
            None,
        )
        .await
        .unwrap();
    let before = std::fs::read_to_string(&servers_toml).unwrap();

    // 3. Duplicate ID with verify_ssh = true is rejected before probing; servers.toml unchanged.
    let dup_id_err = client
        .add_custom_server_with_verify(
            "gpu-lab".into(),
            "gpu-lab".into(),
            "10.0.0.99".into(),
            Some("ml".into()),
            Some(22),
            None,
            None,
            true,
        )
        .await
        .expect_err("duplicate server id must be rejected before probing");
    assert!(
        dup_id_err.to_string().contains("already exists"),
        "expected already exists error, got: {dup_id_err}"
    );
    assert_eq!(std::fs::read_to_string(&servers_toml).unwrap(), before);

    // 4. Duplicate user@host:port under a different ID is rejected before probing; servers.toml unchanged.
    let dup_host_err = client
        .add_custom_server_with_verify(
            "gpu-lab-alias".into(),
            "gpu-lab-alias".into(),
            "10.0.0.88".into(),
            Some("ml".into()),
            Some(2222),
            None,
            None,
            true,
        )
        .await
        .expect_err("duplicate server user@host:port must be rejected before probing");
    assert!(
        dup_host_err.to_string().contains("already exists"),
        "expected already exists error, got: {dup_host_err}"
    );
    assert_eq!(std::fs::read_to_string(&servers_toml).unwrap(), before);

    // 5. Same host:port with a DIFFERENT SSH user is NOT a duplicate (per-user tmated);
    // it must proceed past duplicate detection to SSH verification (and fail there on unreachable host).
    let diff_user_err = client
        .add_custom_server_with_verify(
            "gpu-lab-root".into(),
            "gpu-lab-root".into(),
            "10.0.0.88".into(),
            Some("root".into()),
            Some(2222),
            None,
            None,
            true,
        )
        .await
        .expect_err("unreachable host should fail at SSH probe, not succeed");
    assert!(
        !diff_user_err.to_string().contains("already exists"),
        "different SSH user on same host:port must not be rejected as duplicate, got: {diff_user_err}"
    );
    assert_eq!(std::fs::read_to_string(&servers_toml).unwrap(), before);

    daemon_task.abort();
}
