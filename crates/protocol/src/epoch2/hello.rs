//! Epoch 2 L0 Hello/Ack and cross-epoch classification (`docs/design/EPOCH2.md` §2, §8).
//!
//! The Hello and its Ack are the only frames sent as `u32be length | UTF-8 JSON`; every
//! later frame uses [`super::frame`]. Each message keeps the discriminators of the matching
//! Epoch 1 Hello (`plane`, `epoch` and the `type`/`kind` tag, plus the fields an Epoch 1
//! reader requires), so an Epoch 1 peer parses it and reaches its own epoch check. All
//! Epoch 2 fields use names Epoch 1 never used, so they cannot clash with Epoch 1 types.
//!
//! The wire shapes are frozen for the lifetime of Epoch 2 L0 (golden snapshots in
//! `snapshots/epoch2/`); only additive `#[serde(default)]` fields may follow. This module
//! never references L1/L2/L3 types or the Protobuf runtime.

use std::collections::{BTreeSet, HashSet};
use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::frame::{
    FIXED_LEN, FrameLimits, Layer, LayerLimits, MAX_FRAME_LEN, MAX_HEADER_LEN, read_full,
};

/// Protocol epoch spoken by this module.
pub const EPOCH: u32 = 2;
/// `plane` discriminator shared with Epoch 1 L0.
pub const PLANE: &str = "l0";
/// Largest Hello/Ack JSON payload accepted or sent.
pub const HELLO_MAX_LEN: u32 = 64 * 1024;
/// Smallest L0 header limit an offer may carry: room for every frozen L0 control record
/// sent as a layered L0 header after the Hello, with margin. Rejections are not layered
/// headers; they use the Hello plane and its [`HELLO_MAX_LEN`] limit.
pub const L0_MIN_HEADER_LEN: u32 = 4 * 1024;
/// Smallest L0 frame limit an offer may carry: room for an [`L0_MIN_HEADER_LEN`] header.
pub const L0_MIN_FRAME_LEN: u32 = FIXED_LEN + L0_MIN_HEADER_LEN;
/// Smallest header limit an offer may carry for a business layer (L1–L3): room for a
/// standard envelope (request id, kind, operation, revision and an instance id of at
/// most [`MAX_INSTANCE_ID_LEN`] bytes), with margin.
pub const BUSINESS_MIN_HEADER_LEN: u32 = 256;
/// Smallest frame limit an offer may carry for a business layer: room for every standard
/// reply a peer must always be able to send (an error such as `TOO_LARGE`, a Subscribe
/// response, a `ResyncRequired` event or a cancel), whatever the negotiated limits.
pub const BUSINESS_MIN_FRAME_LEN: u32 = 1024;
/// Longest instance id a business envelope carries; keeps standard replies under
/// [`BUSINESS_MIN_HEADER_LEN`].
pub const MAX_INSTANCE_ID_LEN: usize = 128;
/// How long either side waits for the peer's Hello or Ack before closing (§8).
pub const HELLO_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
/// Bytes of the Hello length prefix.
pub const HELLO_LEN_PREFIX: usize = 4;
/// First Epoch 2 version of every layer.
pub const FIRST_LAYER_VERSION: u32 = 1;
/// `protocol_version` sent only because Epoch 1 readers require the field; Epoch 2 ignores it.
pub const LEGACY_PROTOCOL_VERSION: u32 = 0;

/// The three connection kinds that start with a Hello.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HelloPath {
    /// Desktop/CLI -> local `tmated`.
    Ipc,
    /// `tmated` -> `tmated`.
    Mesh,
    /// `tmated` -> `tmate-runner`.
    Runner,
}

impl HelloPath {
    /// The business layer a session on this path negotiates besides L0.
    pub fn business_layer(self) -> Layer {
        match self {
            Self::Ipc => Layer::L1,
            Self::Mesh => Layer::L3,
            Self::Runner => Layer::L2,
        }
    }
}

/// Build identity of the sender; informational, never used for negotiation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildIdentity {
    /// Source commit, if known.
    #[serde(default)]
    pub commit: String,
    /// Target triple, e.g. `x86_64-unknown-linux-gnu`.
    #[serde(default)]
    pub target: String,
}

