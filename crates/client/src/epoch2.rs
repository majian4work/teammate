//! Epoch 2 L1 client: Hello, core snapshot and Delta Push subscription
//! (`docs/design/EPOCH2.md` §8, §9). Not used by the default Epoch 1 connection yet.
//!
//! Snapshot then tail: [`L1Client::get_core_snapshot`] returns the state with the
//! [`Cursor`] it reflects, [`L1Client::subscribe`] resumes from that cursor and
//! [`L1Client::next_event`] yields deltas whose revisions are exactly contiguous. Anything
//! else ends the subscription with a Resync; the caller then starts over.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use buffa::Message;
use bytes::{Bytes, BytesMut};
use tmate_protocol::epoch2::frame::{Frame, FrameError, FrameLimits, Layer, ReadFrameError};
use tmate_protocol::epoch2::hello::{
    HELLO_DEADLINE, HelloError, HelloPath, IpcHello, IpcHelloAck, Offer, Session, decode_hello,
    encode_hello, verify_session,
};
use tmate_protocol::epoch2::io::{FrameReader, encode_protobuf_frame, read_hello_async};
use tmate_protocol::epoch2::l1::{
    Approval, ApprovalStatus, CoreSnapshot, DaemonStatus, Envelope, Error as ErrorBody, ErrorCode,
    GetCoreSnapshotRequest, IncompatiblePeerSummary, Kind, Operation, Pane, ResyncReason, Server,
    SubscribeRequest, SubscriptionEvent, Team, Workspace, subscription_event::Event,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

mod ipc;
mod tail;

pub use ipc::{IpcStream, connect_ipc, open_ipc, tail_ipc};
pub use tail::{DeltaTail, TailEvent};

#[derive(Debug, thiserror::Error)]
pub enum L1ClientError {
    #[error(transparent)]
    Hello(#[from] HelloError),
    #[error("the daemon negotiated no L1 business layer")]
    NoBusinessLayer,
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("daemon error {code:?}: {message}")]
    Remote { code: ErrorCode, message: String },
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("connection closed")]
    Closed,
    #[error("no active subscription")]
    NotSubscribed,
    #[error("no Hello Ack within {0:?}")]
    HelloTimeout(Duration),
}

impl From<ReadFrameError> for L1ClientError {
    fn from(e: ReadFrameError) -> Self {
        match e {
            ReadFrameError::Io(e) => Self::Io(e),
            ReadFrameError::Frame(e) => Self::Frame(e),
        }
    }
}

/// A position in one daemon instance's revision stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub instance_id: String,
    pub revision: u64,
}

/// A core snapshot and the point it reflects.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotAt {
    pub cursor: Cursor,
    pub snapshot: CoreSnapshot,
}

/// One item of a subscription.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Delta {
        revision: u64,
        event: Event,
    },
    /// A delta this client does not know; the cursor still advanced to `revision`.
    Skipped {
        revision: u64,
    },
    /// The subscription ended. Refetch the snapshot and subscribe from its cursor.
    Resync(ResyncReason),
}

enum SubState {
    Idle,
    Active {
        request_id: u64,
        cursor: Cursor,
    },
    /// Events arriving during a request overflowed [`PendingBudget`]; the subscription
    /// was cancelled and the next [`L1Client::next_event`] reports the Resync.
    Overflowed,
}

/// Bounds on subscription frames held while waiting for a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingBudget {
    pub max_frames: usize,
    pub max_bytes: usize,
}

impl Default for PendingBudget {
    fn default() -> Self {
        Self {
            max_frames: 1024,
            max_bytes: 32 * 1024 * 1024,
        }
    }
}

/// An Epoch 2 L1 connection to the local daemon.
pub struct L1Client<S> {
    reader: tokio::io::ReadHalf<S>,
    writer: tokio::io::WriteHalf<S>,
    frames: FrameReader,
    limits: FrameLimits,
    session: Session,
    node_id: String,
    next_request_id: u64,
    sub: SubState,
    /// Frames of the active subscription (events, or its terminal error) that arrived
    /// while waiting for a response, in arrival order.
    pending: VecDeque<Frame>,
    pending_bytes: usize,
    budget: PendingBudget,
}

