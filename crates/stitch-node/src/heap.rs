//! Large futures kept off the stack.

use std::pin::Pin;

/// The future `make` returns, on the heap. A future awaited in place, or
/// boxed where it is awaited (`Box::pin(f())`), takes its size on the stack
/// of who awaits it, for as long as that polls it; a debug build adds a few
/// copies. A turn in a room nested ten of them, and came within a few
/// hundred KiB of a worker thread's 2 MiB, or past them. Made in here, it is
/// on the stack only while it is made.
#[inline(never)]
pub(crate) fn on_heap<F: Future>(make: impl FnOnce() -> F) -> Pin<Box<F>> {
  Box::pin(make())
}