/// One supported layer: version range and the largest frame/header the sender accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerOffer {
    /// Layer byte (0–3). Unknown values from a newer peer are ignored.
    pub layer: u8,
    pub min: u32,
    pub max: u32,
    #[serde(default = "default_max_frame_len")]
    pub max_frame_len: u32,
    #[serde(default = "default_max_header_len")]
    pub max_header_len: u32,
}

fn default_max_frame_len() -> u32 {
    MAX_FRAME_LEN
}

fn default_max_header_len() -> u32 {
    MAX_HEADER_LEN
}

impl LayerOffer {
    /// Offers `[FIRST_LAYER_VERSION, FIRST_LAYER_VERSION]` with the hard ceilings.
    pub fn first(layer: Layer) -> Self {
        Self {
            layer: layer.as_byte(),
            min: FIRST_LAYER_VERSION,
            max: FIRST_LAYER_VERSION,
            max_frame_len: MAX_FRAME_LEN,
            max_header_len: MAX_HEADER_LEN,
        }
    }
}

/// What one side supports; carried by every Hello and Ack.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    /// Application SemVer of the sender.
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub build: BuildIdentity,
    /// Supported layers; L0 is required.
    #[serde(default)]
    pub layers: Vec<LayerOffer>,
    /// Optional features; the session uses the intersection.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl Offer {
    /// An offer of L0 and `layers` at their first version, with no capabilities.
    pub fn first(app_version: impl Into<String>, layers: &[Layer]) -> Self {
        let mut offers = vec![LayerOffer::first(Layer::L0)];
        offers.extend(
            layers
                .iter()
                .filter(|layer| **layer != Layer::L0)
                .map(|layer| LayerOffer::first(*layer)),
        );
        Self {
            app_version: app_version.into(),
            build: BuildIdentity::default(),
            layers: offers,
            capabilities: Vec::new(),
        }
    }

    fn layer(&self, layer: Layer) -> Option<&LayerOffer> {
        self.layers.iter().find(|o| o.layer == layer.as_byte())
    }

    fn validate(&self) -> Result<(), String> {
        let mut seen = BTreeSet::new();
        for offer in &self.layers {
            if !seen.insert(offer.layer) {
                return Err(format!("layer {} offered twice", offer.layer));
            }
            if offer.min == 0 || offer.min > offer.max {
                return Err(format!(
                    "layer {} has invalid version range [{}, {}]",
                    offer.layer, offer.min, offer.max
                ));
            }
            let Some(limits) = LayerLimits::clamped(offer.max_frame_len, offer.max_header_len)
            else {
                return Err(format!(
                    "layer {} max_frame_len {} cannot hold a frame",
                    offer.layer, offer.max_frame_len
                ));
            };
            // Both sides meet the floor, so the negotiated minimum does too.
            let (min_frame, min_header, what) = if offer.layer == Layer::L0.as_byte() {
                (L0_MIN_FRAME_LEN, L0_MIN_HEADER_LEN, "an L0 control header")
            } else {
                (
                    BUSINESS_MIN_FRAME_LEN,
                    BUSINESS_MIN_HEADER_LEN,
                    "a standard reply",
                )
            };
            if limits.max_frame_len < min_frame || limits.max_header_len < min_header {
                return Err(format!(
                    "layer {} limits {}/{} cannot hold {what} (need {min_frame}/{min_header})",
                    offer.layer, limits.max_frame_len, limits.max_header_len
                ));
            }
        }
        Ok(())
    }
}

/// A negotiated layer bound to the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedLayer {
    pub layer: u8,
    pub version: u32,
    pub max_frame_len: u32,
    pub max_header_len: u32,
}

impl SelectedLayer {
    fn limits(&self) -> LayerLimits {
        LayerLimits {
            max_frame_len: self.max_frame_len,
            max_header_len: self.max_header_len,
        }
    }
}