impl<S: AsyncRead + AsyncWrite> L1Client<S> {
    /// Sends the IPC Hello and verifies the Ack, waiting at most [`HELLO_DEADLINE`]. Fails
    /// unless L1 was negotiated.
    pub async fn connect(stream: S, offer: Offer) -> Result<Self, L1ClientError> {
        Self::connect_within(stream, offer, HELLO_DEADLINE).await
    }

    /// [`Self::connect`] with an explicit Hello deadline.
    pub async fn connect_within(
        stream: S,
        offer: Offer,
        deadline: Duration,
    ) -> Result<Self, L1ClientError> {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let exchange = async {
            writer
                .write_all(&encode_hello(&IpcHello::new(
                    std::process::id(),
                    offer.clone(),
                ))?)
                .await?;
            Ok::<_, L1ClientError>(decode_hello::<IpcHelloAck>(
                &read_hello_async(&mut reader).await?,
            )?)
        };
        let ack = tokio::time::timeout(deadline, exchange)
            .await
            .map_err(|_| L1ClientError::HelloTimeout(deadline))??;
        let session = verify_session(HelloPath::Ipc, &offer, &ack.offer, &ack.session)?;
        if session
            .business
            .is_none_or(|l| l.layer != Layer::L1.as_byte())
        {
            return Err(L1ClientError::NoBusinessLayer);
        }
        let limits = session.frame_limits();
        Ok(Self {
            reader,
            writer,
            frames: FrameReader::new(limits),
            limits,
            session,
            node_id: ack.node_id,
            next_request_id: 1,
            sub: SubState::Idle,
            pending: VecDeque::new(),
            pending_bytes: 0,
            budget: PendingBudget::default(),
        })
    }

    /// Replaces the bound on subscription frames held while waiting for a response.
    pub fn set_pending_budget(&mut self, budget: PendingBudget) {
        self.budget = budget;
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// `NodeId` of the daemon.
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Cursor of the active subscription.
    pub fn cursor(&self) -> Option<&Cursor> {
        match &self.sub {
            SubState::Active { cursor, .. } => Some(cursor),
            SubState::Idle | SubState::Overflowed => None,
        }
    }

    pub async fn get_core_snapshot(&mut self) -> Result<SnapshotAt, L1ClientError> {
        let request_id = self
            .send_request(
                Operation::OPERATION_GET_CORE_SNAPSHOT,
                &GetCoreSnapshotRequest::default(),
            )
            .await?;
        let (header, body) = self.await_response(request_id).await?;
        let snapshot = CoreSnapshot::decode_from_slice(&body)
            .map_err(|e| L1ClientError::Protocol(format!("core snapshot: {e}")))?;
        Ok(SnapshotAt {
            cursor: response_cursor(&header)?,
            snapshot,
        })
    }

    /// Subscribes after `from` (replaying retained deltas), or to live deltas only.
    /// Ends any active subscription first.
    pub async fn subscribe(&mut self, from: Option<&Cursor>) -> Result<(), L1ClientError> {
        self.cancel_subscription().await?;
        let request = SubscribeRequest {
            since_revision: from.map(|c| c.revision),
            expected_instance_id: from.map(|c| c.instance_id.clone()),
            ..Default::default()
        };
        let request_id = self
            .send_request(Operation::OPERATION_SUBSCRIBE, &request)
            .await?;
        let (header, _) = self.await_response(request_id).await?;
        let cursor = match from {
            Some(from) => from.clone(),
            None => response_cursor(&header)?,
        };
        self.sub = SubState::Active { request_id, cursor };
        Ok(())
    }

    /// Ends the active subscription, if any. Events still in flight are discarded.
    pub async fn cancel_subscription(&mut self) -> Result<(), L1ClientError> {
        self.clear_pending();
        if let SubState::Active { request_id, .. } =
            std::mem::replace(&mut self.sub, SubState::Idle)
        {
            self.send_cancel(request_id).await?;
        }
        Ok(())
    }

    async fn send_cancel(&mut self, request_id: u64) -> Result<(), L1ClientError> {
        let header = Envelope {
            request_id,
            kind: Kind::KIND_CANCEL.into(),
            operation: Operation::OPERATION_SUBSCRIBE.into(),
            ..Default::default()
        };
        self.write(&header, &GetCoreSnapshotRequest::default())
            .await
    }

    fn clear_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
    }

