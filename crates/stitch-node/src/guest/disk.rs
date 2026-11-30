//! The guests' data disks (design §2.32): each guest boots with a data
//! disk (the SDK's `kind: "data"`, kept in OPFS), on which unkernel's base
//! puts the root overlay's upper layer: packages and files outside /work
//! live there, across reboots, until a reset. OPFS is the page's origin's,
//! so each disk is named by a port of its own (`port_of`), its guest's
//! bridge always served there: the phone's one guest (`node`), a
//! desktop's thread's (`t-<thread>`), a fresh session's slot
//! (`fresh-<n>`, made again at each boot). A reset is marked here
//! (`mark_reset`) and done by the page at that guest's next boot, before
//! the disk opens.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// The ports disks are given from: below every system's ephemeral range.
const FIRST: u16 = 20_000;
const SPAN: u16 = 10_000;

#[derive(Default, Serialize, Deserialize)]
struct Disks {
  /// Disk name to its port.
  #[serde(default)]
  ports: BTreeMap<String, u16>,
  /// Disks to make again from the template at their next boot.
  #[serde(default)]
  reset: Vec<String>,
}

static LOCK: Mutex<()> = Mutex::new(());

fn file(data: &Path) -> PathBuf {
  data.join("guest").join("disks.toml")
}

fn read(data: &Path) -> Disks {
  std::fs::read_to_string(file(data))
    .ok()
    .and_then(|t| toml::from_str(&t).ok())
    .unwrap_or_default()
}

fn write(data: &Path, d: &Disks) {
  let path = file(data);
  if let Some(p) = path.parent() {
    let _ = std::fs::create_dir_all(p);
  }
  let tmp = path.with_extension("toml.tmp");
  let text = toml::to_string(d).unwrap_or_default();
  if std::fs::write(&tmp, text).is_ok() {
    let _ = std::fs::rename(&tmp, &path);
  }
}

/// Whether nothing listens on `port` on loopback now.
fn free(port: u16) -> bool {
  std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// A port no other disk has and nothing listens on, from where `name`
/// hashes to.
fn pick(d: &Disks, name: &str, avoid: u16) -> u16 {
  let mut h: u32 = 2_166_136_261;
  for b in name.bytes() {
    h = (h ^ u32::from(b)).wrapping_mul(16_777_619);
  }
  let start = (h % u32::from(SPAN)) as u16;
  let taken: Vec<u16> = d.ports.values().copied().collect();
  (0..SPAN)
    .map(|i| FIRST + (start + i) % SPAN)
    .find(|p| *p != avoid && !taken.contains(p) && free(*p))
    .unwrap_or(0)
}

/// The port of disk `name`: its own, given once and kept.
pub(crate) fn port_of(data: &Path, name: &str) -> u16 {
  let _l = LOCK.lock().expect("disks lock");
  let mut d = read(data);
  if let Some(p) = d.ports.get(name) {
    return *p;
  }
  let p = pick(&d, name, 0);
  if p != 0 {
    d.ports.insert(name.to_owned(), p);
    write(data, &d);
  }
  p
}

/// Another port for disk `name`, whose own was taken by something else:
/// its old disk stays where it was, out of reach; this one is new.
pub(crate) fn repick(data: &Path, name: &str, taken: u16) -> u16 {
  let _l = LOCK.lock().expect("disks lock");
  let mut d = read(data);
  d.ports.remove(name);
  let p = pick(&d, name, taken);
  if p != 0 {
    d.ports.insert(name.to_owned(), p);
    write(data, &d);
  }
  p
}

/// Every disk given a port here.
pub(crate) fn names(data: &Path) -> Vec<String> {
  let _l = LOCK.lock().expect("disks lock");
  read(data).ports.into_keys().collect()
}

/// Marks disk `name` to be made again, empty, at its next boot.
pub(crate) fn mark_reset(data: &Path, name: &str) {
  let _l = LOCK.lock().expect("disks lock");
  let mut d = read(data);
  if !d.reset.iter().any(|n| n == name) {
    d.reset.push(name.to_owned());
    write(data, &d);
  }
}

/// Whether disk `name` is to be made again at this boot.
pub(crate) fn reset_pending(data: &Path, name: &str) -> bool {
  let _l = LOCK.lock().expect("disks lock");
  read(data).reset.iter().any(|n| n == name)
}

/// Disk `name` was made again.
pub(crate) fn reset_done(data: &Path, name: &str) {
  let _l = LOCK.lock().expect("disks lock");
  let mut d = read(data);
  let before = d.reset.len();
  d.reset.retain(|n| n != name);
  if d.reset.len() != before {
    write(data, &d);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_disk_keeps_its_port_and_a_reset_is_kept_until_done() {
    let data = tempfile::tempdir().unwrap();
    let a = port_of(data.path(), "t-a");
    let b = port_of(data.path(), "t-b");
    assert!(a >= FIRST && b >= FIRST && a != b);
    assert_eq!(port_of(data.path(), "t-a"), a);
    // Taken by something else: another, kept from then on.
    let c = repick(data.path(), "t-a", a);
    assert_ne!(c, a);
    assert_eq!(port_of(data.path(), "t-a"), c);
    assert_eq!(names(data.path()), vec!["t-a".to_owned(), "t-b".to_owned()]);
    assert!(!reset_pending(data.path(), "t-b"));
    mark_reset(data.path(), "t-b");
    mark_reset(data.path(), "t-b");
    assert!(reset_pending(data.path(), "t-b"));
    reset_done(data.path(), "t-b");
    assert!(!reset_pending(data.path(), "t-b"));
  }
}
