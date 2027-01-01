//! Epoch 2 layered frame codec (`docs/design/EPOCH2.md` §2).
//!
//! Every frame after the L0 Hello/Ack uses one layout:
//!
//! ```text
//! u32be frame_len | u8 layer | u32be header_len | header | body
//!                   <--------------- frame_len ---------------->
//! ```
//!
//! The header is L0 JSON or the negotiated layer's Protobuf `Envelope`; the remainder is
//! exactly one body. Every length is validated against the connection's limits before any
//! buffer grows, and a truncated or malformed frame is an error, never an empty request.
//! Decoded headers and bodies are zero-copy slices of one contiguous buffer.

use std::io::{self, Read};

use bytes::{BufMut, Bytes, BytesMut};

/// Bytes of the `frame_len` prefix.
pub const LEN_PREFIX: usize = 4;
/// Bytes counted by `frame_len` before the header: `u8 layer` + `u32be header_len`.
pub const FIXED_LEN: u32 = 5;
/// Full fixed prefix: `frame_len` + `layer` + `header_len`.
pub const PREFIX_LEN: usize = LEN_PREFIX + FIXED_LEN as usize;
/// Hard ceiling for `frame_len`; negotiated limits can only lower it.
pub const MAX_FRAME_LEN: u32 = 16 * 1024 * 1024;
/// Hard ceiling for `header_len`; negotiated limits can only lower it.
pub const MAX_HEADER_LEN: u32 = 64 * 1024;

/// Protocol layer carried in the frame's `layer` byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Layer {
    /// Bootstrap, lifecycle and artifacts; JSON header.
    L0 = 0,
    /// Desktop/CLI <-> local `tmated`.
    L1 = 1,
    /// `tmated` <-> `tmate-runner`.
    L2 = 2,
    /// `tmated` <-> `tmated` Mesh data plane.
    L3 = 3,
}

impl Layer {
    pub const ALL: [Layer; 4] = [Layer::L0, Layer::L1, Layer::L2, Layer::L3];

    pub fn from_byte(byte: u8) -> Option<Self> {
        Self::ALL.get(usize::from(byte)).copied()
    }

    pub fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Size limits for one layer on one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerLimits {
    /// Largest accepted `frame_len` (layer byte + header length + header + body).
    pub max_frame_len: u32,
    /// Largest accepted `header_len`.
    pub max_header_len: u32,
}

impl LayerLimits {
    /// The hard ceilings of §2 (16 MiB frame, 64 KiB header).
    pub const CEILING: LayerLimits = LayerLimits {
        max_frame_len: MAX_FRAME_LEN,
        max_header_len: MAX_HEADER_LEN,
    };

    /// Clamps both limits to the hard ceilings and keeps the header within the frame.
    /// Returns `None` when the result cannot carry even an empty frame.
    pub fn clamped(max_frame_len: u32, max_header_len: u32) -> Option<Self> {
        let max_frame_len = max_frame_len.min(MAX_FRAME_LEN);
        let room = max_frame_len.checked_sub(FIXED_LEN)?;
        Some(Self {
            max_frame_len,
            max_header_len: max_header_len.min(MAX_HEADER_LEN).min(room),
        })
    }

    /// The smaller of two limit sets, field by field.
    pub fn min(self, other: Self) -> Self {
        Self {
            max_frame_len: self.max_frame_len.min(other.max_frame_len),
            max_header_len: self.max_header_len.min(other.max_header_len),
        }
    }
}

/// The layers a connection accepts and their limits; a layer without limits is rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameLimits {
    layers: [Option<LayerLimits>; 4],
}

impl FrameLimits {
    /// No layer allowed.
    pub fn none() -> Self {
        Self::default()
    }

    /// Allows `layer` with `limits` clamped to the hard ceilings. Limits that cannot hold
    /// even an empty frame leave the layer disallowed.
    pub fn with(mut self, layer: Layer, limits: LayerLimits) -> Self {
        self.layers[usize::from(layer.as_byte())] =
            LayerLimits::clamped(limits.max_frame_len, limits.max_header_len);
        self
    }

    pub fn get(&self, layer: Layer) -> Option<LayerLimits> {
        self.layers[usize::from(layer.as_byte())]
    }
}

/// Why a frame was rejected. [`FrameError::code`] is a stable machine-readable string.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("truncated frame: stream ended after {have} of {need} bytes")]
    Truncated { have: usize, need: usize },
    #[error("frame_len {frame_len} is below the {FIXED_LEN}-byte minimum")]
    FrameTooShort { frame_len: u32 },
    #[error("unknown frame layer {layer}")]
    UnknownLayer { layer: u8 },
    #[error("layer {layer:?} was not negotiated on this connection")]
    LayerNotNegotiated { layer: Layer },
    #[error("frame_len {frame_len} exceeds the {max} byte limit for {layer:?}")]
    FrameTooLarge {
        layer: Layer,
        frame_len: u64,
        max: u32,
    },
    #[error("header_len {header_len} exceeds the {max} byte limit for {layer:?}")]
    HeaderTooLarge {
        layer: Layer,
        header_len: u64,
        max: u32,
    },
    #[error("header_len {header_len} exceeds frame_len {frame_len} minus {FIXED_LEN}")]
    HeaderExceedsFrame { header_len: u32, frame_len: u32 },
    #[error("malformed {layer:?} header: {reason}")]
    MalformedHeader { layer: Layer, reason: String },
}

