//! Idle wakeup for pending Team reports (`docs/design/DECISIONS.md`, 2027-01-01
//! "Two-Phase Idle Wakeup for Pending Team Reports").
//!
//! Each pane is woken through the best channel it has ([`WakeupCapability`]): a live native
//! non-PTY receiver (Phase 2) gets the reports by event and the PTY is never written; only an
//! agent without one falls back to the Phase 1 guarded PTY nudge; anything else keeps its
//! reports in the hook queue.
//!
//! When a locally owned agent pane has undelivered Team reports or queued `dispatch:` context
//! and sits idle with no human at the keyboard, the owner writes one short nudge line + CR so
//! the agent starts a turn; the report bodies still travel through the hidden hook context.
//!
//! The scheduler is event driven: it wakes on pane / hook / report / dispatch events and human
//! input, and otherwise sleeps until the exact instant a silence or cooldown window expires.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use tmate_domain::{PaneRecord, PaneStatus};
use tmate_protocol::{
    HumanIdleGuard, HumanInputStatus, RunnerRequest, RunnerResponse, connect_runner_stream,
    read_frame, send_runner_request, write_frame,
};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::TmatedEngine;

/// Required human (and any-origin) PTY silence before a nudge (user-confirmed: 60 s).
pub(crate) const IDLE_SILENCE: Duration = Duration::from_secs(60);
/// Minimum gap between two nudges to the same pane unless a turn started in between.
pub(crate) const NUDGE_COOLDOWN: Duration = Duration::from_secs(5 * 60);
pub(crate) const WAKEUP_NUDGE: &str = "Check pending Teammate team reports and continue.";
/// Coalesces bursts of events (keystrokes, output metadata) into one pass.
const DEBOUNCE: Duration = Duration::from_secs(1);
const RUNNER_INFO_TIMEOUT: Duration = Duration::from_secs(2);
/// Deadline for each nudge write so a stuck runner never stalls the serial scheduler.
const WAKEUP_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Re-evaluation delay after a failed (not refused) nudge write.
const WAKEUP_RETRY: Duration = IDLE_SILENCE;
/// First re-check after a failed runner query while a nudge retry is owed; doubles per
/// consecutive failure up to [`INFO_RETRY_MAX`], for at most [`INFO_RETRY_ATTEMPTS`] tries.
const INFO_RETRY_BASE: Duration = Duration::from_secs(5);
const INFO_RETRY_MAX: Duration = Duration::from_secs(60);
const INFO_RETRY_ATTEMPTS: u32 = 8;

/// Per-pane single-flight memory (in-memory; the runner's `input_idle_ms` keeps a restarted
/// daemon from nudging right after a previous nudge).
#[derive(Debug, Default, Clone)]
pub(crate) struct PaneWakeState {
    /// Pending set already nudged for; the same set is never nudged twice.
    nudged_signature: Option<String>,
    last_nudge: Option<Instant>,
    /// Nudge text whose Enter is not known to have landed (Enter not written or unknown, or
    /// the text write's answer was lost): its write token and the runner `write_seq` right
    /// after it. Only while the runner reports both (its latest token-carrying write is this
    /// text, landed in full, and nothing was written since) with a draft is that draft the
    /// nudge text alone, missing only its Enter. Neither proves it alone: any other write
    /// yields the same counter, and untokened writes leave the token in place.
    unsubmitted_nudge: Option<(u64, u64)>,
    /// Write token of an Enter whose outcome is unknown. The single flight is recorded
    /// tentatively and settled only by the runner's token: this Enter landed iff it is the
    /// runner's latest token-carrying write. A started turn proves nothing (it may be
    /// unrelated), so it never settles this.
    unconfirmed_enter: Option<u64>,
    /// A re-evaluation is owed (see `record_nudge_outcome`) and no event may come to do it.
    /// Kept across successful runner queries that only lead to a timed re-check (cooldown,
    /// silence), so a failed query at that re-check still keeps a timer; cleared once a pass
    /// decides (writes, or waits for an event) or the pane has no wakeable batch.
    retry_owed: bool,
    /// Consecutive failed runner queries while `retry_owed` or an outcome is unsettled.
    info_failures: u32,
    /// Per-pane backoff deadline after a failed runner query: passes woken earlier by other
    /// panes' events skip this pane's query and keep its retry budget.
    next_retry_at: Option<Instant>,
}

impl PaneWakeState {
    /// Settle earlier nudge writes of unknown outcome against the runner's fresh status.
    fn reconcile(&mut self, human: Option<&HumanInputStatus>) {
        let latest = human.and_then(|h| h.last_write_token);
        if let Some(enter) = self.unconfirmed_enter.take() {
            if latest == Some(enter) {
                self.unsubmitted_nudge = None;
                return;
            }
            // Only the nudge writes carry tokens and they are serial, so a different latest
            // token means this Enter never landed: the batch stays retryable once the line is
            // clean, silent, and the cooldown has passed.
            self.nudged_signature = None;
        }
        if self.unsubmitted_nudge.is_some_and(|(token, seq_after)| {
            latest != Some(token) || human.map(|h| h.write_seq) != Some(seq_after)
        }) {
            self.unsubmitted_nudge = None;
        }
    }

    /// Whether a failed runner query must be retried on a timer: a nudge retry is owed or a
    /// write of unknown outcome still needs settling, and no event may ever come to do it.
    fn needs_info_retry(&self) -> bool {
        self.retry_owed || self.unsubmitted_nudge.is_some() || self.unconfirmed_enter.is_some()
    }

    /// Record a failed runner query; the absolute deadline of the bounded backoff retry, if
    /// any, also kept as this pane's retry deadline.
    fn info_failed(&mut self, now: Instant) -> Option<Instant> {
        if !self.needs_info_retry() || self.info_failures >= INFO_RETRY_ATTEMPTS {
            self.next_retry_at = None;
            return None;
        }
        let delay = INFO_RETRY_BASE
            .saturating_mul(1 << self.info_failures.min(16))
            .min(INFO_RETRY_MAX);
        self.info_failures += 1;
        self.next_retry_at = Some(now + delay);
        self.next_retry_at
    }

    /// The still-pending absolute deadline of this pane's backed-off runner query.
    fn backoff_deadline(&self, now: Instant) -> Option<Instant> {
        self.next_retry_at.filter(|at| *at > now)
    }
}

/// Identity for one nudge write (see `RunnerRequest::WriteInput::write_token`); unique per
/// daemon run and, seeded from the clock, across restarts sharing a runner.
fn next_write_token() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: std::sync::OnceLock<AtomicU64> = std::sync::OnceLock::new();
    NEXT.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        AtomicU64::new(nanos | 1)
    })
    .fetch_add(1, Ordering::Relaxed)
}

/// How a pane's pending work can reach its agent, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeupCapability {
    /// A native non-PTY receiver is live on the pane (a `TakeTeamReports` waiter, or a report
    /// lease it is handing over): reports are delivered to it by event, the PTY is never
    /// written and no silence window applies.
    NativeNonPty,
    /// An agent whose runner tells human from Teammate input: the Phase 1 guarded nudge.
    IdlePtyWakeup,
    /// Plain shell, non-agent runtime or older runner: hook queue and Desktop unread only.
    HookQueueOnly,
}

/// Tier of one pane. `human` is the runner's input tracking (`None` for an older runner or
/// when it was not queried); a native channel needs neither.
pub(crate) fn wakeup_capability(
    native_channel: bool,
    pane: &PaneRecord,
    human: Option<&HumanInputStatus>,
) -> WakeupCapability {
    if native_channel {
        WakeupCapability::NativeNonPty
    } else if pane
        .detected_agent
        .as_deref()
        .is_some_and(|a| !a.trim().is_empty())
        && human.is_some()
    {
        WakeupCapability::IdlePtyWakeup
    } else {
        WakeupCapability::HookQueueOnly
    }
}

#[derive(Default)]
pub(crate) struct IdleWakeupRuntime {
    notify: Notify,
    panes: Mutex<HashMap<String, PaneWakeState>>,
    /// Panes whose current agent has finished a turn in this daemon session, i.e. proved its
    /// prompt accepts input. A just-launched agent reports `Idle` long before its TUI reads
    /// keystrokes, and a nudge typed then is lost.
    ready: Mutex<HashSet<String>>,
    /// Live native non-PTY receivers per pane (see [`NativeChannelGuard`]).
    native: Mutex<HashMap<String, usize>>,
    /// Arbitrates native receivers against nudge PTY writes: each nudge write (text, Enter)
    /// checks for a receiver and reaches the runner while holding it, and a receiver
    /// registers only while holding it, so no nudge byte is written once one is live.
    pty_write_gate: tokio::sync::Mutex<()>,
}

/// One live native non-PTY receiver of a pane's reports (a `TakeTeamReports` wait, then the
/// lease of what it took until the hand-off settles). While any is held the pane is
/// [`WakeupCapability::NativeNonPty`]; dropping the last one re-evaluates the pane, which may
/// fall back to the PTY nudge if reports are still pending.
#[must_use = "the channel is withdrawn when the guard is dropped"]
pub(crate) struct NativeChannelGuard {
    runtime: std::sync::Weak<IdleWakeupRuntime>,
    pane_id: String,
}

impl std::fmt::Debug for NativeChannelGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeChannelGuard")
            .field("pane_id", &self.pane_id)
            .finish()
    }
}

impl Drop for NativeChannelGuard {
    fn drop(&mut self) {
        let Some(rt) = self.runtime.upgrade() else {
            return;
        };
        let last = {
            let mut native = rt.native.lock().expect("idle wakeup lock");
            match native.get_mut(&self.pane_id) {
                Some(n) if *n > 1 => {
                    *n -= 1;
                    false
                }
                Some(_) => {
                    native.remove(&self.pane_id);
                    true
                }
                None => false,
            }
        };
        if last {
            rt.wake();
        }
    }
}

impl IdleWakeupRuntime {
    pub(crate) fn wake(&self) {
        self.notify.notify_one();
    }

    /// Register a native non-PTY receiver for `pane_id` (held until the guard drops); waits
    /// for a nudge write already in flight, after which no nudge byte reaches the PTY.
    pub(crate) async fn register_native_channel(
        self: &std::sync::Arc<Self>,
        pane_id: &str,
    ) -> NativeChannelGuard {
        if let Some(guard) = self.try_register_native_channel(pane_id) {
            return guard;
        }
        let _gate = self.pty_write_gate.lock().await;
        self.add_native_channel(pane_id)
    }

    /// Register without waiting; `None` while a nudge write is in flight.
    pub(crate) fn try_register_native_channel(
        self: &std::sync::Arc<Self>,
        pane_id: &str,
    ) -> Option<NativeChannelGuard> {
        let _gate = self.pty_write_gate.try_lock().ok()?;
        Some(self.add_native_channel(pane_id))
    }

    fn add_native_channel(self: &std::sync::Arc<Self>, pane_id: &str) -> NativeChannelGuard {
        *self
            .native
            .lock()
            .expect("idle wakeup lock")
            .entry(pane_id.to_string())
            .or_default() += 1;
        NativeChannelGuard {
            runtime: std::sync::Arc::downgrade(self),
            pane_id: pane_id.to_string(),
        }
    }

    pub(crate) fn has_native_channel(&self, pane_id: &str) -> bool {
        self.native
            .lock()
            .expect("idle wakeup lock")
            .contains_key(pane_id)
    }

    pub(crate) fn on_turn_completed(&self, pane_id: &str) {
        self.ready
            .lock()
            .expect("idle wakeup lock")
            .insert(pane_id.to_string());
    }

    /// The agent left the pane (exit, relaunch): its successor must prove readiness again.
    pub(crate) fn forget_ready(&self, pane_id: &str) {
        self.ready.lock().expect("idle wakeup lock").remove(pane_id);
    }

    /// Apply one turn event; `None` means events were lost (`Lagged`), and a lost
    /// `SessionEnded` may hide that any ready agent left, so every pane proves readiness again.
    pub(crate) fn on_turn_event(&self, ev: Option<&crate::agent_control::TurnEvent>) {
        use crate::agent_control::TurnEvent;
        match ev {
            Some(TurnEvent::Started(pane)) => self.on_turn_started(pane),
            Some(TurnEvent::Completed(pane)) => self.on_turn_completed(pane),
            Some(TurnEvent::SessionEnded(pane)) => self.forget_ready(pane),
            None => self.ready.lock().expect("idle wakeup lock").clear(),
        }
        self.wake();
    }

