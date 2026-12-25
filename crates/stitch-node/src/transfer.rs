//! Direct file and directory transfers between Stitch nodes, independent of
//! git and synced folders: reuses the content-addressed blob store (blake3)
//! and resumable QUIC blob streams (`stitch-net`'s `GetBlobAt`) over peer
//! questions (`Question::TransferStage`, `Question::TransferReceive`,
//! `Question::TransferCleanup`).

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stitch_providers::ToolDef;
use stitch_records::{BlobHash, RecordId, RepoId};
use stitch_store::BlobStore;

use crate::api::Reply;
use crate::checkout::sh_quote;
use crate::detached::ForPeer;
use crate::node::{Question, Shared};
use crate::tools::{ApprovalRequest, Asker};
use crate::{Error, Result};

/// Maximum files in one transfer (guards against accidentally transferring a
/// whole filesystem or dependency tree).
const MAX_FILES: usize = 10_000;
/// Concurrent `GetBlobAt` streams when pulling a manifest's blobs.
const BLOB_CONCURRENCY: usize = 8;
/// How long connecting to a peer may take before giving up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Copy chunk size (64 KB) for cooperative cancellation checks.
const COPY_CHUNK: usize = 1 << 16;

/// Tracks transient blobs newly inserted into `BlobStore` by `TransferStage`,
/// so `TransferCleanup` can reclaim them without ever deleting a blob that
/// belonged to a thread, attachment, app, or synced folder.
#[derive(Default)]
pub(crate) struct TransferStaged {
  hashes: Mutex<HashSet<[u8; 32]>>,
}

impl TransferStaged {
  pub(crate) fn track(&self, hashes: &[[u8; 32]]) {
    if hashes.is_empty() {
      return;
    }
    let mut set = self.hashes.lock().expect("transfer_staged lock");
    for h in hashes {
      set.insert(*h);
    }
  }

  pub(crate) fn cleanup(&self, blobs: &BlobStore, hashes: &[[u8; 32]]) {
    if hashes.is_empty() {
      return;
    }
    let mut set = self.hashes.lock().expect("transfer_staged lock");
    for h in hashes {
      if set.remove(h) {
        let hash = BlobHash(blake3::Hash::from_bytes(*h));
        blobs.remove(&hash);
      }
    }
  }
}

/// Identifies the agent thread that requested a transfer, so the target node
/// enforces its own approval policy (user CLI `stitch cp` carries `None`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferCaller {
  pub thread: String,
  pub repo: String,
}

/// One file inside a transfer manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferEntry {
  /// Relative POSIX path (`""` for a single file, `"a/b.png"` inside a dir).
  pub path: String,
  /// Blake3 hash in the sender's `BlobStore`.
  pub hash: [u8; 32],
  /// Byte size.
  pub size: u64,
  /// Unix executable bit (`mode & 0o111 != 0`, kept for older peers).
  #[serde(default)]
  pub executable: bool,
  /// Full Unix permission bits (`mode & 0o777`), preserving e.g. `0600`.
  #[serde(default)]
  pub mode: Option<u32>,
}

/// What a source node staged into its blob store for a transfer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferManifest {
  /// True when the source path was a directory; false for a single file.
  pub is_dir: bool,
  /// Basename of the source file or directory.
  pub name: String,
  pub entries: Vec<TransferEntry>,
  /// Relative POSIX paths of empty directories to recreate.
  #[serde(default)]
  pub empty_dirs: Vec<String>,
  pub total_bytes: u64,
  #[serde(default)]
  pub skipped_symlinks: usize,
  #[serde(default)]
  pub skipped_special: usize,
  /// Hashes newly inserted into the source node's `BlobStore` by staging
  /// (used for post-transfer cleanup).
  #[serde(default)]
  pub newly_staged: Vec<[u8; 32]>,
}

/// Summary of a completed transfer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferResult {
  pub from_node: String,
  pub from_path: String,
  pub to_node: String,
  pub to_path: String,
  pub files: usize,
  pub bytes: u64,
  #[serde(default)]
  pub skipped_symlinks: usize,
  #[serde(default)]
  pub skipped_special: usize,
}

impl TransferResult {
  pub fn summary(&self) -> String {
    let unit = if self.files == 1 { "file" } else { "files" };
    let mut notes = Vec::new();
    if self.skipped_symlinks > 0 {
      notes.push(format!("{} symlink(s) skipped", self.skipped_symlinks));
    }
    if self.skipped_special > 0 {
      notes.push(format!("{} special file(s) skipped", self.skipped_special));
    }
    let extra = if notes.is_empty() {
      String::new()
    } else {
      format!(", {}", notes.join(", "))
    };
    format!(
      "{}:{} -> {}:{} ({} {unit}, {}{extra})",
      self.from_node,
      self.from_path,
      self.to_node,
      self.to_path,
      self.files,
      format_bytes(self.bytes),
    )
  }
}

/// One side of a transfer: a path on this node or `<node>:<path>` on a peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
  Local(String),
  Remote { node: String, path: String },
}

/// Sets `flag` to `true` when dropped (when an async transfer future is
/// cancelled), so `spawn_blocking` file I/O stops at the next file or chunk.
struct CancelGuard(Arc<AtomicBool>);

impl CancelGuard {
  fn new() -> (Self, Arc<AtomicBool>) {
    let flag = Arc::new(AtomicBool::new(false));
    (Self(flag.clone()), flag)
  }
}

impl Drop for CancelGuard {
  fn drop(&mut self) {
    self.0.store(true, Ordering::Relaxed);
  }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<()> {
  if cancel.load(Ordering::Relaxed) {
    Err(Error::Config("transfer cancelled".into()))
  } else {
    Ok(())
  }
}

/// Parses `spec` as either a local path or `<node>:<path>`. A colon before
/// any `/` with a node-like prefix (length > 1, ASCII alphanumeric/`-`/`_`)
/// names a node; naming `me` resolves to `Local`.
pub fn parse_endpoint(spec: &str, me: &str) -> Result<Endpoint> {
  let trimmed = spec.trim();
  if trimmed.is_empty() {
    return Err(Error::Config("transfer path cannot be empty".into()));
  }
  if let Some((prefix, rest)) = trimmed.split_once(':')
    && !prefix.is_empty()
    && prefix.len() > 1
    && !prefix.contains('/')
    && !prefix.contains('\\')
    && !prefix.starts_with('.')
    && !prefix.starts_with('~')
    && prefix
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
  {
    if rest.trim().is_empty() {
      return Err(Error::Config(format!(
        "`{trimmed}`: missing path after `{prefix}:`"
      )));
    }
    if prefix == me {
      return Ok(Endpoint::Local(rest.to_owned()));
    }
    return Ok(Endpoint::Remote {
      node: prefix.to_owned(),
      path: rest.to_owned(),
    });
  }
  Ok(Endpoint::Local(trimmed.to_owned()))
}

fn home_dir() -> Option<PathBuf> {
  std::env::var_os("HOME").map(PathBuf::from)
}

fn resolve_local_path(raw: &str, cwd: Option<&Path>) -> Result<PathBuf> {
  let trimmed = raw.trim();
  if trimmed.is_empty() {
    return Err(Error::Config("transfer path cannot be empty".into()));
  }
  let expanded = crate::place::expand_home(trimmed);
  if expanded.is_absolute() {
    Ok(expanded)
  } else if let Some(base) = cwd {
    Ok(base.join(expanded))
  } else if let Some(home) = home_dir() {
    // Relative remote paths resolve against `$HOME`, like `scp`.
    Ok(home.join(expanded))
  } else {
    Ok(expanded)
  }
}

fn file_mode(meta: &fs::Metadata) -> Option<u32> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o777)
  }
  #[cfg(not(unix))]
  {
    let _ = meta;
    None
  }
}

