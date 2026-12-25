//! Direct file and directory transfers between Stitch nodes, independent of
//! git and synced folders: reuses the content-addressed blob store (blake3)
//! and resumable QUIC blob streams (`stitch-net`'s `GetBlobAt`) over peer
//! questions (`Question::TransferStage`, `Question::TransferReceive`).

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stitch_providers::ToolDef;
use stitch_records::{BlobHash, RecordId};
use stitch_store::BlobStore;

use crate::api::Reply;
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

/// One file inside a transfer manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferEntry {
  /// Relative POSIX path (`""` for a single file, `"a/b.png"` inside a dir).
  pub path: String,
  /// Blake3 hash in the sender's `BlobStore`.
  pub hash: [u8; 32],
  /// Byte size.
  pub size: u64,
  /// Unix executable bit (`mode & 0o111 != 0`).
  #[serde(default)]
  pub executable: bool,
}

/// What a source node staged into its blob store for a transfer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferManifest {
  /// True when the source path was a directory; false for a single file.
  pub is_dir: bool,
  /// Basename of the source file or directory.
  pub name: String,
  pub entries: Vec<TransferEntry>,
  pub total_bytes: u64,
  #[serde(default)]
  pub skipped_symlinks: usize,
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
}

impl TransferResult {
  pub fn summary(&self) -> String {
    let unit = if self.files == 1 { "file" } else { "files" };
    let skipped = if self.skipped_symlinks > 0 {
      format!(", {} symlink(s) skipped", self.skipped_symlinks)
    } else {
      String::new()
    };
    format!(
      "{}:{} -> {}:{} ({} {unit}, {}{skipped})",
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
  } else {
    Ok(expanded)
  }
}

fn is_executable(meta: &fs::Metadata) -> bool {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
  }
  #[cfg(not(unix))]
  {
    let _ = meta;
    false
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

/// Walks `raw_path` on this machine, hashing every regular file into `blobs`
/// (streaming 64 KB chunks) and returning its manifest.
pub(crate) fn stage_local(
  blobs: &BlobStore,
  raw_path: &str,
  cwd: Option<&Path>,
) -> Result<(TransferManifest, PathBuf)> {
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
    let (hash, size) = blobs.put_file(&path)?;
    let entry = TransferEntry {
      path: String::new(),
      hash: *hash.0.as_bytes(),
      size,
      executable: is_executable(&meta),
    };
    return Ok((
      TransferManifest {
        is_dir: false,
        name,
        entries: vec![entry],
        total_bytes: size,
        skipped_symlinks: 0,
      },
      path,
    ));
  }
  if !meta.is_dir() {
    return Err(Error::Config(format!(
      "source `{}` is neither a regular file nor a directory",
      path.display()
    )));
  }

  let mut entries = Vec::new();
  let mut total_bytes = 0u64;
  let mut skipped_symlinks = 0usize;
  walk_dir(
    blobs,
    &path,
    "",
    &mut entries,
    &mut total_bytes,
    &mut skipped_symlinks,
  )?;
  entries.sort_by(|a, b| a.path.cmp(&b.path));
  Ok((
    TransferManifest {
      is_dir: true,
      name,
      entries,
      total_bytes,
      skipped_symlinks,
    },
    path,
  ))
}

fn walk_dir(
  blobs: &BlobStore,
  dir: &Path,
  prefix: &str,
  entries: &mut Vec<TransferEntry>,
  total_bytes: &mut u64,
  skipped_symlinks: &mut usize,
) -> Result<()> {
  let mut items: Vec<_> = fs::read_dir(dir)
    .map_err(Error::io(dir.display().to_string()))?
    .collect::<std::result::Result<Vec<_>, _>>()
    .map_err(Error::io(dir.display().to_string()))?;
  items.sort_by_key(|e| e.file_name());
  for item in items {
    let fname = item.file_name();
    let Some(name) = fname.to_str() else {
      continue;
    };
    if !valid_name(name) {
      continue;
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
      walk_dir(blobs, &full, &rel, entries, total_bytes, skipped_symlinks)?;
    } else if ft.is_file() {
      if entries.len() >= MAX_FILES {
        return Err(Error::Config(format!(
          "transfer exceeds limit of {MAX_FILES} files (archive it first or transfer a subdirectory)"
        )));
      }
      let (hash, size) = blobs.put_file(&full)?;
      *total_bytes = total_bytes.saturating_add(size);
      entries.push(TransferEntry {
        path: rel,
        hash: *hash.0.as_bytes(),
        size,
        executable: is_executable(&meta),
      });
    }
  }
  Ok(())
}

/// Validates `manifest` and plans every destination path on disk (checking
/// overwrite conflicts before any blob fetch or disk write).
fn plan_dest<'a>(
  manifest: &'a TransferManifest,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
) -> Result<(PathBuf, Vec<(PathBuf, &'a TransferEntry)>)> {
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
    return Ok((target.clone(), vec![(target, &manifest.entries[0])]));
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
    let mut target = root.clone();
    for part in entry.path.split('/') {
      target.push(part);
    }
    check_target_writable(&target, overwrite)?;
    targets.push((target, entry));
  }
  Ok((root, targets))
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
  // Reject symlinks on any existing parent inside a non-absolute tail only if
  // the final parent itself is a broken symlink; deeper checks happen before
  // creating directories during materialization.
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

/// Materializes `manifest` from `blobs` onto disk at `raw_dest`.
fn materialize_local(
  blobs: &BlobStore,
  manifest: &TransferManifest,
  raw_dest: &str,
  cwd: Option<&Path>,
  overwrite: bool,
) -> Result<(PathBuf, usize, u64)> {
  let (root, targets) = plan_dest(manifest, raw_dest, cwd, overwrite)?;
  if manifest.is_dir {
    fs::create_dir_all(&root).map_err(Error::io(root.display().to_string()))?;
  }
  let mut total = 0u64;
  for (target, entry) in &targets {
    ensure_safe_parent(&root, target)?;
    let hash = BlobHash(blake3::Hash::from_bytes(entry.hash));
    let mut src = blobs.open_blob(&hash)?;
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".stitch-xfer-{}-{seq}.tmp", std::process::id()));
    let write_res = (|| -> Result<u64> {
      let mut dst = fs::File::create(&tmp).map_err(Error::io(tmp.display().to_string()))?;
      let copied = io::copy(&mut src, &mut dst).map_err(Error::io(tmp.display().to_string()))?;
      dst
        .sync_data()
        .map_err(Error::io(tmp.display().to_string()))?;
      #[cfg(unix)]
      if entry.executable {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&tmp, perms).map_err(Error::io(tmp.display().to_string()))?;
      }
      drop(dst);
      fs::rename(&tmp, target).map_err(Error::io(target.display().to_string()))?;
      Ok(copied)
    })();
    match write_res {
      Ok(n) => total = total.saturating_add(n),
      Err(e) => {
        let _ = fs::remove_file(&tmp);
        return Err(e);
      }
    }
  }
  Ok((root, targets.len(), total))
}