    /// The next subscription event. Enforces that each delta is exactly the next revision
    /// of the same daemon instance; a violation cancels the subscription and returns a
    /// Resync.
    pub async fn next_event(&mut self) -> Result<StreamEvent, L1ClientError> {
        let request_id = match self.sub {
            SubState::Active { request_id, .. } => request_id,
            SubState::Overflowed => {
                self.sub = SubState::Idle;
                return Ok(StreamEvent::Resync(
                    ResyncReason::RESYNC_REASON_EVENT_STREAM_LAGGED,
                ));
            }
            SubState::Idle => return Err(L1ClientError::NotSubscribed),
        };
        let (frame, header) = match self.pending.pop_front() {
            Some(frame) => {
                self.pending_bytes -= frame_bytes(&frame);
                let header = frame.decode_header::<Envelope>()?;
                (frame, header)
            }
            None => loop {
                let frame = self.read_frame().await?;
                let header = frame.decode_header::<Envelope>()?;
                if is_subscription_end(&header, request_id) || is_event(&header) {
                    break (frame, header);
                }
            },
        };
        if is_subscription_end(&header, request_id) {
            self.sub = SubState::Idle;
            self.clear_pending();
            return Err(remote_error(&frame.body));
        }
        let event = SubscriptionEvent::decode_from_slice(&frame.body)
            .map_err(|e| L1ClientError::Protocol(format!("subscription event: {e}")))?;
        if let Some(Event::ResyncRequired(resync)) = &event.event {
            self.sub = SubState::Idle;
            self.clear_pending();
            let reason = resync
                .reason
                .as_known()
                .unwrap_or(ResyncReason::RESYNC_REASON_UNSPECIFIED);
            return Ok(StreamEvent::Resync(reason));
        }
        let SubState::Active { cursor, .. } = &mut self.sub else {
            unreachable!("checked above");
        };
        let Some(revision) = header.revision else {
            return self
                .resync_locally(ResyncReason::RESYNC_REASON_REVISION_GAP_DETECTED)
                .await;
        };
        if header.instance_id.as_deref() != Some(cursor.instance_id.as_str()) {
            return self
                .resync_locally(ResyncReason::RESYNC_REASON_DAEMON_RESTARTED)
                .await;
        }
        if cursor.revision.checked_add(1) != Some(revision) {
            return self
                .resync_locally(ResyncReason::RESYNC_REASON_REVISION_GAP_DETECTED)
                .await;
        }
        cursor.revision = revision;
        Ok(match event.event {
            Some(event) => StreamEvent::Delta { revision, event },
            None => StreamEvent::Skipped { revision },
        })
    }

    async fn resync_locally(&mut self, reason: ResyncReason) -> Result<StreamEvent, L1ClientError> {
        self.cancel_subscription().await?;
        Ok(StreamEvent::Resync(reason))
    }

