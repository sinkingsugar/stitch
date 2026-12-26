//! Local disk policy. Never reconstruct ownership from a name, a synced
//! issue or the contents of a checkout.
use super::*;
use crate::{mirror::Repo, transfer::available_disk_space};
use std::{collections::HashSet, path::Path};

#[cfg(target_os = "linux")]
mod cleanup;
#[cfg(target_os = "linux")]
pub(crate) use cleanup::created;
#[cfg(not(target_os = "linux"))]
pub(crate) fn created(_: &Path, _: &str, _: &Path, _: &Path) {}

const GIB: u64 = 1 << 30;
fn floor(path: &Path, free: Option<u64>, min: u64) -> Result<()> {
  if min == 0 || free.is_some_and(|n| n / GIB >= min) {
    return Ok(());
  }
  let have = free.map_or_else(|| "unknown".into(), |n| format!("{} GiB", n / GIB));
  Err(Error::Config(format!(
    "cannot start fixer: {} has {have} free, need {min} GiB; free disk space or change [self_improve] min_free_gib (0 disables)",
    path.display()
  )))
}

pub(super) fn admission(s: &Shared, places: &[Repo], app: Option<&Path>) -> Result<()> {
  let min = crate::config::Config::load(&s.data)?
    .self_improve
    .and_then(|c| c.min_free_gib)
    .unwrap_or(100);
  for r in places
    .iter()
    .filter(|r| r.default || Some(r.path.as_path()) == app)
  {
    let parent = r.path.parent().unwrap_or(&r.path);
    floor(parent, available_disk_space(parent), min)?;
  }
  Ok(())
}

pub(crate) async fn run(s: Arc<Shared>, mut stop: tokio::sync::watch::Receiver<bool>) {
  let mut warned = HashSet::new();
  loop {
    tokio::select! { _=stop.changed()=>return, _=tokio::time::sleep(std::time::Duration::from_secs(60))=>{} }
    if settings(&s).node.as_deref() != Some(s.state().node.as_str()) {
      continue;
    }
    let repos = places(&s);
    let low = repos
      .iter()
      .filter_map(|r| {
        let p = r.path.parent()?;
        Some((available_disk_space(p)? / GIB, p))
      })
      .min();
    let mut active = HashSet::new();
    if let Some((n, p)) = low
      && n < 50
    {
      for r in reservations(&s) {
        let t = crate::fork::current(&s, &r.fixer);
        if !crate::detached::is_running(&s, &t) {
          continue;
        }
        active.insert(t.clone());
        if warned.contains(&t) {
          continue;
        }
        let body = format!(
          "Only {n} GiB free at {} (below 50 GiB) during fix {}. Avoid extra builds; the fixer has not been stopped.",
          p.display(),
          r.issue
        );
        crate::detached::interject_with(
          &s,
          &t,
          &body,
          "Stitch",
          crate::chat::Asker {
            thread: None,
            keep: true,
            typed: false,
            chat: None,
          },
          vec![],
          None,
        );
        let _ = crate::notices::send(&s, Some(&t), Some("Low disk space"), &body).await;
      }
    }
    warned = active;
    #[cfg(target_os = "linux")]
    cleanup::sweep(&s, &repos).await;
  }
}

#[test]
fn disk_floor() {
  let p = Path::new("/repo");
  let refused = floor(p, Some(100 * GIB - 1), 100).unwrap_err().to_string();
  for part in ["99 GiB free", "need 100 GiB", "[self_improve] min_free_gib"] {
    assert!(refused.contains(part), "{refused}");
  }
  assert!(floor(p, Some(100 * GIB), 100).is_ok());
  assert!(floor(p, None, 100).is_err());
  assert!(floor(p, None, 0).is_ok());
}
