//! `tmate upgrade` against a mock L0 endpoint: request fields, exit codes, and `--json` output.
//! Never touches a real `tmated`.

use std::sync::{Arc, Mutex};
use tmate_protocol::l0::{
    DataDirKind, EPOCH, L0_SUPPORTED, L0Envelope, L0Request, L0Response,
    default_control_capabilities,
};
use tmate_protocol::{PROTOCOL_VERSION, read_frame, write_frame};

type Responder = Arc<dyn Fn(&L0Request) -> L0Response + Send + Sync>;

fn hello_ack(protocol_version: u32, min_supported_protocol: u32) -> L0Response {
    L0Response::ControlHelloAck {
        epoch: EPOCH,
        l0_version: L0_SUPPORTED[1],
        l0_supported: L0_SUPPORTED,
        app_version: "0.4.0".into(),
        protocol_version,
        min_supported_protocol,
        control_capabilities: default_control_capabilities(),
        pid: 4242,
        data_dir_kind: DataDirKind::Sandbox,
    }
}

fn endpoint(tag: &str) -> String {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    #[cfg(windows)]
    return format!(r"\\.\pipe\tmt-cli-{tag}-{pid}-{n}");
    #[cfg(unix)]
    {
        let _ = tag;
        format!("/tmp/tmt-cli-{pid}-{n}.sock")
    }
}

async fn serve<S>(mut stream: S, respond: Responder, seen: Arc<Mutex<Vec<L0Request>>>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    while let Ok(env) = read_frame::<_, L0Envelope>(&mut stream).await {
        let reply = respond(&env.request);
        seen.lock().unwrap().push(env.request);
        if write_frame(&mut stream, &reply).await.is_err() {
            break;
        }
    }
}

/// Starts a mock L0 daemon; every request is recorded in the returned list.
fn spawn_mock(ep: &str, respond: Responder) -> Arc<Mutex<Vec<L0Request>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ServerOptions;
        let ep = ep.to_string();
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&ep)
            .expect("create mock pipe");
        tokio::spawn(async move {
            loop {
                if server.connect().await.is_err() {
                    break;
                }
                let next = ServerOptions::new()
                    .create(&ep)
                    .expect("next pipe instance");
                let conn = std::mem::replace(&mut server, next);
                tokio::spawn(serve(conn, respond.clone(), log.clone()));
            }
        });
    }
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(ep);
        let listener = tokio::net::UnixListener::bind(ep).expect("bind mock socket");
        tokio::spawn(async move {
            while let Ok((conn, _)) = listener.accept().await {
                tokio::spawn(serve(conn, respond.clone(), log.clone()));
            }
        });
    }
    seen
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!("stdout is not JSON ({e}): {}\n{}", self.stdout, self.stderr)
        })
    }
}

async fn run_tmate(ep: &str, args: &[&str]) -> Run {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_tmate"))
        .args(["--ipc", ep, "--json", "upgrade"])
        .args(args)
        .env_remove("TMATE_PANE_ID")
        .env_remove("TMATE_TEAM_ID")
        .output()
        .await
        .expect("spawn tmate");
    #[cfg(unix)]
    let _ = std::fs::remove_file(ep);
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn upgrade_requests(seen: &Mutex<Vec<L0Request>>) -> Vec<L0Request> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| matches!(r, L0Request::ControlUpgrade { .. }))
        .cloned()
        .collect()
}