fn valid_name(name: &str) -> bool {
  !name.is_empty()
    && name != "."
    && name != ".."
    && !name.contains('/')
    && !name.contains('\\')
    && !name.contains('\0')
}

fn valid_rel_path(rel: &str) -> bool {
  if rel.is_empty() || rel.starts_with('/') || rel.ends_with('/') || rel.contains(['\\', '\0']) {
    return false;
  }
  for part in rel.split('/') {
    if part.is_empty() || part == "." || part == ".." {
      return false;
    }
  }
  true
}

struct DiscoveredFile {
  rel: String,
  full: PathBuf,
  size: u64,
  mode: Option<u32>,
}

struct Discovered {
  is_dir: bool,
  name: String,
  root_path: PathBuf,
  files: Vec<DiscoveredFile>,
  empty_dirs: Vec<String>,
  total_bytes: u64,
  skipped_symlinks: usize,
  skipped_special: usize,
}

/// First pass: walks `raw_path`, validates `MAX_FILES` and filenames, and
/// gathers sizes/modes without copying any bytes into `BlobStore`.
fn discover_local(raw_path: &str, cwd: Option<&Path>, cancel: &AtomicBool) -> Result<Discovered> {
  check_cancelled(cancel)?;
  let path = resolve_local_path(raw_path, cwd)?;
  let meta = fs::metadata(&path)
    .map_err(|e| Error::Config(format!("cannot read source `{}`: {e}", path.display())))?;
  let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
  let name = path
    .file_name()
    .or_else(|| canonical.file_name())
    .and_then(|n| n.to_str())
    .filter(|n| valid_name(n))
    .ok_or_else(|| Error::Config(format!("invalid source name `{}`", path.display())))?
    .to_owned();

  if meta.is_file() {
    let size = meta.len();
    return Ok(Discovered {
      is_dir: false,
      name,
      root_path: path.clone(),
      files: vec![DiscoveredFile {
        rel: String::new(),
        full: path,
        size,
        mode: file_mode(&meta),
      }],
      empty_dirs: Vec::new(),
      total_bytes: size,
      skipped_symlinks: 0,
      skipped_special: 0,
    });
  }
  if !meta.is_dir() {
    return Err(Error::Config(format!(
      "source `{}` is neither a regular file nor a directory",
      path.display()
    )));
  }

  let mut files = Vec::new();
  let mut empty_dirs = Vec::new();
  let mut total_bytes = 0u64;
  let mut skipped_symlinks = 0usize;
  let mut skipped_special = 0usize;
  walk_discover(
    &path,
    "",
    cancel,
    &mut files,
    &mut empty_dirs,
    &mut total_bytes,
    &mut skipped_symlinks,
    &mut skipped_special,
  )?;
  files.sort_by(|a, b| a.rel.cmp(&b.rel));
  empty_dirs.sort();
  Ok(Discovered {
    is_dir: true,
    name,
    root_path: path,
    files,
    empty_dirs,
    total_bytes,
    skipped_symlinks,
    skipped_special,
  })
}

#[allow(clippy::too_many_arguments)]
fn walk_discover(
  dir: &Path,
  prefix: &str,
  cancel: &AtomicBool,
  files: &mut Vec<DiscoveredFile>,
  empty_dirs: &mut Vec<String>,
  total_bytes: &mut u64,
  skipped_symlinks: &mut usize,
  skipped_special: &mut usize,
) -> Result<()> {
  check_cancelled(cancel)?;
  let mut items: Vec<_> = fs::read_dir(dir)
    .map_err(Error::io(dir.display().to_string()))?
    .collect::<std::result::Result<Vec<_>, _>>()
    .map_err(Error::io(dir.display().to_string()))?;
  items.sort_by_key(|e| e.file_name());
  let mut has_kept_child = false;
  for item in items {
    check_cancelled(cancel)?;
    let fname = item.file_name();
    let name = fname.to_str().ok_or_else(|| {
      Error::Config(format!(
        "non-UTF-8 filename in `{}` cannot be transferred",
        dir.display()
      ))
    })?;
    if !valid_name(name) {
      return Err(Error::Config(format!(
        "invalid filename `{name}` in `{}` cannot be transferred",
        dir.display()
      )));
    }
    let full = item.path();
    let meta = fs::symlink_metadata(&full).map_err(Error::io(full.display().to_string()))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
      *skipped_symlinks += 1;
      continue;
    }
    let rel = if prefix.is_empty() {
      name.to_owned()
    } else {
      format!("{prefix}/{name}")
    };
    if ft.is_dir() {
      has_kept_child = true;
      walk_discover(
        &full,
        &rel,
        cancel,
        files,
        empty_dirs,
        total_bytes,
        skipped_symlinks,
        skipped_special,
      )?;
    } else if ft.is_file() {
      has_kept_child = true;
      if files.len() >= MAX_FILES {
        return Err(Error::Config(format!(
          "transfer exceeds limit of {MAX_FILES} files (archive it first or transfer a subdirectory)"
        )));
      }
      let size = meta.len();
      *total_bytes = total_bytes.saturating_add(size);
      files.push(DiscoveredFile {
        rel,
        full,
        size,
        mode: file_mode(&meta),
      });
    } else {
      *skipped_special += 1;
    }
  }
  if !has_kept_child && !prefix.is_empty() {
    empty_dirs.push(prefix.to_owned());
  }
  Ok(())
}

/// Streams `src_path` into `blobs` checking `cancel`, and reports whether the
/// blob was newly added (did not exist in `blobs` before this call).
fn stage_one_file(
  blobs: &BlobStore,
  src_path: &Path,
  cancel: &AtomicBool,
) -> Result<(BlobHash, u64, bool)> {
  let mut src = fs::File::open(src_path).map_err(Error::io(src_path.display().to_string()))?;
  let mut w = blobs.writer()?;
  let mut hasher = blake3::Hasher::new();
  let mut buf = vec![0u8; COPY_CHUNK];
  loop {
    check_cancelled(cancel)?;
    let n = match src.read(&mut buf) {
      Ok(0) => break,
      Ok(n) => n,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
      Err(e) => return Err(Error::io(src_path.display().to_string())(e)),
    };
    hasher.update(&buf[..n]);
    w.write(&buf[..n])?;
  }
  let expected = BlobHash(hasher.finalize());
  let existed = blobs.contains(&expected);
  let (hash, size) = w.finish(Some(&expected))?;
  Ok((hash, size, !existed))
}