/// The negotiated session, chosen by the responder and carried in the Ack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub l0: SelectedLayer,
    /// `None` is a control-only session: L0 works, the business layer has no common version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub business: Option<SelectedLayer>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl Session {
    pub fn control_only(&self) -> bool {
        self.business.is_none()
    }

    /// Frame limits for the rest of the connection: L0 plus the business layer, if any.
    pub fn frame_limits(&self) -> FrameLimits {
        let mut limits = FrameLimits::none();
        for selected in std::iter::once(&self.l0).chain(self.business.as_ref()) {
            if let Some(layer) = Layer::from_byte(selected.layer) {
                limits = limits.with(layer, selected.limits());
            }
        }
        limits
    }
}

fn select(layer: Layer, local: &Offer, peer: &Offer) -> Option<SelectedLayer> {
    let (a, b) = (local.layer(layer)?, peer.layer(layer)?);
    let (low, high) = (a.min.max(b.min), a.max.min(b.max));
    if low > high {
        return None;
    }
    let limits = LayerLimits::clamped(a.max_frame_len, a.max_header_len)?
        .min(LayerLimits::clamped(b.max_frame_len, b.max_header_len)?);
    Some(SelectedLayer {
        layer: layer.as_byte(),
        version: high,
        max_frame_len: limits.max_frame_len,
        max_header_len: limits.max_header_len,
    })
}

/// Picks the highest common version of L0 and of the path's business layer, the smaller
/// limits, and the common capabilities. Symmetric in `local` and `peer`.
pub fn negotiate(path: HelloPath, local: &Offer, peer: &Offer) -> Result<Session, HelloError> {
    local.validate().map_err(|reason| HelloError::Invalid {
        reason: format!("local offer: {reason}"),
    })?;
    peer.validate()
        .map_err(|reason| HelloError::Invalid { reason })?;
    let l0 = select(Layer::L0, local, peer).ok_or_else(|| HelloError::NoCommonL0 {
        local: local.layer(Layer::L0).map(|o| (o.min, o.max)),
        peer: peer.layer(Layer::L0).map(|o| (o.min, o.max)),
    })?;
    let ours: BTreeSet<&str> = local.capabilities.iter().map(String::as_str).collect();
    let capabilities = peer
        .capabilities
        .iter()
        .map(String::as_str)
        .filter(|c| ours.contains(c))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(str::to_owned)
        .collect();
    Ok(Session {
        l0,
        business: select(path.business_layer(), local, peer),
        capabilities,
    })
}

/// Initiator side: checks that the Ack's session is exactly what negotiation yields.
pub fn verify_session(
    path: HelloPath,
    local: &Offer,
    peer: &Offer,
    session: &Session,
) -> Result<Session, HelloError> {
    let expected = negotiate(path, local, peer)?;
    if &expected != session {
        return Err(HelloError::Invalid {
            reason: format!("ack session {session:?} differs from negotiated {expected:?}"),
        });
    }
    Ok(expected)
}

macro_rules! tag {
    ($(#[$doc:meta])* $name:ident, $value:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
        pub enum $name {
            #[default]
            #[serde(rename = $value)]
            Tag,
        }
    };
}

tag!(
    /// `"control_hello"`, the Epoch 1 IPC Hello tag.
    ControlHelloTag,
    "control_hello"
);
tag!(
    /// `"control_hello_ack"`, the Epoch 1 IPC Ack tag.
    ControlHelloAckTag,
    "control_hello_ack"
);
tag!(
    /// `"hello"`, the Epoch 1 Mesh/runner Hello tag.
    HelloTag,
    "hello"
);
tag!(
    /// `"hello_ack"`, the Epoch 1 Mesh/runner Ack tag.
    HelloAckTag,
    "hello_ack"
);
tag!(
    /// `"unsupported"`, the Epoch 1 rejection tag on every path.
    UnsupportedTag,
    "unsupported"
);

/// IPC Hello, read by Epoch 1 as `L0Envelope { request: L0Request::ControlHello }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcHello {
    pub plane: String,
    pub epoch: u32,
    pub request: IpcHelloRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcHelloRequest {
    #[serde(rename = "type")]
    pub tag: ControlHelloTag,
    #[serde(default)]
    pub pid: u32,
    #[serde(flatten)]
    pub offer: Offer,
}

/// IPC Ack, read by Epoch 1 as `L0Response::ControlHelloAck`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcHelloAck {
    pub kind: ControlHelloAckTag,
    pub plane: String,
    pub epoch: u32,
    #[serde(default)]
    pub pid: u32,
    /// Stable `NodeId` of the answering daemon.
    pub node_id: String,
    #[serde(flatten)]
    pub offer: Offer,
    pub session: Session,
}