    fn is_ready(&self, pane_id: &str, osc_turn: Option<bool>) -> bool {
        // Copilot's OSC idle report is drawn by its live prompt.
        osc_turn == Some(false)
            || self
                .ready
                .lock()
                .expect("idle wakeup lock")
                .contains(pane_id)
    }

    /// A new turn consumed (or at least saw) the nudge: the cooldown resets so a *new* batch
    /// may nudge right away, but the batch already nudged for is never nudged again. A turn
    /// may be unrelated to the nudge, so writes of unknown outcome stay for the runner's
    /// write token to settle.
    pub(crate) fn on_turn_started(&self, pane_id: &str) {
        if let Some(st) = self
            .panes
            .lock()
            .expect("idle wakeup lock")
            .get_mut(pane_id)
        {
            st.last_nudge = None;
        }
    }
}

/// Pane-side facts for one decision; all in-memory except `human`, read from the runner.
#[derive(Debug, Clone)]
pub(crate) struct WakeInputs<'a> {
    pub pane: &'a PaneRecord,
    pub in_turn: bool,
    pub osc_turn: Option<bool>,
    pub pty_dispatch_in_flight: bool,
    /// The agent has shown its prompt accepts input (see [`IdleWakeupRuntime`]).
    pub agent_ready: bool,
    /// `None` when the runner cannot tell human from internal input (older runner).
    pub human: Option<HumanInputStatus>,
    pub signature: &'a str,
    /// A native non-PTY receiver is live on the pane.
    pub native_channel: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeDecision {
    /// Hand the reports to the live native receiver; never write the PTY.
    Native,
    Nudge,
    /// Only the Enter of an earlier nudge is missing: write Enter alone, guarded by this
    /// runner `write_seq`.
    SubmitPendingNudge(u64),
    /// Guards may pass later without a new event: re-evaluate after this long.
    RecheckIn(Duration),
    /// Not eligible until some event changes the inputs.
    Wait,
}

/// Agent pane waiting for input, between turns, with nothing else about to start a turn.
pub(crate) fn pane_is_idle_agent(
    pane: &PaneRecord,
    in_turn: bool,
    osc_turn: Option<bool>,
    pty_dispatch_in_flight: bool,
) -> bool {
    // `Idle` is only ever set by agent turn/session boundaries, never for a plain shell, and
    // excludes exited panes and panes waiting for an approval or credential.
    pane.status == PaneStatus::Idle
        && pane
            .detected_agent
            .as_deref()
            .is_some_and(|a| !a.trim().is_empty())
        && !pane.agent_turn_active
        && !in_turn
        && osc_turn != Some(true)
        && !pty_dispatch_in_flight
}

pub(crate) fn decide(input: &WakeInputs<'_>, state: &PaneWakeState, now: Instant) -> WakeDecision {
    let capability = wakeup_capability(input.native_channel, input.pane, input.human.as_ref());
    let human = match (capability, input.human) {
        (WakeupCapability::NativeNonPty, _) => return WakeDecision::Native,
        (WakeupCapability::IdlePtyWakeup, Some(human)) => human,
        // Hook queue only: never typed into.
        _ => return WakeDecision::Wait,
    };
    if !pane_is_idle_agent(
        input.pane,
        input.in_turn,
        input.osc_turn,
        input.pty_dispatch_in_flight,
    ) {
        return WakeDecision::Wait;
    }
    if !input.agent_ready {
        return WakeDecision::Wait;
    }
    let quiet = Duration::from_millis(human.human_idle_ms.min(human.input_idle_ms));
    if human.draft_dirty
        && state.unsubmitted_nudge.is_some_and(|(token, seq)| {
            human.last_write_token == Some(token) && human.write_seq == seq
        })
    {
        // Completing the same nudge: neither single flight nor cooldown apply.
        if quiet < IDLE_SILENCE {
            return WakeDecision::RecheckIn(IDLE_SILENCE - quiet);
        }
        return WakeDecision::SubmitPendingNudge(human.write_seq);
    }
    // A half-typed draft waits for the human's next keystroke event, never for a timer.
    if human.draft_dirty {
        return WakeDecision::Wait;
    }
    if state.nudged_signature.as_deref() == Some(input.signature) {
        return WakeDecision::Wait;
    }
    if let Some(last) = state.last_nudge {
        let since = now.saturating_duration_since(last);
        if since < NUDGE_COOLDOWN {
            return WakeDecision::RecheckIn(NUDGE_COOLDOWN - since);
        }
    }
    if quiet < IDLE_SILENCE {
        return WakeDecision::RecheckIn(IDLE_SILENCE - quiet);
    }
    WakeDecision::Nudge
}

