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
pub mod replica;
pub mod sync;
pub mod wire;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use iroh::endpoint::Connection;
use stitch_sig::SecretBundle;
use stitch_space::{LogId, MemberId, SpaceId, Store};

use crate::auth::{AuthGuard, PeerAuth, authorized_device};
use crate::join::InviteRegistry;
use crate::sync::DailyAllowance;

pub use auth::PeerAuth as AuthenticatedPeer;
pub use endpoint::{Discovery, SpacesEndpoint};
pub use join::{
  DEFAULT_INVITE_TTL, JOIN_APPROVAL_TIME, JOIN_STEP_TIME, JoinApprover, JoinCandidate,
  JoinConfirmer, JoinDecision, JoinProofInfo, JoinedSpace, compute_sas, create_invite,
  create_invite_for_kind,
};
pub use replica::SpaceReplica;
pub use sync::{
  DEFAULT_NEW_BYTES_PER_DAY, DailyAllowance as SpaceDailyAllowance, SyncReport, default_allowance,
  sweep_tips_from_peer, sync_with_peer,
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
  allowances: Mutex<HashMap<SpaceId, DailyAllowance>>,
  pub invites: InviteRegistry,
  pub auth_guard: AuthGuard,
}

impl SpaceManager {
  pub fn new() -> Arc<Self> {
    Arc::new(Self::default())
  }

  /// Counts `bytes` of a new payload by `author` against their day here.
  pub(crate) fn spend(&self, space: &SpaceId, author: MemberId, bytes: u64) {
    let mut map = self.allowances.lock().expect("lock");
    map.entry(*space).or_default().spend(author, bytes);
  }

  /// Allowance used when this node acts as the responder and pulls from a
  /// dialing peer during bidirectional sync (Finding 1 & Finding 10).
  pub fn responder_allowance(&self, space: &SpaceId) -> stitch_space::Allowance {
    let mut map = self.allowances.lock().expect("lock");
    map.entry(*space).or_default().snapshot()
  }

  pub fn set_responder_daily_bytes(&self, space: SpaceId, daily_bytes: u64) {
    self
      .allowances
      .lock()
      .expect("lock")
      .insert(space, DailyAllowance::new(daily_bytes));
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
    let roster = entry.lock().expect("lock").store.roster().clone();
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