/// Mesh Hello, read by Epoch 1 as `MeshFrame::Hello`. Never carries a join token: a
/// cross-epoch probe must not leak pairing material, so the token follows the Ack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshHello {
    #[serde(rename = "type")]
    pub tag: HelloTag,
    pub plane: String,
    pub epoch: u32,
    /// Always [`LEGACY_PROTOCOL_VERSION`]; required by Epoch 1 readers.
    #[serde(default)]
    pub protocol_version: u32,
    /// Stable `NodeId` of the dialer.
    pub node_id: String,
    /// Mirrors `app_version`; required by Epoch 1 readers.
    #[serde(default)]
    pub daemon_version: String,
    pub mesh_addr: String,
    #[serde(flatten)]
    pub offer: Offer,
}

/// Mesh Ack, read by Epoch 1 as `MeshFrame::HelloAck`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshHelloAck {
    #[serde(rename = "type")]
    pub tag: HelloAckTag,
    pub plane: String,
    pub epoch: u32,
    /// Always [`LEGACY_PROTOCOL_VERSION`]; required by Epoch 1 readers.
    #[serde(default)]
    pub protocol_version: u32,
    /// Stable `NodeId` of the listener.
    pub node_id: String,
    #[serde(flatten)]
    pub offer: Offer,
    pub session: Session,
}

/// Runner Hello (daemon -> runner), read by Epoch 1 as `RunnerRequest::Hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerHello {
    #[serde(rename = "type")]
    pub tag: HelloTag,
    pub plane: String,
    pub epoch: u32,
    /// Always [`LEGACY_PROTOCOL_VERSION`]; required by Epoch 1 readers.
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(flatten)]
    pub offer: Offer,
}

/// Runner Ack, read by Epoch 1 as `RunnerResponse::HelloAck` (`kind` + `data`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerHelloAck {
    pub kind: HelloAckTag,
    pub data: RunnerHelloAckData,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnerHelloAckData {
    pub plane: String,
    pub epoch: u32,
    /// Always [`LEGACY_PROTOCOL_VERSION`]; required by Epoch 1 readers.
    #[serde(default)]
    pub protocol_version: u32,
    pub runner_id: String,
    #[serde(flatten)]
    pub offer: Offer,
    pub session: Session,
}

impl IpcHello {
    pub fn new(pid: u32, offer: Offer) -> Self {
        Self {
            plane: PLANE.into(),
            epoch: EPOCH,
            request: IpcHelloRequest {
                tag: ControlHelloTag::Tag,
                pid,
                offer,
            },
        }
    }
}

impl IpcHelloAck {
    pub fn new(pid: u32, node_id: impl Into<String>, offer: Offer, session: Session) -> Self {
        Self {
            kind: ControlHelloAckTag::Tag,
            plane: PLANE.into(),
            epoch: EPOCH,
            pid,
            node_id: node_id.into(),
            offer,
            session,
        }
    }
}

impl MeshHello {
    pub fn new(node_id: impl Into<String>, mesh_addr: impl Into<String>, offer: Offer) -> Self {
        Self {
            tag: HelloTag::Tag,
            plane: PLANE.into(),
            epoch: EPOCH,
            protocol_version: LEGACY_PROTOCOL_VERSION,
            node_id: node_id.into(),
            daemon_version: offer.app_version.clone(),
            mesh_addr: mesh_addr.into(),
            offer,
        }
    }
}

