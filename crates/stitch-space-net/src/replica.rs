//! Thin headless always-on storage replica (docs/spaces.md §6a, step 1).
//!
//! A space node with **zero personal domain**: no `node.key`, no home
//! workspace, no personal memory, no shells, and no model providers. It holds
//! only `<dir>/identity/spaces-endpoint.key`, per-space machine keys, and
//! `<dir>/spaces/<space>/` stores, serving `stitch/space/1` continuously so
//! laptops and phones that are rarely online together still sync cleanly.
//!
//! Crash safety:
//! - Keys are written atomically via temp file + `0600` + rename.
//! - `replica.postcard` is written and fsynced **last** via atomic rename as
//!   the commit marker; an interrupted join before it is ignored on reopen.
//! - `open()` NEVER generates replacement keys for an existing space: missing
//!   keys or a key whose derived `MemberId` does not match `replica.postcard`
//!   fail loudly.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use iroh::{EndpointAddr, EndpointId, PublicKey};
use serde::{Deserialize, Serialize};
use stitch_sig::SecretBundle;
use stitch_space::{Caps, LogId, MemberId, SpaceId, Store};

use crate::endpoint::{Discovery, SpacesEndpoint};
use crate::wire::{EndpointHint, SpaceInvite};
use crate::{Error, Result, SpaceEntry, SpaceManager};

#[derive(Serialize, Deserialize)]
struct ReplicaMeta {
  space: SpaceId,
  member: MemberId,
  log: LogId,
  kind: u8,
  roles: u32,
}

fn save_bundle_atomic(path: &Path, bundle: &SecretBundle) -> Result<()> {
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent).map_err(|e| Error::Io(format!("{}: {e}", parent.display())))?;
  }
  let tmp = path.with_extension("key.tmp");
  stitch_sig::create_private(&tmp, &bundle.to_seeds()).map_err(|e| Error::Io(e.to_string()))?;
  fs::rename(&tmp, path).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
  Ok(())
}

/// Strictly loads an existing 64-byte `SecretBundle` from disk without ever
/// generating a fresh replacement key on missing files.
fn load_existing_bundle(path: &Path) -> Result<SecretBundle> {
  if !path.exists() {
    return Err(Error::Io(format!(
      "{}: missing replica key file (refusing to generate a new key)",
      path.display()
    )));
  }
  let bytes = fs::read(path).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
  let arr: [u8; 64] = bytes.try_into().map_err(|_| {
    Error::Protocol(format!(
      "{}: invalid secret bundle length (expected 64 bytes)",
      path.display()
    ))
  })?;
  Ok(SecretBundle::from_seeds(&arr))
}

fn write_atomic_fsync(path: &Path, bytes: &[u8]) -> Result<()> {
  let tmp = path.with_extension("tmp");
  {
    let mut f = File::create(&tmp).map_err(|e| Error::Io(format!("{}: {e}", tmp.display())))?;
    f.write_all(bytes)
      .map_err(|e| Error::Io(format!("{}: {e}", tmp.display())))?;
    f.sync_all()
      .map_err(|e| Error::Io(format!("{}: {e}", tmp.display())))?;
  }
  fs::rename(&tmp, path).map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
  Ok(())
}

/// A running headless storage replica serving all spaces stored under `dir`.
pub struct SpaceReplica {
  dir: PathBuf,
  endpoint: SpacesEndpoint,
}

impl SpaceReplica {
  /// Open an existing replica data directory, loading every committed space
  /// from disk (ignoring uncommitted partial joins without `replica.postcard`,
  /// and failing loudly if a committed space's keys are missing or mismatched).
  pub async fn open(dir: impl Into<PathBuf>, discovery: Discovery) -> Result<Self> {
    let dir = dir.into();
    let manager = SpaceManager::new();
    let spaces_dir = dir.join("spaces");
    if spaces_dir.exists() {
      for entry in fs::read_dir(&spaces_dir)
        .map_err(|e| Error::Io(format!("{}: {e}", spaces_dir.display())))?
      {
        let entry = entry.map_err(|e| Error::Io(e.to_string()))?;
        let path = entry.path();
        if !path.is_dir() {
          continue;
        }
        let meta_path = path.join("replica.postcard");
        if !meta_path.exists() {
          // Uncommitted partial join; ignore cleanly.
          continue;
        }
        let raw =
          fs::read(&meta_path).map_err(|e| Error::Io(format!("{}: {e}", meta_path.display())))?;
        let meta: ReplicaMeta =
          postcard::from_bytes(&raw).map_err(|e| Error::Protocol(format!("replica meta: {e}")))?;
        let id_dir = dir.join("identity/spaces").join(meta.space.to_string());
        let member_key = load_existing_bundle(&id_dir.join("member.key"))?;
        let device_key = load_existing_bundle(&id_dir.join("device.key"))?;
        let derived = MemberId::derive_as(&meta.space, member_key.public(), meta.kind);
        if derived != meta.member {
          return Err(Error::Protocol(format!(
            "replica key mismatch for space {}: expected {}, key derives {}",
            meta.space, meta.member, derived
          )));
        }
        let store = Store::open(&path, Caps::default()).map_err(|e| Error::Store(e.to_string()))?;
        manager.register(SpaceEntry {
          store,
          member: meta.member,
          log: meta.log,
          device_key,
          member_key: Some(member_key),
        });
      }
    }

    let endpoint =
      SpacesEndpoint::bind(dir.join("identity/spaces-endpoint.key"), discovery, manager).await?;
    Ok(Self { dir, endpoint })
  }

