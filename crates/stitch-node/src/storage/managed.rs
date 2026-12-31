//! A foreground run belongs to one local user connection. No disconnect,
//! timeout, PID lookup or restart can turn its lease into idle.
use super::*;
use rustix::fs::{self as at, AtFlags, Mode, OFlags};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;
mod archive;
pub(crate) mod cargo;

struct Busy(Arc<std::sync::Mutex<HashSet<String>>>, String);
impl Busy {
  fn claim(s: &Shared, id: &str) -> Result<Self> {
    if !s
      .storage_busy
      .lock()
      .expect("storage busy")
      .insert(id.into())
    {
      return Err("active storage session".into());
    }
    Ok(Self(s.storage_busy.clone(), id.into()))
  }
}
impl Drop for Busy {
  fn drop(&mut self) {
    self.0.lock().expect("storage busy").remove(&self.1);
  }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Directory {
  name: String,
  ino: u64,
  last_auto: Option<u64>,
  pub(super) measured: Option<u64>,
  #[serde(default)]
  marker: String,
  #[serde(default)]
  pub(super) operation: Option<String>,
  #[serde(default)]
  receipt: Option<archive::Receipt>,
  #[serde(default)]
  pub(super) reclaimed: bool,
  #[serde(default)]
  rebuild: Option<String>,
  #[serde(default)]
  pub(super) deletion: Option<archive::Deletion>,
  #[serde(default)]
  archive_required: Option<u64>,
  #[serde(default)]
  cargo_workspace: Option<String>,
  #[serde(default)]
  cargo_shared: bool,
}
fn directory_flags() -> OFlags {
  OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY
}
impl Directory {
  fn create(data: &Path, rebuild: Option<String>) -> Result<Self> {
    let name = format!("allocation-{:032x}", rand::random::<u128>());
    let path = data.join(&name);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let marker = format!("{:032x}", rand::random::<u128>());
    let mut stamp = File::create_new(path.join("identity"))?;
    stamp.write_all(marker.as_bytes())?;
    stamp.sync_all()?;
    fs::DirBuilder::new()
      .mode(0o700)
      .create(path.join("payload"))?;
    let m = fs::symlink_metadata(path.join("payload"))?;
    Ok(Self {
      marker,
      operation: None,
      receipt: None,
      reclaimed: false,
      rebuild,
      deletion: None,
      archive_required: None,
      cargo_workspace: None,
      cargo_shared: false,
      name,
      ino: m.ino(),
      last_auto: None,
      measured: None,
    })
  }
  fn container(&self, data: &Path) -> Result<File> {
    if !self
      .name
      .strip_prefix("allocation-")
      .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
      return Err("invalid allocation name".into());
    }
    let dir = File::from(at::open(
      data.join(&self.name),
      directory_flags(),
      Mode::empty(),
    )?);
    let mut marker = String::new();
    let stamp = File::from(at::openat(
      &dir,
      "identity",
      OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
      Mode::empty(),
    )?);
    if !stamp.metadata()?.is_file()
      || stamp.metadata()?.dev() != dir.metadata()?.dev()
      || dir.metadata()?.dev() != data.metadata()?.dev()
    {
      return Err("not an identity file".into());
    }
    stamp.take(33).read_to_string(&mut marker)?;
    if marker.len() != 32 || marker != self.marker {
      return Err("allocation marker changed".into());
    }
    Ok(dir)
  }
  pub(super) fn open(&self, data: &Path) -> Result<File> {
    let dir = self.container(data)?;
    let device = dir.metadata()?.dev();
    let dir = File::from(at::openat(
      &dir,
      "payload",
      directory_flags(),
      Mode::empty(),
    )?);
    let m = dir.metadata()?;
    if (m.dev(), m.ino()) != (device, self.ino) {
      return Err("allocation identity changed".into());
    }
    Ok(dir)
  }
}