impl TmatedEngine {
    /// Start the single idle-wakeup scheduler task (idempotent per engine lifetime).
    pub(crate) fn spawn_idle_wakeup(self: &std::sync::Arc<Self>) {
        let weak = std::sync::Arc::downgrade(self);
        let mut events = self.subscribe_internal_events();
        let mut shutdown = self.subscribe_shutdown();
        let mut turns = self.agent_control.subscribe_turn_events();
        {
            let weak = weak.clone();
            tokio::spawn(async move {
                loop {
                    let ev = match turns.recv().await {
                        Ok(ev) => Some(ev),
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => None,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    let Some(engine) = weak.upgrade() else { break };
                    engine.idle_wakeup.on_turn_event(ev.as_ref());
                }
            });
        }
        // Relay relevant bus events into the scheduler's Notify.
        {
            let weak = weak.clone();
            tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(ev) => {
                            let agent_gone = match ev.event_type.as_str() {
                                "pane.exited" | "pane.stopped" | "pane.retired" => true,
                                "pane.updated" => ev
                                    .payload
                                    .get("detected_agent")
                                    .is_some_and(|a| a.is_null()),
                                _ => false,
                            };
                            if agent_gone {
                                let Some(engine) = weak.upgrade() else { break };
                                engine.idle_wakeup.forget_ready(&ev.entity_id);
                            }
                            if matches!(
                                ev.event_type.as_str(),
                                "pane.updated"
                                    | "pane.hook_event"
                                    | "team.report_updated"
                                    | "dispatch.updated"
                            ) {
                                let Some(engine) = weak.upgrade() else { break };
                                engine.idle_wakeup.wake();
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let Some(engine) = weak.upgrade() else { break };
                            engine.idle_wakeup.wake();
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }
        let runtime = std::sync::Arc::clone(&self.idle_wakeup);
        // Reports left pending by a previous daemon run get one evaluation at startup.
        runtime.wake();
        tokio::spawn(async move {
            let mut next: Option<Instant> = None;
            loop {
                // `notify_one` keeps a permit, so a wake during the previous pass is not lost.
                let notified = runtime.notify.notified();
                tokio::pin!(notified);
                let timer = async {
                    match next {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = &mut notified => tokio::time::sleep(DEBOUNCE).await,
                    _ = timer => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        continue;
                    }
                }
                let Some(engine) = weak.upgrade() else { break };
                next = engine.run_idle_wakeup_pass().await;
            }
        });
    }

    /// Human keystrokes arrived for a local pane: drafts and silence windows changed.
    pub(crate) fn note_human_input(&self, _pane_id: &str) {
        self.idle_wakeup.wake();
    }

    /// Pending signature per locally owned pane (unreserved pending Team reports and queued
    /// `dispatch:` context items), plus every pane that still has unfinished work at all,
    /// including reports only temporarily leased to a hand-off.
    fn idle_wakeup_candidates(&self) -> (BTreeMap<String, String>, HashSet<String>) {
        let mut pending: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut unfinished = HashSet::new();
        // Panes with work a nudge can make the agent pick up (anything not leased).
        let mut wakeable = HashSet::new();
        for (pane, key, leased) in self.pending_report_keys() {
            unfinished.insert(pane.clone());
            if !leased {
                wakeable.insert(pane.clone());
            }
            // Leased keys stay in the signature, so a lease taken and dropped never makes the
            // batch look different (and nudge-worthy) in between.
            pending.entry(pane).or_default().insert(key);
        }
        for (pane, sources) in self.agent_control.pending_dispatch_context_sources() {
            unfinished.insert(pane.clone());
            wakeable.insert(pane.clone());
            pending.entry(pane).or_default().extend(sources);
        }
        let candidates = pending
            .into_iter()
            .filter(|(pane, _)| wakeable.contains(pane))
            .map(|(pane, keys)| (pane, keys.into_iter().collect::<Vec<_>>().join(",")))
            .collect();
        (candidates, unfinished)
    }

    /// One evaluation of all candidates; returns the earliest absolute re-check deadline, if
    /// any. Deadlines are merged as absolute instants, each taken when it is decided, so time
    /// spent awaiting one pane's runner never postpones another pane's deadline.
    pub(crate) async fn run_idle_wakeup_pass(&self) -> Option<Instant> {
        let (candidates, unfinished) = self.idle_wakeup_candidates();
        // Forget panes with nothing unfinished: their next batch is a fresh single flight. A
        // report leased to an in-progress hand-off is still unfinished: if the lease is dropped
        // the same batch returns and must keep its single flight and cooldown. A stranded nudge
        // text is kept so a later batch can still submit it.
        self.idle_wakeup
            .panes
            .lock()
            .expect("idle wakeup lock")
            .retain(|pane, st| {
                if !candidates.contains_key(pane) {
                    // No wakeable batch: nothing is owed until an event brings one.
                    st.retry_owed = false;
                    st.info_failures = 0;
                    st.next_retry_at = None;
                }
                unfinished.contains(pane)
                    || st.unsubmitted_nudge.is_some()
                    || st.unconfirmed_enter.is_some()
            });
        let mut next: Option<Instant> = None;
        let mut earliest = |at: Instant| next = Some(next.map_or(at, |n| n.min(at)));
        for (pane_id, signature) in candidates {
            let Ok(Some(pane)) = self.store.get_pane(&pane_id) else {
                continue;
            };
            if self.resolve_owner_node_id(&pane.server_id) != self.node_id {
                continue;
            }
            // A live native receiver takes the reports by event: no runner query, no PTY
            // write, no silence window. Withdrawing it wakes this scheduler again.
            if self.idle_wakeup.has_native_channel(&pane_id) {
                self.wake_team_report_waiters();
                continue;
            }
            let in_turn = self.agent_control.is_in_turn(&pane_id);
            let osc_turn = self.agent_control.osc_turn(&pane_id);
            let pty_busy = self.pty_dispatch_in_flight(&pane_id);
            let agent_ready = self.idle_wakeup.is_ready(&pane_id, osc_turn);
            if !agent_ready || !pane_is_idle_agent(&pane, in_turn, osc_turn, pty_busy) {
                continue;
            }
            let Some(endpoint) = pane.runner_socket.clone() else {
                continue;
            };
            // A pass woken by another pane's event before this pane's backoff deadline leaves
            // its query (and retry budget) alone; the deadline stays on the timer.
            let backoff = self
                .idle_wakeup
                .panes
                .lock()
                .expect("idle wakeup lock")
                .get(&pane_id)
                .and_then(|st| st.backoff_deadline(Instant::now()));
            if let Some(at) = backoff {
                earliest(at);
                continue;
            }
            let human = match tokio::time::timeout(
                RUNNER_INFO_TIMEOUT,
                send_runner_request(&endpoint, &RunnerRequest::GetInfo),
            )
            .await
            {
                Ok(Ok(RunnerResponse::Info(info))) if info.running => info.human_input,
                Ok(Ok(RunnerResponse::Info(_))) => continue,
                _ => {
                    // Transient query failure: with a retry owed or an outcome unsettled, no
                    // event may ever come, so keep a bounded backoff timer.
                    let retry = self
                        .idle_wakeup
                        .panes
                        .lock()
                        .expect("idle wakeup lock")
                        .get_mut(&pane_id)
                        .and_then(|st| st.info_failed(Instant::now()));
                    if let Some(at) = retry {
                        earliest(at);
                    }
                    continue;
                }
            };
            // The runner query yielded: re-read everything it may have changed (a turn start,
            // a session end clearing readiness and the OSC state, a pane update). Readiness
            // and OSC state are taken fresh only, never revived from before the await.
            let Ok(Some(pane)) = self.store.get_pane(&pane_id) else {
                continue;
            };
            let in_turn = in_turn || self.agent_control.is_in_turn(&pane_id);
            let osc_turn = self.agent_control.osc_turn(&pane_id);
            let agent_ready = self.idle_wakeup.is_ready(&pane_id, osc_turn);
            let pty_busy = pty_busy || self.pty_dispatch_in_flight(&pane_id);
            let state = {
                let mut panes = self.idle_wakeup.panes.lock().expect("idle wakeup lock");
                let st = panes.entry(pane_id.clone()).or_default();
                st.info_failures = 0;
                st.next_retry_at = None;
                st.reconcile(human.as_ref());
                st.clone()
            };
            let input = WakeInputs {
                pane: &pane,
                in_turn,
                osc_turn,
                pty_dispatch_in_flight: pty_busy,
                agent_ready,
                human,
                signature: &signature,
                // Read after the runner query (a receiver may have registered meanwhile) with
                // no await before the write. One registering later still gets the reports,
                // each handed over once by its lease; the nudge only adds a turn.
                native_channel: self.idle_wakeup.has_native_channel(&pane_id),
            };
            let now = Instant::now();
            let (write_seq, pending_text) = match decide(&input, &state, now) {
                // A receiver registered during the runner query: a waiter reserves what is
                // pending as it registers, and a lease is already handing reports over.
                WakeDecision::Native => continue,
                WakeDecision::Wait => {
                    // Decided: only an event can change this, and it re-evaluates.
                    if let Some(st) = self
                        .idle_wakeup
                        .panes
                        .lock()
                        .expect("idle wakeup lock")
                        .get_mut(&pane_id)
                    {
                        st.retry_owed = false;
                    }
                    continue;
                }
                WakeDecision::RecheckIn(d) => {
                    earliest(now + d);
                    continue;
                }
                WakeDecision::Nudge => (human.map_or(0, |h| h.write_seq), None),
                WakeDecision::SubmitPendingNudge(seq) => (seq, state.unsubmitted_nudge),
            };
            // A PTY dispatch submitting right now holds the lock; its `dispatch.updated`
            // event re-evaluates this pane afterwards.
            let submit_lock = self.pty_submit_lock(&pane_id);
            let Ok(_submitting) = submit_lock.try_lock() else {
                continue;
            };
            if self.pty_dispatch_in_flight(&pane_id) {
                continue;
            }
            let outcome = self
                .write_idle_nudge(&pane_id, &endpoint, write_seq, pending_text)
                .await;
            let retry = self.record_nudge_outcome(&pane_id, &signature, outcome);
            if let Some(st) = self
                .idle_wakeup
                .panes
                .lock()
                .expect("idle wakeup lock")
                .get_mut(&pane_id)
            {
                st.retry_owed = retry;
            }
            if retry {
                earliest(Instant::now() + WAKEUP_RETRY);
            }
        }
        next
    }

    /// Update single flight / cooldown / stranded-text memory after a nudge attempt; `true`
    /// when a retry timer is needed. The scheduler is a single serial task, so the single
    /// flight is recorded only when the Enter was (or may have been) written: a refused or
    /// unwritten write must not lock the batch out, and a write of unknown outcome is settled
    /// against the runner's write token on the next pass, never simply repeated.
    fn record_nudge_outcome(&self, pane_id: &str, signature: &str, outcome: NudgeOutcome) -> bool {
        let mut panes = self.idle_wakeup.panes.lock().expect("idle wakeup lock");
        let st = panes.entry(pane_id.to_string()).or_default();
        let mut attempted = || {
            st.nudged_signature = Some(signature.to_string());
            st.last_nudge = Some(Instant::now());
        };
        match outcome {
            NudgeOutcome::Submitted => {
                attempted();
                st.unsubmitted_nudge = None;
                st.unconfirmed_enter = None;
                false
            }
            // Someone (human or another Teammate write) got there first; nothing of ours was
            // submitted. Their next input event re-evaluates.
            NudgeOutcome::TextRefused => false,
            NudgeOutcome::EnterRefused => {
                st.unsubmitted_nudge = None;
                false
            }
            NudgeOutcome::TextNotWritten => true,
            // A native receiver took over before any byte was written; withdrawing it
            // re-evaluates the pane.
            NudgeOutcome::TextPreempted => false,
            // A native receiver took over between the text and its Enter: the text is
            // stranded, to be completed (or not) by the `(token, write_seq)` guard once the
            // receiver is gone; withdrawing it re-evaluates the pane.
            NudgeOutcome::EnterPreempted { text } => {
                st.unsubmitted_nudge = Some(text);
                false
            }
            NudgeOutcome::TextUnknown { text } | NudgeOutcome::EnterNotWritten { text } => {
                st.unsubmitted_nudge = Some(text);
                true
            }
            NudgeOutcome::EnterUnknown { text, enter_token } => {
                attempted();
                st.unsubmitted_nudge = Some(text);
                st.unconfirmed_enter = Some(enter_token);
                true
            }
        }
    }

    /// Types the nudge text (unless only the Enter of `pending_text` is missing) and submits
    /// it. Every write is guarded by the runner, atomically with the write: the human must
    /// still be silent with no draft, and the runner's `write_seq` must be exactly `write_seq`
    /// (text) / the text's successor (Enter), so any other write in between, human or
    /// Teammate-internal, makes the runner refuse the Enter instead of submitting mixed input.
    /// Each write carries a fresh token so an unknown outcome can be settled later.
    async fn write_idle_nudge(
        &self,
        pane_id: &str,
        endpoint: &str,
        write_seq: u64,
        pending_text: Option<(u64, u64)>,
    ) -> NudgeOutcome {
        let seq = tmate_domain::build_pty_submit_sequence(WAKEUP_NUDGE);
        let text = match pending_text {
            Some(text) => text,
            None => {
                let token = next_write_token();
                match self
                    .guarded_nudge_write(pane_id, endpoint, seq.payload, write_seq, token)
                    .await
                {
                    WriteResult::Written => {}
                    WriteResult::Refused => {
                        tracing::info!(pane = %pane_id, "idle wakeup nudge withheld: other input");
                        return NudgeOutcome::TextRefused;
                    }
                    WriteResult::NotWritten => return NudgeOutcome::TextNotWritten,
                    WriteResult::Preempted => return NudgeOutcome::TextPreempted,
                    WriteResult::Unknown => {
                        return NudgeOutcome::TextUnknown {
                            text: (token, write_seq + 1),
                        };
                    }
                }
                tokio::time::sleep(seq.enter_delay).await;
                (token, write_seq + 1)
            }
        };
        let enter_seq = text.1;
        let enter_token = next_write_token();
        match self
            .guarded_nudge_write(pane_id, endpoint, seq.submit, enter_seq, enter_token)
            .await
        {
            WriteResult::Written => {
                tracing::info!(pane = %pane_id, "idle wakeup nudge written for pending Team reports");
                self.emit_event(
                    "pane.idle_wakeup",
                    pane_id,
                    format!("Idle wakeup nudge sent to {pane_id}"),
                    serde_json::json!({ "pane_id": pane_id }),
                );
                NudgeOutcome::Submitted
            }
            WriteResult::Refused => {
                tracing::info!(pane = %pane_id, "idle wakeup Enter withheld: other input");
                NudgeOutcome::EnterRefused
            }
            WriteResult::NotWritten => NudgeOutcome::EnterNotWritten { text },
            WriteResult::Preempted => {
                tracing::info!(pane = %pane_id, "idle wakeup Enter withheld: native receiver");
                NudgeOutcome::EnterPreempted { text }
            }
            WriteResult::Unknown => NudgeOutcome::EnterUnknown { text, enter_token },
        }
    }

    async fn guarded_nudge_write(
        &self,
        pane_id: &str,
        endpoint: &str,
        data: Vec<u8>,
        expected_write_seq: u64,
        write_token: u64,
    ) -> WriteResult {
        let req = RunnerRequest::WriteInput {
            data,
            internal: true,
            guard: Some(HumanIdleGuard {
                require_human_idle_ms: IDLE_SILENCE.as_millis() as u64,
                require_clean_draft: true,
                expected_write_seq: Some(expected_write_seq),
            }),
            write_token: Some(write_token),
        };
        // Held until the runner answered (or the deadline): a native receiver registering
        // meanwhile waits, and one registered before wins and nothing is written.
        let _gate = self.idle_wakeup.pty_write_gate.lock().await;
        if self.idle_wakeup.has_native_channel(pane_id) {
            return WriteResult::Preempted;
        }
        let deadline = Instant::now() + WAKEUP_WRITE_TIMEOUT;
        // No connection, no request: definitely not written.
        let mut stream =
            match tokio::time::timeout_at(deadline, connect_runner_stream(endpoint)).await {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => {
                    tracing::warn!(pane = %pane_id, error = %e, "idle wakeup runner unreachable");
                    return WriteResult::NotWritten;
                }
                Err(_) => {
                    tracing::warn!(pane = %pane_id, "idle wakeup runner connect timed out");
                    return WriteResult::NotWritten;
                }
            };
        let exchange = async {
            write_frame(&mut stream, &req).await?;
            read_frame::<_, RunnerResponse>(&mut stream).await
        };
        match tokio::time::timeout_at(deadline, exchange).await {
            Ok(Ok(RunnerResponse::Ok)) => WriteResult::Written,
            Ok(Ok(RunnerResponse::InputRejected { .. })) => WriteResult::Refused,
            // A runner error may follow a partial PTY write; a broken exchange or a deadline
            // may follow a full one. Only the runner's write token can tell later.
            Ok(Ok(other)) => {
                tracing::warn!(pane = %pane_id, ?other, "idle wakeup write failed");
                WriteResult::Unknown
            }
            Ok(Err(e)) => {
                tracing::warn!(pane = %pane_id, error = %e, "idle wakeup write failed");
                WriteResult::Unknown
            }
            Err(_) => {
                tracing::warn!(pane = %pane_id, "idle wakeup write timed out");
                WriteResult::Unknown
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteResult {
    Written,
    /// The runner's guard refused; nothing was written.
    Refused,
    /// The request never reached the runner (no connection).
    NotWritten,
    /// A native receiver is live on the pane: nothing was sent.
    Preempted,
    /// No confirmation: some or all bytes may have reached the PTY.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NudgeOutcome {
    Submitted,
    TextRefused,
    EnterRefused,
    TextNotWritten,
    TextPreempted,
    /// `text`: the nudge text's write token and the runner `write_seq` right after it.
    TextUnknown {
        text: (u64, u64),
    },
    EnterNotWritten {
        text: (u64, u64),
    },
    EnterPreempted {
        text: (u64, u64),
    },
    EnterUnknown {
        text: (u64, u64),
        enter_token: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmate_protocol::ClientResponse;

    fn idle_agent() -> PaneRecord {
        PaneRecord {
            id: "pane-a".into(),
            server_id: "local".into(),
            status: PaneStatus::Idle,
            detected_agent: Some("Copilot".into()),
            ..Default::default()
        }
    }

    fn quiet(ms: u64) -> Option<HumanInputStatus> {
        Some(HumanInputStatus {
            human_idle_ms: ms,
            input_idle_ms: ms,
            draft_dirty: false,
            write_seq: 0,
            last_write_token: None,
        })
    }

    fn inputs<'a>(pane: &'a PaneRecord, human: Option<HumanInputStatus>) -> WakeInputs<'a> {
        WakeInputs {
            pane,
            in_turn: false,
            osc_turn: None,
            pty_dispatch_in_flight: false,
            agent_ready: true,
            human,
            signature: "tmsg-1:pane-a",
            native_channel: false,
        }
    }

    #[test]
    fn silent_idle_agent_without_draft_is_nudged_exactly_once() {
        let pane = idle_agent();
        let now = Instant::now();
        let mut st = PaneWakeState::default();
        assert_eq!(
            decide(&inputs(&pane, quiet(60_000)), &st, now),
            WakeDecision::Nudge
        );
        st.nudged_signature = Some("tmsg-1:pane-a".into());
        st.last_nudge = Some(now);
        let later = now + Duration::from_secs(3600);
        assert_eq!(
            decide(&inputs(&pane, quiet(3_600_000)), &st, later),
            WakeDecision::Wait,
            "the same pending batch never nudges twice"
        );
        // A new batch inside the cooldown waits for its exact expiry, then nudges.
        let mut next = inputs(&pane, quiet(120_000));
        next.signature = "tmsg-1:pane-a,tmsg-2:pane-a";
        assert_eq!(
            decide(&next, &st, now + Duration::from_secs(60)),
            WakeDecision::RecheckIn(NUDGE_COOLDOWN - Duration::from_secs(60))
        );
        assert_eq!(
            decide(&next, &st, now + NUDGE_COOLDOWN),
            WakeDecision::Nudge
        );
    }

    #[test]
    fn human_typing_or_recent_input_never_nudges() {
        let pane = idle_agent();
        let st = PaneWakeState::default();
        let now = Instant::now();
        let typing = Some(HumanInputStatus {
            human_idle_ms: 10 * 60_000,
            input_idle_ms: 10 * 60_000,
            draft_dirty: true,
            write_seq: 0,
            last_write_token: None,
        });
        assert_eq!(decide(&inputs(&pane, typing), &st, now), WakeDecision::Wait);
        assert_eq!(
            decide(&inputs(&pane, quiet(59_999)), &st, now),
            WakeDecision::RecheckIn(Duration::from_millis(1))
        );
        // Any recent write (e.g. a nudge just before a daemon restart) also defers.
        let recent_internal = Some(HumanInputStatus {
            human_idle_ms: 10 * 60_000,
            input_idle_ms: 1_000,
            draft_dirty: false,
            write_seq: 0,
            last_write_token: None,
        });
        assert_eq!(
            decide(&inputs(&pane, recent_internal), &st, now),
            WakeDecision::RecheckIn(Duration::from_secs(59))
        );
        // An older runner cannot tell humans from Teammate: never nudge.
        assert_eq!(decide(&inputs(&pane, None), &st, now), WakeDecision::Wait);
    }

    #[test]
    fn working_or_non_idle_agent_panes_are_never_nudged() {
        let st = PaneWakeState::default();
        let now = Instant::now();
        let mut cases: Vec<(&str, PaneRecord, bool, Option<bool>, bool)> = Vec::new();
        for status in [
            PaneStatus::Running,
            PaneStatus::Starting,
            PaneStatus::NeedsApproval,
            PaneStatus::WaitingCredential,
            PaneStatus::Completed,
            PaneStatus::Failed,
            PaneStatus::UnknownOffline,
        ] {
            let mut p = idle_agent();
            p.status = status;
            cases.push(("status", p, false, None, false));
        }
        let fresh = idle_agent();
        let mut i = inputs(&fresh, quiet(10 * 60_000));
        i.agent_ready = false;
        assert_eq!(decide(&i, &st, now), WakeDecision::Wait, "not ready");
        let mut shell = idle_agent();
        shell.detected_agent = None;
        cases.push(("plain shell", shell, false, None, false));
        let mut active = idle_agent();
        active.agent_turn_active = true;
        cases.push(("persisted turn", active, false, None, false));
        cases.push(("hook turn", idle_agent(), true, None, false));
        cases.push(("osc turn", idle_agent(), false, Some(true), false));
        cases.push(("pty dispatch", idle_agent(), false, None, true));
        for (label, pane, in_turn, osc_turn, pty) in &cases {
            let mut i = inputs(pane, quiet(10 * 60_000));
            i.in_turn = *in_turn;
            i.osc_turn = *osc_turn;
            i.pty_dispatch_in_flight = *pty;
            assert_eq!(
                decide(&i, &st, now),
                WakeDecision::Wait,
                "{label} {:?}",
                pane.status
            );
        }
    }

    #[tokio::test]
    async fn owner_nudges_an_idle_agent_once_with_an_internal_write() {
        use crate::dispatch::tests::setup_engine_with_mock_pane;
        use tmate_domain::{RuntimeKind, TeamMessageAuthor, TeamReportDelivery};

        let (_dir, engine, runner, mock) =
            setup_engine_with_mock_pane("pane-a", RuntimeKind::CopilotCli, Some("copilot")).await;
        let mut pane = engine.store.get_pane("pane-a").unwrap().unwrap();
        pane.status = PaneStatus::Idle;
        pane.detected_agent = Some("copilot".into());
        engine.store.upsert_pane(&pane).unwrap();
        let report = |id: &str| TeamReportDelivery {
            message_id: id.into(),
            team_id: "team-x".into(),
            recipient_pane_id: "pane-a".into(),
            recipient_server_id: engine.node_id.clone(),
            author: TeamMessageAuthor::User,
            body: "done".into(),
            created_at_ms: 1,
            ..Default::default()
        };
        let set_human = |h: Option<HumanInputStatus>| *runner.human_input.lock().unwrap() = h;
        let writes = || runner.writes.lock().unwrap().len();

        // Nothing pending: no runner traffic, no timer.
        set_human(quiet(10 * 60_000));
        assert_eq!(pass(&engine).await, None);
        engine
            .store
            .merge_team_report(&report("tmsg-1"), false)
            .unwrap();
        engine.idle_wakeup.on_turn_completed("pane-a");

        // Older runner, a draft being typed, or recent keystrokes: no write.
        set_human(None);
        assert_eq!(pass(&engine).await, None);
        set_human(Some(HumanInputStatus {
            human_idle_ms: 10 * 60_000,
            input_idle_ms: 10 * 60_000,
            draft_dirty: true,
            write_seq: 0,
            last_write_token: None,
        }));
        assert_eq!(pass(&engine).await, None);
        set_human(quiet(20_000));
        assert_eq!(pass(&engine).await, Some(Duration::from_secs(40)));
        assert_eq!(writes(), 0);

        // A just-launched agent reports Idle before its prompt reads input: wait for proof.
        engine.idle_wakeup.forget_ready("pane-a");
        set_human(quiet(10 * 60_000));
        assert_eq!(pass(&engine).await, None);
        assert_eq!(writes(), 0);
        engine.idle_wakeup.on_turn_completed("pane-a");
        engine.idle_wakeup.forget_ready("pane-a");
        assert_eq!(pass(&engine).await, None);
        assert_eq!(writes(), 0, "a relaunched agent must prove readiness again");
        engine.idle_wakeup.on_turn_completed("pane-a");

        // Working pane: never.
        pane.status = PaneStatus::Running;
        pane.agent_turn_active = true;
        engine.store.upsert_pane(&pane).unwrap();
        set_human(quiet(10 * 60_000));
        assert_eq!(pass(&engine).await, None);
        assert_eq!(writes(), 0);
        pane.status = PaneStatus::Idle;
        pane.agent_turn_active = false;
        engine.store.upsert_pane(&pane).unwrap();

        // Silent and idle: exactly one nudge, written as Teammate-internal input.
        let mut bus = engine.subscribe_internal_events();
        assert_eq!(pass(&engine).await, None);
        let text: Vec<u8> = runner.writes.lock().unwrap().concat();
        assert_eq!(text, format!("{WAKEUP_NUDGE}\r").into_bytes());
        assert!(runner.write_internal.lock().unwrap().iter().all(|i| *i));
        // Every nudge write carries the runner-side atomic guard.
        let guards = runner.write_guards.lock().unwrap().clone();
        assert!(!guards.is_empty());
        // Text then Enter, bound to consecutive runner write counters.
        assert_eq!(
            guards,
            [0, 1].map(|seq| Some(HumanIdleGuard {
                require_human_idle_ms: 60_000,
                require_clean_draft: true,
                expected_write_seq: Some(seq),
            }))
        );
        let n = writes();
        assert!(n >= 1);
        loop {
            let ev = bus.try_recv().expect("idle wakeup event");
            if ev.event_type == "pane.idle_wakeup" {
                assert_eq!(ev.entity_id, "pane-a");
                break;
            }
        }
        // The report bodies never go through the PTY.
        assert!(!String::from_utf8_lossy(&text).contains("done"));

        // Same batch: no repeat. A new batch inside the cooldown waits for its expiry.
        assert_eq!(pass(&engine).await, None);
        engine
            .store
            .merge_team_report(&report("tmsg-2"), false)
            .unwrap();
        let recheck = pass(&engine).await.expect("cooldown timer");
        assert!(recheck > NUDGE_COOLDOWN - Duration::from_secs(5));
        assert_eq!(writes(), n);

        // Delivered (nothing pending): state is forgotten, so the next batch is fresh.
        for id in ["tmsg-1", "tmsg-2"] {
            let mut d = report(id);
            d.delivered_at_ms = Some(2);
            engine.store.merge_team_report(&d, true).unwrap();
        }
        assert_eq!(pass(&engine).await, None);
        assert!(engine.idle_wakeup.panes.lock().unwrap().is_empty());
        runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.abort();
    }

    /// A context dispatch waiting for the next turn is exactly what the wakeup is for; a PTY
    /// dispatch types into the terminal itself and must never be nudged over.
    #[tokio::test]
    async fn context_dispatch_waiting_for_a_turn_is_woken_but_pty_dispatch_is_not() {
        use crate::dispatch::CreateDispatchParams;
        use crate::dispatch::tests::{setup_engine_with_mock_pane, wait_dispatch_status};
        use tmate_domain::{DispatchMode, DispatchOrigin, DispatchStatus, RuntimeKind};

        for mode in [DispatchMode::Context, DispatchMode::Pty] {
            let (_dir, engine, runner, mock) =
                setup_engine_with_mock_pane("pane-c", RuntimeKind::CopilotCli, Some("copilot"))
                    .await;
            let mut pane = engine.store.get_pane("pane-c").unwrap().unwrap();
            pane.status = PaneStatus::Idle;
            pane.detected_agent = Some("copilot".into());
            engine.store.upsert_pane(&pane).unwrap();
            *runner.human_input.lock().unwrap() = quiet(10 * 60_000);
            engine.idle_wakeup.on_turn_completed("pane-c");
            let ClientResponse::Dispatch(d) = engine
                .handle_create_dispatch(
                    CreateDispatchParams {
                        target_pane_id: "pane-c".into(),
                        payload: "context task".into(),
                        mode,
                        origin: DispatchOrigin::Cli,
                        deadline_s: None,
                        parent_dispatch_id: None,
                        dispatch_id: None,
                    },
                    None,
                )
                .await
            else {
                panic!("dispatch rejected");
            };
            wait_dispatch_status(&engine, &d.id, DispatchStatus::Sent, Duration::from_secs(5))
                .await;
            if mode == DispatchMode::Pty {
                // Give Pty mode a pending report too, so only the in-flight guard can hold it.
                engine.agent_control.enqueue_context(
                    "pane-c",
                    "x".into(),
                    Some(format!("dispatch:{}", d.id)),
                );
            }
            let before = runner.writes.lock().unwrap().concat();
            pass(&engine).await;
            let after = runner.writes.lock().unwrap().concat();
            let nudged = String::from_utf8_lossy(&after[before.len()..]).contains(WAKEUP_NUDGE);
            assert_eq!(nudged, mode == DispatchMode::Context, "{mode:?}");
            runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            mock.abort();
        }
    }

    #[test]
    fn readiness_needs_a_completed_turn_or_a_live_copilot_idle_prompt() {
        let rt = IdleWakeupRuntime::default();
        assert!(!rt.is_ready("pane-a", None));
        assert!(!rt.is_ready("pane-a", Some(true)));
        assert!(rt.is_ready("pane-a", Some(false)));
        rt.on_turn_completed("pane-a");
        assert!(rt.is_ready("pane-a", None));
        rt.forget_ready("pane-a");
        assert!(!rt.is_ready("pane-a", None));
    }

    #[tokio::test]
    async fn completed_turns_mark_readiness_and_agent_exit_forgets_it() {
        use crate::dispatch::tests::setup_engine_with_mock_pane;
        let (_dir, engine, _runner, _mock) = setup_engine_with_mock_pane(
            "pane-r",
            tmate_domain::RuntimeKind::CopilotCli,
            Some("copilot"),
        )
        .await;
        engine.spawn_idle_wakeup();
        let wait_for = |want: bool| {
            let engine = engine.clone();
            async move {
                for _ in 0..200 {
                    if engine.idle_wakeup.is_ready("pane-r", None) == want {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                false
            }
        };
        assert!(!engine.idle_wakeup.is_ready("pane-r", None));
        engine.agent_control.notify_turn_completed("pane-r");
        assert!(
            wait_for(true).await,
            "turn completion marks the agent ready"
        );
        engine.emit_event("pane.exited", "pane-r", "exited", serde_json::json!({}));
        assert!(wait_for(false).await, "exit forgets readiness");
        engine.agent_control.notify_turn_completed("pane-r");
        assert!(wait_for(true).await);
        engine.emit_event(
            "pane.updated",
            "pane-r",
            "updated",
            serde_json::json!({ "detected_agent": null }),
        );
        assert!(
            wait_for(false).await,
            "agent leaving the pane forgets readiness"
        );
    }

    #[test]
    fn a_started_turn_resets_the_cooldown_but_never_renudges_the_same_batch() {
        let rt = IdleWakeupRuntime::default();
        rt.panes.lock().unwrap().insert(
            "pane-a".into(),
            PaneWakeState {
                nudged_signature: Some("sig".into()),
                last_nudge: Some(Instant::now()),
                unsubmitted_nudge: Some((1, 5)),
                // An Enter of unknown outcome: only the runner's token settles it.
                unconfirmed_enter: Some(2),
                ..Default::default()
            },
        );
        rt.on_turn_started("pane-a");
        let mut st = rt.panes.lock().unwrap().get("pane-a").cloned().unwrap();
        assert_eq!(st.unconfirmed_enter, Some(2), "a turn alone proves nothing");
        assert_eq!(st.unsubmitted_nudge, Some((1, 5)));
        let landed = HumanInputStatus {
            write_seq: 6,
            last_write_token: Some(2),
            ..quiet(60_000).unwrap()
        };
        st.reconcile(Some(&landed));
        assert_eq!(st.nudged_signature.as_deref(), Some("sig"));
        assert_eq!((st.unsubmitted_nudge, st.unconfirmed_enter), (None, None));
        let pane = idle_agent();
        let mut i = inputs(&pane, quiet(60_000));
        i.signature = "sig";
        assert_eq!(decide(&i, &st, Instant::now()), WakeDecision::Wait);
        i.signature = "sig,tmsg-2";
        assert_eq!(decide(&i, &st, Instant::now()), WakeDecision::Nudge);
    }

    async fn idle_pane_with_pending_report() -> (
        tempfile::TempDir,
        std::sync::Arc<TmatedEngine>,
        std::sync::Arc<crate::dispatch::tests::MockRunnerState>,
        tokio::task::JoinHandle<()>,
    ) {
        use crate::dispatch::tests::setup_engine_with_mock_pane;
        use tmate_domain::{RuntimeKind, TeamMessageAuthor, TeamReportDelivery};
        let (dir, engine, runner, mock) =
            setup_engine_with_mock_pane("pane-a", RuntimeKind::CopilotCli, Some("copilot")).await;
        let mut pane = engine.store.get_pane("pane-a").unwrap().unwrap();
        pane.status = PaneStatus::Idle;
        pane.detected_agent = Some("copilot".into());
        engine.store.upsert_pane(&pane).unwrap();
        engine
            .store
            .merge_team_report(
                &TeamReportDelivery {
                    message_id: "tmsg-1".into(),
                    team_id: "team-x".into(),
                    recipient_pane_id: "pane-a".into(),
                    recipient_server_id: engine.node_id.clone(),
                    author: TeamMessageAuthor::User,
                    body: "done".into(),
                    created_at_ms: 1,
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        engine.idle_wakeup.on_turn_completed("pane-a");
        *runner.human_input.lock().unwrap() = quiet(10 * 60_000);
        (dir, engine, runner, mock)
    }

    /// One pass, its re-check deadline as the delay from now rounded to 100 ms (the little
    /// time between deciding a deadline and the pass end must not blur whole-second checks).
    async fn pass(engine: &TmatedEngine) -> Option<Duration> {
        let at = engine.run_idle_wakeup_pass().await?;
        let ms = at.saturating_duration_since(Instant::now()).as_millis() as u64;
        Some(Duration::from_millis((ms + 50) / 100 * 100))
    }

    fn nudged(runner: &crate::dispatch::tests::MockRunnerState) -> Vec<u8> {
        runner.writes.lock().unwrap().concat()
    }

    /// Pretend the pane has been silent for ten minutes, keeping the runner's write counter
    /// and draft state.
    fn silence(runner: &crate::dispatch::tests::MockRunnerState) {
        let mut h = runner.human_input.lock().unwrap();
        let h = h.as_mut().unwrap();
        h.human_idle_ms = 10 * 60_000;
        h.input_idle_ms = 10 * 60_000;
    }

    fn stop(runner: &crate::dispatch::tests::MockRunnerState, mock: tokio::task::JoinHandle<()>) {
        runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.abort();
    }

    #[tokio::test]
    async fn any_write_between_nudge_text_and_enter_refuses_the_enter() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        // Another Teammate write (e.g. a dispatch payload) lands right after the nudge text.
        *runner.interleave_after_write.lock().unwrap() = Some(b"dispatch payload".to_vec());
        assert_eq!(pass(&engine).await, None);
        let stream = nudged(&runner);
        assert_eq!(
            stream,
            format!("{WAKEUP_NUDGE}dispatch payload").into_bytes(),
            "no Enter submits the mixed input"
        );
        // Enter was refused by the runner, not merely skipped.
        assert_eq!(runner.write_guards.lock().unwrap().len(), 2);
        // Nothing of ours is pending: the mixed draft is not completed later either.
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), stream);
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_pty_dispatch_submit_and_a_nudge_never_interleave() {
        use crate::dispatch::CreateDispatchParams;
        use tmate_domain::{DispatchMode, DispatchOrigin};
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        // A submit in progress holds the pane's lock: the nudge stays away.
        let lock = engine.pty_submit_lock("pane-a");
        let held = lock.lock().await;
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty());
        // And a PTY dispatch waits for a submit in progress instead of writing into it.
        let ClientResponse::Dispatch(_) = engine
            .handle_create_dispatch(
                CreateDispatchParams {
                    target_pane_id: "pane-a".into(),
                    payload: "pty task".into(),
                    mode: DispatchMode::Pty,
                    origin: DispatchOrigin::Cli,
                    deadline_s: None,
                    parent_dispatch_id: None,
                    dispatch_id: None,
                },
                None,
            )
            .await
        else {
            panic!("dispatch rejected");
        };
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(nudged(&runner).is_empty(), "dispatch waited for the lock");
        drop(held);
        for _ in 0..200 {
            if nudged(&runner).ends_with(b"\r") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(String::from_utf8_lossy(&nudged(&runner)).starts_with("pty task"));
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn state_is_reread_after_the_runner_query() {
        // Readiness from Copilot's OSC idle prompt only; the session ends during `GetInfo`.
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        engine.idle_wakeup.forget_ready("pane-a");
        engine.agent_control.set_osc_turn("pane-a", false);
        let e = engine.clone();
        *runner.on_get_info.lock().unwrap() =
            Some(Box::new(move || e.agent_control.clear_osc_turn("pane-a")));
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty(), "stale OSC idle is not revived");

        // Readiness from a completed turn, forgotten by a session end during `GetInfo`.
        engine.idle_wakeup.on_turn_completed("pane-a");
        let e = engine.clone();
        *runner.on_get_info.lock().unwrap() =
            Some(Box::new(move || e.idle_wakeup.forget_ready("pane-a")));
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty(), "stale readiness is not used");

        // The pane itself started working during `GetInfo`.
        engine.idle_wakeup.on_turn_completed("pane-a");
        let e = engine.clone();
        *runner.on_get_info.lock().unwrap() = Some(Box::new(move || {
            let mut p = e.store.get_pane("pane-a").unwrap().unwrap();
            p.status = PaneStatus::Running;
            e.store.upsert_pane(&p).unwrap();
        }));
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty(), "stale pane record is not used");
        stop(&runner, mock);
    }

    #[test]
    fn lost_turn_events_forget_every_readiness() {
        use crate::agent_control::TurnEvent;
        let rt = IdleWakeupRuntime::default();
        rt.on_turn_event(Some(&TurnEvent::Completed("pane-a".into())));
        rt.on_turn_event(Some(&TurnEvent::Completed("pane-b".into())));
        rt.on_turn_event(Some(&TurnEvent::SessionEnded("pane-b".into())));
        assert!(rt.is_ready("pane-a", None));
        assert!(!rt.is_ready("pane-b", None));
        rt.on_turn_event(None);
        assert!(!rt.is_ready("pane-a", None), "a lost SessionEnded may hide");
    }

    #[tokio::test]
    async fn a_leased_batch_keeps_its_single_flight_and_cooldown() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        assert_eq!(pass(&engine).await, None);
        let once = nudged(&runner);
        assert_eq!(once, format!("{WAKEUP_NUDGE}\r").into_bytes());
        // A hand-off leases the batch, then drops the lease unconfirmed.
        let lease = engine
            .reserve_team_reports("pane-a", "test")
            .expect("lease");
        assert_eq!(pass(&engine).await, None);
        drop(lease);
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), once, "the same batch is not nudged again");
        let st = engine.idle_wakeup.panes.lock().unwrap()["pane-a"].clone();
        assert!(st.last_nudge.is_some(), "cooldown kept");
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_failed_nudge_text_write_is_retried_in_full() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(0, MockWriteFault::Fail);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert!(nudged(&runner).is_empty());
        let st = engine.idle_wakeup.panes.lock().unwrap()["pane-a"].clone();
        assert_eq!(st.nudged_signature, None, "retryable");
        // A runner error may follow a partial write: settled by the write token next pass,
        // which shows nothing of ours landed (clean line), so the text is retried in full.
        assert!(st.unsubmitted_nudge.is_some());
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_timed_out_nudge_text_write_that_never_landed_is_retried_in_full() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(0, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert!(nudged(&runner).is_empty());
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_refused_or_failed_enter_after_the_text_is_completed_later() {
        use crate::dispatch::tests::MockWriteFault;
        for fault in [MockWriteFault::Fail, MockWriteFault::Hang] {
            let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
            runner.write_faults.lock().unwrap().insert(1, fault);
            assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
            assert_eq!(nudged(&runner), WAKEUP_NUDGE.as_bytes(), "{fault:?}");
            // The stranded text is a draft; right after it the silence window restarts.
            assert_eq!(
                pass(&engine).await,
                Some(IDLE_SILENCE),
                "{fault:?}: a timer, never an endless Wait"
            );
            silence(&runner);
            assert_eq!(pass(&engine).await, None);
            assert_eq!(
                nudged(&runner),
                format!("{WAKEUP_NUDGE}\r").into_bytes(),
                "{fault:?}: only the Enter is added"
            );
            let guards = runner.write_guards.lock().unwrap().clone();
            assert_eq!(
                guards.last().unwrap().unwrap().expected_write_seq,
                Some(1),
                "{fault:?}: bound to the stranded text"
            );
            silence(&runner);
            assert_eq!(pass(&engine).await, None);
            assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
            stop(&runner, mock);
        }
    }

    #[tokio::test]
    async fn an_enter_whose_answer_was_lost_counts_as_sent() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::WriteThenHang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        let once = format!("{WAKEUP_NUDGE}\r").into_bytes();
        assert_eq!(nudged(&runner), once);
        silence(&runner);
        for _ in 0..2 {
            assert_eq!(pass(&engine).await, None);
        }
        assert_eq!(nudged(&runner), once, "no repeat for the same batch");
        let st = engine.idle_wakeup.panes.lock().unwrap()["pane-a"].clone();
        assert!(st.last_nudge.is_some() && st.unsubmitted_nudge.is_none());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_keystroke_between_nudge_and_enter_aborts_enter_and_allows_a_retry() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        // The human starts typing right after the nudge text lands.
        *runner.human_after_write.lock().unwrap() = Some(HumanInputStatus {
            human_idle_ms: 0,
            input_idle_ms: 0,
            draft_dirty: true,
            write_seq: 0,
            last_write_token: None,
        });
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), WAKEUP_NUDGE.as_bytes(), "Enter withheld");
        assert_eq!(runner.write_guards.lock().unwrap().len(), 2);
        // Their draft (plus the stranded nudge text) blocks any further write.
        assert_eq!(pass(&engine).await, None);
        assert_eq!(runner.write_guards.lock().unwrap().len(), 2);
        // Once they submit or clear it and fall silent, the same batch is nudged again.
        *runner.human_input.lock().unwrap() = quiet(10 * 60_000);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(
            nudged(&runner),
            format!("{WAKEUP_NUDGE}{WAKEUP_NUDGE}\r").into_bytes()
        );
        assert_eq!(pass(&engine).await, None);
        assert_eq!(
            runner.write_guards.lock().unwrap().len(),
            4,
            "then single flight"
        );
        runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.abort();
    }

    #[tokio::test]
    async fn a_failed_nudge_write_is_retried_instead_of_locking_the_batch() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .fail_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert!(nudged(&runner).is_empty());
        runner
            .fail_writes
            .store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.abort();
    }

    #[tokio::test]
    async fn a_hung_runner_write_times_out_instead_of_stalling_the_scheduler() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .hang_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let started = std::time::Instant::now();
        // A literal bound: the deadline must stay about 5 s, not merely finite.
        let pass = tokio::time::timeout(Duration::from_secs(8), pass(&engine))
            .await
            .expect("the pass finishes within the write deadline");
        assert_eq!(pass, Some(WAKEUP_RETRY));
        assert!(started.elapsed() >= WAKEUP_WRITE_TIMEOUT);
        runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.abort();
    }

