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

/// Header-only forecast for an app-owned single GGUF and optional projector.
#[derive(Debug)]
pub struct Estimate {
  pub context: u32,
  pub training_context: u32,
  pub weights_bytes: u64,
  pub projector_bytes: u64,
  pub kv_bytes: u64,
  pub safety_bytes: u64,
  pub required_bytes: u64,
  pub available_bytes: u64,
  pub fits: bool,
}

pub fn estimate(
  model: &std::path::Path,
  projector: Option<&std::path::Path>,
  requested: u32,
) -> Result<Estimate, String> {
  let h = crate::gguf::read(model).map_err(|e| e.to_string())?;
  let size = |p: &std::path::Path| p.metadata().map(|m| m.len()).map_err(|e| e.to_string());
  let weights = size(model)?;
  let proj = projector.map(size).transpose()?.unwrap_or(0);
  fit(
    &h,
    weights,
    proj,
    requested,
    unified_available().unwrap_or(0),
  )
}

fn fit(
  h: &crate::gguf::Header,
  weights: u64,
  proj: u64,
  requested: u32,
  available: u64,
) -> Result<Estimate, String> {
  const MAX: u32 = 4 << 20;
  if requested != 0 && !(512..=MAX).contains(&requested) {
    return Err("Context must be Auto or 512 to 4M tokens".into());
  }
  let training_context = h.context_length.unwrap_or(0).min(u32::MAX.into()) as u32;
  let limit = if training_context == 0 {
    if requested == 0 {
      crate::manifest::DEFAULT_CONTEXT
    } else {
      requested
    }
  } else {
    training_context.min(MAX)
  };
  if limit < 512 {
    return Err("Training context too small".into());
  }
  let arch = h.architecture.as_deref().unwrap_or_default();
  let field = |key: &str| {
    h.values
      .get(&format!("{arch}.{key}"))
      .and_then(|v| v.parse::<u64>().ok())
      .filter(|v| *v > 0)
  };
  // Both caches are f16. Charge all layers at full length even for SWA.
  let heads = field("attention.head_count");
  let dim = field("embedding_length")
    .zip(heads)
    .map(|(d, n)| d.div_ceil(n));
  let key = field("attention.key_length").or(dim);
  let value = field("attention.value_length").or(key);
  let per_token = match (
    field("block_count"),
    field("attention.head_count_kv").or(heads),
    key,
    value,
  ) {
    (Some(l), Some(n), Some(k), Some(v)) => l
      .saturating_mul(n)
      .saturating_mul(k.saturating_add(v))
      .saturating_mul(2),
    _ => 512 << 10,
  };
  let safety_bytes = if proj > 0 {
    2048u64 << 20
  } else {
    1536u64 << 20
  };
  let base = weights.saturating_add(proj).saturating_add(safety_bytes);
  let affordable = available.saturating_sub(base) / per_token;
  let context = if requested == 0 {
    (affordable.min(limit.into()) as u32 / 256 * 256).max(512)
  } else {
    requested.min(limit)
  };
  let kv_bytes = per_token.saturating_mul(u64::from(context.next_multiple_of(256)));
  let required_bytes = base.saturating_add(kv_bytes);
  Ok(Estimate {
    context,
    training_context,
    weights_bytes: weights,
    projector_bytes: proj,
    kv_bytes,
    safety_bytes,
    required_bytes,
    available_bytes: available,
    fits: required_bytes < u64::MAX && required_bytes <= available,
  })
}

#[test]
fn auto_fits_gqa_and_projector_and_refuses_pressure() {
  let mut h = crate::gguf::Header {
    architecture: Some("x".into()),
    context_length: Some(131072),
    ..Default::default()
  };
  for (key, n) in [
    ("block_count", 16),
    ("attention.head_count", 16),
    ("attention.head_count_kv", 4),
    ("embedding_length", 2048),
  ] {
    h.values.insert(format!("x.{key}"), n.to_string());
  }
  let budget = (2048 + 1024 + 256 + 512) << 20;
  let estimate = |c, b| fit(&h, 1024 << 20, 256 << 20, c, b).unwrap();
  let e = estimate(0, budget);
  assert!(e.fits);
  assert_eq!(e.context, 16384);
  assert_eq!(e.kv_bytes, 512 << 20);
  assert!(!estimate(16384, budget - 1).fits);
  assert!(!estimate(0, 0).fits);
  assert_eq!(estimate(0, 16 << 30).context, 131072);
  assert_eq!(estimate(200000, 16 << 30).context, 131072);
  assert_eq!(estimate(12345, budget).context, 12345);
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
