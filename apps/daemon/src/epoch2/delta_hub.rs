//! Epoch 2 L1 Delta Push kernel (`docs/design/EPOCH2.md` §9.2).
//!
//! One monotonic revision stream per daemon instance. Each published event is encoded
//! once into a complete L1 frame; history and every subscriber share that `Bytes`.
//!
//! The owner commits a change and publishes its delta inside one [`CommitGuard`], so the
//! publish order of changes equals their commit order.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use bytes::{Bytes, BytesMut};
use tmate_protocol::epoch2::frame::{FrameError, FrameLimits, Layer, LayerLimits};
use tmate_protocol::epoch2::hello::MAX_INSTANCE_ID_LEN;
use tmate_protocol::epoch2::io::encode_protobuf_frame;
use tmate_protocol::epoch2::l1::{Envelope, Kind, Operation, ResyncReason, SubscriptionEvent};
use tokio::sync::Notify;

/// Bounds of the retained history and of each subscriber's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaHubConfig {
    pub history_max_events: usize,
    pub history_max_bytes: usize,
    /// Events a subscriber may fall behind before it is told to Resync.
    pub subscriber_queue: usize,
    /// Frame bytes a subscriber may hold unsent before it is told to Resync. One frame
    /// always fits an empty queue, so a single large delta never forces a Resync.
    pub subscriber_queue_bytes: usize,
}

impl Default for DeltaHubConfig {
    fn default() -> Self {
        Self {
            history_max_events: 1000,
            history_max_bytes: 8 * 1024 * 1024,
            subscriber_queue: 1024,
            subscriber_queue_bytes: 32 * 1024 * 1024,
        }
    }
}

/// One published delta: its revision and the complete encoded L1 frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub revision: u64,
    pub frame: Bytes,
}

/// Why a live subscription ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveEnd {
    /// The subscriber fell behind its count or byte budget.
    Lagged,
    /// A committed change could not be published; the stream restarted under a new
    /// instance id.
    StreamRestarted,
    /// The hub is gone: the daemon is shutting down.
    Closed,
    /// The subscriber cancelled it through a [`LiveCancel`].
    Cancelled,
}

impl LiveEnd {
    /// The `ResyncRequired` reason to send, or `None` when the subscriber asked for the end.
    pub fn resync_reason(self) -> Option<ResyncReason> {
        match self {
            Self::Lagged => Some(ResyncReason::RESYNC_REASON_EVENT_STREAM_LAGGED),
            Self::StreamRestarted | Self::Closed => {
                Some(ResyncReason::RESYNC_REASON_DAEMON_RESTARTED)
            }
            Self::Cancelled => None,
        }
    }
}

#[derive(Default)]
struct QueueState {
    /// Retained deltas after the subscriber's cursor, delivered before `frames`. Not
    /// counted against the live budget: history bounds them.
    replay: VecDeque<Published>,
    frames: VecDeque<Published>,
    bytes: usize,
    end: Option<LiveEnd>,
}

struct LiveShared {
    /// Key in [`HubState::subscribers`].
    id: u64,
    hub: Weak<Mutex<HubState>>,
    queue: Mutex<QueueState>,
    notify: Notify,
}

impl LiveShared {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends the stream and frees everything queued. Never takes the hub lock, so the hub
    /// may call it while holding its own.
    fn end(&self, end: LiveEnd) {
        let mut queue = self.lock();
        queue.replay.clear();
        queue.frames.clear();
        queue.bytes = 0;
        queue.end.get_or_insert(end);
        drop(queue);
        self.notify.notify_one();
    }

    /// Removes this subscriber from the hub's registry. Must not be called with the hub
    /// lock held.
    fn detach(&self) {
        if let Some(hub) = self.hub.upgrade() {
            lock_hub(&hub).subscribers.remove(&self.id);
        }
    }
}

/// Live deltas of one subscriber, bounded by [`DeltaHubConfig::subscriber_queue`] and
/// [`DeltaHubConfig::subscriber_queue_bytes`]. The frames are shared with every other
/// subscriber and the history.
#[derive(Debug)]
pub struct LiveReceiver {
    shared: Arc<LiveShared>,
}

impl std::fmt::Debug for LiveShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveShared").finish_non_exhaustive()
    }
}

impl LiveReceiver {
    /// The next delta (replay first, then live), or why the stream ended. Queued deltas
    /// are delivered before an end caused by the hub closing; lag, a restart or a cancel
    /// drops them. Cancel safe.
    pub async fn recv(&mut self) -> Result<Published, LiveEnd> {
        loop {
            {
                let mut queue = self.shared.lock();
                if let Some(published) = queue.replay.pop_front() {
                    return Ok(published);
                }
                if let Some(published) = queue.frames.pop_front() {
                    queue.bytes -= published.frame.len();
                    return Ok(published);
                }
                if let Some(end) = queue.end {
                    return Err(end);
                }
            }
            self.shared.notify.notified().await;
        }
    }