  /// Join a space as a storage node (`MemberKind::Node { storage: true, .. }`)
  /// using an out-of-band `STITCHSPACE1…` invite, crash-safely persist keys
  /// and store on disk, perform an initial sync with the inviter, and serve.
  pub async fn join_space(&self, invite: &SpaceInvite, name: String) -> Result<SpaceId> {
    let kind = invite.member_kind();
    if kind.is_person() || !kind.syncs_content() {
      return Err(Error::Refused(
        "storage replica requires a Node invite with the storage role".into(),
      ));
    }
    let joined = self.endpoint.join(invite, name).await?;
    let space = joined.space;

    // 1. Persist keys atomically before store/commit marker.
    let id_dir = self.dir.join("identity/spaces").join(space.to_string());
    save_bundle_atomic(&id_dir.join("member.key"), &joined.member_key)?;
    save_bundle_atomic(&id_dir.join("device.key"), &joined.device_key)?;

    // 2. Initialize store and ingest welcome state.
    let space_dir = self.dir.join("spaces").join(space.to_string());
    let mut store =
      Store::join(&space_dir, space, Caps::default()).map_err(|e| Error::Store(e.to_string()))?;
    store
      .ingest_statements(&joined.statements)
      .map_err(|e| Error::Store(e.to_string()))?;
    store
      .set_backlog(&joined.backlog_tips)
      .map_err(|e| Error::Store(e.to_string()))?;

    // 3. Atomic fsynced commit marker last.
    let (kind_code, roles) = joined.kind.wire();
    let meta = ReplicaMeta {
      space,
      member: joined.member,
      log: joined.log,
      kind: kind_code,
      roles,
    };
    let meta_bytes = postcard::to_stdvec(&meta).expect("ReplicaMeta serializes");
    write_atomic_fsync(&space_dir.join("replica.postcard"), &meta_bytes)?;

    self.endpoint.manager().register(SpaceEntry {
      store,
      member: joined.member,
      log: joined.log,
      device_key: joined.device_key,
      member_key: Some(joined.member_key),
    });

    // Pull existing history from the inviter immediately so the replica starts warm.
    for hint in &invite.endpoints {
      if let Ok(addr) = hint.to_addr()
        && self.endpoint.sync_peer_tracked(space, addr).await.is_ok()
      {
        break;
      }
    }

    Ok(space)
  }

  /// Actively syncs `space` against all known peer `SpaceRoute` endpoints
  /// currently active in the space's roster (skipping itself and non-storage
  /// machines). Returns the number of peers synced cleanly.
  pub async fn sync_known_peers(&self, space: SpaceId) -> Result<usize> {
    let local_ep = self.id();
    let targets: Vec<EndpointId> = {
      let entry = self.endpoint.manager().space_entry(&space)?;
      let g = entry.lock().expect("lock");
      let roster = &g.store.view().roster;
      let mut eps = BTreeSet::new();
      for ((member, _log), log_info) in &roster.logs {
        let Some(m) = roster.members.get(member) else {
          continue;
        };
        if !m.active || m.conflict || !m.kind.syncs_content() {
          continue;
        }
        if let Some(ref route) = log_info.route
          && let Ok(ep) = PublicKey::from_bytes(&route.endpoint)
          && ep != local_ep
        {
          eps.insert(ep);
        }
      }
      eps.into_iter().collect()
    };

    let mut synced = 0usize;
    for ep in targets {
      let addr = EndpointAddr::new(ep);
      if self.endpoint.sync_peer_tracked(space, addr).await.is_ok() {
        synced += 1;
      }
    }
    Ok(synced)
  }

  /// Spawns a lightweight background loop that periodically calls
  /// `sync_known_peers` for all registered spaces (cancel by aborting handle).
  pub fn spawn_sync_loop(self: &Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
    let this = Arc::clone(self);
    tokio::spawn(async move {
      let mut ticker = tokio::time::interval(interval);
      ticker.tick().await;
      loop {
        ticker.tick().await;
        let spaces: Vec<SpaceId> = {
          let map = this.endpoint.manager().spaces.lock().expect("lock");
          map.keys().copied().collect()
        };
        for space in spaces {
          let _ = this.sync_known_peers(space).await;
        }
      }
    })
  }

  pub fn dir(&self) -> &Path {
    &self.dir
  }

  pub fn id(&self) -> EndpointId {
    self.endpoint.id()
  }

  pub fn addr(&self) -> EndpointAddr {
    self.endpoint.addr()
  }

  pub fn endpoint_hint(&self) -> EndpointHint {
    self.endpoint.endpoint_hint()
  }

  pub fn manager(&self) -> &Arc<SpaceManager> {
    self.endpoint.manager()
  }

  pub async fn shutdown(self) {
    self.endpoint.shutdown().await;
  }
}
