//! Cross-version L0 compatibility integration tests using pinned golden JSON fixtures.
//!
//! Verifies that live `tmated` (HEAD) handles pinned L0 frames from a peer whose
//! L1/L2 `protocol_version` is incompatible (simulated future v999), covering:
//! 1. `ControlHello` ↔ HEAD
//! 2. `ControlListIncompatible`
//! 3. `ControlUpgrade` (`dry_run: true`)

use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_protocol::l0::{L0_SUPPORTED, L0_VERSION, L0Envelope, L0Request, L0Response};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

fn load_l0_fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("crates")
        .join("protocol")
        .join("snapshots")
        .join("l0")
        .join(format!("{name}.json"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read L0 fixture `{}`: {e}", path.display()))
}

#[tokio::test]
async fn l0_pinned_fixtures_hello_list_incompatible_and_dry_run_upgrade() {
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
        node_name: Some("l0-fixture-host".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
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

    // 1. Pinned ControlHello with future incompatible L1/L2 protocol_version=999
    let mut hello_env: L0Envelope =
        serde_json::from_str(&load_l0_fixture("ipc_control_hello")).expect("parse hello fixture");
    if let L0Request::ControlHello {
        ref mut protocol_version,
        ref mut min_compat_protocol,
        ..
    } = hello_env.request
    {
        *protocol_version = 999;
        *min_compat_protocol = 999;
    }
    let hello_resp = client
        .send_l0(hello_env.request)
        .await
        .expect("L0 ControlHello must succeed even when L1 protocol_version is incompatible");
    match hello_resp {
        L0Response::ControlHelloAck {
            l0_version,
            l0_supported,
            ..
        } => {
            assert_eq!(l0_version, L0_VERSION);
            assert_eq!(l0_supported, L0_SUPPORTED);
        }
        other => panic!("expected ControlHelloAck, got {other:?}"),
    }

    // 2. Pinned ControlListIncompatible
    let list_env: L0Envelope =
        serde_json::from_str(&load_l0_fixture("ipc_control_list_incompatible"))
            .expect("parse list_incompatible fixture");
    let list_resp = client
        .send_l0(list_env.request)
        .await
        .expect("L0 ControlListIncompatible must succeed");
    assert!(
        matches!(list_resp, L0Response::IncompatibleList { .. }),
        "expected IncompatibleList, got {list_resp:?}"
    );

    // 3. Pinned ControlUpgrade (dry_run = true against local node)
    let mut upgrade_env: L0Envelope = serde_json::from_str(&load_l0_fixture("ipc_control_upgrade"))
        .expect("parse control_upgrade fixture");
    if let L0Request::ControlUpgrade {
        ref mut server_id,
        ref mut dry_run,
        ..
    } = upgrade_env.request
    {
        *server_id = None;
        *dry_run = true;
    }
    let upgrade_resp = client
        .send_l0(upgrade_env.request)
        .await
        .expect("L0 ControlUpgrade dry_run must succeed");
    match upgrade_resp {
        L0Response::UpgradeResult {
            dry_run, upgraded, ..
        } => {
            assert!(dry_run, "expected dry_run=true");
            assert!(!upgraded, "dry_run must not swap binaries");
        }
        other => panic!("expected UpgradeResult, got {other:?}"),
    }

    daemon_task.abort();
}