impl MeshHelloAck {
    pub fn new(node_id: impl Into<String>, offer: Offer, session: Session) -> Self {
        Self {
            tag: HelloAckTag::Tag,
            plane: PLANE.into(),
            epoch: EPOCH,
            protocol_version: LEGACY_PROTOCOL_VERSION,
            node_id: node_id.into(),
            offer,
            session,
        }
    }
}

impl RunnerHello {
    pub fn new(offer: Offer) -> Self {
        Self {
            tag: HelloTag::Tag,
            plane: PLANE.into(),
            epoch: EPOCH,
            protocol_version: LEGACY_PROTOCOL_VERSION,
            offer,
        }
    }
}

impl RunnerHelloAck {
    pub fn new(runner_id: impl Into<String>, offer: Offer, session: Session) -> Self {
        Self {
            kind: HelloAckTag::Tag,
            data: RunnerHelloAckData {
                plane: PLANE.into(),
                epoch: EPOCH,
                protocol_version: LEGACY_PROTOCOL_VERSION,
                runner_id: runner_id.into(),
                offer,
                session,
            },
        }
    }
}

/// A Hello or Ack of one path.
pub trait HelloMessage: Serialize + DeserializeOwned {
    const PATH: HelloPath;
    /// JSON pointer of the object holding `app_version`.
    const BODY: &'static str;
    /// JSON pointer of the object holding the canonical `epoch`. `epoch` anywhere else in
    /// the message objects (top level or [`Self::BODY`]) makes the Hello ambiguous.
    const EPOCH_AT: &'static str = "";

    fn offer(&self) -> &Offer;

    fn plane(&self) -> &str;

    /// Path-specific checks after the epoch and shape are known to be right.
    fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

impl HelloMessage for IpcHello {
    const PATH: HelloPath = HelloPath::Ipc;
    const BODY: &'static str = "/request";
    fn plane(&self) -> &str {
        &self.plane
    }
    fn offer(&self) -> &Offer {
        &self.request.offer
    }
}

impl HelloMessage for IpcHelloAck {
    const PATH: HelloPath = HelloPath::Ipc;
    const BODY: &'static str = "";
    fn plane(&self) -> &str {
        &self.plane
    }
    fn offer(&self) -> &Offer {
        &self.offer
    }
    fn validate(&self) -> Result<(), String> {
        non_empty("node_id", &self.node_id)
    }
}

impl HelloMessage for MeshHello {
    const PATH: HelloPath = HelloPath::Mesh;
    const BODY: &'static str = "";
    fn plane(&self) -> &str {
        &self.plane
    }
    fn offer(&self) -> &Offer {
        &self.offer
    }
    fn validate(&self) -> Result<(), String> {
        non_empty("node_id", &self.node_id)
    }
}

impl HelloMessage for MeshHelloAck {
    const PATH: HelloPath = HelloPath::Mesh;
    const BODY: &'static str = "";
    fn plane(&self) -> &str {
        &self.plane
    }
    fn offer(&self) -> &Offer {
        &self.offer
    }
    fn validate(&self) -> Result<(), String> {
        non_empty("node_id", &self.node_id)
    }
}

impl HelloMessage for RunnerHello {
    const PATH: HelloPath = HelloPath::Runner;
    const BODY: &'static str = "";
    fn plane(&self) -> &str {
        &self.plane
    }
    fn offer(&self) -> &Offer {
        &self.offer
    }
}

impl HelloMessage for RunnerHelloAck {
    const PATH: HelloPath = HelloPath::Runner;
    const BODY: &'static str = "/data";
    const EPOCH_AT: &'static str = "/data";
    fn plane(&self) -> &str {
        &self.data.plane
    }
    fn offer(&self) -> &Offer {
        &self.data.offer
    }
    fn validate(&self) -> Result<(), String> {
        non_empty("runner_id", &self.data.runner_id)
    }
}

fn non_empty(field: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        Err(format!("`{field}` is empty"))
    } else {
        Ok(())
    }
}

/// Why a first frame was classified as Foreign (another epoch, or not Teammate at all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignReason {
    /// Length prefix of 0 or above [`HELLO_MAX_LEN`].
    InvalidLength,
    /// Payload is not UTF-8 JSON.
    NotJson,
    /// No numeric `epoch` (Epoch 0).
    MissingEpoch,
    /// `epoch` is present but not [`EPOCH`].
    EpochMismatch,
}

