//! Pane lifecycle over real local IPC: an explicit `StopPane` (user close) versus a runner that
//! is lost underneath a live pane.

use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, TmateClient};
use tmate_domain::{PaneId, PaneRecord, RuntimeKind, WorkspaceId};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

/// Runners intentionally outlive `tmated`, so reap every sandbox runner under `data_dir`.
struct RunnerReaper(std::path::PathBuf);

impl Drop for RunnerReaper {
    fn drop(&mut self) {
        for (_, pid) in runner_descriptors(&self.0) {
            kill_pid(pid);
        }
    }
}

fn runner_descriptors(data_dir: &std::path::Path) -> Vec<(String, u32)> {
    let Ok(entries) = std::fs::read_dir(data_dir.join("runners")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|e| {
            let v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            Some((
                v.get("pane_id")?.as_str()?.to_string(),
                u32::try_from(v.get("pid")?.as_u64()?).ok()?,
            ))
        })
        .collect()
}

fn runner_pid(data_dir: &std::path::Path, pane: &PaneId) -> u32 {
    runner_descriptors(data_dir)
        .into_iter()
        .find(|(id, _)| id == pane.as_str())
        .map(|(_, pid)| pid)
        .unwrap_or_else(|| panic!("no runner descriptor for {pane}"))
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    #[cfg(windows)]
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }
}

struct Harness {
    client: TmateClient,
    task: tokio::task::JoinHandle<Result<(), tmated::ServerError>>,
    _engine: std::sync::Arc<TmatedEngine>,
}

impl Harness {
    async fn stop(self) {
        self.client.shutdown_daemon().await.unwrap();
        let _ = self.task.await;
    }
}

