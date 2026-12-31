//! Opt-in disposable trees. Every destructive walk is a subset of the durable
//! manifest. No recovery path unlinks anything, even after the commit point.
use super::*;
mod sidecar;
use sidecar::Sidecar;
const LIMIT: usize = 1_000_000;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
enum Kind {
  Directory,
  File(String),
  Link(String),
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::storage) struct Entry {
  ino: u64,
  kind: Kind,
}
type Manifest = BTreeMap<String, Entry>;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::storage) enum Deletion {
  QuarantineV1 { manifest: Sidecar },
  DeletingV1 { manifest: Sidecar },
}
pub(in crate::storage::managed) struct Preview {
  id: String,
  snapshot: Allocation,
  manifest: Manifest,
  root: File,
  answer: String,
  since: Instant,
}

// One validated component per syscall. On Linux st_dev alone misses bind
// mounts. Refuse kernels without openat2; never fall back to ordinary openat.
fn child(parent: &File, name: &str, flags: OFlags) -> Result<File> {
  if name.is_empty() || name == "." || name == ".." || name.contains('/') {
    return Err("invalid component".into());
  }
  let flags = flags | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
  #[cfg(target_os = "linux")]
  let fd = at::openat2(
    parent,
    name,
    if flags.contains(OFlags::PATH) {
      flags - OFlags::NONBLOCK
    } else {
      flags
    },
    Mode::empty(),
    at::ResolveFlags::NO_XDEV | at::ResolveFlags::BENEATH | at::ResolveFlags::NO_SYMLINKS,
  )?;
  #[cfg(not(target_os = "linux"))]
  let fd = at::openat(parent, name, flags, Mode::empty())?;
  let f = File::from(fd);
  if !cfg!(any(target_os = "macos", target_os = "linux"))
    || f.metadata()?.dev() != parent.metadata()?.dev()
  {
    return Err("unsupported filesystem boundary".into());
  }
  Ok(f)
}
fn root(data: &Path, d: &Directory) -> Result<(File, File)> {
  let parent = child(&File::open(data)?, &d.name, directory_flags())?;
  let _stamp = child(&parent, "identity", OFlags::RDONLY)?;
  if !same(&parent, &d.container(data)?)? {
    return Err("container changed".into());
  }
  let name = match &d.operation {
    None => "payload",
    Some(n)
      if n
        .strip_prefix("tree-v1-")
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())) =>
    {
      n
    }
    _ => return Err("invalid operation".into()),
  };
  let dir = child(&parent, name, directory_flags())?;
  let m = dir.metadata()?;
  if (m.dev(), m.ino()) != (parent.metadata()?.dev(), d.ino) {
    return Err("payload identity changed".into());
  }
  Ok((parent, dir))
}
fn inspect(dir: &File, name: &str) -> Result<Entry> {
  let st = at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
  let ino = st.st_ino;
  let kind = match at::FileType::from_raw_mode(st.st_mode) {
    at::FileType::Directory => {
      if child(dir, name, directory_flags())?.metadata()?.ino() != ino {
        return Err("directory changed".into());
      }
      Kind::Directory
    }
    at::FileType::Symlink => {
      #[cfg(target_os = "linux")]
      if child(dir, name, OFlags::PATH)?.metadata()?.ino() != ino {
        return Err("link changed".into());
      }
      Kind::Link(
        blake3::hash(at::readlinkat(dir, name, Vec::new())?.to_bytes())
          .to_hex()
          .to_string(),
      )
    }
    at::FileType::RegularFile => {
      let mut f = child(dir, name, OFlags::RDONLY)?;
      let m = f.metadata()?;
      if !m.is_file() || m.ino() != ino {
        return Err("file changed".into());
      }
      let mut h = blake3::Hasher::new();
      let bytes = std::io::copy(&mut (&mut f).take(m.len().saturating_add(1)), &mut h)?;
      if bytes != m.len() || m.modified()? != f.metadata()?.modified()? {
        return Err("active writer".into());
      }
      Kind::File(h.finalize().to_hex().to_string())
    }
    _ => return Err("unsupported file type".into()),
  };
  Ok(Entry { ino, kind })
}
fn walk(dir: &File, prefix: &str, depth: u8, out: &mut Manifest) -> Result<()> {
  if depth > 64 {
    return Err("tree depth limit".into());
  }
  let meta = dir.metadata()?;
  if meta.mode() & 0o222 == 0 {
    return Err("read-only directory; refusing quarantine".into());
  }
  at::accessat(
    dir,
    ".",
    at::Access::WRITE_OK | at::Access::EXEC_OK,
    AtFlags::empty(),
  )?;
  let before = meta.modified()?;
  for e in at::Dir::read_from(dir)? {
    let e = e?;
    let n = e.file_name().to_str()?;
    if n == "." || n == ".." {
      continue;
    }
    let path = format!("{prefix}{n}");
    if path.len() > 1024 || out.len() >= LIMIT {
      return Err("tree manifest limit".into());
    }
    let entry = inspect(dir, n)?;
    if entry.kind == Kind::Directory {
      let sub = child(dir, n, directory_flags())?;
      if sub.metadata()?.ino() != entry.ino {
        return Err("directory replaced".into());
      }
      walk(&sub, &format!("{path}/"), depth + 1, out)?;
    }
    if out.len() >= LIMIT || out.insert(path, entry).is_some() {
      return Err("duplicate entry".into());
    }
  }
  if before != dir.metadata()?.modified()? {
    return Err("directory changed during walk".into());
  }
  Ok(())
}
fn scan(dir: &File) -> Result<Manifest> {
  let mut out = Manifest::new();
  walk(dir, "", 0, &mut out)?;
  Ok(out)
}
fn subset(current: &Manifest, allowed: &Manifest) -> Result<()> {
  if current.iter().any(|(path, e)| allowed.get(path) != Some(e)) {
    return Err("unknown or changed entry; preserving".into());
  }
  Ok(())
}
fn check_archive(data: &Path, d: &Directory, a: &Allocation, dir: &File) -> Result<()> {
  if d.archive_required == Some(a.revision) {
    let r = d
      .receipt
      .as_ref()
      .filter(|r| r.revision == a.revision)
      .ok_or("verified archive required")?;
    if digest(&external(&r.path, data)?, None)? != r.digest
      || (d.deletion.is_none() && digest(dir, None)? != r.digest)
    {
      return Err("archive mismatch".into());
    }
  }
  Ok(())
}
pub(in crate::storage::managed) fn waive(s: &Shared, id: &str, revision: u64) -> Result<Value> {
  let _busy = Busy::claim(s, id)?;
  let data = s.data.canonicalize()?;
  let before = read(&data)?.remove(id).ok_or("unknown allocation")?;
  authorize(s, &Caller::User, &before.owner)?;
  let d = before.managed.as_ref().ok_or("not managed")?;
  if d.rebuild.is_none()
    || before.revision != revision
    || before.review.is_some()
    || before.decision != Decision::ArchiveRequested
    || d.operation.is_some()
    || d.deletion.is_some()
    || !matches!(before.activity,Activity::Idle(t) if t<=now()?)
  {
    return Err("no matching idle disposable archive hold".into());
  }
  let (_, dir) = root(&data, d)?;
  let mut budget = LIMIT;
  if !has_links(&dir, 0, &mut budget)? {
    return Err("clearance only applies to unsupported links".into());
  }
  let mut after = before.clone();
  after.decision = Decision::Pending;
  after.managed.as_mut().expect("checked").archive_required = None;
  update(&data, id, &before, &after)?;
  Ok(json!({"id":id,"revision":revision,"hold_cleared":true}))
}
fn has_links(dir: &File, depth: u8, left: &mut usize) -> Result<bool> {
  if depth > 64 {
    return Err("depth limit".into());
  }
  for e in at::Dir::read_from(dir)? {
    let e = e?;
    let n = e.file_name().to_str()?;
    if n == "." || n == ".." {
      continue;
    }
    *left = left.checked_sub(1).ok_or("entry limit")?;
    let st = at::statat(dir, n, AtFlags::SYMLINK_NOFOLLOW)?;
    match at::FileType::from_raw_mode(st.st_mode) {
      at::FileType::Symlink => return Ok(true),
      at::FileType::RegularFile if st.st_nlink > 1 => return Ok(true),
      at::FileType::Directory
        if has_links(&child(dir, n, directory_flags())?, depth + 1, left)? =>
      {
        return Ok(true);
      }
      _ => {}
    }
  }
  Ok(false)
}
fn eligible(s: &Shared, a: &Allocation) -> Result<()> {
  authorize(s, &Caller::User, &a.owner)?;
  let at = now()?;
  let d = a.managed.as_ref().ok_or("not managed")?;
  if d.rebuild.is_none()
    || d.measured.is_none()
    || d.reclaimed
    || !matches!(a.activity,Activity::Idle(t) if t<=at)
    || a.review.is_some()
    || a.decision == Decision::ArchiveRequested
    || matches!(a.decision,Decision::RetainUntil(t) if t>at)
  {
    return Err("allocation protected".into());
  }
  match (&d.operation, &d.deletion) {
    (None, None) | (Some(_), Some(Deletion::DeletingV1 { .. })) => Ok(()),
    _ => Err("interrupted operation; recover first".into()),
  }
}
pub(super) fn preview(s: &Shared, id: String, snapshot: Allocation) -> Result<(Preview, Value)> {
  eligible(s, &snapshot)?;
  let d = snapshot.managed.as_ref().expect("checked");
  let data = s.data.canonicalize()?;
  let (parent, dir) = root(&data, d)?;
  let manifest = scan(&dir)?;
  if let Some(Deletion::DeletingV1 { manifest: previous }) = &d.deletion {
    subset(&manifest, &previous.verify(&parent)?)?;
  } else if manifest.is_empty() {
    return Err("already empty".into());
  }
  check_archive(&data, d, &snapshot, &dir)?;
  let hash = sidecar::hash(&manifest)?;
  let answer = format!(
    "DISCARD-TREE {id} {} {:032x}",
    snapshot.revision,
    rand::random::<u128>()
  );
  let info = json!({"challenge":answer,"revision":snapshot.revision,"id":id,"rebuild":d.rebuild,"digest":hash,"entries":manifest.len(),"sample":manifest.keys().take(32).collect::<Vec<_>>(),"partial":d.deletion.is_some(),"last_measured_bytes":snapshot.bytes});
  Ok((
    Preview {
      id,
      snapshot,
      root: dir,
      manifest,
      answer,
      since: Instant::now(),
    },
    info,
  ))
}
fn remove(dir: &File, manifest: &Manifest) -> Result<()> {
  // Reverse lexicographic order places children before parents. Reopen each
  // ancestor from the pinned root; never enumerate new entries for deletion.
  for (path, expected) in manifest.iter().rev() {
    let mut parent = dir.try_clone()?;
    let mut parts = path.split('/').peekable();
    let mut prefix = String::new();
    while let Some(n) = parts.next() {
      if parts.peek().is_none() {
        if inspect(&parent, n)? != *expected {
          return Err("entry changed".into());
        }
        let flags = if expected.kind == Kind::Directory {
          AtFlags::REMOVEDIR
        } else {
          AtFlags::empty()
        };
        at::unlinkat(&parent, n, flags)?;
        break;
      }
      prefix.push_str(n);
      let next = child(&parent, n, directory_flags())?;
      if !manifest.get(&prefix).is_some_and(|e| {
        e.kind == Kind::Directory && Some(e.ino) == next.metadata().ok().map(|m| m.ino())
      }) {
        return Err("ancestor changed".into());
      }
      prefix.push('/');
      parent = next;
    }
  }
  dir.sync_all()?;
  if !scan(dir)?.is_empty() {
    return Err("unexpected remaining content".into());
  }
  Ok(())
}
fn update(data: &Path, id: &str, before: &Allocation, after: &Allocation) -> Result<()> {
  commit(data, id, before, after)?;
  File::open(data)?.sync_all()?;
  Ok(())
}
fn commit(data: &Path, id: &str, before: &Allocation, after: &Allocation) -> Result<()> {
  transaction(data, |db| {
    let a = db.get_mut(id).ok_or("missing allocation")?;
    if a != before {
      return Err("state changed".into());
    }
    *a = after.clone();
    Ok(())
  })
}
fn publish(
  pending: &mut sidecar::Pending<'_>,
  cas: impl FnOnce() -> Result<()>,
  sync: impl FnOnce() -> Result<()>,
) -> Result<()> {
  cas()?;
  // The ledger rename has happened. Even a failed directory sync must
  // leave the referenced manifest available to recovery.
  pending.published = true;
  sync()
}
pub(super) fn confirm(s: &Shared, p: Preview, answer: String) -> Result<Value> {
  if p.answer != answer || p.since.elapsed() > Duration::from_secs(120) {
    return Err("expired or incorrect answer".into());
  }
  let _busy = Busy::claim(s, &p.id)?;
  let data = s.data.canonicalize()?;
  let mut a = p.snapshot;
  eligible(s, &a)?;
  let d = a.managed.as_ref().expect("checked");
  let (parent, dir) = root(&data, d)?;
  if !same(&dir, &p.root)? || scan(&dir)? != p.manifest {
    return Err("changed after preview".into());
  }
  check_archive(&data, d, &a, &dir)?;
  let previous = match &d.deletion {
    Some(Deletion::DeletingV1 { manifest }) => {
      subset(&p.manifest, &manifest.verify(&parent)?)?;
      Some(manifest.clone())
    }
    _ => None,
  };
  let mut pending = Sidecar::stage(&parent, &p.manifest)?;
  let proof = pending.info.clone();
  let sync = || -> Result<()> {
    File::open(&data)?.sync_all()?;
    Ok(())
  };
  let tomb = if let Some(name) = &d.operation {
    name.clone()
  } else {
    let name = format!("tree-v1-{:032x}", rand::random::<u128>());
    let before = a.clone();
    let d = a.managed.as_mut().expect("checked");
    d.operation = Some(name.clone());
    d.deletion = Some(Deletion::QuarantineV1 {
      manifest: proof.clone(),
    });
    publish(&mut pending, || commit(&data, &p.id, &before, &a), sync)?;
    reclaim::rename(&parent, "payload", &name)?;
    name
  };
  std::thread::sleep(Duration::from_secs(1));
  let d = a.managed.as_ref().expect("checked");
  let (current, pinned) = root(&data, d)?;
  if !same(&parent, &current)? || !same(&dir, &pinned)? || scan(&pinned)? != p.manifest {
    return Err("tree changed while settling; preserving".into());
  }
  check_archive(&data, d, &a, &pinned)?;
  let before = a.clone();
  a.managed.as_mut().expect("checked").deletion = Some(Deletion::DeletingV1 {
    manifest: proof.clone(),
  });
  publish(&mut pending, || commit(&data, &p.id, &before, &a), sync)?;
  if let Some(old) = previous {
    old.retire(&parent);
  }
  remove(&pinned, &p.manifest)?;
  let (_, last) = root(&data, a.managed.as_ref().expect("checked"))?;
  if !same(&last, &pinned)? {
    return Err("quarantine changed".into());
  }
  reclaim::rename(&parent, &tomb, "payload")?;
  let before = a.clone();
  finish(&mut a)?;
  update(&data, &p.id, &before, &a)?;
  proof.retire(&parent);
  Ok(json!({"id":p.id,"reclaimed_entries":p.manifest.len(),"revision":a.revision}))
}
fn finish(a: &mut Allocation) -> Result<()> {
  let d = a.managed.as_mut().ok_or("not managed")?;
  d.operation = None;
  d.deletion = None;
  d.measured = Some(now()?);
  a.bytes = 0;
  a.activity = Activity::Idle(now()?);
  a.decision = Decision::Pending;
  // A verified receipt still belongs to this generation until next use.
  Ok(())
}
pub(in crate::storage::managed) fn recover(data: &Path, a: &mut Allocation) -> Result<Value> {
  let d = a.managed.as_ref().ok_or("not managed")?;
  let name = d.operation.as_deref().ok_or("missing operation")?;
  let parent = d.container(data)?;
  match &d.deletion {
    Some(Deletion::QuarantineV1 { manifest }) => {
      manifest.verify(&parent)?;
      if d.open(data).is_err() {
        let (checked, _) = root(data, d)?;
        reclaim::rename(&checked, name, "payload")?;
      }
      let d = a.managed.as_mut().expect("checked");
      d.deletion = None;
      d.operation = None;
      d.measured = None;
      a.bytes = 0;
    }
    Some(Deletion::DeletingV1 { manifest }) => {
      manifest.verify(&parent)?;
      if !matches!(
        at::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW),
        Err(rustix::io::Errno::NOENT)
      ) || !scan(&d.open(data)?)?.is_empty()
      {
        return Err("partial deletion: run reclaim again for fresh consent".into());
      }
      finish(a)?;
    }
    _ => return Err("unknown tree operation".into()),
  }
  Ok(json!({"id_reusable":true}))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
  use super::*;
  #[test]
  fn nested_read_only_is_refused_before_quarantine() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let nested = tmp.path().join("nested");
    fs::create_dir(&nested)?;
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o555))?;
    let result = scan(&File::open(tmp.path())?);
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o700))?;
    assert!(result.is_err());
    Ok(())
  }
  #[cfg(target_os = "linux")]
  #[test]
  fn same_device_bind_is_refused_in_private_namespace() -> Result<()> {
    // Re-enter this test only inside a new user and private mount namespace.
    if let Some(path) = std::env::var_os("STORAGE_BIND_TEST_ROOT") {
      let root = File::open(&path)?;
      let mount = Path::new(&path).join("mount");
      assert_eq!(root.metadata()?.dev(), mount.metadata()?.dev());
      assert!(child(&root, "mount", directory_flags()).is_err());
      return Ok(());
    }
    use std::process::Command;
    if !Command::new("unshare")
      .args(["-Urnm", "true"])
      .status()
      .is_ok_and(|s| s.success())
    {
      return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().canonicalize()?;
    fs::create_dir(path.join("mount"))?;
    fs::create_dir(path.join("source"))?;
    let result = Command::new("unshare")
      .args([
        "-Urnm",
        "--propagation",
        "private",
        "sh",
        "-ec",
        r#"mount --bind source mount; exec "$1" same_device_bind_is_refused_in_private_namespace"#,
        "test",
      ])
      .arg(std::env::current_exe()?)
      .current_dir(&path)
      .env("STORAGE_BIND_TEST_ROOT", &path)
      .status()?;
    assert!(result.success());
    Ok(())
  }
  #[tokio::test]
  async fn partial_requires_new_consent_and_final_rename_recovers() -> Result<()> {
    let (_tmp, node, s, owner) = crate::standing::tests::node().await;
    let data = &s.data;
    let mut d = Directory::create(data, Some("rebuild".into()))?;
    let parent = d.container(data)?;
    let payload = d.open(data)?;
    let path = data.join(&d.name).join("payload");
    fs::write(path.join("one"), "one")?;
    fs::write(path.join("two"), "two")?;
    let tomb = "tree-v1-12345678901234567890123456789012";
    d.measured = Some(1);
    d.operation = Some(tomb.into());
    d.deletion = Some(Deletion::DeletingV1 {
      manifest: Sidecar::write(&parent, &scan(&payload)?)?,
    });
    let a = Allocation {
      owner: owner.to_string(),
      revision: 2,
      activity: Activity::Idle(1),
      bytes: 4,
      review: None,
      decision: Decision::Pending,
      managed: Some(d),
    };
    transaction(data, |db| {
      db.insert("scratch".into(), a);
      Ok(())
    })?;
    reclaim::rename(&parent, "payload", tomb)?;
    at::unlinkat(&payload, "one", AtFlags::empty())?;
    let snapshot = read(data)?.remove("scratch").unwrap();
    let (p, v) = preview(&s, "scratch".into(), snapshot.clone())?;
    assert_eq!(v["entries"], 1);
    assert!(confirm(&s, p, "old confirmation".into()).is_err());
    let (p, v) = preview(&s, "scratch".into(), snapshot.clone())?;
    confirm(&s, p, v["challenge"].as_str().unwrap().into())?;
    assert!(scan(&payload)?.is_empty());
    // Reproduce the final crash window: payload renamed back, ledger still Deleting.
    let mut a = snapshot;
    let d = a.managed.as_mut().unwrap();
    d.deletion = Some(Deletion::DeletingV1 {
      manifest: Sidecar::write(&parent, &Manifest::new())?,
    });
    recover(data, &mut a)?;
    assert!(a.managed.as_ref().unwrap().deletion.is_none());
    node.stop().await?;
    Ok(())
  }
  #[test]
  fn interrupted_tree_does_not_resume_or_accept_unknowns() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let data = tmp.path();
    let mut d = Directory::create(data, Some("rebuild".into()))?;
    let parent = d.container(data)?;
    let payload = d.open(data)?;
    let path = data.join(&d.name).join("payload");
    fs::write(path.join("one"), "one")?;
    fs::write(path.join("two"), "two")?;
    let manifest = scan(&payload)?;
    let tomb = "tree-v1-12345678901234567890123456789012";
    d.operation = Some(tomb.into());
    d.deletion = Some(Deletion::DeletingV1 {
      manifest: Sidecar::write(&parent, &manifest)?,
    });
    let mut a = Allocation {
      owner: "fixture".into(),
      revision: 2,
      activity: Activity::Idle(1),
      bytes: 4,
      review: None,
      decision: Decision::Pending,
      managed: Some(d),
    };
    transaction(data, |db| {
      db.insert("scratch".into(), a.clone());
      Ok(())
    })?;
    reclaim::rename(&parent, "payload", tomb)?;
    at::unlinkat(&payload, "one", AtFlags::empty())?;
    a = read(data)?.remove("scratch").unwrap();
    assert!(recover(data, &mut a).is_err());
    let remaining = scan(&payload)?;
    assert_eq!(remaining.len(), 1);
    subset(&remaining, &manifest)?;
    let path = path.parent().unwrap().join(tomb);
    fs::write(path.join("unknown"), "keep")?;
    assert!(subset(&scan(&payload)?, &manifest).is_err());
    assert!(recover(data, &mut a).is_err());
    assert!(path.join("two").exists());
    assert!(path.join("unknown").exists());
    Ok(())
  }
}
