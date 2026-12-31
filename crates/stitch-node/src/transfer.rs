//! Direct file and directory transfers between Stitch nodes, independent of
//! git and synced folders: streams directly from source files (no full staging
//! copy on the sender) over dedicated `stitch/transfer/{1,2}` QUIC connections
//! with non-blocking disk I/O and blake3 verification, writing directly into
//! destination-side resumable staging artifacts with atomic commit, internal
//! retries, up-front disk space checks, and TTL-based cleanup of abandoned
//! leases and partials. Durable blobs in `<data>/blobs` are never mutated or
//! deleted by transfers.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stitch_net::TransferSources;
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
/// Copy / hash chunk size (64 KB) for cooperative cancellation checks.
const COPY_CHUNK: usize = 1 << 16;
/// Maximum consecutive retries per blob when no forward byte progress is made.
/// Reset to 0 whenever a retry advances the partial file offset.
const MAX_NO_PROGRESS_RETRIES: usize = 5;
/// Default idle TTL for receiver-side partial transfer artifacts before
/// automatic sweep (so dropped transfers can resume promptly without leaking
/// until node restart).
const DEFAULT_PARTIAL_TTL: Duration = Duration::from_secs(30 * 60);
/// Marker written inside an existing destination directory only while moving
/// files into it (overwrite or partial-dest resume), removed on completion.
const INCOMPLETE_MARKER: &str = ".stitch-xfer-incomplete";
/// State file stored inside a sibling staging directory recording completed
/// verified files so reruns skip re-hashing unchanged completed files.
const STAGING_STATE_FILE: &str = ".stitch-xfer-state.json";

/// Reference-counted tracker for blobs in the isolated transient store
/// (`<data>/transfers`), kept for backward-compatible `TransferCleanup` calls
/// from older peers.
#[derive(Default)]
pub(crate) struct TransferStaged {
  refs: Mutex<HashMap<[u8; 32], usize>>,
}

impl TransferStaged {
  #[allow(dead_code)]
  pub(crate) fn acquire(&self, hashes: &[[u8; 32]]) {
    if hashes.is_empty() {
      return;
    }
    let mut map = self.refs.lock().expect("transfer_staged lock");
    for h in hashes {
      *map.entry(*h).or_insert(0) += 1;
    }
  }

  pub(crate) fn release(&self, blobs: &BlobStore, hashes: &[[u8; 32]]) {
    if hashes.is_empty() {
      return;
    }
    let mut map = self.refs.lock().expect("transfer_staged lock");
    for h in hashes {
      if let Some(count) = map.get_mut(h) {
        if *count <= 1 {
          map.remove(h);
          blobs.remove(&BlobHash(blake3::Hash::from_bytes(*h)));
        } else {
          *count -= 1;
        }
      }
    }
  }
}

struct PartialEntry {
  is_dir: bool,
  last_touched: Instant,
}

struct TransferPartialsInner {
  dest_locks: HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>,
  active: HashSet<PathBuf>,
  tracked: HashMap<PathBuf, PartialEntry>,
  ttl: Duration,
}

impl Default for TransferPartialsInner {
  fn default() -> Self {
    Self {
      dest_locks: HashMap::new(),
      active: HashSet::new(),
      tracked: HashMap::new(),
      ttl: DEFAULT_PARTIAL_TTL,
    }
  }
}

/// Tracks receiver-side resumable staging dirs and partial files so concurrent
/// transfers to the same destination serialize cleanly, active transfers are
/// never swept, and abandoned partial artifacts expire automatically without
/// waiting for a node restart.
#[derive(Default)]
pub(crate) struct TransferPartials {
  inner: Mutex<TransferPartialsInner>,
}

impl TransferPartials {
  fn lock_for(&self, path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let mut inner = self.inner.lock().expect("transfer_partials lock");
    inner
      .dest_locks
      .entry(path.to_path_buf())
      .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
      .clone()
  }

  fn prune_lock(&self, path: &Path) {
    let mut inner = self.inner.lock().expect("transfer_partials lock");
    if inner
      .dest_locks
      .get(path)
      .is_some_and(|m| Arc::strong_count(m) == 1)
    {
      inner.dest_locks.remove(path);
    }
  }

  fn mark_active(&self, path: PathBuf, is_dir: bool) {
    let mut inner = self.inner.lock().expect("transfer_partials lock");
    inner.active.insert(path.clone());
    inner.tracked.insert(
      path,
      PartialEntry {
        is_dir,
        last_touched: Instant::now(),
      },
    );
  }

  fn finish(&self, path: &Path, completed: bool) {
    let mut inner = self.inner.lock().expect("transfer_partials lock");
    inner.active.remove(path);
    if completed {
      inner.tracked.remove(path);
    } else if let Some(entry) = inner.tracked.get_mut(path) {
      entry.last_touched = Instant::now();
    }
  }

  /// Removes expired non-active partial artifacts and stale `transfers/tmp`
  /// partials. Blocking (performs filesystem removals).
  pub(crate) fn sweep(&self, transfer_blobs: &BlobStore) -> usize {
    let (expired, ttl): (Vec<(PathBuf, bool)>, Duration) = {
      let mut inner = self.inner.lock().expect("transfer_partials lock");
      let TransferPartialsInner {
        active,
        tracked,
        ttl,
        ..
      } = &mut *inner;
      let ttl = *ttl;
      let mut expired = Vec::new();
      tracked.retain(|path, entry| {
        if !active.contains(path) && entry.last_touched.elapsed() >= ttl {
          expired.push((path.clone(), entry.is_dir));
          false
        } else {
          true
        }
      });
      (expired, ttl)
    };
    let mut removed = 0usize;
    for (path, is_dir) in expired {
      let ok = if is_dir {
        fs::remove_dir_all(&path).is_ok()
      } else {
        fs::remove_file(&path).is_ok()
      };
      if ok {
        removed += 1;
      }
    }
    removed + transfer_blobs.prune_stale_partials(ttl)
  }

  #[cfg(test)]
  fn set_ttl(&self, ttl: Duration) {
    let mut inner = self.inner.lock().expect("transfer_partials lock");
    inner.ttl = ttl;
  }
}

/// RAII guard keeping a staging path marked active during a transfer and
/// updating its last-touched timestamp (or untracking it on clean completion)
/// even if the transfer future is cancelled.
struct PartialActiveGuard {
  s: Arc<Shared>,
  path: PathBuf,
  completed: bool,
}

impl PartialActiveGuard {
  fn new(s: Arc<Shared>, path: PathBuf, is_dir: bool) -> Self {
    s.transfer_partials.mark_active(path.clone(), is_dir);
    Self {
      s,
      path,
      completed: false,
    }
  }

  fn mark_completed(&mut self) {
    self.completed = true;
  }
}

impl Drop for PartialActiveGuard {
  fn drop(&mut self) {
    self.s.transfer_partials.finish(&self.path, self.completed);
  }
}

/// Sweeps expired sender source leases and receiver partial artifacts. Called
/// periodically from the node's maintenance loop.
pub(crate) async fn sweep_stale(s: &Arc<Shared>) {
  s.state().transfer_sources().sweep_expired();
  let s2 = s.clone();
  let _ = tokio::task::spawn_blocking(move || s2.transfer_partials.sweep(&s2.transfer_blobs)).await;
}

/// How long a transfer the user allowed may be tried again unasked.
const ALLOWED_TTL: Duration = Duration::from_secs(60 * 60);

/// Transfers the user allowed on this node for threads of other nodes. One
/// that fails (a dropped connection, a node restarting) is called again by
/// its thread: the very same one (thread, path and, for a write, the
/// content) is not asked again within `ALLOWED_TTL`; a write is forgotten
/// once it is done. Not kept over a restart.
#[derive(Default)]
pub(crate) struct TransferAllowed {
  given: Mutex<HashMap<String, Instant>>,
}

impl TransferAllowed {
  fn has(&self, key: &str) -> bool {
    let mut given = self.given.lock().expect("transfer_allowed lock");
    given.retain(|_, at| at.elapsed() < ALLOWED_TTL);
    given.contains_key(key)
  }

  fn add(&self, key: String) {
    self
      .given
      .lock()
      .expect("transfer_allowed lock")
      .insert(key, Instant::now());
  }