impl ForeignReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidLength => "invalid_length",
            Self::NotJson => "not_json",
            Self::MissingEpoch => "missing_epoch",
            Self::EpochMismatch => "epoch_mismatch",
        }
    }
}

/// A peer of another epoch. Terminal for the connection; the only offered action is an
/// SSH reinstall (Mesh) or the incompatible-daemon notice (local).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignPeer {
    /// Reported epoch; `0` when missing.
    pub epoch: u32,
    /// Reported application version, when the frame carried one.
    pub app_version: Option<String>,
    pub reason: ForeignReason,
}

/// Hello/Ack failure. [`HelloError::code`] is a stable machine-readable string.
#[derive(Debug, thiserror::Error)]
pub enum HelloError {
    #[error("foreign peer (epoch {}, {}): {}", .0.epoch, .0.reason.code(), .0.app_version.as_deref().unwrap_or("unknown version"))]
    Foreign(ForeignPeer),
    #[error("invalid Epoch 2 hello: {reason}")]
    Invalid { reason: String },
    #[error("peer rejected the hello: {message}")]
    Rejected { message: String },
    #[error("no common L0 version (local {local:?}, peer {peer:?})")]
    NoCommonL0 {
        local: Option<(u32, u32)>,
        peer: Option<(u32, u32)>,
    },
    #[error("hello exceeds the {HELLO_MAX_LEN} byte limit (at least {len} bytes)")]
    TooLarge { len: usize },
    #[error("truncated hello: stream ended after {have} of {need} bytes")]
    Truncated { have: usize, need: usize },
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl HelloError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Foreign(_) => "foreign",
            Self::Invalid { .. } => "invalid_hello",
            Self::Rejected { .. } => "rejected",
            Self::NoCommonL0 { .. } => "no_common_l0",
            Self::TooLarge { .. } => "hello_too_large",
            Self::Truncated { .. } => "hello_truncated",
            Self::Io(_) => "io",
        }
    }

    /// The peer is of another epoch (as opposed to a transport or same-epoch failure).
    pub fn foreign(&self) -> Option<&ForeignPeer> {
        match self {
            Self::Foreign(peer) => Some(peer),
            _ => None,
        }
    }

    /// Whether a responder should answer with [`rejection_frame`] before closing. Transport
    /// failures and an outright rejection get no reply.
    pub fn warrants_rejection(&self) -> bool {
        matches!(
            self,
            Self::Foreign(_) | Self::Invalid { .. } | Self::NoCommonL0 { .. }
        )
    }
}

fn foreign(epoch: u32, app_version: Option<String>, reason: ForeignReason) -> HelloError {
    HelloError::Foreign(ForeignPeer {
        epoch,
        app_version,
        reason,
    })
}

/// Validates a Hello length prefix before anything is allocated.
pub fn hello_len(prefix: [u8; HELLO_LEN_PREFIX]) -> Result<usize, HelloError> {
    let len = u32::from_be_bytes(prefix);
    if len == 0 || len > HELLO_MAX_LEN {
        return Err(foreign(0, None, ForeignReason::InvalidLength));
    }
    Ok(len as usize)
}

/// Reads one length-prefixed Hello/Ack payload, never more than [`HELLO_MAX_LEN`] bytes.
/// The caller bounds the wait with a short deadline on the transport.
pub fn read_hello<R: Read>(reader: &mut R) -> Result<Vec<u8>, HelloError> {
    let mut prefix = [0u8; HELLO_LEN_PREFIX];
    let got = read_full(reader, &mut prefix)?;
    if got < HELLO_LEN_PREFIX {
        return Err(HelloError::Truncated {
            have: got,
            need: HELLO_LEN_PREFIX,
        });
    }
    let len = hello_len(prefix)?;
    let mut payload = vec![0u8; len];
    let got = read_full(reader, &mut payload)?;
    if got < len {
        return Err(HelloError::Truncated {
            have: HELLO_LEN_PREFIX + got,
            need: HELLO_LEN_PREFIX + len,
        });
    }
    Ok(payload)
}

