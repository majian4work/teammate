//! Async transport helpers for Epoch 2 connections (`docs/design/EPOCH2.md` §2, §8):
//! reading the L0 Hello and layered frames from a tokio stream, and encoding a frame
//! whose header and body are both Protobuf in one serialization pass.

use buffa::{EncodeError, Message};
use bytes::{BufMut, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::frame::{
    FIXED_LEN, Frame, FrameDecoder, FrameError, FrameLimits, Layer, PREFIX_LEN, ReadFrameError,
    encode_prefix,
};
use super::hello::{HELLO_LEN_PREFIX, HelloError, hello_len};

/// Appends one frame to `dst`, serializing the Protobuf `header` and `body` exactly once,
/// straight into `dst`, and only if each fits the layer's limits. On error `dst` is
/// unchanged.
pub fn encode_protobuf_frame<H: Message, B: Message>(
    layer: Layer,
    header: &H,
    body: &B,
    limits: &FrameLimits,
    dst: &mut BytesMut,
) -> Result<(), FrameError> {
    let limit = limits
        .get(layer)
        .ok_or(FrameError::LayerNotNegotiated { layer })?;
    let start = dst.len();
    dst.put_bytes(0, PREFIX_LEN);
    let over = |e: EncodeError| match e {
        EncodeError::ExceedsBudget { len, .. } => u64::from(len),
        _ => u64::MAX,
    };
    let header_len = match header.try_encode_bounded(limit.max_header_len, dst) {
        Ok(len) => len,
        Err(e) => {
            dst.truncate(start);
            return Err(FrameError::HeaderTooLarge {
                layer,
                header_len: over(e),
                max: limit.max_header_len,
            });
        }
    };
    let room = limit
        .max_frame_len
        .saturating_sub(FIXED_LEN)
        .saturating_sub(header_len);
    let body_len = match body.try_encode_bounded(room, dst) {
        Ok(len) => len,
        Err(e) => {
            dst.truncate(start);
            return Err(FrameError::FrameTooLarge {
                layer,
                frame_len: over(e).saturating_add(u64::from(FIXED_LEN + header_len)),
                max: limit.max_frame_len,
            });
        }
    };
    match encode_prefix(layer, header_len as usize, body_len as usize, limits) {
        Ok(prefix) => {
            dst[start..start + PREFIX_LEN].copy_from_slice(&prefix);
            Ok(())
        }
        Err(e) => {
            dst.truncate(start);
            Err(e)
        }
    }
}

/// Reads one length-prefixed Hello/Ack payload, never more than
/// [`super::hello::HELLO_MAX_LEN`] bytes. The caller bounds the wait with a deadline.
pub async fn read_hello_async<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>, HelloError> {
    let mut prefix = [0u8; HELLO_LEN_PREFIX];
    let got = read_full(reader, &mut prefix).await?;
    if got < HELLO_LEN_PREFIX {
        return Err(HelloError::Truncated {
            have: got,
            need: HELLO_LEN_PREFIX,
        });
    }
    let len = hello_len(prefix)?;
    let mut payload = vec![0u8; len];
    let got = read_full(reader, &mut payload).await?;
    if got < len {
        return Err(HelloError::Truncated {
            have: HELLO_LEN_PREFIX + got,
            need: HELLO_LEN_PREFIX + len,
        });
    }
    Ok(payload)
}

async fn read_full<R: AsyncRead + Unpin>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]).await? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Incremental frame reader over an async stream. [`FrameReader::next`] is cancel safe:
/// bytes already read stay buffered when it loses a `tokio::select!`.
#[derive(Debug)]
pub struct FrameReader {
    decoder: FrameDecoder,
    buf: BytesMut,
}

impl FrameReader {
    pub fn new(limits: FrameLimits) -> Self {
        Self {
            decoder: FrameDecoder::new(limits),
            buf: BytesMut::new(),
        }
    }

    /// The next frame, or `Ok(None)` on a clean end of stream between frames.
    pub async fn next<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Frame>, ReadFrameError> {
        loop {
            if let Some(frame) = self.decoder.decode(&mut self.buf)? {
                return Ok(Some(frame));
            }
            if self.buf.capacity() == self.buf.len() {
                self.buf.reserve(PREFIX_LEN.max(8 * 1024));
            }
            if reader.read_buf(&mut self.buf).await? == 0 {
                return Ok(self.decoder.decode_eof(&mut self.buf)?);
            }
        }
    }
}