  fn done(&self, key: &str) {
    self
      .given
      .lock()
      .expect("transfer_allowed lock")
      .remove(key);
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
  /// Blake3 hash in the sender's transient transfer store.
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

/// What a source node staged into its transient transfer store.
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
  /// Deduplicated hashes staged by this transfer (for cleanup with older peers).
  #[serde(default)]
  pub staged_hashes: Vec<[u8; 32]>,
  /// Direct-source lease ID on the sender (idempotent release via
  /// `Question::TransferRelease`; `None` from older peers).
  #[serde(default)]
  pub lease_id: Option<u64>,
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
/// gathers sizes/modes without copying any bytes.
fn discover_local(
  raw_path: &str,
  cwd: Option<&Path>,
  cancel: &AtomicBool,
  kept: &crate::kept::Kept,
) -> Result<Discovered> {
  check_cancelled(cancel)?;
  let path = resolve_local_path(raw_path, cwd)?;
  // Nothing kept from who asks is read: not by its path nor through a link.
  kept.check(&path).map_err(Error::Config)?;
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
    kept,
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
  kept: &crate::kept::Kept,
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
    // What is kept from who asks is left out, with what is under it.
    if kept.refuses(&full).is_some() {
      *skipped_special += 1;
      continue;
    }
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
        kept,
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

/// Refuses a destination that is kept from who asks: its root, or a file
/// written under it.
fn check_dest<'a>(
  kept: &crate::kept::Kept,
  root: &Path,
  targets: impl Iterator<Item = &'a Path>,
) -> Result<()> {
  kept.check(root).map_err(Error::Config)?;
  for t in targets {
    kept.check(t).map_err(Error::Config)?;
  }
  Ok(())
}

/// A source file as it was hashed: its hash, its size, and which file the
/// descriptor read was (`stitch_net::file_identity`).
type Hashed = (BlobHash, u64, Option<(u64, u64)>);

/// Computes the blake3 hash and byte size of `src_path` in place without
/// copying any bytes to `<data>/transfers`, checking `cancel` between chunks.
fn hash_file_in_place(
  src_path: &Path,
  cancel: &AtomicBool,
  kept: &crate::kept::Kept,
) -> Result<Hashed> {
  // Judged as it is opened: a link put there since the walk opens nothing.
  let mut src = kept
    .open(src_path)
    .map_err(Error::io(src_path.display().to_string()))?;
  // Which file this is, from the descriptor that is hashed: what is
  // registered to be served is this file, whatever its path names later.
  let identity = stitch_net::file_identity(&src);
  let mut hasher = blake3::Hasher::new();
  let mut buf = vec![0u8; COPY_CHUNK];
  let mut size = 0u64;
  loop {
    check_cancelled(cancel)?;
    let n = match src.read(&mut buf) {
      Ok(0) => break,
      Ok(n) => n,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
      Err(e) => return Err(Error::io(src_path.display().to_string())(e)),
    };
    hasher.update(&buf[..n]);
    size = size.saturating_add(n as u64);
  }
  Ok((BlobHash(hasher.finalize()), size, identity))
}

/// Walks `raw_path` on this machine, hashes every source file in place (zero
/// bytes copied into `<data>/transfers`), and registers the `hash -> PathBuf`
/// mappings under an idle-expiring lease in `sources`.
pub(crate) fn stage_local(
  sources: &TransferSources,
  raw_path: &str,
  cwd: Option<&Path>,
  cancel: &AtomicBool,
  kept: &crate::kept::Kept,
) -> Result<(TransferManifest, PathBuf)> {
  let disc = discover_local(raw_path, cwd, cancel, kept)?;
  let mut entries = Vec::with_capacity(disc.files.len());
  let mut staged_hashes = Vec::new();
  let mut source_map: HashMap<[u8; 32], stitch_net::TransferSource> =
    HashMap::with_capacity(disc.files.len());
  let mut total_bytes = 0u64;
  for f in disc.files {
    let (hash, size, identity) = hash_file_in_place(&f.full, cancel, kept)?;
    let bytes = *hash.0.as_bytes();
    if let std::collections::hash_map::Entry::Vacant(slot) = source_map.entry(bytes) {
      slot.insert((f.full, identity));
      staged_hashes.push(bytes);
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
  let lease_id = sources.register_hashed(source_map);
  Ok((
    TransferManifest {
      is_dir: disc.is_dir,
      name: disc.name,
      entries,
      empty_dirs: disc.empty_dirs,
      total_bytes,
      skipped_symlinks: disc.skipped_symlinks,
      skipped_special: disc.skipped_special,
      staged_hashes,
      lease_id: Some(lease_id),
    },
    disc.root_path,
  ))
}

/// Available free bytes for unprivileged users on the filesystem containing
/// `path` (probing the nearest existing ancestor).
pub(crate) fn available_disk_space(path: &Path) -> Option<u64> {
  disk_space(path).map(|d| d.available)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DiskSpace {
  pub available: u64,
  pub total: u64,
}

#[allow(unsafe_code)]
pub(crate) fn disk_space(path: &Path) -> Option<DiskSpace> {
  let mut probe = path;
  while !probe.exists() {
    probe = probe.parent()?;
  }
  #[cfg(unix)]
  {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
      return None;
    }
    let block = if stat.f_frsize > 0 {
      stat.f_frsize as u64
    } else {
      stat.f_bsize as u64
    };
    Some(DiskSpace {
      available: (stat.f_bavail as u64).saturating_mul(block),
      total: (stat.f_blocks as u64).saturating_mul(block),
    })
  }
  #[cfg(not(unix))]
  {
    let _ = probe;
    None
  }
}

fn check_disk_space_against(dest: &Path, needed_bytes: u64, avail: Option<u64>) -> Result<()> {
  if needed_bytes == 0 {
    return Ok(());
  }
  if let Some(avail) = avail
    && avail < needed_bytes
  {
    return Err(Error::Config(format!(
      "not enough free disk space at `{}`: need {}, only {} available",
      dest.display(),
      format_bytes(needed_bytes),
      format_bytes(avail),
    )));
  }
  Ok(())
}

fn check_disk_space(dest: &Path, needed_bytes: u64) -> Result<()> {
  check_disk_space_against(dest, needed_bytes, available_disk_space(dest))
}

struct DestPlan<'a> {
  root: PathBuf,
  files: Vec<(PathBuf, &'a TransferEntry)>,
  empty_dirs: Vec<PathBuf>,
  /// Relative paths of files already present at `root` with matching blake3
  /// hash when resuming a partial destination write without `overwrite`.
  already_present: HashSet<String>,
  /// True when `root` already existed as a partial directory transfer and we
  /// are resuming missing files directly into it.
  resuming_partial_dest: bool,
}

fn dest_is_case_insensitive() -> bool {
  cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "visionos",
    target_os = "windows"
  ))
}

/// Returns true if `path` is a regular file whose size and blake3 hash match
/// `entry`.
///
/// Read through `kept`: a destination kept from who asks is not hashed
/// for them (the answer would say whether it holds bytes they name).
fn file_matches_entry(path: &Path, entry: &TransferEntry, kept: &crate::kept::Kept) -> bool {
  let Ok(meta) = fs::symlink_metadata(path) else {
    return false;
  };
  if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != entry.size {
    return false;
  }
  let Ok(file) = kept.open(path) else {
    return false;
  };
  let mut hasher = blake3::Hasher::new();
  if hasher.update_reader(file).is_err() {
    return false;
  }
  hasher.finalize().as_bytes() == &entry.hash
}

/// Validates `manifest` and plans every destination path on disk (checking
/// traversal, duplicate/case-fold collisions on case-insensitive filesystems,
/// symlinks, and overwrite conflicts before any blob fetch or disk write).
///
/// For directory transfers with `!overwrite`, if `root` already holds a strict
/// subset of the manifest's files and every existing file's blake3 hash matches
/// the manifest (partial destination write), plans a clean resume skipping the
/// already-matching files instead of refusing `already exists`.
fn plan_dest<'a>(
  manifest: &'a TransferManifest,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
  kept: &crate::kept::Kept,
) -> Result<DestPlan<'a>> {
  plan_dest_with_case(
    manifest,
    raw_dest,
    cwd,
    overwrite,
    dest_is_case_insensitive(),
    kept,
  )
}

fn plan_dest_with_case<'a>(
  manifest: &'a TransferManifest,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
  case_insensitive: bool,
  kept: &crate::kept::Kept,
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
      already_present: HashSet::new(),
      resuming_partial_dest: false,
    });
  }

  if dest.exists() && !dest.is_dir() {
    return Err(Error::Config(format!(
      "destination `{}` exists and is not a directory",
      dest.display()
    )));
  }
  let root = if dest.is_dir() && !dest.join(INCOMPLETE_MARKER).is_file() {
    dest.join(&manifest.name)
  } else {
    dest
  };
  let mut targets = Vec::with_capacity(manifest.entries.len());
  let mut seen = HashSet::with_capacity(manifest.entries.len());
  let mut seen_lower = HashSet::with_capacity(manifest.entries.len());
  let mut existing_indices = Vec::new();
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
    if case_insensitive && !seen_lower.insert(entry.path.to_lowercase()) {
      return Err(Error::Config(format!(
        "case-colliding transfer path `{}` on a case-insensitive filesystem",
        entry.path
      )));
    }
    let mut target = root.clone();
    for part in entry.path.split('/') {
      target.push(part);
    }
    if let Ok(meta) = fs::symlink_metadata(&target) {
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
        existing_indices.push(targets.len());
      }
    }
    targets.push((target, entry));
  }
  let mut already_present = HashSet::new();
  let mut resuming_partial_dest = false;
  if !overwrite && !existing_indices.is_empty() {
    let has_incomplete_marker = root.join(INCOMPLETE_MARKER).is_file();
    let is_partial_subset = existing_indices.len() < targets.len() || has_incomplete_marker;
    if !is_partial_subset {
      let (first_target, _) = &targets[existing_indices[0]];
      return Err(Error::Config(format!(
        "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
        first_target.display()
      )));
    }
    for &idx in &existing_indices {
      let (target, entry) = &targets[idx];
      // Refused before it is compared: nothing kept is read to plan.
      kept.check(target).map_err(Error::Config)?;
      if !file_matches_entry(target, entry, kept) {
        return Err(Error::Config(format!(
          "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
          target.display()
        )));
      }
      already_present.insert(entry.path.clone());
    }
    resuming_partial_dest = true;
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
    already_present,
    resuming_partial_dest,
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

/// Computes the target Unix permissions for `src_mode` / `executable`,
/// restricting group/other read-write bits when overwriting a stricter file
/// while preserving execute bits.
#[cfg(unix)]
fn compute_final_mode(
  target: &Path,
  src_mode: Option<u32>,
  executable: bool,
  overwrite: bool,
) -> u32 {
  use std::os::unix::fs::PermissionsExt;
  let mut mode = src_mode
    .map(|m| m & 0o777)
    .unwrap_or(if executable { 0o755 } else { 0o644 });
  if overwrite
    && let Ok(existing) = fs::symlink_metadata(target)
    && !existing.file_type().is_symlink()
  {
    let existing_mode = existing.permissions().mode() & 0o777;
    let rw_mask = (existing_mode & 0o666) | 0o111;
    let mut restricted = mode & rw_mask;
    if existing_mode & 0o070 == 0 {
      restricted &= !0o070;
    }
    if existing_mode & 0o007 == 0 {
      restricted &= !0o007;
    }
    mode = restricted;
  }
  mode
}

/// Applies target permissions to `tmp` and atomically publishes `tmp` to
/// `target` (using `rename` when `overwrite`, or `hard_link` + unlink with
/// `create_new` copy fallback when `!overwrite`). On error, `tmp` is NOT
/// removed by this function (caller decides whether to keep or remove it).
fn publish_temp_file(
  tmp: &Path,
  target: &Path,
  src_mode: Option<u32>,
  executable: bool,
  overwrite: bool,
) -> Result<()> {
  #[cfg(unix)]
  let final_mode = {
    use std::os::unix::fs::PermissionsExt;
    let mode = compute_final_mode(target, src_mode, executable, overwrite);
    fs::set_permissions(tmp, fs::Permissions::from_mode(mode))
      .map_err(Error::io(tmp.display().to_string()))?;
    mode
  };
  #[cfg(not(unix))]
  let _ = (src_mode, executable);

  if overwrite {
    fs::rename(tmp, target).map_err(Error::io(target.display().to_string()))?;
  } else {
    #[cfg(unix)]
    {
      match fs::hard_link(tmp, target) {
        Ok(()) => {
          let _ = fs::remove_file(tmp);
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
          return Err(Error::Config(format!(
            "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
            target.display()
          )));
        }
        Err(e)
          if matches!(
            e.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
          ) =>
        {
          use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
          let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(target)
            .map_err(|err| {
              if err.kind() == io::ErrorKind::AlreadyExists {
                Error::Config(format!(
                  "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
                  target.display()
                ))
              } else {
                Error::io(target.display().to_string())(err)
              }
            })?;
          let copy_res = (|| -> Result<()> {
            let mut src_tmp = fs::File::open(tmp).map_err(Error::io(tmp.display().to_string()))?;
            io::copy(&mut src_tmp, &mut out).map_err(Error::io(target.display().to_string()))?;
            out
              .sync_data()
              .map_err(Error::io(target.display().to_string()))?;
            Ok(())
          })();
          if let Err(err) = copy_res {
            drop(out);
            let _ = fs::remove_file(target);
            return Err(err);
          }
          let _ = fs::set_permissions(target, fs::Permissions::from_mode(final_mode));
          let _ = fs::remove_file(tmp);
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
      fs::rename(tmp, target).map_err(Error::io(target.display().to_string()))?;
    }
  }
  Ok(())
}

/// Writes `reader` atomically to `target` using a `0600` temp file created
/// with `create_new`, preserves source permissions, and publishes atomically.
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
    drop(dst);
    publish_temp_file(&tmp, target, src_mode, executable, overwrite)?;
    Ok(copied)
  })();

  if write_res.is_err() {
    let _ = fs::remove_file(&tmp);
  }
  write_res
}