impl FrameError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Truncated { .. } => "truncated",
            Self::FrameTooShort { .. } => "frame_too_short",
            Self::UnknownLayer { .. } => "unknown_layer",
            Self::LayerNotNegotiated { .. } => "layer_not_negotiated",
            Self::FrameTooLarge { .. } => "frame_too_large",
            Self::HeaderTooLarge { .. } => "header_too_large",
            Self::HeaderExceedsFrame { .. } => "header_exceeds_frame",
            Self::MalformedHeader { .. } => "malformed_header",
        }
    }
}

/// Frame read failure: transport error, or a frame the codec rejected.
#[derive(Debug, thiserror::Error)]
pub enum ReadFrameError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
}

/// One decoded frame. `header` and `body` share the received buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub layer: Layer,
    pub header: Bytes,
    pub body: Bytes,
}

impl Frame {
    /// Decodes the Protobuf header (`Envelope`) of an L1/L2/L3 frame.
    pub fn decode_header<M: buffa::Message>(&self) -> Result<M, FrameError> {
        M::decode_from_slice(&self.header).map_err(|e| FrameError::MalformedHeader {
            layer: self.layer,
            reason: e.to_string(),
        })
    }

    /// Appends this frame to `dst`.
    pub fn encode(&self, limits: &FrameLimits, dst: &mut BytesMut) -> Result<(), FrameError> {
        encode_frame(self.layer, &self.header, &self.body, limits, dst)
    }
}

/// Validated fixed prefix of a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Prefix {
    layer: Layer,
    frame_len: u32,
    header_len: u32,
}

impl Prefix {
    fn total_len(self) -> usize {
        LEN_PREFIX + self.frame_len as usize
    }
}

fn parse_prefix(bytes: &[u8; PREFIX_LEN], limits: &FrameLimits) -> Result<Prefix, FrameError> {
    let frame_len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let layer = Layer::from_byte(bytes[4]).ok_or(FrameError::UnknownLayer { layer: bytes[4] })?;
    let header_len = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
    check_lengths(layer, u64::from(frame_len), u64::from(header_len), limits)?;
    Ok(Prefix {
        layer,
        frame_len,
        header_len,
    })
}

/// Shared by decode and encode so both sides enforce identical rules.
fn check_lengths(
    layer: Layer,
    frame_len: u64,
    header_len: u64,
    limits: &FrameLimits,
) -> Result<(), FrameError> {
    let limit = limits
        .get(layer)
        .ok_or(FrameError::LayerNotNegotiated { layer })?;
    if frame_len > u64::from(limit.max_frame_len) {
        return Err(FrameError::FrameTooLarge {
            layer,
            frame_len,
            max: limit.max_frame_len,
        });
    }
    if header_len > u64::from(limit.max_header_len) {
        return Err(FrameError::HeaderTooLarge {
            layer,
            header_len,
            max: limit.max_header_len,
        });
    }
    // Both fit in u32 now: frame_len <= 16 MiB and header_len <= 64 KiB.
    let (frame_len, header_len) = (frame_len as u32, header_len as u32);
    if frame_len < FIXED_LEN {
        return Err(FrameError::FrameTooShort { frame_len });
    }
    if header_len > frame_len - FIXED_LEN {
        return Err(FrameError::HeaderExceedsFrame {
            header_len,
            frame_len,
        });
    }
    Ok(())
}

/// Encodes the 9-byte fixed prefix for a frame whose header and body are written
/// separately (vectored write of `prefix`, `header`, `body` without copying the body).
pub fn encode_prefix(
    layer: Layer,
    header_len: usize,
    body_len: usize,
    limits: &FrameLimits,
) -> Result<[u8; PREFIX_LEN], FrameError> {
    let header_len = header_len as u64;
    let frame_len = u64::from(FIXED_LEN)
        .saturating_add(header_len)
        .saturating_add(body_len as u64);
    check_lengths(layer, frame_len, header_len, limits)?;
    let mut prefix = [0u8; PREFIX_LEN];
    prefix[..4].copy_from_slice(&(frame_len as u32).to_be_bytes());
    prefix[4] = layer.as_byte();
    prefix[5..].copy_from_slice(&(header_len as u32).to_be_bytes());
    Ok(prefix)
}

/// Appends one frame with an already-encoded header to `dst`. On error `dst` is unchanged.
pub fn encode_frame(
    layer: Layer,
    header: &[u8],
    body: &[u8],
    limits: &FrameLimits,
    dst: &mut BytesMut,
) -> Result<(), FrameError> {
    let prefix = encode_prefix(layer, header.len(), body.len(), limits)?;
    dst.reserve(PREFIX_LEN + header.len() + body.len());
    dst.put_slice(&prefix);
    dst.put_slice(header);
    dst.put_slice(body);
    Ok(())
}

