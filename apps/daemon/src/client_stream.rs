//! A local client connection that can be watched for disconnect while a long request is
//! pending, without losing any bytes the client sends meanwhile.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

/// Pipelined bytes buffered while watching for disconnect are capped; past this the
/// connection is simply not watched any more (it is evidently alive).
const MAX_PROBED: usize = 1 << 20;

/// Wraps a client stream; bytes read by [`PrefixedStream::watch_disconnect`] are replayed
/// before any further read, so frames pipelined during a long request are never lost.
pub(crate) struct PrefixedStream<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> PrefixedStream<S> {
    pub(crate) fn new(inner: S) -> Self {
        Self {
            prefix: Vec::new(),
            pos: 0,
            inner,
        }
    }

    /// Resolves once the peer closed (EOF) or the connection broke; never if the peer stays
    /// connected. Bytes it sends meanwhile are kept for the following reads. Cancel safe.
    pub(crate) async fn watch_disconnect(&mut self) {
        loop {
            if self.prefix.len() >= MAX_PROBED {
                return std::future::pending().await;
            }
            if self.pos == self.prefix.len() {
                self.prefix.clear();
                self.pos = 0;
            }
            let mut chunk = [0u8; 4096];
            let want = chunk.len().min(MAX_PROBED - self.prefix.len());
            match self.inner.read(&mut chunk[..want]).await {
                Ok(0) | Err(_) => return,
                Ok(n) => self.prefix.extend_from_slice(&chunk[..n]),
            }
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.pos < this.prefix.len() {
            let n = (this.prefix.len() - this.pos).min(buf.remaining());
            buf.put_slice(&this.prefix[this.pos..this.pos + n]);
            this.pos += n;
            if this.pos == this.prefix.len() {
                this.prefix.clear();
                this.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}
