//! Minimal persistent PTY/ConPTY pane host (`tmate-runner`) core.
//!
//! Deliberately avoids SQLite, Mesh networking, and GUI dependencies.
//! Keeps a bounded ring buffer with monotonic byte offsets and exposes a dedicated local IPC
//! endpoint so `tmated` can upgrade online and re-attach without killing live processes or
//! losing buffered terminal output.

pub mod agent_http;
pub mod hook_emit;
mod human_input;
mod vt_snapshot;

pub use agent_http::{
    AgentBridgeConfig, DEFAULT_HOOK_QUEUE_CAPACITY, DEFAULT_HOOK_SYNC_TIMEOUT,
    DEFAULT_MCP_WAIT_TIMEOUT, RunnerAgentBridge,
};
pub use hook_emit::{build_hook_body, parse_loopback_http_url, post_loopback_hook, run_hook_emit};

use human_input::HumanInputTracker;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tmate_protocol::{
    MIN_COMPAT_PROTOCOL_VERSION, MIN_COMPAT_VERSION, PROTOCOL_VERSION, RunnerDescriptor,
    RunnerInfo, RunnerRequest, RunnerResponse, read_frame, write_frame,
};
use tokio::io::{AsyncRead, AsyncWrite};
use vt_snapshot::RunnerVtScreen;

/// Default bounded output ring buffer per pane (2 MiB) to keep memory footprint tiny.
pub const DEFAULT_RING_CAPACITY: usize = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("pty error: {0}")]
    Pty(String),
    #[error("protocol error: {0}")]
    Protocol(#[from] tmate_protocol::ProtocolError),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Bounded ring buffer tracking a monotonic stream byte offset for lossless reconnect/re-attach.
#[derive(Debug)]
pub struct OutputRingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
    start_offset: u64,
    end_offset: u64,
}

impl OutputRingBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(64 * 1024)),
            capacity: capacity.max(1024),
            start_offset: 0,
            end_offset: 0,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        for &b in data {
            if self.buf.len() >= self.capacity {
                self.buf.pop_front();
                self.start_offset += 1;
            }
            self.buf.push_back(b);
            self.end_offset += 1;
        }
    }

    pub fn read_since(&self, since_offset: u64) -> (Vec<u8>, u64) {
        if since_offset >= self.end_offset {
            return (Vec::new(), self.end_offset);
        }
        let mut skip = since_offset.saturating_sub(self.start_offset) as usize;
        // If earlier bytes were evicted from the ring buffer, avoid starting mid-UTF-8
        // character or mid-ANSI CSI sequence (which would render orphaned escape fragments).
        if since_offset < self.start_offset && skip == 0 {
            let scan_limit = self.buf.len().min(128);
            if let Some(pos) = self
                .buf
                .iter()
                .take(scan_limit)
                .position(|&b| b == b'\x1b' || b == b'\n')
            {
                skip = if self.buf[pos] == b'\n' { pos + 1 } else { pos };
            }
        }
        let data: Vec<u8> = self.buf.iter().skip(skip).copied().collect();
        (data, self.end_offset)
    }

    pub fn start_offset(&self) -> u64 {
        self.start_offset
    }

    pub fn end_offset(&self) -> u64 {
        self.end_offset
    }
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub runner_id: String,
    pub pane_id: String,
    pub program: String,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    pub scrollback_lines: Option<u32>,
}

/// Incremental OSC 7 (`\x1b]7;file://host/path`) and Windows OSC 9;9 (`\x1b]9;9;path`)
/// working-directory scanner for raw PTY byte streams (handles chunk-split sequences).
#[derive(Default)]
struct OscCwdScanner {
    state: u8, // 0=ground, 1=saw ESC, 2=in OSC, 3=in OSC saw ESC
    buf: Vec<u8>,
}

impl OscCwdScanner {
    fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        let mut latest: Option<String> = None;
        for &b in bytes {
            match self.state {
                0 => {
                    if b == 0x1b {
                        self.state = 1;
                    }
                }
                1 => {
                    if b == b']' {
                        self.buf.clear();
                        self.state = 2;
                    } else if b == 0x1b {
                        self.state = 1;
                    } else {
                        self.state = 0;
                    }
                }
                2 => {
                    if b == 0x07 {
                        if let Some(cwd) = Self::parse_osc(&self.buf) {
                            latest = Some(cwd);
                        }
                        self.buf.clear();
                        self.state = 0;
                    } else if b == 0x1b {
                        self.state = 3;
                    } else if self.buf.len() < 4096 {
                        self.buf.push(b);
                    } else {
                        self.buf.clear();
                        self.state = 0;
                    }
                }
                3 => {
                    if b == b'\\' {
                        if let Some(cwd) = Self::parse_osc(&self.buf) {
                            latest = Some(cwd);
                        }
                        self.buf.clear();
                        self.state = 0;
                    } else {
                        self.buf.clear();
                        self.state = if b == 0x1b { 1 } else { 0 };
                    }
                }
                _ => self.state = 0,
            }
        }
        latest
    }

    fn parse_osc(raw: &[u8]) -> Option<String> {
        let s = std::str::from_utf8(raw).ok()?;
        if let Some(rest) = s.strip_prefix("9;9;") {
            let trimmed = rest.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        if let Some(rest) = s.strip_prefix("7;") {
            let uri = rest.trim();
            let after_scheme = uri.strip_prefix("file://")?;
            let slash_idx = after_scheme.find('/')?;
            let mut path = Self::percent_decode(&after_scheme[slash_idx..]);
            // Windows file:///C:/foo -> C:/foo
            if path.len() >= 3
                && path.as_bytes()[0] == b'/'
                && path.as_bytes()[1].is_ascii_alphabetic()
                && path.as_bytes()[2] == b':'
            {
                path.remove(0);
            }
            let trimmed = path.trim();
            return (!trimmed.is_empty()).then(|| trimmed.to_string());
        }
        None
    }

    fn percent_decode(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && let (Some(hi), Some(lo)) = (
                    (bytes[i + 1] as char).to_digit(16),
                    (bytes[i + 2] as char).to_digit(16),
                )
            {
                out.push(((hi << 4) | lo) as u8);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// Incremental OSC 133 D (`\x1b]133;D` / `\x1b]133;D;<exit_code>[;k=v...]`) shell-integration
/// command-completion scanner for raw PTY byte streams (handles chunk-split sequences).
#[derive(Default)]
struct OscCommandScanner {
    state: u8, // 0=ground, 1=saw ESC, 2=in OSC, 3=in OSC saw ESC
    buf: Vec<u8>,
}

impl OscCommandScanner {
    fn feed(&mut self, bytes: &[u8]) -> Option<i32> {
        let mut latest: Option<i32> = None;
        for &b in bytes {
            match self.state {
                0 => {
                    if b == 0x1b {
                        self.state = 1;
                    }
                }
                1 => {
                    if b == b']' {
                        self.buf.clear();
                        self.state = 2;
                    } else if b == 0x1b {
                        self.state = 1;
                    } else {
                        self.state = 0;
                    }
                }
                2 => {
                    if b == 0x07 {
                        if let Some(code) = Self::parse_osc(&self.buf) {
                            latest = Some(code);
                        }
                        self.buf.clear();
                        self.state = 0;
                    } else if b == 0x1b {
                        self.state = 3;
                    } else if self.buf.len() < 1024 {
                        self.buf.push(b);
                    } else {
                        self.buf.clear();
                        self.state = 0;
                    }
                }
                3 => {
                    if b == b'\\' {
                        if let Some(code) = Self::parse_osc(&self.buf) {
                            latest = Some(code);
                        }
                        self.buf.clear();
                        self.state = 0;
                    } else {
                        self.buf.clear();
                        self.state = if b == 0x1b { 1 } else { 0 };
                    }
                }
                _ => self.state = 0,
            }
        }
        latest
    }

    fn parse_osc(raw: &[u8]) -> Option<i32> {
        let s = std::str::from_utf8(raw).ok()?;
        let rest = s.strip_prefix("133;D")?;
        if rest.is_empty() {
            return Some(0);
        }
        let after_semi = rest.strip_prefix(';')?;
        let first_field = after_semi.split(';').next().unwrap_or("").trim();
        if first_field.is_empty() || first_field.contains('=') {
            // Optional params without explicit exit code (e.g. `133;D;aid=123`).
            return Some(0);
        }
        first_field.parse::<i32>().ok()
    }
}

struct SharedPtyState {
    command_display: String,
    working_dir: String,
    child_pid: u32,
    pty_started: bool,
    ring: OutputRingBuffer,
    vt: RunnerVtScreen,
    osc_cwd: OscCwdScanner,
    osc_cmd: OscCommandScanner,
    /// `(ring_end_offset, exit_code)` recorded when an OSC 133 D sequence finishes.
    last_command_done: Option<(u64, i32)>,
    last_os_probe: Option<std::time::Instant>,
    trailing_probe_due: Option<std::time::Instant>,
    running: bool,
    exit_code: Option<i32>,
    /// Latest complete agent scan (`Found` / `Absent`), shared so a reader that did not trigger
    /// the (rate-limited) OS probe still receives its result once.
    last_agent_probe: Option<Option<String>>,
    /// Bumped on every complete agent scan; readers track the last one they reported.
    agent_probe_seq: u64,
    /// `(ring end offset, history metadata)` a reader that consumed output up to that offset is
    /// known to hold (the metadata when the output reached it, or later metadata a response
    /// ending there delivered), oldest first, so a reader's first request knows what it already
    /// has from its `since_offset` alone. A change with no new output (resize reflow) is not
    /// recorded until a response delivers it, so it reaches the next reader at that offset.
    history_marks: std::collections::VecDeque<(u64, HistoryMeta)>,
}

/// `(total_history_lines, history_oldest_seq, history_generation)`.
type HistoryMeta = (u64, u64, u64);

const MAX_HISTORY_MARKS: usize = 512;

impl SharedPtyState {
    fn history_meta(&self) -> HistoryMeta {
        (
            self.vt.total_history_lines(),
            self.vt.history_oldest_seq(),
            self.vt.history_generation(),
        )
    }

    /// Record the current history metadata as held by readers at the current ring end (after new
    /// output, or after a response ending there delivered it).
    fn mark_history(&mut self) {
        let meta = self.history_meta();
        let end = self.ring.end_offset();
        match self.history_marks.back_mut() {
            Some((_, last)) if *last == meta => {}
            Some((off, last)) if *off == end => *last = meta,
            _ => {
                if self.history_marks.len() >= MAX_HISTORY_MARKS {
                    self.history_marks.pop_front();
                }
                self.history_marks.push_back((end, meta));
            }
        }
    }

    /// Record that a response ending at `offset` with history `meta` reached its reader. Skipped
    /// when output or history moved on since that response was built: a newer mark (from new
    /// output or a newer delivered response) must never be replaced by an older response's.
    fn commit_delivered_history(&mut self, offset: u64, meta: HistoryMeta) {
        if self.ring.end_offset() == offset && self.history_meta() == meta {
            self.mark_history();
        }
    }

    /// History metadata a reader that consumed output up to `offset` already has (`None` when
    /// `offset` predates the recorded marks).
    fn history_at(&self, offset: u64) -> Option<HistoryMeta> {
        self.history_marks
            .iter()
            .rev()
            .find(|(off, _)| *off <= offset)
            .map(|(_, meta)| *meta)
    }
}

/// Per-reader (per L2 connection) report state for `ReadOutput`. Delta-encoded fields
/// (history metadata) and one-shot observations (agent scans) are tracked per reader, so one
/// reader's reads never swallow a change another reader still needs.
///
/// A fresh cursor (the first request of a connection; production `tmated` opens one connection
/// per request) has no history of its own: history deltas are taken against the metadata at its
/// `since_offset`, and agent scans completed before it connected are not replayed. Otherwise
/// every short connection would re-report the same state and bypass `wait_ms`.
#[derive(Debug, Default)]
pub struct OutputReaderCursor {
    last_reported_history: Option<HistoryMeta>,
    /// `None` until the first request: then the latest scan this reader has accounted for.
    reported_agent_probe_seq: Option<u64>,
    /// `(ring end, history)` the last built response would hand over to later readers at that
    /// offset. Shared only once the response frame is actually written
    /// ([`PtyPaneHost::commit_delivered`]), so a failed write never consumes a change.
    undelivered_history: Option<(u64, HistoryMeta)>,
}

/// Bound on how long the waiter lets the PTY reader drain bytes the child wrote before it
/// exited. ConPTY may never deliver EOF while the pseudoconsole stays open, so the drain also
/// ends once the reader has been quiet for [`PTY_TAIL_QUIET`].
const PTY_TAIL_DRAIN_MAX: std::time::Duration = std::time::Duration::from_millis(1500);
const PTY_TAIL_QUIET: std::time::Duration = std::time::Duration::from_millis(150);

/// After the child exits, let the reader thread push the remaining PTY output into the ring
/// before `running` flips to false, so a consumer that stops on `exited` never misses the
/// tail. Returns when the reader stops (EOF / error), goes quiet, or the bound elapses.
fn drain_pty_tail(ring_end: impl Fn() -> u64, reader_done: &std::sync::mpsc::Receiver<()>) {
    let deadline = std::time::Instant::now() + PTY_TAIL_DRAIN_MAX;
    let mut last_end = ring_end();
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return;
        }
        match reader_done.recv_timeout(PTY_TAIL_QUIET.min(deadline - now)) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let end = ring_end();
                if end == last_end {
                    return;
                }
                last_end = end;
            }
        }
    }
}

