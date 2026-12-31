//! Remote pane output across hide / re-show over a real two-daemon Mesh.
//!
//! A viewer's `tmated` only pumps a remote pane while some L1 subscriber shows it. Output the
//! owner produces while the pane is hidden must still reach the viewer once it is shown again,
//! even when the remote pane never prints anything afterwards, and rapid hide/show toggling
//! must neither lose nor duplicate bytes.

use std::time::Duration;
use tempfile::tempdir;
use tmate_client::{ClientOptions, L1Subscription, SubscriptionMessage, TmateClient};
use tmate_domain::{PaneRecord, RuntimeKind};
use tmated::{DaemonConfig, TmatedEngine, default_ipc_endpoint, run_daemon};

struct RunnerReaper(Vec<std::path::PathBuf>);

impl Drop for RunnerReaper {
    fn drop(&mut self) {
        for data_dir in &self.0 {
            let Ok(entries) = std::fs::read_dir(data_dir.join("runners")) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(pid) = std::fs::read(&path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|v| v.get("pid").and_then(|p| p.as_u64()))
                else {
                    continue;
                };
                #[cfg(unix)]
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status();
                #[cfg(windows)]
                let _ = std::process::Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &pid.to_string()])
                    .status();
            }
        }
    }
}

fn config(tmp: &std::path::Path, name: &str) -> DaemonConfig {
    let data = tmp.join("data");
    let ipc = default_ipc_endpoint(&data, true);
    DaemonConfig {
        data_dir: data,
        config_dir: tmp.join("config"),
        ipc_endpoint: ipc,
        mesh_listen_addr: "127.0.0.1:0".into(),
        sandbox_mode: true,
        node_name: Some(name.into()),
        runner_binary: tmated::find_sibling_runner_binary(),
        repo_root_hint: None,
    }
}