/// Materializes `manifest` from `blobs` onto disk (used by unit tests).
#[cfg(test)]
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
    already_present,
    ..
  } = plan_dest(
    manifest,
    raw_dest,
    cwd,
    overwrite,
    &crate::kept::Kept::default(),
  )?;
  let needed: u64 = targets
    .iter()
    .filter(|(_, e)| !already_present.contains(&e.path))
    .map(|(_, e)| e.size)
    .fold(0u64, u64::saturating_add);
  check_disk_space(&root, needed)?;
  if manifest.is_dir {
    fs::create_dir_all(&root).map_err(Error::io(root.display().to_string()))?;
  }
  let mut total = 0u64;
  let mut written_count = already_present.len();
  for (target, entry) in &targets {
    if already_present.contains(&entry.path) {
      total = total.saturating_add(entry.size);
      continue;
    }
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

/// Direct local-to-local copy without staging through any blob store.
fn copy_local_direct(
  raw_src: &str,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
  cancel: &AtomicBool,
  kept: &crate::kept::Kept,
) -> Result<(PathBuf, PathBuf, usize, u64, usize, usize)> {
  let disc = discover_local(raw_src, cwd, cancel, kept)?;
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
    staged_hashes: Vec::new(),
    lease_id: None,
  };
  let DestPlan {
    root,
    files: targets,
    empty_dirs,
    already_present,
    ..
  } = plan_dest(&fake_manifest, raw_dest, cwd, overwrite, kept)?;
  check_dest(kept, &root, targets.iter().map(|(t, _)| t.as_path()))?;
  let needed: u64 = targets
    .iter()
    .filter(|(_, e)| !already_present.contains(&e.path))
    .map(|(_, e)| e.size)
    .fold(0u64, u64::saturating_add);
  check_disk_space(&root, needed)?;
  if disc.is_dir {
    fs::create_dir_all(&root).map_err(Error::io(root.display().to_string()))?;
  }
  let mut total = 0u64;
  let mut written_count = already_present.len();
  for ((target, entry), src_file) in targets.iter().zip(&disc.files) {
    if already_present.contains(&entry.path) {
      total = total.saturating_add(entry.size);
      continue;
    }
    if let Err(e) = check_cancelled(cancel) {
      return Err(partial_error(e, written_count, targets.len(), &root));
    }
    if let Err(e) = ensure_safe_parent(&root, target) {
      return Err(partial_error(e, written_count, targets.len(), &root));
    }
    // Judged as it is opened: a link put there since the walk opens
    // nothing kept.
    let src = match kept.open(&src_file.full) {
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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StagedFileMeta {
  hash: [u8; 32],
  size: u64,
  mtime_secs: u64,
  mtime_nanos: u32,
}

fn file_mtime(meta: &fs::Metadata) -> Option<(u64, u32)> {
  let d = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
  Some((d.as_secs(), d.subsec_nanos()))
}

fn dest_staging_key(root: &Path) -> String {
  let hex = blake3::hash(root.to_string_lossy().as_bytes()).to_hex();
  hex[..16].to_owned()
}

fn staging_path_for(root: &Path, is_dir: bool) -> PathBuf {
  let parent = root.parent().unwrap_or_else(|| Path::new("."));
  let key = dest_staging_key(root);
  if is_dir {
    parent.join(format!(".stitch-xfer-{key}"))
  } else {
    parent.join(format!(".stitch-xfer-part-{key}"))
  }
}

fn rel_to_path(base: &Path, rel: &str) -> PathBuf {
  let mut p = base.to_path_buf();
  for part in rel.split('/') {
    p.push(part);
  }
  p
}

fn part_path_in_staging(staging_dir: &Path, rel: &str) -> PathBuf {
  let mut p = rel_to_path(staging_dir, rel);
  let name = p
    .file_name()
    .and_then(|n| n.to_str())
    .unwrap_or("file")
    .to_owned();
  p.set_file_name(format!(".{name}.stitch-part"));
  p
}

fn create_private_dir(dir: &Path) -> Result<()> {
  if dir.is_dir() {
    return Ok(());
  }
  if let Some(parent) = dir.parent() {
    fs::create_dir_all(parent).map_err(Error::io(parent.display().to_string()))?;
  }
  #[cfg(unix)]
  {
    use std::os::unix::fs::DirBuilderExt;
    match fs::DirBuilder::new().mode(0o700).create(dir) {
      Ok(()) => Ok(()),
      Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
      Err(e) => Err(Error::io(dir.display().to_string())(e)),
    }
  }
  #[cfg(not(unix))]
  {
    fs::create_dir_all(dir).map_err(Error::io(dir.display().to_string()))
  }
}

fn load_staging_state(staging_dir: &Path) -> HashMap<String, StagedFileMeta> {
  let state_path = staging_dir.join(STAGING_STATE_FILE);
  fs::read(&state_path)
    .ok()
    .and_then(|b| serde_json::from_slice(&b).ok())
    .unwrap_or_default()
}

fn save_staging_state(staging_dir: &Path, state: &HashMap<String, StagedFileMeta>) {
  static STATE_SEQ: AtomicU64 = AtomicU64::new(0);
  let seq = STATE_SEQ.fetch_add(1, Ordering::Relaxed);
  let state_path = staging_dir.join(STAGING_STATE_FILE);
  let tmp = staging_dir.join(format!(
    ".{STAGING_STATE_FILE}.{}-{seq}.tmp",
    std::process::id()
  ));
  if let Ok(bytes) = serde_json::to_vec(state)
    && fs::write(&tmp, bytes).is_ok()
  {
    let _ = fs::rename(&tmp, &state_path);
  } else {
    let _ = fs::remove_file(&tmp);
  }
}

fn staged_file_is_complete(
  path: &Path,
  entry: &TransferEntry,
  cached: Option<&StagedFileMeta>,
  kept: &crate::kept::Kept,
) -> bool {
  let Ok(meta) = fs::symlink_metadata(path) else {
    return false;
  };
  if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != entry.size {
    return false;
  }
  if let Some(c) = cached
    && c.hash == entry.hash
    && c.size == entry.size
    && let Some((secs, nanos)) = file_mtime(&meta)
    && c.mtime_secs == secs
    && c.mtime_nanos == nanos
  {
    return true;
  }
  file_matches_entry(path, entry, kept)
}

async fn sleep_cancellable(dur: Duration, cancel: &AtomicBool) -> Result<()> {
  let step = Duration::from_millis(100);
  let deadline = Instant::now() + dur;
  loop {
    check_cancelled(cancel)?;
    let now = Instant::now();
    if now >= deadline {
      return Ok(());
    }
    tokio::time::sleep((deadline - now).min(step)).await;
  }
}

/// Fetches a single blob into `part_path` with exponential-backoff retries on
/// transient network/idle errors. Resets the consecutive no-progress counter
/// whenever a retry advances `part_path`'s byte offset.
async fn fetch_blob_with_retries(
  net: &stitch_net::Net,
  addr: &iroh::EndpointAddr,
  source_peer: &str,
  hash: BlobHash,
  part_path: &Path,
  cancel: &AtomicBool,
) -> Result<()> {
  let mut no_progress = 0usize;
  let mut mismatch_retried = false;
  loop {
    check_cancelled(cancel)?;
    let before = tokio::fs::metadata(part_path)
      .await
      .map(|m| m.len())
      .unwrap_or(0);
    match net
      .fetch_transfer_blob_to_path(addr.clone(), &hash, part_path, CONNECT_TIMEOUT)
      .await
    {
      Ok(outcome) if outcome.found => return Ok(()),
      Ok(_) => {
        return Err(Error::Config(format!(
          "transfer failed: source `{source_peer}` does not hold blob {hash}"
        )));
      }
      Err(stitch_net::Error::Refused(why)) => {
        return Err(Error::Config(format!(
          "transfer refused by `{source_peer}`: {why}"
        )));
      }
      Err(stitch_net::Error::Store(stitch_store::Error::Mismatch { message, .. })) => {
        if !mismatch_retried {
          mismatch_retried = true;
          eprintln!(
            "transfer: hash mismatch for {hash} from {source_peer} ({message}), retrying from byte 0"
          );
          continue;
        }
        return Err(Error::Config(format!(
          "transfer failed: blob {hash} hash mismatch from `{source_peer}` ({message})"
        )));
      }
      Err(e) => {
        let after = tokio::fs::metadata(part_path)
          .await
          .map(|m| m.len())
          .unwrap_or(0);
        if after > before {
          no_progress = 0;
        } else {
          no_progress += 1;
        }
        eprintln!(
          "transfer: blob {hash} fetch from {source_peer} failed (attempt {no_progress}/{MAX_NO_PROGRESS_RETRIES}, offset {before} -> {after}): {e}"
        );
        if no_progress > MAX_NO_PROGRESS_RETRIES {
          return Err(Error::Config(format!(
            "transfer failed fetching {hash} from `{source_peer}`: {e}"
          )));
        }
        let backoff = Duration::from_millis(250u64 << no_progress.min(5));
        sleep_cancellable(backoff, cancel).await?;
      }
    }
  }
}

/// Fetches a manifest directly onto the destination filesystem (sibling staging
/// dir for directories, partial file beside target for single files), checks
/// free disk space up front, retries transient failures while keeping completed
/// files, and atomically commits to the final destination path.
#[allow(clippy::too_many_arguments)]
async fn receive_to_dest(
  s: &Arc<Shared>,
  source_peer: &str,
  manifest: &TransferManifest,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
  allowed: Option<&Path>,
  cancel: &Arc<AtomicBool>,
  kept: &crate::kept::Kept,
) -> Result<(PathBuf, usize, u64)> {
  check_cancelled(cancel)?;
  let kept = kept.clone();
  let kept2 = kept.clone();
  let kept3 = kept.clone();
  // 1) Plan destination off the async runtime.
  let (root, already_present, resuming_partial_dest) = {
    let m = manifest.clone();
    let d = raw_dest.to_owned();
    let c = cwd.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
      let p = plan_dest(&m, &d, c.as_deref(), overwrite, &kept)?;
      check_dest(&kept, &p.root, p.files.iter().map(|(t, _)| t.as_path()))?;
      Ok::<_, Error>((p.root, p.already_present, p.resuming_partial_dest))
    })
    .await
    .map_err(|e| Error::Config(e.to_string()))??
  };
  // What was judged or approved is what is written.
  if let Some(allowed) = allowed
    && allowed != root
  {
    return Err(Error::Config(format!(
      "the destination changed since this was allowed (`{}`, now `{}`): nothing written",
      allowed.display(),
      root.display()
    )));
  }

  let staging_path = staging_path_for(&root, manifest.is_dir);
  let dest_lock = s.transfer_partials.lock_for(&staging_path);
  let _dest_guard = dest_lock.lock().await;
  let mut active_guard = PartialActiveGuard::new(s.clone(), staging_path.clone(), manifest.is_dir);

  // 2) Inspect any existing resumable staging state & check free disk space up front.
  let (staged_state, already_staged, needed_bytes) = {
    let m = manifest.clone();
    let st_path = staging_path.clone();
    let rt = root.clone();
    let present = already_present.clone();
    tokio::task::spawn_blocking(move || -> Result<_> {
      let mut state_map = if m.is_dir && st_path.is_dir() {
        load_staging_state(&st_path)
      } else {
        HashMap::new()
      };
      let mut staged_done = HashSet::new();
      let mut needed = 0u64;
      if m.is_dir {
        for entry in &m.entries {
          if present.contains(&entry.path) {
            continue;
          }
          let staged_file = rel_to_path(&st_path, &entry.path);
          if staged_file_is_complete(&staged_file, entry, state_map.get(&entry.path), &kept3) {
            staged_done.insert(entry.path.clone());
          } else {
            let part = part_path_in_staging(&st_path, &entry.path);
            let have = fs::metadata(&part).map(|meta| meta.len()).unwrap_or(0);
            needed = needed.saturating_add(entry.size.saturating_sub(have));
            state_map.remove(&entry.path);
          }
        }
      } else if let Some(entry) = m.entries.first() {
        let have = fs::metadata(&st_path).map(|meta| meta.len()).unwrap_or(0);
        needed = entry.size.saturating_sub(have);
      }
      check_disk_space(&rt, needed)?;
      Ok((state_map, staged_done, needed))
    })
    .await
    .map_err(|e| Error::Config(e.to_string()))??
  };
  let _ = needed_bytes;

  // 3) Group entries still needing download by unique hash (dedup over wire).
  struct BlobJob {
    hash: [u8; 32],
    primary_rel: String,
    duplicates: Vec<String>,
  }
  let mut jobs: Vec<BlobJob> = Vec::new();
  let mut hash_to_job: HashMap<[u8; 32], usize> = HashMap::new();
  let mut local_copies: Vec<(String, String)> = Vec::new();
  let mut staged_by_hash: HashMap<[u8; 32], String> = HashMap::new();
  if manifest.is_dir {
    for entry in &manifest.entries {
      if already_staged.contains(&entry.path) {
        staged_by_hash
          .entry(entry.hash)
          .or_insert_with(|| entry.path.clone());
      }
    }
  }
  for entry in &manifest.entries {
    if already_present.contains(&entry.path) || already_staged.contains(&entry.path) {
      continue;
    }
    if manifest.is_dir
      && let Some(existing_rel) = staged_by_hash.get(&entry.hash)
    {
      local_copies.push((existing_rel.clone(), entry.path.clone()));
      continue;
    }
    if let Some(&idx) = hash_to_job.get(&entry.hash) {
      jobs[idx].duplicates.push(entry.path.clone());
    } else {
      let idx = jobs.len();
      hash_to_job.insert(entry.hash, idx);
      jobs.push(BlobJob {
        hash: entry.hash,
        primary_rel: entry.path.clone(),
        duplicates: Vec::new(),
      });
    }
  }

  let shared_state = Arc::new(Mutex::new(staged_state));

  // 4) Fetch remaining blobs over dedicated transfer connection with retries.
  if !jobs.is_empty() {
    if manifest.is_dir {
      let st_path = staging_path.clone();
      tokio::task::spawn_blocking(move || create_private_dir(&st_path))
        .await
        .map_err(|e| Error::Config(e.to_string()))??;
    }
    let net = s
      .net()
      .ok_or_else(|| Error::Config("networking is not running on this node".into()))?;
    let state = s.state().clone();
    let peer_name = source_peer.to_owned();
    let peer = tokio::task::spawn_blocking(move || state.find_peer(&peer_name))
      .await
      .map_err(|e| Error::Config(e.to_string()))??
      .ok_or_else(|| Error::Config(format!("unknown peer `{source_peer}`")))?;
    let addr = peer.addr()?;

    let is_dir = manifest.is_dir;
    let total_entries = manifest.entries.len();
    let mut completed_count = already_present.len() + already_staged.len();
    let mut failed_count = 0usize;
    let mut last_err: Option<Error> = None;

    let mut iter = jobs.into_iter();
    let mut running = FuturesUnordered::new();
    loop {
      while running.len() < BLOB_CONCURRENCY
        && !cancel.load(Ordering::Relaxed)
        && let Some(job) = iter.next()
      {
        let addr = addr.clone();
        let source_peer = source_peer.to_owned();
        let staging_path = staging_path.clone();
        let shared_state = shared_state.clone();
        let cancel = cancel.clone();
        running.push(async move {
          let hash = BlobHash(blake3::Hash::from_bytes(job.hash));
          let part_path = if is_dir {
            part_path_in_staging(&staging_path, &job.primary_rel)
          } else {
            staging_path.clone()
          };
          if is_dir {
            let p = part_path.clone();
            let base = staging_path.clone();
            tokio::task::spawn_blocking(move || ensure_safe_parent(&base, &p))
              .await
              .map_err(|e| Error::Config(e.to_string()))??;
          }
          fetch_blob_with_retries(net, &addr, &source_peer, hash, &part_path, &cancel).await?;
          let mut added = 1usize;
          if is_dir {
            let base = staging_path.clone();
            let primary_rel = job.primary_rel.clone();
            let dups = job.duplicates;
            let hash_bytes = job.hash;
            let state_arc = shared_state.clone();
            let cancel2 = cancel.clone();
            added += dups.len();
            tokio::task::spawn_blocking(move || -> Result<()> {
              let primary_final = rel_to_path(&base, &primary_rel);
              ensure_safe_parent(&base, &primary_final)?;
              fs::rename(&part_path, &primary_final)
                .map_err(Error::io(primary_final.display().to_string()))?;
              let record = |map: &mut HashMap<String, StagedFileMeta>, rel: &str, p: &Path| {
                if let Ok(meta) = fs::metadata(p)
                  && let Some((secs, nanos)) = file_mtime(&meta)
                {
                  map.insert(
                    rel.to_owned(),
                    StagedFileMeta {
                      hash: hash_bytes,
                      size: meta.len(),
                      mtime_secs: secs,
                      mtime_nanos: nanos,
                    },
                  );
                }
              };
              for dup_rel in &dups {
                check_cancelled(&cancel2)?;
                let dup_final = rel_to_path(&base, dup_rel);
                ensure_safe_parent(&base, &dup_final)?;
                let src = fs::File::open(&primary_final)
                  .map_err(Error::io(primary_final.display().to_string()))?;
                write_file_atomic(src, &dup_final, Some(0o600), false, true, &cancel2)?;
              }
              let mut map = state_arc.lock().expect("staging state lock");
              record(&mut map, &primary_rel, &primary_final);
              for dup_rel in &dups {
                record(&mut map, dup_rel, &rel_to_path(&base, dup_rel));
              }
              save_staging_state(&base, &map);
              Ok(())
            })
            .await
            .map_err(|e| Error::Config(e.to_string()))??;
          }
          Ok::<usize, Error>(added)
        });
      }
      match running.next().await {
        Some(Ok(n)) => completed_count += n,
        Some(Err(e)) => {
          failed_count += 1;
          last_err = Some(e);
        }
        None => break,
      }
    }
    if failed_count > 0 {
      let detail = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| format!("could not fetch {failed_count} blob(s) from {source_peer}"));
      let progress = if completed_count > 0 && total_entries > 1 {
        format!(" ({completed_count}/{total_entries} files completed and kept for resume)")
      } else {
        String::new()
      };
      return Err(Error::Config(format!("{detail}{progress}")));
    }
  }

  // Copy any local duplicate entries whose primary was already staged before this run.
  if manifest.is_dir && !local_copies.is_empty() {
    let base = staging_path.clone();
    let cancel2 = cancel.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
      for (src_rel, dst_rel) in local_copies {
        check_cancelled(&cancel2)?;
        let src_path = rel_to_path(&base, &src_rel);
        let dst_path = rel_to_path(&base, &dst_rel);
        ensure_safe_parent(&base, &dst_path)?;
        let src = fs::File::open(&src_path).map_err(Error::io(src_path.display().to_string()))?;
        write_file_atomic(src, &dst_path, Some(0o600), false, true, &cancel2)?;
      }
      Ok(())
    })
    .await
    .map_err(|e| Error::Config(e.to_string()))??;
  }

  // 5) Commit staged files atomically to the final destination path.
  let m = manifest.clone();
  let d = raw_dest.to_owned();
  let c = cwd.map(Path::to_path_buf);
  let st_path = staging_path.clone();
  let cancel2 = cancel.clone();
  let committed = tokio::task::spawn_blocking(move || -> Result<(PathBuf, usize, u64)> {
    check_cancelled(&cancel2)?;
    let plan = plan_dest(&m, &d, c.as_deref(), overwrite, &kept2)?;
    check_dest(
      &kept2,
      &plan.root,
      plan.files.iter().map(|(t, _)| t.as_path()),
    )?;
    let _ = resuming_partial_dest;
    if !m.is_dir {
      let (target, entry) = &plan.files[0];
      ensure_safe_parent(&plan.root, target)?;
      publish_temp_file(&st_path, target, entry.mode, entry.executable, overwrite)?;
      return Ok((plan.root, 1, entry.size));
    }

    // Directory transfer: create staging_dir if manifest had 0 files (empty dirs only).
    create_private_dir(&st_path)?;
    let _ = fs::remove_file(st_path.join(STAGING_STATE_FILE));

    let total_bytes: u64 = m
      .entries
      .iter()
      .map(|e| e.size)
      .fold(0u64, u64::saturating_add);
    let file_count = m.entries.len();

    if !plan.root.exists() {
      // Fast atomic directory commit: set permissions inside staging_dir, create
      // empty dirs, then rename staging_dir -> root in a single atomic operation.
      for entry in &m.entries {
        let staged = rel_to_path(&st_path, &entry.path);
        #[cfg(unix)]
        {
          use std::os::unix::fs::PermissionsExt;
          let mode = compute_final_mode(&staged, entry.mode, entry.executable, false);
          fs::set_permissions(&staged, fs::Permissions::from_mode(mode))
            .map_err(Error::io(staged.display().to_string()))?;
        }
      }
      for rel in &m.empty_dirs {
        let dir_path = rel_to_path(&st_path, rel);
        ensure_safe_parent(&st_path, &dir_path)?;
        fs::create_dir_all(&dir_path).map_err(Error::io(dir_path.display().to_string()))?;
      }
      if let Some(parent) = plan.root.parent() {
        fs::create_dir_all(parent).map_err(Error::io(parent.display().to_string()))?;
      }
      #[cfg(unix)]
      {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&st_path, fs::Permissions::from_mode(0o755));
      }
      fs::rename(&st_path, &plan.root).map_err(|e| {
        if !overwrite
          && matches!(
            e.kind(),
            io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
          )
        {
          Error::Config(format!(
            "destination `{}` already exists (pass `--force` / `overwrite: true` to replace)",
            plan.root.display()
          ))
        } else {
          Error::io(plan.root.display().to_string())(e)
        }
      })?;
      return Ok((plan.root, file_count, total_bytes));
    }

    // Merging into an existing directory (overwrite=true or resuming partial dest):
    // mark incomplete during the move, atomically publish each file, then clean up.
    fs::create_dir_all(&plan.root).map_err(Error::io(plan.root.display().to_string()))?;
    let marker = plan.root.join(INCOMPLETE_MARKER);
    let _ = fs::write(&marker, b"");
    let mut written_count = plan.already_present.len();
    for (target, entry) in &plan.files {
      if plan.already_present.contains(&entry.path) {
        continue;
      }
      if let Err(e) = check_cancelled(&cancel2) {
        return Err(partial_error(
          e,
          written_count,
          plan.files.len(),
          &plan.root,
        ));
      }
      if let Err(e) = ensure_safe_parent(&plan.root, target) {
        return Err(partial_error(
          e,
          written_count,
          plan.files.len(),
          &plan.root,
        ));
      }
      let staged = rel_to_path(&st_path, &entry.path);
      if let Err(e) = publish_temp_file(&staged, target, entry.mode, entry.executable, overwrite) {
        return Err(partial_error(
          e,
          written_count,
          plan.files.len(),
          &plan.root,
        ));
      }
      written_count += 1;
    }
    for dir_path in &plan.empty_dirs {
      ensure_safe_parent(&plan.root, dir_path)?;
      fs::create_dir_all(dir_path).map_err(Error::io(dir_path.display().to_string()))?;
    }
    let _ = fs::remove_file(&marker);
    let _ = fs::remove_dir_all(&st_path);
    Ok((plan.root, file_count, total_bytes))
  })
  .await
  .map_err(|e| Error::Config(e.to_string()))??;

  active_guard.mark_completed();
  drop(active_guard);
  drop(_dest_guard);
  s.transfer_partials.prune_lock(&staging_path);
  Ok(committed)
}

