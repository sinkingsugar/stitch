//! Downloading and caching TinyASR quantized model files.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use futures_util::StreamExt;

use crate::Error;
use crate::catalog::{is_allowed_model_file, remote_gz_url};

/// Progress callback `(fraction in 0.0..=1.0, stage description)`.
pub type ProgressFn<'a> = &'a (dyn Fn(f64, &str) + Send + Sync);

fn http_client() -> Result<reqwest::Client, Error> {
  let _ = rustls::crypto::ring::default_provider().install_default();
  reqwest::Client::builder()
    .user_agent("stitch-asr/0.1")
    .build()
    .map_err(|e| Error::Download(e.to_string()))
}

/// Ensures the uncompressed model file `<dir>/<bare>` exists on disk, downloading
/// `<base_url>/<bare>.gz` and gunzipping it atomically if missing.
pub async fn ensure_uncompressed(
  dir: &Path,
  base_url: &str,
  file: &str,
  stage: &str,
  progress: Option<ProgressFn<'_>>,
) -> Result<PathBuf, Error> {
  let bare = file.strip_suffix(".gz").unwrap_or(file);
  if !is_allowed_model_file(bare) {
    return Err(Error::InvalidModel(file.to_owned()));
  }
  fs::create_dir_all(dir)?;
  let target = dir.join(bare);
  if is_nonempty(&target) {
    if let Some(cb) = progress {
      cb(1.0, stage);
    }
    return Ok(target);
  }

  // If the compressed `.gz` is already cached locally (e.g. fetched for the web client),
  // gunzip it locally instead of re-downloading.
  let gz_path = dir.join(format!("{bare}.gz"));
  if is_nonempty(&gz_path) {
    gunzip_file_atomic(&gz_path, &target)?;
    if let Some(cb) = progress {
      cb(1.0, stage);
    }
    return Ok(target);
  }

  let url = remote_gz_url(base_url, bare).ok_or_else(|| Error::InvalidModel(file.to_owned()))?;
  let tmp_gz = temp_path(dir, &format!("{bare}.gz"));
  download_to_path(&url, &tmp_gz, stage, progress).await?;

  let res = gunzip_file_atomic(&tmp_gz, &target);
  let _ = fs::remove_file(&tmp_gz);
  res?;
  if let Some(cb) = progress {
    cb(1.0, stage);
  }
  Ok(target)
}

/// Ensures the gzip-compressed model file `<dir>/<bare>.gz` exists on disk for
/// serving directly to the browser web client.
///
/// If `<dir>/<bare>` already exists uncompressed (from native use), compresses it
/// locally once; otherwise downloads `<base_url>/<bare>.gz` atomically.
pub async fn ensure_compressed(dir: &Path, base_url: &str, file: &str) -> Result<PathBuf, Error> {
  let bare = file.strip_suffix(".gz").unwrap_or(file);
  if !is_allowed_model_file(bare) {
    return Err(Error::InvalidModel(file.to_owned()));
  }
  fs::create_dir_all(dir)?;
  let gz_path = dir.join(format!("{bare}.gz"));
  if is_nonempty(&gz_path) {
    return Ok(gz_path);
  }

  let raw_path = dir.join(bare);
  if is_nonempty(&raw_path) {
    gzip_file_atomic(&raw_path, &gz_path)?;
    return Ok(gz_path);
  }

  let url = remote_gz_url(base_url, bare).ok_or_else(|| Error::InvalidModel(file.to_owned()))?;
  let tmp_gz = temp_path(dir, &format!("{bare}.gz"));
  download_to_path(&url, &tmp_gz, bare, None).await?;
  fs::rename(&tmp_gz, &gz_path)?;
  Ok(gz_path)
}

