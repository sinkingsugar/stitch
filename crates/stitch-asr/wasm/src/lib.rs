//! WebAssembly entry point for TinyASR in Stitch's web client.
//!
//! Exports TinyASR's C API (`tinyasr_*`, `tinylid_*`) plus 16-byte aligned
//! allocator functions for JavaScript to pass model bytes and audio buffers.
#![allow(unsafe_code)]

pub use tinyasr;

/// Allocates `n` bytes aligned to 16 bytes (for f32 PCM and model files).
#[unsafe(no_mangle)]
pub extern "C" fn tinyasr_alloc(n: usize) -> *mut u8 {
  let l = core::alloc::Layout::from_size_align(n.max(1), 16).unwrap();
  // SAFETY: layout has nonzero size and power-of-two alignment.
  unsafe { std::alloc::alloc(l) }
}

/// Frees a buffer previously returned by [`tinyasr_alloc`].
///
/// # Safety
/// `p` must have been returned by `tinyasr_alloc(n)` and not yet freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tinyasr_dealloc(p: *mut u8, n: usize) {
  let l = core::alloc::Layout::from_size_align(n.max(1), 16).unwrap();
  unsafe { std::alloc::dealloc(p, l) }
}

#[link(wasm_import_module = "env")]
unsafe extern "C" {
  /// Monotonic clock in seconds supplied by the JS host (`performance.now() / 1000`).
  fn now() -> f64;
}

extern "C" fn clock() -> f64 {
  // SAFETY: plain imported JS function with no pointers or aliasing.
  unsafe { now() }
}

/// Clock callback function pointer for `tinyasr_session_new`.
#[unsafe(no_mangle)]
pub extern "C" fn tinyasr_clock() -> extern "C" fn() -> f64 {
  clock
}