// Physical blocks, not logical lengths. Never traverse symlinks, open special
// files, or cross devices. Unsupported trees stay protected rather than guessed.
fn measure(dir: &File, depth: u8, left: &mut usize, seen: &mut HashSet<u64>) -> Result<u64> {
  if depth > 96 {
    return Err("allocation too deep".into());
  }
  let m = dir.metadata()?;
  let mut bytes = m.blocks().checked_mul(512).ok_or("size overflow")?;
  for entry in at::Dir::read_from(dir)? {
    let entry = entry?;
    let name = entry.file_name();
    if name == c"." || name == c".." {
      continue;
    }
    *left = left.checked_sub(1).ok_or("allocation entry limit")?;
    let st = at::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    // dev_t is signed on Darwin and already u64 on Linux.
    if i128::from(st.st_dev) != i128::from(m.dev()) {
      return Err("foreign filesystem".into());
    }
    let size = match at::FileType::from_raw_mode(st.st_mode) {
      at::FileType::Directory => {
        let child = File::from(at::openat(dir, name, directory_flags(), Mode::empty())?);
        let meta = child.metadata()?;
        if meta.dev() != m.dev() || meta.ino() != st.st_ino {
          return Err("tree changed".into());
        }
        measure(&child, depth + 1, left, seen)?
      }
      at::FileType::RegularFile | at::FileType::Symlink if !seen.insert(st.st_ino) => 0,
      at::FileType::RegularFile | at::FileType::Symlink => u64::try_from(st.st_blocks)?
        .checked_mul(512)
        .ok_or("size overflow")?,
      _ => return Err("links or special files in allocation".into()),
    };
    bytes = bytes.checked_add(size).ok_or("size overflow")?;
  }
  if m.modified()? != dir.metadata()?.modified()? {
    return Err("tree changed".into());
  }
  Ok(bytes)
}

pub(super) fn reserve(db: &mut Ledger, id: &str, revision: u64, at: u64) -> Result<()> {
  if db
    .values()
    .filter_map(|a| a.managed.as_ref()?.last_auto)
    .any(|t| at.saturating_sub(t) < 3600)
  {
    return Err("automatic review rate limited".into());
  }
  let a = db.get_mut(id).ok_or("missing allocation")?;
  if a.revision != revision || a.bytes == 0 {
    return Err("changed or empty allocation".into());
  }
  a.managed.as_mut().ok_or("not managed")?.last_auto = Some(at);
  Ok(())
}

