//! Epoch 2 L1 connection server: Hello, core snapshot and Delta Push subscription
//! (`docs/design/EPOCH2.md` §8, §9). Not wired into the default Epoch 1 IPC listener.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use tmate_protocol::epoch2::frame::{Frame, FrameError, FrameLimits, Layer, ReadFrameError};
use tmate_protocol::epoch2::hello::{
    HELLO_DEADLINE, HelloError, HelloPath, IpcHello, IpcHelloAck, Offer, decode_hello,
    encode_hello, negotiate, rejection_frame,
};
use tmate_protocol::epoch2::io::{FrameReader, encode_protobuf_frame, read_hello_async};
use tmate_protocol::epoch2::l1::{
    CoreSnapshot, Envelope, Error, ErrorCode, Kind, Operation, ResyncReason, ResyncRequired,
    SubscribeRequest, SubscribeResponse, SubscriptionEvent, subscription_event,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

use super::delta_hub::{DeltaHub, LiveCancel, LiveEnd, LiveReceiver, Published};

/// Frames read from the peer but not yet handled. Requests and cancels share this FIFO,
/// so the writer handles a cancel after the Subscribe it refers to. The reader never
/// waits on it: a peer that keeps more frames unhandled than this (typically one that
/// stopped reading while still sending) is disconnected and its subscription released,
/// so a blocked reader can never strand a later `CANCEL` or an open subscription.
const INBOUND_QUEUE: usize = 32;

/// Cancellation state shared by a connection's reader and writer, so a `CANCEL` frees
/// the subscription as soon as it is read, even while the writer is blocked on the peer.
#[derive(Default)]
struct CancelSlot {
    /// The open subscription, published by the writer before it answers the Subscribe.
    active: Option<(u64, LiveCancel)>,
    /// Cancels read before the writer opened their subscription. Each entry is cleared
    /// when the writer reaches that `CANCEL` in the FIFO, so it holds at most
    /// [`INBOUND_QUEUE`] + 1 ids.
    early: HashSet<u64>,
}

type SharedCancel = Arc<Mutex<CancelSlot>>;

fn lock_slot(slot: &SharedCancel) -> MutexGuard<'_, CancelSlot> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// Reader side of a `CANCEL`: ends the matching open subscription now, or remembers the
/// id for a Subscribe the writer has not opened yet.
fn cancel_now(slot: &SharedCancel, request_id: u64) {
    let mut slot = lock_slot(slot);
    match &slot.active {
        Some((id, cancel)) if *id == request_id => {
            let cancel = cancel.clone();
            slot.active = None;
            drop(slot);
            cancel.cancel();
        }
        _ => {
            slot.early.insert(request_id);
        }
    }
}

fn cancel_request_id(frame: &Frame) -> Option<u64> {
    let envelope = frame.decode_header::<Envelope>().ok()?;
    (envelope.kind.as_known() == Some(Kind::KIND_CANCEL)).then_some(envelope.request_id)
}

/// A core snapshot and the stream position it was read at: it contains every delta with
/// a revision at or below `revision` in stream `instance_id`, and none above.
#[derive(Debug, Clone, Default)]
pub struct CursorSnapshot {
    pub snapshot: CoreSnapshot,
    pub instance_id: String,
    pub revision: u64,
}

/// Supplies the core snapshot (§9.3 "Core snapshot" column) from committed state.
///
/// The snapshot and its cursor must be read in one critical section with publishing (see
/// [`DeltaHub::snapshot_at`]): a cursor read before the state would label later state with
/// an older revision, and the replay above it would re-apply it.
pub trait CoreSnapshotSource: Send + Sync {
    fn core_snapshot(&self) -> CursorSnapshot;
}

/// Identity this daemon presents in the Hello Ack.
#[derive(Debug, Clone)]
pub struct L1ServerIdentity {
    pub pid: u32,
    pub node_id: String,
    pub offer: Offer,
    /// How long the peer has to send its Hello (§8).
    pub hello_deadline: Duration,
}

impl L1ServerIdentity {
    pub fn new(pid: u32, node_id: impl Into<String>, offer: Offer) -> Self {
        Self {
            pid,
            node_id: node_id.into(),
            offer,
            hello_deadline: HELLO_DEADLINE,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Hello(#[from] HelloError),
    #[error("the peer negotiated no L1 business layer")]
    NoBusinessLayer,
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("unexpected {0:?} frame on an L1 connection")]
    UnexpectedLayer(Layer),
    #[error("Hello not completed within {0:?}")]
    HelloTimeout(Duration),
    #[error("the peer left more than {0} frames unhandled")]
    InboundOverflow(usize),
}

impl From<ReadFrameError> for ServeError {
    fn from(e: ReadFrameError) -> Self {
        match e {
            ReadFrameError::Io(e) => Self::Io(e),
            ReadFrameError::Frame(e) => Self::Frame(e),
        }
    }
}

struct ActiveSubscription {
    request_id: u64,
    /// Replay, then live deltas.
    live: LiveReceiver,
}

/// Serves one L1 connection until the peer closes it. The whole Hello exchange (reading
/// the peer's Hello, writing the Ack or rejection, and closing after a failure) must
/// finish within the Hello deadline; a foreign or invalid Hello is answered with a
/// rejection frame and the connection ends.
///
/// After the Hello, reading and writing run concurrently: the reader keeps taking frames
/// while the writer is blocked on a slow peer and releases a cancelled subscription at
/// once, and the writer only ever writes whole frames.
pub async fn serve_l1_connection<S>(
    stream: S,
    hub: Arc<DeltaHub>,
    source: Arc<dyn CoreSnapshotSource>,
    identity: &L1ServerIdentity,
) -> Result<(), ServeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let deadline = identity.hello_deadline;
    let end = Instant::now() + deadline;
    let timed_out = || ServeError::HelloTimeout(deadline);
    let session = match timeout_at(end, accept_hello(&mut reader, identity)).await {
        Ok(Ok(session)) => session,
        Ok(Err(e)) => {
            if e.warrants_rejection() {
                let frame =
                    rejection_frame(HelloPath::Ipc, &identity.offer.app_version, &e.to_string());
                let _ = timeout_at(end, async {
                    writer.write_all(&frame).await?;
                    writer.shutdown().await
                })
                .await;
            }
            return Err(e.into());
        }
        Err(_) => {
            // Past the deadline: one attempt, no waiting.
            let _ = timeout_at(end, writer.shutdown()).await;
            return Err(timed_out());
        }
    };
    let ack = IpcHelloAck::new(
        identity.pid,
        identity.node_id.clone(),
        identity.offer.clone(),
        session.clone(),
    );
    let ack = encode_hello(&ack)?;
    timeout_at(end, writer.write_all(&ack))
        .await
        .map_err(|_| timed_out())??;
    if session.control_only() {
        // L0 control frames are served by the lifecycle plane, not here.
        timeout_at(end, writer.shutdown())
            .await
            .map_err(|_| timed_out())??;
        return Err(ServeError::NoBusinessLayer);
    }
    let limits = session.frame_limits();
    let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_QUEUE);
    let cancels = SharedCancel::default();
    let reader_cancels = Arc::clone(&cancels);
    let read = async move {
        let mut frames = FrameReader::new(limits);
        while let Some(frame) = frames.next(&mut reader).await? {
            if frame.layer != Layer::L1 {
                return Err(ServeError::UnexpectedLayer(frame.layer));
            }
            if let Some(request_id) = cancel_request_id(&frame) {
                cancel_now(&reader_cancels, request_id);
            }
            match inbound_tx.try_send(frame) {
                Ok(()) => {}
                // Ending the read half ends the connection at once: the writer and its
                // `LiveReceiver` are dropped, which takes the subscription out of the hub.
                Err(mpsc::error::TrySendError::Full(_)) => {
                    return Err(ServeError::InboundOverflow(INBOUND_QUEUE));
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
        // Dropping the sender lets the writer finish the queued requests, then stop.
        Ok(())
    };
    let conn = Connection {
        writer,
        limits,
        hub,
        source,
        subscription: None,
        cancels,
    };
    tokio::try_join!(read, conn.run(inbound_rx)).map(|_| ())
}

async fn accept_hello<R: AsyncRead + Unpin>(
    reader: &mut R,
    identity: &L1ServerIdentity,
) -> Result<tmate_protocol::epoch2::hello::Session, HelloError> {
    let payload = read_hello_async(reader).await?;
    let hello: IpcHello = decode_hello(&payload)?;
    negotiate(HelloPath::Ipc, &identity.offer, &hello.request.offer)
}

/// The next frame of the active subscription: replay first, then live.
async fn next_delta(subscription: &mut Option<ActiveSubscription>) -> Result<Published, LiveEnd> {
    match subscription {
        Some(sub) => sub.live.recv().await,
        None => std::future::pending().await,
    }
}

struct Connection<W> {
    writer: W,
    limits: FrameLimits,
    hub: Arc<DeltaHub>,
    source: Arc<dyn CoreSnapshotSource>,
    subscription: Option<ActiveSubscription>,
    cancels: SharedCancel,
}

impl<W: AsyncWrite + Unpin> Connection<W> {
    /// Writes replies and deltas until the reader is done and its queue is drained.
    /// Queued frames from the peer go first, so a `CANCEL` overtakes pending deltas.
    async fn run(mut self, mut inbound: mpsc::Receiver<Frame>) -> Result<(), ServeError> {
        loop {
            tokio::select! {
                biased;
                frame = inbound.recv() => match frame {
                    Some(frame) => self.handle_frame(frame).await?,
                    None => return Ok(()),
                },
                delta = next_delta(&mut self.subscription) => self.handle_delta(delta).await?,
            }
        }
    }

    async fn handle_frame(&mut self, frame: Frame) -> Result<(), ServeError> {
        let Ok(envelope) = frame.decode_header::<Envelope>() else {
            return self
                .send_error(0, ErrorCode::ERROR_CODE_INVALID, "malformed envelope")
                .await;
        };
        let request_id = envelope.request_id;
        match envelope.kind.as_known() {
            Some(Kind::KIND_REQUEST) => {}
            Some(Kind::KIND_CANCEL) => {
                // The reader already released the subscription; this only retires the id.
                lock_slot(&self.cancels).early.remove(&request_id);
                if self
                    .subscription
                    .as_ref()
                    .is_some_and(|sub| sub.request_id == request_id)
                {
                    self.end_subscription();
                }
                return Ok(());
            }
            _ => {
                return self
                    .send_error(request_id, ErrorCode::ERROR_CODE_INVALID, "not a request")
                    .await;
            }
        }
        match envelope.operation.as_known() {
            Some(Operation::OPERATION_GET_CORE_SNAPSHOT) => self.send_snapshot(request_id).await,
            Some(Operation::OPERATION_SUBSCRIBE) => self.subscribe(request_id, &frame.body).await,
            _ => {
                self.send_error(
                    request_id,
                    ErrorCode::ERROR_CODE_UNSUPPORTED,
                    "unsupported operation",
                )
                .await
            }
        }
    }

    async fn send_snapshot(&mut self, request_id: u64) -> Result<(), ServeError> {
        let CursorSnapshot {
            snapshot,
            instance_id,
            revision,
        } = self.source.core_snapshot();
        let mut header =
            self.response(request_id, Operation::OPERATION_GET_CORE_SNAPSHOT, revision);
        header.instance_id = Some(instance_id);
        let mut out = BytesMut::new();
        match encode_protobuf_frame(Layer::L1, &header, &snapshot, &self.limits, &mut out) {
            Ok(()) => Ok(self.writer.write_all(&out).await?),
            Err(_) => {
                self.send_error(
                    request_id,
                    ErrorCode::ERROR_CODE_TOO_LARGE,
                    "snapshot exceeds the frame limit",
                )
                .await
            }
        }
    }

    async fn subscribe(&mut self, request_id: u64, body: &Bytes) -> Result<(), ServeError> {
        if self.subscription.is_some() {
            return self
                .send_error(
                    request_id,
                    ErrorCode::ERROR_CODE_INVALID,
                    "a subscription is already active",
                )
                .await;
        }
        let Ok(request) = <SubscribeRequest as buffa::Message>::decode_from_slice(body) else {
            return self
                .send_error(
                    request_id,
                    ErrorCode::ERROR_CODE_INVALID,
                    "malformed request",
                )
                .await;
        };
        let result = self.hub.subscribe(
            request.since_revision,
            request.expected_instance_id.as_deref(),
        );
        // One cursor, read by the hub under the lock that opened (or refused) it.
        let (instance_id, revision) = match &result {
            Ok(sub) => (sub.instance_id.clone(), sub.revision),
            Err(refused) => (refused.instance_id.clone(), refused.revision),
        };
        if let Ok(sub) = &result {
            // Published before the reply is written, so a CANCEL read while that write
            // is blocked still frees the subscription.
            let cancel = sub.live.cancel_handle();
            let mut slot = lock_slot(&self.cancels);
            if slot.early.contains(&request_id) {
                drop(slot);
                cancel.cancel();
            } else {
                slot.active = Some((request_id, cancel));
            }
        }
        let mut header = self.response(request_id, Operation::OPERATION_SUBSCRIBE, revision);
        header.instance_id = Some(instance_id.clone());
        let mut out = BytesMut::new();
        let result = result.map(|sub| ActiveSubscription {
            request_id,
            live: sub.live,
        });
        let written = encode_protobuf_frame(
            Layer::L1,
            &header,
            &SubscribeResponse::default(),
            &self.limits,
            &mut out,
        )
        .map_err(ServeError::from);
        let written = match written {
            Ok(()) => self.writer.write_all(&out).await.map_err(ServeError::from),
            Err(e) => Err(e),
        };
        match result {
            Ok(sub) => {
                self.subscription = Some(sub);
                if let Err(e) = written {
                    self.end_subscription();
                    return Err(e);
                }
                Ok(())
            }
            Err(refused) => {
                written?;
                self.send_resync(refused.reason, instance_id).await
            }
        }
    }

    /// Closes the open subscription on the writer side and in the shared slot.
    fn end_subscription(&mut self) -> Option<ActiveSubscription> {
        let sub = self.subscription.take();
        let mut slot = lock_slot(&self.cancels);
        if let (Some(sub), Some((id, _))) = (&sub, &slot.active)
            && *id == sub.request_id
        {
            slot.active = None;
        }
        sub
    }

    async fn handle_delta(&mut self, delta: Result<Published, LiveEnd>) -> Result<(), ServeError> {
        match delta {
            Ok(published) => self.forward(&published).await.map(|_| ()),
            Err(end) => {
                self.end_subscription();
                match end.resync_reason() {
                    Some(reason) => {
                        let instance_id = self.hub.instance_id();
                        self.send_resync(reason, instance_id).await
                    }
                    // Cancelled by the peer: nothing to report.
                    None => Ok(()),
                }
            }
        }
    }

    /// Writes a shared event frame. A frame over this connection's negotiated limits ends
    /// the subscription with `ERROR_CODE_TOO_LARGE` instead of leaving a silent gap.
    async fn forward(&mut self, published: &Published) -> Result<bool, ServeError> {
        if !self.fits(&published.frame) {
            let request_id = self.end_subscription().map_or(0, |sub| sub.request_id);
            self.send_error(
                request_id,
                ErrorCode::ERROR_CODE_TOO_LARGE,
                "delta exceeds the negotiated frame limit",
            )
            .await?;
            return Ok(false);
        }
        self.writer.write_all(&published.frame).await?;
        Ok(true)
    }

    fn fits(&self, frame: &Bytes) -> bool {
        let Some(limit) = self.limits.get(Layer::L1) else {
            return false;
        };
        let read = |at: usize| {
            u32::from_be_bytes([frame[at], frame[at + 1], frame[at + 2], frame[at + 3]])
        };
        read(0) <= limit.max_frame_len && read(5) <= limit.max_header_len
    }

    /// Ends the subscription with one `ResyncRequired` event.
    async fn send_resync(
        &mut self,
        reason: ResyncReason,
        instance_id: String,
    ) -> Result<(), ServeError> {
        self.end_subscription();
        let header = Envelope {
            kind: Kind::KIND_EVENT.into(),
            operation: Operation::OPERATION_SUBSCRIBE.into(),
            instance_id: Some(instance_id),
            ..Default::default()
        };
        let event = SubscriptionEvent {
            event: Some(subscription_event::Event::ResyncRequired(Box::new(
                ResyncRequired {
                    reason: reason.into(),
                    ..Default::default()
                },
            ))),
            ..Default::default()
        };
        let mut out = BytesMut::new();
        encode_protobuf_frame(Layer::L1, &header, &event, &self.limits, &mut out)?;
        Ok(self.writer.write_all(&out).await?)
    }

    fn response(&self, request_id: u64, operation: Operation, revision: u64) -> Envelope {
        Envelope {
            request_id,
            kind: Kind::KIND_RESPONSE.into(),
            operation: operation.into(),
            revision: Some(revision),
            ..Default::default()
        }
    }

    async fn send_error(
        &mut self,
        request_id: u64,
        code: ErrorCode,
        message: &str,
    ) -> Result<(), ServeError> {
        let header = Envelope {
            request_id,
            kind: Kind::KIND_ERROR.into(),
            ..Default::default()
        };
        let body = Error {
            code: code.into(),
            message: message.to_owned(),
            ..Default::default()
        };
        let mut out = BytesMut::new();
        encode_protobuf_frame(Layer::L1, &header, &body, &self.limits, &mut out)?;
        Ok(self.writer.write_all(&out).await?)
    }
}