/// Sends a `Question` to peer `node` using `ask_within` (no short RPC
/// timeout, cancelled if the caller drops) and decodes its `Reply`.
async fn ask_peer(s: &Arc<Shared>, node: &str, question: &Question) -> Result<Reply> {
  let (net, addr) = resolve_peer_addr(s, node).await?;
  let bytes = postcard::to_stdvec(question).map_err(|e| Error::Protocol(e.to_string()))?;
  let answered = net
    .ask_within(addr, bytes, CONNECT_TIMEOUT)
    .await
    .map_err(|e| Error::Config(format!("could not reach `{node}`: {e:?}")))?;
  postcard::from_bytes::<Reply>(&answered).map_err(|e| Error::Protocol(e.to_string()))
}

/// Sends an idempotent quick `Question` (such as `TransferRelease`) using
/// `ask_again_within`, retrying on stale/dropped connections.
async fn ask_peer_again(
  s: &Arc<Shared>,
  node: &str,
  question: &Question,
  reply_timeout: Duration,
) -> Result<Reply> {
  let (net, addr) = resolve_peer_addr(s, node).await?;
  let bytes = postcard::to_stdvec(question).map_err(|e| Error::Protocol(e.to_string()))?;
  let answered = net
    .ask_again_within(addr, bytes, CONNECT_TIMEOUT, reply_timeout)
    .await
    .map_err(|e| Error::Config(format!("could not reach `{node}`: {e:?}")))?;
  postcard::from_bytes::<Reply>(&answered).map_err(|e| Error::Protocol(e.to_string()))
}