/// Walks `raw_path` on this machine (two-pass: count/validate first, then
/// stream into `blobs` with cooperative cancellation) and returns its manifest.
pub(crate) fn stage_local(
  blobs: &BlobStore,
  raw_path: &str,
  cwd: Option<&Path>,
  cancel: &AtomicBool,
) -> Result<(TransferManifest, PathBuf)> {
  let disc = discover_local(raw_path, cwd, cancel)?;
  let mut entries = Vec::with_capacity(disc.files.len());
  let mut newly_staged = Vec::new();
  let mut seen_new = HashSet::new();
  let mut total_bytes = 0u64;
  for f in disc.files {
    match stage_one_file(blobs, &f.full, cancel) {
      Ok((hash, size, added)) => {
        let bytes = *hash.0.as_bytes();
        if added && seen_new.insert(bytes) {
          newly_staged.push(bytes);
        }
        total_bytes = total_bytes.saturating_add(size);
        let executable = f.mode.is_some_and(|m| m & 0o111 != 0);
        entries.push(TransferEntry {
          path: f.rel,
          hash: bytes,
          size,
          executable,
          mode: f.mode,
        });
      }
      Err(e) => {
        // Clean up any blobs already staged before failing.
        for h in &newly_staged {
          blobs.remove(&BlobHash(blake3::Hash::from_bytes(*h)));
        }
        return Err(e);
      }
    }
  }
  Ok((
    TransferManifest {
      is_dir: disc.is_dir,
      name: disc.name,
      entries,
      empty_dirs: disc.empty_dirs,
      total_bytes,
      skipped_symlinks: disc.skipped_symlinks,
      skipped_special: disc.skipped_special,
      newly_staged,
    },
    disc.root_path,
  ))
}

struct DestPlan<'a> {
  root: PathBuf,
  files: Vec<(PathBuf, &'a TransferEntry)>,
  empty_dirs: Vec<PathBuf>,
}

/// Validates `manifest` and plans every destination path on disk (checking
/// traversal, duplicate/case-fold collisions, symlinks, and overwrite
/// conflicts before any blob fetch or disk write).
fn plan_dest<'a>(
  manifest: &'a TransferManifest,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
) -> Result<DestPlan<'a>> {
  if !valid_name(&manifest.name) {
    return Err(Error::Config(format!(
      "invalid transfer name `{}`",
      manifest.name
    )));
  }
  let dest = resolve_local_path(raw_dest, cwd)?;
  let trailing_slash = raw_dest.trim().ends_with('/');
  if !manifest.is_dir {
    if manifest.entries.len() != 1 || !manifest.entries[0].path.is_empty() {
      return Err(Error::Protocol(
        "single-file transfer manifest must contain exactly one root entry".into(),
      ));
    }
    let target = if dest.is_dir() || trailing_slash {
      dest.join(&manifest.name)
    } else {
      dest
    };
    check_target_writable(&target, overwrite)?;
    return Ok(DestPlan {
      root: target.clone(),
      files: vec![(target, &manifest.entries[0])],
      empty_dirs: Vec::new(),
    });
  }

  if dest.exists() && !dest.is_dir() {
    return Err(Error::Config(format!(
      "destination `{}` exists and is not a directory",
      dest.display()
    )));
  }
  let root = if dest.is_dir() {
    dest.join(&manifest.name)
  } else {
    dest
  };
  let mut targets = Vec::with_capacity(manifest.entries.len());
  let mut seen = HashSet::with_capacity(manifest.entries.len());
  let mut seen_lower = HashSet::with_capacity(manifest.entries.len());
  for entry in &manifest.entries {
    if !valid_rel_path(&entry.path) {
      return Err(Error::Protocol(format!(
        "invalid transfer entry path `{}`",
        entry.path
      )));
    }
    if !seen.insert(entry.path.as_str()) {
      return Err(Error::Protocol(format!(
        "duplicate transfer entry path `{}`",
        entry.path
      )));
    }
    if !seen_lower.insert(entry.path.to_lowercase()) {
      return Err(Error::Config(format!(
        "case-colliding transfer path `{}` (unsafe on case-insensitive filesystems)",
        entry.path
      )));
    }
    let mut target = root.clone();
    for part in entry.path.split('/') {
      target.push(part);
    }
    check_target_writable(&target, overwrite)?;
    targets.push((target, entry));
  }
  let mut dirs = Vec::with_capacity(manifest.empty_dirs.len());
  for rel in &manifest.empty_dirs {
    if !valid_rel_path(rel) {
      return Err(Error::Protocol(format!(
        "invalid transfer directory path `{rel}`"
      )));
    }
    let mut dir_path = root.clone();
    for part in rel.split('/') {
      dir_path.push(part);
    }
    if let Ok(meta) = fs::symlink_metadata(&dir_path)
      && (meta.file_type().is_symlink() || !meta.is_dir())
    {
      return Err(Error::Config(format!(
        "destination directory `{}` conflicts with an existing non-directory or symlink",
        dir_path.display()
      )));
    }
    dirs.push(dir_path);
  }
  Ok(DestPlan {
    root,
    files: targets,
    empty_dirs: dirs,
  })
}

fn check_target_writable(target: &Path, overwrite: bool) -> Result<()> {
  if let Ok(meta) = fs::symlink_metadata(target) {
    if meta.file_type().is_symlink() {
      return Err(Error::Config(format!(
        "refusing to write through symlink `{}`",
        target.display()
      )));
    }
    if meta.is_dir() {
      return Err(Error::Config(format!(
        "destination `{}` is a directory",
        target.display()
      )));
    }
    if !overwrite {
      return Err(Error::Config(format!(
        "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
        target.display()
      )));
    }
  }
  Ok(())
}

/// Verifies no path component below `root` is a symlink before writing.
fn ensure_safe_parent(root: &Path, target: &Path) -> Result<()> {
  let Some(parent) = target.parent() else {
    return Ok(());
  };
  if let Ok(rel) = parent.strip_prefix(root) {
    let mut cur = root.to_path_buf();
    if let Ok(meta) = fs::symlink_metadata(&cur)
      && meta.file_type().is_symlink()
    {
      return Err(Error::Config(format!(
        "refusing to write through symlink `{}`",
        cur.display()
      )));
    }
    for comp in rel.components() {
      if let Component::Normal(c) = comp {
        cur.push(c);
        if let Ok(meta) = fs::symlink_metadata(&cur)
          && meta.file_type().is_symlink()
        {
          return Err(Error::Config(format!(
            "refusing to write through symlink `{}`",
            cur.display()
          )));
        }
      }
    }
  }
  fs::create_dir_all(parent).map_err(Error::io(parent.display().to_string()))?;
  Ok(())
}