async fn start(data_dir: &std::path::Path, config_dir: &std::path::Path) -> Harness {
    let ipc = default_ipc_endpoint(data_dir, true);
    let engine = TmatedEngine::initialize(DaemonConfig {
        data_dir: data_dir.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        ipc_endpoint: ipc.clone(),
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: None,
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    })
    .await
    .unwrap();
    let task = tokio::spawn(run_daemon(engine.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let client = TmateClient::new(ClientOptions {
        ipc_endpoint: ipc,
        data_dir: Some(data_dir.to_path_buf()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    });
    Harness {
        client,
        task,
        _engine: engine,
    }
}

async fn shell(
    client: &TmateClient,
    dir: &std::path::Path,
    title: &str,
    workspace_id: Option<WorkspaceId>,
    new_workspace: bool,
) -> PaneRecord {
    std::fs::create_dir_all(dir).unwrap();
    client
        .create_pane_with_options(
            "local".into(),
            dir.to_string_lossy().to_string(),
            None,
            Some(title.into()),
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
            workspace_id,
            None,
            None,
            None,
            new_workspace,
        )
        .await
        .unwrap()
}

async fn wait_until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..80 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn listed(client: &TmateClient, pane: &PaneRecord) -> Option<PaneRecord> {
    client
        .list_panes()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == pane.id)
}

async fn workspace_exists(client: &TmateClient, id: &WorkspaceId) -> bool {
    client
        .list_workspaces()
        .await
        .unwrap()
        .iter()
        .any(|w| &w.id == id)
}

/// ws-lifecycle contract: closing a pane is final. Before the fix (4d19e08) the record stayed
/// listed as `Completed` (also after restart) and kept its `wN/tN` address, so a new pane could
/// be listed under the same address as the closed one.
#[tokio::test]
async fn explicit_stop_pane_exits_runner_and_retires_the_record() {
    let tmp = tempdir().unwrap();
    let data = tmp.path().join("data");
    let config = tmp.path().join("config");
    let _reaper = RunnerReaper(data.clone());
    let h = start(&data, &config).await;
    let client = &h.client;
    let proj = tmp.path().join("proj");

    let alpha = shell(client, &proj, "alpha", None, true).await;
    let beta = shell(
        client,
        &proj,
        "beta",
        Some(alpha.workspace_id.clone()),
        false,
    )
    .await;
    let gamma = shell(client, &proj, "gamma", None, true).await;
    assert_eq!(beta.workspace_id, alpha.workspace_id);
    assert_ne!(
        gamma.workspace_id, alpha.workspace_id,
        "same dir, separate workspace"
    );
    let beta_runner = runner_pid(&data, &beta.id);
    let alpha_runner = runner_pid(&data, &alpha.id);

    // Close a pane while its workspace still has a live sibling.
    client.stop_pane(beta.id.clone()).await.unwrap();
    wait_until("beta runner exit", || async { !pid_alive(beta_runner) }).await;
    assert!(
        listed(client, &beta).await.is_none(),
        "closed pane still listed: {:?}",
        listed(client, &beta).await.map(|p| p.status)
    );
    assert!(listed(client, &alpha).await.unwrap().status.is_live());

    // Close the last pane of the workspace; the same-directory workspace is untouched.
    client.stop_pane(alpha.id.clone()).await.unwrap();
    wait_until("alpha runner exit", || async { !pid_alive(alpha_runner) }).await;
    assert!(
        listed(client, &alpha).await.is_none(),
        "last closed pane still listed"
    );
    assert!(
        !workspace_exists(client, &alpha.workspace_id).await,
        "emptied workspace was not closed"
    );
    assert!(listed(client, &gamma).await.unwrap().status.is_live());
    assert!(workspace_exists(client, &gamma.workspace_id).await);
    assert!(proj.is_dir(), "workspace directory must stay on disk");

    // Restart on the same data dir: closed panes stay gone, gamma is reattached.
    h.stop().await;
    let h = start(&data, &config).await;
    let client = &h.client;
    assert!(
        listed(client, &alpha).await.is_none(),
        "alpha resurfaced after restart"
    );
    assert!(
        listed(client, &beta).await.is_none(),
        "beta resurfaced after restart"
    );
    assert!(
        !workspace_exists(client, &alpha.workspace_id).await,
        "closed workspace resurfaced after restart"
    );
    assert!(listed(client, &gamma).await.unwrap().status.is_live());

    // A new pane next to gamma must not share an address with any listed pane.
    let zeta = shell(
        client,
        &proj,
        "zeta",
        Some(gamma.workspace_id.clone()),
        false,
    )
    .await;
    let panes = client.list_panes().await.unwrap();
    let same_addr: Vec<_> = panes
        .iter()
        .filter(|p| {
            p.workspace_id == zeta.workspace_id
                && p.tab_num == zeta.tab_num
                && p.pane_num == zeta.pane_num
        })
        .map(|p| (p.title.clone(), p.status))
        .collect();
    assert_eq!(same_addr.len(), 1, "address collision: {same_addr:?}");

    h.stop().await;
}

/// A shell that exits normally (`exit`, code 0) is retired like a close: its runner exits and
/// the emptied workspace is closed. A non-zero exit stays visible as `Failed`.
#[tokio::test]
async fn normal_shell_exit_retires_the_pane_but_a_failure_is_kept() {
    let tmp = tempdir().unwrap();
    let data = tmp.path().join("data");
    let config = tmp.path().join("config");
    let _reaper = RunnerReaper(data.clone());
    let h = start(&data, &config).await;
    let client = &h.client;

    let ok = shell(client, &tmp.path().join("ok"), "ok", None, true).await;
    let bad = shell(client, &tmp.path().join("bad"), "bad", None, true).await;
    let ok_runner = runner_pid(&data, &ok.id);
    // Let the shells finish starting so the typed command is not lost.
    tokio::time::sleep(Duration::from_secs(2)).await;

    client
        .write_terminal(ok.id.clone(), b"exit\r".to_vec())
        .await
        .unwrap();
    wait_until("exited pane retired", || async {
        listed(client, &ok).await.is_none()
    })
    .await;
    wait_until("exited pane runner gone", || async {
        !pid_alive(ok_runner)
    })
    .await;
    assert!(!workspace_exists(client, &ok.workspace_id).await);

    client
        .write_terminal(bad.id.clone(), b"exit 3\r".to_vec())
        .await
        .unwrap();
    wait_until("failed pane marked Failed", || async {
        listed(client, &bad)
            .await
            .is_some_and(|p| p.status == tmate_domain::PaneStatus::Failed)
    })
    .await;
    assert!(workspace_exists(client, &bad.workspace_id).await);

    // The kept failure can still be dismissed by an explicit close.
    client.stop_pane(bad.id.clone()).await.unwrap();
    assert!(listed(client, &bad).await.is_none());
    assert!(!workspace_exists(client, &bad.workspace_id).await);

    h.stop().await;
}

/// Control: a runner lost underneath a live pane is not a close. The pane keeps its stable ID
/// and is restored live by the owner. Passes on 4d19e08 and must keep passing.
#[tokio::test]
async fn lost_runner_is_restored_not_retired() {
    let tmp = tempdir().unwrap();
    let data = tmp.path().join("data");
    let config = tmp.path().join("config");
    let _reaper = RunnerReaper(data.clone());
    let h = start(&data, &config).await;
    let client = &h.client;

    let eps = shell(client, &tmp.path().join("other"), "eps", None, true).await;
    let old_runner = runner_pid(&data, &eps.id);
    kill_pid(old_runner);
    wait_until("killed runner gone", || async { !pid_alive(old_runner) }).await;

    wait_until("eps restored with a new runner", || async {
        let live = listed(client, &eps)
            .await
            .is_some_and(|p| p.status.is_live());
        live && runner_descriptors(&data)
            .iter()
            .any(|(id, pid)| id == eps.id.as_str() && *pid != old_runner && pid_alive(*pid))
    })
    .await;
    let restored = listed(client, &eps).await.unwrap();
    assert_eq!(
        (restored.workspace_id, restored.tab_num, restored.pane_num),
        (eps.workspace_id, eps.tab_num, eps.pane_num)
    );

    h.stop().await;
}