fn client_for(cfg: &DaemonConfig) -> TmateClient {
    TmateClient::new(ClientOptions {
        ipc_endpoint: cfg.ipc_endpoint.clone(),
        data_dir: Some(cfg.data_dir.clone()),
        sandbox_mode: true,
        auto_spawn: false,
        daemon_binary: None,
    })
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

/// Mirror of the Desktop terminal buffer: applies pushed chunks by offset, and fills a gap
/// (pushed `start` beyond the local end) with a catch-up read, exactly like the Desktop does.
struct Mirror {
    pane: String,
    offset: u64,
    bytes: Vec<u8>,
}

impl Mirror {
    async fn apply(&mut self, viewer: &TmateClient, chunk: tmate_protocol::TerminalChunk) {
        if chunk.pane_id != self.pane {
            return;
        }
        let start = chunk.next_offset - chunk.data.len() as u64;
        if start > self.offset {
            let caught = viewer
                .read_terminal(self.pane.clone(), self.offset)
                .await
                .unwrap();
            let caught_start = caught.next_offset - caught.data.len() as u64;
            assert_eq!(caught_start, self.offset, "catch-up must start at our end");
            self.bytes.extend_from_slice(&caught.data);
            self.offset = caught.next_offset;
        }
        if chunk.next_offset > self.offset {
            let skip = (self.offset - start) as usize;
            self.bytes.extend_from_slice(&chunk.data[skip..]);
            self.offset = chunk.next_offset;
        }
    }

    /// Drain pushed messages for `ms`, applying every chunk of our pane.
    async fn pump(&mut self, sub: &mut L1Subscription, viewer: &TmateClient, ms: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, sub.next()).await {
            if let SubscriptionMessage::PaneOutput(chunk) = msg {
                self.apply(viewer, chunk).await;
            }
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

async fn owner_end(owner: &TmateClient, pane: &PaneRecord) -> (u64, String) {
    let chunk = owner.read_terminal(pane.id.clone(), 0).await.unwrap();
    (
        chunk.next_offset,
        String::from_utf8_lossy(&chunk.data).into_owned(),
    )
}

#[tokio::test]
async fn remote_output_written_while_hidden_reaches_viewer_on_reshow_without_further_output() {
    let tmp_a = tempdir().unwrap();
    let tmp_b = tempdir().unwrap();
    let _reaper = RunnerReaper(vec![tmp_a.path().join("data"), tmp_b.path().join("data")]);
    let cfg_a = config(tmp_a.path(), "viewer-a");
    let cfg_b = config(tmp_b.path(), "owner-b");
    let viewer = client_for(&cfg_a);
    let owner = client_for(&cfg_b);
    let engine_a = TmatedEngine::initialize(cfg_a).await.unwrap();
    let engine_b = TmatedEngine::initialize(cfg_b).await.unwrap();
    let task_a = tokio::spawn(run_daemon(engine_a.clone()));
    let task_b = tokio::spawn(run_daemon(engine_b.clone()));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (token, mesh_addr_a) = viewer.create_join_token().await.unwrap();
    owner.join_peer(mesh_addr_a, token).await.unwrap();

    let dir = tmp_b.path().join("remote");
    std::fs::create_dir_all(&dir).unwrap();
    let pane = owner
        .create_pane(
            "local".into(),
            dir.to_string_lossy().to_string(),
            Some("remote".into()),
            None,
            RuntimeKind::LoginShell,
            false,
            vec![],
            None,
            vec![],
        )
        .await
        .unwrap();
    wait_until("the remote pane to replicate to the viewer", || async {
        let _ = owner.sync_mesh_now().await;
        viewer
            .list_panes()
            .await
            .unwrap_or_default()
            .iter()
            .any(|p| p.id == pane.id)
    })
    .await;
    wait_until("the remote shell prompt", || async {
        owner_end(&owner, &pane).await.0 > 0
    })
    .await;

    let mut sub = viewer
        .subscribe(0, None, vec![pane.id.clone()])
        .await
        .unwrap();
    let mut mirror = Mirror {
        pane: pane.id.clone(),
        offset: 0,
        bytes: Vec::new(),
    };
    // Initial full read, as a freshly opened Desktop does (offset 0).
    let initial = viewer.read_terminal(pane.id.clone(), 0).await.unwrap();
    mirror.bytes = initial.data;
    mirror.offset = initial.next_offset;

    owner
        .write_terminal(pane.id.clone(), b"echo WORKING_$((4000+4886))\n".to_vec())
        .await
        .unwrap();
    for _ in 0..40 {
        mirror.pump(&mut sub, &viewer, 250).await;
        if mirror.text().contains("WORKING_8886") {
            break;
        }
    }
    assert!(
        mirror.text().contains("WORKING_8886"),
        "visible output must stream"
    );

    // Hide the remote pane and let the viewer-side pump stop.
    sub.set_visible_panes(Vec::new()).await.unwrap();
    mirror.pump(&mut sub, &viewer, 2500).await;

    // The final deliverable is written while hidden; afterwards the remote pane stays silent.
    owner
        .write_terminal(pane.id.clone(), b"echo FINAL_$((9000+62))\n".to_vec())
        .await
        .unwrap();
    wait_until("the owner to hold the final frame", || async {
        owner_end(&owner, &pane).await.1.contains("FINAL_9062")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (owner_offset, _) = owner_end(&owner, &pane).await;
    mirror.pump(&mut sub, &viewer, 300).await;
    assert!(!mirror.text().contains("FINAL_9062"));

    // Re-show: no further remote output, yet the final frame must arrive.
    sub.set_visible_panes(vec![pane.id.clone()]).await.unwrap();
    for _ in 0..20 {
        mirror.pump(&mut sub, &viewer, 250).await;
        if mirror.offset >= owner_offset {
            break;
        }
    }
    assert!(
        mirror.text().contains("FINAL_9062"),
        "re-shown remote pane stayed on the stale frame (mirror end {}, owner end {owner_offset})",
        mirror.offset
    );

    // Rapid hide/show toggling interleaved with output: nothing lost, nothing duplicated.
    for i in 0..12u32 {
        let visible = if i % 2 == 0 {
            Vec::new()
        } else {
            vec![pane.id.clone()]
        };
        sub.set_visible_panes(visible).await.unwrap();
        if i % 3 == 0 {
            owner
                .write_terminal(
                    pane.id.clone(),
                    format!("echo TOGGLE_$((100+{i}))\n").into_bytes(),
                )
                .await
                .unwrap();
        }
        mirror
            .pump(&mut sub, &viewer, 40 + u64::from(i % 4) * 300)
            .await;
    }
    sub.set_visible_panes(vec![pane.id.clone()]).await.unwrap();
    owner
        .write_terminal(pane.id.clone(), b"echo DONE_$((7000+7))\n".to_vec())
        .await
        .unwrap();
    for _ in 0..40 {
        mirror.pump(&mut sub, &viewer, 250).await;
        if mirror.text().contains("DONE_7007") {
            break;
        }
    }
    assert!(
        mirror.text().contains("DONE_7007"),
        "a pump must be running after rapid toggling"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    mirror.pump(&mut sub, &viewer, 500).await;
    // `read_terminal(0)` is a screen snapshot, so compare stream ends and per-token counts:
    // each command's expanded output must appear exactly once in the viewer's byte stream.
    let (owner_offset, _) = owner_end(&owner, &pane).await;
    assert_eq!(
        mirror.offset, owner_offset,
        "viewer must reach the owner's end"
    );
    let text = mirror.text();
    for token in [
        "WORKING_8886",
        "FINAL_9062",
        "TOGGLE_100",
        "TOGGLE_103",
        "TOGGLE_106",
        "TOGGLE_109",
        "DONE_7007",
    ] {
        assert_eq!(
            text.matches(token).count(),
            1,
            "{token} must appear exactly once (no loss, no duplication)"
        );
    }

    drop(sub);
    viewer.shutdown_daemon().await.unwrap();
    owner.shutdown_daemon().await.unwrap();
    let _ = task_a.await;
    let _ = task_b.await;
}