/// Writes `reader` atomically to `target` using a `0600` temp file created
/// with `create_new`, preserves source permissions (never widening an existing
/// file's mode on overwrite), and publishes with atomic no-clobber (`hard_link`
/// + unlink on Unix) when `!overwrite`.
fn write_file_atomic(
  mut reader: impl Read,
  target: &Path,
  src_mode: Option<u32>,
  executable: bool,
  overwrite: bool,
  cancel: &AtomicBool,
) -> Result<u64> {
  let parent = target.parent().unwrap_or_else(|| Path::new("."));
  static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
  let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
  let tmp = parent.join(format!(".stitch-xfer-{}-{seq}.tmp", std::process::id()));

  let write_res = (|| -> Result<u64> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
      use std::os::unix::fs::OpenOptionsExt;
      opts.mode(0o600);
    }
    let mut dst = opts
      .open(&tmp)
      .map_err(Error::io(tmp.display().to_string()))?;
    let mut buf = vec![0u8; COPY_CHUNK];
    let mut copied = 0u64;
    loop {
      check_cancelled(cancel)?;
      let n = match reader.read(&mut buf) {
        Ok(0) => break,
        Ok(n) => n,
        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
        Err(e) => return Err(Error::io(target.display().to_string())(e)),
      };
      dst
        .write_all(&buf[..n])
        .map_err(Error::io(tmp.display().to_string()))?;
      copied = copied.saturating_add(n as u64);
    }
    dst
      .sync_data()
      .map_err(Error::io(tmp.display().to_string()))?;
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      let mut mode = src_mode
        .map(|m| m & 0o777)
        .unwrap_or(if executable { 0o755 } else { 0o644 });
      if overwrite
        && let Ok(existing) = fs::symlink_metadata(target)
        && !existing.file_type().is_symlink()
      {
        // Never silently widen permissions when overwriting a stricter file.
        mode &= existing.permissions().mode() & 0o777;
      }
      fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))
        .map_err(Error::io(tmp.display().to_string()))?;
    }
    #[cfg(not(unix))]
    let _ = (src_mode, executable);
    drop(dst);

    if overwrite {
      fs::rename(&tmp, target).map_err(Error::io(target.display().to_string()))?;
    } else {
      #[cfg(unix)]
      {
        match fs::hard_link(&tmp, target) {
          Ok(()) => {
            let _ = fs::remove_file(&tmp);
          }
          Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return Err(Error::Config(format!(
              "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
              target.display()
            )));
          }
          Err(e) => return Err(Error::io(target.display().to_string())(e)),
        }
      }
      #[cfg(not(unix))]
      {
        if fs::symlink_metadata(target).is_ok() {
          return Err(Error::Config(format!(
            "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
            target.display()
          )));
        }
        fs::rename(&tmp, target).map_err(Error::io(target.display().to_string()))?;
      }
    }
    Ok(copied)
  })();

  if write_res.is_err() {
    let _ = fs::remove_file(&tmp);
  }
  write_res
}

/// Materializes `manifest` from `blobs` onto disk at `raw_dest`.
fn materialize_local(
  blobs: &BlobStore,
  manifest: &TransferManifest,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
  cancel: &AtomicBool,
) -> Result<(PathBuf, usize, u64)> {
  check_cancelled(cancel)?;
  let DestPlan {
    root,
    files: targets,
    empty_dirs,
  } = plan_dest(manifest, raw_dest, cwd, overwrite)?;
  if manifest.is_dir {
    fs::create_dir_all(&root).map_err(Error::io(root.display().to_string()))?;
  }
  let mut total = 0u64;
  let mut written_count = 0usize;
  for (target, entry) in &targets {
    if let Err(e) = check_cancelled(cancel) {
      return Err(partial_error(e, written_count, targets.len(), &root));
    }
    if let Err(e) = ensure_safe_parent(&root, target) {
      return Err(partial_error(e, written_count, targets.len(), &root));
    }
    let hash = BlobHash(blake3::Hash::from_bytes(entry.hash));
    let src = match blobs.open_blob(&hash) {
      Ok(f) => f,
      Err(e) => return Err(partial_error(e.into(), written_count, targets.len(), &root)),
    };
    match write_file_atomic(src, target, entry.mode, entry.executable, overwrite, cancel) {
      Ok(n) => {
        total = total.saturating_add(n);
        written_count += 1;
      }
      Err(e) => return Err(partial_error(e, written_count, targets.len(), &root)),
    }
  }
  for dir_path in &empty_dirs {
    ensure_safe_parent(&root, dir_path)?;
    fs::create_dir_all(dir_path).map_err(Error::io(dir_path.display().to_string()))?;
  }
  Ok((root, targets.len(), total))
}

/// Direct local-to-local copy without staging through `BlobStore`.
fn copy_local_direct(
  raw_src: &str,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
  cancel: &AtomicBool,
) -> Result<(PathBuf, PathBuf, usize, u64, usize, usize)> {
  let disc = discover_local(raw_src, cwd, cancel)?;
  let fake_manifest = TransferManifest {
    is_dir: disc.is_dir,
    name: disc.name.clone(),
    entries: disc
      .files
      .iter()
      .map(|f| TransferEntry {
        path: f.rel.clone(),
        hash: [0u8; 32],
        size: f.size,
        executable: f.mode.is_some_and(|m| m & 0o111 != 0),
        mode: f.mode,
      })
      .collect(),
    empty_dirs: disc.empty_dirs.clone(),
    total_bytes: disc.total_bytes,
    skipped_symlinks: disc.skipped_symlinks,
    skipped_special: disc.skipped_special,
    newly_staged: Vec::new(),
  };
  let DestPlan {
    root,
    files: targets,
    empty_dirs,
  } = plan_dest(&fake_manifest, raw_dest, cwd, overwrite)?;
  if disc.is_dir {
    fs::create_dir_all(&root).map_err(Error::io(root.display().to_string()))?;
  }
  let mut total = 0u64;
  let mut written_count = 0usize;
  for ((target, entry), src_file) in targets.iter().zip(&disc.files) {
    if let Err(e) = check_cancelled(cancel) {
      return Err(partial_error(e, written_count, targets.len(), &root));
    }
    if let Err(e) = ensure_safe_parent(&root, target) {
      return Err(partial_error(e, written_count, targets.len(), &root));
    }
    let src = match fs::File::open(&src_file.full) {
      Ok(f) => f,
      Err(e) => {
        return Err(partial_error(
          Error::io(src_file.full.display().to_string())(e),
          written_count,
          targets.len(),
          &root,
        ));
      }
    };
    match write_file_atomic(src, target, entry.mode, entry.executable, overwrite, cancel) {
      Ok(n) => {
        total = total.saturating_add(n);
        written_count += 1;
      }
      Err(e) => return Err(partial_error(e, written_count, targets.len(), &root)),
    }
  }
  for dir_path in &empty_dirs {
    ensure_safe_parent(&root, dir_path)?;
    fs::create_dir_all(dir_path).map_err(Error::io(dir_path.display().to_string()))?;
  }
  Ok((
    disc.root_path,
    root,
    targets.len(),
    total,
    disc.skipped_symlinks,
    disc.skipped_special,
  ))
}