    async fn send_request<M: Message>(
        &mut self,
        operation: Operation,
        body: &M,
    ) -> Result<u64, L1ClientError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        let header = Envelope {
            request_id,
            kind: Kind::KIND_REQUEST.into(),
            operation: operation.into(),
            ..Default::default()
        };
        self.write(&header, body).await?;
        Ok(request_id)
    }

    async fn write<M: Message>(
        &mut self,
        header: &Envelope,
        body: &M,
    ) -> Result<(), L1ClientError> {
        let mut out = BytesMut::new();
        encode_protobuf_frame(Layer::L1, header, body, &self.limits, &mut out)?;
        self.writer.write_all(&out).await?;
        Ok(())
    }

    /// Reads until the response to `request_id`. Events of the active subscription, and
    /// the error that ends it, are kept for [`Self::next_event`] within [`PendingBudget`];
    /// any other event is stale and dropped.
    async fn await_response(
        &mut self,
        request_id: u64,
    ) -> Result<(Envelope, Bytes), L1ClientError> {
        loop {
            let frame = self.read_frame().await?;
            let header = frame.decode_header::<Envelope>()?;
            if let SubState::Active {
                request_id: sub_id, ..
            } = self.sub
                && (is_event(&header) || is_subscription_end(&header, sub_id))
            {
                self.hold(sub_id, frame).await?;
                continue;
            }
            if is_event(&header) || header.request_id != request_id {
                continue;
            }
            return match header.kind.as_known() {
                Some(Kind::KIND_RESPONSE) => Ok((header, frame.body)),
                Some(Kind::KIND_ERROR) => Err(remote_error(&frame.body)),
                _ => Err(L1ClientError::Protocol(format!(
                    "unexpected reply kind {:?}",
                    header.kind
                ))),
            };
        }
    }

    /// Keeps a frame of subscription `sub_id` for [`Self::next_event`]. Over budget, the
    /// subscription is cancelled and will report a lagged Resync instead.
    async fn hold(&mut self, sub_id: u64, frame: Frame) -> Result<(), L1ClientError> {
        let bytes = frame_bytes(&frame);
        if self.pending.len() >= self.budget.max_frames
            || self.pending_bytes.saturating_add(bytes) > self.budget.max_bytes
        {
            self.clear_pending();
            self.sub = SubState::Overflowed;
            return self.send_cancel(sub_id).await;
        }
        self.pending_bytes += bytes;
        self.pending.push_back(frame);
        Ok(())
    }

    async fn read_frame(&mut self) -> Result<Frame, L1ClientError> {
        let frame = self
            .frames
            .next(&mut self.reader)
            .await?
            .ok_or(L1ClientError::Closed)?;
        if frame.layer != Layer::L1 {
            return Err(L1ClientError::Protocol(format!(
                "unexpected {:?} frame",
                frame.layer
            )));
        }
        Ok(frame)
    }
}

fn is_event(header: &Envelope) -> bool {
    header.kind.as_known() == Some(Kind::KIND_EVENT) && header.request_id == 0
}

/// The daemon's error for subscription `sub_id` (for example `TOO_LARGE`); it ends it.
fn is_subscription_end(header: &Envelope, sub_id: u64) -> bool {
    header.kind.as_known() == Some(Kind::KIND_ERROR) && header.request_id == sub_id
}

fn frame_bytes(frame: &Frame) -> usize {
    frame.header.len() + frame.body.len()
}

fn response_cursor(header: &Envelope) -> Result<Cursor, L1ClientError> {
    match (&header.instance_id, header.revision) {
        (Some(instance_id), Some(revision)) => Ok(Cursor {
            instance_id: instance_id.clone(),
            revision,
        }),
        _ => Err(L1ClientError::Protocol(
            "response without revision or instance_id".into(),
        )),
    }
}

fn remote_error(body: &[u8]) -> L1ClientError {
    match ErrorBody::decode_from_slice(body) {
        Ok(e) => L1ClientError::Remote {
            code: e
                .code
                .as_known()
                .unwrap_or(ErrorCode::ERROR_CODE_UNSPECIFIED),
            message: e.message,
        },
        Err(e) => L1ClientError::Protocol(format!("error body: {e}")),
    }
}

/// Client-side copy of the core state, keyed by stable ID (§9.2.3).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CoreMirror {
    pub servers: BTreeMap<String, Server>,
    pub workspaces: BTreeMap<String, Workspace>,
    pub panes: BTreeMap<String, Pane>,
    pub teams: BTreeMap<String, Team>,
    /// Pending approvals only.
    pub approvals: BTreeMap<String, Approval>,
    pub daemon_status: Option<DaemonStatus>,
    pub incompatible_peers: Option<IncompatiblePeerSummary>,
}

