//! Cross-version L0 compatibility integration tests using raw pinned golden JSON fixture bytes.
//!
//! Sends the exact pinned JSON fixture bytes directly over the IPC wire (without re-serializing
//! through HEAD `L0Envelope` types) and verifies that live `tmated` (HEAD) responds with valid
//! L0 JSON frames that decode cleanly:
//! 1. Raw `ipc_control_hello.json` (plus future incompatible L1/L2 `protocol_version: 999`)
//! 2. Raw `ipc_control_list_incompatible.json`
//! 3. `ipc_control_upgrade.json` (`dry_run: true` on local node)

use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;
use tmate_protocol::l0::{L0_SUPPORTED, L0_VERSION, L0Response};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn load_l0_fixture_bytes(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("crates")
        .join("protocol")
        .join("snapshots")
        .join("l0")
        .join(format!("{name}.json"));
    std::fs::read(&path)
        .unwrap_or_else(|e| panic!("failed to read L0 fixture `{}`: {e}", path.display()))
}

async fn send_raw_ipc_frame(endpoint: &str, raw_json: &[u8]) -> Vec<u8> {
    let len = (raw_json.len() as u32).to_be_bytes();
    #[cfg(unix)]
    let mut stream = tokio::net::UnixStream::connect(endpoint)
        .await
        .expect("connect unix ipc");
    #[cfg(windows)]
    let mut stream = {
        use tokio::net::windows::named_pipe::ClientOptions;
        let mut last_err = None;
        let mut opened = None;
        for _ in 0..20 {
            match ClientOptions::new().open(endpoint) {
                Ok(s) => {
                    opened = Some(s);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        }
        opened.unwrap_or_else(|| panic!("open windows named pipe {endpoint}: {last_err:?}"))
    };

    stream.write_all(&len).await.expect("write frame length");
    stream.write_all(raw_json).await.expect("write raw payload");
    stream.flush().await.expect("flush ipc stream");

    let mut resp_len_buf = [0u8; 4];
    stream
        .read_exact(&mut resp_len_buf)
        .await
        .expect("read response length");
    let resp_len = u32::from_be_bytes(resp_len_buf) as usize;
    let mut resp_buf = vec![0u8; resp_len];
    stream
        .read_exact(&mut resp_buf)
        .await
        .expect("read raw response payload");
    resp_buf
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

    // 1a. Exact untouched pinned `ipc_control_hello.json` bytes over the wire
    let raw_hello = load_l0_fixture_bytes("ipc_control_hello");
    let raw_hello_resp = send_raw_ipc_frame(&ipc, &raw_hello).await;
    let hello_json: serde_json::Value =
        serde_json::from_slice(&raw_hello_resp).expect("raw response must be valid JSON");
    assert_eq!(hello_json["kind"], "control_hello_ack");
    assert_eq!(hello_json["l0_version"], L0_VERSION);
    let hello_resp: L0Response =
        serde_json::from_slice(&raw_hello_resp).expect("raw response must decode as L0Response");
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

    // 1b. Pinned ControlHello with future incompatible L1/L2 protocol_version=999 (raw JSON patch)
    let mut future_hello: serde_json::Value =
        serde_json::from_slice(&raw_hello).expect("parse hello fixture as raw JSON");
    future_hello["request"]["protocol_version"] = serde_json::json!(999);
    future_hello["request"]["min_supported_protocol"] = serde_json::json!(999);
    let raw_future_resp =
        send_raw_ipc_frame(&ipc, &serde_json::to_vec(&future_hello).unwrap()).await;
    let future_resp: L0Response = serde_json::from_slice(&raw_future_resp)
        .expect("future L1 ControlHello response must decode");
    assert!(
        matches!(future_resp, L0Response::ControlHelloAck { .. }),
        "L0 ControlHello must succeed even when L1 protocol_version=999, got {future_resp:?}",
    );

    // 1c. P0-3 Foreign rejection: L0 frame omitting `epoch` must be rejected as Unsupported.
    let mut foreign_hello: serde_json::Value =
        serde_json::from_slice(&raw_hello).expect("parse hello fixture as raw JSON");
    foreign_hello.as_object_mut().unwrap().remove("epoch");
    let raw_foreign_resp =
        send_raw_ipc_frame(&ipc, &serde_json::to_vec(&foreign_hello).unwrap()).await;
    let foreign_resp: L0Response =
        serde_json::from_slice(&raw_foreign_resp).expect("foreign L0 response must decode");
    assert!(
        matches!(foreign_resp, L0Response::Unsupported { .. }),
        "L0 frame missing epoch must be rejected as Unsupported (Foreign), got {foreign_resp:?}",
    );

    // 2. Exact untouched pinned `ipc_control_list_incompatible.json` bytes over the wire
    let raw_list = load_l0_fixture_bytes("ipc_control_list_incompatible");
    let raw_list_resp = send_raw_ipc_frame(&ipc, &raw_list).await;
    let list_resp: L0Response = serde_json::from_slice(&raw_list_resp)
        .expect("raw ControlListIncompatible response must decode");
    assert!(
        matches!(list_resp, L0Response::IncompatibleList { .. }),
        "expected IncompatibleList, got {list_resp:?}",
    );

    // 3. Pinned `ipc_control_upgrade.json` with local target & dry_run=true (raw JSON patch)
    let mut upgrade_json: serde_json::Value =
        serde_json::from_slice(&load_l0_fixture_bytes("ipc_control_upgrade"))
            .expect("parse control_upgrade fixture as raw JSON");
    upgrade_json["request"]["server_id"] = serde_json::Value::Null;
    upgrade_json["request"]["dry_run"] = serde_json::json!(true);
    // The frozen fixture pins an older target; dry-run the current version so it never reads
    // as a refused downgrade once the workspace version moves past it.
    upgrade_json["request"]["target_version"] =
        serde_json::json!(format!("v{}", env!("CARGO_PKG_VERSION")));
    // An explicit artifact URL keeps the dry-run offline: otherwise it probes GitHub for this
    // platform's release asset and the result depends on what the release happens to ship.
    upgrade_json["request"]["artifact_url"] =
        serde_json::json!("https://example.invalid/tmate-server.zip");
    let raw_upgrade_resp =
        send_raw_ipc_frame(&ipc, &serde_json::to_vec(&upgrade_json).unwrap()).await;
    let upgrade_resp: L0Response =
        serde_json::from_slice(&raw_upgrade_resp).expect("raw ControlUpgrade response must decode");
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

#[tokio::test]
async fn l0_mesh_artifact_fetch_and_stage_activate_split_enforce_pairing_and_sha256() {
    use sha2::{Digest, Sha256};
    use tmate_protocol::{MeshFrame, StagedBinaryDigest};

    let tmp = tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let config_dir = tmp.path().join("config");
    let ipc = default_ipc_endpoint(&data_dir, true);

    // Seed a verified local artifact bundle for linux/aarch64 on this daemon.
    let art_dir = data_dir
        .join("artifacts")
        .join("0.4.0")
        .join("linux-aarch64");
    std::fs::create_dir_all(&art_dir).unwrap();
    let mut sums = String::new();
    for name in ["tmated", "tmate-runner", "tmate"] {
        let payload = format!("fake-aarch64-binary-{name}-0123456789abcdef");
        std::fs::write(art_dir.join(name), payload.as_bytes()).unwrap();
        let mut h = Sha256::new();
        h.update(payload.as_bytes());
        sums.push_str(&format!("{}  {name}\n", hex::encode(h.finalize())));
    }
    std::fs::write(art_dir.join("SHA256SUMS"), sums).unwrap();

    let cfg = DaemonConfig {
        data_dir: data_dir.clone(),
        config_dir: config_dir.clone(),
        ipc_endpoint: ipc,
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some("l0-artifact-host".into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    };
    let engine = TmatedEngine::initialize(cfg).await.unwrap();

    // 1. Unauthenticated peer is rejected for ListArtifacts / FetchArtifactChunk / StageUpgrade / ActivateUpgrade.
    let unauth_list = engine
        .handle_mesh_frame(
            MeshFrame::ListArtifacts {
                request_id: "r1".into(),
                version: Some("0.4.0".into()),
                os: Some("linux".into()),
                arch: Some("aarch64".into()),
            },
            None,
        )
        .await;
    assert!(
        matches!(
            unauth_list,
            MeshFrame::ListArtifactsAck {
                accepted: false,
                ..
            }
        ),
        "unauthenticated ListArtifacts must be rejected, got {unauth_list:?}"
    );

    let unauth_stage = engine
        .handle_mesh_frame(
            MeshFrame::StageUpgrade {
                request_id: "r2".into(),
                transfer_id: "tx-unauth".into(),
                files: vec![],
                target_version: None,
            },
            Some("unknown-unpaired-node"),
        )
        .await;
    assert!(
        matches!(
            unauth_stage,
            MeshFrame::StageUpgradeAck { staged: false, .. }
        ),
        "unpaired StageUpgrade must be rejected, got {unauth_stage:?}"
    );

    // 2. Pair a peer node and verify pinned raw JSON `mesh_list_artifacts.json` + chunked fetch.
    let paired_node = "node-paired-peer";
    let srv = tmate_domain::ServerRecord {
        id: "paired-peer".into(),
        display_name: "paired-peer".into(),
        node_id: Some(paired_node.into()),
        source: tmate_domain::ServerSource::MeshPeer,
        status: tmate_domain::ServerStatus::Online,
        ..Default::default()
    };
    engine.store.upsert_server(&srv).unwrap();

    let raw_list_frame: MeshFrame =
        serde_json::from_slice(&load_l0_fixture_bytes("mesh_list_artifacts"))
            .expect("pinned mesh_list_artifacts.json must decode");
    assert!(raw_list_frame.is_l0_control_frame());

    let list_reply = engine
        .handle_mesh_frame(
            MeshFrame::ListArtifacts {
                request_id: "r-list".into(),
                version: Some("v0.4.0".into()),
                os: Some("linux".into()),
                arch: Some("aarch64".into()),
            },
            Some(paired_node),
        )
        .await;
    let manifest_id = match list_reply {
        MeshFrame::ListArtifactsAck {
            accepted: true,
            manifests,
            ..
        } => {
            assert_eq!(manifests.len(), 1);
            assert_eq!(manifests[0].files.len(), 3);
            manifests[0].manifest_id.clone()
        }
        other => panic!("expected accepted ListArtifactsAck, got {other:?}"),
    };

    // Fetch `tmated` in two 16-byte chunks and verify SHA-256 matches.
    let mut fetched = Vec::new();
    let mut offset = 0u64;
    let advertised_sha = loop {
        let reply = engine
            .handle_mesh_frame(
                MeshFrame::FetchArtifactChunk {
                    request_id: format!("r-chunk-{offset}"),
                    manifest_id: manifest_id.clone(),
                    file_name: "tmated".into(),
                    offset,
                    max_len: 16,
                },
                Some(paired_node),
            )
            .await;
        match reply {
            MeshFrame::FetchArtifactChunkAck {
                error: None,
                data,
                sha256,
                eof,
                ..
            } => {
                offset += data.len() as u64;
                fetched.extend_from_slice(&data);
                if eof {
                    break sha256;
                }
            }
            other => panic!("unexpected FetchArtifactChunkAck: {other:?}"),
        }
    };
    let mut h = Sha256::new();
    h.update(&fetched);
    assert_eq!(hex::encode(h.finalize()), advertised_sha);

    // 3. StageUpgrade rejects corrupted SHA-256 before ActivateUpgrade can run.
    let chunk_ack = engine
        .handle_mesh_frame(
            MeshFrame::StageBinaryChunk {
                transfer_id: "tx-bad-sha".into(),
                binary_name: "tmate".into(),
                offset: 0,
                total_size: 4,
                data: b"abcd".to_vec(),
            },
            Some(paired_node),
        )
        .await;
    assert!(matches!(
        chunk_ack,
        MeshFrame::StageBinaryChunkAck { error: None, .. }
    ));

    let bad_stage = engine
        .handle_mesh_frame(
            MeshFrame::StageUpgrade {
                request_id: "r-stage-bad".into(),
                transfer_id: "tx-bad-sha".into(),
                files: vec![StagedBinaryDigest {
                    binary_name: "tmate".into(),
                    sha256: "0".repeat(64),
                    total_size: 4,
                }],
                target_version: Some("0.4.0".into()),
            },
            Some(paired_node),
        )
        .await;
    assert!(
        matches!(bad_stage, MeshFrame::StageUpgradeAck { staged: false, .. }),
        "StageUpgrade with bad SHA-256 must fail, got {bad_stage:?}"
    );

    // ActivateUpgrade without a valid staged manifest must fail cleanly.
    let bad_activate = engine
        .handle_mesh_frame(
            MeshFrame::ActivateUpgrade {
                request_id: "r-act-bad".into(),
                transfer_id: "tx-bad-sha".into(),
                restart_daemon: false,
            },
            Some(paired_node),
        )
        .await;
    assert!(
        matches!(
            bad_activate,
            MeshFrame::ActivateUpgradeAck {
                activated: false,
                ..
            }
        ),
        "ActivateUpgrade without staged manifest must fail, got {bad_activate:?}"
    );
}
