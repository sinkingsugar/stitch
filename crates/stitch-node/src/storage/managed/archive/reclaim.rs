//! Deliberately narrow: a single, already archived regular file. Never recurse
//! to delete, never follow links, never resume a deletion on startup.
use super::*;
use std::time::Instant;

pub(in crate::storage::managed) enum Consent {
  Single(Box<Single>),
  Tree(Box<tree_discard::Preview>),
}
pub(in crate::storage::managed) struct Single {
  id: String,
  snapshot: Allocation,
  challenge: String,
  since: Instant,
  payload: File,
  file: File,
}
fn eligible(s: &Shared, a: &Allocation) -> Result<&'static str> {
  authorize(s, &Caller::User, &a.owner)?;
  let at = now()?;
  let d = a.managed.as_ref().ok_or("not managed")?;
  if !matches!(a.activity,Activity::Idle(t) if t<=at)
    || d.operation.is_some()
    || d.measured.is_none()
    || d.reclaimed
    || a.review.is_some()
    || matches!(a.decision,Decision::RetainUntil(t) if t>at)
    || a.decision == Decision::ArchiveRequested
  {
    return Err("allocation protected".into());
  }
  if !d.receipt.as_ref().is_some_and(|r| r.revision == a.revision) {
    return Err("archive this revision first".into());
  }
  Ok("idle")
}
fn single(dir: &File) -> Result<(String, File)> {
  let mut entry = None;
  for e in at::Dir::read_from(dir)? {
    let e = e?;
    let n = e.file_name();
    if n == c"." || n == c".." {
      continue;
    }
    if entry.is_some() || e.file_type() != at::FileType::RegularFile {
      return Err("requires exactly one ordinary file".into());
    }
    let f = File::from(at::openat(
      dir,
      n,
      OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW,
      Mode::empty(),
    )?);
    let m = f.metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.dev() != dir.metadata()?.dev() {
      return Err("unsafe entry".into());
    }
    entry = Some((n.to_str()?.to_owned(), f));
  }
  entry.ok_or_else(|| "empty allocation".into())
}
fn verify(data: &Path, a: &Allocation, payload: &File) -> Result<()> {
  let d = a.managed.as_ref().ok_or("not managed")?;
  let r = d.receipt.as_ref().ok_or("missing receipt")?;
  let backup = external(&r.path, data)?;
  if same(payload, &backup)?
    || digest(&backup, None)? != r.digest
    || digest(payload, None)? != r.digest
    || !same(&backup, &external(&r.path, data)?)?
  {
    return Err("manifest or archive changed".into());
  }
  Ok(())
}
pub(in crate::storage::managed) fn preview(s: &Shared, id: String) -> Result<(Consent, Value)> {
  let _busy = Busy::claim(s, &id)?;
  let data = s.data.canonicalize()?;
  let snapshot = read(&data)?.remove(&id).ok_or("unknown allocation")?;
  if snapshot
    .managed
    .as_ref()
    .is_some_and(|d| d.rebuild.is_some())
  {
    let (p, v) = tree_discard::preview(s, id, snapshot)?;
    return Ok((Consent::Tree(Box::new(p)), v));
  }
  eligible(s, &snapshot)?;
  let d = snapshot.managed.as_ref().expect("checked");
  let payload = d.open(&data)?;
  let (name, file) = single(&payload)?;
  verify(&data, &snapshot, &payload)?;
  let challenge = format!(
    "DISCARD {} {} {:032x}",
    id,
    snapshot.revision,
    rand::random::<u128>()
  );
  let info = json!({"id":id,"revision":snapshot.revision,"file":name,"bytes":file.metadata()?.len(),"digest":d.receipt.as_ref().expect("checked").digest,"challenge":challenge});
  Ok((
    Consent::Single(Box::new(Single {
      id,
      snapshot,
      challenge,
      since: Instant::now(),
      payload,
      file,
    })),
    info,
  ))
}
#[cfg(any(target_vendor = "apple", target_os = "linux"))]
pub(super) fn rename(parent: &File, from: &str, to: &str) -> Result<()> {
  at::renameat_with(parent, from, parent, to, at::RenameFlags::NOREPLACE)?;
  parent.sync_all()?;
  Ok(())
}
#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
pub(super) fn rename(_: &File, _: &str, _: &str) -> Result<()> {
  Err("no exclusive rename".into())
}

