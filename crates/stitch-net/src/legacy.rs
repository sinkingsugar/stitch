//! The frozen legacy list (design §2.6, Peer identity v2 §7):
//! `<data>/identity/legacy.toml`, the v1 peers a node trusted when it
//! pinned its fleet, and what has happened to them since. It only
//! shrinks: a peer is **upgraded** once this node holds its v2 admission
//! with access (then `/1` and `screen/1` refuse its legacy endpoint and
//! every endpoint of its routes, for good, across restarts, even if the
//! admission later loses access), or **removed** (an unsigned v1 `revoke`,
//! `stitch peer remove`). `disabled` (`stitch fleet legacy disable`) ends
//! `/1` altogether.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Error, Peer, Result};

fn durable_tmp(path: &Path) -> PathBuf {
  let mut tmp = path.as_os_str().to_os_string();
  tmp.push(".tmp");
  PathBuf::from(tmp)
}

/// Writes `path` whole and durably: a temporary file, synced, renamed
/// into place, the directory synced (the cutoff and the pin must survive a
/// crash or a power loss as written).
pub(crate) fn write_durably(path: &Path, bytes: &[u8]) -> Result<()> {
  use std::io::Write;
  let io = |source| Error::Io {
    path: path.display().to_string(),
    source,
  };
  let parent = path.parent().unwrap_or(Path::new("."));
  std::fs::create_dir_all(parent).map_err(io)?;
  let tmp = durable_tmp(path);
  {
    let mut f = std::fs::File::create(&tmp).map_err(io)?;
    f.write_all(bytes).map_err(io)?;
    f.sync_all().map_err(io)?;
  }
  std::fs::rename(&tmp, path).map_err(io)?;
  if let Ok(d) = std::fs::File::open(parent) {
    let _ = d.sync_all();
  }
  Ok(())
}

/// Path to the durable local marker enabling this node as its fleet's
/// migration seed (`<identity>/migrate-seed`).
pub fn migrate_seed_path(identity: &Path) -> PathBuf {
  identity.join("migrate-seed")
}

/// Whether the local migration seed marker is present.
pub fn migrate_seed_marked(identity: &Path) -> bool {
  migrate_seed_path(identity).is_file()
}

/// Writes (durably) or removes `<identity>/migrate-seed`. Returns whether
/// the marker's presence changed.
pub fn set_migrate_seed_marker(identity: &Path, enabled: bool) -> Result<bool> {
  let path = migrate_seed_path(identity);
  if enabled {
    let existed = path.is_file();
    write_durably(&path, b"enabled\n")?;
    Ok(!existed)
  } else {
    match std::fs::remove_file(&path) {
      Ok(()) => {
        if let Some(parent) = path.parent()
          && let Ok(d) = std::fs::File::open(parent)
        {
          let _ = d.sync_all();
        }
        Ok(true)
      }
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
      Err(source) => Err(Error::Io {
        path: path.display().to_string(),
        source,
      }),
    }
  }
}

/// One peer of the frozen list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyPeer {
  pub name: String,
  /// Its v1 endpoint ID.
  pub endpoint: String,
  /// The v2 node it became (`nid-…`): upgraded, `/1` refused from now on.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub upgraded: Option<String>,
  /// Removed from the list (a v1 `revoke`, or by the user): `/1` refused.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub removed: bool,
}

/// `legacy.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Legacy {
  /// `/1` off altogether (`stitch fleet legacy disable`).
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub disabled: bool,
  #[serde(default, rename = "peer")]
  pub peers: Vec<LegacyPeer>,
  /// Every endpoint an upgraded node was seen to use (its legacy endpoint,
  /// its routes'): refused on `/1` for good, frozen peer or not.
  #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
  pub refused: BTreeSet<String>,
}

impl Legacy {
  pub fn path(identity: &Path) -> PathBuf {
    identity.join("legacy.toml")
  }

  pub fn load(path: &Path) -> Result<Option<Legacy>> {
    match std::fs::read_to_string(path) {
      Ok(t) => toml::from_str(&t)
        .map(Some)
        .map_err(|e| Error::Config(format!("{}: {e}", path.display()))),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
      Err(source) => Err(Error::Io {
        path: path.display().to_string(),
        source,
      }),
    }
  }

  /// Written whole, through a temporary file.
  pub fn save(&self, path: &Path) -> Result<()> {
    let text = toml::to_string(self).map_err(|e| Error::Config(e.to_string()))?;
    let io = |source| Error::Io {
      path: path.display().to_string(),
      source,
    };
    if let Some(parent) = path.parent() {
      std::fs::create_dir_all(parent).map_err(io)?;
    }
    crate::legacy::write_durably(path, text.as_bytes())
  }