fn upgrade_responder(
    result: impl Fn(&L0Request) -> L0Response + Send + Sync + 'static,
) -> Responder {
    Arc::new(move |req| match req {
        L0Request::ControlHello { .. } => hello_ack(PROTOCOL_VERSION, PROTOCOL_VERSION),
        other => result(other),
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn dry_run_forwards_every_option_and_exits_zero() {
    let ep = endpoint("dry");
    let seen = spawn_mock(
        &ep,
        upgrade_responder(|_| L0Response::UpgradeResult {
            target: "bmg-dev".into(),
            upgraded: false,
            strategy: "dry_run".into(),
            previous_version: Some("0.4.0".into()),
            new_version: Some("v0.4.1".into()),
            dry_run: true,
            message: "dry-run upgrade plan validated".into(),
        }),
    );
    let run = run_tmate(
        &ep,
        &[
            "bmg-dev",
            "--source",
            "local",
            "--local-bin-dir",
            "/builds/release",
            "--tag",
            "v0.4.1",
            "--dry-run",
        ],
    )
    .await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let json = run.json();
    assert_eq!(json["ok"], true);
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["target"], "bmg-dev");
    assert_eq!(json["error_code"], serde_json::Value::Null);
    assert_eq!(
        upgrade_requests(&seen),
        vec![L0Request::ControlUpgrade {
            server_id: Some("bmg-dev".into()),
            target_version: Some("v0.4.1".into()),
            artifact_url: None,
            sha256: None,
            source: Some("local_copy".into()),
            local_bin_dir: Some("/builds/release".into()),
            dry_run: true,
        }]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_upgrade_prints_error_code_and_exits_non_zero() {
    let ep = endpoint("fail");
    let seen = spawn_mock(
        &ep,
        upgrade_responder(|_| L0Response::UpgradeResult {
            target: "local".into(),
            upgraded: false,
            strategy: "upgrade_failed".into(),
            previous_version: Some("0.4.0".into()),
            new_version: None,
            dry_run: false,
            message: "install_dir_not_writable: C:\\Program Files\\Teammate".into(),
        }),
    );
    let run = run_tmate(&ep, &["--source", "github"]).await;
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    let json = run.json();
    assert_eq!(json["ok"], false);
    assert_eq!(json["error_code"], "install_dir_not_writable");
    assert!(
        run.stderr.contains("(install_dir_not_writable)"),
        "{}",
        run.stderr
    );
    match upgrade_requests(&seen).as_slice() {
        [
            L0Request::ControlUpgrade {
                server_id: None,
                source,
                dry_run: false,
                ..
            },
        ] => assert_eq!(source.as_deref(), Some("github_release")),
        other => panic!("unexpected requests: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_error_reply_exits_non_zero_with_code_and_message() {
    let ep = endpoint("err");
    spawn_mock(
        &ep,
        upgrade_responder(|_| L0Response::Error {
            code: "server_not_found".into(),
            message: "Server 'ghost' has no reachable Mesh address".into(),
        }),
    );
    let run = run_tmate(&ep, &["ghost"]).await;
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert_eq!(run.json()["error_code"], "server_not_found");
    assert!(run.stderr.contains("server_not_found"), "{}", run.stderr);

    let ep = endpoint("st-err");
    spawn_mock(
        &ep,
        upgrade_responder(|_| L0Response::Error {
            code: "mesh_error".into(),
            message: "peer offline".into(),
        }),
    );
    let run = run_tmate(&ep, &["status", "ghost"]).await;
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    let json = run.json();
    assert_eq!(json["ok"], false);
    assert_eq!(json["error_code"], "mesh_error");
    assert_eq!(json["target"], "ghost");
    assert!(
        run.stderr.contains("mesh_error") && run.stderr.contains("peer offline"),
        "{}",
        run.stderr
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn json_mode_reports_unreachable_daemon_as_error_object() {
    // Nothing listens here; an explicit `--ipc` never auto-spawns a daemon.
    for args in [
        &["bmg-dev", "--dry-run"][..],
        &["status"][..],
        &["check"][..],
    ] {
        let ep = endpoint("down");
        let run = run_tmate(&ep, args).await;
        assert_eq!(run.code, Some(1), "{args:?}: {}", run.stderr);
        let json = run.json();
        assert_eq!(json["ok"], false, "{args:?}");
        assert_eq!(json["error_code"], "daemon_unavailable", "{args:?}");
        assert!(json["message"].as_str().is_some_and(|m| !m.is_empty()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn status_works_over_l0_when_l1_protocol_mismatches() {
    let ep = endpoint("status");
    let seen = spawn_mock(
        &ep,
        Arc::new(|req| match req {
            // Newer daemon whose L1 business protocol this CLI no longer speaks.
            L0Request::ControlHello { .. } => hello_ack(PROTOCOL_VERSION + 5, PROTOCOL_VERSION + 4),
            L0Request::ControlUpgradeStatus { .. } => L0Response::UpgradeStatus {
                target: "local".into(),
                has_record: true,
                phase: "completed".into(),
                result: "rolled_back".into(),
                rolled_back: true,
                previous_version: Some("0.4.0".into()),
                target_version: Some("0.4.1".into()),
                message: "health check failed".into(),
                started_at: Some("2026-01-01T00:00:00Z".into()),
                completed_at: None,
            },
            _ => L0Response::Unsupported {
                message: "unexpected".into(),
            },
        }),
    );
    let run = run_tmate(&ep, &["--status"]).await;
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let json = run.json();
    assert_eq!(json["rolled_back"], true);
    assert_eq!(json["result"], "rolled_back");
    assert_eq!(json["target_version"], "0.4.1");
    assert!(
        seen.lock()
            .unwrap()
            .contains(&L0Request::ControlUpgradeStatus { server_id: None })
    );
}
