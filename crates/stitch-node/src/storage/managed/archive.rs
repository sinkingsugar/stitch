//! Verified copies only. Never remove a source or a partial destination.
use super::*;
use std::ffi::CStr;
mod reclaim;
pub(super) mod tree_discard;
pub(super) use reclaim::{Consent, confirm, preview, recover};
pub(in crate::storage) use tree_discard::Deletion;
fn same(a: &File, b: &File) -> Result<bool> {
  let x = a.metadata()?;
  let y = b.metadata()?;
  Ok((x.dev(), x.ino()) == (y.dev(), y.ino()))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
  path: PathBuf,
  revision: u64,
  digest: String,
  verified: u64,
}

// Refuse aliases, including intermediate symlinks. Keep parent descriptors
// pinned through creation and use O_EXCL for every output file.
fn external(path: &Path, data: &Path) -> Result<File> {
  if !path.is_absolute() || path.canonicalize()? != path || path.starts_with(data) {
    return Err("use a canonical absolute path outside node data".into());
  }
  let mut d = File::open("/")?;
  for c in path.components().skip(1) {
    let std::path::Component::Normal(name) = c else {
      return Err("invalid path".into());
    };
    d = File::from(at::openat(&d, name, directory_flags(), Mode::empty())?);
  }
  Ok(d)
}
fn new_dir(parent: &File, name: &std::ffi::OsStr) -> Result<File> {
  at::mkdirat(parent, name, Mode::RWXU)?;
  let d = File::from(at::openat(parent, name, directory_flags(), Mode::empty())?);
  parent.sync_all()?;
  Ok(d)
}
fn file_digest(src: &File, dst: Option<&File>, name: &CStr, ino: u64) -> Result<blake3::Hash> {
  let mut input = File::from(at::openat(
    src,
    name,
    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
    Mode::empty(),
  )?);
  let m = input.metadata()?;
  if !m.is_file() || m.nlink() != 1 || m.ino() != ino || m.dev() != src.metadata()?.dev() {
    return Err("unsafe or changed file".into());
  }
  let mut output = dst
    .map(|dir| {
      at::openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::RUSR | Mode::WUSR,
      )
      .map(File::from)
    })
    .transpose()?;
  let mut hash = blake3::Hasher::new();
  let mut buf = vec![0; 128 * 1024];
  let mut bytes = 0u64;
  loop {
    let n = match input.read(&mut buf) {
      Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
      n => n?,
    };
    if n == 0 {
      break;
    }
    bytes += n as u64;
    if bytes > m.len() {
      return Err("file grew".into());
    }
    hash.update(&buf[..n]);
    if let Some(out) = &mut output {
      out.write_all(&buf[..n])?;
    }
  }
  if bytes != m.len() || input.metadata()?.modified()? != m.modified()? {
    return Err("file changed".into());
  }
  if let Some(out) = output {
    out.sync_all()?;
  }
  Ok(hash.finalize())
}
// Merkle tree over sorted raw names with length, entry type and child digest.
fn tree(src: &File, dst: Option<&File>, depth: u8, left: &mut usize) -> Result<blake3::Hash> {
  if depth > 96 {
    return Err("tree too deep".into());
  }
  let before = src.metadata()?;
  let mut names = Vec::new();
  for entry in at::Dir::read_from(src)? {
    let entry = entry?;
    let n = entry.file_name();
    if n == c"." || n == c".." {
      continue;
    }
    *left = left.checked_sub(1).ok_or("entry limit")?;
    names.push(n.to_owned());
  }
  names.sort();
  let mut hash = blake3::Hasher::new();
  hash.update(b"storage-tree-v1");
  for name in names {
    let n = name.as_c_str();
    let st = at::statat(src, n, AtFlags::SYMLINK_NOFOLLOW)?;
    hash.update(&(n.to_bytes().len() as u64).to_le_bytes());
    hash.update(n.to_bytes());
    let digest = match at::FileType::from_raw_mode(st.st_mode) {
      at::FileType::Directory => {
        hash.update(b"d");
        let child = File::from(at::openat(src, n, directory_flags(), Mode::empty())?);
        let m = child.metadata()?;
        if m.dev() != before.dev() || m.ino() != st.st_ino {
          return Err("foreign or changed directory".into());
        }
        let out = dst
          .map(|d| new_dir(d, std::os::unix::ffi::OsStrExt::from_bytes(n.to_bytes())))
          .transpose()?;
        tree(&child, out.as_ref(), depth + 1, left)?
      }
      at::FileType::RegularFile => {
        hash.update(b"f");
        file_digest(src, dst, n, st.st_ino)?
      }
      _ => return Err("archive supports only regular files and directories".into()),
    };
    hash.update(digest.as_bytes());
  }
  if src.metadata()?.modified()? != before.modified()? {
    return Err("directory changed".into());
  }
  if let Some(out) = dst {
    out.sync_all()?;
  }
  Ok(hash.finalize())
}
fn digest(src: &File, dst: Option<&File>) -> Result<String> {
  let mut left = 1_000_000;
  Ok(tree(src, dst, 0, &mut left)?.to_hex().to_string())
}

