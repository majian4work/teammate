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

/// Mirror of the Desktop terminal buffer, following the same rules as the Desktop's
/// `classify_live_chunk`: pushed chunks that continue the local end are applied, anything that
/// cannot be appended in place (a gap, an empty end announcement behind or ahead of us) triggers
/// one authoritative catch-up read, and a failed catch-up stays pending and is retried without
/// waiting for further output.
struct Mirror {
    pane: String,
    offset: u64,
    bytes: Vec<u8>,
    /// Simulate a transient `ReadTerminal` failure on the next catch-up.
    fail_next_catchup: bool,
    /// A catch-up is owed (gap seen, or the last attempt failed).
    dirty: bool,
    failed_catchups: u32,
    /// Ends of every empty announcement seen for our pane.
    empty_announcements: Vec<u64>,
}

/// Stream offset of a chunk's first byte, or `None` for a re-encoded screen snapshot longer than
/// the stream end it reports (which the runner allows; it is never an increment).
fn chunk_start(next_offset: u64, data: &[u8]) -> Option<u64> {
    next_offset.checked_sub(data.len() as u64)
}

impl Mirror {
    fn new(pane: String) -> Self {
        Self {
            pane,
            offset: 0,
            bytes: Vec::new(),
            fail_next_catchup: false,
            dirty: false,
            failed_catchups: 0,
            empty_announcements: Vec::new(),
        }
    }

    async fn catch_up(&mut self, viewer: &TmateClient) {
        self.dirty = true;
        if std::mem::take(&mut self.fail_next_catchup) {
            self.failed_catchups += 1;
            return;
        }
        let Ok(caught) = viewer.read_terminal(self.pane.clone(), self.offset).await else {
            self.failed_catchups += 1;
            return;
        };
        // A reply that is not a plain increment from our end (the stream went back, skipped
        // ahead, or is a re-encoded screen snapshot that may be longer than the stream end)
        // replaces the mirror: the runner no longer holds our end, so start over from it.
        match chunk_start(caught.next_offset, &caught.data) {
            Some(start) if caught.next_offset >= self.offset && start <= self.offset => {
                let skip = (self.offset - start) as usize;
                self.bytes.extend_from_slice(&caught.data[skip..]);
            }
            _ => self.bytes = caught.data,
        }
        self.offset = caught.next_offset;
        self.dirty = false;
    }

    async fn apply(&mut self, viewer: &TmateClient, chunk: tmate_protocol::TerminalChunk) {
        if chunk.pane_id != self.pane {
            return;
        }
        let empty = chunk.data.is_empty() && !chunk.exited;
        if empty {
            self.empty_announcements.push(chunk.next_offset);
        }
        let Some(start) = chunk_start(chunk.next_offset, &chunk.data) else {
            // A snapshot longer than its stream end is never an increment.
            self.bytes = chunk.data;
            self.offset = chunk.next_offset;
            return;
        };
        if chunk.next_offset < self.offset {
            if empty && chunk.next_offset == 0 {
                return;
            }
            if !empty && start == 0 {
                self.bytes = chunk.data;
                self.offset = chunk.next_offset;
                return;
            }
            self.catch_up(viewer).await;
            return;
        }
        if start > self.offset {
            self.catch_up(viewer).await;
            return;
        }
        if empty && chunk.next_offset == self.offset {
            return;
        }
        let skip = (self.offset - start) as usize;
        self.bytes.extend_from_slice(&chunk.data[skip..]);
        self.offset = chunk.next_offset;
    }