/// Fetches any blobs in `manifest` that are missing locally, preferring
/// `source_peer` (resumable QUIC `GetBlobAt`, up to `BLOB_CONCURRENCY` in
/// parallel) and falling back to any known peer.
async fn fetch_manifest_blobs(
  s: &Arc<Shared>,
  source_peer: Option<&str>,
  manifest: &TransferManifest,
) -> Result<()> {
  let mut missing: Vec<BlobHash> = Vec::new();
  let mut seen = HashSet::new();
  for entry in &manifest.entries {
    let hash = BlobHash(blake3::Hash::from_bytes(entry.hash));
    if seen.insert(entry.hash) && !s.state().blobs.contains(&hash) {
      missing.push(hash);
    }
  }
  if missing.is_empty() {
    return Ok(());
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
          running.push(net.fetch_blob(addr.clone(), h));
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
    .into_iter()
    .filter(|h| !s.state().blobs.contains(h))
    .collect();
  if !still_missing.is_empty() {
    crate::node::fetch_blobs(s, &still_missing).await;
  }
  let failed = still_missing
    .iter()
    .filter(|h| !s.state().blobs.contains(h))
    .count();
  if failed > 0 {
    return Err(Error::Config(format!(
      "transfer failed: could not fetch {failed} blob(s) from {}",
      source_peer.unwrap_or("peers")
    )));
  }
  Ok(())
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

/// Answers `Question::TransferStage` on this node.
pub(crate) async fn answer_stage(s: &Arc<Shared>, path: &str) -> Reply {
  let blobs = s.state().blobs.clone();
  let raw = path.to_owned();
  match tokio::task::spawn_blocking(move || stage_local(&blobs, &raw, None)).await {
    Ok(Ok((manifest, _))) => match serde_json::to_string(&manifest) {
      Ok(json) => Reply::Lines(vec![json]),
      Err(e) => Reply::Error(e.to_string()),
    },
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
) -> Reply {
  let manifest: TransferManifest = match serde_json::from_str(manifest_json) {
    Ok(m) => m,
    Err(e) => return Reply::Error(format!("invalid transfer manifest: {e}")),
  };
  // Validate destination & overwrite conflicts before fetching any blobs.
  if let Err(e) = plan_dest(&manifest, dest, None, overwrite) {
    return Reply::Error(e.to_string());
  }
  let source_node = from_peer.unwrap_or(asker_peer);
  if source_node != s.state().node.as_str()
    && let Err(e) = fetch_manifest_blobs(s, Some(source_node), &manifest).await
  {
    return Reply::Error(e.to_string());
  }
  let blobs = s.state().blobs.clone();
  let dest_owned = dest.to_owned();
  let skipped = manifest.skipped_symlinks;
  let result = tokio::task::spawn_blocking(move || {
    materialize_local(&blobs, &manifest, &dest_owned, None, overwrite)
  })
  .await;
  match result {
    Ok(Ok((written_path, files, bytes))) => {
      let info = TransferResult {
        from_node: source_node.to_owned(),
        from_path: String::new(),
        to_node: s.state().node.to_string(),
        to_path: written_path.display().to_string(),
        files,
        bytes,
        skipped_symlinks: skipped,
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

/// Runs a transfer between any pair of endpoints (`local` <-> `remote`,
/// `remote` <-> `remote`, or `local` <-> `local`).
pub(crate) async fn run(
  s: &Arc<Shared>,
  from: &str,
  to: &str,
  cwd: Option<&Path>,
  overwrite: bool,
) -> Result<TransferResult> {
  let me = s.state().node.to_string();
  let src = parse_endpoint(from, &me)?;
  let dst = parse_endpoint(to, &me)?;
  match (src, dst) {
    (Endpoint::Local(src_path), Endpoint::Local(dst_path)) => {
      let blobs = s.state().blobs.clone();
      let cwd1 = cwd.map(Path::to_path_buf);
      let (manifest, staged_path) =
        tokio::task::spawn_blocking(move || stage_local(&blobs, &src_path, cwd1.as_deref()))
          .await
          .map_err(|e| Error::Config(e.to_string()))??;
      let blobs = s.state().blobs.clone();
      let skipped = manifest.skipped_symlinks;
      let cwd2 = cwd.map(Path::to_path_buf);
      let (written_path, files, bytes) = tokio::task::spawn_blocking(move || {
        materialize_local(&blobs, &manifest, &dst_path, cwd2.as_deref(), overwrite)
      })
      .await
      .map_err(|e| Error::Config(e.to_string()))??;
      Ok(TransferResult {
        from_node: me.clone(),
        from_path: staged_path.display().to_string(),
        to_node: me,
        to_path: written_path.display().to_string(),
        files,
        bytes,
        skipped_symlinks: skipped,
      })
    }
    (
      Endpoint::Local(src_path),
      Endpoint::Remote {
        node,
        path: dst_path,
      },
    ) => {
      let blobs = s.state().blobs.clone();
      let cwd = cwd.map(Path::to_path_buf);
      let (manifest, staged_path) =
        tokio::task::spawn_blocking(move || stage_local(&blobs, &src_path, cwd.as_deref()))
          .await
          .map_err(|e| Error::Config(e.to_string()))??;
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
        },
      )
      .await?;
      let manifest = parse_manifest_reply(reply, &node)?;
      // Validate destination before pulling bytes over the network.
      plan_dest(&manifest, &dst_path, cwd, overwrite)?;
      fetch_manifest_blobs(s, Some(&node), &manifest).await?;
      let blobs = s.state().blobs.clone();
      let skipped = manifest.skipped_symlinks;
      let cwd = cwd.map(Path::to_path_buf);
      let (written_path, files, bytes) = tokio::task::spawn_blocking(move || {
        materialize_local(&blobs, &manifest, &dst_path, cwd.as_deref(), overwrite)
      })
      .await
      .map_err(|e| Error::Config(e.to_string()))??;
      Ok(TransferResult {
        from_node: node,
        from_path: src_path,
        to_node: me,
        to_path: written_path.display().to_string(),
        files,
        bytes,
        skipped_symlinks: skipped,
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
        },
      )
      .await?;
      let manifest = parse_manifest_reply(reply, &src_node)?;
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
        },
      )
      .await?;
      let mut res = parse_result_reply(reply, &dst_node)?;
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
       blake3-verified blob transport (independent of git and synced folders). Either side may \
       be a local path (relative to this thread's directory, or `~/…`) or `<node>:<path>` on \
       another node ({nodes}). Two remote nodes transfer directly peer-to-peer. Refuses to \
       overwrite existing files unless `overwrite: true`."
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

/// Runs the `transfer` agent tool with approval and mode checks.
pub(crate) async fn tool(
  s: &Arc<Shared>,
  thread: &RecordId,
  asker: &Asker,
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
  if !asker.yolo {
    let Some(approver) = &asker.approver else {
      return Err(Error::Config(
        "transferring files needs user approval, and this thread has no approver".into(),
      ));
    };
    let flag = if args.overwrite { " --force" } else { "" };
    let cmd = format!("stitch cp{flag} {} {}", args.from, args.to);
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
  let res = run(s, &args.from, &args.to, cwd, args.overwrite).await?;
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
  fn stage_and_materialize_file_and_dir_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let blobs = BlobStore::open(&tmp.path().join("blobs")).unwrap();
    let src_dir = tmp.path().join("src_assets");
    fs::create_dir_all(src_dir.join("sub")).unwrap();
    fs::write(src_dir.join("a.bin"), [0u8, 1, 2, 255]).unwrap();
    fs::write(src_dir.join("sub/b.txt"), "hello world").unwrap();

    // Stage directory
    let (manifest, _) = stage_local(&blobs, src_dir.to_str().unwrap(), None).unwrap();
    assert!(manifest.is_dir);
    assert_eq!(manifest.name, "src_assets");
    assert_eq!(manifest.entries.len(), 2);
    assert_eq!(manifest.total_bytes, 15);

    // Materialize into new path
    let dst = tmp.path().join("out_assets");
    let (written, files, bytes) =
      materialize_local(&blobs, &manifest, dst.to_str().unwrap(), None, false).unwrap();
    assert_eq!(written, dst);
    assert_eq!(files, 2);
    assert_eq!(bytes, 15);
    assert_eq!(fs::read(dst.join("a.bin")).unwrap(), vec![0, 1, 2, 255]);
    assert_eq!(
      fs::read_to_string(dst.join("sub/b.txt")).unwrap(),
      "hello world"
    );

    // Refuses to overwrite without overwrite=true
    let existing_parent = tmp.path().join("existing");
    fs::create_dir_all(&existing_parent).unwrap();
    let (nested, _, _) = materialize_local(
      &blobs,
      &manifest,
      existing_parent.to_str().unwrap(),
      None,
      false,
    )
    .unwrap();
    assert_eq!(nested, existing_parent.join("src_assets"));
    assert!(
      materialize_local(
        &blobs,
        &manifest,
        existing_parent.to_str().unwrap(),
        None,
        false
      )
      .is_err()
    );
    // Succeeds with overwrite=true
    materialize_local(
      &blobs,
      &manifest,
      existing_parent.to_str().unwrap(),
      None,
      true,
    )
    .unwrap();
  }

  #[test]
  fn rejects_traversal_paths_in_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let bad = TransferManifest {
      is_dir: true,
      name: "evil".into(),
      entries: vec![TransferEntry {
        path: "../escape.txt".into(),
        hash: [0u8; 32],
        size: 1,
        executable: false,
      }],
      total_bytes: 1,
      skipped_symlinks: 0,
    };
    assert!(plan_dest(&bad, tmp.path().to_str().unwrap(), None, true).is_err());
  }
}