pub struct PtyPaneHost {
    runner_id: String,
    pane_id: String,
    started_at: chrono::DateTime<chrono::Utc>,
    agent_bridge: Arc<RunnerAgentBridge>,
    state: Arc<Mutex<SharedPtyState>>,
    output_notify: Arc<tokio::sync::Notify>,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    last_size: Mutex<(u16, u16)>,
    killer: Arc<Mutex<Option<Box<dyn portable_pty::ChildKiller + Send + Sync>>>>,
    human_input: Mutex<HumanInputTracker>,
}

/// Write all of `data` and flush, returning how many bytes reached the writer even on error.
fn write_fully(w: &mut (dyn Write + Send), data: &[u8]) -> (usize, std::io::Result<()>) {
    let mut written = 0;
    while written < data.len() {
        match w.write(&data[written..]) {
            Ok(0) => {
                return (
                    written,
                    Err(std::io::Error::from(std::io::ErrorKind::WriteZero)),
                );
            }
            Ok(n) => written += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return (written, Err(e)),
        }
    }
    (written, w.flush())
}

impl PtyPaneHost {
    /// Create a runner host whose loopback Agent HTTP endpoint & token are already live,
    /// waiting for `RunnerRequest::StartPty` to spawn the child PTY with materialized agent wiring.
    pub fn new_pending(
        runner_id: String,
        pane_id: String,
        working_dir: PathBuf,
        cols: u16,
        rows: u16,
        bridge_config: AgentBridgeConfig,
    ) -> Result<Self, RunnerError> {
        let init_cols = cols.max(20);
        let init_rows = rows.max(8);
        let agent_bridge = RunnerAgentBridge::start(bridge_config)?;
        let state = Arc::new(Mutex::new(SharedPtyState {
            command_display: String::new(),
            working_dir: working_dir.to_string_lossy().to_string(),
            child_pid: 0,
            pty_started: false,
            ring: OutputRingBuffer::new(DEFAULT_RING_CAPACITY),
            vt: RunnerVtScreen::new(init_cols, init_rows),
            osc_cwd: OscCwdScanner::default(),
            osc_cmd: OscCommandScanner::default(),
            last_command_done: None,
            last_os_probe: None,
            trailing_probe_due: None,
            running: true,
            exit_code: None,
            last_agent_probe: None,
            agent_probe_seq: 0,
            history_marks: std::collections::VecDeque::new(),
        }));
        state.lock().expect("pty state lock").mark_history();
        Ok(Self {
            runner_id,
            pane_id,
            started_at: chrono::Utc::now(),
            human_input: Mutex::new(HumanInputTracker::new(std::time::Instant::now())),
            agent_bridge,
            state,
            output_notify: Arc::new(tokio::sync::Notify::new()),
            writer: Arc::new(Mutex::new(None)),
            master: Arc::new(Mutex::new(None)),
            last_size: Mutex::new((init_cols, init_rows)),
            killer: Arc::new(Mutex::new(None)),
        })
    }

    pub fn spawn(spec: SpawnSpec) -> Result<Self, RunnerError> {
        Self::spawn_with_bridge_config(spec, AgentBridgeConfig::default())
    }

    pub fn spawn_with_bridge_config(
        spec: SpawnSpec,
        bridge_config: AgentBridgeConfig,
    ) -> Result<Self, RunnerError> {
        let host = Self::new_pending(
            spec.runner_id.clone(),
            spec.pane_id.clone(),
            spec.working_dir.clone(),
            spec.cols,
            spec.rows,
            bridge_config,
        )?;
        host.start_pty(spec)?;
        Ok(host)
    }

    pub fn agent_bridge(&self) -> &Arc<RunnerAgentBridge> {
        &self.agent_bridge
    }

