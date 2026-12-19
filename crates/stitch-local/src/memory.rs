//! What the OS says is free where the GPU shares the machine's memory
//! (Apple Silicon): one budget for the model, its context and the
//! projector, not a device check and a host check that could each pass
//! while their sum does not (design §2.36).

/// Bytes this process may still allocate, where memory is unified: on
/// iOS and visionOS the app's own limit (`os_proc_available_memory`); on
/// macOS the free, inactive and purgeable pages; `None` elsewhere (a
/// discrete GPU: its own memory is what the fit reads).
pub fn unified_available() -> Option<u64> {
  #[cfg(any(target_os = "ios", target_os = "visionos"))]
  {
    stitch_llama::app_available_memory()
  }
  #[cfg(target_os = "macos")]
  {
    macos()
  }
  #[cfg(not(any(target_os = "ios", target_os = "visionos", target_os = "macos")))]
  {
    None
  }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, deprecated)]
fn macos() -> Option<u64> {
  // SAFETY: host_statistics64 fills a vm_statistics64 of the count given.
  unsafe {
    let mut stats: libc::vm_statistics64 = std::mem::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let rc = libc::host_statistics64(
      libc::mach_host_self(),
      libc::HOST_VM_INFO64,
      &mut stats as *mut libc::vm_statistics64 as *mut libc::integer_t,
      &mut count,
    );
    if rc != 0 {
      return None;
    }
    let page = libc::vm_page_size as u64;
    let pages = u64::from(stats.free_count)
      + u64::from(stats.inactive_count)
      + u64::from(stats.purgeable_count);
    Some(pages * page)
  }
}