    /// Live frames and bytes currently queued (replay not included).
    pub fn queued(&self) -> (usize, usize) {
        let queue = self.shared.lock();
        (queue.frames.len(), queue.bytes)
    }

    /// Replay frames not yet received.
    pub fn pending_replay(&self) -> Vec<Published> {
        self.shared.lock().replay.iter().cloned().collect()
    }

    /// A handle that ends this subscription from another task, e.g. the connection reader
    /// while the writer is blocked on the peer.
    pub fn cancel_handle(&self) -> LiveCancel {
        LiveCancel {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for LiveReceiver {
    fn drop(&mut self) {
        self.shared.detach();
    }
}

/// Ends one subscription at once: it leaves the hub's registry and its queue is freed.
/// The receiver then reports [`LiveEnd::Cancelled`].
#[derive(Debug, Clone)]
pub struct LiveCancel {
    shared: Arc<LiveShared>,
}

impl LiveCancel {
    pub fn cancel(&self) {
        self.shared.end(LiveEnd::Cancelled);
        self.shared.detach();
    }
}

/// A subscription: retained deltas after the requested revision, then live deltas, all
/// through [`Self::live`].
#[derive(Debug)]
pub struct Subscription {
    /// Stream the revisions belong to, read with `revision` under the hub lock.
    pub instance_id: String,
    /// Daemon revision when the subscription started; replay ends here.
    pub revision: u64,
    pub live: LiveReceiver,
}

impl Subscription {
    /// Replay frames not yet received.
    pub fn replay(&self) -> Vec<Published> {
        self.live.pending_replay()
    }
}

/// A subscription that cannot be served, with the cursor it was judged against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub reason: ResyncReason,
    pub instance_id: String,
    pub revision: u64,
}

struct HubState {
    /// Identity of the current revision stream; changes when a committed change cannot
    /// be published, so no cursor from before the gap can resume.
    instance_id: String,
    generation: u64,
    revision: u64,
    history: VecDeque<Published>,
    history_bytes: usize,
    next_subscriber: u64,
    /// Live subscribers. A receiver removes itself when dropped or cancelled, so the
    /// registry holds only subscriptions that are still open.
    subscribers: HashMap<u64, Arc<LiveShared>>,
}

fn lock_hub(state: &Mutex<HubState>) -> MutexGuard<'_, HubState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Revision stream of one daemon instance.
pub struct DeltaHub {
    base_instance_id: String,
    config: DeltaHubConfig,
    state: Arc<Mutex<HubState>>,
}

/// Limits used to encode shared event frames: the §2 ceilings. A connection that
/// negotiated smaller limits checks each frame before writing it.
pub fn event_frame_limits() -> FrameLimits {
    FrameLimits::none().with(Layer::L1, LayerLimits::CEILING)
}

/// Exclusive right to commit one owner change and publish its delta. While it is held no
/// other change can be published, so deltas leave in commit order.
pub struct CommitGuard<'a> {
    hub: &'a DeltaHub,
    state: MutexGuard<'a, HubState>,
}

impl CommitGuard<'_> {
    /// Assigns the next revision to `event`, encodes it once and hands the same bytes to
    /// history and every subscriber. A delta that cannot be encoded takes no revision;
    /// the change it describes is committed, so the stream restarts under a new instance
    /// id and every live subscriber is told to Resync.
    pub fn publish(mut self, event: &SubscriptionEvent) -> Result<u64, FrameError> {
        let revision = self.state.revision + 1;
        let header = Envelope {
            kind: Kind::KIND_EVENT.into(),
            operation: Operation::OPERATION_SUBSCRIBE.into(),
            revision: Some(revision),
            instance_id: Some(self.state.instance_id.clone()),
            ..Default::default()
        };
        let mut frame = BytesMut::new();
        if let Err(e) =
            encode_protobuf_frame(Layer::L1, &header, event, &event_frame_limits(), &mut frame)
        {
            self.hub.restart_stream(&mut self.state);
            return Err(e);
        }
        let published = Published {
            revision,
            frame: frame.freeze(),
        };
        let state = &mut *self.state;
        state.revision = revision;
        state.history_bytes += published.frame.len();
        state.history.push_back(published.clone());
        while state.history.len() > self.hub.config.history_max_events
            || state.history_bytes > self.hub.config.history_max_bytes
        {
            let Some(evicted) = state.history.pop_front() else {
                break;
            };
            state.history_bytes -= evicted.frame.len();
        }
        let config = &self.hub.config;
        state.subscribers.retain(|_, shared| {
            let mut queue = shared.lock();
            if queue.end.is_some() {
                return false;
            }
            let len = published.frame.len();
            let over = queue.frames.len() >= config.subscriber_queue.max(1)
                || (!queue.frames.is_empty()
                    && queue.bytes.saturating_add(len) > config.subscriber_queue_bytes);
            if over {
                drop(queue);
                shared.end(LiveEnd::Lagged);
                return false;
            }
            queue.frames.push_back(published.clone());
            queue.bytes += len;
            drop(queue);
            shared.notify.notify_one();
            true
        });
        Ok(revision)
    }
}