    pub fn start_pty(&self, spec: SpawnSpec) -> Result<(), RunnerError> {
        {
            let st = self.state.lock().expect("pty state lock");
            if st.pty_started {
                return Err(RunnerError::Pty("pty already started".to_string()));
            }
        }

        let init_cols = spec.cols.max(20);
        let init_rows = spec.rows.max(8);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: init_rows,
                cols: init_cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| RunnerError::Pty(e.to_string()))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        for arg in &spec.args {
            cmd.arg(arg);
        }
        let resolved_dir = expand_tilde(&spec.working_dir);
        if resolved_dir.exists() {
            cmd.cwd(&resolved_dir);
        }
        for (k, v) in &spec.env {
            cmd.env(k, v);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| RunnerError::Pty(e.to_string()))?;
        let child_pid = child.process_id().unwrap_or(0);
        let killer = child.clone_killer();

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| RunnerError::Pty(e.to_string()))?;
        let pty_writer = pair
            .master
            .take_writer()
            .map_err(|e| RunnerError::Pty(e.to_string()))?;

        let command_display = if spec.args.is_empty() {
            spec.program.clone()
        } else {
            format!("{} {}", spec.program, spec.args.join(" "))
        };

        {
            let mut st = self.state.lock().expect("pty state lock");
            st.command_display = command_display;
            st.working_dir = spec.working_dir.to_string_lossy().to_string();
            st.child_pid = child_pid;
            st.pty_started = true;
            if let Some(limit) = spec.scrollback_lines {
                st.vt.set_scrollback_lines(limit);
            }
            st.vt.resize(init_cols, init_rows);
            st.mark_history();
        }
        *self.writer.lock().expect("pty writer lock") = Some(pty_writer);
        *self.master.lock().expect("pty master lock") = Some(pair.master);
        *self.last_size.lock().expect("pty last_size lock") = (init_cols, init_rows);
        *self.killer.lock().expect("killer lock") = Some(killer);

        // Background PTY reader thread feeding both the ring buffer and the live VT screen.
        let reader_state = Arc::clone(&self.state);
        let reader_notify = Arc::clone(&self.output_notify);
        #[cfg(windows)]
        let reader_writer = Arc::clone(&self.writer);
        let (reader_done_tx, reader_done_rx) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new()
            .name(format!("pty-read-{}", self.runner_id))
            .spawn(move || {
                // Dropped when the reader stops, which wakes the waiter thread.
                let _reader_done = reader_done_tx;
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let pty_writes = {
                                let mut st = reader_state.lock().expect("pty state lock");
                                st.ring.push(&buf[..n]);
                                st.vt.feed(&buf[..n]);
                                st.mark_history();
                                if let Some(cwd) = st.osc_cwd.feed(&buf[..n]) {
                                    st.working_dir = cwd;
                                }
                                if let Some(exit_code) = st.osc_cmd.feed(&buf[..n]) {
                                    let end_off = st.ring.end_offset();
                                    st.last_command_done = Some((end_off, exit_code));
                                }
                                st.vt.take_pty_writes()
                            };
                            reader_notify.notify_waiters();
                            // On Windows ConPTY, the host emits a DSR cursor-position query
                            // (`\x1b[6n`) on startup and blocks all shell output until it
                            // receives `\x1b[row;colR`. Since `read_output(0)` returns a VT
                            // snapshot rather than raw bytes, answer DSR queries directly so
                            // headless/unattached ConPTY panes never stall.
                            #[cfg(windows)]
                            if !pty_writes.is_empty()
                                && let Ok(mut guard) = reader_writer.lock()
                                && let Some(w) = guard.as_mut()
                            {
                                for reply in pty_writes {
                                    if reply.starts_with(b"\x1b[") && reply.ends_with(b"R") {
                                        let _ = w.write_all(&reply);
                                        let _ = w.flush();
                                    }
                                }
                            }
                            #[cfg(not(windows))]
                            let _ = pty_writes;
                        }
                        Err(_) => break,
                    }
                }
            })?;

        // Background child waiter thread updating exit status cleanly.
        let waiter_state = Arc::clone(&self.state);
        let waiter_notify = Arc::clone(&self.output_notify);
        std::thread::Builder::new()
            .name(format!("pty-wait-{}", self.runner_id))
            .spawn(move || {
                let code = child.wait().ok().map(|status| status.exit_code() as i32);
                drain_pty_tail(
                    || {
                        waiter_state
                            .lock()
                            .expect("pty state lock")
                            .ring
                            .end_offset()
                    },
                    &reader_done_rx,
                );
                {
                    let mut st = waiter_state.lock().expect("pty state lock");
                    st.running = false;
                    st.exit_code = code;
                }
                waiter_notify.notify_waiters();
            })?;

        Ok(())
    }

    pub fn info(&self) -> RunnerInfo {
        let st = self.state.lock().expect("pty state lock");
        let (live_cwd, detected_agent) = if st.running && st.child_pid > 0 {
            (
                live_process_cwd(st.child_pid).unwrap_or_else(|| st.working_dir.clone()),
                detect_live_agent(st.child_pid),
            )
        } else {
            (st.working_dir.clone(), None)
        };
        let (executable_path, build_mtime) = current_binary_metadata();
        RunnerInfo {
            runner_id: self.runner_id.clone(),
            pane_id: self.pane_id.clone(),
            pid: st.child_pid,
            command: st.command_display.clone(),
            working_dir: live_cwd,
            running: st.running,
            exit_code: st.exit_code,
            total_bytes_written: st.ring.end_offset(),
            ring_start_offset: st.ring.start_offset(),
            detected_agent,
            runner_version: Some(tmate_domain::BUILD_VERSION.to_string()),
            executable_path,
            build_mtime,
            started_at: Some(self.started_at),
            vt_snapshot_supported: true,
            agent_http_addr: Some(self.agent_bridge.addr().to_string()),
            agent_token: Some(self.agent_bridge.token().to_string()),
            total_history_lines: st.vt.total_history_lines(),
            history_oldest_seq: st.vt.history_oldest_seq(),
            history_generation: st.vt.history_generation(),
            scrollback_limit: st.vt.scrollback_limit(),
            human_input: Some(
                self.human_input
                    .lock()
                    .expect("human input lock")
                    .status(std::time::Instant::now()),
            ),
        }
    }

    /// Read output for a one-off in-process reader with no history of its own (no transport, so
    /// the response counts as delivered).
    pub fn read_output(&self, since_offset: u64) -> RunnerResponse {
        let mut cursor = OutputReaderCursor::default();
        let resp = self.read_output_for(since_offset, &mut cursor);
        self.commit_delivered(&mut cursor);
        resp
    }

    /// Call once the response last built for `cursor` was written to its reader: later readers
    /// resuming at that offset then no longer get its history changes re-reported.
    pub fn commit_delivered(&self, cursor: &mut OutputReaderCursor) {
        if let Some((offset, meta)) = cursor.undelivered_history.take() {
            self.state
                .lock()
                .expect("pty state lock")
                .commit_delivered_history(offset, meta);
        }
    }

    /// Read output for one reader; `cursor` must belong to that reader (one per L2 connection).
    pub fn read_output_for(
        &self,
        since_offset: u64,
        cursor: &mut OutputReaderCursor,
    ) -> RunnerResponse {
        let mut st = self.state.lock().expect("pty state lock");
        let end = st.ring.end_offset();
        let is_snapshot = end > 0
            && (since_offset == 0 || since_offset < st.ring.start_offset() || since_offset > end);
        let (data, next_offset) = if end == 0 {
            (Vec::new(), 0)
        } else if is_snapshot {
            // Initial attach/reconnect, evicted offset, or client offset from a prior runner
            // before reboot/crash restore: return a clean, self-contained ANSI VT snapshot.
            (st.vt.serialize_ansi_snapshot(), end)
        } else {
            st.ring.read_since(since_offset)
        };
        let (cur_total, cur_oldest, cur_gen) = st.history_meta();
        let baseline = if is_snapshot {
            None
        } else {
            cursor
                .last_reported_history
                .or_else(|| st.history_at(since_offset))
        };
        cursor.last_reported_history = Some((cur_total, cur_oldest, cur_gen));
        // Later short connections resuming here must not re-report what this response holds, but
        // only once it is actually delivered (`commit_delivered`).
        cursor.undelivered_history =
            (next_offset == end).then_some((end, (cur_total, cur_oldest, cur_gen)));
        let (total_history_lines, history_oldest_seq, history_generation) = match baseline {
            None => (Some(cur_total), Some(cur_oldest), Some(cur_gen)),
            Some((prev_total, prev_oldest, prev_gen)) => (
                (cur_total != prev_total).then_some(cur_total),
                (cur_oldest != prev_oldest).then_some(cur_oldest),
                (cur_gen != prev_gen).then_some(cur_gen),
            ),
        };
        let agent_probe_seq = st.agent_probe_seq;
        let reported_probe = *cursor
            .reported_agent_probe_seq
            .get_or_insert(agent_probe_seq);
        let exited = !st.running;
        let now = std::time::Instant::now();
        let trailing_due_now = st.trailing_probe_due.is_some_and(|due| now >= due);
        let (working_dir, detected_agent, detected_agent_checked) =
            if !data.is_empty() || exited || trailing_due_now {
                let probe_cooldown = std::time::Duration::from_millis(500);
                let should_probe_os = exited
                    || trailing_due_now
                    || st
                        .last_os_probe
                        .is_none_or(|t| now.saturating_duration_since(t) >= probe_cooldown);
                if should_probe_os {
                    st.last_os_probe = Some(now);
                    st.trailing_probe_due = None;
                    if st.running
                        && st.child_pid > 0
                        && let Some(os_cwd) = live_process_cwd(st.child_pid)
                    {
                        st.working_dir = os_cwd;
                    }
                    let scan = if st.running && st.child_pid > 0 {
                        scan_live_agent(st.child_pid)
                    } else {
                        AgentScan::Absent
                    };
                    let cwd = (!st.working_dir.is_empty()).then(|| st.working_dir.clone());
                    let complete = match scan {
                        AgentScan::Found(agent) => Some(Some(agent)),
                        AgentScan::Absent => Some(None),
                        AgentScan::Incomplete => None,
                    };
                    if let Some(agent) = complete.clone() {
                        st.last_agent_probe = Some(agent);
                        st.agent_probe_seq = st.agent_probe_seq.wrapping_add(1);
                        cursor.reported_agent_probe_seq = Some(st.agent_probe_seq);
                    }
                    match complete {
                        Some(agent) => (cwd, agent, true),
                        // An incomplete scan is "not checked", never "no agent".
                        None => (cwd, None, false),
                    }
                } else {
                    if st.trailing_probe_due.is_none()
                        && let Some(last) = st.last_os_probe
                    {
                        st.trailing_probe_due = Some(last + probe_cooldown);
                    }
                    let cwd = (!st.working_dir.is_empty()).then(|| st.working_dir.clone());
                    (cwd, None, false)
                }
            } else {
                (None, None, false)
            };
        // Hand this reader a complete scan another reader triggered and it has not seen yet.
        let (working_dir, detected_agent, detected_agent_checked) = match &st.last_agent_probe {
            Some(agent) if !detected_agent_checked && reported_probe != st.agent_probe_seq => {
                cursor.reported_agent_probe_seq = Some(st.agent_probe_seq);
                let cwd = working_dir
                    .or_else(|| (!st.working_dir.is_empty()).then(|| st.working_dir.clone()));
                (cwd, agent.clone(), true)
            }
            _ => (working_dir, detected_agent, detected_agent_checked),
        };
        let last_command_exit_code = st
            .last_command_done
            .filter(|(done_off, _)| {
                since_offset > 0 && *done_off > since_offset && *done_off <= next_offset
            })
            .map(|(_, code)| code);
        RunnerResponse::Output {
            next_offset,
            data,
            exited,
            exit_code: st.exit_code,
            working_dir,
            detected_agent,
            detected_agent_checked,
            last_command_exit_code,
            total_history_lines,
            history_oldest_seq,
            history_generation,
        }
    }

    pub fn read_history(
        &self,
        before_seq: Option<u64>,
        limit: u32,
        generation: Option<u64>,
    ) -> RunnerResponse {
        let st = self.state.lock().expect("pty state lock");
        let (lines, total_history_lines, oldest_seq, history_generation, has_more) =
            st.vt.read_history_page(before_seq, limit, generation);
        RunnerResponse::HistoryPage {
            lines,
            total_history_lines,
            oldest_seq,
            history_generation,
            has_more,
        }
    }

    pub fn search_history(
        &self,
        query: &str,
        case_sensitive: bool,
        max_matches: Option<u32>,
    ) -> RunnerResponse {
        let st = self.state.lock().expect("pty state lock");
        let (matches, total_history_lines, oldest_seq, history_generation, truncated) =
            st.vt.search_history(query, case_sensitive, max_matches);
        RunnerResponse::SearchMatches {
            matches,
            total_history_lines,
            oldest_seq,
            history_generation,
            truncated,
        }
    }

    pub fn set_scrollback_lines(&self, lines: u32) {
        let mut st = self.state.lock().expect("pty state lock");
        st.vt.set_scrollback_lines(lines);
    }

    /// Write human input (see [`Self::write_input_from`]).
    pub fn write_input(&self, data: &[u8]) -> Result<(), RunnerError> {
        self.write_input_from(data, false)
    }

    /// Write to the PTY, recording whether a human or Teammate itself produced the bytes.
    pub fn write_input_from(&self, data: &[u8], internal: bool) -> Result<(), RunnerError> {
        self.write_input_guarded(data, internal, None, None)
            .map(|_| ())
    }

    /// Like [`Self::write_input_from`], but first re-checks `guard` while holding the PTY writer
    /// lock, so no human keystroke can land between the check and the write. Returns the
    /// refusing human-input status (and writes nothing) when the guard fails.
    pub fn write_input_guarded(
        &self,
        data: &[u8],
        internal: bool,
        idle_guard: Option<&tmate_protocol::HumanIdleGuard>,
        write_token: Option<u64>,
    ) -> Result<Option<tmate_protocol::HumanInputStatus>, RunnerError> {
        let mut guard = self.writer.lock().expect("pty writer lock");
        let Some(w) = guard.as_mut() else {
            return Err(RunnerError::Pty("pty not started yet".to_string()));
        };
        if let Some(idle_guard) = idle_guard
            && let Some(status) = self
                .human_input
                .lock()
                .expect("human input lock")
                .refuse(idle_guard, std::time::Instant::now())
        {
            return Ok(Some(status));
        }
        let (written, result) = write_fully(w.as_mut(), data);
        // Bytes that reached the PTY count even when the write then failed: they are part of
        // the input line, so the write counter and draft state must cover them, or a guarded
        // Enter bound to the old counter could submit them mixed with a later write. Only a
        // write whose every byte reached the PTY reports its token (even if the flush failed).
        self.human_input
            .lock()
            .expect("human input lock")
            .record_write(
                &data[..written],
                internal,
                write_token,
                written == data.len(),
                std::time::Instant::now(),
            );
        result?;
        Ok(None)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), RunnerError> {
        let cols = cols.max(10);
        let rows = rows.max(4);
        let guard = self.master.lock().expect("pty master lock");
        let mut last = self.last_size.lock().expect("pty last_size lock");
        if *last != (cols, rows) {
            if let Some(master) = guard.as_ref() {
                master
                    .resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|e| RunnerError::Pty(e.to_string()))?;
            }
            let history_changed = {
                let mut st = self.state.lock().expect("pty state lock");
                let before = st.history_meta();
                st.vt.resize(cols, rows);
                st.history_meta() != before
            };
            *last = (cols, rows);
            if history_changed {
                // Wake long-polling readers so a reflow-only history change is reported.
                self.output_notify.notify_waiters();
            }
        }
        Ok(())
    }

    pub fn terminate(&self) {
        self.agent_bridge.shutdown();
        if let Some(mut killer) = self.killer.lock().expect("killer lock").take() {
            let _ = killer.kill();
        }
    }

    pub fn handle_request(&self, req: RunnerRequest) -> (RunnerResponse, bool) {
        match req {
            RunnerRequest::Hello {
                epoch,
                l0_supported,
                protocol_version: _,
                min_supported_protocol: _,
                app_version: _,
                control_capabilities: _,
            } => {
                if epoch != tmate_protocol::EPOCH {
                    return (
                        RunnerResponse::Error {
                            message: format!(
                                "foreign runner handshake epoch {epoch} (expected epoch {})",
                                tmate_protocol::EPOCH
                            ),
                        },
                        false,
                    );
                }
                // Runner handshake uses L0-style long compatibility: as long as L0 versions
                // overlap, tmated upgrades across L1/L2 PROTOCOL_VERSION bumps seamlessly
                // re-attach to running terminals without dropping panes.
                let Some(l0_version) = tmate_protocol::negotiate_l0_version(
                    tmate_protocol::L0_SUPPORTED,
                    l0_supported,
                ) else {
                    return (
                        RunnerResponse::Error {
                            message: format!(
                                "incompatible runner L0 version (daemon={l0_supported:?}, runner={:?}; upgrade to {MIN_COMPAT_VERSION} required)",
                                tmate_protocol::L0_SUPPORTED
                            ),
                        },
                        false,
                    );
                };
                (
                    RunnerResponse::HelloAck {
                        epoch: tmate_protocol::EPOCH,
                        l0_version,
                        l0_supported: tmate_protocol::L0_SUPPORTED,
                        protocol_version: PROTOCOL_VERSION,
                        min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
                        app_version: env!("CARGO_PKG_VERSION").to_string(),
                        control_capabilities: tmate_protocol::default_runner_control_capabilities(),
                        runner_id: self.runner_id.clone(),
                    },
                    false,
                )
            }
            RunnerRequest::GetInfo => (RunnerResponse::Info(Box::new(self.info())), false),
            RunnerRequest::ReadOutput { since_offset, .. } => {
                (self.read_output(since_offset), false)
            }
            RunnerRequest::WriteInput {
                data,
                internal,
                guard,
                write_token,
            } => match self.write_input_guarded(&data, internal, guard.as_ref(), write_token) {
                Ok(None) => (RunnerResponse::Ok, false),
                Ok(Some(human_input)) => (RunnerResponse::InputRejected { human_input }, false),
                Err(e) => (
                    RunnerResponse::Error {
                        message: e.to_string(),
                    },
                    false,
                ),
            },
            RunnerRequest::Resize { cols, rows } => match self.resize(cols, rows) {
                Ok(()) => (RunnerResponse::Ok, false),
                Err(e) => (
                    RunnerResponse::Error {
                        message: e.to_string(),
                    },
                    false,
                ),
            },
            RunnerRequest::StartPty {
                program,
                args,
                working_dir,
                env,
                cols,
                rows,
                scrollback_lines,
            } => {
                let spec = SpawnSpec {
                    runner_id: self.runner_id.clone(),
                    pane_id: self.pane_id.clone(),
                    program,
                    args,
                    working_dir: PathBuf::from(working_dir),
                    env,
                    cols,
                    rows,
                    scrollback_lines,
                };
                match self.start_pty(spec) {
                    Ok(()) => (RunnerResponse::Ok, false),
                    Err(e) => (
                        RunnerResponse::Error {
                            message: e.to_string(),
                        },
                        false,
                    ),
                }
            }
            RunnerRequest::ReadHistory {
                before_seq,
                limit,
                generation,
            } => (self.read_history(before_seq, limit, generation), false),
            RunnerRequest::SearchHistory {
                query,
                case_sensitive,
                max_matches,
            } => (
                self.search_history(&query, case_sensitive, max_matches),
                false,
            ),
            RunnerRequest::SetScrollbackLines { lines } => {
                self.set_scrollback_lines(lines);
                (RunnerResponse::Ok, false)
            }
            RunnerRequest::AttachAgentBridge => (
                RunnerResponse::Error {
                    message: "attach_agent_bridge must be handled on the stream loop".to_string(),
                },
                false,
            ),
            RunnerRequest::Terminate => {
                self.terminate();
                (RunnerResponse::Ok, true)
            }
            RunnerRequest::Unknown => (
                RunnerResponse::Unsupported {
                    message: "unsupported runner request".to_string(),
                },
                false,
            ),
        }
    }
}