/// Buffer that refuses to grow past the Hello limit, so an oversized message stops
/// during serialization instead of after it.
struct BoundedHello {
    frame: Vec<u8>,
    overflow: Option<usize>,
}

impl Write for BoundedHello {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let len = self.frame.len() - HELLO_LEN_PREFIX + data.len();
        if len > HELLO_MAX_LEN as usize {
            self.overflow = Some(len);
            return Err(io::Error::other("hello too large"));
        }
        self.frame.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serializes `message` as `u32be length | JSON`, never buffering more than
/// [`HELLO_MAX_LEN`] bytes of JSON.
pub fn encode_hello<T: Serialize>(message: &T) -> Result<Vec<u8>, HelloError> {
    let mut out = BoundedHello {
        frame: vec![0; HELLO_LEN_PREFIX],
        overflow: None,
    };
    if let Err(e) = serde_json::to_writer(&mut out, message) {
        return Err(match out.overflow {
            Some(len) => HelloError::TooLarge { len },
            None => HelloError::Invalid {
                reason: e.to_string(),
            },
        });
    }
    let len = (out.frame.len() - HELLO_LEN_PREFIX) as u32;
    out.frame[..HELLO_LEN_PREFIX].copy_from_slice(&len.to_be_bytes());
    Ok(out.frame)
}

/// Accepts any JSON document whose objects have unique keys. `serde_json::Value` keeps the
/// last of duplicate keys, which would let `{"epoch":1,"epoch":2}` read as Epoch 2.
struct UniqueKeys;

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = UniqueKeys;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON")
            }
            fn visit_bool<E>(self, _: bool) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }
            fn visit_i64<E>(self, _: i64) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }
            fn visit_u64<E>(self, _: u64) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }
            fn visit_f64<E>(self, _: f64) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }
            fn visit_str<E>(self, _: &str) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }
            fn visit_unit<E>(self) -> Result<UniqueKeys, E> {
                Ok(UniqueKeys)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<UniqueKeys, A::Error> {
                while seq.next_element::<UniqueKeys>()?.is_some() {}
                Ok(UniqueKeys)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<UniqueKeys, A::Error> {
                let mut seen = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !seen.insert(key.clone()) {
                        return Err(serde::de::Error::custom(format!("duplicate key {key:?}")));
                    }
                    map.next_value::<UniqueKeys>()?;
                }
                Ok(UniqueKeys)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// Classifies a received Hello/Ack payload. Any epoch other than [`EPOCH`] is Foreign; an
/// Epoch 2 rejection is [`HelloError::Rejected`]; a malformed Epoch 2 message is
/// [`HelloError::Invalid`]. Never probes another encoding.
pub fn decode_hello<T: HelloMessage>(payload: &[u8]) -> Result<T, HelloError> {
    if payload.len() > HELLO_MAX_LEN as usize {
        return Err(foreign(0, None, ForeignReason::InvalidLength));
    }
    let value: Value =
        serde_json::from_slice(payload).map_err(|_| foreign(0, None, ForeignReason::NotJson))?;
    // An Epoch 1 or Epoch 2 rejection has no Ack body, so also look at the top level.
    let body = value.pointer(T::BODY).unwrap_or(&value);
    // Only the canonical location decides the epoch: an Epoch 1 peer is Foreign no matter
    // what else the message carries.
    let epoch = value
        .pointer(T::EPOCH_AT)
        .and_then(|at| at.get("epoch"))
        .and_then(Value::as_u64);
    let app_version = ["app_version", "daemon_version"]
        .iter()
        .find_map(|key| body.get(*key).or_else(|| value.get(*key)))
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    match epoch {
        None => return Err(foreign(0, app_version, ForeignReason::MissingEpoch)),
        Some(epoch) if epoch != u64::from(EPOCH) => {
            let epoch = u32::try_from(epoch).unwrap_or(u32::MAX);
            return Err(foreign(epoch, app_version, ForeignReason::EpochMismatch));
        }
        Some(_) => {}
    }
    if let Err(e) = serde_json::from_slice::<UniqueKeys>(payload) {
        return Err(HelloError::Invalid {
            reason: e.to_string(),
        });
    }
    for at in ["", T::BODY] {
        if at != T::EPOCH_AT
            && value
                .pointer(at)
                .is_some_and(|object| object.get("epoch").is_some())
        {
            return Err(HelloError::Invalid {
                reason: format!(
                    "ambiguous epoch: also set at {at:?}, canonical is {:?}",
                    T::EPOCH_AT
                ),
            });
        }
    }
    if let Some(message) = rejection_message(T::PATH, &value) {
        return Err(HelloError::Rejected { message });
    }
    let message: T = serde_json::from_value(value).map_err(|e| HelloError::Invalid {
        reason: e.to_string(),
    })?;
    if message.plane() != PLANE {
        return Err(HelloError::Invalid {
            reason: format!("plane {:?} is not {PLANE:?}", message.plane()),
        });
    }
    message
        .validate()
        .and_then(|()| message.offer().validate())
        .map_err(|reason| HelloError::Invalid { reason })?;
    Ok(message)
}

/// Epoch-1-readable rejection, answered once before closing a Foreign or invalid first
/// frame (`L0Response::Unsupported`, `MeshFrame::Unsupported`, `RunnerResponse::Unsupported`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejection {
    pub message: String,
    pub epoch: u32,
    #[serde(default)]
    pub app_version: String,
}

#[derive(Serialize, Deserialize)]
struct IpcRejection {
    kind: UnsupportedTag,
    #[serde(flatten)]
    rejection: Rejection,
}

#[derive(Serialize, Deserialize)]
struct MeshRejection {
    #[serde(rename = "type")]
    tag: UnsupportedTag,
    #[serde(flatten)]
    rejection: Rejection,
}

#[derive(Serialize, Deserialize)]
struct RunnerRejection {
    kind: UnsupportedTag,
    data: Rejection,
}

/// The rejection JSON value for `path`.
pub fn rejection(path: HelloPath, app_version: &str, message: &str) -> Value {
    let rejection = Rejection {
        message: message.to_owned(),
        epoch: EPOCH,
        app_version: app_version.to_owned(),
    };
    let value = match path {
        HelloPath::Ipc => serde_json::to_value(IpcRejection {
            kind: UnsupportedTag::Tag,
            rejection,
        }),
        HelloPath::Mesh => serde_json::to_value(MeshRejection {
            tag: UnsupportedTag::Tag,
            rejection,
        }),
        HelloPath::Runner => serde_json::to_value(RunnerRejection {
            kind: UnsupportedTag::Tag,
            data: rejection,
        }),
    };
    value.expect("rejection serializes")
}

/// The rejection as a `u32be length | JSON` frame. `message` is truncated to fit.
pub fn rejection_frame(path: HelloPath, app_version: &str, message: &str) -> Vec<u8> {
    const MAX_TEXT: usize = 1024;
    let clip = |s: &str| -> String {
        let mut end = s.len().min(MAX_TEXT);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s[..end].to_owned()
    };
    encode_hello(&rejection(path, &clip(app_version), &clip(message)))
        .expect("a clipped rejection fits the hello limit")
}

/// Standard message for a Foreign first frame.
pub fn foreign_message(app_version: &str) -> String {
    format!(
        "foreign protocol epoch: this peer speaks Epoch {EPOCH} (Teammate {app_version}); reinstall over SSH"
    )
}

fn rejection_message(path: HelloPath, value: &Value) -> Option<String> {
    let rejection = match path {
        HelloPath::Ipc => {
            serde_json::from_value::<IpcRejection>(value.clone())
                .ok()?
                .rejection
        }
        HelloPath::Mesh => {
            serde_json::from_value::<MeshRejection>(value.clone())
                .ok()?
                .rejection
        }
        HelloPath::Runner => {
            serde_json::from_value::<RunnerRejection>(value.clone())
                .ok()?
                .data
        }
    };
    Some(rejection.message)
}