async fn download_to_path(
  url: &str,
  dest: &Path,
  stage: &str,
  progress: Option<ProgressFn<'_>>,
) -> Result<(), Error> {
  if !url.starts_with("https://")
    && !url.starts_with("http://127.0.0.1")
    && !url.starts_with("http://localhost")
  {
    return Err(Error::Download(format!(
      "{url}: models must be downloaded over HTTPS"
    )));
  }
  let client = http_client()?;
  let resp = client
    .get(url)
    .send()
    .await
    .map_err(|e| Error::Download(format!("{url}: {e}")))?;
  if !resp.status().is_success() {
    return Err(Error::Download(format!("{url}: HTTP {}", resp.status())));
  }
  let total = resp.content_length();
  let mut out = File::create(dest)?;
  let mut received: u64 = 0;
  let mut stream = resp.bytes_stream();
  while let Some(chunk) = stream.next().await {
    let bytes = match chunk {
      Ok(b) => b,
      Err(e) => {
        let _ = fs::remove_file(dest);
        return Err(Error::Download(format!("{url}: {e}")));
      }
    };
    if let Err(e) = out.write_all(&bytes) {
      let _ = fs::remove_file(dest);
      return Err(e.into());
    }
    received += bytes.len() as u64;
    if let Some(cb) = progress {
      let frac = total
        .filter(|&t| t > 0)
        .map_or(0.0, |t| (received as f64 / t as f64).clamp(0.0, 0.99));
      cb(frac, stage);
    }
  }
  out.flush()?;
  Ok(())
}

/// Decompresses `src` (if gzip-formatted; otherwise copies verbatim) to `dest` atomically.
pub(crate) fn gunzip_file_atomic(src: &Path, dest: &Path) -> Result<(), Error> {
  let parent = dest.parent().unwrap_or_else(|| Path::new("."));
  let name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("model");
  let tmp = temp_path(parent, name);

  let mut input = File::open(src)?;
  let mut magic = [0u8; 2];
  let n = input.read(&mut magic)?;
  drop(input);

  let res: io::Result<()> = (|| {
    let mut reader = File::open(src)?;
    let mut out = File::create(&tmp)?;
    if n == 2 && magic == [0x1f, 0x8b] {
      let mut dec = GzDecoder::new(reader);
      io::copy(&mut dec, &mut out)?;
    } else {
      io::copy(&mut reader, &mut out)?;
    }
    out.flush()?;
    Ok(())
  })();

  if let Err(e) = res {
    let _ = fs::remove_file(&tmp);
    return Err(e.into());
  }
  fs::rename(&tmp, dest)?;
  Ok(())
}

fn gzip_file_atomic(src: &Path, dest: &Path) -> Result<(), Error> {
  let parent = dest.parent().unwrap_or_else(|| Path::new("."));
  let name = dest
    .file_name()
    .and_then(|s| s.to_str())
    .unwrap_or("model.gz");
  let tmp = temp_path(parent, name);

  let res: io::Result<()> = (|| {
    let mut reader = File::open(src)?;
    let out = File::create(&tmp)?;
    let mut enc = GzEncoder::new(out, Compression::fast());
    io::copy(&mut reader, &mut enc)?;
    let mut out = enc.finish()?;
    out.flush()?;
    Ok(())
  })();

  if let Err(e) = res {
    let _ = fs::remove_file(&tmp);
    return Err(e.into());
  }
  fs::rename(&tmp, dest)?;
  Ok(())
}

fn is_nonempty(p: &Path) -> bool {
  fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn temp_path(dir: &Path, name: &str) -> PathBuf {
  use std::sync::atomic::{AtomicU64, Ordering};
  static SEQ: AtomicU64 = AtomicU64::new(0);
  let n = SEQ.fetch_add(1, Ordering::Relaxed);
  let pid = std::process::id();
  dir.join(format!(".{name}.{pid}.{n}.tmp"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn gunzip_and_gzip_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("sample.bin");
    let gz = dir.path().join("sample.bin.gz");
    let out = dir.path().join("sample.out");
    let payload = b"hello tinyasr model bytes 0123456789".repeat(64);
    fs::write(&raw, &payload).unwrap();
    gzip_file_atomic(&raw, &gz).unwrap();
    gunzip_file_atomic(&gz, &out).unwrap();
    assert_eq!(fs::read(&out).unwrap(), payload);
  }
}