async fn resolve_peer_addr<'a>(
  s: &'a Arc<Shared>,
  node: &str,
) -> Result<(&'a stitch_net::Net, iroh::EndpointAddr)> {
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
  Ok((net, addr))
}

/// What an "always" answer allows in the thread's place, as
/// `[shell.places]` keeps it: sending from or to another node where the
/// thread runs, and, on the node asked, each side of a transfer. One that
/// replaces files is granted apart.
/// Never a shell's prefix (`Shared::live_for` leaves them out).
const GRANT_ASK: &str = "transfer:call";
const GRANT_ASK_FORCE: &str = "transfer:call-overwrite";
const GRANT_READ: &str = "transfer:read";
const GRANT_WRITE: &str = "transfer:write";
const GRANT_WRITE_FORCE: &str = "transfer:write-overwrite";

/// Whether a place's grant is a transfer's, not a command's prefix.
pub(crate) fn is_grant(grant: &str) -> bool {
  grant.starts_with("transfer:")
}

/// Whether `grant` was given in a place: replacing files covers not
/// replacing any.
fn granted_in(s: &Shared, place: &str, grant: &str) -> bool {
  let given = s.granted(place);
  let has = |g: &str| given.iter().any(|x| x == g);
  has(grant)
    || (grant == GRANT_ASK && has(GRANT_ASK_FORCE))
    || (grant == GRANT_WRITE && has(GRANT_WRITE_FORCE))
}

/// Existing files a transfer replaces.
#[derive(Clone, Debug, Default)]
struct Replaced {
  files: usize,
  bytes: u64,
  /// The first few, as the guard reads them.
  some: Vec<String>,
}

impl Replaced {
  /// Every file at or under `path` (as many as a transfer may carry):
  /// what one may replace there, before what it carries is known.
  fn under(path: &Path) -> Replaced {
    let mut files = Vec::new();
    let mut dirs = vec![path.to_owned()];
    while let Some(p) = dirs.pop() {
      if files.len() >= MAX_FILES {
        break;
      }
      match fs::symlink_metadata(&p) {
        Ok(m) if m.is_dir() => {
          dirs.extend(
            fs::read_dir(&p)
              .into_iter()
              .flatten()
              .flatten()
              .map(|e| e.path()),
          );
        }
        Ok(_) => files.push(p),
        Err(_) => {}
      }
    }
    files.sort();
    Replaced::of(files.iter().map(PathBuf::as_path))
  }

  fn of<'a>(targets: impl Iterator<Item = &'a Path>) -> Replaced {
    let mut r = Replaced::default();
    for t in targets {
      let Ok(meta) = fs::symlink_metadata(t) else {
        continue;
      };
      r.files += 1;
      r.bytes += meta.len();
      if r.some.len() < 10 {
        r.some.push(t.display().to_string());
      }
    }
    r
  }
}

/// A side of a transfer this node is asked for.
struct Side {
  /// As the question says it.
  command: String,
  grant: &'static str,
  /// The very same transfer, for `TransferAllowed`.
  key: String,
  /// What the hazard guard judges in auto mode; none: it replaces nothing
  /// here (a read, or new files), so there is nothing to judge.
  judged: Option<Value>,
}

/// The thread's place, for its approval mode and grants. A thread started
/// a moment ago may not be here yet: its node is asked for it once.
async fn place_of(
  s: &Arc<Shared>,
  asker_peer: &str,
  thread: &RecordId,
) -> Option<crate::place::Place> {
  if let Ok((_, place)) = s.thread_place(thread) {
    return Some(place);
  }
  let synced = crate::node::sync_all(s, Some(asker_peer));
  let _ = tokio::time::timeout(Duration::from_secs(10), synced).await;
  s.thread_place(thread).ok().map(|(_, place)| place)
}

/// Refuses a thread that is read-only now (the user may have switched it
/// while a question waited).
fn read_only_now(s: &Shared, thread: &RecordId) -> std::result::Result<(), String> {
  let index = s.state().index.lock().expect("index lock");
  if crate::meta::read_only(&index, thread) {
    return Err("read-only thread cannot transfer files".into());
  }
  Ok(())
}

/// Enforces this node's own approval policy for a side of a transfer an
/// agent on another node asked for (`caller: Some(..)`; the user's own
/// `stitch cp` runs directly), by the mode where its thread works: yolo
/// runs it; auto runs it unless it replaces files here and the hazard
/// guard flags that; the others ask, "always" granting it in that place.
async fn authorize_remote(
  s: &Arc<Shared>,
  asker_peer: &str,
  caller: Option<&TransferCaller>,
  side: &Side,
) -> std::result::Result<(), String> {
  let Some(c) = caller else {
    return Ok(());
  };
  let node = s.state().node.to_string();
  let thread: RecordId = c.thread.parse().map_err(|e| format!("{e}"))?;
  let repo: RepoId = c.repo.parse().map_err(|e| format!("{e}"))?;
  let root = s
    .state()
    .root(&repo)
    .ok_or_else(|| format!("repository {} is not held on {node}", c.repo))?;
  let place = place_of(s, asker_peer, &thread).await;
  read_only_now(s, &thread)?;
  let mode = match &place {
    Some(p) => s.approval_in(p),
    // Its place may be stricter than the node: auto asks then.
    None => match s.approval() {
      mode if mode == crate::rules::AUTO => "ask".into(),
      mode => mode,
    },
  };
  if mode == "allow" {
    return Ok(());
  }
  if s.transfer_allowed.has(&side.key) {
    return Ok(());
  }
  let key = place.map(|p| p.key());
  let mut verdict = None;
  if mode == crate::rules::AUTO {
    let Some(input) = &side.judged else {
      return Ok(());
    };
    let guard = crate::hazard::Guard::for_thread(s, &thread, crate::hazard::Role::User);
    verdict = guard
      .check(crate::hazard::Action::Tool {
        name: "transfer".into(),
        input: input.clone(),
      })
      .await;
    match &verdict {
      Some(v) if v.fails() => {
        return Err(format!("on {node}: {}", crate::hazard::unavailable(v)));
      }
      Some(v) if v.asks() => {}
      _ => return Ok(()),
    }
  } else if key.as_ref().is_some_and(|k| granted_in(s, k, side.grant)) {
    return Ok(());
  }
  let guarded = verdict.is_some();
  let stopped = verdict
    .as_ref()
    .map(crate::hazard::declined)
    .unwrap_or_default();
  let approver = crate::detached::headless_for(
    s.clone(),
    root,
    Some(ForPeer {
      peer: asker_peer.to_owned(),
      withdrawn: "withdrawn: the caller is gone",
    }),
  );
  // Yolo turned on, or this granted by another question's "always",
  // answers it; what the guard stopped is the user's alone.
  let allowed_now = (!guarded).then(|| -> Arc<dyn Fn() -> bool + Send + Sync> {
    let (weak, thread, key, grant) = (Arc::downgrade(s), thread.clone(), key.clone(), side.grant);
    Arc::new(move || {
      weak.upgrade().is_some_and(|s| {
        s.approval_of_thread(&thread) == "allow"
          || key.as_ref().is_some_and(|k| granted_in(&s, k, grant))
      })
    })
  });
  let decision = approver(ApprovalRequest {
    grant: match (&key, guarded) {
      (Some(_), false) => vec![side.grant.into()],
      _ => Vec::new(),
    },
    allowed_now,
    user_only: guarded,
    verdict: verdict.clone(),
    ..ApprovalRequest::new(
      thread.clone(),
      SESSION.into(),
      crate::hazard::question(&side.command, verdict.as_ref()),
    )
  })
  .await;
  if !decision.allow {
    let why = decision
      .reason
      .map(|r| format!(" ({r})"))
      .unwrap_or_default();
    return Err(format!("transfer declined on {node}{why}{stopped}"));
  }
  read_only_now(s, &thread)?;
  s.transfer_allowed.add(side.key.clone());
  Ok(())
}