  /// The list frozen from the v1 peers trusted now.
  pub fn freeze(peers: &[Peer]) -> Legacy {
    let mut out = Legacy::default();
    for p in peers {
      if !out.peers.iter().any(|q| q.endpoint == p.id) {
        out.peers.push(LegacyPeer {
          name: p.name.clone(),
          endpoint: p.id.clone(),
          upgraded: None,
          removed: false,
        });
      }
    }
    out
  }

  /// The name `/1` may serve `endpoint` as: a frozen peer, neither
  /// upgraded nor removed, its endpoint never seen as an upgraded node's.
  pub fn allows_v1(&self, endpoint: &str) -> Option<&str> {
    if self.disabled || self.refused.contains(endpoint) {
      return None;
    }
    self
      .peers
      .iter()
      .find(|p| p.endpoint == endpoint && p.upgraded.is_none() && !p.removed)
      .map(|p| p.name.as_str())
  }

  /// The frozen peers still on `/1`.
  pub fn active(&self) -> impl Iterator<Item = &LegacyPeer> {
    self
      .peers
      .iter()
      .filter(|p| !self.disabled && p.upgraded.is_none() && !p.removed)
      .filter(|p| !self.refused.contains(&p.endpoint))
  }

  /// `node` upgraded, seen at `endpoints`: whether anything changed.
  pub fn upgrade(&mut self, node: &str, endpoints: &[String]) -> bool {
    let mut changed = false;
    for e in endpoints {
      changed |= self.refused.insert(e.clone());
      for p in self.peers.iter_mut().filter(|p| &p.endpoint == e) {
        if p.upgraded.is_none() {
          p.upgraded = Some(node.to_owned());
          changed = true;
        }
      }
    }
    changed
  }

  /// Removes the frozen peers whose endpoint is not in `trusted_v1` (the
  /// v1 peers trusted now): a v1 `revoke`, or a removal from the local
  /// list, only ever shrinks the frozen list. Whether anything changed.
  pub fn shrink_to(&mut self, trusted_v1: &BTreeSet<String>) -> bool {
    let mut changed = false;
    for p in self.peers.iter_mut() {
      if !p.removed && !trusted_v1.contains(&p.endpoint) {
        p.removed = true;
        changed = true;
      }
    }
    changed
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn peer(name: &str, id: &str) -> Peer {
    Peer {
      name: name.into(),
      id: id.into(),
      addrs: vec![],
    }
  }

  #[test]
  fn the_list_only_shrinks_and_holds_across_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = Legacy::path(dir.path());
    assert_eq!(Legacy::load(&path).unwrap(), None);
    let mut l = Legacy::freeze(&[peer("a", "ea"), peer("b", "eb"), peer("c", "ec")]);
    assert_eq!(l.allows_v1("ea"), Some("a"));
    assert!(l.upgrade("nid-a", &["ea".into(), "ea2".into()]));
    assert!(!l.upgrade("nid-a", &["ea".into()]));
    assert_eq!(l.allows_v1("ea"), None);
    let trusted: BTreeSet<String> = ["ea", "eb"].iter().map(|s| s.to_string()).collect();
    assert!(l.shrink_to(&trusted));
    assert_eq!(l.allows_v1("ec"), None);
    assert_eq!(l.allows_v1("eb"), Some("b"));
    l.save(&path).unwrap();
    let back = Legacy::load(&path).unwrap().unwrap();
    assert_eq!(back, l);
    assert_eq!(back.allows_v1("ea"), None);
    assert_eq!(back.allows_v1("ea2"), None);
    assert_eq!(back.active().count(), 1);
    let mut off = back.clone();
    off.disabled = true;
    assert_eq!(off.allows_v1("eb"), None);
  }

  #[test]
  fn migrate_seed_marker_writes_and_removes_durably() {
    let dir = tempfile::tempdir().unwrap();
    let id = dir.path().join("identity");
    assert!(!migrate_seed_marked(&id));
    assert!(!set_migrate_seed_marker(&id, false).unwrap());
    assert!(!id.exists(), "clearing an absent marker creates nothing");
    assert!(set_migrate_seed_marker(&id, true).unwrap());
    assert!(migrate_seed_marked(&id));
    assert!(!set_migrate_seed_marker(&id, true).unwrap());
    assert!(migrate_seed_marked(&id));
    assert!(set_migrate_seed_marker(&id, false).unwrap());
    assert!(!migrate_seed_marked(&id));
    assert!(!set_migrate_seed_marker(&id, false).unwrap());
    // Ensure extensionless marker and `.toml` progress file never share a temp path.
    assert_ne!(
      durable_tmp(&migrate_seed_path(&id)),
      durable_tmp(&id.join("migrate-seed.toml")),
    );
  }
}