fn partial_error(err: Error, written: usize, total: usize, root: &Path) -> Error {
  if written > 0 && total > 1 {
    Error::Config(format!(
      "{err} (partial transfer: {written}/{total} files already written under {})",
      root.display()
    ))
  } else {
    err
  }
}

/// Fetches any blobs in `manifest` that are missing locally via resumable
/// `GetBlobAt` streams, returning the list of hashes newly added to `BlobStore`
/// (so the caller can clean them up after materializing).
async fn fetch_manifest_blobs(
  s: &Arc<Shared>,
  source_peer: Option<&str>,
  manifest: &TransferManifest,
) -> Result<Vec<BlobHash>> {
  let mut missing: Vec<BlobHash> = Vec::new();
  let mut seen = HashSet::new();
  for entry in &manifest.entries {
    let hash = BlobHash(blake3::Hash::from_bytes(entry.hash));
    if seen.insert(entry.hash) && !s.state().blobs.contains(&hash) {
      missing.push(hash);
    }
  }
  if missing.is_empty() {
    return Ok(Vec::new());
  }
  if let (Some(peer_name), Some(net)) = (source_peer, s.net()) {
    let state = s.state().clone();
    let name = peer_name.to_owned();
    if let Ok(Ok(Some(peer))) = tokio::task::spawn_blocking(move || state.find_peer(&name)).await
      && let Ok(addr) = peer.addr()
    {
      let mut iter = missing.iter();
      let mut running = FuturesUnordered::new();
      loop {
        while running.len() < BLOB_CONCURRENCY
          && let Some(h) = iter.next()
        {
          running.push(net.fetch_blob_resumable(addr.clone(), h));
        }
        match running.next().await {
          Some(Ok(_)) => {}
          Some(Err(e)) => eprintln!("transfer: blob fetch from {peer_name} failed: {e}"),
          None => break,
        }
      }
    }
  }
  let still_missing: Vec<BlobHash> = missing
    .iter()
    .filter(|h| !s.state().blobs.contains(h))
    .cloned()
    .collect();
  if !still_missing.is_empty() {
    crate::node::fetch_blobs(s, &still_missing).await;
  }
  let fetched: Vec<BlobHash> = missing
    .iter()
    .filter(|h| s.state().blobs.contains(h))
    .cloned()
    .collect();
  let failed = missing.len() - fetched.len();
  if failed > 0 {
    // Clean up any blobs already pulled for this failed transfer.
    for h in &fetched {
      s.state().blobs.remove(h);
    }
    return Err(Error::Config(format!(
      "transfer failed: could not fetch {failed} blob(s) from {}",
      source_peer.unwrap_or("peers")
    )));
  }
  Ok(fetched)
}

/// Sends a `Question` to peer `node` using `ask_within` (no short RPC
/// timeout, cancelled if the caller drops) and decodes its `Reply`.
async fn ask_peer(s: &Arc<Shared>, node: &str, question: &Question) -> Result<Reply> {
  let state = s.state().clone();
  let name = node.to_owned();
  let peer = tokio::task::spawn_blocking(move || state.find_peer(&name))
    .await
    .map_err(|e| Error::Config(e.to_string()))??
    .ok_or_else(|| {
      let known: Vec<String> = s
        .state()
        .known_peers()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.name)
        .collect();
      if known.is_empty() {
        Error::Config(format!("unknown node `{node}` (no paired peers)"))
      } else {
        Error::Config(format!(
          "unknown node `{node}` (known peers: {})",
          known.join(", ")
        ))
      }
    })?;
  let net = s
    .net()
    .ok_or_else(|| Error::Config("networking is not running on this node".into()))?;
  let addr = peer.addr()?;
  let bytes = postcard::to_stdvec(question).map_err(|e| Error::Protocol(e.to_string()))?;
  let answered = net
    .ask_within(addr, bytes, CONNECT_TIMEOUT)
    .await
    .map_err(|e| Error::Config(format!("could not reach `{node}`: {e:?}")))?;
  postcard::from_bytes::<Reply>(&answered).map_err(|e| Error::Protocol(e.to_string()))
}

/// Enforces this target node's own approval policy for an agent-initiated
/// remote transfer (`caller: Some(..)`). User-initiated CLI transfers
/// (`caller: None`) run directly. Mirrors `remote.rs:529`: only explicit yolo
/// (`"allow"`, never `"auto"`) runs unasked on the target node.
async fn authorize_remote(
  s: &Arc<Shared>,
  asker_peer: &str,
  caller: Option<&TransferCaller>,
  command: String,
) -> std::result::Result<(), String> {
  let Some(c) = caller else {
    return Ok(());
  };
  let thread: RecordId = c.thread.parse().map_err(|e| format!("{e}"))?;
  let repo: RepoId = c.repo.parse().map_err(|e| format!("{e}"))?;
  let root = s
    .state()
    .root(&repo)
    .ok_or_else(|| format!("repository {} is not held on {}", c.repo, s.state().node))?;
  // Yolo only: auto mode has no hazard guard for a peer's request here.
  if s.approval_of_thread(&thread) == "allow" {
    return Ok(());
  }
  let approver = crate::detached::headless_for(
    s.clone(),
    root,
    Some(ForPeer {
      peer: asker_peer.to_owned(),
      withdrawn: "withdrawn: the caller is gone",
    }),
  );
  let req = ApprovalRequest::new(thread, "transfer".into(), command);
  let decision = approver(req).await;
  if !decision.allow {
    let why = decision
      .reason
      .map(|r| format!(" ({r})"))
      .unwrap_or_default();
    return Err(format!("transfer declined on {}{why}", s.state().node));
  }
  Ok(())
}

/// Answers `Question::TransferStage` on this node.
pub(crate) async fn answer_stage(
  s: &Arc<Shared>,
  asker_peer: &str,
  path: &str,
  caller: Option<&TransferCaller>,
) -> Reply {
  let resolved = match resolve_local_path(path, None) {
    Ok(p) => p,
    Err(e) => return Reply::Error(e.to_string()),
  };
  let cmd = format!(
    "transfer read {} on {} (requested by {asker_peer})",
    sh_quote(&resolved.display().to_string()),
    s.state().node
  );
  if let Err(e) = authorize_remote(s, asker_peer, caller, cmd).await {
    return Reply::Error(e);
  }
  let (_guard, cancel) = CancelGuard::new();
  let blobs = s.state().blobs.clone();
  let raw = path.to_owned();
  match tokio::task::spawn_blocking(move || stage_local(&blobs, &raw, None, &cancel)).await {
    Ok(Ok((manifest, _))) => {
      s.transfer_staged.track(&manifest.newly_staged);
      match serde_json::to_string(&manifest) {
        Ok(json) => Reply::Lines(vec![json]),
        Err(e) => Reply::Error(e.to_string()),
      }
    }
    Ok(Err(e)) => Reply::Error(e.to_string()),
    Err(e) => Reply::Error(e.to_string()),
  }
}