/// Appends one frame to `dst`, serializing the Protobuf `header` exactly once, straight
/// into `dst`, and only if it fits the layer's header limit. On error `dst` is unchanged.
pub fn encode_message_frame<M: buffa::Message>(
    layer: Layer,
    header: &M,
    body: &[u8],
    limits: &FrameLimits,
    dst: &mut BytesMut,
) -> Result<(), FrameError> {
    let limit = limits
        .get(layer)
        .ok_or(FrameError::LayerNotNegotiated { layer })?;
    let start = dst.len();
    dst.put_bytes(0, PREFIX_LEN);
    let header_len = match header.try_encode_bounded(limit.max_header_len, dst) {
        Ok(len) => len as usize,
        Err(e) => {
            dst.truncate(start);
            let header_len = match e {
                buffa::EncodeError::ExceedsBudget { len, .. } => u64::from(len),
                // Over the 2 GiB protobuf limit or otherwise unencodable.
                _ => u64::MAX,
            };
            return Err(FrameError::HeaderTooLarge {
                layer,
                header_len,
                max: limit.max_header_len,
            });
        }
    };
    match encode_prefix(layer, header_len, body.len(), limits) {
        Ok(prefix) => {
            dst[start..start + PREFIX_LEN].copy_from_slice(&prefix);
            dst.put_slice(body);
            Ok(())
        }
        Err(e) => {
            dst.truncate(start);
            Err(e)
        }
    }
}

/// Incremental decoder over a growing receive buffer (for async transports).
#[derive(Debug, Clone)]
pub struct FrameDecoder {
    limits: FrameLimits,
}

impl FrameDecoder {
    pub fn new(limits: FrameLimits) -> Self {
        Self { limits }
    }

    pub fn limits(&self) -> &FrameLimits {
        &self.limits
    }

    /// Replaces the limits, e.g. once a session is negotiated. Applies to the next frame.
    pub fn set_limits(&mut self, limits: FrameLimits) {
        self.limits = limits;
    }

    /// Takes one complete frame off the front of `src`, or returns `Ok(None)` when more
    /// bytes are needed. The prefix is validated as soon as it arrives, and `src` is only
    /// grown (reserved) to the validated frame size.
    pub fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        let Some(prefix_bytes) = src.get(..PREFIX_LEN) else {
            return Ok(None);
        };
        let prefix = parse_prefix(
            prefix_bytes.try_into().expect("slice is PREFIX_LEN long"),
            &self.limits,
        )?;
        let total = prefix.total_len();
        if src.len() < total {
            src.reserve(total - src.len());
            return Ok(None);
        }
        Ok(Some(split_frame(prefix, src.split_to(total).freeze())))
    }

    /// Call at end of stream: leftover bytes mean the peer sent a truncated frame.
    pub fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
        match self.decode(src)? {
            Some(frame) => Ok(Some(frame)),
            None if src.is_empty() => Ok(None),
            None => {
                let need = match src.get(..PREFIX_LEN) {
                    Some(bytes) => parse_prefix(
                        bytes.try_into().expect("slice is PREFIX_LEN long"),
                        &self.limits,
                    )?
                    .total_len(),
                    None => PREFIX_LEN,
                };
                Err(FrameError::Truncated {
                    have: src.len(),
                    need,
                })
            }
        }
    }
}

fn split_frame(prefix: Prefix, mut frame: Bytes) -> Frame {
    let _ = frame.split_to(PREFIX_LEN);
    let header = frame.split_to(prefix.header_len as usize);
    Frame {
        layer: prefix.layer,
        header,
        body: frame,
    }
}

/// Blocking read of one frame. `Ok(None)` is a clean end of stream before any byte of a
/// frame; an end of stream inside a frame is [`FrameError::Truncated`].
pub fn read_frame<R: Read>(
    reader: &mut R,
    limits: &FrameLimits,
) -> Result<Option<Frame>, ReadFrameError> {
    let mut prefix_bytes = [0u8; PREFIX_LEN];
    let got = read_full(reader, &mut prefix_bytes)?;
    if got == 0 {
        return Ok(None);
    }
    if got < PREFIX_LEN {
        return Err(FrameError::Truncated {
            have: got,
            need: PREFIX_LEN,
        }
        .into());
    }
    let prefix = parse_prefix(&prefix_bytes, limits)?;
    let total = prefix.total_len();
    let mut buf = BytesMut::with_capacity(total);
    buf.put_slice(&prefix_bytes);
    buf.resize(total, 0);
    let got = read_full(reader, &mut buf[PREFIX_LEN..])?;
    if got < total - PREFIX_LEN {
        return Err(FrameError::Truncated {
            have: PREFIX_LEN + got,
            need: total,
        }
        .into());
    }
    Ok(Some(split_frame(prefix, buf.freeze())))
}

/// Reads until `buf` is full or the stream ends; returns the bytes read.
pub(crate) fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}
