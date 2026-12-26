//! A connection closed so that its last answer arrives.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// How long what the client still sends is read once the server is done.
const LINGER: Duration = Duration::from_secs(2);

/// `inner`, whose shutdown says it sends no more, then reads and drops what
/// the client still sends, until the client closes or `LINGER` passed. A
/// request refused before its body was read left it unread, and a socket
/// closed so is reset: the client, still sending, got "connection reset"
/// in place of the refusal.
pub(crate) struct Linger<S> {
  inner: S,
  until: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> Linger<S> {
  pub(crate) fn new(inner: S) -> Self {
    Linger { inner, until: None }
  }
}

impl<S: AsyncRead + Unpin> AsyncRead for Linger<S> {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
  ) -> Poll<io::Result<()>> {
    Pin::new(&mut self.inner).poll_read(cx, buf)
  }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Linger<S> {
  fn poll_write(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    buf: &[u8],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut self.inner).poll_write(cx, buf)
  }

  fn poll_write_vectored(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    bufs: &[io::IoSlice<'_>],
  ) -> Poll<io::Result<usize>> {
    Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
  }

  fn is_write_vectored(&self) -> bool {
    self.inner.is_write_vectored()
  }

  fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Pin::new(&mut self.inner).poll_flush(cx)
  }

  fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    let this = &mut *self;
    if this.until.is_none() {
      ready!(Pin::new(&mut this.inner).poll_shutdown(cx))?;
    }
    let until = this
      .until
      .get_or_insert_with(|| Box::pin(tokio::time::sleep(LINGER)));
    let mut sink = [0u8; 8 * 1024];
    // A client that never stops sending is not read past `LINGER`: the
    // clock is looked at first, each time.
    loop {
      if until.as_mut().poll(cx).is_ready() {
        return Poll::Ready(Ok(()));
      }
      let mut buf = ReadBuf::new(&mut sink);
      match ready!(Pin::new(&mut this.inner).poll_read(cx, &mut buf)) {
        Ok(()) if !buf.filled().is_empty() => {}
        // It closed, or is gone: nothing more to wait for.
        _ => return Poll::Ready(Ok(())),
      }
    }
  }
}