pub(in crate::storage::managed) fn confirm(
  s: &Shared,
  c: Consent,
  answer: String,
) -> Result<Value> {
  let c = match c {
    Consent::Single(c) => *c,
    Consent::Tree(p) => return tree_discard::confirm(s, *p, answer),
  };
  if answer != c.challenge || c.since.elapsed() > Duration::from_secs(120) {
    return Err("incorrect or expired confirmation".into());
  }
  let _busy = Busy::claim(s, &c.id)?;
  let data = s.data.canonicalize()?;
  let d = c.snapshot.managed.as_ref().ok_or("not managed")?;
  let parent = d.container(&data)?;
  if !same(&d.open(&data)?, &c.payload)? {
    return Err("payload replaced".into());
  }
  verify(&data, &c.snapshot, &c.payload)?;
  let tomb = format!("reclaim-{:032x}", rand::random::<u128>());
  transaction(&data, |db| {
    let a = db.get_mut(&c.id).ok_or("unknown allocation")?;
    eligible(s, a)?;
    if *a != c.snapshot {
      return Err("allocation changed".into());
    }
    a.managed.as_mut().expect("checked").operation = Some(tomb.clone());
    Ok(())
  })?;
  File::open(&data)?.sync_all()?;
  rename(&parent, "payload", &tomb)?;
  let pinned = File::from(at::openat(
    &parent,
    tomb.as_str(),
    directory_flags(),
    Mode::empty(),
  )?);
  if !same(&pinned, &c.payload)? || !same(&parent, &d.container(&data)?)? {
    return Err("tombstone identity mismatch".into());
  }
  verify(&data, &c.snapshot, &pinned)?;
  let (name, file) = single(&pinned)?;
  if !same(&file, &c.file)? {
    return Err("file changed or confirmation expired".into());
  }
  at::unlinkat(&pinned, name.as_str(), AtFlags::empty())?;
  pinned.sync_all()?;
  transaction(&data, |db| {
    let a = db.get_mut(&c.id).ok_or("unknown allocation")?;
    let d = a.managed.as_mut().ok_or("not managed")?;
    if d.operation.as_ref() != Some(&tomb) {
      return Err("hold changed".into());
    }
    d.operation = None;
    d.reclaimed = true;
    a.bytes = 0;
    Ok(json!({"reclaimed":c.id,"revision":a.revision,"archive_preserved":true}))
  })
}

// Recovery is non-destructive. Before the unlink, undo quarantine without
// replacing anything. After it, mark the empty pinned directory retired.
pub(in crate::storage::managed) fn recover(data: &Path, d: &mut Directory) -> Result<Value> {
  let tomb = d.operation.as_deref().ok_or("no hold")?;
  if !tomb
    .strip_prefix("reclaim-")
    .is_some_and(|n| n.len() == 32 && n.bytes().all(|x| x.is_ascii_hexdigit()))
  {
    return Err("bad tombstone name".into());
  }
  let parent = d.container(data)?;
  match at::openat(&parent, tomb, directory_flags(), Mode::empty()) {
    Err(rustix::io::Errno::NOENT) => {
      d.open(data)?;
    }
    Err(e) => return Err(e.into()),
    Ok(fd) => {
      let dir = File::from(fd);
      let m = dir.metadata()?;
      if (m.dev(), m.ino()) != (parent.metadata()?.dev(), d.ino) {
        return Err("wrong tombstone".into());
      }
      if digest(&dir, None)? == d.receipt.as_ref().ok_or("missing receipt")?.digest {
        rename(&parent, tomb, "payload")?;
      } else {
        for entry in at::Dir::read_from(&dir)? {
          let e = entry?;
          let n = e.file_name();
          if n != c"." && n != c".." {
            return Err("unexpected tombstone contents".into());
          }
        }
        d.reclaimed = true;
      }
    }
  }
  d.operation = None;
  Ok(json!({"recovered":true,"reclaimed":d.reclaimed}))
}