/// How [`CoreMirror::apply`] treated an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    /// Core state changed.
    Core,
    /// Belongs to data loaded on demand (chat history, reports, dispatches, todos) or
    /// invalidates such data; the caller routes it to the views that loaded it.
    NonCore,
    /// A transient signal carrying no entity state.
    Signal,
    /// Resync marker or a variant this client does not know; nothing to apply.
    Ignored,
}

impl CoreMirror {
    pub fn from_snapshot(snapshot: &CoreSnapshot) -> Self {
        let mut mirror = Self::default();
        mirror.reset(snapshot);
        mirror
    }

    /// Replaces the whole state (after a Resync).
    pub fn reset(&mut self, snapshot: &CoreSnapshot) {
        self.servers = keyed(&snapshot.servers, |s| &s.node_id);
        self.workspaces = keyed(&snapshot.workspaces, |w| &w.workspace_id);
        self.panes = keyed(&snapshot.panes, |p| &p.pane_id);
        self.teams = keyed(&snapshot.teams, |t| &t.team_id);
        self.approvals = keyed(&snapshot.pending_approvals, |a| &a.approval_id);
        self.daemon_status = snapshot.daemon_status.as_option().cloned();
        self.incompatible_peers = snapshot.incompatible_peers.as_option().cloned();
    }

    /// Applies one whole-entity delta to the core state.
    pub fn apply(&mut self, event: &Event) -> Applied {
        match event {
            Event::ServerUpserted(s) => {
                self.servers.insert(s.node_id.clone(), (**s).clone());
            }
            Event::ServerRemoved(s) => {
                self.servers.remove(&s.node_id);
            }
            Event::WorkspaceUpserted(w) => {
                self.workspaces
                    .insert(w.workspace_id.clone(), (**w).clone());
            }
            Event::WorkspaceRemoved(w) => {
                self.workspaces.remove(&w.workspace_id);
            }
            Event::PaneUpserted(p) => {
                self.panes.insert(p.pane_id.clone(), (**p).clone());
            }
            Event::PaneRemoved(p) => {
                self.panes.remove(&p.pane_id);
            }
            Event::TeamUpserted(t) => {
                self.teams.insert(t.team_id.clone(), (**t).clone());
            }
            Event::TeamRemoved(t) => {
                self.teams.remove(&t.team_id);
            }
            Event::ApprovalUpserted(a) => {
                if a.status.as_known() == Some(ApprovalStatus::APPROVAL_STATUS_PENDING) {
                    self.approvals.insert(a.approval_id.clone(), (**a).clone());
                } else {
                    self.approvals.remove(&a.approval_id);
                }
            }
            Event::ApprovalResolved(a) => {
                self.approvals.remove(&a.approval_id);
            }
            Event::DaemonStatusUpserted(d) => self.daemon_status = Some((**d).clone()),
            Event::IncompatiblePeersUpserted(p) => {
                self.incompatible_peers = Some((**p).clone());
            }
            Event::TeamMessageAppended(_)
            | Event::TeamReportUpserted(_)
            | Event::DispatchUpserted(_)
            | Event::TodoUpserted(_)
            | Event::TodoRemoved(_)
            | Event::Invalidated(_) => return Applied::NonCore,
            Event::WorkspaceFilesChanged(_)
            | Event::UpdateChecked(_)
            | Event::UpgradeProgress(_)
            | Event::PaneIdleWakeup(_)
            | Event::TeamHopGuardBlocked(_)
            | Event::ServerBootstrapProgress(_) => return Applied::Signal,
            Event::ResyncRequired(_) => return Applied::Ignored,
        }
        Applied::Core
    }
}

fn keyed<T: Clone>(items: &[T], key: fn(&T) -> &String) -> BTreeMap<String, T> {
    items
        .iter()
        .map(|item| (key(item).clone(), item.clone()))
        .collect()
}