fn live_process_cwd(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd"))
            .ok()
            .map(|p| p.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Inspect a PTY's root process and its descendant process tree to detect whether a known
/// coding agent CLI (`copilot`, `opencode`, `claude`, `codex`, `gemini`, `aider`, etc.) is
/// currently running directly or inside a shell.
pub fn detect_live_agent(root_pid: u32) -> Option<String> {
    match scan_live_agent(root_pid) {
        AgentScan::Found(agent) => Some(agent),
        AgentScan::Absent | AgentScan::Incomplete => None,
    }
}

/// Result of scanning a PTY's descendant process tree for a coding agent CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentScan {
    Found(String),
    /// The whole descendant tree was inspected and no agent is running.
    Absent,
    /// The scan hit its size/depth bound or could not read the process table, so the absence of
    /// an agent is unknown (reported to the daemon as "not checked").
    Incomplete,
}

#[cfg(any(target_os = "linux", target_os = "windows", test))]
const AGENT_SCAN_MAX_PROCS: usize = 64;
#[cfg(any(target_os = "linux", target_os = "windows", test))]
const AGENT_SCAN_MAX_DEPTH: u8 = 5;

pub fn scan_live_agent(root_pid: u32) -> AgentScan {
    #[cfg(target_os = "linux")]
    {
        let read_children = |pid: u32| -> Vec<u32> {
            let mut out = Vec::new();
            if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
                for task in tasks.flatten() {
                    if let Ok(raw) = std::fs::read_to_string(task.path().join("children")) {
                        out.extend(raw.split_whitespace().filter_map(|t| t.parse::<u32>().ok()));
                    }
                }
            }
            out
        };
        let mut queue = std::collections::VecDeque::new();
        let mut visited = std::collections::HashSet::new();
        queue.push_back((root_pid, 0u8));
        visited.insert(root_pid);

        while let Some((pid, depth)) = queue.pop_front() {
            if visited.len() > AGENT_SCAN_MAX_PROCS {
                return AgentScan::Incomplete;
            }
            let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .unwrap_or_default()
                .trim()
                .to_string();
            let argv: Vec<String> = std::fs::read(format!("/proc/{pid}/cmdline"))
                .unwrap_or_default()
                .split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if let Some(agent) = detect_agent_from_argv(&comm, &argv) {
                return AgentScan::Found(agent.to_string());
            }
            let children = read_children(pid);
            if depth >= AGENT_SCAN_MAX_DEPTH {
                if !children.is_empty() {
                    return AgentScan::Incomplete;
                }
                continue;
            }
            for child_pid in children {
                if visited.insert(child_pid) {
                    queue.push_back((child_pid, depth + 1));
                }
            }
        }
        AgentScan::Absent
    }
    #[cfg(target_os = "windows")]
    {
        scan_live_agent_windows(root_pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = root_pid;
        AgentScan::Incomplete
    }
}

#[cfg(test)]
fn detect_live_agent_from_snapshot(
    root_pid: u32,
    entries: &[(u32, u32, String)],
) -> Option<String> {
    match scan_live_agent_from_snapshot(root_pid, entries) {
        AgentScan::Found(agent) => Some(agent),
        AgentScan::Absent | AgentScan::Incomplete => None,
    }
}

#[cfg(any(target_os = "windows", test))]
fn scan_live_agent_from_snapshot(root_pid: u32, entries: &[(u32, u32, String)]) -> AgentScan {
    use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

    if root_pid == 0 {
        return AgentScan::Absent;
    }

    let mut exe_by_pid: HashMap<u32, &str> = HashMap::with_capacity(entries.len());
    let mut children: BTreeMap<u32, Vec<(u32, &str)>> = BTreeMap::new();
    for (pid, parent_pid, exe) in entries {
        exe_by_pid.insert(*pid, exe.as_str());
        children
            .entry(*parent_pid)
            .or_default()
            .push((*pid, exe.as_str()));
    }

    if let Some(root_exe) = exe_by_pid.get(&root_pid)
        && let Some(agent) = tmate_domain::detect_agent_from_exe_name(root_exe)
    {
        return AgentScan::Found(agent.to_string());
    }

    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();
    queue.push_back((root_pid, 0u8));
    visited.insert(root_pid);

    while let Some((pid, depth)) = queue.pop_front() {
        let Some(kids) = children.get(&pid) else {
            continue;
        };
        if visited.len() > AGENT_SCAN_MAX_PROCS || depth >= AGENT_SCAN_MAX_DEPTH {
            return AgentScan::Incomplete;
        }
        for (child_pid, exe) in kids {
            if let Some(agent) = tmate_domain::detect_agent_from_exe_name(exe) {
                return AgentScan::Found(agent.to_string());
            }
            if visited.insert(*child_pid) {
                queue.push_back((*child_pid, depth + 1));
            }
        }
    }
    AgentScan::Absent
}

#[cfg(target_os = "windows")]
fn scan_live_agent_windows(root_pid: u32) -> AgentScan {
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

    #[repr(C)]
    struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; 260],
    }

    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    if root_pid == 0 {
        return AgentScan::Absent;
    }

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return AgentScan::Incomplete;
    }

    let mut entries: Vec<(u32, u32, String)> = Vec::new();
    let mut entry = ProcessEntry32W {
        dw_size: std::mem::size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; 260],
    };

    let mut ok = unsafe { Process32FirstW(snap, &mut entry) };
    while ok != 0 {
        let end = entry
            .sz_exe_file
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.sz_exe_file.len());
        let exe = String::from_utf16_lossy(&entry.sz_exe_file[..end]);
        entries.push((entry.th32_process_id, entry.th32_parent_process_id, exe));
        ok = unsafe { Process32NextW(snap, &mut entry) };
    }
    unsafe {
        CloseHandle(snap);
    }

    scan_live_agent_from_snapshot(root_pid, &entries)
}

/// Match a process's `comm` and `argv` against known coding agent CLIs.
pub fn detect_agent_from_argv(comm: &str, argv: &[String]) -> Option<&'static str> {
    fn basename(s: &str) -> &str {
        let s = s.trim();
        let s = s.rsplit(['/', '\\']).next().unwrap_or(s);
        s.strip_suffix(".exe").unwrap_or(s)
    }

    fn match_token(raw: &str) -> Option<&'static str> {
        let lower = raw.to_ascii_lowercase();
        let base = basename(&lower);
        match base {
            "copilot" | "github-copilot" | "copilot-cli" => return Some("Copilot"),
            "opencode" | "opencode-cli" => return Some("OpenCode"),
            "claude" | "claude-code" => return Some("Claude"),
            "codex" | "codex-cli" => return Some("Codex"),
            "gemini" | "gemini-cli" => return Some("Gemini"),
            "aider" => return Some("Aider"),
            "goose" => return Some("Goose"),
            "amp" => return Some("Amp"),
            "cursor-agent" => return Some("Cursor"),
            "kiro-cli" | "kiro" => return Some("Kiro"),
            "cline" => return Some("Cline"),
            _ => {}
        }
        // Check scoped package paths (e.g. `.../node_modules/@github/copilot/...`).
        if lower.contains("@github/copilot") || lower.contains("/copilot-cli/") {
            return Some("Copilot");
        }
        if lower.contains("@anthropic-ai/claude-code") || lower.contains("/claude-code/") {
            return Some("Claude");
        }
        if lower.contains("@openai/codex") || lower.contains("/openai-codex/") {
            return Some("Codex");
        }
        if lower.contains("@google/gemini-cli") {
            return Some("Gemini");
        }
        if lower.contains("/opencode/") || lower.contains("opencode-ai") {
            return Some("OpenCode");
        }
        None
    }

    if let Some(hit) = match_token(comm) {
        return Some(hit);
    }
    let first = argv.first()?;
    if let Some(hit) = match_token(first) {
        return Some(hit);
    }

    // Handle `gh copilot ...`
    let first_base = basename(first).to_ascii_lowercase();
    if first_base == "gh"
        && argv
            .get(1)
            .is_some_and(|a| a.eq_ignore_ascii_case("copilot"))
    {
        return Some("Copilot");
    }

    // Handle runtime wrappers (`node`, `bun`, `deno`, `python`, `npx`, `uv`, `uvx`, `env`).
    let is_wrapper = matches!(
        first_base.as_str(),
        "node"
            | "nodejs"
            | "bun"
            | "deno"
            | "python"
            | "python3"
            | "npx"
            | "pnpx"
            | "uv"
            | "uvx"
            | "env"
    ) || first_base.starts_with("python3.");

    if is_wrapper {
        for arg in argv.iter().skip(1).take(4) {
            if arg.starts_with('-') {
                continue;
            }
            if let Some(hit) = match_token(arg) {
                return Some(hit);
            }
        }
    }
    None
}

fn current_binary_metadata() -> (Option<String>, Option<chrono::DateTime<chrono::Utc>>) {
    std::env::current_exe()
        .ok()
        .map(|p| {
            let mtime = std::fs::metadata(&p)
                .and_then(|m| m.modified())
                .ok()
                .map(chrono::DateTime::<chrono::Utc>::from);
            (Some(p.to_string_lossy().to_string()), mtime)
        })
        .unwrap_or((None, None))
}

fn expand_tilde(path: &std::path::Path) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if s == "~" || s.starts_with("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        if let Some(home) = home {
            return if s == "~" { home } else { home.join(&s[2..]) };
        }
    }
    path.to_path_buf()
}

impl PtyPaneHost {
    /// Event-driven long-poll read: registers notification before checking the ring buffer
    /// so zero wakeups are lost and idle terminals consume ~0% CPU.
    pub async fn read_output_async(
        &self,
        since_offset: u64,
        wait_ms: Option<u64>,
        cursor: &mut OutputReaderCursor,
    ) -> RunnerResponse {
        let notified = self.output_notify.notified();
        let resp = self.read_output_for(since_offset, cursor);
        let budget = wait_ms.unwrap_or(0).min(30_000);
        if budget == 0 {
            return resp;
        }
        // Long-poll only an empty frame that carries no observation; a frame from a trailing
        // probe (even with an incomplete agent scan) or with a history-metadata change returns
        // now, since the reader's cursor already counts it as reported.
        if let RunnerResponse::Output {
            ref data,
            exited,
            detected_agent_checked,
            ref working_dir,
            total_history_lines,
            history_oldest_seq,
            history_generation,
            ..
        } = resp
            && data.is_empty()
            && !exited
            && !detected_agent_checked
            && working_dir.is_none()
            && total_history_lines.is_none()
            && history_oldest_seq.is_none()
            && history_generation.is_none()
        {
            let mut wait_dur = std::time::Duration::from_millis(budget);
            if let Some(due) = self
                .state
                .lock()
                .expect("pty state lock")
                .trailing_probe_due
            {
                let remaining = due.saturating_duration_since(std::time::Instant::now());
                wait_dur = wait_dur.min(remaining);
            }
            let _ = tokio::time::timeout(wait_dur, notified).await;
            return self.read_output_for(since_offset, cursor);
        }
        resp
    }
}