/// Answers `Question::TransferStage` on this node: hashes source files in place
/// and registers a direct-source lease (zero staging copy into `<data>/transfers`).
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
  let side = Side {
    key: allowed_key(caller, &cmd),
    command: cmd,
    grant: GRANT_READ,
    judged: None,
  };
  if let Err(e) = authorize_remote(s, asker_peer, caller, &side).await {
    return Reply::Error(e);
  }
  let (_guard, cancel) = CancelGuard::new();
  let s2 = s.clone();
  let raw = path.to_owned();
  let kept = kept_from(s, caller);
  match tokio::task::spawn_blocking(move || {
    stage_local(s2.state().transfer_sources(), &raw, None, &cancel, &kept)
  })
  .await
  {
    Ok(Ok((manifest, _))) => match serde_json::to_string(&manifest) {
      Ok(json) => Reply::Lines(vec![json]),
      Err(e) => {
        if let Some(lease) = manifest.lease_id {
          s.state().transfer_sources().release_lease(lease);
        }
        Reply::Error(e.to_string())
      }
    },
    Ok(Err(e)) => Reply::Error(e.to_string()),
    Err(e) => Reply::Error(e.to_string()),
  }
}

/// What names a transfer in `TransferAllowed`: who asked it, and what.
fn allowed_key(caller: Option<&TransferCaller>, what: &str) -> String {
  format!("{} {what}", caller.map_or("", |c| c.thread.as_str()))
}

/// What a manifest would write, by content (its lease is each try's own).
fn content_of(manifest: &TransferManifest) -> String {
  let what = json!([
    manifest.is_dir,
    manifest.name,
    manifest.entries,
    manifest.empty_dirs
  ]);
  blake3::hash(what.to_string().as_bytes())
    .to_hex()
    .to_string()
}