/// Answers `Question::TransferReceive` on this node.
pub(crate) async fn answer_receive(
  s: &Arc<Shared>,
  asker_peer: &str,
  manifest_json: &str,
  dest: &str,
  overwrite: bool,
  from_peer: Option<&str>,
  caller: Option<&TransferCaller>,
) -> Reply {
  let manifest: TransferManifest = match serde_json::from_str(manifest_json) {
    Ok(m) => m,
    Err(e) => return Reply::Error(format!("invalid transfer manifest: {e}")),
  };
  let resolved = match resolve_local_path(dest, None) {
    Ok(p) => p,
    Err(e) => return Reply::Error(e.to_string()),
  };
  let source_node = from_peer.unwrap_or(asker_peer);
  let flag = if overwrite { " --force" } else { "" };
  let cmd = format!(
    "transfer write{flag} {} on {} ({} file(s), {}, from {source_node})",
    sh_quote(&resolved.display().to_string()),
    s.state().node,
    manifest.entries.len(),
    format_bytes(manifest.total_bytes),
  );
  if let Err(e) = authorize_remote(s, asker_peer, caller, cmd).await {
    return Reply::Error(e);
  }
  // Validate destination & overwrite conflicts off the async runtime before
  // fetching any blobs.
  let manifest_check = manifest.clone();
  let dest_check = dest.to_owned();
  match tokio::task::spawn_blocking(move || {
    plan_dest(&manifest_check, &dest_check, None, overwrite).map(|_| ())
  })
  .await
  {
    Ok(Ok(())) => {}
    Ok(Err(e)) => return Reply::Error(e.to_string()),
    Err(e) => return Reply::Error(e.to_string()),
  }
  let newly_fetched = if source_node != s.state().node.as_str() {
    match fetch_manifest_blobs(s, Some(source_node), &manifest).await {
      Ok(h) => h,
      Err(e) => return Reply::Error(e.to_string()),
    }
  } else {
    Vec::new()
  };
  let (_guard, cancel) = CancelGuard::new();
  let blobs = s.state().blobs.clone();
  let dest_owned = dest.to_owned();
  let skipped_symlinks = manifest.skipped_symlinks;
  let skipped_special = manifest.skipped_special;
  let result = tokio::task::spawn_blocking(move || {
    materialize_local(&blobs, &manifest, &dest_owned, None, overwrite, &cancel)
  })
  .await;
  // Reclaim any transient blobs fetched only for this transfer.
  for h in &newly_fetched {
    s.state().blobs.remove(h);
  }
  match result {
    Ok(Ok((written_path, files, bytes))) => {
      let info = TransferResult {
        from_node: source_node.to_owned(),
        from_path: String::new(),
        to_node: s.state().node.to_string(),
        to_path: written_path.display().to_string(),
        files,
        bytes,
        skipped_symlinks,
        skipped_special,
      };
      match serde_json::to_string(&info) {
        Ok(json) => Reply::Lines(vec![json]),
        Err(e) => Reply::Error(e.to_string()),
      }
    }
    Ok(Err(e)) => Reply::Error(e.to_string()),
    Err(e) => Reply::Error(e.to_string()),
  }
}

/// Answers `Question::TransferCleanup`: removes only transient blobs that
/// `answer_stage` on this node newly inserted.
pub(crate) fn answer_cleanup(s: &Shared, hashes: &[[u8; 32]]) -> Reply {
  s.transfer_staged.cleanup(&s.state().blobs, hashes);
  Reply::Ok
}

async fn cleanup_remote_staged(s: &Arc<Shared>, node: &str, hashes: Vec<[u8; 32]>) {
  if hashes.is_empty() {
    return;
  }
  let _ = ask_peer(s, node, &Question::TransferCleanup { hashes }).await;
}

/// Runs a transfer between any pair of endpoints (`local` <-> `remote`,
/// `remote` <-> `remote`, or `local` <-> `local`).
pub(crate) async fn run(
  s: &Arc<Shared>,
  from: &str,
  to: &str,
  cwd: Option<&Path>,
  overwrite: bool,
  caller: Option<TransferCaller>,
) -> Result<TransferResult> {
  let me = s.state().node.to_string();
  let src = parse_endpoint(from, &me)?;
  let dst = parse_endpoint(to, &me)?;
  match (src, dst) {
    (Endpoint::Local(src_path), Endpoint::Local(dst_path)) => {
      let (_guard, cancel) = CancelGuard::new();
      let cwd = cwd.map(Path::to_path_buf);
      let (from_path, to_path, files, bytes, skipped_symlinks, skipped_special) =
        tokio::task::spawn_blocking(move || {
          copy_local_direct(&src_path, &dst_path, cwd.as_deref(), overwrite, &cancel)
        })
        .await
        .map_err(|e| Error::Config(e.to_string()))??;
      Ok(TransferResult {
        from_node: me.clone(),
        from_path: from_path.display().to_string(),
        to_node: me,
        to_path: to_path.display().to_string(),
        files,
        bytes,
        skipped_symlinks,
        skipped_special,
      })
    }
    (
      Endpoint::Local(src_path),
      Endpoint::Remote {
        node,
        path: dst_path,
      },
    ) => {
      let (_guard, cancel) = CancelGuard::new();
      let blobs = s.state().blobs.clone();
      let cwd = cwd.map(Path::to_path_buf);
      let (manifest, staged_path) = tokio::task::spawn_blocking(move || {
        stage_local(&blobs, &src_path, cwd.as_deref(), &cancel)
      })
      .await
      .map_err(|e| Error::Config(e.to_string()))??;
      let newly_staged = manifest.newly_staged.clone();
      let manifest_json =
        serde_json::to_string(&manifest).map_err(|e| Error::Protocol(e.to_string()))?;
      let reply = ask_peer(
        s,
        &node,
        &Question::TransferReceive {
          manifest: manifest_json,
          dest: dst_path,
          overwrite,
          from_peer: None,
          caller,
        },
      )
      .await;
      // Always clean up transient sender-side blobs after the remote receives.
      for h in &newly_staged {
        s.state()
          .blobs
          .remove(&BlobHash(blake3::Hash::from_bytes(*h)));
      }
      let mut res = parse_result_reply(reply?, &node)?;
      res.from_node = me;
      res.from_path = staged_path.display().to_string();
      Ok(res)
    }
    (
      Endpoint::Remote {
        node,
        path: src_path,
      },
      Endpoint::Local(dst_path),
    ) => {
      let reply = ask_peer(
        s,
        &node,
        &Question::TransferStage {
          path: src_path.clone(),
          caller,
        },
      )
      .await?;
      let manifest = parse_manifest_reply(reply, &node)?;
      let newly_staged = manifest.newly_staged.clone();
      // Validate destination off the async runtime before pulling bytes.
      let plan_res = {
        let m = manifest.clone();
        let d = dst_path.clone();
        let c = cwd.map(Path::to_path_buf);
        tokio::task::spawn_blocking(move || plan_dest(&m, &d, c.as_deref(), overwrite).map(|_| ()))
          .await
          .map_err(|e| Error::Config(e.to_string()))
          .and_then(|r| r)
      };
      if let Err(e) = plan_res {
        cleanup_remote_staged(s, &node, newly_staged).await;
        return Err(e);
      }
      let newly_fetched = match fetch_manifest_blobs(s, Some(&node), &manifest).await {
        Ok(h) => h,
        Err(e) => {
          cleanup_remote_staged(s, &node, newly_staged).await;
          return Err(e);
        }
      };
      cleanup_remote_staged(s, &node, newly_staged).await;
      let (_guard, cancel) = CancelGuard::new();
      let blobs = s.state().blobs.clone();
      let skipped_symlinks = manifest.skipped_symlinks;
      let skipped_special = manifest.skipped_special;
      let cwd = cwd.map(Path::to_path_buf);
      let mat = tokio::task::spawn_blocking(move || {
        materialize_local(
          &blobs,
          &manifest,
          &dst_path,
          cwd.as_deref(),
          overwrite,
          &cancel,
        )
      })
      .await
      .map_err(|e| Error::Config(e.to_string()));
      for h in &newly_fetched {
        s.state().blobs.remove(h);
      }
      let (written_path, files, bytes) = mat??;
      Ok(TransferResult {
        from_node: node,
        from_path: src_path,
        to_node: me,
        to_path: written_path.display().to_string(),
        files,
        bytes,
        skipped_symlinks,
        skipped_special,
      })
    }
    (
      Endpoint::Remote {
        node: src_node,
        path: src_path,
      },
      Endpoint::Remote {
        node: dst_node,
        path: dst_path,
      },
    ) => {
      let reply = ask_peer(
        s,
        &src_node,
        &Question::TransferStage {
          path: src_path.clone(),
          caller: caller.clone(),
        },
      )
      .await?;
      let manifest = parse_manifest_reply(reply, &src_node)?;
      let newly_staged = manifest.newly_staged.clone();
      let manifest_json =
        serde_json::to_string(&manifest).map_err(|e| Error::Protocol(e.to_string()))?;
      let reply = ask_peer(
        s,
        &dst_node,
        &Question::TransferReceive {
          manifest: manifest_json,
          dest: dst_path,
          overwrite,
          from_peer: Some(src_node.clone()),
          caller,
        },
      )
      .await;
      cleanup_remote_staged(s, &src_node, newly_staged).await;
      let mut res = parse_result_reply(reply?, &dst_node)?;
      res.from_node = src_node;
      res.from_path = src_path;
      Ok(res)
    }
  }
}

