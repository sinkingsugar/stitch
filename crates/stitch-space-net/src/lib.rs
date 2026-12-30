//! Networking layer for Stitch spaces: dedicated spaces endpoint,
//! `stitch/space-join/1`, `stitch/space/1`, and headless storage replica
//! (docs/spaces/identity-protocol-memory.md §1–§3; docs/spaces.md §6a).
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
use std::time::Duration;

use iroh::EndpointId;
use iroh::endpoint::Connection;
use stitch_sig::SecretBundle;
use stitch_space::{Allowance, LogId, MemberId, SpaceId, Store};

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

/// The code a connection is closed with when its member is out of the
/// space.
pub(crate) const REVOKED: u32 = 5;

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
type TrackedConn = (PeerAuth, Connection, bool);

/// Manages all spaces served on this node's dedicated `SpacesEndpoint`, holding
/// zero handles to the personal node's store, blobs, providers, or RPCs.
#[derive(Default)]
pub struct SpaceManager {
  spaces: Mutex<HashMap<SpaceId, Arc<Mutex<SpaceEntry>>>>,
  active_conns: Mutex<HashMap<ConnKey, Vec<TrackedConn>>>,
  allowances: Mutex<HashMap<SpaceId, DailyAllowance>>,
  pub invites: InviteRegistry,
  pub auth_guard: AuthGuard,
}

impl SpaceManager {
  pub fn new() -> Arc<Self> {
    Arc::new(Self::default())
  }

  /// Snapshot of this node's remaining per-member daily new-payload allowance
  /// for `space` (accrued up to 60 days while away, less bytes already spent).
  pub fn allowance_snapshot(&self, space: &SpaceId) -> Allowance {
    let mut map = self.allowances.lock().expect("lock");
    map.entry(*space).or_default().snapshot()
  }

  /// Deducts `bytes` from `member`'s daily new-payload allowance in `space`
  /// after a non-backlog payload is ingested.
  pub fn spend_allowance(&self, space: &SpaceId, member: MemberId, bytes: u64) {
    let mut map = self.allowances.lock().expect("lock");
    map.entry(*space).or_default().spend(member, bytes);
  }

  pub fn set_daily_bytes(&self, space: SpaceId, daily_bytes: u64) {
    self
      .allowances
      .lock()
      .expect("lock")
      .insert(space, DailyAllowance::new(daily_bytes));
  }

  /// Rewind the internal allowance clock for `member` (for accrual tests).
  pub fn rewind_allowance_for_test(&self, space: &SpaceId, member: MemberId, delta: Duration) {
    let mut map = self.allowances.lock().expect("lock");
    map
      .entry(*space)
      .or_default()
      .rewind_for_test(member, delta);
  }

  pub fn register(&self, entry: SpaceEntry) -> Arc<Mutex<SpaceEntry>> {
    let id = entry.store.space();
    let arc = Arc::new(Mutex::new(entry));
    self.spaces.lock().expect("lock").insert(id, arc.clone());
    arc
  }

  pub fn unregister(&self, space: &SpaceId) {
    self.spaces.lock().expect("lock").remove(space);
    self.allowances.lock().expect("lock").remove(space);
    let mut conns = self.active_conns.lock().expect("lock");
    let keys: Vec<ConnKey> = conns
      .keys()
      .filter(|(s, _, _)| s == space)
      .copied()
      .collect();
    for k in keys {
      if let Some(list) = conns.remove(&k) {
        for (_, c, _) in list {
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

  /// Registers a live authenticated connection, pruning any closed handles so
  /// dead outbound or inbound connections never accumulate.
  pub(crate) fn register_connection(&self, peer: &PeerAuth, conn: Connection, outbound: bool) {
    let mut conns = self.active_conns.lock().expect("lock");
    let key = (peer.space, peer.member, peer.log);
    let list = conns.entry(key).or_default();
    list.retain(|(_, c, _)| c.close_reason().is_none() && c.stable_id() != conn.stable_id());
    list.push((peer.clone(), conn, outbound));
  }

  pub(crate) fn unregister_connection(&self, peer: &PeerAuth, conn: &Connection) {
    let mut conns = self.active_conns.lock().expect("lock");
    let key = (peer.space, peer.member, peer.log);
    if let Some(list) = conns.get_mut(&key) {
      list.retain(|(_, c, _)| c.close_reason().is_none() && c.stable_id() != conn.stable_id());
      if list.is_empty() {
        conns.remove(&key);
      }
    }
  }

  /// Returns an existing live, authenticated **outbound** connection to
  /// `endpoint` for `space` if one is still open (never racing with a remote
  /// dialer closing its own inbound one-shot connection).
  pub(crate) fn reuse_connection(
    &self,
    space: &SpaceId,
    endpoint: EndpointId,
  ) -> Option<(Connection, PeerAuth)> {
    let mut conns = self.active_conns.lock().expect("lock");
    let mut found = None;
    conns.retain(|(s, _, _), list| {
      list.retain(|(_, c, _)| c.close_reason().is_none());
      if found.is_none()
        && s == space
        && let Some((auth, conn, _)) = list
          .iter()
          .find(|(a, _, outbound)| *outbound && a.endpoint == endpoint)
      {
        found = Some((conn.clone(), auth.clone()));
      }
      !list.is_empty()
    });
    found
  }

  /// Number of currently live registered connections for `space` (prunes
  /// closed handles first).
  pub fn active_connection_count(&self, space: &SpaceId) -> usize {
    let mut conns = self.active_conns.lock().expect("lock");
    let mut count = 0usize;
    conns.retain(|(s, _, _), list| {
      list.retain(|(_, c, _)| c.close_reason().is_none());
      if s == space {
        count += list.len();
      }
      !list.is_empty()
    });
    count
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
          to_close.extend(list.into_iter().map(|(_, c, _)| c));
        }
      }
    }
    for conn in to_close {
      conn.close(REVOKED.into(), b"revoked");
    }
  }

  pub fn close_all_connections(&self) {
    let mut conns = self.active_conns.lock().expect("lock");
    for (_, list) in conns.drain() {
      for (_, c, _) in list {
        c.close(0u32.into(), b"endpoint shutdown");
      }
    }
  }
}
