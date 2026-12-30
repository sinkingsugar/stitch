//! A foreground run belongs to one local user connection. No disconnect,
//! timeout, PID lookup or restart can turn its lease into idle.
use super::*;
use rustix::fs::{self as at, AtFlags, Mode, OFlags};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Directory {
  name: String,
  dev: u64,
  ino: u64,
  last_auto: Option<u64>,
  measured: Option<u64>,
}
fn directory_flags() -> OFlags {
  OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY
}
impl Directory {
  fn create(data: &Path) -> Result<Self> {
    let name = format!("allocation-{:032x}", rand::random::<u128>());
    let path = data.join(&name);
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let m = fs::symlink_metadata(path)?;
    Ok(Self {
      name,
      dev: m.dev(),
      ino: m.ino(),
      last_auto: None,
      measured: None,
    })
  }
  pub(super) fn open(&self, data: &Path) -> Result<File> {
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
    let m = dir.metadata()?;
    if (m.dev(), m.ino()) != (self.dev, self.ino) {
      return Err("allocation identity changed".into());
    }
    Ok(dir)
  }
}

// Physical blocks, not logical lengths. Never traverse symlinks, open special
// files, or cross devices. Unsupported trees stay protected rather than guessed.
fn measure(dir: &File, depth: u8, left: &mut usize) -> Result<u64> {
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
    if u64::try_from(st.st_dev).ok() != Some(m.dev()) {
      return Err("foreign filesystem".into());
    }
    let size = match at::FileType::from_raw_mode(st.st_mode) {
      at::FileType::Directory => {
        let child = File::from(at::openat(dir, name, directory_flags(), Mode::empty())?);
        let meta = child.metadata()?;
        if meta.dev() != m.dev() || meta.ino() != st.st_ino {
          return Err("tree changed".into());
        }
        measure(&child, depth + 1, left)?
      }
      at::FileType::RegularFile if st.st_nlink == 1 => u64::try_from(st.st_blocks)?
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
  id: String,
  token: u64,
  dir: Directory,
  ask_below: Option<u64>,
}
#[derive(Default)]
pub(crate) struct Session(Option<Run>);
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
enum Command {
  Start {
    id: String,
    owner: String,
    ask_below: Option<u64>,
  },
  Complete,
}
impl Session {
  pub(crate) async fn run(
    &mut self,
    s: &Arc<Shared>,
    caller: &Caller,
    input: &str,
  ) -> Result<Value> {
    let Ok(op) = serde_json::from_str::<Command>(input) else {
      return super::run(s, caller, input).await;
    };
    if !caller.is_user() {
      return Err("managed execution requires the local user".into());
    }
    match op {
      Command::Start {
        id,
        owner,
        ask_below,
      } => {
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
        let run = transaction(&s.data, |db| {
          let a = match db.entry(id.clone()) {
            std::collections::btree_map::Entry::Vacant(v) => v.insert(Allocation {
              owner: owner.clone(),
              bytes: 0,
              revision: 0,
              activity: Activity::Unknown,
              decision: Decision::Pending,
              review: None,
              managed: Some(Directory::create(&s.data)?),
            }),
            std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
          };
          same_owner(s, &owner.parse()?, &a.owner.parse()?)?;
          let dir = a
            .managed
            .clone()
            .ok_or("cannot adopt a declared allocation")?;
          dir.open(&s.data)?;
          a.set_activity(Activity::Leased, None)?;
          Ok(Run {
            id,
            token: a.revision,
            dir,
            ask_below,
          })
        })?;
        let path = s.data.join(&run.dir.name).canonicalize()?;
        let response = json!({"path":path,"id":run.id});
        self.0 = Some(run);
        Ok(response)
      }
      Command::Complete => {
        let Run {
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
            measure(&root, 0, &mut budget)?,
            crate::transfer::available_disk_space(&path),
          ))
        })
        .await??;
        let revision = transaction(&s.data, |db| {
          let a = db.get_mut(&id).ok_or("missing allocation")?;
          authorize(s, caller, &a.owner)?;
          if a.managed.as_ref() != Some(&dir) {
            return Err("directory changed".into());
          }
          dir.open(&s.data)?;
          let at = now()?;
          a.set_activity(Activity::Idle(at), Some(token))?;
          a.bytes = bytes;
          a.managed.as_mut().expect("checked").measured = Some(at);
          Ok(a.revision)
        })?;
        let pressure = ask_below
          .zip(available)
          .map(|(limit, free)| limit.saturating_sub(free));
        let review = if let Some(shortfall) = pressure.filter(|n| *n > 0) {
          Some(
            ask(s, &id, shortfall, Some(revision))
              .await
              .unwrap_or_else(|e| json!({"skipped":e.to_string()})),
          )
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