fn parse_manifest_reply(reply: Reply, node: &str) -> Result<TransferManifest> {
  match reply {
    Reply::Lines(lines) => {
      let raw = lines
        .first()
        .ok_or_else(|| Error::Protocol(format!("{node} sent an empty transfer manifest")))?;
      serde_json::from_str(raw).map_err(|e| Error::Protocol(e.to_string()))
    }
    Reply::Error(e) => Err(Error::Config(format!("{node}: {e}"))),
    other => Err(Error::Protocol(format!(
      "unexpected reply from {node}: {other:?}"
    ))),
  }
}

fn parse_result_reply(reply: Reply, node: &str) -> Result<TransferResult> {
  match reply {
    Reply::Lines(lines) => {
      let raw = lines
        .first()
        .ok_or_else(|| Error::Protocol(format!("{node} sent an empty transfer result")))?;
      serde_json::from_str(raw).map_err(|e| Error::Protocol(e.to_string()))
    }
    Reply::Error(e) => Err(Error::Config(format!("{node}: {e}"))),
    other => Err(Error::Protocol(format!(
      "unexpected reply from {node}: {other:?}"
    ))),
  }
}

/// Human-readable byte size (`1.4 MB`, `512 B`).
pub fn format_bytes(bytes: u64) -> String {
  const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
  let mut size = bytes as f64;
  let mut unit = 0;
  while size >= 1024.0 && unit + 1 < UNITS.len() {
    size /= 1024.0;
    unit += 1;
  }
  if unit == 0 {
    format!("{bytes} B")
  } else {
    format!("{size:.1} {}", UNITS[unit])
  }
}

/// Built-in `transfer` tool definition (part of the `weave` group).
pub(crate) fn definition(peers: &[String], me: &str) -> ToolDef {
  let nodes = if peers.is_empty() {
    format!("this one, {me}")
  } else {
    format!("this one, {me}, or {}", peers.join(", "))
  };
  ToolDef {
    name: "transfer".into(),
    description: format!(
      "Transfer a file or directory directly between Stitch nodes over Stitch's own encrypted, \
       blake3-verified resumable blob transport (independent of git and synced folders). Either \
       side may be a local path (relative to this thread's directory, or `~/…`) or `<node>:<path>` \
       on another node ({nodes}; relative remote paths resolve against that node's home directory). \
       Two remote nodes transfer directly peer-to-peer. Refuses to overwrite existing files \
       unless `overwrite: true`."
    ),
    input_schema: json!({
      "type": "object",
      "additionalProperties": false,
      "properties": {
        "from": {
          "type": "string",
          "description": "Source file or directory: a local path or `<node>:<path>`."
        },
        "to": {
          "type": "string",
          "description": "Destination path or directory: a local path or `<node>:<path>`."
        },
        "overwrite": {
          "type": "boolean",
          "description": "Replace existing destination files (default false)."
        }
      },
      "required": ["from", "to"]
    }),
  }
}

fn format_endpoint_for_approval(spec: &str, me: &str, cwd: Option<&Path>) -> String {
  match parse_endpoint(spec, me) {
    Ok(Endpoint::Local(p)) => resolve_local_path(&p, cwd)
      .map(|r| sh_quote(&r.display().to_string()))
      .unwrap_or_else(|_| sh_quote(spec)),
    Ok(Endpoint::Remote { node, path }) => sh_quote(&format!("{node}:{path}")),
    Err(_) => sh_quote(spec),
  }
}