/// Serve a single connected `tmated` control stream against a live `PtyPaneHost`.
pub async fn serve_runner_stream<S>(
    host: Arc<PtyPaneHost>,
    mut stream: S,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut cursor = OutputReaderCursor::default();
    while let Ok(req) = read_frame::<_, RunnerRequest>(&mut stream).await {
        if matches!(req, RunnerRequest::AttachAgentBridge) {
            if write_frame(&mut stream, &RunnerResponse::Ok).await.is_ok() {
                host.agent_bridge().serve_bridge_stream(stream).await;
            }
            return;
        }
        let (resp, should_exit) = match req {
            RunnerRequest::ReadOutput {
                since_offset,
                wait_ms,
            } => (
                host.read_output_async(since_offset, wait_ms, &mut cursor)
                    .await,
                false,
            ),
            other => host.handle_request(other),
        };
        if write_frame(&mut stream, &resp).await.is_err() {
            break;
        }
        host.commit_delivered(&mut cursor);
        if should_exit {
            let _ = shutdown_tx.send(true);
            break;
        }
    }
}

/// Serve `tmate-runner` on its dedicated local IPC endpoint (Unix socket on Unix, Named Pipe on Windows).
#[cfg(unix)]
pub async fn run_runner_ipc_server(
    host: Arc<PtyPaneHost>,
    endpoint: &str,
    descriptor_path: Option<&Path>,
) -> Result<(), RunnerError> {
    let sock_path = PathBuf::from(endpoint);
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = tokio::net::UnixListener::bind(&sock_path)?;

    if let Some(desc_path) = descriptor_path {
        if let Some(parent) = desc_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let info = host.info();
        let desc = RunnerDescriptor {
            runner_id: info.runner_id,
            pane_id: info.pane_id,
            endpoint: endpoint.to_string(),
            pid: std::process::id(),
            command: info.command,
            working_dir: info.working_dir,
            agent_http_addr: info.agent_http_addr,
            agent_token: info.agent_token,
        };
        std::fs::write(desc_path, serde_json::to_vec_pretty(&desc)?)?;
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&host);
                        let tx = shutdown_tx.clone();
                        tokio::spawn(async move {
                            serve_runner_stream(h, stream, tx).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("runner accept error: {e}");
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    let _ = std::fs::remove_file(&sock_path);
    if let Some(desc_path) = descriptor_path {
        let _ = std::fs::remove_file(desc_path);
    }
    Ok(())
}

#[cfg(windows)]
pub async fn run_runner_ipc_server(
    host: Arc<PtyPaneHost>,
    endpoint: &str,
    descriptor_path: Option<&Path>,
) -> Result<(), RunnerError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    if let Some(desc_path) = descriptor_path {
        if let Some(parent) = desc_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let info = host.info();
        let desc = RunnerDescriptor {
            runner_id: info.runner_id,
            pane_id: info.pane_id,
            endpoint: endpoint.to_string(),
            pid: std::process::id(),
            command: info.command,
            working_dir: info.working_dir,
            agent_http_addr: info.agent_http_addr,
            agent_token: info.agent_token,
        };
        std::fs::write(desc_path, serde_json::to_vec_pretty(&desc)?)?;
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(endpoint)?;

    loop {
        tokio::select! {
            conn_res = server.connect() => {
                conn_res?;
                let connected = server;
                server = ServerOptions::new().create(endpoint)?;
                let h = Arc::clone(&host);
                let tx = shutdown_tx.clone();
                tokio::spawn(async move {
                    serve_runner_stream(h, connected, tx).await;
                });
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }

    if let Some(desc_path) = descriptor_path {
        let _ = std::fs::remove_file(desc_path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn detect_agent_from_argv_matches_direct_and_wrapped_clis() {
        assert_eq!(
            detect_agent_from_argv("copilot", &["copilot".into()]),
            Some("Copilot")
        );
        assert_eq!(
            detect_agent_from_argv("opencode", &["/usr/local/bin/opencode".into()]),
            Some("OpenCode")
        );
        assert_eq!(
            detect_agent_from_argv(
                "node",
                &[
                    "node".into(),
                    "/home/u/.nvm/versions/node/v22/lib/node_modules/@github/copilot/index.js"
                        .into()
                ]
            ),
            Some("Copilot")
        );
        assert_eq!(
            detect_agent_from_argv(
                "node",
                &[
                    "node".into(),
                    "/usr/local/bin/claude".into(),
                    "--resume".into()
                ]
            ),
            Some("Claude")
        );
        assert_eq!(
            detect_agent_from_argv("gh", &["gh".into(), "copilot".into(), "suggest".into()]),
            Some("Copilot")
        );
        assert_eq!(
            detect_agent_from_argv("python3", &["python3".into(), "/venv/bin/aider".into()]),
            Some("Aider")
        );
        assert_eq!(detect_agent_from_argv("zsh", &["-zsh".into()]), None);
        assert_eq!(
            detect_agent_from_argv("python3", &["python3".into(), "train.py".into()]),
            None
        );
    }

    #[test]
    fn detect_live_agent_from_snapshot_detects_root_and_descendant_agents() {
        // Direct launch: root process itself is copilot.exe (with an MCP child).
        let direct = vec![
            (100, 1, "tmate-runner.exe".to_string()),
            (200, 100, "copilot.exe".to_string()),
            (300, 200, "computer-use-mcp.exe".to_string()),
        ];
        assert_eq!(
            detect_live_agent_from_snapshot(200, &direct).as_deref(),
            Some("Copilot")
        );

        // Shell-wrapped launch: pwsh.exe -> claude.exe.
        let wrapped = vec![
            (100, 1, "tmate-runner.exe".to_string()),
            (200, 100, "pwsh.exe".to_string()),
            (250, 200, "claude.exe".to_string()),
        ];
        assert_eq!(
            detect_live_agent_from_snapshot(200, &wrapped).as_deref(),
            Some("Claude")
        );

        // Plain shell with unrelated copilot.exe elsewhere in the snapshot.
        let plain_shell = vec![
            (200, 100, "pwsh.exe".to_string()),
            (210, 200, "git.exe".to_string()),
            (999, 1, "copilot.exe".to_string()),
        ];
        assert_eq!(detect_live_agent_from_snapshot(200, &plain_shell), None);
        assert_eq!(detect_live_agent_from_snapshot(0, &direct), None);
    }

    #[test]
    fn agent_scan_reports_incomplete_instead_of_absent_when_bounded() {
        let plain = vec![
            (200, 100, "pwsh.exe".to_string()),
            (210, 200, "git.exe".to_string()),
        ];
        assert_eq!(
            scan_live_agent_from_snapshot(200, &plain),
            AgentScan::Absent
        );

        // Agent below the depth bound: absence is unknown, not confirmed.
        let mut deep = vec![(200, 100, "pwsh.exe".to_string())];
        for depth in 1..=7u32 {
            deep.push((200 + depth, 199 + depth, "pwsh.exe".to_string()));
        }
        deep.push((300, 207, "copilot.exe".to_string()));
        assert_eq!(
            scan_live_agent_from_snapshot(200, &deep),
            AgentScan::Incomplete
        );

        // More descendants than the scan budget: unknown.
        let mut wide = vec![(200, 100, "pwsh.exe".to_string())];
        for i in 0..100u32 {
            wide.push((1000 + i, 200, "node.exe".to_string()));
            wide.push((5000 + i, 1000 + i, "node.exe".to_string()));
        }
        assert_eq!(
            scan_live_agent_from_snapshot(200, &wide),
            AgentScan::Incomplete
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_agent_scan_distinguishes_absent_from_incomplete() {
        use std::os::unix::process::CommandExt;
        let mut flat = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(scan_live_agent(flat.id()), AgentScan::Absent);
        let _ = std::process::Command::new("kill")
            .args(["-TERM", "--", &format!("-{}", flat.id())])
            .status();
        let _ = flat.wait();

        // Seven nested shells (each waits, so none is exec-optimized away) exceed the depth bound.
        let nest = r#"n=${N:-0}; if [ "$n" -lt 7 ]; then N=$((n+1)) sh -c "$S" & wait; else sleep 30 & wait; fi"#;
        let mut deep = std::process::Command::new("sh")
            .args(["-c", nest])
            .env("S", nest)
            .env_remove("N")
            .process_group(0)
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(scan_live_agent(deep.id()), AgentScan::Incomplete);
        let _ = std::process::Command::new("kill")
            .args(["-TERM", "--", &format!("-{}", deep.id())])
            .status();
        let _ = deep.wait();
    }

    #[test]
    fn ring_buffer_tracks_monotonic_offsets_under_eviction() {
        let mut ring = OutputRingBuffer::new(1024);
        ring.push(&vec![b'a'; 1000]);
        ring.push(&vec![b'b'; 500]);
        assert_eq!(ring.end_offset(), 1500);
        assert_eq!(ring.start_offset(), 476);

        let (tail, next) = ring.read_since(1490);
        assert_eq!(tail.len(), 10);
        assert!(tail.iter().all(|&b| b == b'b'));
        assert_eq!(next, 1500);
    }

    #[tokio::test]
    async fn pty_host_executes_command_and_retains_output_for_reattach() {
        let dir = tempdir().unwrap();
        let (program, args) = if cfg!(windows) {
            // Keep cmd.exe interactive until ConPTY flushes output; a one-shot
            // `cmd.exe /C echo ...` can exit before ConPTY renders the line.
            ("cmd.exe".to_string(), vec!["/Q".into()])
        } else {
            (
                "/bin/sh".to_string(),
                vec!["-c".into(), "echo hello-tmate".into()],
            )
        };

        let host = PtyPaneHost::spawn(SpawnSpec {
            runner_id: "run-test".into(),
            pane_id: "pane-test".into(),
            program,
            args,
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 80,
            rows: 24,
            scrollback_lines: None,
        })
        .unwrap();

        if cfg!(windows) {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = host.write_input(b"echo hello-tmate\r\n");
        }

        let mut last_text = String::new();
        let mut last_offset = 0u64;
        for attempt in 0..80 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            match host.read_output(0) {
                RunnerResponse::Output {
                    data, next_offset, ..
                } => {
                    last_offset = next_offset;
                    last_text = String::from_utf8_lossy(&data).into_owned();
                    if last_text.contains("\x1b[6n") {
                        let _ = host.write_input(b"\x1b[1;1R");
                    }
                    if cfg!(windows) && attempt == 15 && !last_text.contains("hello-tmate") {
                        let _ = host.write_input(b"echo hello-tmate\r\n");
                    }
                    if last_text.contains("hello-tmate") {
                        break;
                    }
                }
                other => panic!("unexpected response: {other:?}"),
            }
        }
        // Simulate a client reconnecting after reboot/crash restore with a stale pre-reboot
        // offset larger than the fresh runner's `end_offset`: runner must return a VT snapshot.
        match host.read_output(last_offset + 50_000) {
            RunnerResponse::Output {
                data, next_offset, ..
            } => {
                assert_eq!(next_offset, last_offset);
                let text = String::from_utf8_lossy(&data);
                assert!(
                    text.contains("hello-tmate"),
                    "expected fresh VT snapshot for stale since_offset > end, got: {text:?}"
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }

        if cfg!(windows) {
            host.terminate();
        }
        assert!(
            last_text.contains("hello-tmate"),
            "unexpected pty output: {last_text:?}"
        );
        assert!(last_offset > 0);
    }

    #[test]
    fn exit_waits_for_the_reader_to_drain_late_bytes() {
        use std::sync::atomic::{AtomicU64, Ordering};
        // The reader keeps appending after the child exited, then reaches EOF.
        let end = Arc::new(AtomicU64::new(10));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let writer = {
            let end = Arc::clone(&end);
            std::thread::spawn(move || {
                for _ in 0..5 {
                    std::thread::sleep(Duration::from_millis(60));
                    end.fetch_add(100, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(60));
                end.fetch_add(1, Ordering::SeqCst);
                drop(tx);
            })
        };
        drain_pty_tail(|| end.load(Ordering::SeqCst), &rx);
        assert_eq!(
            end.load(Ordering::SeqCst),
            511,
            "returned before reader EOF"
        );
        writer.join().unwrap();

        // A reader that stays open (ConPTY) but quiet ends the drain without the full bound.
        let (_tx, rx) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        drain_pty_tail(|| 7, &rx);
        assert!(started.elapsed() < PTY_TAIL_DRAIN_MAX);
    }

    /// The frame that first reports `exited` must already cover the child's last output, so a
    /// consumer that stops reading on exit never loses the tail.
    #[tokio::test]
    async fn exit_is_reported_only_after_the_final_output_reached_the_ring() {
        let dir = tempdir().unwrap();
        let (program, args) = if cfg!(windows) {
            ("cmd.exe".to_string(), vec!["/Q".into()])
        } else {
            (
                "/bin/sh".to_string(),
                vec![
                    "-c".into(),
                    "i=0; while [ $i -lt 2000 ]; do echo line-$i; i=$((i+1)); done; echo tail-$((40+2))"
                        .into(),
                ],
            )
        };
        let marker = if cfg!(windows) {
            "tail-Windows_NT"
        } else {
            "tail-42"
        };
        let host = PtyPaneHost::spawn(SpawnSpec {
            runner_id: "run-tail".into(),
            pane_id: "pane-tail".into(),
            program,
            args,
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 120,
            rows: 24,
            scrollback_lines: None,
        })
        .unwrap();
        if cfg!(windows) {
            tokio::time::sleep(Duration::from_millis(300)).await;
            // The input echo shows `%OS%` literally; only the command output expands it.
            let _ = host.write_input(
                b"for /L %i in (1,1,400) do @echo line-%i\r\necho tail-%OS%\r\nexit\r\n",
            );
        }

        let mut seen = Vec::new();
        let mut cursor = 0u64;
        let mut exited = false;
        for _ in 0..400 {
            match host.read_output(cursor) {
                RunnerResponse::Output {
                    data,
                    next_offset,
                    exited: done,
                    ..
                } => {
                    seen.extend_from_slice(&data);
                    if String::from_utf8_lossy(&data).contains("\x1b[6n") {
                        let _ = host.write_input(b"\x1b[1;1R");
                    }
                    cursor = next_offset;
                    if done {
                        exited = true;
                        break;
                    }
                }
                other => panic!("unexpected response: {other:?}"),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        host.terminate();
        assert!(exited, "child did not exit");
        let text = String::from_utf8_lossy(&seen);
        assert!(
            text.contains(marker),
            "tail missing from output read up to the exit frame: {:?}",
            &text[text.len().saturating_sub(400)..]
        );
    }

    /// Regression: history-metadata deltas and agent-scan results were de-duplicated on the
    /// shared runner state, so whichever L2 connection read first swallowed them for every other
    /// connection (parallel readers, or a reconnect resuming at a live offset).
    #[cfg(unix)]
    #[tokio::test]
    async fn every_l2_reader_receives_history_metadata_and_agent_scans() {
        async fn connect(host: &Arc<PtyPaneHost>) -> tokio::io::DuplexStream {
            let (client, server) = tokio::io::duplex(1 << 20);
            let (tx, _rx) = tokio::sync::watch::channel(false);
            tokio::spawn(serve_runner_stream(Arc::clone(host), server, tx));
            client
        }
        async fn read(
            conn: &mut tokio::io::DuplexStream,
            since_offset: u64,
        ) -> (u64, String, Option<u64>, bool) {
            write_frame(
                conn,
                &RunnerRequest::ReadOutput {
                    since_offset,
                    wait_ms: None,
                },
            )
            .await
            .unwrap();
            match read_frame::<_, RunnerResponse>(conn).await.unwrap() {
                RunnerResponse::Output {
                    next_offset,
                    data,
                    total_history_lines,
                    detected_agent_checked,
                    ..
                } => (
                    next_offset,
                    String::from_utf8_lossy(&data).into_owned(),
                    total_history_lines,
                    detected_agent_checked,
                ),
                other => panic!("unexpected response: {other:?}"),
            }
        }
        async fn read_until(
            conn: &mut tokio::io::DuplexStream,
            mut offset: u64,
            needle: &str,
        ) -> (u64, Option<u64>) {
            let mut text = String::new();
            let mut total = None;
            for _ in 0..100 {
                let (next, data, t, _) = read(conn, offset).await;
                offset = next;
                text.push_str(&data);
                total = t.or(total);
                if text.contains(needle) {
                    return (offset, total);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("never saw {needle:?} in {text:?}");
        }

        let dir = tempdir().unwrap();
        let host = Arc::new(
            PtyPaneHost::spawn(SpawnSpec {
                runner_id: "run-readers".into(),
                pane_id: "pane-readers".into(),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "i=0; while [ $i -lt 100 ]; do echo a$i; i=$((i+1)); done; echo first-done; \
                     read x; while [ $i -lt 200 ]; do echo b$i; i=$((i+1)); done; \
                     echo second-done; exec sleep 30"
                        .into(),
                ],
                working_dir: dir.path().to_path_buf(),
                env: BTreeMap::new(),
                cols: 80,
                rows: 24,
                scrollback_lines: None,
            })
            .unwrap(),
        );
        let mut a = connect(&host).await;
        let mut b = connect(&host).await;
        let (a_off, a_total) = read_until(&mut a, 0, "first-done").await;
        let (b_off, b_total) = read_until(&mut b, 0, "first-done").await;
        let first_total = a_total.expect("reader A got the initial history size");
        assert_eq!(
            b_total,
            Some(first_total),
            "reader B got the initial history size"
        );

        host.write_input(b"go\n").unwrap();
        let (a_off2, a_total2) = read_until(&mut a, a_off, "second-done").await;
        let second_total = a_total2.expect("reader A saw the history grow");
        assert!(second_total > first_total);
        // Reader B reads after A already observed the change: it must still get it.
        let (_, b_total2) = read_until(&mut b, b_off, "second-done").await;
        assert_eq!(
            b_total2,
            Some(second_total),
            "reader B missed the history change"
        );
        // A reconnecting reader gets the changes since the offset it resumes from.
        let mut c = connect(&host).await;
        let (_, _, c_total, _) = read(&mut c, b_off).await;
        assert_eq!(
            c_total,
            Some(second_total),
            "reconnected reader missed history size"
        );
        let mut d = connect(&host).await;
        let (_, _, d_total, _) = read(&mut d, a_off2).await;
        assert_eq!(d_total, None, "nothing changed since the live offset");

        // A trailing probe consumed by reader A is still delivered once to reader B. macOS has
        // no process-tree agent scan, so a scan never completes there.
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            {
                let mut st = host.state.lock().unwrap();
                let now = std::time::Instant::now();
                st.last_os_probe = Some(now - Duration::from_secs(1));
                st.trailing_probe_due = Some(now - Duration::from_millis(1));
            }
            let (_, _, _, a_checked) = read(&mut a, a_off2).await;
            assert!(a_checked, "reader A ran the trailing agent scan");
            let (_, _, _, b_checked) = read(&mut b, a_off2).await;
            assert!(
                b_checked,
                "reader B missed the agent scan reader A triggered"
            );
            let (_, _, _, b_again) = read(&mut b, a_off2).await;
            assert!(!b_again, "an agent scan is delivered to a reader only once");
        }
        host.terminate();
    }

    #[cfg(unix)]
    async fn connect_l2(host: &Arc<PtyPaneHost>) -> tokio::io::DuplexStream {
        let (client, server) = tokio::io::duplex(1 << 20);
        let (tx, _rx) = tokio::sync::watch::channel(false);
        tokio::spawn(serve_runner_stream(Arc::clone(host), server, tx));
        client
    }

    /// One `ReadOutput` on `conn`: `(response, elapsed)`.
    #[cfg(unix)]
    async fn timed_read(
        conn: &mut tokio::io::DuplexStream,
        since_offset: u64,
        wait_ms: Option<u64>,
    ) -> (RunnerResponse, Duration) {
        let started = std::time::Instant::now();
        write_frame(
            conn,
            &RunnerRequest::ReadOutput {
                since_offset,
                wait_ms,
            },
        )
        .await
        .unwrap();
        let resp = read_frame::<_, RunnerResponse>(conn).await.unwrap();
        (resp, started.elapsed())
    }

    /// Spawn a shell that prints `lines` lines then `ready` and idles; returns the live end.
    #[cfg(unix)]
    async fn idle_host_with_history(name: &str, lines: u32) -> (Arc<PtyPaneHost>, u64) {
        let dir = tempdir().unwrap();
        let host = Arc::new(
            PtyPaneHost::spawn(SpawnSpec {
                runner_id: format!("run-{name}"),
                pane_id: format!("pane-{name}"),
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "i=0; while [ $i -lt {lines} ]; do echo l$i; i=$((i+1)); done; \
                         echo ready; exec sleep 30"
                    ),
                ],
                working_dir: dir.path().to_path_buf(),
                env: BTreeMap::new(),
                cols: 80,
                rows: 24,
                scrollback_lines: None,
            })
            .unwrap(),
        );
        let mut text = String::new();
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let RunnerResponse::Output {
                data, next_offset, ..
            } = host.read_output(0)
            {
                text = String::from_utf8_lossy(&data).into_owned();
                if text.contains("ready") {
                    // Let any trailing output settle.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    let end = host.state.lock().unwrap().ring.end_offset();
                    assert!(end >= next_offset);
                    return (host, end);
                }
            }
        }
        panic!("never saw ready in {text:?}");
    }

    /// Review P1: production `tmated` opens one L2 connection per `ReadOutput`. A fresh
    /// connection at the live offset must not re-report the last agent scan or unchanged
    /// history metadata (which bypassed `wait_ms` and made every idle pump spin).
    #[cfg(unix)]
    #[tokio::test]
    async fn short_lived_connections_long_poll_at_the_live_offset() {
        let (host, end) = idle_host_with_history("short", 80).await;
        // A complete agent scan exists before the short connections arrive.
        {
            let mut st = host.state.lock().unwrap();
            let now = std::time::Instant::now();
            st.last_os_probe = Some(now - Duration::from_secs(1));
            st.trailing_probe_due = Some(now - Duration::from_millis(1));
        }
        let mut first = connect_l2(&host).await;
        let (first_resp, _) = timed_read(&mut first, end, None).await;
        // macOS has no process-tree agent scan, so the trailing probe never completes there.
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        {
            match first_resp {
                RunnerResponse::Output {
                    detected_agent_checked,
                    ..
                } => assert!(detected_agent_checked, "trailing probe ran a complete scan"),
                other => panic!("unexpected response: {other:?}"),
            }
            assert!(host.state.lock().unwrap().last_agent_probe.is_some());
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        assert!(
            matches!(first_resp, RunnerResponse::Output { .. }),
            "unexpected response: {first_resp:?}"
        );
        for i in 0..3 {
            let mut conn = connect_l2(&host).await;
            let (resp, elapsed) = timed_read(&mut conn, end, Some(300)).await;
            match resp {
                RunnerResponse::Output {
                    data,
                    next_offset,
                    detected_agent_checked,
                    total_history_lines,
                    history_oldest_seq,
                    history_generation,
                    ..
                } => {
                    assert!(data.is_empty());
                    assert_eq!(next_offset, end);
                    assert!(
                        !detected_agent_checked,
                        "conn {i} replayed an old agent scan"
                    );
                    assert_eq!(
                        (total_history_lines, history_oldest_seq, history_generation),
                        (None, None, None),
                        "conn {i} re-reported unchanged history metadata"
                    );
                }
                other => panic!("unexpected response: {other:?}"),
            }
            assert!(
                elapsed >= Duration::from_millis(250),
                "conn {i} bypassed wait_ms: returned after {elapsed:?}"
            );
        }
        host.terminate();
    }

    /// Review P2: a long-poll whose first read carries only a history-metadata change returns
    /// it instead of waiting and then de-duplicating it away; a reflow while a long-poll is
    /// waiting wakes it.
    #[cfg(unix)]
    #[tokio::test]
    async fn long_poll_reports_history_only_changes() {
        fn history(resp: &RunnerResponse) -> Option<u64> {
            match resp {
                RunnerResponse::Output {
                    data,
                    total_history_lines,
                    ..
                } => {
                    assert!(data.is_empty());
                    *total_history_lines
                }
                other => panic!("unexpected response: {other:?}"),
            }
        }
        let (host, end) = idle_host_with_history("reflow", 80).await;
        let mut conn = connect_l2(&host).await;
        let (resp, _) = timed_read(&mut conn, end, None).await;
        assert_eq!(history(&resp), None, "cursor now at the live offset");
        let before = host.state.lock().unwrap().vt.total_history_lines();

        host.resize(80, 10).unwrap();
        let shrunk = host.state.lock().unwrap().vt.total_history_lines();
        assert_ne!(shrunk, before, "shrinking rows moves lines into history");
        let (resp, elapsed) = timed_read(&mut conn, end, Some(3_000)).await;
        assert_eq!(
            history(&resp),
            Some(shrunk),
            "history-only change was swallowed"
        );
        assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");

        let host2 = Arc::clone(&host);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            host2.resize(80, 24).unwrap();
        });
        let (resp, elapsed) = timed_read(&mut conn, end, Some(5_000)).await;
        let grown = host.state.lock().unwrap().vt.total_history_lines();
        assert_ne!(grown, shrunk);
        assert_eq!(
            history(&resp),
            Some(grown),
            "reflow during a long-poll was missed"
        );
        assert!(elapsed < Duration::from_secs(2), "waited {elapsed:?}");
        host.terminate();
    }

    /// Review (ba1b74d, P2): a reflow that lands between two short connections (production
    /// `tmated` opens one per `ReadOutput`, re-reading the same offset) reaches the next one at
    /// once; after it was delivered, later idle short connections long-poll again instead of
    /// re-reporting it, and a reader with its own connection still gets it.
    #[cfg(unix)]
    #[tokio::test]
    async fn reflow_between_short_connections_reaches_the_next_one_once() {
        fn history(resp: &RunnerResponse) -> Option<u64> {
            match resp {
                RunnerResponse::Output {
                    data,
                    total_history_lines,
                    ..
                } => {
                    assert!(data.is_empty());
                    *total_history_lines
                }
                other => panic!("unexpected response: {other:?}"),
            }
        }
        async fn short_read(
            host: &Arc<PtyPaneHost>,
            end: u64,
            wait: u64,
        ) -> (Option<u64>, Duration) {
            let mut conn = connect_l2(host).await;
            let (resp, elapsed) = timed_read(&mut conn, end, Some(wait)).await;
            (history(&resp), elapsed)
        }
        let (host, end) = idle_host_with_history("between", 80).await;
        let mut persistent = connect_l2(&host).await;
        assert_eq!(
            history(&timed_read(&mut persistent, end, None).await.0),
            None
        );
        let (h, elapsed) = short_read(&host, end, 300).await;
        assert_eq!(h, None);
        assert!(
            elapsed >= Duration::from_millis(250),
            "idle read returned after {elapsed:?}"
        );

        // No read is in flight while the reflow happens.
        host.resize(80, 10).unwrap();
        let shrunk = host.state.lock().unwrap().vt.total_history_lines();
        let (h, elapsed) = short_read(&host, end, 3_000).await;
        assert_eq!(h, Some(shrunk), "reflow between short connections was lost");
        assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");
        for i in 0..2 {
            let (h, elapsed) = short_read(&host, end, 300).await;
            assert_eq!(
                h, None,
                "short connection {i} re-reported a delivered reflow"
            );
            assert!(
                elapsed >= Duration::from_millis(250),
                "short connection {i} bypassed wait_ms: {elapsed:?}"
            );
        }
        assert_eq!(
            history(&timed_read(&mut persistent, end, Some(3_000)).await.0),
            Some(shrunk),
            "a reader with its own connection missed the reflow"
        );

        // A reflow during a short long-poll wakes it, and is not re-reported afterwards.
        let host2 = Arc::clone(&host);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            host2.resize(80, 24).unwrap();
        });
        let (h, elapsed) = short_read(&host, end, 5_000).await;
        let grown = host.state.lock().unwrap().vt.total_history_lines();
        assert_ne!(grown, shrunk);
        assert_eq!(h, Some(grown), "reflow during a short long-poll was missed");
        assert!(elapsed < Duration::from_secs(2), "waited {elapsed:?}");
        let (h, elapsed) = short_read(&host, end, 300).await;
        assert_eq!(h, None, "a delivered reflow was re-reported");
        assert!(
            elapsed >= Duration::from_millis(250),
            "bypassed wait_ms: {elapsed:?}"
        );
        host.terminate();
    }

    /// A reflow whose response frame could not be written (the short connection dropped while
    /// long-polling) is not consumed: the next healthy short connection at the same offset
    /// still gets it, once, and idle connections after it wait out `wait_ms` again.
    #[cfg(unix)]
    #[tokio::test]
    async fn reflow_whose_response_write_failed_reaches_the_next_short_connection() {
        let (host, end) = idle_host_with_history("write-fail", 80).await;
        let read = |host: &Arc<PtyPaneHost>, wait: u64| {
            let host = Arc::clone(host);
            async move {
                let mut conn = connect_l2(&host).await;
                let (resp, elapsed) = timed_read(&mut conn, end, Some(wait)).await;
                let RunnerResponse::Output {
                    data,
                    total_history_lines,
                    ..
                } = resp
                else {
                    panic!("unexpected response: {resp:?}");
                };
                assert!(data.is_empty());
                (total_history_lines, elapsed)
            }
        };
        assert_eq!(read(&host, 300).await.0, None);

        // A real socket whose client goes away mid long-poll: the reflow response hits EPIPE.
        let (mut client, server) = tokio::net::UnixStream::pair().unwrap();
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let serving = tokio::spawn(serve_runner_stream(Arc::clone(&host), server, tx));
        write_frame(
            &mut client,
            &RunnerRequest::ReadOutput {
                since_offset: end,
                wait_ms: Some(10_000),
            },
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(client);
        host.resize(80, 10).unwrap();
        let shrunk = host.state.lock().unwrap().vt.total_history_lines();
        tokio::time::timeout(Duration::from_secs(5), serving)
            .await
            .expect("the failed write ends the connection")
            .unwrap();

        let (h, elapsed) = read(&host, 3_000).await;
        assert_eq!(
            h,
            Some(shrunk),
            "a reflow whose delivery failed was consumed"
        );
        assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");
        let (h, elapsed) = read(&host, 300).await;
        assert_eq!(h, None, "a delivered reflow was re-reported");
        assert!(
            elapsed >= Duration::from_millis(250),
            "bypassed wait_ms: {elapsed:?}"
        );
        host.terminate();
    }

    /// Responses can be delivered out of order: delivering an older response (built before a
    /// reflow) must neither mark the newer, still undelivered reflow as held nor roll back a
    /// newer mark.
    #[cfg(unix)]
    #[tokio::test]
    async fn out_of_order_delivery_never_swallows_a_newer_reflow() {
        let (host, end) = idle_host_with_history("late-commit", 80).await;
        let reported = |host: &PtyPaneHost| match host
            .read_output_for(end, &mut OutputReaderCursor::default())
        {
            RunnerResponse::Output {
                total_history_lines,
                ..
            } => total_history_lines,
            other => panic!("unexpected response: {other:?}"),
        };
        host.resize(80, 10).unwrap();
        let mut older = OutputReaderCursor::default();
        let _ = host.read_output_for(end, &mut older);
        host.resize(80, 16).unwrap();
        let grown = host.state.lock().unwrap().vt.total_history_lines();
        let mut newer = OutputReaderCursor::default();
        let _ = host.read_output_for(end, &mut newer);

        host.commit_delivered(&mut older);
        assert_eq!(
            reported(&host),
            Some(grown),
            "delivering an older response swallowed the newer reflow"
        );
        host.commit_delivered(&mut newer);
        host.commit_delivered(&mut older);
        assert_eq!(reported(&host), None, "a delivered reflow was re-reported");

        let mut conn = connect_l2(&host).await;
        let (resp, elapsed) = timed_read(&mut conn, end, Some(300)).await;
        let RunnerResponse::Output {
            total_history_lines,
            ..
        } = resp
        else {
            panic!("unexpected response: {resp:?}");
        };
        assert_eq!(total_history_lines, None);
        assert!(
            elapsed >= Duration::from_millis(250),
            "bypassed wait_ms: {elapsed:?}"
        );
        host.terminate();
    }

    /// Review round 3 (P3): a trailing probe whose agent scan is incomplete still reports the
    /// live cwd instead of long-polling it away.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn incomplete_agent_scan_still_reports_cwd_on_long_poll() {
        let dir = tempdir().unwrap();
        let host = PtyPaneHost::spawn(SpawnSpec {
            runner_id: "run-incomplete".into(),
            pane_id: "pane-incomplete".into(),
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!(
                    "i=0; while [ $i -lt {} ]; do sleep 30 & i=$((i+1)); done; echo ready; wait",
                    AGENT_SCAN_MAX_PROCS + 8
                ),
            ],
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 80,
            rows: 24,
            scrollback_lines: None,
        })
        .unwrap();
        let mut offset = 0;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if let RunnerResponse::Output {
                data, next_offset, ..
            } = host.read_output(0)
            {
                offset = next_offset;
                if String::from_utf8_lossy(&data).contains("ready") {
                    break;
                }
            }
        }
        let pid = host.state.lock().unwrap().child_pid;
        assert!(matches!(scan_live_agent(pid), AgentScan::Incomplete));
        {
            let mut st = host.state.lock().unwrap();
            let now = std::time::Instant::now();
            st.working_dir.clear();
            st.last_os_probe = Some(now - Duration::from_secs(1));
            st.trailing_probe_due = Some(now - Duration::from_millis(1));
        }
        match host
            .read_output_async(offset, Some(300), &mut OutputReaderCursor::default())
            .await
        {
            RunnerResponse::Output {
                data,
                working_dir,
                detected_agent_checked,
                ..
            } => {
                assert!(data.is_empty());
                assert!(!detected_agent_checked, "incomplete scan is not a check");
                assert!(
                    working_dir.is_some(),
                    "cwd from the trailing probe was dropped"
                );
            }
            other => panic!("unexpected response: {other:?}"),
        }
        host.terminate();
    }

    #[tokio::test]
    async fn runner_hello_reattaches_across_future_business_protocol_within_l0_window() {
        let dir = tempfile::tempdir().unwrap();
        let (program, args) = if cfg!(windows) {
            ("cmd.exe".to_string(), vec!["/Q".into()])
        } else {
            ("/bin/sh".to_string(), vec!["-c".into(), "sleep 5".into()])
        };
        let host = PtyPaneHost::spawn(SpawnSpec {
            runner_id: "run-l0-reattach".into(),
            pane_id: "pane-l0-reattach".into(),
            program,
            args,
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 80,
            rows: 24,
            scrollback_lines: Some(4000),
        })
        .unwrap();

        // 1. Future tmated with higher business PROTOCOL_VERSION=99 but overlapping L0 succeeds!
        let (resp, should_exit) = host.handle_request(RunnerRequest::Hello {
            epoch: tmate_protocol::EPOCH,
            l0_supported: [tmate_protocol::L0_VERSION, tmate_protocol::L0_VERSION + 2],
            protocol_version: 99,
            min_supported_protocol: 99,
            app_version: "0.9.0".into(),
            control_capabilities: vec!["reattach".into()],
        });
        assert!(!should_exit);
        match resp {
            RunnerResponse::HelloAck {
                l0_version,
                runner_id,
                ..
            } => {
                assert_eq!(l0_version, tmate_protocol::L0_VERSION);
                assert_eq!(runner_id, "run-l0-reattach");
            }
            other => panic!("expected HelloAck across business protocol bump, got {other:?}"),
        }

        // 1b. Pinned golden JSON fixture (`runner_hello.json`) also re-attaches cleanly.
        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("crates")
            .join("protocol")
            .join("snapshots")
            .join("l0")
            .join("runner_hello.json");
        let fixture_raw = std::fs::read_to_string(&fixture_path)
            .expect("read pinned runner_hello.json L0 fixture");
        let mut pinned_hello: RunnerRequest =
            serde_json::from_str(&fixture_raw).expect("deserialize pinned runner_hello.json");
        if let RunnerRequest::Hello {
            ref mut protocol_version,
            ref mut min_supported_protocol,
            ..
        } = pinned_hello
        {
            *protocol_version = 999;
            *min_supported_protocol = 999;
        }
        let (pinned_resp, pinned_exit) = host.handle_request(pinned_hello);
        assert!(!pinned_exit);
        assert!(
            matches!(pinned_resp, RunnerResponse::HelloAck { .. }),
            "expected HelloAck for pinned runner_hello.json fixture, got {pinned_resp:?}"
        );

        // 2. GetInfo / Resize / ReadOutput all remain usable after re-attach.
        let (info_resp, _) = host.handle_request(RunnerRequest::GetInfo);
        assert!(matches!(info_resp, RunnerResponse::Info(_)));
        let (resize_resp, _) = host.handle_request(RunnerRequest::Resize {
            cols: 100,
            rows: 30,
        });
        assert!(matches!(resize_resp, RunnerResponse::Ok));

        // 3. Unknown future request variant returns Unsupported gracefully (no error/drop).
        let unknown: RunnerRequest =
            serde_json::from_str(r#"{"type":"future_runner_op","x":1}"#).unwrap();
        let (unk_resp, _) = host.handle_request(unknown);
        assert!(matches!(unk_resp, RunnerResponse::Unsupported { .. }));

        // 4. Disjoint L0 range is rejected with Error.
        let (err_resp, _) = host.handle_request(RunnerRequest::Hello {
            epoch: tmate_protocol::EPOCH,
            l0_supported: [10, 12],
            protocol_version: 99,
            min_supported_protocol: 99,
            app_version: "2.0.0".into(),
            control_capabilities: vec![],
        });
        assert!(matches!(err_resp, RunnerResponse::Error { .. }));

        // 5. Missing/foreign epoch is rejected with Error.
        let (foreign_resp, _) = host.handle_request(RunnerRequest::Hello {
            epoch: 0,
            l0_supported: tmate_protocol::L0_SUPPORTED,
            protocol_version: PROTOCOL_VERSION,
            min_supported_protocol: MIN_COMPAT_PROTOCOL_VERSION,
            app_version: "0.3.9".into(),
            control_capabilities: vec![],
        });
        assert!(matches!(foreign_resp, RunnerResponse::Error { .. }));

        host.terminate();
    }

    /// A PTY write that fails after some bytes reached the terminal still advances the write
    /// counter and the draft: a guarded Enter bound to the earlier counter is refused instead
    /// of submitting the stranded prefix, and the failed write never reports its token.
    #[tokio::test]
    async fn a_short_write_that_then_fails_still_counts_as_a_write() {
        struct ShortThenFail(usize);
        impl Write for ShortThenFail {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::Error::other("pty gone"));
                }
                let n = buf.len().min(self.0);
                self.0 -= n;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let host = PtyPaneHost::spawn(SpawnSpec {
            runner_id: "run-short".into(),
            pane_id: "pane-short".into(),
            program: if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }.into(),
            args: if cfg!(windows) {
                vec!["/Q".into()]
            } else {
                vec!["-c".into(), "sleep 5".into()]
            },
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 80,
            rows: 24,
            scrollback_lines: None,
        })
        .unwrap();
        let status = |host: &PtyPaneHost| match host.handle_request(RunnerRequest::GetInfo).0 {
            RunnerResponse::Info(info) => info.human_input.expect("human input status"),
            other => panic!("expected Info, got {other:?}"),
        };
        let before = status(&host).write_seq;
        *host.writer.lock().unwrap() = Some(Box::new(ShortThenFail(5)));
        let (resp, _) = host.handle_request(RunnerRequest::WriteInput {
            data: b"nudge text".to_vec(),
            internal: true,
            guard: None,
            write_token: Some(9),
        });
        assert!(matches!(resp, RunnerResponse::Error { .. }), "{resp:?}");
        let st = status(&host);
        assert_eq!(st.write_seq, before + 1, "the written prefix is a write");
        assert!(st.draft_dirty, "the prefix sits in the input line");
        assert_eq!(
            st.last_write_token, None,
            "a partial write is never confirmed"
        );
        // A failing write that wrote nothing changes nothing.
        let (resp, _) = host.handle_request(RunnerRequest::WriteInput {
            data: b"more".to_vec(),
            internal: true,
            guard: None,
            write_token: Some(10),
        });
        assert!(matches!(resp, RunnerResponse::Error { .. }), "{resp:?}");
        assert_eq!(status(&host).write_seq, before + 1);
        // A full write reports its token until the next write.
        *host.writer.lock().unwrap() = Some(Box::new(ShortThenFail(usize::MAX)));
        host.handle_request(RunnerRequest::WriteInput {
            data: b"\r".to_vec(),
            internal: true,
            guard: None,
            write_token: Some(11),
        });
        assert_eq!(status(&host).last_write_token, Some(11));
        // Every byte reached the PTY but the flush failed: still this write, in full.
        struct FlushFails;
        impl Write for FlushFails {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("flush"))
            }
        }
        *host.writer.lock().unwrap() = Some(Box::new(FlushFails));
        let (resp, _) = host.handle_request(RunnerRequest::WriteInput {
            data: b"\r".to_vec(),
            internal: true,
            guard: None,
            write_token: Some(12),
        });
        assert!(matches!(resp, RunnerResponse::Error { .. }), "{resp:?}");
        assert_eq!(status(&host).last_write_token, Some(12));
        *host.writer.lock().unwrap() = Some(Box::new(ShortThenFail(usize::MAX)));
        host.handle_request(RunnerRequest::WriteInput {
            data: b"x".to_vec(),
            internal: false,
            guard: None,
            write_token: None,
        });
        assert_eq!(
            status(&host).last_write_token,
            Some(12),
            "a write without a token never hides the latest token-carrying write"
        );
        // The next token-carrying write that lands only partly clears it.
        *host.writer.lock().unwrap() = Some(Box::new(ShortThenFail(1)));
        host.handle_request(RunnerRequest::WriteInput {
            data: b"ab".to_vec(),
            internal: true,
            guard: None,
            write_token: Some(13),
        });
        assert_eq!(status(&host).last_write_token, None);
        host.terminate();
    }

    #[tokio::test]
    async fn write_input_reports_human_drafts_but_not_internal_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (program, args) = if cfg!(windows) {
            ("cmd.exe".to_string(), vec!["/Q".into()])
        } else {
            ("/bin/sh".to_string(), vec!["-c".into(), "sleep 5".into()])
        };
        let host = PtyPaneHost::spawn(SpawnSpec {
            runner_id: "run-human".into(),
            pane_id: "pane-human".into(),
            program,
            args,
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 80,
            rows: 24,
            scrollback_lines: None,
        })
        .unwrap();
        let human = |host: &PtyPaneHost| match host.handle_request(RunnerRequest::GetInfo).0 {
            RunnerResponse::Info(info) => info.human_input.expect("human input status"),
            other => panic!("expected Info, got {other:?}"),
        };
        std::thread::sleep(std::time::Duration::from_millis(30));

        // Teammate's own submitted write: activity, but neither human typing nor a draft.
        let (resp, _) = host.handle_request(RunnerRequest::WriteInput {
            data: b"nudge\r".to_vec(),
            internal: true,
            guard: None,
            write_token: None,
        });
        assert!(matches!(resp, RunnerResponse::Ok), "{resp:?}");
        let st = human(&host);
        assert!(!st.draft_dirty);
        assert!(st.input_idle_ms < st.human_idle_ms);

        // Omitted `internal` (older tmated) is treated as a human keystroke.
        let legacy: RunnerRequest =
            serde_json::from_str(r#"{"type":"write_input","data":[104,105]}"#).unwrap();
        host.handle_request(legacy);
        assert!(human(&host).draft_dirty);
        host.handle_request(RunnerRequest::WriteInput {
            data: b"\r".to_vec(),
            internal: false,
            guard: None,
            write_token: None,
        });
        assert!(!human(&host).draft_dirty);
        host.terminate();
    }

    /// The guard is re-checked under the PTY writer lock, so a keystroke typed between the nudge
    /// text and its Enter makes the runner refuse the Enter instead of submitting a mixed draft.
    #[tokio::test]
    async fn guarded_write_refuses_once_a_human_typed_and_never_submits_their_draft() {
        let dir = tempfile::tempdir().unwrap();
        let (program, args) = if cfg!(windows) {
            ("cmd.exe".to_string(), vec!["/Q".into()])
        } else {
            ("/bin/sh".to_string(), vec!["-c".into(), "sleep 5".into()])
        };
        let host = PtyPaneHost::spawn(SpawnSpec {
            runner_id: "run-guard".into(),
            pane_id: "pane-guard".into(),
            program,
            args,
            working_dir: dir.path().to_path_buf(),
            env: BTreeMap::new(),
            cols: 80,
            rows: 24,
            scrollback_lines: None,
        })
        .unwrap();
        let idle = std::time::Duration::from_millis(150);
        let guarded = |data: &[u8]| RunnerRequest::WriteInput {
            data: data.to_vec(),
            internal: true,
            guard: Some(tmate_protocol::HumanIdleGuard {
                require_human_idle_ms: idle.as_millis() as u64,
                require_clean_draft: true,
                expected_write_seq: None,
            }),
            write_token: None,
        };
        let human = |data: &[u8]| RunnerRequest::WriteInput {
            data: data.to_vec(),
            internal: false,
            guard: None,
            write_token: None,
        };
        std::thread::sleep(idle);
        let (resp, _) = host.handle_request(guarded(b"nudge"));
        assert!(matches!(resp, RunnerResponse::Ok), "{resp:?}");

        // A human key lands in the gap before Enter: the Enter is refused and not written.
        host.handle_request(human(b"x"));
        let (resp, _) = host.handle_request(guarded(b"\r"));
        match resp {
            RunnerResponse::InputRejected { human_input } => {
                assert!(human_input.draft_dirty);
                assert!(human_input.human_idle_ms < idle.as_millis() as u64);
            }
            other => panic!("Enter after a human key must be refused, got {other:?}"),
        }

        // Long silence does not lift the guard while a human draft is unsent.
        std::thread::sleep(idle);
        let (resp, _) = host.handle_request(guarded(b"\r"));
        assert!(
            matches!(resp, RunnerResponse::InputRejected { .. }),
            "{resp:?}"
        );

        // Discarded and quiet again: the guarded write goes through.
        host.handle_request(human(&[0x15]));
        std::thread::sleep(idle);
        let (resp, _) = host.handle_request(guarded(b"\r"));
        assert!(matches!(resp, RunnerResponse::Ok), "{resp:?}");
        host.terminate();
    }

    #[test]
    fn p0_2_r3_osc_cwd_scanner_parses_osc7_osc99_and_split_chunks() {
        let mut scanner = OscCwdScanner::default();

        // Standard Unix OSC 7 with percent-encoded space, BEL-terminated.
        assert_eq!(
            scanner.feed(b"prompt \x1b]7;file://devbox/home/dev/my%20repo\x07$ "),
            Some("/home/dev/my repo".to_string())
        );

        // Windows OSC 7 with leading slash before drive letter, ST-terminated across chunks.
        assert_eq!(scanner.feed(b"\x1b]7;file://host/C:/Users/"), None);
        assert_eq!(
            scanner.feed(b"majian/code/teammate\x1b\\"),
            Some("C:/Users/majian/code/teammate".to_string())
        );

        // Windows ConPTY / PowerShell OSC 9;9, ST-terminated.
        assert_eq!(
            scanner.feed(b"\x1b]9;9;C:\\Users\\majian\\proj\x1b\\"),
            Some("C:\\Users\\majian\\proj".to_string())
        );

        // Unrelated OSC (window title OSC 0) does not emit a CWD.
        assert_eq!(scanner.feed(b"\x1b]0;Window Title\x07"), None);
    }

    #[test]
    fn osc_133_d_scanner_parses_exit_codes_and_split_chunks() {
        let mut scanner = OscCommandScanner::default();

        // Bare OSC 133;D with BEL -> exit code 0.
        assert_eq!(scanner.feed(b"output\x1b]133;D\x07$ "), Some(0));

        // Explicit non-zero exit code with extra params, split across chunks, ST-terminated.
        assert_eq!(scanner.feed(b"\x1b]133;D;12"), None);
        assert_eq!(scanner.feed(b"7;aid=42\x1b\\"), Some(127));

        // Params without explicit exit code default to 0.
        assert_eq!(scanner.feed(b"\x1b]133;D;aid=9\x07"), Some(0));

        // Other OSC 133 markers (A/B/C) do not trigger completion.
        assert_eq!(scanner.feed(b"\x1b]133;A\x07\x1b]133;C\x07"), None);
    }
}
