//! Networking layer for Stitch spaces: dedicated spaces endpoint,
//! `stitch/space-join/1`, and `stitch/space/1`
//! (docs/spaces/identity-protocol-memory.md §1–§3).
//!
//! Structurally isolated from the personal node: this crate depends only on
//! `stitch-space`, `stitch-sig`, and `iroh` (`tests/graph.rs` fails if
//! `stitch-store`, `stitch-records`, `stitch-net`, or `stitch-node` ever
//! becomes reachable).

pub mod auth;
pub mod endpoint;
pub mod join;
pub mod pq;
pub mod sync;
pub mod wire;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use iroh::endpoint::Connection;
use stitch_sig::SecretBundle;
use stitch_space::{LogId, MemberId, SpaceId, Store};

use crate::auth::{FailureTracker, PeerAuth, authorized_device};
use crate::join::InviteRegistry;

pub use auth::PeerAuth as AuthenticatedPeer;
pub use endpoint::{Discovery, SpacesEndpoint};
pub use join::{
  DEFAULT_INVITE_TTL, JoinApprover, JoinCandidate, JoinDecision, JoinedSpace, create_invite,
};
pub use sync::{
  DEFAULT_NEW_BYTES_PER_DAY, SyncReport, default_allowance, sweep_tips_from_peer, sync_with_peer,
};
pub use wire::{EndpointHint, SPACE_ALPN_1, SPACE_JOIN_ALPN_1, SpaceInvite};

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("refused: {0}")]
  Refused(String),
  #[error("protocol: {0}")]
  Protocol(String),
  #[error("network: {0}")]
  Net(String),
  #[error("store: {0}")]
  Store(String),
  #[error("io: {0}")]
  Io(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// One space registered on this node's `SpaceManager`.
pub struct SpaceEntry {
  pub store: Store,
  pub member: MemberId,
  pub log: LogId,
  /// Space-local device bundle (`<data>/identity/spaces/<space>/device.key`).
  pub device_key: SecretBundle,
  /// Space-local member root bundle (`<data>/identity/spaces/<space>/member.key`),
  /// device-only and present only on devices holding the member key.
  pub member_key: Option<SecretBundle>,
}

type ConnKey = (SpaceId, MemberId, LogId);

/// Manages all spaces served on this node's dedicated `SpacesEndpoint`, holding
/// zero handles to the personal node's store, blobs, providers, or RPCs.
#[derive(Default)]
pub struct SpaceManager {
  spaces: Mutex<HashMap<SpaceId, Arc<Mutex<SpaceEntry>>>>,
  active_conns: Mutex<HashMap<ConnKey, Vec<Connection>>>,
  pub invites: InviteRegistry,
  pub failures: FailureTracker,
}

impl SpaceManager {
  pub fn new() -> Arc<Self> {
    Arc::new(Self::default())
  }

  pub fn register(&self, entry: SpaceEntry) -> Arc<Mutex<SpaceEntry>> {
    let id = entry.store.space();
    let arc = Arc::new(Mutex::new(entry));
    self.spaces.lock().expect("lock").insert(id, arc.clone());
    arc
  }

  pub fn unregister(&self, space: &SpaceId) {
    self.spaces.lock().expect("lock").remove(space);
    let mut conns = self.active_conns.lock().expect("lock");
    let keys: Vec<ConnKey> = conns
      .keys()
      .filter(|(s, _, _)| s == space)
      .copied()
      .collect();
    for k in keys {
      if let Some(list) = conns.remove(&k) {
        for c in list {
          c.close(4u32.into(), b"space left");
        }
      }
    }
  }

  pub fn space_entry(&self, space: &SpaceId) -> Result<Arc<Mutex<SpaceEntry>>> {
    self
      .spaces
      .lock()
      .expect("lock")
      .get(space)
      .cloned()
      .ok_or_else(|| Error::Refused("unknown space".into()))
  }

  pub(crate) fn register_connection(&self, peer: &PeerAuth, conn: Connection) {
    let mut conns = self.active_conns.lock().expect("lock");
    conns
      .entry((peer.space, peer.member, peer.log))
      .or_default()
      .push(conn);
  }

  pub(crate) fn unregister_connection(&self, peer: &PeerAuth, conn: &Connection) {
    let mut conns = self.active_conns.lock().expect("lock");
    let key = (peer.space, peer.member, peer.log);
    if let Some(list) = conns.get_mut(&key) {
      list.retain(|c| c.stable_id() != conn.stable_id());
      if list.is_empty() {
        conns.remove(&key);
      }
    }
  }

  /// Immediately closes all active `stitch/space/1` connections for any
  /// member or delegated log that is no longer authorized under `space`'s
  /// evaluated roster.
  pub fn enforce_cutoffs(&self, space: &SpaceId) {
    let Ok(entry) = self.space_entry(space) else {
      return;
    };
    let roster = entry.lock().expect("lock").store.view().roster.clone();
    let mut to_close = Vec::new();
    {
      let mut conns = self.active_conns.lock().expect("lock");
      let keys: Vec<ConnKey> = conns
        .keys()
        .filter(|(s, _, _)| s == space)
        .copied()
        .collect();
      for key in keys {
        let (_, member, log) = key;
        let still_ok = roster.logs.get(&(member, log)).is_some_and(|l| {
          l.devices
            .iter()
            .any(|b| authorized_device(&roster, &member, &log, &b.key_id()).is_some())
        });
        if !still_ok && let Some(list) = conns.remove(&key) {
          to_close.extend(list);
        }
      }
    }
    for conn in to_close {
      conn.close(5u32.into(), b"revoked");
    }
  }

  pub fn close_all_connections(&self) {
    let mut conns = self.active_conns.lock().expect("lock");
    for (_, list) in conns.drain() {
      for c in list {
        c.close(0u32.into(), b"endpoint shutdown");
      }
    }
  }
}