    #[tokio::test]
    async fn a_started_turn_never_renudges_the_still_pending_batch() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        assert_eq!(pass(&engine).await, None);
        let once = nudged(&runner);
        assert_eq!(once, format!("{WAKEUP_NUDGE}\r").into_bytes());
        engine.idle_wakeup.on_turn_started("pane-a");
        engine.idle_wakeup.on_turn_completed("pane-a");
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), once);
        runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.abort();
    }

    #[tokio::test]
    async fn session_end_forgets_readiness_even_after_its_final_completed_turn() {
        use crate::dispatch::tests::setup_engine_with_mock_pane;
        let (_dir, engine, _runner, _mock) = setup_engine_with_mock_pane(
            "pane-s",
            tmate_domain::RuntimeKind::CopilotCli,
            Some("copilot"),
        )
        .await;
        engine.spawn_idle_wakeup();
        engine.agent_control.notify_turn_completed("pane-s");
        for _ in 0..200 {
            if engine.idle_wakeup.is_ready("pane-s", None) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(engine.idle_wakeup.is_ready("pane-s", None));
        engine.agent_control.notify_session_ended("pane-s");
        for _ in 0..200 {
            if !engine.idle_wakeup.is_ready("pane-s", None) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !engine.idle_wakeup.is_ready("pane-s", None),
            "a new session must not inherit readiness"
        );
    }

    #[tokio::test]
    async fn releasing_a_report_reservation_wakes_the_scheduler() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        let lease = engine
            .reserve_team_reports("pane-a", "test")
            .expect("reserved");
        // Drain any permit left by setup.
        let _ = tokio::time::timeout(
            Duration::from_millis(10),
            engine.idle_wakeup.notify.notified(),
        )
        .await;
        drop(lease);
        tokio::time::timeout(
            Duration::from_millis(200),
            engine.idle_wakeup.notify.notified(),
        )
        .await
        .expect("release wakes idle wakeup");
        runner.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        mock.abort();
    }

    /// P1-1: a nudge text write that broke midway left a prefix in the input line; the daemon
    /// neither retypes the text nor submits the prefix with an Enter.
    #[tokio::test]
    async fn a_short_nudge_write_is_never_retyped_or_submitted() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(0, MockWriteFault::PartialThenFail);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        let prefix = nudged(&runner);
        assert!(!prefix.is_empty() && WAKEUP_NUDGE.as_bytes().starts_with(&prefix));
        silence(&runner);
        for _ in 0..3 {
            assert_eq!(pass(&engine).await, None);
        }
        assert_eq!(nudged(&runner), prefix, "no retyped text, no Enter");
        assert_eq!(runner.write_guards.lock().unwrap().len(), 1);
        stop(&runner, mock);
    }

    /// P1-2: the nudge text's answer was lost and it never landed; another internal write
    /// then produced the very `write_seq` the nudge text would have. That draft is not ours,
    /// so no Enter is ever sent for it.
    #[tokio::test]
    async fn a_lost_text_answer_never_claims_another_writers_draft() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(0, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert!(nudged(&runner).is_empty());
        // Another Teammate writer types its own (unsubmitted) text: `write_seq` 0 -> 1.
        {
            let mut h = runner.human_input.lock().unwrap();
            let h = h.as_mut().unwrap();
            h.write_seq = 1;
            h.draft_dirty = true;
            h.last_write_token = None;
        }
        silence(&runner);
        for _ in 0..2 {
            assert_eq!(pass(&engine).await, None);
        }
        assert!(nudged(&runner).is_empty(), "no Enter for a foreign draft");
        assert_eq!(runner.write_guards.lock().unwrap().len(), 1);
        stop(&runner, mock);
    }

    /// P2-1: an Enter that timed out without landing does not lock the batch for good: once
    /// the human clears the stranded text and the pane is silent past the cooldown, the same
    /// batch is nudged again.
    #[tokio::test]
    async fn an_unlanded_enter_timeout_lets_the_batch_retry_after_the_line_is_cleared() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert_eq!(nudged(&runner), WAKEUP_NUDGE.as_bytes());
        // The human clears the line (Ctrl-U): `write_seq` 1 -> 2, no draft.
        {
            let mut h = runner.human_input.lock().unwrap();
            let h = h.as_mut().unwrap();
            h.write_seq = 2;
            h.draft_dirty = false;
            h.last_write_token = None;
        }
        silence(&runner);
        // Still inside the cooldown of the attempt: a timer, not a permanent lock.
        let Some(wait) = pass(&engine).await else {
            panic!("the batch must stay retryable");
        };
        assert!(wait <= NUDGE_COOLDOWN);
        engine
            .idle_wakeup
            .panes
            .lock()
            .unwrap()
            .get_mut("pane-a")
            .unwrap()
            .last_nudge = None; // the cooldown has elapsed
        assert_eq!(pass(&engine).await, None);
        assert_eq!(
            nudged(&runner),
            format!("{WAKEUP_NUDGE}{WAKEUP_NUDGE}\r").into_bytes()
        );
        stop(&runner, mock);
    }

    /// P2-2: a report + context batch keeps its signature while the report is leased, so a
    /// lease taken and dropped never re-nudges the same batch after the cooldown.
    #[tokio::test]
    async fn a_mixed_batch_keeps_its_signature_while_a_report_is_leased() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        engine.agent_control.enqueue_context(
            "pane-a",
            "ctx".into(),
            Some("dispatch:dispatch-ctx-1".into()),
        );
        assert_eq!(pass(&engine).await, None);
        let once = nudged(&runner);
        assert_eq!(once, format!("{WAKEUP_NUDGE}\r").into_bytes());
        let expire_cooldown = || {
            engine
                .idle_wakeup
                .panes
                .lock()
                .unwrap()
                .get_mut("pane-a")
                .unwrap()
                .last_nudge = None;
        };
        let lease = engine
            .reserve_team_reports("pane-a", "test")
            .expect("lease");
        expire_cooldown();
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        drop(lease);
        expire_cooldown();
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), once, "same batch, no second nudge");
        stop(&runner, mock);
    }

    /// P1-1: the runner answered an error after the Enter fully reached the PTY. The outcome is
    /// unknown to the daemon, never "not written": the write token proves the submit, so the
    /// batch is not nudged again even after the cooldown.
    #[tokio::test]
    async fn an_enter_that_landed_before_a_runner_error_is_never_repeated() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::PartialThenFail);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        let once = format!("{WAKEUP_NUDGE}\r").into_bytes();
        assert_eq!(nudged(&runner), once);
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        engine
            .idle_wakeup
            .panes
            .lock()
            .unwrap()
            .get_mut("pane-a")
            .unwrap()
            .last_nudge = None; // the cooldown has elapsed
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), once, "no second nudge for the same batch");
        stop(&runner, mock);
    }

    /// A batch leased in full to an in-progress hand-off is already on its way: no nudge.
    #[tokio::test]
    async fn a_fully_leased_batch_is_not_nudged() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        let lease = engine
            .reserve_team_reports("pane-a", "test")
            .expect("lease");
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty());
        drop(lease);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    fn expire_cooldown(engine: &TmatedEngine) {
        if let Some(st) = engine.idle_wakeup.panes.lock().unwrap().get_mut("pane-a") {
            st.last_nudge = None;
        }
    }

    /// The pane's backoff deadline has passed.
    fn expire_backoff(engine: &TmatedEngine) {
        if let Some(st) = engine.idle_wakeup.panes.lock().unwrap().get_mut("pane-a") {
            st.next_retry_at = st.next_retry_at.map(|_| Instant::now());
        }
    }

    /// A write without a token (human or Teammate dispatch) through the runner protocol.
    async fn untokened_write(engine: &TmatedEngine, data: &[u8]) {
        let endpoint = engine
            .store
            .get_pane("pane-a")
            .unwrap()
            .unwrap()
            .runner_socket
            .unwrap();
        let resp = send_runner_request(
            &endpoint,
            &RunnerRequest::WriteInput {
                data: data.to_vec(),
                internal: true,
                guard: None,
                write_token: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(resp, RunnerResponse::Ok), "{resp:?}");
    }

    /// Round-3 P2-1 (a): the Enter landed and the agent started its turn before the Enter's
    /// answer timed out; a later untokened write must not hide the Enter's token, or the
    /// same batch would be nudged again after the cooldown.
    #[tokio::test]
    async fn a_landed_enter_whose_turn_began_before_its_timeout_is_never_repeated() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::WriteThenHang);
        let turn = {
            let engine = engine.clone();
            let runner = runner.clone();
            tokio::spawn(async move {
                while runner.writes.lock().unwrap().len() < 2 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                // The turn starts while the Enter's answer is still outstanding.
                engine.idle_wakeup.on_turn_started("pane-a");
            })
        };
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        turn.await.unwrap();
        let once = format!("{WAKEUP_NUDGE}\r").into_bytes();
        assert_eq!(nudged(&runner), once);
        // The agent's turn ends; then an unrelated untokened write, submitted.
        untokened_write(&engine, b"ls\r").await;
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        expire_cooldown(&engine);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(
            nudged(&runner),
            [once, b"ls\r".to_vec()].concat(),
            "the landed Enter settles the batch"
        );
        stop(&runner, mock);
    }

    /// Round-3 P2-1 (b): the Enter never landed and an unrelated turn started. That turn
    /// proves nothing about the Enter, so the batch is never locked out: the stranded nudge
    /// text is completed once the pane is quiet.
    #[tokio::test]
    async fn an_unlanded_enter_is_not_settled_by_an_unrelated_turn() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert_eq!(nudged(&runner), WAKEUP_NUDGE.as_bytes());
        engine.idle_wakeup.on_turn_started("pane-a");
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        let once = format!("{WAKEUP_NUDGE}\r").into_bytes();
        assert_eq!(nudged(&runner), once, "the stranded text gets its Enter");
        silence(&runner);
        expire_cooldown(&engine);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), once, "and the batch is then settled");
        stop(&runner, mock);
    }

    /// Round-3 P2-2: the runner query that should settle an unknown outcome fails once; the
    /// pass keeps a backoff timer instead of waiting for an event that may never come.
    #[tokio::test]
    async fn a_failed_settling_query_is_retried_on_a_backoff_timer() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        silence(&runner);
        *runner.fail_get_info.lock().unwrap() = 1;
        assert_eq!(pass(&engine).await, Some(INFO_RETRY_BASE));
        expire_backoff(&engine);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    /// The backoff doubles, is capped, and gives up after a bounded number of tries; a
    /// failed write that needs a retry (not only an unknown outcome) is covered too.
    #[tokio::test]
    async fn the_settling_query_backoff_is_bounded() {
        use std::sync::atomic::Ordering;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner.fail_writes.store(true, Ordering::SeqCst);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        runner.fail_writes.store(false, Ordering::SeqCst);
        *runner.fail_get_info.lock().unwrap() = usize::MAX;
        let mut delays = Vec::new();
        while let Some(d) = pass(&engine).await {
            delays.push(d.as_secs());
            assert!(delays.len() <= INFO_RETRY_ATTEMPTS as usize);
            expire_backoff(&engine);
        }
        assert_eq!(delays, [5, 10, 20, 40, 60, 60, 60, 60]);
        *runner.fail_get_info.lock().unwrap() = 0;
        silence(&runner);
        expire_backoff(&engine);
        // A later event's pass still converges; a success resets the budget.
        assert_eq!(pass(&engine).await, None);
        let st = engine.idle_wakeup.panes.lock().unwrap()["pane-a"].clone();
        assert_eq!((st.retry_owed, st.info_failures), (false, 0));
        stop(&runner, mock);
    }

    /// The nudge text landed but its answer was lost: the runner's token and counter prove
    /// it, so the next quiet pass completes it with its Enter alone.
    #[tokio::test]
    async fn a_landed_nudge_text_whose_answer_was_lost_is_completed() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(0, MockWriteFault::WriteThenHang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert_eq!(nudged(&runner), WAKEUP_NUDGE.as_bytes());
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    /// Untokened writes keep the nudge text's token as the runner's latest, so only the
    /// counter tells that someone appended to the stranded text: no Enter for mixed input,
    /// in the pass loop or in `decide` alone.
    #[tokio::test]
    async fn an_untokened_write_after_a_stranded_nudge_text_blocks_its_enter() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        let st = engine.idle_wakeup.panes.lock().unwrap()["pane-a"].clone();
        untokened_write(&engine, b" payload").await;
        let human = *runner.human_input.lock().unwrap();
        let pane = idle_agent();
        let mut i = inputs(
            &pane,
            human.map(|h| HumanInputStatus {
                human_idle_ms: 10 * 60_000,
                input_idle_ms: 10 * 60_000,
                ..h
            }),
        );
        i.signature = "other";
        assert_eq!(decide(&i, &st, Instant::now()), WakeDecision::Wait);
        silence(&runner);
        for _ in 0..2 {
            assert_eq!(pass(&engine).await, None);
        }
        assert_eq!(
            nudged(&runner),
            format!("{WAKEUP_NUDGE} payload").into_bytes(),
            "no Enter submits the mixed line"
        );
        stop(&runner, mock);
    }

    /// A nudge that never reached the runner owes a retry even with no unknown outcome to
    /// settle; when the runner stays unreachable the query is retried on the backoff timer.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unreachable_runner_keeps_the_owed_retry_on_a_timer() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        let endpoint = engine
            .store
            .get_pane("pane-a")
            .unwrap()
            .unwrap()
            .runner_socket
            .unwrap();
        // The runner goes away right after answering the query: the write cannot connect.
        *runner.on_get_info.lock().unwrap() = Some(Box::new(move || {
            std::fs::remove_file(&endpoint).unwrap();
        }));
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        assert!(nudged(&runner).is_empty());
        assert_eq!(pass(&engine).await, Some(INFO_RETRY_BASE));
        stop(&runner, mock);
    }

    /// Round-4 P2-a: while pane-a backs off, passes woken by other panes' events (keystrokes
    /// there, report updates) neither query pane-a early nor spend its retry budget; the
    /// remaining wait stays on the timer and the query runs once the deadline passes.
    #[tokio::test]
    async fn other_panes_events_never_advance_a_panes_query_backoff() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        silence(&runner);
        *runner.fail_get_info.lock().unwrap() = 1;
        assert_eq!(pass(&engine).await, Some(INFO_RETRY_BASE));
        for _ in 0..5 {
            engine.note_human_input("pane-b");
            let Some(wait) = pass(&engine).await else {
                panic!("the backoff deadline must stay on the timer");
            };
            assert!(wait > Duration::ZERO && wait <= INFO_RETRY_BASE, "{wait:?}");
        }
        let st = engine.idle_wakeup.panes.lock().unwrap()["pane-a"].clone();
        assert_eq!(st.info_failures, 1, "no retry budget spent early");
        assert_eq!(nudged(&runner), WAKEUP_NUDGE.as_bytes());
        expire_backoff(&engine);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    /// Round-5 P2: pane A's backoff deadline is merged as an absolute instant, so a slow
    /// runner query of pane B later in the same pass never postpones it.
    #[tokio::test]
    async fn a_slow_pane_never_postpones_another_panes_deadline() {
        use tmate_domain::{TeamMessageAuthor, TeamReportDelivery};
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        let mut b = engine.store.get_pane("pane-a").unwrap().unwrap();
        b.id = "pane-b".into();
        b.pane_num = 2;
        engine.store.upsert_pane(&b).unwrap();
        engine
            .store
            .merge_team_report(
                &TeamReportDelivery {
                    message_id: "tmsg-b".into(),
                    team_id: "team-x".into(),
                    recipient_pane_id: "pane-b".into(),
                    recipient_server_id: engine.node_id.clone(),
                    author: TeamMessageAuthor::User,
                    body: "done".into(),
                    created_at_ms: 1,
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        engine.idle_wakeup.on_turn_completed("pane-b");
        // Pane A (scanned first) sits in a query backoff; pane B's query takes 1.25 s.
        let a_deadline = Instant::now() + INFO_RETRY_BASE;
        engine
            .idle_wakeup
            .panes
            .lock()
            .unwrap()
            .entry("pane-a".into())
            .or_default()
            .next_retry_at = Some(a_deadline);
        *runner.on_get_info.lock().unwrap() = Some(Box::new(|| {
            std::thread::sleep(Duration::from_millis(1250));
        }));
        // B's nudge write fails, leaving B a later retry deadline in the same pass.
        runner
            .fail_writes
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let started = Instant::now();
        let next = engine.run_idle_wakeup_pass().await;
        assert!(started.elapsed() >= Duration::from_millis(1250));
        assert!(nudged(&runner).is_empty());
        assert_eq!(
            next,
            Some(a_deadline),
            "A's deadline must not drift by B's query"
        );
        stop(&runner, mock);
    }

    /// Round-4 P2-b: a successful query confirms the Enter never landed but the pane must sit
    /// out the cooldown; the retry stays owed, so a transient query failure at the cooldown's
    /// end still keeps a backoff timer and the batch is submitted once the runner answers.
    #[tokio::test]
    async fn an_owed_retry_outlives_a_cooldown_wait_and_a_failed_query() {
        use crate::dispatch::tests::MockWriteFault;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner
            .write_faults
            .lock()
            .unwrap()
            .insert(1, MockWriteFault::Hang);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        // The human clears the stranded text: the Enter provably never landed.
        {
            let mut h = runner.human_input.lock().unwrap();
            let h = h.as_mut().unwrap();
            h.write_seq = 2;
            h.draft_dirty = false;
            h.last_write_token = None;
        }
        silence(&runner);
        let Some(wait) = pass(&engine).await else {
            panic!("cooldown re-check expected");
        };
        assert!(wait <= NUDGE_COOLDOWN);
        expire_cooldown(&engine);
        *runner.fail_get_info.lock().unwrap() = 1;
        assert_eq!(
            pass(&engine).await,
            Some(INFO_RETRY_BASE),
            "the owed retry keeps a timer across the failed query"
        );
        expire_backoff(&engine);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(
            nudged(&runner),
            format!("{WAKEUP_NUDGE}{WAKEUP_NUDGE}\r").into_bytes()
        );
        stop(&runner, mock);
    }

    /// A pass that decides to wait for an event (here: the human's half-typed draft) owes no
    /// timed retry any more, so a failed query afterwards sets no timer.
    #[tokio::test]
    async fn a_wait_decision_drops_the_owed_retry() {
        use std::sync::atomic::Ordering;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner.fail_writes.store(true, Ordering::SeqCst);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        runner.fail_writes.store(false, Ordering::SeqCst);
        runner
            .human_input
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .draft_dirty = true;
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        *runner.fail_get_info.lock().unwrap() = 1;
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty());
        stop(&runner, mock);
    }

    /// A pane whose batch left the wakeable set (leased in full) drops its backoff: when the
    /// batch returns it is evaluated at once, not after a stale deadline.
    #[tokio::test]
    async fn a_batch_that_stops_being_wakeable_drops_its_backoff() {
        use std::sync::atomic::Ordering;
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        runner.fail_writes.store(true, Ordering::SeqCst);
        assert_eq!(pass(&engine).await, Some(WAKEUP_RETRY));
        runner.fail_writes.store(false, Ordering::SeqCst);
        *runner.fail_get_info.lock().unwrap() = 1;
        assert_eq!(pass(&engine).await, Some(INFO_RETRY_BASE));
        let lease = engine
            .reserve_team_reports("pane-a", "test")
            .expect("lease");
        assert_eq!(pass(&engine).await, None);
        drop(lease);
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    // ---- Phase 2: wakeup capability tiers ----

    #[test]
    fn capability_tiers_prefer_native_then_guarded_pty_then_hook_queue() {
        use WakeupCapability::*;
        let agent = idle_agent();
        let mut shell = idle_agent();
        shell.detected_agent = None;
        let mut blank = idle_agent();
        blank.detected_agent = Some("  ".into());
        let h = quiet(0).unwrap();
        let cases = [
            ("native agent", true, &agent, Some(&h), NativeNonPty),
            (
                "native on an older runner",
                true,
                &agent,
                None,
                NativeNonPty,
            ),
            ("native in a shell", true, &shell, None, NativeNonPty),
            ("tracked agent", false, &agent, Some(&h), IdlePtyWakeup),
            ("older runner", false, &agent, None, HookQueueOnly),
            ("plain shell", false, &shell, Some(&h), HookQueueOnly),
            ("blank agent", false, &blank, Some(&h), HookQueueOnly),
        ];
        for (label, native, pane, human, want) in cases {
            assert_eq!(wakeup_capability(native, pane, human), want, "{label}");
        }
        // A pane the guarded nudge would wake is handed to its native receiver instead, even
        // with a draft, recent typing or no readiness proof (nothing is typed).
        let st = PaneWakeState::default();
        let now = Instant::now();
        let mut i = inputs(&agent, quiet(10 * 60_000));
        assert_eq!(decide(&i, &st, now), WakeDecision::Nudge);
        i.native_channel = true;
        assert_eq!(decide(&i, &st, now), WakeDecision::Native);
        i.human = Some(HumanInputStatus {
            draft_dirty: true,
            ..quiet(0).unwrap()
        });
        i.agent_ready = false;
        assert_eq!(decide(&i, &st, now), WakeDecision::Native);
        // Hook queue only: never a write, whatever the silence.
        let i = inputs(&shell, quiet(10 * 60_000));
        assert_eq!(decide(&i, &st, now), WakeDecision::Wait);
    }

    #[test]
    fn a_pane_stays_native_until_its_last_receiver_is_withdrawn() {
        let rt = std::sync::Arc::new(IdleWakeupRuntime::default());
        let woken = |rt: &IdleWakeupRuntime| {
            let n = rt.notify.notified();
            tokio::pin!(n);
            n.as_mut().enable()
        };
        let a = rt.try_register_native_channel("pane-a").unwrap();
        let b = rt.try_register_native_channel("pane-a").unwrap();
        let other = rt.try_register_native_channel("pane-b").unwrap();
        assert!(rt.has_native_channel("pane-a"));
        drop(a);
        assert!(
            rt.has_native_channel("pane-a"),
            "another receiver is still live"
        );
        assert!(!woken(&rt), "nothing to re-evaluate yet");
        drop(b);
        assert!(!rt.has_native_channel("pane-a"));
        assert!(
            woken(&rt),
            "withdrawing the last receiver re-evaluates the pane"
        );
        assert!(rt.has_native_channel("pane-b"));
        drop(other);
        assert!(!rt.has_native_channel("pane-b"));
    }

    /// A pending report recorded without announcing it (e.g. a replicated one before its
    /// event reached the waiters).
    fn silent_report(engine: &TmatedEngine, id: &str) {
        use tmate_domain::{TeamMessageAuthor, TeamReportDelivery};
        engine
            .store
            .merge_team_report(
                &TeamReportDelivery {
                    message_id: id.into(),
                    team_id: "team-x".into(),
                    recipient_pane_id: "pane-a".into(),
                    recipient_server_id: engine.node_id.clone(),
                    author: TeamMessageAuthor::User,
                    body: "done".into(),
                    created_at_ms: 1,
                    ..Default::default()
                },
                false,
            )
            .unwrap();
    }

    type Take =
        tokio::task::JoinHandle<(ClientResponse, Option<crate::team_reports::TeamReportLease>)>;

    /// Start a `TakeTeamReports` wait on pane-a and return once it is registered.
    async fn inbox_wait(engine: &std::sync::Arc<TmatedEngine>) -> Take {
        let e = engine.clone();
        let take = tokio::spawn(async move {
            e.take_team_reports_leased("pane-a".into(), Some(30_000), None)
                .await
        });
        for _ in 0..200 {
            if engine.idle_wakeup.has_native_channel("pane-a") {
                return take;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("inbox wait never registered");
    }

    fn taken(resp: &ClientResponse) -> Vec<String> {
        let ClientResponse::TeamReports(r) = resp else {
            panic!("unexpected {resp:?}");
        };
        r.iter().map(|d| d.message_id.clone()).collect()
    }

    /// Consume a pending scheduler wake permit; `true` if there was one.
    async fn take_wake(engine: &TmatedEngine) -> bool {
        tokio::time::timeout(
            Duration::from_millis(50),
            engine.idle_wakeup.notify.notified(),
        )
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn a_live_inbox_wait_gets_the_reports_without_any_pty_write() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        // The first report goes to an earlier take; the agent then waits for more.
        assert_eq!(engine.take_team_reports("pane-a", "inbox").len(), 1);
        let take = inbox_wait(&engine).await;
        silent_report(&engine, "tmsg-2");
        assert!(!take.is_finished());
        let info_before = runner
            .get_info_calls
            .load(std::sync::atomic::Ordering::SeqCst);
        // Silent, idle, ready: Phase 1 would type. Native: hand over by event, no runner IPC.
        assert_eq!(pass(&engine).await, None);
        let (resp, lease) = tokio::time::timeout(Duration::from_secs(2), take)
            .await
            .expect("the pass hands the report to the waiter")
            .unwrap();
        assert_eq!(taken(&resp), ["tmsg-2"]);
        assert!(nudged(&runner).is_empty(), "never a PTY write");
        assert_eq!(
            runner
                .get_info_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            info_before,
            "a native pane needs no runner query"
        );
        lease.unwrap().confirm();
        assert!(!engine.idle_wakeup.has_native_channel("pane-a"));
        // Delivered once: nothing left for a PTY nudge either.
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_withdrawn_inbox_wait_falls_back_to_the_guarded_pty_nudge() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        assert_eq!(engine.take_team_reports("pane-a", "inbox").len(), 1);
        let take = inbox_wait(&engine).await;
        silent_report(&engine, "tmsg-2");
        // The caller gives up (Ctrl+C, MCP cancel, disconnect) before the report reached it.
        take.abort();
        let _ = take.await;
        assert!(!engine.idle_wakeup.has_native_channel("pane-a"));
        assert!(take_wake(&engine).await, "withdrawal re-evaluates the pane");
        // Still pending and no native receiver: Phase 1 with all its guards.
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_take_whose_hand_off_is_unsettled_stays_the_native_channel() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        // The wait took tmsg-1; its response is still being written when tmsg-2 arrives.
        let (resp, lease) = engine
            .take_team_reports_leased("pane-a".into(), Some(30_000), None)
            .await;
        assert_eq!(taken(&resp), ["tmsg-1"]);
        let lease = lease.unwrap();
        silent_report(&engine, "tmsg-2");
        assert!(engine.idle_wakeup.has_native_channel("pane-a"));
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty(), "no nudge mid hand-off");
        while take_wake(&engine).await {}
        lease.confirm();
        assert!(!engine.idle_wakeup.has_native_channel("pane-a"));
        assert!(take_wake(&engine).await);
        // The take ended with tmsg-2 still pending: the guarded nudge picks it up once.
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn an_inbox_lease_merged_into_one_mcp_response_keeps_the_native_channel() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        // One MCP request: a hand-off parked first (no receiver of its own), then the inbox.
        let mut parked = engine
            .reserve_team_reports("pane-a", "hook_context")
            .unwrap();
        silent_report(&engine, "tmsg-2");
        let (resp, inbox) = engine
            .take_team_reports_leased("pane-a".into(), Some(30_000), None)
            .await;
        assert_eq!(taken(&resp), ["tmsg-2"]);
        parked.absorb(inbox.unwrap());
        assert!(engine.idle_wakeup.has_native_channel("pane-a"));
        silent_report(&engine, "tmsg-3");
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty());
        parked.confirm();
        assert!(!engine.idle_wakeup.has_native_channel("pane-a"));
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn a_receiver_registering_during_the_runner_query_is_never_typed_over() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        let held = std::sync::Arc::new(Mutex::new(None));
        let (rt, slot) = (engine.idle_wakeup.clone(), held.clone());
        *runner.on_get_info.lock().unwrap() = Some(Box::new(move || {
            *slot.lock().unwrap() = Some(rt.try_register_native_channel("pane-a").unwrap());
        }));
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty());
        assert!(runner.write_guards.lock().unwrap().is_empty());
        // Withdrawn with the report still pending: now the nudge may go.
        held.lock().unwrap().take();
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    /// A real `TakeTeamReports` arriving right after the nudge text landed (in the gap before
    /// its Enter) takes the reports: while its wait / lease is live the PTY never gets the
    /// Enter, and the stranded text is completed only once it is withdrawn, quiet and clean.
    #[tokio::test]
    async fn a_take_between_the_nudge_text_and_its_enter_withholds_the_enter() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        let (take_tx, take_rx) = tokio::sync::oneshot::channel();
        let e = engine.clone();
        let in_flight_registered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let probe = in_flight_registered.clone();
        *runner.on_write.lock().unwrap() = Some(Box::new(move || {
            // The text is written but not yet answered: a receiver cannot slip in now.
            probe.store(
                e.idle_wakeup
                    .try_register_native_channel("pane-a")
                    .is_some(),
                std::sync::atomic::Ordering::SeqCst,
            );
            let _ = take_tx.send(tokio::spawn(async move {
                e.take_team_reports_leased("pane-a".into(), Some(30_000), None)
                    .await
            }));
        }));
        assert_eq!(pass(&engine).await, None);
        let text = WAKEUP_NUDGE.as_bytes().to_vec();
        assert_eq!(nudged(&runner), text, "the Enter is withheld");
        assert!(
            !in_flight_registered.load(std::sync::atomic::Ordering::SeqCst),
            "a receiver registered while the text write was in flight"
        );
        let (resp, lease) = take_rx.await.unwrap().await.unwrap();
        assert_eq!(taken(&resp), ["tmsg-1"]);
        let lease = lease.expect("a live lease");
        assert!(engine.idle_wakeup.has_native_channel("pane-a"));
        // Even past the silence window, nothing is written while the lease is live.
        silence(&runner);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), text);
        // The hand-off failed: the report is pending again and the stranded text gets
        // exactly its Enter, guarded by the text's write counter.
        drop(lease);
        assert!(!engine.idle_wakeup.has_native_channel("pane-a"));
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        let guards = runner.write_guards.lock().unwrap().clone();
        assert_eq!(guards.len(), 2);
        assert_eq!(
            guards[1].unwrap().expected_write_seq,
            Some(guards[0].unwrap().expected_write_seq.unwrap() + 1)
        );
        stop(&runner, mock);
    }

    /// A receiver registering while a nudge write is in flight only counts once that write
    /// was answered, so the write never lands on a live receiver.
    #[tokio::test]
    async fn a_receiver_registering_during_a_nudge_write_waits_for_it() {
        let rt = std::sync::Arc::new(IdleWakeupRuntime::default());
        let write = rt.pty_write_gate.lock().await;
        let r = rt.clone();
        let register = tokio::spawn(async move { r.register_native_channel("pane-a").await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(!rt.has_native_channel("pane-a"), "registered mid-write");
        assert!(rt.try_register_native_channel("pane-a").is_none());
        drop(write);
        let guard = register.await.unwrap();
        assert!(rt.has_native_channel("pane-a"));
        drop(guard);
        assert!(!rt.has_native_channel("pane-a"));
    }

    fn take_frame(id: &str, wait_ms: u64) -> tmate_protocol::ClientEnvelope {
        tmate_protocol::ClientEnvelope {
            protocol_version: tmate_protocol::PROTOCOL_VERSION,
            request_id: id.into(),
            idempotency_key: None,
            request: tmate_protocol::ClientRequest::TakeTeamReports {
                pane_id: "pane-a".into(),
                wait_ms: Some(wait_ms),
            },
        }
    }

    /// `tmate team inbox --wait` over local IPC: a frame the client pipelines during the wait
    /// is served after it, and a client that disconnects mid-wait withdraws its native
    /// channel at once, so the next pass nudges instead of waiting out the take.
    #[tokio::test]
    async fn an_ipc_wait_keeps_pipelined_frames_and_a_disconnect_withdraws_it_at_once() {
        use tmate_protocol::{read_frame, write_frame};
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        engine.take_team_reports("pane-a", "inbox");

        let (mut client, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(crate::serve_client_stream(engine.clone(), server_io));
        write_frame(&mut client, &take_frame("wait", 30_000))
            .await
            .unwrap();
        write_frame(&mut client, &take_frame("next", 0))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(engine.idle_wakeup.has_native_channel("pane-a"));
        silent_report(&engine, "tmsg-2");
        assert_eq!(pass(&engine).await, None);
        let first: ClientResponse =
            tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("the wait is served")
                .unwrap();
        assert_eq!(taken(&first), ["tmsg-2"]);
        let second: ClientResponse =
            tokio::time::timeout(Duration::from_secs(2), read_frame(&mut client))
                .await
                .expect("the pipelined frame is served, not swallowed")
                .unwrap();
        assert!(taken(&second).is_empty());

        write_frame(&mut client, &take_frame("gone", 30_000))
            .await
            .unwrap();
        for _ in 0..200 {
            if engine.idle_wakeup.has_native_channel("pane-a") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(engine.idle_wakeup.has_native_channel("pane-a"));
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .expect("the connection task ends on disconnect")
            .unwrap();
        assert!(
            !engine.idle_wakeup.has_native_channel("pane-a"),
            "the dead wait still blocks the nudge"
        );
        silent_report(&engine, "tmsg-3");
        assert_eq!(pass(&engine).await, None);
        assert_eq!(nudged(&runner), format!("{WAKEUP_NUDGE}\r").into_bytes());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn hook_queue_only_panes_are_never_written_but_a_native_receiver_still_gets_them() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        // An older runner (no input tracking): never typed into.
        *runner.human_input.lock().unwrap() = None;
        assert_eq!(pass(&engine).await, None);
        // A plain shell: not even queried.
        let mut pane = engine.store.get_pane("pane-a").unwrap().unwrap();
        pane.detected_agent = None;
        engine.store.upsert_pane(&pane).unwrap();
        let queries = runner
            .get_info_calls
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(pass(&engine).await, None);
        assert_eq!(
            runner
                .get_info_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            queries
        );
        assert!(nudged(&runner).is_empty());
        assert!(runner.write_guards.lock().unwrap().is_empty());
        // `tmate team inbox --wait` in that shell is still a native receiver.
        engine.take_team_reports("pane-a", "inbox");
        let take = inbox_wait(&engine).await;
        silent_report(&engine, "tmsg-2");
        assert_eq!(pass(&engine).await, None);
        let (resp, lease) = tokio::time::timeout(Duration::from_secs(2), take)
            .await
            .expect("handed to the shell's wait")
            .unwrap();
        assert_eq!(taken(&resp), ["tmsg-2"]);
        lease.unwrap().confirm();
        assert!(nudged(&runner).is_empty());
        stop(&runner, mock);
    }

    #[tokio::test]
    async fn concurrent_waiters_and_passes_deliver_each_report_once_and_never_type() {
        let (_dir, engine, runner, mock) = idle_pane_with_pending_report().await;
        engine.take_team_reports("pane-a", "inbox");
        let first = inbox_wait(&engine).await;
        let second = inbox_wait(&engine).await;
        silent_report(&engine, "tmsg-2");
        let (a, b) = tokio::join!(pass(&engine), pass(&engine));
        assert_eq!((a, b), (None, None));
        // Exactly one waiter gets the report; the other keeps waiting and stays a receiver.
        let (resp, lease) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                r = first => r.unwrap(),
                r = second => r.unwrap(),
            }
        })
        .await
        .expect("one waiter served");
        assert_eq!(taken(&resp), ["tmsg-2"]);
        lease.unwrap().confirm();
        assert!(
            engine.idle_wakeup.has_native_channel("pane-a"),
            "the other wait is still live"
        );
        assert_eq!(pass(&engine).await, None);
        assert!(nudged(&runner).is_empty());
        stop(&runner, mock);
    }
}