/// What a transfer asked by a thread on another node neither reads nor
/// writes here: this node's own secrets, whatever that thread's sandbox
/// is there. The user's own `stitch cp` (no caller) is the user's.
fn kept_from(s: &Shared, caller: Option<&TransferCaller>) -> crate::kept::Kept {
  match caller {
    Some(_) => crate::kept::Kept::secrets(&s.data),
    None => crate::kept::Kept::default(),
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
  // Plan destination first (off the async runtime) so the approval prompt
  // displays the exact final target path (e.g. `/home/u/.bashrc`, not `/home/u`)
  // and conflicts fail before any approval or blob fetch.
  let manifest_check = manifest.clone();
  let dest_check = dest.to_owned();
  let kept = kept_from(s, caller);
  let kept_check = kept.clone();
  let (planned_root, replaced) = match tokio::task::spawn_blocking(move || {
    let p = plan_dest(&manifest_check, &dest_check, None, overwrite, &kept_check)?;
    check_dest(
      &kept_check,
      &p.root,
      p.files.iter().map(|(t, _)| t.as_path()),
    )?;
    // Without `overwrite` what is there already is the same (a resume).
    let replaced = if overwrite {
      Replaced::of(p.files.iter().map(|(t, _)| t.as_path()))
    } else {
      Replaced::default()
    };
    Ok::<_, Error>((p.root, replaced))
  })
  .await
  {
    Ok(Ok(planned)) => planned,
    Ok(Err(e)) => return Reply::Error(e.to_string()),
    Err(e) => return Reply::Error(e.to_string()),
  };
  let source_node = from_peer.unwrap_or(asker_peer);
  let flag = if overwrite { " --force" } else { "" };
  let cmd = format!(
    "transfer write{flag} {} on {} ({} file(s), {}, from {source_node})",
    sh_quote(&planned_root.display().to_string()),
    s.state().node,
    manifest.entries.len(),
    format_bytes(manifest.total_bytes),
  );
  let side = Side {
    key: allowed_key(caller, &format!("{cmd} {}", content_of(&manifest))),
    command: cmd,
    grant: if overwrite {
      GRANT_WRITE_FORCE
    } else {
      GRANT_WRITE
    },
    judged: (replaced.files > 0).then(|| {
      json!({
        "write_to": planned_root.display().to_string(),
        "on_node": s.state().node.to_string(),
        "from_node": source_node,
        "files": manifest.entries.len(),
        "size": format_bytes(manifest.total_bytes),
        "replaces_existing_files": replaced.files,
        "replaced_size": format_bytes(replaced.bytes),
        "some_replaced": replaced.some,
      })
    }),
  };
  if let Err(e) = authorize_remote(s, asker_peer, caller, &side).await {
    return Reply::Error(e);
  }
  let (_cancel_guard, cancel) = CancelGuard::new();
  let skipped_symlinks = manifest.skipped_symlinks;
  let skipped_special = manifest.skipped_special;
  match receive_to_dest(
    s,
    source_node,
    &manifest,
    dest,
    None,
    // Allowed as replacing nothing: a file put there since is not replaced.
    overwrite && (caller.is_none() || replaced.files > 0),
    Some(&planned_root),
    &cancel,
    &kept,
  )
  .await
  {
    Ok((written_path, files, bytes)) => {
      s.transfer_allowed.done(&side.key);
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
    Err(e) => Reply::Error(e.to_string()),
  }
}

/// Answers `Question::TransferCleanup`: releases matching direct-source hashes
/// and decrements refcounts in the isolated transfer store (for older peers).
pub(crate) fn answer_cleanup(s: &Shared, hashes: &[[u8; 32]]) -> Reply {
  s.state().transfer_sources().release_hashes(hashes);
  s.transfer_staged.release(&s.transfer_blobs, hashes);
  Reply::Ok
}

/// Answers `Question::TransferRelease`: idempotently releases a direct-source
/// transfer lease on this node.
pub(crate) fn answer_release(s: &Shared, lease: u64) -> Reply {
  s.state().transfer_sources().release_lease(lease);
  Reply::Ok
}

/// Releases a remote sender's transfer lease (or staged hashes for older
/// peers), retrying across transient connection drops so cleanup is reliable.
async fn cleanup_remote_lease(
  s: &Arc<Shared>,
  node: &str,
  lease_id: Option<u64>,
  hashes: Vec<[u8; 32]>,
) {
  let reply_timeout = Duration::from_secs(10);
  if let Some(lease) = lease_id {
    for attempt in 0..3 {
      match ask_peer_again(s, node, &Question::TransferRelease { lease }, reply_timeout).await {
        Ok(Reply::Ok) => return,
        Ok(Reply::Error(msg)) if msg.contains("does not know") => break,
        Ok(_) => return,
        Err(_) if attempt < 2 => {
          tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
        }
        Err(_) => return,
      }
    }
  }
  if hashes.is_empty() {
    return;
  }
  for attempt in 0..2 {
    if ask_peer_again(
      s,
      node,
      &Question::TransferCleanup {
        hashes: hashes.clone(),
      },
      reply_timeout,
    )
    .await
    .is_ok()
    {
      return;
    }
    if attempt == 0 {
      tokio::time::sleep(Duration::from_millis(250)).await;
    }
  }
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
  kept: &crate::kept::Kept,
) -> Result<TransferResult> {
  let me = s.state().node.to_string();
  let kept = kept.clone();
  let src = parse_endpoint(from, &me)?;
  let dst = parse_endpoint(to, &me)?;
  match (src, dst) {
    (Endpoint::Local(src_path), Endpoint::Local(dst_path)) => {
      let (_guard, cancel) = CancelGuard::new();
      let cwd = cwd.map(Path::to_path_buf);
      let (from_path, to_path, files, bytes, skipped_symlinks, skipped_special) =
        tokio::task::spawn_blocking(move || {
          copy_local_direct(
            &src_path,
            &dst_path,
            cwd.as_deref(),
            overwrite,
            &cancel,
            &kept,
          )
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
      let (_cancel_guard, cancel) = CancelGuard::new();
      let s2 = s.clone();
      let cwd = cwd.map(Path::to_path_buf);
      let (manifest, staged_path) = tokio::task::spawn_blocking(move || {
        stage_local(
          s2.state().transfer_sources(),
          &src_path,
          cwd.as_deref(),
          &cancel,
          &kept,
        )
      })
      .await
      .map_err(|e| Error::Config(e.to_string()))??;
      struct ReleaseLeaseOnDrop {
        s: Arc<Shared>,
        lease: Option<u64>,
      }
      impl Drop for ReleaseLeaseOnDrop {
        fn drop(&mut self) {
          if let Some(lease) = self.lease {
            self.s.state().transfer_sources().release_lease(lease);
          }
        }
      }
      let _lease_guard = ReleaseLeaseOnDrop {
        s: s.clone(),
        lease: manifest.lease_id,
      };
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
      .await?;
      let mut res = parse_result_reply(reply, &node)?;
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
      let lease_id = manifest.lease_id;
      let staged_hashes = manifest.staged_hashes.clone();
      let (_cancel_guard, cancel) = CancelGuard::new();
      let skipped_symlinks = manifest.skipped_symlinks;
      let skipped_special = manifest.skipped_special;
      let res = receive_to_dest(
        s, &node, &manifest, &dst_path, cwd, overwrite, None, &cancel, &kept,
      )
      .await;
      cleanup_remote_lease(s, &node, lease_id, staged_hashes).await;
      let (written_path, files, bytes) = res?;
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
      let lease_id = manifest.lease_id;
      let staged_hashes = manifest.staged_hashes.clone();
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
      cleanup_remote_lease(s, &src_node, lease_id, staged_hashes).await;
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
       unless `overwrite: true`. In a conversation, one that takes longer than a minute (large, \
       or waiting for the user's approval on the other node) goes on as a job: the call returns, \
       and the thread is told when it ends."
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

/// The session name a transfer's questions carry.
const SESSION: &str = "transfer";

/// How long the tool's call waits for its transfer before it goes on as a
/// job, in milliseconds (a test shortens it).
#[doc(hidden)]
pub static CALL_WAITS_MS: AtomicU64 = AtomicU64::new(60_000);

/// A running task, stopped when dropped.
struct Task<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for Task<T> {
  fn drop(&mut self) {
    self.0.abort();
  }
}

/// The questions of `thread` its transfers wait on: this node's, or synced
/// from the one that asks.
fn waits_for(s: &Shared, thread: &RecordId) -> Vec<stitch_store::IndexedRecord> {
  let Ok((root, _)) = s.thread_place(thread) else {
    return Vec::new();
  };
  let mut open = crate::detached::open_questions(s, &root, thread).unwrap_or_default();
  open.retain(|q| q.fields.get("session").and_then(Value::as_str) == Some(SESSION));
  open
}

/// Judges, as `edit_file` is, replacing files here: a remote side is
/// judged by its own node. `Ok(None)`: it runs.
async fn judge_here(
  hazard: Option<&crate::hazard::Guard>,
  me: &str,
  cwd: Option<&Path>,
  from: &str,
  to: &str,
  overwrite: bool,
) -> Result<Option<crate::hazard::Verdict>> {
  let (Some(guard), true, Endpoint::Local(dest)) = (hazard, overwrite, parse_endpoint(to, me)?)
  else {
    return Ok(None);
  };
  let mut dest = resolve_local_path(&dest, cwd)?;
  // Into a directory it goes by its source's name, when that says one.
  let name = match parse_endpoint(from, me)? {
    Endpoint::Local(p) => resolve_local_path(&p, cwd)?
      .file_name()
      .map(|n| n.to_string_lossy().into_owned()),
    Endpoint::Remote { path, .. } => path
      .trim_end_matches('/')
      .rsplit('/')
      .next()
      .map(str::to_owned),
  };
  if let Some(name) = name.filter(|n| valid_name(n) && n != "~")
    && dest.is_dir()
    && !dest.join(INCOMPLETE_MARKER).is_file()
  {
    dest.push(name);
  }
  let there = tokio::task::spawn_blocking({
    let dest = dest.clone();
    move || Replaced::under(&dest)
  })
  .await
  .map_err(|e| Error::Config(e.to_string()))?;
  if there.files == 0 {
    return Ok(None);
  }
  let Some(v) = guard
    .check(crate::hazard::Action::Tool {
      name: SESSION.into(),
      input: json!({
        "write_to": dest.display().to_string(),
        "on_node": me,
        "from": from,
        "existing_files_there_it_may_replace": there.files,
        "existing_size": format_bytes(there.bytes),
        "some_existing": there.some,
      }),
    })
    .await
  else {
    return Ok(None);
  };
  crate::hazard::record(&v);
  if v.fails() {
    return Err(Error::Config(crate::hazard::unavailable(&v)));
  }
  Ok(v.asks().then_some(v))
}

/// Runs the `transfer` agent tool with approval and mode checks here
/// (each other node makes its own, `authorize_remote`). `unasked`: the
/// thread's calls run without asking (yolo; auto, where `hazard` judges
/// what replaces files here).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn tool(
  s: &Arc<Shared>,
  thread: &RecordId,
  asker: &Asker,
  unasked: bool,
  hazard: Option<&crate::hazard::Guard>,
  fixer: bool,
  cwd: Option<&Path>,
  input: Value,
  kept: &crate::kept::Kept,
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
  let (root, place) = s.thread_place(thread)?;
  let flag = if args.overwrite { " --force" } else { "" };
  let from_q = format_endpoint_for_approval(&args.from, &me, cwd);
  let to_q = format_endpoint_for_approval(&args.to, &me, cwd);
  let place = place.key();
  let grant = if args.overwrite {
    GRANT_ASK_FORCE
  } else {
    GRANT_ASK
  };
  let verdict = if unasked {
    judge_here(hazard, &me, cwd, &args.from, &args.to, args.overwrite).await?
  } else {
    None
  };
  let guarded = verdict.is_some();
  if guarded || (!unasked && !granted_in(s, &place, grant)) {
    let stopped = verdict
      .as_ref()
      .map(crate::hazard::declined)
      .unwrap_or_default();
    let Some(approver) = &asker.approver else {
      return Err(Error::Config(format!(
        "transferring files needs user approval, and this thread has no approver{stopped}"
      )));
    };
    let cmd = format!("stitch cp{flag} {from_q} {to_q}");
    let allowed_now = (!guarded).then(|| -> Arc<dyn Fn() -> bool + Send + Sync> {
      let (weak, place, thread) = (Arc::downgrade(s), place.clone(), thread.clone());
      Arc::new(move || {
        weak.upgrade().is_some_and(|s| {
          s.approval_of_thread(&thread) == "allow" || granted_in(&s, &place, grant)
        })
      })
    });
    let decision = approver(ApprovalRequest {
      grant: if guarded {
        Vec::new()
      } else {
        vec![grant.into()]
      },
      allowed_now,
      user_only: guarded,
      verdict: verdict.clone(),
      ..ApprovalRequest::new(
        thread.clone(),
        SESSION.into(),
        crate::hazard::question(&cmd, verdict.as_ref()),
      )
    })
    .await;
    if !decision.allow {
      let why = decision
        .reason
        .map(|r| format!(": {r}"))
        .unwrap_or_default();
      return Err(Error::Config(format!("transfer declined{why}{stopped}")));
    }
    read_only_now(s, thread).map_err(Error::Config)?;
  }
  let caller = TransferCaller {
    thread: thread.to_string(),
    repo: root.repo().to_string(),
  };
  let mut task = Task(tokio::spawn({
    let (s, kept, cwd) = (s.clone(), kept.clone(), cwd.map(Path::to_path_buf));
    async move {
      run(
        &s,
        &args.from,
        &args.to,
        cwd.as_deref(),
        args.overwrite,
        Some(caller),
        &kept,
      )
      .await
      .map(|r| r.summary())
    }
  }));
  let waits = Duration::from_millis(CALL_WAITS_MS.load(Ordering::Relaxed));
  // A detached thread's work ends with its turn (design §2.3): it holds
  // the call, and whoever started it is told what it waits on.
  let detached = root
    .read_record(thread)
    .is_ok_and(|r| r.field_bool("detached") == Some(true));
  loop {
    if let Ok(done) = tokio::time::timeout(waits, &mut task.0).await {
      return done.map_err(|e| Error::Config(e.to_string()))?;
    }
    if !detached {
      break;
    }
    for q in waits_for(s, thread) {
      crate::weave::tell_blocked(s, thread, &q.id);
    }
  }
  // Large, or a node waits for the user: the conversation is not held.
  let id = s.shells.watch(
    thread,
    crate::jobs::On::Work {
      what: format!("transfer{flag} {from_q} → {to_q}"),
      end: Box::pin(async move {
        match (&mut task.0).await {
          Ok(done) => done.map_err(|e| e.to_string()),
          Err(e) => Err(e.to_string()),
        }
      }),
    },
    crate::jobs::Limit::default(),
  );
  let asked: Vec<String> = waits_for(s, thread)
    .iter()
    .map(|q| {
      let command = q.fields.get("command").and_then(Value::as_str);
      format!("on {}: `{}`", q.node, command.unwrap_or_default())
    })
    .collect();
  let state = if asked.is_empty() {
    "It is still running.".to_owned()
  } else {
    format!(
      "It waits for the user's approval {}. Tell them.",
      asked.join("; ")
    )
  };
  Ok(format!(
    "Not done yet: it goes on as job {id}. {state} This thread is told when it ends (woken if it \
     is idle): go on with other work or end the turn; do not call it again. job_stop stops it."
  ))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_retried_transfer_is_the_same_by_content_not_by_lease() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.txt");
    fs::write(&file, "one").unwrap();
    let stage = || {
      let (_guard, cancel) = CancelGuard::new();
      stage_local(
        &TransferSources::default(),
        file.to_str().unwrap(),
        None,
        &cancel,
        &crate::kept::Kept::default(),
      )
      .unwrap()
      .0
    };
    let first = stage();
    let mut again = stage();
    again.lease_id = Some(99);
    assert_eq!(content_of(&first), content_of(&again));
    fs::write(&file, "two").unwrap();
    assert_ne!(content_of(&first), content_of(&stage()));

    assert_eq!(Replaced::under(dir.path()).files, 1);
    assert_eq!(Replaced::under(&dir.path().join("none")).files, 0);

    let allowed = TransferAllowed::default();
    allowed.add("t write".into());
    assert!(allowed.has("t write") && !allowed.has("u write"));
    allowed.done("t write");
    assert!(!allowed.has("t write"));
  }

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
    let blobs = BlobStore::open_private(&tmp.path().join("transfers")).unwrap();
    let sources = TransferSources::default();
    let staged = TransferStaged::default();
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

    // Stage directory in place: registers lease with ZERO bytes copied to `blobs`.
    let (manifest, _) = stage_local(
      &sources,
      src_dir.to_str().unwrap(),
      None,
      &cancel,
      &Default::default(),
    )
    .unwrap();
    assert!(manifest.is_dir);
    assert_eq!(manifest.name, "src_assets");
    assert_eq!(manifest.entries.len(), 2);
    assert_eq!(manifest.empty_dirs, vec!["empty_sub"]);
    assert_eq!(manifest.staged_hashes.len(), 2);
    assert!(manifest.lease_id.is_some());
    assert_eq!(sources.active_leases(), 1);
    for h in &manifest.staged_hashes {
      assert!(!blobs.contains(&BlobHash(blake3::Hash::from_bytes(*h))));
    }

    // Populate `blobs` only to exercise `materialize_local` helper directly.
    blobs.put_file(&src_dir.join("a.bin")).unwrap();
    blobs.put_file(&src_dir.join("sub/secret.key")).unwrap();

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

    // Overwriting a 0600 file with a 0755 source never widens group/other, while
    // overwriting a 0644 file with a 0755 source preserves the execute bit.
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      let exec_src = tmp.path().join("exec.sh");
      fs::write(&exec_src, "#!/bin/sh\n").unwrap();
      fs::set_permissions(&exec_src, fs::Permissions::from_mode(0o755)).unwrap();
      let (m_exec, _) = stage_local(
        &sources,
        exec_src.to_str().unwrap(),
        None,
        &cancel,
        &Default::default(),
      )
      .unwrap();
      blobs.put_file(&exec_src).unwrap();

      let secret_dst = dst.join("sub/secret.key");
      materialize_local(
        &blobs,
        &m_exec,
        secret_dst.to_str().unwrap(),
        None,
        true,
        &cancel,
      )
      .unwrap();
      let mode = fs::metadata(&secret_dst).unwrap().permissions().mode() & 0o777;
      assert_eq!(mode, 0o700, "overwrite must not widen group/other of 0600");

      let normal_dst = tmp.path().join("normal.sh");
      fs::write(&normal_dst, "old").unwrap();
      fs::set_permissions(&normal_dst, fs::Permissions::from_mode(0o644)).unwrap();
      materialize_local(
        &blobs,
        &m_exec,
        normal_dst.to_str().unwrap(),
        None,
        true,
        &cancel,
      )
      .unwrap();
      let mode = fs::metadata(&normal_dst).unwrap().permissions().mode() & 0o777;
      assert_eq!(mode, 0o755, "overwrite of 0644 by 0755 keeps exec bits");
      sources.release_lease(m_exec.lease_id.unwrap());
    }

    // Refuses to overwrite without overwrite=true when all files already exist.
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

    // Release lease (idempotent).
    sources.release_lease(manifest.lease_id.unwrap());
    sources.release_lease(manifest.lease_id.unwrap());
    assert_eq!(sources.active_leases(), 0);

    // Refcounted cleanup removes legacy staged blobs once all holders release.
    staged.acquire(&manifest.staged_hashes);
    staged.acquire(&manifest.staged_hashes);
    staged.release(&blobs, &manifest.staged_hashes);
    for h in &manifest.staged_hashes {
      assert!(blobs.contains(&BlobHash(blake3::Hash::from_bytes(*h))));
    }
    staged.release(&blobs, &manifest.staged_hashes);
    for h in &manifest.staged_hashes {
      assert!(!blobs.contains(&BlobHash(blake3::Hash::from_bytes(*h))));
    }
  }

  #[test]
  fn disk_space_check_rejects_insufficient_space() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("nonexistent_subdir/output");
    assert!(check_disk_space_against(&target, 1024, Some(2048)).is_ok());
    assert!(check_disk_space_against(&target, 0, Some(0)).is_ok());
    let err = check_disk_space_against(&target, 4096, Some(1024)).unwrap_err();
    assert!(
      err.to_string().contains("not enough free disk space"),
      "{err}"
    );
    #[cfg(unix)]
    {
      // Real statvfs check on a non-existent child path must probe its existing
      // ancestor and reject an impossible multi-exabyte requirement.
      assert!(available_disk_space(&target).is_some());
      assert!(check_disk_space(&target, u64::MAX / 2).is_err());
    }
  }

  #[test]
  fn partial_destination_resumes_without_overwrite_and_rejects_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let blobs = BlobStore::open_private(&tmp.path().join("transfers")).unwrap();
    let sources = TransferSources::default();
    let src_dir = tmp.path().join("pack");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("a.bin"), b"alpha-bytes").unwrap();
    fs::write(src_dir.join("b.bin"), b"beta-bytes").unwrap();
    fs::write(src_dir.join("c.bin"), b"gamma-bytes").unwrap();
    let cancel = AtomicBool::new(false);
    let (manifest, _) = stage_local(
      &sources,
      src_dir.to_str().unwrap(),
      None,
      &cancel,
      &Default::default(),
    )
    .unwrap();
    blobs.put_file(&src_dir.join("a.bin")).unwrap();
    blobs.put_file(&src_dir.join("b.bin")).unwrap();
    blobs.put_file(&src_dir.join("c.bin")).unwrap();

    // Simulate a partial destination write where `a.bin` already landed cleanly
    // under `parent/pack` and `b.bin`, `c.bin` are still missing.
    let parent = tmp.path().join("dest_parent");
    let partial_root = parent.join("pack");
    fs::create_dir_all(&partial_root).unwrap();
    fs::write(partial_root.join("a.bin"), b"alpha-bytes").unwrap();

    // `plan_dest` with `overwrite = false` recognizes the matching subset and
    // resumes cleanly without requiring `--force`.
    let plan = plan_dest(
      &manifest,
      parent.to_str().unwrap(),
      None,
      false,
      &crate::kept::Kept::default(),
    )
    .unwrap();
    assert!(plan.resuming_partial_dest);
    assert!(plan.already_present.contains("a.bin"));
    assert!(!plan.already_present.contains("b.bin"));

    let (written, files, _) = materialize_local(
      &blobs,
      &manifest,
      parent.to_str().unwrap(),
      None,
      false,
      &cancel,
    )
    .unwrap();
    assert_eq!(written, partial_root);
    assert_eq!(files, 3);
    assert_eq!(fs::read(partial_root.join("b.bin")).unwrap(), b"beta-bytes");
    assert_eq!(
      fs::read(partial_root.join("c.bin")).unwrap(),
      b"gamma-bytes"
    );

    // Once complete, rerunning with `overwrite = false` still refuses.
    assert!(
      plan_dest(
        &manifest,
        parent.to_str().unwrap(),
        None,
        false,
        &crate::kept::Kept::default()
      )
      .is_err()
    );

    // A partial destination with a CONFLICTING existing file must still be refused.
    let conflict_parent = tmp.path().join("conflict_parent");
    let conflict_root = conflict_parent.join("pack");
    fs::create_dir_all(&conflict_root).unwrap();
    fs::write(conflict_root.join("a.bin"), b"different!!").unwrap();
    let err = plan_dest(
      &manifest,
      conflict_parent.to_str().unwrap(),
      None,
      false,
      &crate::kept::Kept::default(),
    )
    .err()
    .expect("conflicting file must fail");
    assert!(err.to_string().contains("already exists"), "{err}");
  }

  #[test]
  fn partials_and_source_leases_sweep_after_ttl() {
    let tmp = tempfile::tempdir().unwrap();
    let blobs = BlobStore::open_private(&tmp.path().join("transfers")).unwrap();
    let partials = TransferPartials::default();

    let active_dir = tmp.path().join(".stitch-xfer-active");
    let stale_dir = tmp.path().join(".stitch-xfer-stale");
    let stale_part = tmp.path().join(".stitch-xfer-part-stale");
    fs::create_dir_all(&active_dir).unwrap();
    fs::create_dir_all(&stale_dir).unwrap();
    fs::write(stale_dir.join("half.bin"), b"1234").unwrap();
    fs::write(&stale_part, b"5678").unwrap();

    partials.mark_active(active_dir.clone(), true);
    partials.mark_active(stale_dir.clone(), true);
    partials.finish(&stale_dir, false);
    partials.mark_active(stale_part.clone(), false);
    partials.finish(&stale_part, false);

    // Nothing removed before TTL expires.
    assert_eq!(partials.sweep(&blobs), 0);
    assert!(stale_dir.exists());
    assert!(stale_part.exists());

    // Once TTL expires, non-active stale dir & partial are swept, while the
    // active transfer dir is untouched.
    partials.set_ttl(Duration::ZERO);
    assert_eq!(partials.sweep(&blobs), 2);
    assert!(!stale_dir.exists());
    assert!(!stale_part.exists());
    assert!(active_dir.exists());

    // Source leases also expire automatically after their idle TTL.
    let sources = TransferSources::default();
    let src_file = tmp.path().join("lease.bin");
    fs::write(&src_file, b"lease-data").unwrap();
    let cancel = AtomicBool::new(false);
    let _ = stage_local(
      &sources,
      src_file.to_str().unwrap(),
      None,
      &cancel,
      &Default::default(),
    )
    .unwrap();
    assert_eq!(sources.active_leases(), 1);
    sources.set_ttl(Duration::ZERO);
    assert_eq!(sources.sweep_expired(), 1);
    assert_eq!(sources.active_leases(), 0);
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
      staged_hashes: Vec::new(),
      lease_id: None,
    };
    // Traversal, absolute, inner `..`, duplicate, bad name.
    assert!(
      plan_dest_with_case(
        &mk("ok", vec![entry("../escape.txt")]),
        dst,
        None,
        true,
        false,
        &crate::kept::Kept::default()
      )
      .is_err()
    );
    assert!(
      plan_dest_with_case(
        &mk("ok", vec![entry("/abs/path.txt")]),
        dst,
        None,
        true,
        false,
        &crate::kept::Kept::default()
      )
      .is_err()
    );
    assert!(
      plan_dest_with_case(
        &mk("ok", vec![entry("a/../b.txt")]),
        dst,
        None,
        true,
        false,
        &crate::kept::Kept::default()
      )
      .is_err()
    );
    assert!(
      plan_dest_with_case(
        &mk("ok", vec![entry("a.txt"), entry("a.txt")]),
        dst,
        None,
        true,
        false,
        &crate::kept::Kept::default()
      )
      .is_err()
    );
    assert!(
      plan_dest_with_case(
        &mk("../evil", vec![entry("a.txt")]),
        dst,
        None,
        true,
        false,
        &crate::kept::Kept::default()
      )
      .is_err()
    );
    assert!(
      plan_dest_with_case(
        &mk("a/b", vec![entry("a.txt")]),
        dst,
        None,
        true,
        false,
        &crate::kept::Kept::default()
      )
      .is_err()
    );
    // Case-collision allowed on case-sensitive fs, rejected on case-insensitive fs.
    assert!(
      plan_dest_with_case(
        &mk("ok", vec![entry("A.txt"), entry("a.txt")]),
        dst,
        None,
        true,
        false,
        &crate::kept::Kept::default()
      )
      .is_ok()
    );
    assert!(
      plan_dest_with_case(
        &mk("ok", vec![entry("A.txt"), entry("a.txt")]),
        dst,
        None,
        true,
        true,
        &crate::kept::Kept::default()
      )
      .is_err()
    );
  }

  /// What is kept from who asks is not transferred: not as the source,
  /// by its path or a link, not from under a directory taken whole (left
  /// out, the rest copied), and not written as a destination.
  #[test]
  fn what_is_kept_is_neither_sent_nor_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path().canonicalize().unwrap();
    let data = d.join("data");
    fs::create_dir_all(data.join("identity")).unwrap();
    fs::create_dir_all(d.join("out")).unwrap();
    fs::write(data.join("node.key"), "KEY-SECRET").unwrap();
    fs::write(data.join("identity/bundle.key"), "KEY-SECRET").unwrap();
    fs::write(data.join("config.toml"), "plain").unwrap();
    fs::write(d.join("mine"), "mine").unwrap();
    std::os::unix::fs::symlink(data.join("node.key"), d.join("link")).unwrap();
    let kept = crate::kept::Kept::paths([data.join("node.key"), data.join("identity")]);
    let cancel = AtomicBool::new(false);
    let sources = TransferSources::default();
    let s = |p: &Path| p.to_str().unwrap().to_owned();
    for src in [data.join("node.key"), d.join("link"), data.join("identity")] {
      assert!(stage_local(&sources, &s(&src), None, &cancel, &kept).is_err());
      let e =
        copy_local_direct(&s(&src), &s(&d.join("out")), None, false, &cancel, &kept).unwrap_err();
      assert!(e.to_string().contains("not read"), "{e}");
    }
    // The directory whole: the kept entries left out, and counted.
    let (manifest, _) = stage_local(&sources, &s(&data), None, &cancel, &kept).unwrap();
    let paths: Vec<&str> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(paths, ["config.toml"]);
    assert_eq!(manifest.skipped_special, 2);
    copy_local_direct(&s(&data), &s(&d.join("out")), None, false, &cancel, &kept).unwrap();
    assert!(d.join("out/data/config.toml").is_file());
    assert!(!d.join("out/data/node.key").exists() && !d.join("out/data/identity").exists());
    // Without the list all of it goes: what the list is for.
    let (all, _) = stage_local(&sources, &s(&data), None, &cancel, &Default::default()).unwrap();
    assert_eq!(all.entries.len(), 3);
    // Never a destination, the file itself or one under a kept directory.
    for dest in [data.join("node.key"), data.join("identity")] {
      let e =
        copy_local_direct(&s(&d.join("mine")), &s(&dest), None, true, &cancel, &kept).unwrap_err();
      assert!(e.to_string().contains("not read or written"), "{e}");
    }
    assert_eq!(
      fs::read_to_string(data.join("node.key")).unwrap(),
      "KEY-SECRET"
    );
    assert!(!data.join("identity/mine").exists());
    // Nor compared: a destination that is kept is not hashed to say
    // whether it already holds the bytes a manifest names.
    let key = data.join("node.key");
    let entry = TransferEntry {
      path: "node.key".into(),
      hash: *blake3::hash(b"KEY-SECRET").as_bytes(),
      size: 10,
      executable: false,
      mode: None,
    };
    assert!(file_matches_entry(&key, &entry, &Default::default()));
    assert!(!file_matches_entry(&key, &entry, &kept));
    assert!(!file_matches_entry(&d.join("link"), &entry, &kept));
    let manifest = TransferManifest {
      is_dir: true,
      name: "data".into(),
      entries: vec![
        entry,
        TransferEntry {
          path: "more".into(),
          hash: [0; 32],
          size: 0,
          executable: false,
          mode: None,
        },
      ],
      empty_dirs: Vec::new(),
      total_bytes: 10,
      skipped_symlinks: 0,
      skipped_special: 0,
      staged_hashes: Vec::new(),
      lease_id: None,
    };
    assert!(plan_dest(&manifest, &s(&d), None, false, &Default::default()).is_ok());
    let e = plan_dest(&manifest, &s(&d), None, false, &kept)
      .err()
      .expect("refused")
      .to_string();
    assert!(e.contains("not read or written"), "{e}");
    // A source is what was hashed: its identity is the open file's, to
    // be registered with (not what its path names afterwards).
    let (_, _, was) = hash_file_in_place(&d.join("mine"), &cancel, &kept).unwrap();
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(d.join("mine")).unwrap();
    assert_eq!(was, Some((m.dev(), m.ino())));
  }
}
