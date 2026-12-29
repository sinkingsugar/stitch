//! Thin headless always-on storage replica (docs/spaces.md §6a, step 1).
//!
//! A space node with **zero personal domain**: no `node.key`, no home
//! workspace, no personal memory, no shells, and no model providers. It holds
//! only `<dir>/identity/spaces-endpoint.key`, per-space machine keys, and
//! `<dir>/spaces/<space>/` stores, serving `stitch/space/1` continuously so
//! laptops and phones that are rarely online together still sync cleanly.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iroh::{EndpointAddr, EndpointId};
use serde::{Deserialize, Serialize};
use stitch_sig::SecretBundle;
use stitch_space::{Caps, LogId, MemberId, SpaceId, Store};

use crate::endpoint::{Discovery, SpacesEndpoint};
use crate::sync::default_allowance;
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

/// A running headless storage replica serving all spaces stored under `dir`.
pub struct SpaceReplica {
  dir: PathBuf,
  endpoint: SpacesEndpoint,
}

impl SpaceReplica {
  /// Open an existing replica data directory, loading every joined space from
  /// disk and binding its `spaces-endpoint.key` on `stitch/space/1`.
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
          continue;
        }
        let raw =
          fs::read(&meta_path).map_err(|e| Error::Io(format!("{}: {e}", meta_path.display())))?;
        let meta: ReplicaMeta =
          postcard::from_bytes(&raw).map_err(|e| Error::Protocol(format!("replica meta: {e}")))?;
        let id_dir = dir.join("identity/spaces").join(meta.space.to_string());
        let member_key = SecretBundle::load_or_create(&id_dir.join("member.key"))
          .map_err(|e| Error::Io(e.to_string()))?;
        let device_key = SecretBundle::load_or_create(&id_dir.join("device.key"))
          .map_err(|e| Error::Io(e.to_string()))?;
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
  /// using an out-of-band `STITCHSPACE1…` invite, persist keys and store on
  /// disk, perform an initial sync with the inviter, and start serving.
  pub async fn join_space(&self, invite: &SpaceInvite, name: String) -> Result<SpaceId> {
    let kind = invite.member_kind();
    if kind.is_person() || !kind.syncs_content() {
      return Err(Error::Refused(
        "storage replica requires a Node invite with the storage role".into(),
      ));
    }
    let joined = self.endpoint.join(invite, name).await?;
    let space = joined.space;

    let id_dir = self.dir.join("identity/spaces").join(space.to_string());
    fs::create_dir_all(&id_dir).map_err(|e| Error::Io(e.to_string()))?;
    joined
      .member_key
      .save(&id_dir.join("member.key"))
      .map_err(|e| Error::Io(e.to_string()))?;
    joined
      .device_key
      .save(&id_dir.join("device.key"))
      .map_err(|e| Error::Io(e.to_string()))?;

    let space_dir = self.dir.join("spaces").join(space.to_string());
    let mut store =
      Store::join(&space_dir, space, Caps::default()).map_err(|e| Error::Store(e.to_string()))?;
    store
      .ingest_statements(&joined.statements)
      .map_err(|e| Error::Store(e.to_string()))?;
    store
      .set_backlog(&joined.backlog_tips)
      .map_err(|e| Error::Store(e.to_string()))?;

    let (kind_code, roles) = joined.kind.wire();
    let meta = ReplicaMeta {
      space,
      member: joined.member,
      log: joined.log,
      kind: kind_code,
      roles,
    };
    let meta_bytes = postcard::to_stdvec(&meta).expect("ReplicaMeta serializes");
    fs::write(space_dir.join("replica.postcard"), &meta_bytes)
      .map_err(|e| Error::Io(e.to_string()))?;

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
        && self
          .endpoint
          .sync_peer(space, addr, &default_allowance())
          .await
          .is_ok()
      {
        break;
      }
    }

    Ok(space)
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