struct Run {
  busy: Busy,
  id: String,
  token: u64,
  dir: Directory,
  ask_below: Option<u64>,
}
#[derive(Default)]
pub(crate) struct Session(Option<Run>, Option<archive::Consent>);
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
  Adopt {
    id: String,
    owner: String,
    revision: u64,
    attest_idle: bool,
  },
  Cargo {
    workspace: String,
  },
  #[serde(rename = "clear_archive_hold")]
  ClearArchiveHold {
    id: String,
    revision: u64,
    accept_no_archive: bool,
  },
  Reclaim {
    id: String,
  },
  Confirm {
    answer: String,
  },
  Start {
    id: String,
    owner: String,
    ask_below: Option<u64>,
    #[serde(default)]
    disposable: bool,
    rebuild: Option<String>,
  },
  Complete,
  Recover {
    id: String,
    revision: u64,
    attest_idle: bool,
  },
  Archive {
    id: String,
    root: PathBuf,
  },
  Restore {
    id: String,
    to: PathBuf,
  },
}
impl Session {
  pub(crate) async fn run(
    &mut self,
    s: &Arc<Shared>,
    caller: &Caller,
    unconfined_thread: bool,
    peer: crate::peer::Peer,
    input: &str,
  ) -> Result<Value> {
    let Ok(op) = serde_json::from_str::<Command>(input) else {
      return super::run(s, caller, input).await;
    };
    if let Command::Cargo { workspace } = op {
      if self.0.is_some() {
        return Err("connection already leased".into());
      }
      let Caller::Thread(thread) = caller else {
        return Err("Cargo needs an identified thread shell".into());
      };
      let grant = if unconfined_thread {
        None
      } else {
        Some(
          crate::peer::cargo_grant(s, peer)
            .await
            .ok_or("no sandbox allocation grant")?,
        )
      };
      let Some((run, response)) = cargo::start(s, thread, &workspace, grant.as_deref())? else {
        return Ok(json!({"busy":true}));
      };
      self.0 = Some(run);
      return Ok(response);
    }
    let finishing_cargo = matches!(op, Command::Complete)
      && self
        .0
        .as_ref()
        .is_some_and(|r| r.dir.cargo_workspace.is_some());
    if !caller.is_user() && !finishing_cargo {
      return Err("managed execution requires the local user".into());
    }
    match op {
      Command::Cargo { .. } => unreachable!(),
      Command::Adopt {
        id,
        owner,
        revision,
        attest_idle,
      } => {
        let _busy = Busy::claim(s, &id)?;
        authorize(s, caller, &owner)?;
        transaction(&s.data, |db| {
          let a = db.get_mut(&id).ok_or("unknown allocation")?;
          if !attest_idle || a.revision != revision || a.review.is_some() {
            return Err("attest idle at the current revision without pending review".into());
          }
          let old = a.owner.parse()?;
          let index = s.state().index.lock().expect("index lock");
          if index.record(&old)?.is_some() || index.try_compaction_newest(&old)? != old {
            return Err("owner not orphaned".into());
          }
          drop(index);
          let d = a.managed.as_mut().ok_or("not managed")?;
          // Do not transfer a prior thread's private sandbox grant or cache
          // into a new trust domain. Adoption is only for user recovery.
          d.cargo_workspace = None;
          d.cargo_shared = false;
          a.owner = owner;
          Ok(json!({"id":id,"owner":a.owner,"revision":a.revision}))
        })
      }
      Command::ClearArchiveHold {
        id,
        revision,
        accept_no_archive,
      } => {
        if !accept_no_archive {
          return Err("explicit waiver required".into());
        }
        let s = s.clone();
        tokio::task::spawn_blocking(move || archive::tree_discard::waive(&s, &id, revision)).await?
      }
      Command::Reclaim { id } => {
        self.1 = None;
        let s = s.clone();
        let (consent, info) =
          tokio::task::spawn_blocking(move || archive::preview(&s, id)).await??;
        self.1 = Some(consent);
        Ok(info)
      }
      Command::Confirm { answer } => {
        let c = self.1.take().ok_or("no current confirmation")?;
        let s = s.clone();
        tokio::task::spawn_blocking(move || archive::confirm(&s, c, answer)).await?
      }
      Command::Archive { id, root } => archive::transfer(s, &id, root, false).await,
      Command::Restore { id, to } => archive::transfer(s, &id, to, true).await,
      Command::Recover {
        id,
        revision,
        attest_idle,
      } => {
        let _busy = Busy::claim(s, &id)?;
        transaction(&s.data, |db| {
          let a = db.get_mut(&id).ok_or("unknown allocation")?;
          authorize(s, caller, &a.owner)?;
          let d = a.managed.as_mut().ok_or("not managed")?;
          if !attest_idle
            || a.revision != revision
            || (a.activity != Activity::Leased && d.operation.is_none())
          {
            return Err("attest idle at the held revision".into());
          }
          d.container(&s.data)?;
          if d.deletion.is_some() {
            return archive::tree_discard::recover(&s.data, a);
          }
          if let Some(op) = &d.operation {
            if op.starts_with("reclaim-") {
              return archive::recover(&s.data, d);
            }
            d.operation = None;
            return Ok(json!({"id":id,"revision":revision,"recovered":true}));
          }
          d.open(&s.data)?;
          d.operation = None;
          d.measured = None;
          d.receipt = None;
          d.archive_required = None;
          a.bump()?;
          a.activity = Activity::Idle(now()?);
          a.bytes = 0;
          a.review = None;
          if a.decision == Decision::Release {
            a.decision = Decision::Pending;
          }
          Ok(json!({"id":id,"revision":a.revision,"status":"unknown-size"}))
        })
      }
      Command::Start {
        id,
        owner,
        ask_below,
        disposable,
        rebuild,
      } => {
        if disposable != rebuild.is_some()
          || rebuild.as_ref().is_some_and(|text| {
            text.trim().is_empty() || text.len() > 1024 || text.chars().any(char::is_control)
          })
        {
          return Err("--disposable requires nonempty --rebuild text (up to 1024 bytes)".into());
        }
        if self.0.is_some()
          || id.is_empty()
          || id.len() > 128
          || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
        {
          return Err("invalid or already running allocation".into());
        }
        authorize(s, caller, &owner)?;
        let busy = Busy::claim(s, &id)?;
        let run = transaction(&s.data, |db| {
          let a = match db.entry(id.clone()) {
            std::collections::btree_map::Entry::Vacant(v) => v.insert(Allocation {
              owner: owner.clone(),
              bytes: 0,
              revision: 0,
              activity: Activity::Unknown,
              decision: Decision::Pending,
              review: None,
              managed: Some(Directory::create(&s.data, rebuild)?),
            }),
            std::collections::btree_map::Entry::Occupied(_) if disposable => {
              return Err("disposability is creation-only".into());
            }
            std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
          };
          same_owner(s, &owner.parse()?, &a.owner.parse()?)?;
          let d = a
            .managed
            .as_mut()
            .ok_or("cannot adopt a declared allocation")?;
          if d.cargo_workspace.is_some() {
            return Err("use the workspace's Cargo shell".into());
          }
          if d.reclaimed || d.operation.is_some() || d.deletion.is_some() {
            return Err("interrupted operation; recovery required".into());
          }
          d.receipt = None;
          d.archive_required = None;
          d.measured = None;
          let dir = d.clone();
          dir.open(&s.data)?;
          a.set_activity(Activity::Leased, None)?;
          Ok(Run {
            busy,
            id,
            token: a.revision,
            dir,
            ask_below,
          })
        })?;
        let path = s.data.canonicalize()?.join(&run.dir.name).join("payload");
        let response = json!({"path":path,"id":run.id});
        self.0 = Some(run);
        Ok(response)
      }
      Command::Complete => {
        let Run {
          busy: _busy,
          id,
          token,
          dir,
          ask_below,
        } = self.0.take().ok_or("no run on this connection")?;
        let root = dir.open(&s.data)?;
        let path: PathBuf = s.data.join(&dir.name);
        let (bytes, available) = tokio::task::spawn_blocking(move || -> Result<_> {
          let mut budget = 1_000_000;
          Ok((
            measure(&root, 0, &mut budget, &mut HashSet::new()).ok(),
            crate::transfer::available_disk_space(&path),
          ))
        })
        .await??;
        let revision = transaction(&s.data, |db| {
          let a = db.get_mut(&id).ok_or("missing allocation")?;
          if dir.cargo_shared {
            let Caller::Thread(thread) = caller else {
              return Err("unknown cargo caller".into());
            };
            authorize(s, caller, thread.as_str())?;
          } else {
            authorize(s, caller, &a.owner)?;
          }
          if a.managed.as_ref() != Some(&dir) {
            return Err("directory changed".into());
          }
          dir.open(&s.data)?;
          let at = now()?;
          a.set_activity(Activity::Idle(at), Some(token))?;
          a.bytes = bytes.unwrap_or(0);
          a.managed.as_mut().expect("checked").measured = bytes.map(|_| at);
          Ok(a.revision)
        })?;
        let pressure = ask_below
          .zip(available)
          .map(|(limit, free)| limit.saturating_sub(free));
        let review = if let Some(shortfall) = pressure.filter(|n| *n > 0) {
          let s = s.clone();
          let allocation = id.clone();
          tokio::spawn(async move {
            if let Err(e) = ask(&s, &allocation, shortfall, Some(revision)).await {
              eprintln!("storage review {allocation} skipped: {e}");
            }
          });
          Some("queued")
        } else {
          None
        };
        Ok(
          json!({"id":id,"bytes":bytes,"available_bytes":available,"pressure_bytes":pressure,"review":review}),
        )
      }
    }
  }
}