/// Runs the `transfer` agent tool with approval and mode checks.
/// `strict_yolo` is true only in `"allow"` mode (not `"auto"`): auto mode
/// asks the user since there is no hazard guard for cross-node transfers.
pub(crate) async fn tool(
  s: &Arc<Shared>,
  thread: &RecordId,
  asker: &Asker,
  strict_yolo: bool,
  fixer: bool,
  cwd: Option<&Path>,
  input: Value,
) -> Result<String> {
  if fixer {
    return Err(Error::Config(
      "fixers cannot transfer files between nodes".into(),
    ));
  }
  if asker.read_only {
    return Err(Error::Config(
      "read-only thread cannot transfer files".into(),
    ));
  }
  #[derive(Deserialize)]
  struct Input {
    from: String,
    to: String,
    #[serde(default)]
    overwrite: bool,
  }
  let args: Input = serde_json::from_value(input).map_err(|e| Error::Config(e.to_string()))?;
  let me = s.state().node.to_string();
  if !strict_yolo {
    let Some(approver) = &asker.approver else {
      return Err(Error::Config(
        "transferring files needs user approval, and this thread has no approver".into(),
      ));
    };
    let flag = if args.overwrite { " --force" } else { "" };
    let from_q = format_endpoint_for_approval(&args.from, &me, cwd);
    let to_q = format_endpoint_for_approval(&args.to, &me, cwd);
    let cmd = format!("stitch cp{flag} {from_q} {to_q}");
    let req = ApprovalRequest::new(thread.clone(), "transfer".into(), cmd);
    let decision = approver(req).await;
    if !decision.allow {
      let why = decision
        .reason
        .map(|r| format!(": {r}"))
        .unwrap_or_default();
      return Err(Error::Config(format!("transfer declined{why}")));
    }
  }
  let (root, _) = s.thread_place(thread)?;
  let caller = TransferCaller {
    thread: thread.to_string(),
    repo: root.repo().to_string(),
  };
  let res = run(s, &args.from, &args.to, cwd, args.overwrite, Some(caller)).await?;
  Ok(res.summary())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parse_endpoint_recognizes_nodes_and_local_paths() {
    assert_eq!(
      parse_endpoint("gamer:~/models/a.gguf", "mbp").unwrap(),
      Endpoint::Remote {
        node: "gamer".into(),
        path: "~/models/a.gguf".into(),
      }
    );
    assert_eq!(
      parse_endpoint("mbp:~/out", "mbp").unwrap(),
      Endpoint::Local("~/out".into())
    );
    assert_eq!(
      parse_endpoint("./dir/a:b.txt", "mbp").unwrap(),
      Endpoint::Local("./dir/a:b.txt".into())
    );
    assert_eq!(
      parse_endpoint("~/notes/foo.md", "mbp").unwrap(),
      Endpoint::Local("~/notes/foo.md".into())
    );
    assert!(parse_endpoint("gamer:", "mbp").is_err());
    assert!(parse_endpoint("   ", "mbp").is_err());
  }

  #[test]
  fn stage_and_materialize_preserves_modes_empty_dirs_and_no_clobber() {
    let tmp = tempfile::tempdir().unwrap();
    let blobs = BlobStore::open(&tmp.path().join("blobs")).unwrap();
    let src_dir = tmp.path().join("src_assets");
    fs::create_dir_all(src_dir.join("sub")).unwrap();
    fs::create_dir_all(src_dir.join("empty_sub")).unwrap();
    fs::write(src_dir.join("a.bin"), [0u8, 1, 2, 255]).unwrap();
    fs::write(src_dir.join("sub/secret.key"), "top-secret").unwrap();
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      fs::set_permissions(
        src_dir.join("sub/secret.key"),
        fs::Permissions::from_mode(0o600),
      )
      .unwrap();
    }
    let cancel = AtomicBool::new(false);

    // Stage directory
    let (manifest, _) = stage_local(&blobs, src_dir.to_str().unwrap(), None, &cancel).unwrap();
    assert!(manifest.is_dir);
    assert_eq!(manifest.name, "src_assets");
    assert_eq!(manifest.entries.len(), 2);
    assert_eq!(manifest.empty_dirs, vec!["empty_sub"]);
    assert_eq!(manifest.newly_staged.len(), 2);

    // Materialize into new path
    let dst = tmp.path().join("out_assets");
    let (written, files, _) = materialize_local(
      &blobs,
      &manifest,
      dst.to_str().unwrap(),
      None,
      false,
      &cancel,
    )
    .unwrap();
    assert_eq!(written, dst);
    assert_eq!(files, 2);
    assert!(dst.join("empty_sub").is_dir());
    assert_eq!(fs::read(dst.join("a.bin")).unwrap(), vec![0, 1, 2, 255]);
    assert_eq!(
      fs::read_to_string(dst.join("sub/secret.key")).unwrap(),
      "top-secret"
    );
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      let mode = fs::metadata(dst.join("sub/secret.key"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
      assert_eq!(mode, 0o600, "secret file mode must stay 0600");
    }

    // Overwriting a 0600 file with a 0644 source never widens its mode.
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      let wide_src = tmp.path().join("wide.txt");
      fs::write(&wide_src, "updated").unwrap();
      fs::set_permissions(&wide_src, fs::Permissions::from_mode(0o644)).unwrap();
      let secret_dst = dst.join("sub/secret.key");
      let (m2, _) = stage_local(&blobs, wide_src.to_str().unwrap(), None, &cancel).unwrap();
      materialize_local(
        &blobs,
        &m2,
        secret_dst.to_str().unwrap(),
        None,
        true,
        &cancel,
      )
      .unwrap();
      let mode = fs::metadata(&secret_dst).unwrap().permissions().mode() & 0o777;
      assert_eq!(mode, 0o600, "overwrite must not widen stricter 0600 file");
    }

    // Refuses to overwrite without overwrite=true
    let existing_parent = tmp.path().join("existing");
    fs::create_dir_all(&existing_parent).unwrap();
    let (nested, _, _) = materialize_local(
      &blobs,
      &manifest,
      existing_parent.to_str().unwrap(),
      None,
      false,
      &cancel,
    )
    .unwrap();
    assert_eq!(nested, existing_parent.join("src_assets"));
    assert!(
      materialize_local(
        &blobs,
        &manifest,
        existing_parent.to_str().unwrap(),
        None,
        false,
        &cancel,
      )
      .is_err()
    );
    materialize_local(
      &blobs,
      &manifest,
      existing_parent.to_str().unwrap(),
      None,
      true,
      &cancel,
    )
    .unwrap();
  }

  #[test]
  fn rejects_unsafe_and_colliding_manifests() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().to_str().unwrap();
    let entry = |p: &str| TransferEntry {
      path: p.into(),
      hash: [0u8; 32],
      size: 1,
      executable: false,
      mode: None,
    };
    let mk = |name: &str, entries: Vec<TransferEntry>| TransferManifest {
      is_dir: true,
      name: name.into(),
      entries,
      empty_dirs: Vec::new(),
      total_bytes: 1,
      skipped_symlinks: 0,
      skipped_special: 0,
      newly_staged: Vec::new(),
    };
    // Traversal, absolute, inner `..`, duplicate, case-collision, bad name.
    assert!(plan_dest(&mk("ok", vec![entry("../escape.txt")]), dst, None, true).is_err());
    assert!(plan_dest(&mk("ok", vec![entry("/abs/path.txt")]), dst, None, true).is_err());
    assert!(plan_dest(&mk("ok", vec![entry("a/../b.txt")]), dst, None, true).is_err());
    assert!(
      plan_dest(
        &mk("ok", vec![entry("a.txt"), entry("a.txt")]),
        dst,
        None,
        true
      )
      .is_err()
    );
    assert!(
      plan_dest(
        &mk("ok", vec![entry("A.txt"), entry("a.txt")]),
        dst,
        None,
        true
      )
      .is_err()
    );
    assert!(plan_dest(&mk("../evil", vec![entry("a.txt")]), dst, None, true).is_err());
    assert!(plan_dest(&mk("a/b", vec![entry("a.txt")]), dst, None, true).is_err());
  }
}