    /// Drain pushed messages for `ms`, applying every chunk of our pane, then retry an owed
    /// catch-up (the Desktop's bounded backoff timer) even when nothing else arrived.
    async fn pump(&mut self, sub: &mut L1Subscription, viewer: &TmateClient, ms: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, sub.next()).await {
            if let SubscriptionMessage::PaneOutput(chunk) = msg {
                self.apply(viewer, chunk).await;
            }
        }
        if self.dirty {
            self.catch_up(viewer).await;
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// Drain a subscription that keeps `pane` hidden; returns (pushed chunks, availability marks).
async fn drain_hidden(sub: &mut L1Subscription, pane: &str, ms: u64) -> (usize, usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    let (mut chunks, mut marks) = (0, 0);
    while let Ok(Some(msg)) = tokio::time::timeout_at(deadline, sub.next()).await {
        match msg {
            SubscriptionMessage::PaneOutput(c) if c.pane_id == pane => chunks += 1,
            SubscriptionMessage::PaneOutputAvailable { pane_id, .. } if pane_id == pane => {
                marks += 1
            }
            _ => {}
        }
    }
    (chunks, marks)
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
    let mut mirror = Mirror::new(pane.id.clone());
    // A second client (another Desktop window) keeps the pane hidden throughout.
    let mut hidden_sub = viewer.subscribe(0, None, Vec::new()).await.unwrap();
    // Initial full read, as a freshly opened Desktop does (offset 0).
    let initial = viewer.read_terminal(pane.id.clone(), 0).await.unwrap();
    mirror.bytes = initial.data;
    mirror.offset = initial.next_offset;

    owner
        .write_terminal(pane.id.clone(), b"echo WORKING_$((4000+4886))\r".to_vec())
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
        .write_terminal(pane.id.clone(), b"echo FINAL_$((9000+62))\r".to_vec())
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

    // Re-show: no further remote output, yet the final frame must arrive — even when the
    // catch-up triggered by the one-shot end announcement fails once.
    mirror.fail_next_catchup = true;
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
    assert_eq!(
        mirror.failed_catchups, 1,
        "the injected catch-up failure must have been hit and healed by a retry"
    );
    let (hidden_chunks, hidden_marks) = drain_hidden(&mut hidden_sub, &pane.id, 300).await;
    assert_eq!(
        hidden_chunks, 0,
        "a subscriber hiding the pane must not receive its bytes"
    );
    assert!(
        hidden_marks > 0,
        "a subscriber hiding the pane must still learn that output is available"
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
                    format!("echo TOGGLE_$((100+{i}))\r").into_bytes(),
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
        .write_terminal(pane.id.clone(), b"echo DONE_$((7000+7))\r".to_vec())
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

    // The owner's runner dies while the pane is hidden and is restored with a fresh process
    // whose byte stream restarts below the viewer's end.
    sub.set_visible_panes(Vec::new()).await.unwrap();
    mirror.pump(&mut sub, &viewer, 2500).await;
    let old_end = mirror.offset;
    let before = owner
        .list_panes()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == pane.id)
        .unwrap();
    let old_runner = before.runner_id.clone().expect("runner id");
    // Kill the runner process itself (`PaneRecord.runner_pid` is the shell), as an OOM kill would.
    let runner_pid = std::fs::read_dir(tmp_b.path().join("data").join("runners"))
        .unwrap()
        .flatten()
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<tmate_protocol::RunnerDescriptor>(&b).ok())
        .find(|d| d.runner_id == old_runner)
        .expect("runner descriptor")
        .pid;
    #[cfg(unix)]
    std::process::Command::new("kill")
        .args(["-9", &runner_pid.to_string()])
        .status()
        .unwrap();
    #[cfg(windows)]
    std::process::Command::new("taskkill")
        .args(["/F", "/T", "/PID", &runner_pid.to_string()])
        .status()
        .unwrap();
    let mut new_runner = None;
    for _ in 0..80 {
        if let Some(p) = owner
            .list_panes()
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|p| p.id == pane.id)
            && p.status.is_live()
            && p.runner_id.as_ref().is_some_and(|id| *id != old_runner)
        {
            new_runner = p.runner_id;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let new_runner = new_runner.expect("the owner must restore the crashed runner");
    wait_until("the viewer mirror to learn the new runner id", || async {
        let _ = owner.sync_mesh_now().await;
        viewer
            .list_panes()
            .await
            .unwrap_or_default()
            .iter()
            .any(|p| p.id == pane.id && p.runner_id.as_deref() == Some(new_runner.as_str()))
    })
    .await;
    owner
        .write_terminal(pane.id.clone(), b"echo AFTER_$((3000+33))\r".to_vec())
        .await
        .unwrap();
    wait_until("the restored shell to print", || async {
        owner_end(&owner, &pane).await.1.contains("AFTER_3033")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (new_end, _) = owner_end(&owner, &pane).await;
    assert!(
        new_end > 0 && new_end < old_end,
        "scenario needs the restarted stream to end below the viewer ({new_end} vs {old_end})"
    );
    mirror.empty_announcements.clear();
    sub.set_visible_panes(vec![pane.id.clone()]).await.unwrap();
    for _ in 0..20 {
        mirror.pump(&mut sub, &viewer, 250).await;
        if mirror.text().contains("AFTER_3033") {
            break;
        }
    }
    assert!(
        mirror.empty_announcements.contains(&new_end),
        "re-show must announce the restarted end ({:?})",
        mirror.empty_announcements
    );
    assert!(
        !mirror.empty_announcements.contains(&0),
        "the daemon must never announce an empty end of 0"
    );
    assert!(
        mirror.text().contains("AFTER_3033") && mirror.offset == new_end,
        "an end announcement behind the viewer must converge to the restarted runner's frame \
         (mirror end {}, owner end {new_end})",
        mirror.offset
    );

    // The owner daemon goes away while the pane stays shown (the viewer marks the peer
    // Offline and its pump stops), then comes back on the same Mesh address with the same
    // runners. Output must resume without the viewer re-sending its visible set.
    let owner_server_id = viewer
        .list_panes()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == pane.id)
        .unwrap()
        .server_id;
    let owner_mesh_addr = viewer
        .list_servers()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == owner_server_id || s.node_id.as_deref() == Some(&*owner_server_id))
        .and_then(|s| s.mesh_addr)
        .expect("owner mesh addr");
    owner.shutdown_daemon().await.unwrap();
    let _ = task_b.await;
    let peer_status = |want: tmate_domain::ServerStatus| {
        let viewer = &viewer;
        let owner_server_id = &owner_server_id;
        async move {
            let _ = viewer.sync_mesh_now().await;
            viewer
                .list_servers()
                .await
                .unwrap_or_default()
                .iter()
                .any(|s| {
                    (&s.id == owner_server_id || s.node_id.as_ref() == Some(owner_server_id))
                        && s.status == want
                })
        }
    };
    wait_until("the viewer to mark the owner offline", || {
        peer_status(tmate_domain::ServerStatus::Offline)
    })
    .await;
    mirror.pump(&mut sub, &viewer, 1500).await;
    let mut cfg_b = config(tmp_b.path(), "owner-b");
    cfg_b.mesh_listen_addr = owner_mesh_addr;
    let engine_b = TmatedEngine::initialize(cfg_b).await.unwrap();
    let task_b = tokio::spawn(run_daemon(engine_b.clone()));
    wait_until("the viewer to see the owner online again", || {
        peer_status(tmate_domain::ServerStatus::Online)
    })
    .await;
    owner
        .write_terminal(pane.id.clone(), b"echo BACK_$((5000+55))\r".to_vec())
        .await
        .unwrap();
    for _ in 0..40 {
        mirror.pump(&mut sub, &viewer, 250).await;
        if mirror.text().contains("BACK_5055") {
            break;
        }
    }
    assert!(
        mirror.text().contains("BACK_5055"),
        "a shown remote pane must resume streaming once its owner is back online"
    );

    drop(hidden_sub);
    drop(sub);
    viewer.shutdown_daemon().await.unwrap();
    owner.shutdown_daemon().await.unwrap();
    let _ = task_a.await;
    let _ = task_b.await;
}