impl DeltaHub {
    /// `instance_id` must be at most [`MAX_INSTANCE_ID_LEN`] bytes minus room for the
    /// generation suffix, so every standard reply fits the business-layer floor.
    pub fn new(instance_id: impl Into<String>, config: DeltaHubConfig) -> Self {
        let base_instance_id: String = instance_id.into();
        assert!(
            base_instance_id.len() + 21 <= MAX_INSTANCE_ID_LEN,
            "instance id too long"
        );
        Self {
            config,
            state: Arc::new(Mutex::new(HubState {
                instance_id: base_instance_id.clone(),
                generation: 0,
                revision: 0,
                history: VecDeque::new(),
                history_bytes: 0,
                next_subscriber: 0,
                subscribers: HashMap::new(),
            })),
            base_instance_id,
        }
    }

    /// Identity of the current revision stream.
    pub fn instance_id(&self) -> String {
        self.lock().instance_id.clone()
    }

    /// Revision of the last published delta. To label a snapshot with its revision use
    /// [`Self::snapshot_at`] instead.
    pub fn current_revision(&self) -> u64 {
        self.lock().revision
    }

    /// Runs `read` with publishing held off and returns its result with the stream
    /// identity and revision it corresponds to. A snapshot read this way contains exactly
    /// the deltas at or below the revision, even across a stream restart, provided every
    /// change to what `read` reads is published through this hub.
    pub fn snapshot_at<T>(&self, read: impl FnOnce() -> T) -> (T, String, u64) {
        let state = self.lock();
        let value = read();
        (value, state.instance_id.clone(), state.revision)
    }

    /// Open subscriptions in the registry.
    pub fn subscriber_count(&self) -> usize {
        self.lock().subscribers.len()
    }

    /// Starts one owner change. Commit it, then [`CommitGuard::publish`] its delta.
    pub fn begin(&self) -> CommitGuard<'_> {
        CommitGuard {
            hub: self,
            state: self.lock(),
        }
    }

    /// Publishes a delta whose change needs no commit ordering (tests, one-off events).
    pub fn publish(&self, event: &SubscriptionEvent) -> Result<u64, FrameError> {
        self.begin().publish(event)
    }

    /// Starts a subscription. The stream identity, revision, replay and live receiver
    /// are all taken under one lock, so no delta is missed or delivered twice and the
    /// reply can never label the subscription with another stream's identity.
    pub fn subscribe(
        &self,
        since_revision: Option<u64>,
        expected_instance_id: Option<&str>,
    ) -> Result<Subscription, Refused> {
        let mut state = self.lock();
        let refuse = |state: &HubState, reason| Refused {
            reason,
            instance_id: state.instance_id.clone(),
            revision: state.revision,
        };
        if expected_instance_id.is_some_and(|id| id != state.instance_id) {
            return Err(refuse(&state, ResyncReason::RESYNC_REASON_DAEMON_RESTARTED));
        }
        let replay = match since_revision {
            None => VecDeque::new(),
            Some(since) if since > state.revision => {
                return Err(refuse(
                    &state,
                    ResyncReason::RESYNC_REASON_REVISION_AHEAD_OF_DAEMON,
                ));
            }
            Some(since) if since == state.revision => VecDeque::new(),
            Some(since) => {
                let oldest = state.history.front().map(|p| p.revision);
                if oldest.is_none_or(|oldest| oldest > since + 1) {
                    return Err(refuse(
                        &state,
                        ResyncReason::RESYNC_REASON_REVISION_EVICTED_FROM_BUFFER,
                    ));
                }
                state
                    .history
                    .iter()
                    .filter(|p| p.revision > since)
                    .cloned()
                    .collect()
            }
        };
        let id = state.next_subscriber;
        state.next_subscriber += 1;
        let shared = Arc::new(LiveShared {
            id,
            hub: Arc::downgrade(&self.state),
            queue: Mutex::new(QueueState {
                replay,
                ..QueueState::default()
            }),
            notify: Notify::new(),
        });
        state.subscribers.insert(id, Arc::clone(&shared));
        Ok(Subscription {
            instance_id: state.instance_id.clone(),
            revision: state.revision,
            live: LiveReceiver { shared },
        })
    }

    fn restart_stream(&self, state: &mut HubState) {
        state.generation += 1;
        state.instance_id = format!("{}.{}", self.base_instance_id, state.generation);
        state.history.clear();
        state.history_bytes = 0;
        for (_, shared) in state.subscribers.drain() {
            shared.end(LiveEnd::StreamRestarted);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        lock_hub(&self.state)
    }
}

impl Drop for DeltaHub {
    fn drop(&mut self) {
        let mut state = self.lock();
        for (_, shared) in state.subscribers.drain() {
            let mut queue = shared.lock();
            queue.end.get_or_insert(LiveEnd::Closed);
            drop(queue);
            shared.notify.notify_one();
        }
    }
}
