//! TinyASR model proxy & disk cache for the built-in web client:
//! `GET /_stitch/asr/models/<file>` serves gzip-compressed TinyASR models
//! (`*.tzf.gz`, `silero_vad.onnx.gz`, `tinylid.bin.gz`, `tinypar.tpar.gz`)
//! from `<data_dir>/asr/`, downloading from Hugging Face on first use so the
//! browser fetches models from `'self'` with no CORS or third-party requests
//! and shares one cache on disk with the node.

use std::sync::Arc;

use super::serve::Response;
use crate::node::Shared;

const PREFIX: &str = "/_stitch/asr/models/";

pub(crate) fn is_asr_path(path: &str) -> bool {
  path.starts_with(PREFIX)
}

fn refused(status: u16, why: &str) -> Response {
  Response::text(status, why).header("X-Content-Type-Options", "nosniff")
}

pub(crate) async fn serve(
  s: &Arc<Shared>,
  name: &str,
  expected_origin: &str,
  method: &str,
  path: &str,
  origin: Option<&str>,
  site: Option<&str>,
) -> Response {
  if !super::ws::is_client_host(s, name)
    || origin.is_some_and(|o| o != expected_origin)
    || site.is_some_and(|f| f != "same-origin")
  {
    return refused(403, "the node's speech models are for the web client alone");
  }
  if method != "GET" && method != "HEAD" {
    return refused(405, "GET only");
  }
  let clean = path.split('?').next().unwrap_or(path);
  let Some(file) = clean.strip_prefix(PREFIX) else {
    return refused(404, "not found");
  };
  if file.is_empty()
    || file.contains('/')
    || file.contains('\\')
    || !stitch_asr::is_allowed_model_file(file)
  {
    return refused(404, "unknown speech model");
  }

  let store = stitch_asr::AsrStore::new(s.data.join("asr"));
  match store.ensure_compressed_file(file).await {
    Ok(cached) => match tokio::fs::read(&cached).await {
      Ok(bytes) => {
        let body = if method == "HEAD" { Vec::new() } else { bytes };
        Response::new(200, "application/gzip", body)
          .header("X-Content-Type-Options", "nosniff")
          .header("Cache-Control", "private, max-age=31536000, immutable")
          .header("Cross-Origin-Resource-Policy", "same-origin")
      }
      Err(e) => refused(500, &format!("read cached speech model: {e}")),
    },
    Err(e) => refused(502, &format!("fetch speech model: {e}")),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn detects_asr_paths() {
    assert!(is_asr_path("/_stitch/asr/models/en-ru-uk.tzf.gz"));
    assert!(is_asr_path("/_stitch/asr/models/silero_vad.onnx.gz"));
    assert!(!is_asr_path("/_stitch/asr/other"));
    assert!(!is_asr_path("/_stitch/blob/abc"));
  }
}