fn copy(
  data: &Path,
  d: &Directory,
  revision: u64,
  path: PathBuf,
  restore: bool,
) -> Result<Receipt> {
  d.container(data)?;
  let (src, destination, expected) = if restore {
    let r = d
      .receipt
      .as_ref()
      .filter(|r| r.revision == revision)
      .ok_or("no current receipt")?;
    if path.starts_with(&r.path) {
      return Err("restore outside archive".into());
    }
    let src = external(&r.path, data)?;
    if digest(&src, None)? != r.digest {
      return Err("archive changed".into());
    }
    (src, path, Some(&r.digest))
  } else {
    (
      d.open(data)?,
      path.join(format!("snapshot-{:032x}", rand::random::<u128>())),
      None,
    )
  };
  let parent = external(destination.parent().ok_or("need destination parent")?, data)?;
  let out = new_dir(
    &parent,
    destination.file_name().ok_or("need destination name")?,
  )?;
  let hash = digest(&src, Some(&out))?;
  if expected.is_some_and(|h| h != &hash)
    || digest(&out, None)? != hash
    || !same(&out, &external(&destination, data)?)?
    || digest(&src, None)? != hash
  {
    return Err("source or destination changed during transfer".into());
  }
  d.container(data)?;
  if !restore && !same(&src, &d.open(data)?)? {
    return Err("source replaced".into());
  }
  Ok(Receipt {
    path: destination,
    revision,
    digest: hash,
    verified: now()?,
  })
}

pub(super) async fn transfer(
  s: &Arc<Shared>,
  id: &str,
  path: PathBuf,
  restore: bool,
) -> Result<Value> {
  let busy = Busy::claim(s, id)?;
  let data = s.data.canonicalize()?;
  let (snapshot, revision) = transaction(&data, |db| {
    let a = db.get_mut(id).ok_or("unknown allocation")?;
    authorize(s, &Caller::User, &a.owner)?;
    let at = now()?;
    if !matches!(a.activity,Activity::Idle(t) if t<=at)
      || a.review.as_ref().is_some_and(|r| r.deadline > at)
    {
      return Err("need idle allocation without pending review".into());
    }
    let d = a.managed.as_mut().ok_or("not a managed allocation")?;
    if d.operation.is_some() || d.deletion.is_some() {
      return Err("operation already held".into());
    }
    d.container(&data)?;
    if !restore {
      let payload = d.open(&data)?;
      if d.receipt.as_ref().is_some_and(|r| r.revision == a.revision) {
        let mut empty = true;
        for entry in at::Dir::read_from(&payload)? {
          let entry = entry?;
          let n = entry.file_name();
          if n != c"." && n != c".." {
            empty = false;
            break;
          }
        }
        if empty {
          return Err("empty payload: keeping the verified archive for this revision".into());
        }
      }
    }
    if restore && !d.receipt.as_ref().is_some_and(|r| r.revision == a.revision) {
      return Err("no current receipt".into());
    }
    d.operation = Some(format!(
      "{}-{:032x}",
      if restore { "restore" } else { "archive" },
      rand::random::<u128>()
    ));
    Ok((d.clone(), a.revision))
  })?;
  let id = id.to_owned();
  tokio::task::spawn_blocking(move || {
    let _busy = busy;
    let result = copy(&data, &snapshot, revision, path, restore);
    transaction(&data, |db| {
      let a = db.get_mut(&id).ok_or("missing allocation")?;
      if a.revision != revision || a.managed.as_ref() != Some(&snapshot) {
        return Err("operation superseded".into());
      }
      let d = a.managed.as_mut().expect("checked");
      d.operation = None;
      if !restore && let Ok(r) = &result {
        d.receipt = Some(r.clone());
        if a.decision == Decision::ArchiveRequested {
          d.archive_required = Some(a.revision);
          a.decision = Decision::Pending;
        }
      }
      Ok(result.map(|r| json!({"id":id,"verified_copy":r})))
    })?
  })
  .await?
}
