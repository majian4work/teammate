//! Copilot working state from its OSC 7501 terminal status sequence.
//!
//! Copilot CLI writes `ESC ] 7501 ; state=<idle|working|done|blocked|error>:app=copilot[:kind=..] ST`
//! (ST = `ESC \`; BEL is also accepted) whenever its program status changes. The owning `tmated`
//! scans the bytes its local headless output pump already reads (seeded at the runner's live end,
//! so scrollback is never replayed) and uses the latest state of the current session for the
//! existing `agent_turn_active` presentation signal. Hooks remain the fallback until a state is
//! observed. Terminal output never authorizes actions, establishes liveness or closes a pane.

use crate::TmatedEngine;
use crate::handlers::panes::PaneUpdate;
use tmate_domain::{PaneRecord, PaneStatus, RuntimeKind};

const PREFIX: &[u8] = b"\x1b]7501;";
/// Longest payload kept while waiting for a terminator split across reads.
const MAX_PAYLOAD: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopilotOscState {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

impl CopilotOscState {
    /// Whether the agent is still inside a request (including waiting on the user).
    pub(crate) fn turn_active(self) -> bool {
        matches!(self, Self::Working | Self::Blocked)
    }

    fn parse(payload: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(payload).ok()?;
        let mut state = None;
        let mut app = None;
        for field in text.split([':', ';']) {
            match field.split_once('=') {
                Some(("state", v)) => state = Some(v),
                Some(("app", v)) => app = Some(v),
                _ => {}
            }
        }
        if app != Some("copilot") {
            return None;
        }
        match state? {
            "idle" => Some(Self::Idle),
            "working" => Some(Self::Working),
            "done" => Some(Self::Done),
            "blocked" => Some(Self::Blocked),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

enum Terminator {
    /// Payload length and terminator length.
    Found(usize, usize),
    /// The stream ended inside the payload.
    Incomplete,
    /// The sequence was cancelled by another escape at this payload offset.
    Aborted(usize),
}

fn find_terminator(body: &[u8]) -> Terminator {
    for (j, &b) in body.iter().enumerate().take(MAX_PAYLOAD + 1) {
        match b {
            0x07 => return Terminator::Found(j, 1),
            0x1b => {
                return match body.get(j + 1) {
                    Some(b'\\') => Terminator::Found(j, 2),
                    Some(_) => Terminator::Aborted(j),
                    None => Terminator::Incomplete,
                };
            }
            0x18 | 0x1a => return Terminator::Aborted(j),
            _ => {}
        }
    }
    if body.len() > MAX_PAYLOAD {
        Terminator::Aborted(MAX_PAYLOAD)
    } else {
        Terminator::Incomplete
    }
}

/// Incremental scanner for one contiguous PTY byte stream.
#[derive(Debug, Default)]
pub(crate) struct Osc7501Scanner {
    carry: Vec<u8>,
}

impl Osc7501Scanner {
    /// Drop any partial sequence, e.g. after a gap or a runner switch.
    pub(crate) fn reset(&mut self) {
        self.carry.clear();
    }

    /// Feed the next contiguous bytes and return the last complete Copilot state they finish.
    pub(crate) fn feed(&mut self, data: &[u8]) -> Option<CopilotOscState> {
        if self.carry.is_empty() {
            if !data.contains(&0x1b) {
                return None;
            }
            return self.scan(data);
        }
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(data);
        self.scan(&buf)
    }

    fn scan(&mut self, buf: &[u8]) -> Option<CopilotOscState> {
        let mut last = None;
        let mut i = 0;
        while let Some(rel) = buf[i..].iter().position(|&b| b == 0x1b) {
            let start = i + rel;
            let rest = &buf[start..];
            if rest.len() < PREFIX.len() {
                if PREFIX.starts_with(rest) {
                    self.carry = rest.to_vec();
                    break;
                }
                // An unrelated escape may still be followed by a real prefix start.
                i = start + 1;
                continue;
            }
            if !rest.starts_with(PREFIX) {
                i = start + 1;
                continue;
            }
            let body = &rest[PREFIX.len()..];
            match find_terminator(body) {
                Terminator::Found(end, term_len) => {
                    if let Some(state) = CopilotOscState::parse(&body[..end]) {
                        last = Some(state);
                    }
                    i = start + PREFIX.len() + end + term_len;
                }
                Terminator::Incomplete => {
                    self.carry = rest.to_vec();
                    break;
                }
                Terminator::Aborted(at) => i = start + PREFIX.len() + at,
            }
        }
        last
    }
}

pub(crate) fn is_copilot_pane(sess: &PaneRecord) -> bool {
    sess.runtime == RuntimeKind::CopilotCli
        || sess
            .detected_agent
            .as_deref()
            .is_some_and(|a| a.trim().eq_ignore_ascii_case("copilot"))
}

/// Pure owner-side application of an observed Copilot state. Approval / credential / exit states
/// are owned by their own events and never changed here.
pub(crate) fn apply_osc_turn_to_pane(sess: &mut PaneRecord, active: bool) -> bool {
    if !sess.status.is_live() || !is_copilot_pane(sess) {
        return false;
    }
    let mut changed = false;
    if sess.agent_turn_active != active {
        sess.agent_turn_active = active;
        changed = true;
    }
    if active {
        if sess.status == PaneStatus::Idle || sess.status == PaneStatus::Starting {
            sess.status = PaneStatus::Running;
            sess.unread_completed = false;
            changed = true;
        }
    } else {
        if sess.active_tool.take().is_some() {
            changed = true;
        }
        if sess.status == PaneStatus::Running {
            sess.status = PaneStatus::Idle;
            changed = true;
        }
    }
    changed
}

impl TmatedEngine {
    /// Apply a Copilot state seen on a local pane's live output stream.
    pub(crate) fn apply_copilot_osc_state(&self, pane_id: &str, state: CopilotOscState) {
        let active = state.turn_active();
        let update = self.update_local_pane(pane_id, |sess| {
            if !sess.status.is_live() || !is_copilot_pane(sess) {
                return false;
            }
            // Recorded under the pane write lock so a concurrent hook sees it atomically.
            self.agent_control.set_osc_turn(pane_id, active);
            apply_osc_turn_to_pane(sess, active)
        });
        match update {
            // Clients refresh on pane events; unchanged states stay silent.
            PaneUpdate::Updated(sess) => self.emit_event(
                "pane.updated",
                &sess.id,
                format!("Pane {} updated", sess.title),
                serde_json::json!({
                    "working_dir": sess.working_dir,
                    "detected_agent": sess.detected_agent,
                    "status": sess.status,
                    "agent_turn_active": sess.agent_turn_active,
                }),
            ),
            PaneUpdate::Failed(err) => {
                tracing::warn!(pane_id, error = %err, "failed to persist Copilot OSC state");
            }
            PaneUpdate::Unchanged(_) | PaneUpdate::Missing => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn osc(state: &str, term: &str) -> Vec<u8> {
        format!("\x1b]7501;state={state}:app=copilot{term}").into_bytes()
    }

    #[test]
    fn parses_bel_and_st_terminators_and_kind_suffix() {
        let mut s = Osc7501Scanner::default();
        assert_eq!(
            s.feed(&osc("working", "\x1b\\")),
            Some(CopilotOscState::Working)
        );
        assert_eq!(s.feed(&osc("idle", "\x07")), Some(CopilotOscState::Idle));
        assert_eq!(
            s.feed(b"\x1b]7501;state=blocked:app=copilot:kind=permission\x1b\\"),
            Some(CopilotOscState::Blocked)
        );
        // The last state in one read wins; surrounding output and other sequences are ignored.
        let mut mixed = b"text \x1b[31mred\x1b[0m \x1b]0;title\x07".to_vec();
        mixed.extend(osc("working", "\x1b\\"));
        mixed.extend(b"\x1b]9;4;3\x07more");
        mixed.extend(osc("done", "\x1b\\"));
        assert_eq!(s.feed(&mixed), Some(CopilotOscState::Done));
        assert_eq!(s.feed(b"plain output only"), None);
    }

    #[test]
    fn reassembles_sequences_split_at_every_byte() {
        let seq = osc("working", "\x1b\\");
        for split in 1..seq.len() {
            let mut s = Osc7501Scanner::default();
            let mut first = b"abc".to_vec();
            first.extend_from_slice(&seq[..split]);
            assert_eq!(s.feed(&first), None, "split at {split}");
            assert_eq!(
                s.feed(&seq[split..]),
                Some(CopilotOscState::Working),
                "split at {split}"
            );
        }
        // Three-way split including the BEL form.
        let seq = osc("idle", "\x07");
        let mut s = Osc7501Scanner::default();
        assert_eq!(s.feed(&seq[..3]), None);
        assert_eq!(s.feed(&seq[3..12]), None);
        assert_eq!(s.feed(&seq[12..]), Some(CopilotOscState::Idle));
    }

    #[test]
    fn finds_prefix_after_unrelated_escape_in_short_tail() {
        // Regression: a short tail starting with an unrelated ESC must not hide a real prefix
        // that begins later in the same tail.
        let mut s = Osc7501Scanner::default();
        assert_eq!(
            s.feed(&osc("working", "\x07")),
            Some(CopilotOscState::Working)
        );
        assert_eq!(s.feed(b"\x1b[0m\x1b]"), None);
        assert_eq!(
            s.feed(b"7501;state=idle:app=copilot\x07"),
            Some(CopilotOscState::Idle)
        );

        let leads: [&[u8]; 6] = [
            b"\x1b[0m",
            b"\x1b[m",
            b"\x1b",
            b"\x1b\x1b",
            b"\x1b]0;t\x07",
            b"\x1b]8;;\x1b\\",
        ];
        for lead in leads {
            for (state, want, term) in [
                ("idle", CopilotOscState::Idle, "\x07"),
                ("working", CopilotOscState::Working, "\x1b\\"),
            ] {
                let mut stream = lead.to_vec();
                stream.extend_from_slice(&osc(state, term));
                for split in 1..stream.len() {
                    let mut s = Osc7501Scanner::default();
                    let a = s.feed(&stream[..split]);
                    let b = s.feed(&stream[split..]);
                    assert_eq!(a.or(b), Some(want), "lead {lead:?} split at {split}");
                }
            }
        }
    }

    #[test]
    fn rejects_foreign_cancelled_and_oversized_sequences() {
        let mut s = Osc7501Scanner::default();
        assert_eq!(s.feed(b"\x1b]7501;state=working:app=other\x1b\\"), None);
        assert_eq!(s.feed(b"\x1b]7501;state=working\x1b\\"), None);
        assert_eq!(s.feed(b"\x1b]7501;state=bogus:app=copilot\x07"), None);
        // An escape inside the payload cancels it; the following real sequence still parses.
        let mut cancelled = b"\x1b]7501;state=working:app=cop\x1b[0m".to_vec();
        cancelled.extend(osc("idle", "\x1b\\"));
        assert_eq!(s.feed(&cancelled), Some(CopilotOscState::Idle));
        // An unterminated oversized payload is dropped instead of growing without bound.
        let mut big = b"\x1b]7501;".to_vec();
        big.extend(std::iter::repeat_n(b'x', MAX_PAYLOAD + 10));
        assert_eq!(s.feed(&big), None);
        assert!(s.carry.is_empty());
        // A reset (gap or new runner) drops a pending half.
        let seq = osc("working", "\x1b\\");
        assert_eq!(s.feed(&seq[..10]), None);
        s.reset();
        assert_eq!(s.feed(&seq[10..]), None);
    }

    fn copilot_pane(status: PaneStatus, turn: bool) -> PaneRecord {
        PaneRecord {
            status,
            agent_turn_active: turn,
            runtime: RuntimeKind::LoginShell,
            detected_agent: Some("Copilot".into()),
            ..Default::default()
        }
    }

    #[test]
    fn applies_turn_state_only_to_live_copilot_panes() {
        let mut p = copilot_pane(PaneStatus::Idle, false);
        assert!(apply_osc_turn_to_pane(&mut p, true));
        assert!(p.agent_turn_active && p.status == PaneStatus::Running);

        // Ctrl+C with no attached task: idle clears the turn and a stale tool label.
        p.active_tool = Some("bash".into());
        assert!(apply_osc_turn_to_pane(&mut p, false));
        assert!(!p.agent_turn_active && p.active_tool.is_none() && p.status == PaneStatus::Idle);
        assert!(!apply_osc_turn_to_pane(&mut p, false), "idempotent");

        // Approval keeps priority: OSC never rewrites the approval status.
        let mut a = copilot_pane(PaneStatus::NeedsApproval, true);
        assert!(!apply_osc_turn_to_pane(&mut a, true));
        assert!(apply_osc_turn_to_pane(&mut a, false));
        assert_eq!(a.status, PaneStatus::NeedsApproval);

        // Failure / exit is final; a plain shell or another agent is never driven by OSC.
        let mut f = copilot_pane(PaneStatus::Failed, false);
        assert!(!apply_osc_turn_to_pane(&mut f, true));
        let mut shell = copilot_pane(PaneStatus::Running, false);
        shell.detected_agent = None;
        assert!(!apply_osc_turn_to_pane(&mut shell, true));
        let mut claude = copilot_pane(PaneStatus::Running, false);
        claude.detected_agent = Some("Claude".into());
        assert!(!apply_osc_turn_to_pane(&mut claude, true));
        let mut direct = copilot_pane(PaneStatus::Idle, false);
        direct.runtime = RuntimeKind::CopilotCli;
        direct.detected_agent = None;
        assert!(apply_osc_turn_to_pane(&mut direct, true));
    }

    /// A live L1 subscriber (what Desktop uses) hears OSC-only state changes without waiting for
    /// an unrelated event, and repeated identical states produce no extra events.
    #[tokio::test]
    async fn osc_state_changes_reach_l1_subscribers_once() {
        use tmate_protocol::{
            ClientEnvelope, ClientRequest, ClientResponse, PROTOCOL_VERSION, read_frame,
            write_frame,
        };
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("osc-sub".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: true,
        };
        let engine = std::sync::Arc::new(TmatedEngine::initialize(cfg).await.unwrap());
        engine
            .persist_local_pane(&PaneRecord {
                id: "pane-sub".into(),
                workspace_id: "ws-sub".into(),
                server_id: "local".into(),
                runtime: RuntimeKind::LoginShell,
                detected_agent: Some("Copilot".into()),
                status: PaneStatus::Idle,
                ..Default::default()
            })
            .unwrap();

        let (mut client, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(crate::serve_client_stream(
            std::sync::Arc::clone(&engine),
            server_io,
        ));
        let env = ClientEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: "sub-osc".into(),
            idempotency_key: None,
            request: ClientRequest::Subscribe {
                since_revision: engine.current_revision(),
                expected_instance_id: Some(engine.instance_id().to_string()),
                visible_panes: vec![],
            },
        };
        write_frame(&mut client, &env).await.unwrap();
        async fn next_event(client: &mut tokio::io::DuplexStream) -> tmate_protocol::DaemonEvent {
            loop {
                let frame: ClientResponse =
                    tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(client))
                        .await
                        .expect("event within 5s")
                        .unwrap();
                if let ClientResponse::Event(ev) = frame {
                    return ev;
                }
            }
        }

        engine.apply_copilot_osc_state("pane-sub", CopilotOscState::Working);
        let ev = next_event(&mut client).await;
        assert_eq!(
            (ev.event_type.as_str(), ev.entity_id.as_str()),
            ("pane.updated", "pane-sub")
        );
        assert_eq!(ev.payload["agent_turn_active"], true);

        // Same state again: nothing to announce. The marker proves no event slipped in between.
        engine.apply_copilot_osc_state("pane-sub", CopilotOscState::Working);
        engine.emit_event("test.marker", "m", "marker", serde_json::json!({}));
        assert_eq!(next_event(&mut client).await.event_type, "test.marker");

        engine.apply_copilot_osc_state("pane-sub", CopilotOscState::Idle);
        let ev = next_event(&mut client).await;
        assert_eq!(ev.event_type, "pane.updated");
        assert_eq!(ev.payload["agent_turn_active"], false);
        assert_eq!(ev.payload["status"], "idle");
        engine.apply_copilot_osc_state("pane-sub", CopilotOscState::Done);
        engine.emit_event("test.marker", "m", "marker", serde_json::json!({}));
        assert_eq!(next_event(&mut client).await.event_type, "test.marker");

        drop(client);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;
    }

    /// Owner pump end-to-end: seeded at the runner's live end (no scrollback replay), sequences
    /// split across reads are reassembled, a gap drops a pending half, BEL also terminates.
    #[tokio::test]
    async fn owner_output_pump_applies_live_osc_without_replay() {
        use crate::env_sync_tests::{test_mock_runner_info, test_runner_ipc_endpoint};
        use std::sync::{Arc, Mutex};
        use tmate_protocol::{RunnerRequest, RunnerResponse, read_frame, write_frame};

        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_runner_ipc_endpoint(dir.path(), "osc-pump");
        let srv_ep = endpoint.clone();
        #[cfg(unix)]
        let listener = {
            let _ = std::fs::remove_file(&srv_ep);
            tokio::net::UnixListener::bind(&srv_ep).unwrap()
        };
        const HISTORY_END: u64 = 50;
        let (step_tx, step_rx) = tokio::sync::mpsc::unbounded_channel::<(u64, Vec<u8>)>();
        let step_rx = Arc::new(tokio::sync::Mutex::new(step_rx));
        let offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let offsets_srv = Arc::clone(&offsets);
        let mock = tokio::spawn(async move {
            loop {
                #[cfg(windows)]
                let mut stream = {
                    use tokio::net::windows::named_pipe::ServerOptions;
                    let srv = ServerOptions::new().create(&srv_ep).unwrap();
                    srv.connect().await.unwrap();
                    srv
                };
                #[cfg(unix)]
                let mut stream = listener.accept().await.unwrap().0;
                let step_rx = Arc::clone(&step_rx);
                let offsets = Arc::clone(&offsets_srv);
                tokio::spawn(async move {
                    let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await else {
                        return;
                    };
                    let resp = match req {
                        RunnerRequest::GetInfo => {
                            let mut info = test_mock_runner_info("run-osc", "pane-osc", 4242);
                            info.total_bytes_written = HISTORY_END;
                            RunnerResponse::Info(Box::new(info))
                        }
                        RunnerRequest::ReadOutput { since_offset, .. } => {
                            offsets.lock().unwrap().push(since_offset);
                            let Some((next_offset, data)) = step_rx.lock().await.recv().await
                            else {
                                return;
                            };
                            RunnerResponse::Output {
                                next_offset,
                                data,
                                exited: false,
                                exit_code: None,
                                working_dir: None,
                                detected_agent: None,
                                detected_agent_checked: false,
                                last_command_exit_code: None,
                                total_history_lines: None,
                                history_oldest_seq: None,
                                history_generation: None,
                            }
                        }
                        _ => RunnerResponse::Ok,
                    };
                    let _ = write_frame(&mut stream, &resp).await;
                });
            }
        });

        let cfg = crate::DaemonConfig {
            data_dir: dir.path().join("data"),
            config_dir: dir.path().join("config"),
            ipc_endpoint: dir.path().join("tmated.sock").display().to_string(),
            mesh_listen_addr: "127.0.0.1:0".into(),
            node_name: Some("osc-pump".into()),
            repo_root_hint: None,
            runner_binary: None,
            sandbox_mode: true,
        };
        let engine = TmatedEngine::initialize(cfg).await.unwrap();
        let pane = PaneRecord {
            id: "pane-osc".into(),
            workspace_id: "ws-osc".into(),
            server_id: "local".into(),
            runtime: RuntimeKind::LoginShell,
            detected_agent: Some("Copilot".into()),
            status: PaneStatus::Running,
            runner_id: Some("run-osc".into()),
            runner_socket: Some(endpoint),
            ..Default::default()
        };
        engine.persist_local_pane(&pane).unwrap();
        // Stale authority from a previous pump of this pane.
        engine.agent_control.set_osc_turn("pane-osc", true);
        engine.ensure_pane_output_pumps();

        let turn = |e: &TmatedEngine| {
            e.store
                .get_pane("pane-osc")
                .unwrap()
                .unwrap()
                .agent_turn_active
        };
        async fn wait_reads(offsets: &Mutex<Vec<u64>>, n: usize) {
            for _ in 0..300 {
                if offsets.lock().unwrap().len() >= n {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("pump did not issue read #{n}");
        }
        let mut cursor = HISTORY_END;
        let mut send = |data: Vec<u8>, gap: u64| {
            cursor += gap + data.len() as u64;
            step_tx.send((cursor, data)).unwrap();
        };
        let working = osc("working", "\x1b\\");
        let idle_bel = osc("idle", "\x07");

        wait_reads(&offsets, 1).await;
        assert_eq!(
            offsets.lock().unwrap()[0],
            HISTORY_END,
            "pump starts at the live end, never replaying scrollback"
        );
        assert_eq!(
            engine.agent_control.osc_turn("pane-osc"),
            None,
            "a rebuilt pump falls back to hooks until the next OSC"
        );
        let mut first = b"hi ".to_vec();
        first.extend_from_slice(&working[..6]);
        send(first, 0);
        wait_reads(&offsets, 2).await;
        assert!(!turn(&engine), "half a sequence is not a state");
        send(working[6..].to_vec(), 0);
        wait_reads(&offsets, 3).await;
        assert!(turn(&engine), "split sequence reassembled");

        // A gap (evicted ring) between the halves must not complete a stale sequence.
        send(idle_bel[..8].to_vec(), 0);
        wait_reads(&offsets, 4).await;
        send(idle_bel[8..].to_vec(), 1000);
        wait_reads(&offsets, 5).await;
        send(b"x".to_vec(), 0);
        wait_reads(&offsets, 6).await;
        assert!(turn(&engine), "stale half after a gap ignored");
        assert_eq!(
            engine.agent_control.osc_turn("pane-osc"),
            None,
            "a gap may have hidden a state change: hooks decide until the next OSC"
        );

        send(idle_bel.clone(), 0);
        wait_reads(&offsets, 7).await;
        assert!(!turn(&engine), "BEL-terminated idle ends the turn");
        assert_eq!(engine.agent_control.osc_turn("pane-osc"), Some(false));

        // A read ending in an unrelated CSI plus the first prefix bytes still reassembles.
        send(working.clone(), 0);
        wait_reads(&offsets, 8).await;
        assert!(turn(&engine));
        send(b"ok\x1b[0m\x1b]".to_vec(), 0);
        wait_reads(&offsets, 9).await;
        send(b"7501;state=idle:app=copilot\x07".to_vec(), 0);
        wait_reads(&offsets, 10).await;
        assert!(
            !turn(&engine),
            "idle after an adjacent CSI split is not lost"
        );

        let _ = engine.shutdown_tx.send(true);
        mock.abort();
    }
}
