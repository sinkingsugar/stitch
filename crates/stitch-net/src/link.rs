//! The protocol on the wire: connections kept per peer, summaries, sync
//! sessions, blob transfers and questions (design §2.6, proto.rs).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::stream::{FuturesUnordered, StreamExt};
use iroh::endpoint::ConnectOptions;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler, Router, RouterBuilder};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use stitch_records::{BlobHash, RepoId};
use stitch_store::sync::{Fingerprint, ItemSet, Outcome, Reconciler};
use stitch_store::{BlobStore, Error as StoreError, Inserted, ItemPath, RecordRoot, Role};
use tokio::sync::{mpsc, oneshot};

use crate::auth::{self, Authed, NODE_ALPN_2, SCREEN_ALPN_2, TRANSFER_ALPN_2};
use crate::node::{AskError, BlobPolicy, Event, NodeState, SessionReport};
use crate::pair::{PAIR_ALPN, PairHandler};
use crate::proto::{
  ALPN, Frame, LEGACY, TRANSFER_ALPN, VERSION, read_frame, read_frame_idle, unexpected, write_frame,
};
use crate::screen::{SCREEN_ALPN, ScreenProtocolHandler, ScreenProtocolHandler2};
use crate::trust::{KeyId, NodeId, Signed};
use crate::{Error, Result};

/// How long a kept connection has to bring the first answer before it is
/// taken for dead (a peer gone to sleep leaves its connection open until
/// QUIC's idle timeout): it is dropped and the peer dialed afresh, once.
const FIRST_REPLY: Duration = Duration::from_secs(15);
/// Blobs fetched at once from one peer after a session.
const BLOB_FETCHES: usize = 8;
/// A blob a peer said it does not hold is not asked of it again for this
/// long.
const UNAVAILABLE_FOR: Duration = Duration::from_secs(600);

/// Who a kept connection is with: on `/1` an endpoint, on `/2` a node ID
/// (design §2.6, Peer identity v2 §4: the pool is keyed by node ID there,
/// an endpoint being only a routing hint).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PeerKey {
  Endpoint(EndpointId),
  Node(NodeId),
}

/// Who authenticated an accepted `/2` transfer connection (`None` for `/1`).
type TransferAuth = Option<(NodeId, KeyId, Arc<Vec<Signed>>)>;
/// Bundle key and carried statements of a dialed `/2` transfer connection.
type DialedAuth = Option<(KeyId, Arc<Vec<Signed>>)>;

/// The connections kept with each peer: the one this node dialed and the
/// one it accepted (both may exist when both sides dialed at once), plus
/// dedicated bulk transfer connections isolated from sync.
#[derive(Default)]
pub(crate) struct Pool {
  peers: HashMap<PeerKey, Held>,
  /// Count of active in-flight operations on each pooled main connection
  /// (keyed by `Connection::stable_id()`). `drop_link` evicts a timed-out
  /// connection from `peers` without closing it while other operations
  /// (such as long-running `Ask` / `TransferReceive`) are still in flight.
  in_flight: HashMap<usize, usize>,
  /// Dedicated bulk transfer connections dialed per peer (`stitch/transfer/1`
  /// or `stitch/transfer/2`), isolated from record sync and control questions.
  transfer_peers: HashMap<PeerKey, (Connection, DialedAuth)>,
  /// Dedicated bulk transfer connections accepted from peers, tracked so
  /// `recheck_trust` can close revoked peers' transfer connections.
  transfer_accepted: Vec<(Connection, TransferAuth)>,
  /// Blobs being fetched in the background, so two sessions do not fetch
  /// the same one.
  fetching: HashSet<[u8; 32]>,
  /// Per-hash locks for resumable transfer fetches, serializing writes to
  /// `transfers/tmp/partial-<hash>` across concurrent transfers.
  transfer_locks: HashMap<[u8; 32], Arc<tokio::sync::Mutex<()>>>,
  /// Blobs a peer did not hold, and when it said so.
  unavailable: HashMap<(EndpointId, [u8; 32]), Instant>,
}

impl Pool {
  /// Takes out the `/1` connections of nodes not in `trusted` (endpoint
  /// IDs), including dedicated transfer connections.
  pub(crate) fn untrusted(&mut self, trusted: &HashSet<String>) -> Vec<Connection> {
    let gone: Vec<PeerKey> = self
      .peers
      .keys()
      .filter(|k| matches!(k, PeerKey::Endpoint(id) if !trusted.contains(&id.to_string())))
      .copied()
      .collect();
    let mut out = self.take(gone);
    let gone_t: Vec<PeerKey> = self
      .transfer_peers
      .keys()
      .filter(|k| matches!(k, PeerKey::Endpoint(id) if !trusted.contains(&id.to_string())))
      .copied()
      .collect();
    for k in gone_t {
      if let Some((c, _)) = self.transfer_peers.remove(&k) {
        out.push(c);
      }
    }
    self.transfer_accepted.retain(|(c, who)| {
      if !alive(c) {
        return false;
      }
      if who.is_none() && !trusted.contains(&c.remote_id().to_string()) {
        out.push(c.clone());
        return false;
      }
      true
    });
    out
  }

  /// The `/2` connections kept: their node, the bundle it authenticated
  /// with, what it carried.
  pub(crate) fn authenticated(&self) -> Vec<(PeerKey, NodeId, KeyId, Arc<Vec<Signed>>)> {
    self
      .peers
      .iter()
      .filter_map(|(k, h)| match (k, &h.auth) {
        (PeerKey::Node(n), Some((key, carried))) => Some((*k, *n, *key, carried.clone())),
        (PeerKey::Node(n), None) => Some((*k, *n, KeyId([0; 32]), Arc::default())),
        _ => None,
      })
      .collect()
  }

  /// The `/2` transfer connections kept (dialed and accepted): their
  /// `stable_id`, node, bundle key, and carried statements.
  pub(crate) fn authenticated_transfers(&self) -> Vec<(usize, NodeId, KeyId, Arc<Vec<Signed>>)> {
    let mut out = Vec::new();
    for (k, (conn, auth)) in &self.transfer_peers {
      if let PeerKey::Node(n) = k {
        let (key, carried) = auth
          .as_ref()
          .map(|(key, c)| (*key, c.clone()))
          .unwrap_or_else(|| (KeyId([0; 32]), Arc::default()));
        out.push((conn.stable_id(), *n, key, carried));
      }
    }
    for (conn, who) in &self.transfer_accepted {
      if let Some((n, key, carried)) = who {
        out.push((conn.stable_id(), *n, *key, carried.clone()));
      }
    }
    out
  }

  pub(crate) fn take_transfers_by_id(&mut self, ids: &[usize]) -> Vec<Connection> {
    if ids.is_empty() {
      return Vec::new();
    }
    let id_set: HashSet<usize> = ids.iter().copied().collect();
    let mut out = Vec::new();
    let gone_keys: Vec<PeerKey> = self
      .transfer_peers
      .iter()
      .filter(|(_, (c, _))| id_set.contains(&c.stable_id()))
      .map(|(k, _)| *k)
      .collect();
    for k in gone_keys {
      if let Some((c, _)) = self.transfer_peers.remove(&k) {
        out.push(c);
      }
    }
    self.transfer_accepted.retain(|(c, _)| {
      if id_set.contains(&c.stable_id()) {
        out.push(c.clone());
        false
      } else {
        alive(c)
      }
    });
    out
  }

  /// Whether a live connection is kept with `key`.
  #[cfg(test)]
  pub(crate) fn has(&self, key: &PeerKey) -> bool {
    self.peers.get(key).is_some_and(|h| {
      h.dialed.as_ref().is_some_and(|(c, _)| alive(c))
        || h.accepted.as_ref().is_some_and(|(c, _)| alive(c))
    })
  }

  pub(crate) fn take(&mut self, gone: Vec<PeerKey>) -> Vec<Connection> {
    let mut out = Vec::new();
    for k in gone {
      if let Some(h) = self.peers.remove(&k) {
        out.extend(h.dialed.map(|(c, _)| c));
        out.extend(h.accepted.map(|(c, _)| c));
      }
    }
    out
  }
}

/// RAII guard marking an active operation on a main pooled connection so
/// `drop_link` will evict a timed-out connection from the pool without
/// closing it under other active streams.
struct InFlightGuard {
  state: Arc<NodeState>,
  stable_id: usize,
}

impl InFlightGuard {
  fn new(state: &Arc<NodeState>, conn: &Connection) -> Self {
    let stable_id = conn.stable_id();
    let mut pool = state.pool.lock().expect("pool lock");
    *pool.in_flight.entry(stable_id).or_insert(0) += 1;
    Self {
      state: state.clone(),
      stable_id,
    }
  }
}

impl Drop for InFlightGuard {
  fn drop(&mut self) {
    let mut pool = self.state.pool.lock().expect("pool lock");
    if let Some(n) = pool.in_flight.get_mut(&self.stable_id) {
      if *n <= 1 {
        pool.in_flight.remove(&self.stable_id);
      } else {
        *n -= 1;
      }
    }
  }
}

/// Outcome of fetching one transfer blob directly into a partial file on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobFetchOutcome {
  /// False if the remote peer reported it does not hold the blob.
  pub found: bool,
  /// Byte offset the partial file already had before this attempt.
  pub resumed_from: u64,
  /// New bytes received over the network during this attempt.
  pub bytes_received: u64,
  /// Total blob size reported by the peer.
  pub total_bytes: u64,
}

#[derive(Default)]
struct Held {
  /// Dialed here, with the version the peer was found to speak on it.
  dialed: Option<(Connection, Option<u32>)>,
  /// Accepted here; usable for streams of this node's only once the peer
  /// showed it speaks version 3 on it (a node of version 2 serves only
  /// connections it accepted).
  accepted: Option<(Connection, bool)>,
  /// On `/2`: the bundle the peer authenticated with, and what it carried.
  auth: Option<(KeyId, Arc<Vec<Signed>>)>,
}

fn alive(c: &Connection) -> bool {
  c.close_reason().is_none()
}

/// A connection to use, and whether it was just dialed.
struct Link {
  /// Who it is with, as the pool keeps it.
  key: PeerKey,
  conn: Connection,
  fresh: bool,
  /// What the peer speaks on it, when known.
  version: Option<u32>,
}

/// What the peer holds of each repository a summary named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepoState {
  /// The same files on both sides.
  Same,
  Differs,
  /// The peer does not hold it (a folder it has not joined).
  NotHeld,
}

/// How `Net::sync_peer` goes about it.
#[derive(Clone, Copy, Debug)]
pub struct PeerSync {
  /// Seal the turns open here (and ask the peer to) first: a sync someone
  /// asked for, or the interval's; a push of what changed does not.
  pub seal: bool,
  /// How long the peer has to be reached.
  pub connect: Duration,
  /// Repositories synced at once.
  pub parallel: usize,
}

/// What `Net::sync_peer` did.
#[derive(Debug, Default)]
pub struct PeerReport {
  /// The protocol version spoken.
  pub version: u32,
  /// Repositories found the same by the summary (nothing exchanged).
  pub same: Vec<RepoId>,
  pub not_held: Vec<RepoId>,
  /// Each repository synced, with its session.
  pub synced: Vec<(RepoId, Result<SessionReport>)>,
  pub elapsed: Duration,
}

pub struct Net {
  router: Router,
  state: Arc<NodeState>,
}

impl Net {
  /// Serves the protocol on `endpoint` to the peers in `state`.
  pub fn spawn(endpoint: Endpoint, state: Arc<NodeState>) -> Net {
    let id = endpoint.id();
    let v1 = |b: RouterBuilder| {
      b.accept(
        ALPN,
        Handler {
          state: state.clone(),
        },
      )
      .accept(
        TRANSFER_ALPN,
        TransferHandler {
          state: state.clone(),
        },
      )
      .accept(
        PAIR_ALPN,
        PairHandler {
          state: state.clone(),
          id,
        },
      )
      .accept(
        SCREEN_ALPN,
        ScreenProtocolHandler {
          state: state.clone(),
        },
      )
      .accept(
        crate::svc::SVC_ALPN,
        crate::svc::SvcProtocolHandler {
          state: state.clone(),
        },
      )
    };
    let v2 = |b: RouterBuilder| {
      b.accept(
        NODE_ALPN_2,
        Handler2 {
          state: state.clone(),
          id,
        },
      )
      .accept(
        TRANSFER_ALPN_2,
        TransferHandler2 {
          state: state.clone(),
          id,
        },
      )
      .accept(
        SCREEN_ALPN_2,
        ScreenProtocolHandler2 {
          state: state.clone(),
          id,
        },
      )
      .accept(
        crate::svc::SVC_ALPN_2,
        crate::svc::SvcProtocolHandler2 {
          state: state.clone(),
          id,
        },
      )
    };
    // Peer identity v2 beside v1 (design §2.6). A pinned node whose
    // legacy list is empty or disabled registers no v1 ALPN at all (`/1`
    // and `screen/1`; `pair/1` stays, to refuse with a reason); one
    // without a pin refuses `/2` ("no fleet pinned").
    let builder = Router::builder(endpoint);
    let legacy_left = state.legacy().is_none_or(|l| l.active().next().is_some());
    let pair2 = |b: RouterBuilder| {
      b.accept(
        crate::pair2::PAIR_ALPN_2,
        crate::pair2::Pair2Handler {
          state: state.clone(),
          id,
        },
      )
    };
    let pair1 = |b: RouterBuilder| {
      b.accept(
        PAIR_ALPN,
        PairHandler {
          state: state.clone(),
          id,
        },
      )
    };
    // `stitch/migrate/2` beside them on every build that serves `/2`: only
    // a node made its fleet's migration seed answers it (design §2.6,
    // *Zero-touch migration*), which it may become while it runs.
    let migrate = |b: RouterBuilder| {
      b.accept(
        crate::migrate::MIGRATE_ALPN,
        crate::migrate::MigrateHandler {
          state: state.clone(),
          id,
        },
      )
    };
    let router = match (state.serves_v2, state.v2().is_some(), legacy_left) {
      (false, _, _) => v1(builder),
      (true, true, false) => migrate(pair1(pair2(v2(builder)))),
      (true, true, true) => migrate(v1(pair2(v2(builder)))),
      (true, false, _) => migrate(pair2(v2(v1(builder)))),
    };
    Net {
      router: router.spawn(),
      state,
    }
  }

  pub fn endpoint(&self) -> &Endpoint {
    self.router.endpoint()
  }

  pub fn state(&self) -> &Arc<NodeState> {
    &self.state
  }

  /// Drops every kept connection (the network changed: a phone back from
  /// suspension); the next operation dials afresh.
  pub fn forget_connections(&self) {
    let (held, transfers, transfer_accepted): (Vec<Held>, Vec<Connection>, Vec<Connection>) = {
      let mut pool = self.state.pool.lock().expect("pool lock");
      let held = pool.peers.drain().map(|(_, h)| h).collect();
      let transfers = pool.transfer_peers.drain().map(|(_, (c, _))| c).collect();
      let transfer_accepted = pool.transfer_accepted.drain(..).map(|(c, _)| c).collect();
      (held, transfers, transfer_accepted)
    };
    for h in held {
      if let Some((c, _)) = h.dialed {
        c.close(0u32.into(), b"network changed");
      }
      if let Some((c, _)) = h.accepted {
        c.close(0u32.into(), b"network changed");
      }
    }
    for c in transfers {
      c.close(0u32.into(), b"network changed");
    }
    for c in transfer_accepted {
      c.close(0u32.into(), b"network changed");
    }
  }

  /// Who `peer` is, for the pool: a node of this fleet when this node
  /// pinned one and the endpoint routes to a node with access (it is then
  /// dialed on `/2`), else the endpoint (`/1`, as before).
  pub(crate) async fn peer_key(&self, peer: &EndpointId) -> PeerKey {
    if self.state.v2().is_none() {
      return PeerKey::Endpoint(*peer);
    }
    let (st, id) = (self.state.clone(), *peer);
    match tokio::task::spawn_blocking(move || st.node_for_endpoint(&id)).await {
      Ok(Some(node)) => PeerKey::Node(node),
      _ => PeerKey::Endpoint(*peer),
    }
  }

  /// Dials `peer` on `alpn` (or, when it does not serve it, one of
  /// `also`: `Connection::alpn` says which) within `connect`. Never 0-RTT.
  async fn dial(
    &self,
    peer: &EndpointAddr,
    alpn: &[u8],
    also: &[&[u8]],
    connect: Option<Duration>,
  ) -> std::result::Result<Connection, AskError> {
    let (ep, addr) = (self.endpoint().clone(), peer.clone());
    let opts =
      ConnectOptions::new().with_additional_alpns(also.iter().map(|a| a.to_vec()).collect());
    let dial = async move {
      ep.connect_with_opts(addr, alpn, opts)
        .await
        .map_err(Error::net)?
        .await
        .map_err(Error::net)
    };
    match connect {
      None => dial
        .await
        .map_err(|e| AskError::Unreachable(Error::net(e).to_string())),
      Some(limit) => match tokio::time::timeout(limit, dial).await {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(e)) => Err(AskError::Unreachable(Error::net(e).to_string())),
        Err(_) => Err(AskError::Unreachable(format!(
          "not reached within {}s",
          limit.as_secs()
        ))),
      },
    }
  }

  /// Dials `node` at `peer` on a `/2` ALPN (`alpn`) alone, and
  /// authenticates it. A node of the roster is upgraded (Peer identity v2
  /// §7, step 5): it is never offered `/1`, and nothing the peer says (a
  /// close reason, an ALPN it picks) makes this node fall back to `/1`; a
  /// failure is an error.
  pub(crate) async fn dial_v2(
    &self,
    peer: &EndpointAddr,
    node: NodeId,
    alpn: &[u8],
    connect: Option<Duration>,
  ) -> std::result::Result<(Connection, Authed), AskError> {
    let conn = self.dial(peer, alpn, &[], connect).await?;
    if conn.alpn() != alpn {
      conn.close(1u32.into(), b"wrong protocol");
      return Err(AskError::Unreachable(format!("{node} did not speak /2")));
    }
    // Type-erased: the authentication's future is deep, and every caller
    // of `link` would carry its type.
    let auth: Pin<Box<dyn Future<Output = Result<Authed>> + Send + '_>> = Box::pin(auth::initiate(
      &self.state,
      &conn,
      alpn,
      self.endpoint().id(),
      node,
    ));
    match auth.await {
      Ok(a) => Ok((conn, a)),
      Err(e) => Err(AskError::Unreachable(format!(
        "authentication of {node}: {}",
        refusal(&conn, e)
      ))),
    }
  }

  /// Whether this node may speak `/1` with `peer`: always unpinned; pinned,
  /// only with a peer of the frozen legacy list not upgraded.
  pub(crate) async fn v1_allowed(&self, peer: &EndpointId) -> bool {
    if self.state.v2().is_none() {
      return true;
    }
    let (st, id) = (self.state.clone(), *peer);
    tokio::task::spawn_blocking(move || st.allows(&id).is_some())
      .await
      .unwrap_or(false)
  }

  /// The connection kept with `peer`, else one dialed within `connect`.
  /// Type-erased: every operation awaits it, and its future (the `/2`
  /// authentication within) is deep.
  #[allow(clippy::type_complexity)]
  fn link<'a>(
    &'a self,
    peer: &'a EndpointAddr,
    connect: Option<Duration>,
  ) -> Pin<Box<dyn Future<Output = std::result::Result<Link, AskError>> + Send + 'a>> {
    Box::pin(self.link_inner(peer, connect))
  }

  async fn link_inner(
    &self,
    peer: &EndpointAddr,
    connect: Option<Duration>,
  ) -> std::result::Result<Link, AskError> {
    let key = self.peer_key(&peer.id).await;
    if let Some(link) = self.held(&key) {
      // The pool lock is released: sample the path afresh.
      self.state.note_path(&peer.id, &link.conn);
      return Ok(link);
    }
    if let PeerKey::Node(node) = key {
      let (conn, authed) = self.dial_v2(peer, node, NODE_ALPN_2, connect).await?;
      // Pooled only now that it authenticated, by node ID.
      self.state.note_reached(&peer.id, &conn);
      let (conn, duplicate) = {
        let mut pool = self.state.pool.lock().expect("pool lock");
        let held = pool.peers.entry(key).or_default();
        if let Some((existing, _)) = &held.dialed
          && alive(existing)
        {
          (existing.clone(), Some(conn))
        } else {
          held.dialed = Some((conn.clone(), Some(VERSION)));
          held.auth = Some((authed.key, authed.statements.clone()));
          (conn, None)
        }
      };
      if let Some(dup) = duplicate {
        dup.close(0u32.into(), b"duplicate");
        return Ok(Link {
          key,
          conn,
          fresh: false,
          version: Some(VERSION),
        });
      }
      let (state, served) = (self.state.clone(), conn.clone());
      tokio::spawn(async move { serve_conn(state, served, authed.name).await });
      return Ok(Link {
        key,
        conn,
        fresh: true,
        version: Some(VERSION),
      });
    }
    self.link_v1(peer, connect).await
  }

  /// `link` on `/1`: the connection kept, else one dialed; on a pinned
  /// node only to a peer of the frozen legacy list not upgraded.
  async fn link_v1(
    &self,
    peer: &EndpointAddr,
    connect: Option<Duration>,
  ) -> std::result::Result<Link, AskError> {
    if !self.v1_allowed(&peer.id).await {
      return Err(AskError::Unreachable(format!(
        "{}: not a legacy peer of this pinned node (upgraded, removed, or never on its frozen list): stitch/node/1 refused",
        peer.id.fmt_short()
      )));
    }
    let key = PeerKey::Endpoint(peer.id);
    if let Some(link) = self.held(&key) {
      self.state.note_path(&peer.id, &link.conn);
      return Ok(link);
    }
    let conn = self.dial(peer, ALPN, &[], connect).await?;
    self.state.note_reached(&peer.id, &conn);
    let (conn, existing_version, duplicate) = {
      let mut pool = self.state.pool.lock().expect("pool lock");
      let held = pool.peers.entry(key).or_default();
      if let Some((existing, v)) = &held.dialed
        && alive(existing)
      {
        (existing.clone(), *v, Some(conn))
      } else {
        held.dialed = Some((conn.clone(), None));
        (conn, None, None)
      }
    };
    if let Some(dup) = duplicate {
      dup.close(0u32.into(), b"duplicate");
      return Ok(Link {
        key,
        conn,
        fresh: false,
        version: existing_version,
      });
    }
    // The peer may open streams on it too (not to a node of version 2).
    let state = self.state.clone();
    let serve = state.speaks > LEGACY;
    let served = conn.clone();
    tokio::spawn(async move {
      let remote = served.remote_id();
      let st = state.clone();
      let name = tokio::task::spawn_blocking(move || st.allows(&remote))
        .await
        .ok()
        .flatten();
      if let Some(name) = name
        && serve
      {
        serve_conn(state, served, name).await;
      }
    });
    Ok(Link {
      key,
      conn,
      fresh: true,
      version: None,
    })
  }

  fn held(&self, key: &PeerKey) -> Option<Link> {
    let mut pool = self.state.pool.lock().expect("pool lock");
    let held = pool.peers.get_mut(key)?;
    if let Some((c, v)) = &held.dialed {
      if alive(c) {
        return Some(Link {
          key: *key,
          conn: c.clone(),
          fresh: false,
          version: *v,
        });
      }
      held.dialed = None;
    }
    if let Some((c, v3)) = &held.accepted {
      if alive(c) && *v3 {
        return Some(Link {
          key: *key,
          conn: c.clone(),
          fresh: false,
          version: Some(VERSION),
        });
      }
      if !alive(c) {
        held.accepted = None;
      }
    }
    None
  }

  /// Forgets a kept connection that did not answer. Only closes `conn` when no
  /// other in-flight operations (such as long-running `Ask` / `TransferReceive`
  /// streams) are using it, so a sync timeout evicts the connection from the
  /// pool and dials afresh without tearing down live streams.
  fn drop_link(&self, key: &PeerKey, conn: &Connection) {
    let should_close = {
      let mut pool = self.state.pool.lock().expect("pool lock");
      if let Some(held) = pool.peers.get_mut(key) {
        if held
          .dialed
          .as_ref()
          .is_some_and(|(c, _)| c.stable_id() == conn.stable_id())
        {
          held.dialed = None;
        }
        if held
          .accepted
          .as_ref()
          .is_some_and(|(c, _)| c.stable_id() == conn.stable_id())
        {
          held.accepted = None;
        }
      }
      pool.in_flight.get(&conn.stable_id()).copied().unwrap_or(0) == 0
    };
    if should_close || !alive(conn) {
      conn.close(0u32.into(), b"no answer");
    }
  }

  /// Dedicated bulk transfer connection with `peer` (`stitch/transfer/2` for
  /// `/2` peers, `stitch/transfer/1` for `/1`), isolated from the pooled sync
  /// connection. Falls back to the main pooled connection only when an older
  /// peer does not serve the transfer ALPN.
  async fn transfer_link(
    &self,
    peer: &EndpointAddr,
    connect: Option<Duration>,
  ) -> std::result::Result<(PeerKey, Connection, bool), AskError> {
    let key = self.peer_key(&peer.id).await;
    {
      let mut pool = self.state.pool.lock().expect("pool lock");
      if let Some((c, _)) = pool.transfer_peers.get(&key) {
        if alive(c) {
          let c = c.clone();
          drop(pool);
          self.state.note_path(&peer.id, &c);
          return Ok((key, c, true));
        }
        pool.transfer_peers.remove(&key);
      }
    }
    let dialed = match key {
      PeerKey::Node(node) => match self.dial_v2(peer, node, TRANSFER_ALPN_2, connect).await {
        Ok((conn, authed)) => Ok((conn, Some((authed.key, authed.statements)))),
        Err(e) => Err(e),
      },
      PeerKey::Endpoint(_) => {
        if !self.v1_allowed(&peer.id).await {
          return Err(AskError::Unreachable(format!(
            "{}: not a legacy peer of this pinned node: stitch/transfer/1 refused",
            peer.id.fmt_short()
          )));
        }
        self
          .dial(peer, TRANSFER_ALPN, &[], connect)
          .await
          .map(|conn| (conn, None))
      }
    };
    match dialed {
      Ok((conn, auth)) => {
        self.state.note_reached(&peer.id, &conn);
        let (conn, duplicate) = {
          let mut pool = self.state.pool.lock().expect("pool lock");
          if let Some((existing, _)) = pool.transfer_peers.get(&key)
            && alive(existing)
          {
            (existing.clone(), Some(conn))
          } else {
            pool.transfer_peers.insert(key, (conn.clone(), auth));
            (conn, None)
          }
        };
        if let Some(dup) = duplicate {
          dup.close(0u32.into(), b"duplicate");
        }
        Ok((key, conn, true))
      }
      Err(transfer_err) => {
        // Older peers before `stitch/transfer/{1,2}` reject the ALPN at TLS
        // handshake: fall back to the main pooled connection (which enforces
        // the same `/2` auth or `/1` trust).
        match self.link(peer, connect).await {
          Ok(link) => Ok((link.key, link.conn, false)),
          Err(_) => Err(transfer_err),
        }
      }
    }
  }

  fn drop_transfer_link(&self, key: &PeerKey, conn: &Connection, dedicated: bool) {
    if dedicated {
      let mut pool = self.state.pool.lock().expect("pool lock");
      if pool
        .transfer_peers
        .get(key)
        .is_some_and(|(c, _)| c.stable_id() == conn.stable_id())
      {
        pool.transfer_peers.remove(key);
      }
      if !alive(conn) {
        conn.close(0u32.into(), b"transfer link lost");
      }
    } else {
      self.drop_link(key, conn);
    }
  }

  /// Whether a live dedicated transfer connection is currently kept with `peer`.
  #[doc(hidden)]
  pub async fn has_transfer_link(&self, peer: &EndpointId) -> bool {
    let key = self.peer_key(peer).await;
    let pool = self.state.pool.lock().expect("pool lock");
    pool.transfer_peers.get(&key).is_some_and(|(c, _)| alive(c))
  }

  /// Notes the version a peer speaks on a connection this node dialed.
  fn learned(&self, key: &PeerKey, conn: &Connection, version: u32) {
    let mut pool = self.state.pool.lock().expect("pool lock");
    if let Some(Held {
      dialed: Some((c, v)),
      ..
    }) = pool.peers.get_mut(key)
      && c.stable_id() == conn.stable_id()
    {
      *v = Some(version);
    }
  }

  /// Runs `op` on the kept connection, and when that one turns out dead
  /// (no first answer in time, or lost), once more on a fresh one. Only
  /// for operations that can be run twice (a sync, a summary, a blob).
  async fn retrying<T, F, Fut>(
    &self,
    peer: &EndpointAddr,
    connect: Option<Duration>,
    op: F,
  ) -> std::result::Result<T, AskError>
  where
    F: Fn(Link) -> Fut,
    Fut: Future<Output = Result<T>>,
  {
    let link = self.link(peer, connect).await?;
    let conn = link.conn.clone();
    let key = link.key;
    if link.fresh {
      return op(link)
        .await
        .map_err(|e| AskError::Failed(refusal(&conn, e)));
    }
    match op(link).await {
      Err(Error::Net(_) | Error::Stale) => {
        self.drop_link(&key, &conn);
        let link = self.link(peer, connect).await?;
        let conn = link.conn.clone();
        op(link)
          .await
          .map_err(|e| AskError::Failed(refusal(&conn, e)))
      }
      other => other.map_err(|e| AskError::Failed(refusal(&conn, e))),
    }
  }

  /// Syncs one repository with a peer.
  pub async fn sync_with(&self, peer: EndpointAddr, repo: &RepoId) -> Result<SessionReport> {
    self
      .sync_repo(&peer, repo, None, true)
      .await
      .map_err(|e| match e {
        AskError::Unreachable(why) => Error::Net(why),
        AskError::Failed(e) => e,
      })
  }

  /// Syncs one repository with a peer, reaching it within `connect` (else
  /// `Unreachable`: an offline peer costs no more than that).
  pub async fn sync_within(
    &self,
    peer: EndpointAddr,
    repo: &RepoId,
    connect: Duration,
  ) -> std::result::Result<SessionReport, AskError> {
    self.sync_repo(&peer, repo, Some(connect), true).await
  }

  /// One repository's session, in the version the peer speaks (version 3
  /// first; one that refuses it gets version 2 from then on).
  async fn sync_repo(
    &self,
    peer: &EndpointAddr,
    repo: &RepoId,
    connect: Option<Duration>,
    seal: bool,
  ) -> std::result::Result<SessionReport, AskError> {
    let root = self.held_root(repo).map_err(AskError::Failed)?;
    let started = Instant::now();
    let mut report = self
      .retrying(peer, connect, |link| {
        let root = root.clone();
        async move {
          let version = link.version.unwrap_or(VERSION).min(self.state.speaks);
          match initiate(&self.state, &link.conn, root.clone(), version, seal).await {
            Err(Error::Refused(why)) if version > LEGACY && why.starts_with("protocol version") => {
              self.learned(&link.key, &link.conn, LEGACY);
              initiate(&self.state, &link.conn, root, LEGACY, seal).await
            }
            other => {
              if other.is_ok() {
                self.learned(&link.key, &link.conn, version);
              }
              other
            }
          }
          .map(|r| (r, link))
        }
      })
      .await?;
    // Version 3: the blobs this node wants, from the same connection.
    let (r, link) = &mut report;
    if r.version > LEGACY {
      let _in_flight = InFlightGuard::new(&self.state, &link.conn);
      let (got, unavailable) = fetch_wanted(&self.state, &link.conn, repo).await;
      r.blobs_received += got;
      r.blobs_unavailable += unavailable;
    }
    let (mut r, _) = report;
    r.elapsed = started.elapsed();
    Ok(r)
  }

  fn held_root(&self, repo: &RepoId) -> Result<RecordRoot> {
    self
      .state
      .root(repo)
      .ok_or_else(|| Error::Config(format!("repository {repo} is not held here")))
  }

  /// Compares repositories with a peer in one round trip: what it holds
  /// of each. `None` when the peer speaks version 2 (it knows no
  /// summaries): everything is to be synced then.
  pub async fn summary(
    &self,
    peer: &EndpointAddr,
    repos: &[RepoId],
    seal: bool,
    connect: Duration,
  ) -> std::result::Result<Option<Vec<RepoState>>, AskError> {
    let mine = fingerprints(&self.state, repos, seal)
      .await
      .map_err(AskError::Failed)?;
    let frame = Frame::Summary {
      version: VERSION,
      seal,
      repos: repos
        .iter()
        .zip(&mine)
        .map(|(r, f)| (r.to_string(), *f))
        .collect(),
    };
    let theirs = self
      .retrying(peer, Some(connect), |link| {
        let frame = &frame;
        async move {
          if link.version == Some(LEGACY) || self.state.speaks == LEGACY {
            return Ok(None);
          }
          let (mut send, mut recv) = link.conn.open_bi().await.map_err(Error::net)?;
          write_frame(&mut send, frame).await?;
          send.finish().map_err(Error::net)?;
          match tokio::time::timeout(FIRST_REPLY, read_frame(&mut recv)).await {
            Err(_) => Err(Error::Stale),
            Ok(Ok(Frame::Summaries { version, repos })) => {
              self.learned(&link.key, &link.conn, version.min(VERSION));
              Ok(Some(repos))
            }
            Ok(Ok(f)) => Err(unexpected(&f, "Summaries")),
            // The stream ended unanswered on a connection that lives: a
            // node of version 2, which does not know the frame.
            Ok(Err(e)) if alive(&link.conn) => {
              let _ = e;
              self.learned(&link.key, &link.conn, LEGACY);
              Ok(None)
            }
            Ok(Err(e)) => Err(e),
          }
        }
      })
      .await?;
    let Some(theirs) = theirs else {
      return Ok(None);
    };
    if theirs.len() != repos.len() {
      return Err(AskError::Failed(Error::Protocol(format!(
        "{} summaries for {} repositories",
        theirs.len(),
        repos.len()
      ))));
    }
    Ok(Some(
      mine
        .iter()
        .zip(theirs)
        .map(|(m, t)| match t {
          None => RepoState::NotHeld,
          Some(t) if t == *m => RepoState::Same,
          Some(_) => RepoState::Differs,
        })
        .collect(),
    ))
  }

  /// Syncs repositories with one peer: a summary, then a session for each
  /// that differs, `parallel` at a time (the home workspace first, alone:
  /// it lists the projects). A peer of version 2 gets a session for each.
  pub async fn sync_peer(
    &self,
    peer: &EndpointAddr,
    repos: &[RepoId],
    how: PeerSync,
  ) -> std::result::Result<PeerReport, AskError> {
    let started = Instant::now();
    let mut report = PeerReport {
      version: VERSION,
      ..PeerReport::default()
    };
    let states = self.summary(peer, repos, how.seal, how.connect).await?;
    let mut todo = Vec::new();
    match states {
      None => {
        report.version = LEGACY;
        todo = repos.to_vec();
      }
      Some(states) => {
        for (repo, state) in repos.iter().zip(states) {
          match state {
            RepoState::Same => report.same.push(repo.clone()),
            RepoState::NotHeld => report.not_held.push(repo.clone()),
            RepoState::Differs => todo.push(repo.clone()),
          }
        }
      }
    }
    let home = self.state.home().map(|h| h.repo().clone());
    if let Some(h) = home
      && let Some(i) = todo.iter().position(|r| *r == h)
    {
      let repo = todo.remove(i);
      let r = self
        .sync_repo(peer, &repo, Some(how.connect), how.seal)
        .await;
      let moved = matches!(&r, Ok(r) if r.sent + r.received.len() > 0);
      match r {
        Err(AskError::Unreachable(why)) => return Err(AskError::Unreachable(why)),
        Err(AskError::Failed(e)) => report.synced.push((repo, Err(e))),
        Ok(r) => report.synced.push((repo, Ok(r))),
      }
      // The home workspace it now has may list projects it did not hold:
      // asked again (it holds them once listed).
      if moved && !report.not_held.is_empty() {
        let again = std::mem::take(&mut report.not_held);
        match self.summary(peer, &again, how.seal, how.connect).await? {
          None => todo.extend(again),
          Some(states) => {
            for (repo, state) in again.into_iter().zip(states) {
              match state {
                RepoState::Same => report.same.push(repo),
                RepoState::NotHeld => report.not_held.push(repo),
                RepoState::Differs => todo.push(repo),
              }
            }
          }
        }
      }
    }
    let mut running = FuturesUnordered::new();
    let mut next = todo.into_iter();
    loop {
      while running.len() < how.parallel.max(1)
        && let Some(repo) = next.next()
      {
        running.push(async move {
          let r = self
            .sync_repo(peer, &repo, Some(how.connect), how.seal)
            .await;
          (repo, r)
        });
      }
      match running.next().await {
        Some((repo, Ok(r))) => report.synced.push((repo, Ok(r))),
        Some((repo, Err(AskError::Failed(e)))) => report.synced.push((repo, Err(e))),
        Some((repo, Err(AskError::Unreachable(why)))) => {
          report.synced.push((repo, Err(Error::Net(why))))
        }
        None => break,
      }
    }
    report.elapsed = started.elapsed();
    Ok(report)
  }

  /// Fetches one blob from a peer; false if the peer does not hold it.
  pub async fn fetch_blob(&self, peer: EndpointAddr, hash: &BlobHash) -> Result<bool> {
    match self.offer(&peer, hash).await? {
      Some(offer) => self.take(offer, hash).await.map(|()| true),
      None => Ok(false),
    }
  }

  /// Fetches one blob into the isolated transient transfer store
  /// (`state.transfer_blobs`), resumable via `GetBlobAt` (protocol v3) with
  /// v2 fallback, serialized per hash so concurrent transfers never interleave
  /// writes to `tmp/partial-<hash>`.
  pub async fn fetch_transfer_blob(&self, peer: EndpointAddr, hash: &BlobHash) -> Result<bool> {
    let store = self
      .state
      .transfer_blobs
      .get()
      .ok_or_else(|| Error::Protocol("transfer blob store is not configured".into()))?;
    let key = *hash.0.as_bytes();
    let lock = {
      let mut pool = self.state.pool.lock().expect("pool lock");
      pool
        .transfer_locks
        .entry(key)
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
    };
    let _guard = lock.lock().await;
    if store.contains(hash) {
      drop(_guard);
      self.prune_transfer_lock(key);
      return Ok(true);
    }
    let res = self.fetch_transfer_blob_locked(store, peer, hash).await;
    drop(_guard);
    self.prune_transfer_lock(key);
    res
  }

  fn prune_transfer_lock(&self, key: [u8; 32]) {
    let mut pool = self.state.pool.lock().expect("pool lock");
    if pool
      .transfer_locks
      .get(&key)
      .is_some_and(|m| Arc::strong_count(m) == 1)
    {
      pool.transfer_locks.remove(&key);
    }
  }

  async fn fetch_transfer_blob_locked(
    &self,
    store: &BlobStore,
    peer: EndpointAddr,
    hash: &BlobHash,
  ) -> Result<bool> {
    let (key, conn, dedicated) = self.transfer_link(&peer, None).await.map_err(|e| match e {
      AskError::Unreachable(why) => Error::Net(why),
      AskError::Failed(e) => e,
    })?;
    let _guard = (!dedicated).then(|| InFlightGuard::new(&self.state, &conn));
    match get_blob_at_into(store, &conn, hash).await {
      Ok(got) => Ok(got),
      Err(_) if !alive(&conn) => {
        drop(_guard);
        self.drop_transfer_link(&key, &conn, dedicated);
        let (_, conn2, dedicated2) =
          self.transfer_link(&peer, None).await.map_err(|e| match e {
            AskError::Unreachable(why) => Error::Net(why),
            AskError::Failed(e) => e,
          })?;
        let _guard2 = (!dedicated2).then(|| InFlightGuard::new(&self.state, &conn2));
        match get_blob_at_into(store, &conn2, hash).await {
          Ok(got) => Ok(got),
          Err(Error::Protocol(_)) => self.fetch_blob_into(store, peer, hash).await,
          Err(e2) => Err(refusal(&conn2, e2)),
        }
      }
      Err(Error::Protocol(_)) => self.fetch_blob_into(store, peer, hash).await,
      Err(e) => Err(refusal(&conn, e)),
    }
  }

  /// Fetches one transfer blob directly into `part_path` over a dedicated
  /// transfer connection (`stitch/transfer/{1,2}`, with fallback to the main
  /// connection for older peers). Resumes from any bytes already in
  /// `part_path`, hashes and writes entirely off Tokio async worker threads,
  /// verifies the blake3 hash on completion, and syncs to disk.
  ///
  /// On mid-stream network failure, `part_path` retains what arrived so the
  /// caller can retry from the new offset; on hash mismatch, the corrupt
  /// partial is removed.
  pub async fn fetch_transfer_blob_to_path(
    &self,
    peer: EndpointAddr,
    hash: &BlobHash,
    part_path: &Path,
    connect: Duration,
  ) -> Result<BlobFetchOutcome> {
    let (key, conn, dedicated) =
      self
        .transfer_link(&peer, Some(connect))
        .await
        .map_err(|e| match e {
          AskError::Unreachable(why) => Error::Net(why),
          AskError::Failed(e) => e,
        })?;
    let _guard = (!dedicated).then(|| InFlightGuard::new(&self.state, &conn));
    match get_blob_at_to_path(&conn, hash, part_path, true).await {
      Ok(outcome) => Ok(outcome),
      Err(Error::Protocol(_)) if alive(&conn) => {
        // Older v2 peer that does not know `GetBlobAt`: fall back to `GetBlob`
        // starting from offset 0.
        get_blob_at_to_path(&conn, hash, part_path, false)
          .await
          .map_err(|e| refusal(&conn, e))
      }
      Err(e) => {
        drop(_guard);
        if !alive(&conn) {
          self.drop_transfer_link(&key, &conn, dedicated);
        }
        Err(refusal(&conn, e))
      }
    }
  }

  async fn fetch_blob_into(
    &self,
    store: &BlobStore,
    peer: EndpointAddr,
    hash: &BlobHash,
  ) -> Result<bool> {
    match self.offer(&peer, hash).await? {
      Some(mut offer) => {
        let store = store.clone();
        let writer = tokio::task::spawn_blocking(move || store.writer())
          .await
          .map_err(Error::net)??;
        receive_blob(writer, &mut offer.recv, hash, offer.size)
          .await
          .map_err(|e| refusal(&offer.conn, e))?;
        Ok(true)
      }
      None => Ok(false),
    }
  }

  /// Fetches one blob from whichever of `peers` holds it: all are asked
  /// at once (`find` bounds each answer, so a peer that is offline costs
  /// no more), and it comes from the first that has it, the others let
  /// go before they send it. False if none holds it.
  pub async fn fetch_blob_any(
    &self,
    peers: &[EndpointAddr],
    hash: &BlobHash,
    find: Duration,
  ) -> Result<bool> {
    self.fetch_blob_any_max(peers, hash, find, u64::MAX).await
  }

  /// `fetch_blob_any`, of a blob of at most `max_bytes`: an offer of a
  /// larger one is let go before a byte of it is taken (its stream
  /// dropped), and the next peer's is waited for. False if none holds it
  /// within the bound.
  pub async fn fetch_blob_any_max(
    &self,
    peers: &[EndpointAddr],
    hash: &BlobHash,
    find: Duration,
    max_bytes: u64,
  ) -> Result<bool> {
    let mut asked: FuturesUnordered<_> = peers
      .iter()
      .map(|p| tokio::time::timeout(find, self.offer(p, hash)))
      .collect();
    while let Some(answer) = asked.next().await {
      if let Ok(Ok(Some(offer))) = answer {
        if offer.size > max_bytes {
          continue;
        }
        // The others' streams are stopped as they are dropped.
        drop(asked);
        return self.take(offer, hash).await.map(|()| true);
      }
    }
    Ok(false)
  }

  /// Asks a peer for a blob: its size and the stream it follows on when
  /// the peer holds it.
  async fn offer(&self, peer: &EndpointAddr, hash: &BlobHash) -> Result<Option<Offer>> {
    let hash_bytes = *hash.0.as_bytes();
    self
      .retrying(peer, None, |link| async move {
        let (mut send, mut recv) = link.conn.open_bi().await.map_err(Error::net)?;
        write_frame(&mut send, &Frame::GetBlob { hash: hash_bytes }).await?;
        send.finish().map_err(Error::net)?;
        let first = match link.fresh {
          true => read_frame(&mut recv).await,
          false => tokio::time::timeout(FIRST_REPLY, read_frame(&mut recv))
            .await
            .map_err(|_| Error::Stale)?,
        };
        match first? {
          Frame::Blob { hash: h, size } if h == hash_bytes => Ok(size.map(|size| Offer {
            conn: link.conn.clone(),
            recv,
            size,
          })),
          f => Err(unexpected(&f, "the requested Blob")),
        }
      })
      .await
      .map_err(|e| match e {
        AskError::Unreachable(why) => Error::Net(why),
        AskError::Failed(e) => e,
      })
  }

  /// Receives an offered blob into the store.
  async fn take(&self, mut offer: Offer, hash: &BlobHash) -> Result<()> {
    let blobs = self.state.blobs.clone();
    let writer = tokio::task::spawn_blocking(move || blobs.writer())
      .await
      .map_err(Error::net)??;
    receive_blob(writer, &mut offer.recv, hash, offer.size)
      .await
      .map_err(|e| refusal(&offer.conn, e))
  }

  /// Asks a peer a question in the host's encoding; its answer, likewise.
  pub async fn ask(&self, peer: EndpointAddr, question: Vec<u8>) -> Result<Vec<u8>> {
    let link = self.link(&peer, None).await.map_err(|e| match e {
      AskError::Unreachable(why) => Error::Net(why),
      AskError::Failed(e) => e,
    })?;
    self.ask_on(&peer, link, question).await
  }

  /// Asks a peer a question that may take long to answer (a tool call):
  /// reaching it takes at most `connect` (else `Unreachable`), then the
  /// answer is waited for as long as the connection lives, which keeps
  /// itself alive meanwhile.
  pub async fn ask_within(
    &self,
    peer: EndpointAddr,
    question: Vec<u8>,
    connect: Duration,
  ) -> std::result::Result<Vec<u8>, AskError> {
    let link = self.link(&peer, Some(connect)).await?;
    self
      .ask_on(&peer, link, question)
      .await
      .map_err(AskError::Failed)
  }

  /// Asks a peer a question that may be asked twice (its answer only
  /// notes a fact, as a call's outcome) and is answered at once: reaching
  /// it takes at most `connect`; a kept connection that brings no answer
  /// within `reply` is taken for dead (a phone back from suspension keeps
  /// connections its peers already dropped) and the question is asked
  /// again on a fresh one, as syncs are.
  pub async fn ask_again_within(
    &self,
    peer: EndpointAddr,
    question: Vec<u8>,
    connect: Duration,
    reply: Duration,
  ) -> std::result::Result<Vec<u8>, AskError> {
    self
      .retrying(&peer, Some(connect), |link| {
        let question = question.clone();
        async move {
          let (mut send, mut recv) = link.conn.open_bi().await.map_err(Error::net)?;
          write_frame(&mut send, &Frame::Ask(question)).await?;
          send.finish().map_err(Error::net)?;
          match tokio::time::timeout(reply, read_frame(&mut recv))
            .await
            .map_err(|_| Error::Stale)??
          {
            Frame::Answer(bytes) => Ok(bytes),
            Frame::Refused { reason } => Err(Error::Refused(reason)),
            f => Err(unexpected(&f, "Answer")),
          }
        }
      })
      .await
  }

  /// A question is never asked twice (its answer may run a tool): a kept
  /// connection found dead before it was asked is dialed afresh, one that
  /// dies after is the error.
  async fn ask_on(&self, peer: &EndpointAddr, link: Link, question: Vec<u8>) -> Result<Vec<u8>> {
    let conn = link.conn.clone();
    let _in_flight = InFlightGuard::new(&self.state, &conn);
    let opened = match conn.open_bi().await {
      Ok(s) => s,
      Err(_) if !link.fresh => {
        drop(_in_flight);
        self.drop_link(&link.key, &conn);
        let link = self.link(peer, None).await.map_err(|e| match e {
          AskError::Unreachable(why) => Error::Net(why),
          AskError::Failed(e) => e,
        })?;
        return Box::pin(self.ask_on(peer, link, question)).await;
      }
      Err(e) => return Err(Error::net(e)),
    };
    let result = async {
      let (mut send, mut recv) = opened;
      write_frame(&mut send, &Frame::Ask(question)).await?;
      send.finish().map_err(Error::net)?;
      match read_frame(&mut recv).await? {
        Frame::Answer(bytes) => Ok(bytes),
        Frame::Refused { reason } => Err(Error::Refused(reason)),
        f => Err(unexpected(&f, "Answer")),
      }
    }
    .await;
    drop(_in_flight);
    if result.is_err() && !alive(&conn) {
      self.drop_link(&link.key, &conn);
    }
    result.map_err(|e| refusal(&conn, e))
  }

  pub async fn shutdown(self) -> Result<()> {
    self.forget_connections();
    self.router.shutdown().await.map_err(Error::net)
  }
}

/// A peer's answer that it holds a blob: the blob follows on `recv`.
struct Offer {
  conn: Connection,
  recv: RecvStream,
  size: u64,
}

/// Each repository's whole fingerprint here (its open turns sealed first
/// when `seal`). Refreshes run singleflight via `NodeState::refresh_root_async`
/// so concurrent sync/summary callers never pile up Tokio blocking threads, and
/// cached fingerprints are read in one short index lock at the end.
async fn fingerprints(
  state: &Arc<NodeState>,
  repos: &[RepoId],
  seal: bool,
) -> Result<Vec<Fingerprint>> {
  for repo in repos {
    if let Some(root) = state.root(repo) {
      state.refresh_root_async(&root, seal, None).await?;
    }
  }
  let st = state.clone();
  let list = repos.to_vec();
  tokio::task::spawn_blocking(move || -> Result<Vec<Fingerprint>> {
    let mut index = st.index.lock().expect("index lock");
    let mut out = Vec::with_capacity(list.len());
    for repo in &list {
      if st.root(repo).is_some() {
        out.push(index.fingerprint(repo)?);
      } else {
        out.push(Fingerprint::default());
      }
    }
    Ok(out)
  })
  .await
  .map_err(Error::net)?
}

/// When the peer closed the connection with a reason (it does not know this
/// node), that reason is the error.
pub(crate) fn refusal(conn: &Connection, e: Error) -> Error {
  match conn.close_reason() {
    Some(iroh::endpoint::ConnectionError::ApplicationClosed(close))
      if close.error_code != 0u32.into() =>
    {
      Error::Refused(String::from_utf8_lossy(&close.reason).into_owned())
    }
    _ => e,
  }
}

#[derive(Clone)]
struct Handler {
  state: Arc<NodeState>,
}

impl std::fmt::Debug for Handler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "Handler({})", self.state.node)
  }
}

impl ProtocolHandler for Handler {
  async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
    let remote = conn.remote_id();
    let state = self.state.clone();
    let allowed = tokio::task::spawn_blocking(move || state.allows(&remote))
      .await
      .ok()
      .flatten();
    let Some(peer) = allowed else {
      conn.close(1u32.into(), b"not one of this user's nodes");
      return Ok(());
    };
    self.state.note_reached(&remote, &conn);
    {
      let mut pool = self.state.pool.lock().expect("pool lock");
      pool
        .peers
        .entry(PeerKey::Endpoint(remote))
        .or_default()
        .accepted = Some((conn.clone(), false));
    }
    serve_conn(self.state.clone(), conn, peer).await;
    Ok(())
  }
}

/// `stitch/node/2`: nothing is served before the peer authenticated
/// (`auth::respond`), and the connection is pooled by its node ID only then.
#[derive(Clone)]
struct Handler2 {
  state: Arc<NodeState>,
  id: EndpointId,
}

impl std::fmt::Debug for Handler2 {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "Handler2({})", self.state.node)
  }
}

impl ProtocolHandler for Handler2 {
  async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
    let authed = match auth::respond(&self.state, &conn, NODE_ALPN_2, self.id).await {
      Ok(a) => a,
      Err(e) => {
        if self.state.v2().is_some() {
          eprintln!("stitch/node/2 from {}: {e}", conn.remote_id().fmt_short());
        }
        return Ok(());
      }
    };
    self.state.note_reached(&conn.remote_id(), &conn);
    {
      let mut pool = self.state.pool.lock().expect("pool lock");
      let held = pool.peers.entry(PeerKey::Node(authed.node)).or_default();
      // Frames inside are version 3's: the peer's streams may use it.
      held.accepted = Some((conn.clone(), true));
      held.auth = Some((authed.key, authed.statements.clone()));
    }
    serve_conn(self.state.clone(), conn, authed.name).await;
    Ok(())
  }
}

/// `stitch/transfer/1`: dedicated bulk transfer connections for unpinned nodes,
/// isolated from sync and control questions.
#[derive(Clone)]
struct TransferHandler {
  state: Arc<NodeState>,
}

impl std::fmt::Debug for TransferHandler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "TransferHandler({})", self.state.node)
  }
}

impl ProtocolHandler for TransferHandler {
  async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
    let remote = conn.remote_id();
    let state = self.state.clone();
    let allowed = tokio::task::spawn_blocking(move || state.allows(&remote))
      .await
      .ok()
      .flatten();
    if allowed.is_none() {
      conn.close(1u32.into(), b"not one of this user's nodes");
      return Ok(());
    }
    self.state.note_reached(&remote, &conn);
    {
      let mut pool = self.state.pool.lock().expect("pool lock");
      pool.transfer_accepted.retain(|(c, _)| alive(c));
      pool.transfer_accepted.push((conn.clone(), None));
    }
    serve_transfer_conn(self.state.clone(), conn).await;
    Ok(())
  }
}

/// `stitch/transfer/2`: dedicated bulk transfer connections behind Peer
/// identity v2 authentication, isolated from sync and control questions.
#[derive(Clone)]
struct TransferHandler2 {
  state: Arc<NodeState>,
  id: EndpointId,
}

impl std::fmt::Debug for TransferHandler2 {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "TransferHandler2({})", self.state.node)
  }
}

impl ProtocolHandler for TransferHandler2 {
  async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
    let authed = match auth::respond(&self.state, &conn, TRANSFER_ALPN_2, self.id).await {
      Ok(a) => a,
      Err(e) => {
        if self.state.v2().is_some() {
          eprintln!(
            "stitch/transfer/2 from {}: {e}",
            conn.remote_id().fmt_short()
          );
        }
        return Ok(());
      }
    };
    self.state.note_reached(&conn.remote_id(), &conn);
    {
      let mut pool = self.state.pool.lock().expect("pool lock");
      pool.transfer_accepted.retain(|(c, _)| alive(c));
      pool.transfer_accepted.push((
        conn.clone(),
        Some((authed.node, authed.key, authed.statements.clone())),
      ));
    }
    serve_transfer_conn(self.state.clone(), conn).await;
    Ok(())
  }
}

/// Serves blob streams (`GetBlob`, `GetBlobAt`) on a dedicated transfer
/// connection.
async fn serve_transfer_conn(state: Arc<NodeState>, conn: Connection) {
  while let Ok((mut send, mut recv)) = conn.accept_bi().await {
    let state = state.clone();
    tokio::spawn(async move {
      let Ok(frame) = read_frame(&mut recv).await else {
        return;
      };
      let res = match frame {
        Frame::GetBlob { hash } => {
          let hash = BlobHash(blake3::Hash::from_bytes(hash));
          send_blob(&state, &mut send, &hash, 0, true).await
        }
        Frame::GetBlobAt { hash, offset } => {
          let hash = BlobHash(blake3::Hash::from_bytes(hash));
          send_blob(&state, &mut send, &hash, offset, true).await
        }
        _ => return,
      };
      if res.is_ok() {
        let _ = send.finish();
      }
    });
  }
}

/// Serves the streams a peer opens on a connection, whichever side dialed.
async fn serve_conn(state: Arc<NodeState>, conn: Connection, peer: String) {
  while let Ok((send, recv)) = conn.accept_bi().await {
    let state = state.clone();
    let peer = peer.clone();
    let conn = conn.clone();
    tokio::spawn(async move {
      let result = match serve_stream(&state, &peer, &conn, send, recv).await {
        Ok(Some(report)) => {
          // A sync over a verified `/2` connection: the seed counts the
          // peer as moved (design §2.6, *Zero-touch migration*).
          if conn.alpn() == NODE_ALPN_2 && state.is_migration_seed() {
            let (st, p) = (state.clone(), peer.clone());
            let _ = tokio::task::spawn_blocking(move || st.note_v2_sync(&p)).await;
          }
          Ok(report)
        }
        Ok(None) => return,
        Err(e) => Err(e),
      };
      state.emit(Event::Session { peer, result });
    });
  }
}

/// The peer showed it speaks version 3 on a connection this node
/// accepted: this node's own streams may use it.
fn speaks_v3(state: &NodeState, conn: &Connection) {
  let mut pool = state.pool.lock().expect("pool lock");
  if let Some(Held {
    accepted: Some((c, v3)),
    ..
  }) = pool.peers.get_mut(&PeerKey::Endpoint(conn.remote_id()))
    && c.stable_id() == conn.stable_id()
  {
    *v3 = true;
  }
}

/// Serves one stream; a sync returns its report, anything else nothing.
async fn serve_stream(
  state: &Arc<NodeState>,
  peer: &str,
  conn: &Connection,
  mut send: SendStream,
  mut recv: RecvStream,
) -> Result<Option<SessionReport>> {
  let frame = read_frame(&mut recv).await?;
  if state.speaks == LEGACY {
    // As a node of version 2: it knows no newer frame, refuses a newer
    // session.
    match &frame {
      Frame::Summary { .. } | Frame::Summaries { .. } | Frame::GetBlobAt { .. } => {
        return Err(Error::Protocol("unknown frame".into()));
      }
      Frame::Hello { version, .. } if *version != LEGACY => {
        write_frame(
          &mut send,
          &Frame::Refused {
            reason: format!("protocol version {version}, this node speaks {LEGACY}"),
          },
        )
        .await?;
        return Err(Error::Protocol(format!("peer speaks version {version}")));
      }
      _ => {}
    }
  }
  match frame {
    Frame::Hello { version, repo } => {
      if version > LEGACY {
        speaks_v3(state, conn);
      }
      let started = Instant::now();
      let mut report = respond(state, peer, send, recv, version, &repo).await?;
      report.elapsed = started.elapsed();
      if version > LEGACY && state.policy.blobs == BlobPolicy::All {
        // The blobs this node wants, from the peer, once the session is
        // over (its stream is not held for them).
        let (state, conn) = (state.clone(), conn.clone());
        if let Ok(repo) = repo.parse::<RepoId>() {
          tokio::spawn(async move {
            fetch_wanted(&state, &conn, &repo).await;
          });
        }
      }
      Ok(Some(report))
    }
    Frame::Summary {
      version: _,
      seal,
      repos,
    } => {
      speaks_v3(state, conn);
      let ids: Vec<Option<RepoId>> = repos.iter().map(|(r, _)| r.parse().ok()).collect();
      // A project this node has not heard of yet may be listed by now.
      if ids.iter().flatten().any(|r| state.root(r).is_none()) {
        let st = state.clone();
        let _ = tokio::task::spawn_blocking(move || st.hold_projects()).await;
      }
      let held: Vec<RepoId> = ids
        .iter()
        .flatten()
        .filter(|r| state.root(r).is_some())
        .cloned()
        .collect();
      let prints = fingerprints(state, &held, seal).await?;
      let mine: Vec<Option<Fingerprint>> = ids
        .iter()
        .map(|r| {
          r.as_ref()
            .and_then(|r| held.iter().position(|h| h == r))
            .map(|i| prints[i])
        })
        .collect();
      write_frame(
        &mut send,
        &Frame::Summaries {
          version: VERSION,
          repos: mine,
        },
      )
      .await?;
      send.finish().map_err(Error::net)?;
      Ok(None)
    }
    Frame::GetBlob { hash } => {
      let hash = BlobHash(blake3::Hash::from_bytes(hash));
      send_blob(state, &mut send, &hash, 0, true).await?;
      send.finish().map_err(Error::net)?;
      Ok(None)
    }
    Frame::GetBlobAt { hash, offset } => {
      speaks_v3(state, conn);
      let hash = BlobHash(blake3::Hash::from_bytes(hash));
      send_blob(state, &mut send, &hash, offset, true).await?;
      send.finish().map_err(Error::net)?;
      Ok(None)
    }
    Frame::Ask(question) => {
      let reply = match state.answerer.get() {
        // An asker gone (its call interrupted, its node stopped) stops the
        // stream: the answer is dropped unfinished, and what it ran with it.
        Some(answer) => tokio::select! {
          answered = answer(peer.to_owned(), question) => Frame::Answer(answered),
          _ = send.stopped() => return Ok(None),
        },
        None => Frame::Refused {
          reason: "this node answers no questions yet".into(),
        },
      };
      write_frame(&mut send, &reply).await?;
      send.finish().map_err(Error::net)?;
      Ok(None)
    }
    f => Err(unexpected(&f, "Hello, Summary, GetBlob or Ask")),
  }
}

async fn initiate(
  state: &Arc<NodeState>,
  conn: &Connection,
  root: RecordRoot,
  version: u32,
  seal: bool,
) -> Result<SessionReport> {
  let peer = conn.remote_id();
  let (mut send, mut recv) = conn.open_bi().await.map_err(Error::net)?;
  write_frame(
    &mut send,
    &Frame::Hello {
      version,
      repo: root.repo().to_string(),
    },
  )
  .await?;
  // A kept connection that brings no answer is dead (the caller dials
  // afresh); a session under way may take as long as it moves.
  let welcome = tokio::time::timeout(FIRST_REPLY, read_frame(&mut recv))
    .await
    .map_err(|_| Error::Stale)??;
  match welcome {
    Frame::Welcome => {}
    Frame::Refused { reason } => return Err(Error::Refused(reason)),
    f => return Err(unexpected(&f, "Welcome")),
  }
  let items = refreshed_items(state, &root, seal || version == LEGACY).await?;
  let mut reconciler = Reconciler::new(&items);
  let mut batch = reconciler.initiate();
  let mut rounds = 0;
  loop {
    write_frame(&mut send, &Frame::Round(batch)).await?;
    rounds += 1;
    let replies = match read_frame_idle(&mut recv).await? {
      Frame::Round(m) => m,
      f => return Err(unexpected(&f, "Round")),
    };
    batch = replies
      .into_iter()
      .flat_map(|m| reconciler.handle(m))
      .collect();
    if batch.is_empty() {
      write_frame(&mut send, &Frame::Finish).await?;
      break;
    }
  }
  let origin = state.cached_name(&peer);
  let mut report = exchange(
    state,
    &root,
    &mut send,
    &mut recv,
    reconciler.finish(),
    version,
    origin.as_deref(),
  )
  .await?;
  report.rounds = rounds;
  match read_frame_idle(&mut recv).await? {
    Frame::Bye => {}
    f => return Err(unexpected(&f, "Bye")),
  }
  send.finish().map_err(Error::net)?;
  Ok(report)
}

async fn respond(
  state: &Arc<NodeState>,
  peer: &str,
  mut send: SendStream,
  mut recv: RecvStream,
  version: u32,
  repo: &str,
) -> Result<SessionReport> {
  let refuse = |reason: String| Frame::Refused { reason };
  if version != VERSION && version != LEGACY {
    write_frame(
      &mut send,
      &refuse(format!(
        "protocol version {version}, this node speaks {LEGACY} and {VERSION}"
      )),
    )
    .await?;
    return Err(Error::Protocol(format!("peer speaks version {version}")));
  }
  // A project this node has not heard of yet may be listed by now.
  let held = |r: &RepoId| {
    state.root(r).or_else(|| {
      let _ = state.hold_projects();
      state.root(r)
    })
  };
  let Some(root) = repo.parse::<RepoId>().ok().and_then(|r| held(&r)) else {
    write_frame(
      &mut send,
      &refuse(format!("repository {repo} is not held here")),
    )
    .await?;
    return Err(Error::Config(format!("peer asked for repository {repo}")));
  };
  write_frame(&mut send, &Frame::Welcome).await?;
  // Version 2 seals here as it always did; in version 3 the initiator's
  // summary asked for it when the sync wants it.
  let items = refreshed_items(state, &root, version == LEGACY).await?;
  let mut reconciler = Reconciler::new(&items);
  let mut rounds = 0;
  loop {
    match read_frame_idle(&mut recv).await? {
      Frame::Round(messages) => {
        let replies = messages
          .into_iter()
          .flat_map(|m| reconciler.handle(m))
          .collect();
        write_frame(&mut send, &Frame::Round(replies)).await?;
        rounds += 1;
      }
      Frame::Finish => break,
      f => return Err(unexpected(&f, "Round or Finish")),
    }
  }
  let mut report = exchange(
    state,
    &root,
    &mut send,
    &mut recv,
    reconciler.finish(),
    version,
    Some(peer),
  )
  .await?;
  report.rounds = rounds;
  write_frame(&mut send, &Frame::Bye).await?;
  send.finish().map_err(Error::net)?;
  Ok(report)
}

/// Steps 3 and 4, the same on both sides: files, then (version 2) blobs.
async fn exchange(
  state: &Arc<NodeState>,
  root: &RecordRoot,
  send: &mut SendStream,
  recv: &mut RecvStream,
  outcome: Outcome,
  version: u32,
  origin: Option<&str>,
) -> Result<SessionReport> {
  let mut report = SessionReport {
    repo: root.repo().to_string(),
    version,
    conflicts: outcome.conflicts.into_iter().collect(),
    ..SessionReport::default()
  };
  let give: Vec<String> = outcome.give.into_iter().collect();
  let (sent, received) = tokio::join!(send_files(send, root, &give), receive_files(recv, root));
  report.sent = sent?;
  let received = received?;
  report.received = received.received;
  report.conflicts.extend(received.conflicts);
  report.rejected = received.rejected;
  // Index only the files that actually arrived (the change feed hears where
  // they came from), avoiding a full directory walk when zero or a handful of
  // files were received.
  let received_paths = report.received.clone();
  let received_any = !received_paths.is_empty();
  let need_blobs = version <= LEGACY && state.policy.blobs == BlobPolicy::All;
  let wanted = if received_any || need_blobs {
    let st = state.clone();
    let r = root.clone();
    let origin = origin.map(str::to_owned);
    tokio::task::spawn_blocking(move || -> Result<_> {
      if !received_paths.is_empty() {
        st.index
          .lock()
          .expect("index lock")
          .index_paths(&r, &received_paths, origin.as_deref())?;
      }
      if received_any && r.config().role == Role::Home {
        // `peer` and `revoke` records may have come: trust is read afresh,
        // and a node revoked loses its connections.
        st.recheck_trust();
      }
      if !need_blobs {
        return Ok(Vec::new());
      }
      let index = st.index.lock().expect("index lock");
      let wanted: Vec<[u8; 32]> = index
        .blob_refs(r.repo())?
        .into_iter()
        .filter(|h| !st.blobs.contains(h))
        .map(|h| *h.0.as_bytes())
        .collect();
      Ok(wanted)
    })
    .await
    .map_err(Error::net)??
  } else {
    Vec::new()
  };
  if version > LEGACY {
    return Ok(report);
  }

  let (tx, rx) = oneshot::channel();
  let (served, fetched) = tokio::join!(
    serve_wanted(state, send, wanted, rx),
    receive_blobs(state, recv, tx)
  );
  report.blobs_sent = served?;
  let (got, unavailable) = fetched?;
  report.blobs_received = got;
  report.blobs_unavailable = unavailable;
  Ok(report)
}

async fn refreshed_items(state: &Arc<NodeState>, root: &RecordRoot, seal: bool) -> Result<ItemSet> {
  // Turns running here are sealed first (under the index's lock, and indexed
  // before it is let go), then the root is refreshed singleflight: what syncs
  // has every step written so far without piling up blocking threads.
  state.refresh_root_async(root, seal, None).await?;
  let st = state.clone();
  let repo = root.repo().clone();
  tokio::task::spawn_blocking(move || Ok(st.index.lock().expect("index lock").items(&repo)?))
    .await
    .map_err(Error::net)?
}

async fn send_files(send: &mut SendStream, root: &RecordRoot, paths: &[String]) -> Result<usize> {
  for path in paths {
    let item = ItemPath::parse(path).ok_or_else(|| StoreError::InvalidPath(path.clone()))?;
    let bytes = root.read(&item)?;
    write_frame(
      send,
      &Frame::File {
        path: path.clone(),
        bytes,
      },
    )
    .await?;
  }
  write_frame(send, &Frame::FilesDone).await?;
  Ok(paths.len())
}

#[derive(Default)]
struct Received {
  received: Vec<String>,
  conflicts: Vec<String>,
  rejected: Vec<(String, String)>,
}

async fn receive_files(recv: &mut RecvStream, root: &RecordRoot) -> Result<Received> {
  let mut out = Received::default();
  loop {
    match read_frame_idle(recv).await? {
      Frame::File { path, bytes } => match root.insert(&path, &bytes) {
        Ok(Inserted::New) => out.received.push(path),
        // Present, or a deleted thread's (the peer has not purged it yet).
        Ok(Inserted::Present | Inserted::Purged) => {}
        Err(StoreError::Conflict(p)) => out.conflicts.push(p),
        Err(e @ (StoreError::Mismatch { .. } | StoreError::InvalidPath(_))) => {
          out.rejected.push((path, e.to_string()))
        }
        Err(e) => return Err(e.into()),
      },
      Frame::FilesDone => return Ok(out),
      f => return Err(unexpected(&f, "File or FilesDone")),
    }
  }
}

/// Version 2: sends our wants, then serves the peer's.
async fn serve_wanted(
  state: &Arc<NodeState>,
  send: &mut SendStream,
  wanted: Vec<[u8; 32]>,
  theirs: oneshot::Receiver<Vec<[u8; 32]>>,
) -> Result<usize> {
  write_frame(send, &Frame::WantBlobs(wanted)).await?;
  // The receiving half hands over the peer's list; dropped means it failed.
  let theirs = theirs.await.unwrap_or_default();
  let mut sent = 0;
  for hash in theirs {
    if send_blob(
      state,
      send,
      &BlobHash(blake3::Hash::from_bytes(hash)),
      0,
      false,
    )
    .await?
    {
      sent += 1;
    }
  }
  write_frame(send, &Frame::BlobsDone).await?;
  Ok(sent)
}

/// Version 2: reads the peer's wants, then the blobs it sends:
/// (received, unavailable).
async fn receive_blobs(
  state: &Arc<NodeState>,
  recv: &mut RecvStream,
  theirs: oneshot::Sender<Vec<[u8; 32]>>,
) -> Result<(usize, usize)> {
  match read_frame_idle(recv).await? {
    Frame::WantBlobs(w) => {
      let _ = theirs.send(w);
    }
    f => return Err(unexpected(&f, "WantBlobs")),
  }
  let (mut got, mut unavailable) = (0, 0);
  loop {
    match read_frame_idle(recv).await? {
      Frame::Blob {
        hash,
        size: Some(size),
      } => {
        let blobs = state.blobs.clone();
        let writer = tokio::task::spawn_blocking(move || blobs.writer())
          .await
          .map_err(Error::net)??;
        receive_blob(
          writer,
          recv,
          &BlobHash(blake3::Hash::from_bytes(hash)),
          size,
        )
        .await?;
        got += 1;
      }
      Frame::Blob { size: None, .. } => unavailable += 1,
      Frame::BlobsDone => return Ok((got, unavailable)),
      f => return Err(unexpected(&f, "Blob or BlobsDone")),
    }
  }
}

/// Version 3: the blobs a repository's records reference that this node
/// lacks (all of them, unless it fetches lazily), fetched from the peer of
/// `conn`, several at once, each going on from what an earlier transfer
/// cut off left: (received, unavailable).
async fn fetch_wanted(state: &Arc<NodeState>, conn: &Connection, repo: &RepoId) -> (usize, usize) {
  if state.policy.blobs != BlobPolicy::All {
    return (0, 0);
  }
  let peer = conn.remote_id();
  let st = state.clone();
  let r = repo.clone();
  let wanted: Vec<BlobHash> = tokio::task::spawn_blocking(move || {
    let index = st.index.lock().expect("index lock");
    index.blob_refs(&r).unwrap_or_default()
  })
  .await
  .unwrap_or_default()
  .into_iter()
  .filter(|h| !state.blobs.contains(h))
  .collect();
  let wanted: Vec<BlobHash> = {
    let mut pool = state.pool.lock().expect("pool lock");
    pool
      .unavailable
      .retain(|_, at| at.elapsed() < UNAVAILABLE_FOR);
    let mut mine = Vec::new();
    for h in wanted {
      let key = *h.0.as_bytes();
      if pool.unavailable.contains_key(&(peer, key)) || pool.fetching.contains(&key) {
        continue;
      }
      pool.fetching.insert(key);
      mine.push(h);
    }
    mine
  };
  let (mut got, mut unavailable) = (0, 0);
  let mut running = FuturesUnordered::new();
  let mut next = wanted.into_iter();
  loop {
    while running.len() < BLOB_FETCHES
      && let Some(h) = next.next()
    {
      running.push(async move {
        let r = get_blob_at(state, conn, &h).await;
        state
          .pool
          .lock()
          .expect("pool lock")
          .fetching
          .remove(h.0.as_bytes());
        (h, r)
      });
    }
    match running.next().await {
      Some((_, Ok(true))) => got += 1,
      Some((h, Ok(false))) => {
        unavailable += 1;
        state
          .pool
          .lock()
          .expect("pool lock")
          .unavailable
          .insert((peer, *h.0.as_bytes()), Instant::now());
      }
      // Cut off: what came is kept for the next try.
      Some((_, Err(_))) => {}
      None => break,
    }
  }
  (got, unavailable)
}

/// One blob on its own stream, from where a cut-off transfer stopped;
/// false if the peer does not hold it.
async fn get_blob_at(state: &NodeState, conn: &Connection, hash: &BlobHash) -> Result<bool> {
  get_blob_at_into(&state.blobs, conn, hash).await
}

async fn get_blob_at_into(store: &BlobStore, conn: &Connection, hash: &BlobHash) -> Result<bool> {
  let store_clone = store.clone();
  let h = *hash;
  let writer = tokio::task::spawn_blocking(move || store_clone.resume(&h))
    .await
    .map_err(Error::net)??;
  let offset = writer.size();
  let (mut send, mut recv) = conn.open_bi().await.map_err(Error::net)?;
  write_frame(
    &mut send,
    &Frame::GetBlobAt {
      hash: *hash.0.as_bytes(),
      offset,
    },
  )
  .await?;
  send.finish().map_err(Error::net)?;
  match read_frame_idle(&mut recv).await? {
    Frame::Blob { size: None, .. } => Ok(false),
    Frame::Blob {
      hash: h,
      size: Some(total),
    } if h == *hash.0.as_bytes() => {
      if total < offset {
        // Not the blob what was kept came from: start over next time.
        drop(writer);
        let store_clone = store.clone();
        let hash_copy = *hash;
        let _ = tokio::task::spawn_blocking(move || store_clone.drop_partial(&hash_copy)).await;
        return Err(Error::Protocol(format!(
          "blob {hash} is shorter than what came"
        )));
      }
      receive_blob(writer, &mut recv, hash, total - offset).await?;
      Ok(true)
    }
    f => Err(unexpected(&f, "the requested Blob")),
  }
}

const CHUNK: usize = 256 << 10;
/// Bounded pipeline depth between network and blocking disk I/O tasks.
const IO_QUEUE_CHUNKS: usize = 8;
/// How often `send_blob` refreshes a direct-source lease while reading a large file.
const LEASE_TOUCH_BYTES: u64 = 16 << 20;

enum PathWriteCmd {
  Chunk(Vec<u8>),
  Finish(BlobHash),
  Discard,
}

/// Streams a single blob directly into `part_path` over `conn` with all disk
/// I/O, partial rehashing, blake3 verification, and `sync_data` offloaded to a
/// dedicated `spawn_blocking` worker task.
async fn get_blob_at_to_path(
  conn: &Connection,
  hash: &BlobHash,
  part_path: &Path,
  resumable: bool,
) -> Result<BlobFetchOutcome> {
  use std::io::Write;
  let path = part_path.to_path_buf();
  let (ready_tx, ready_rx) = oneshot::channel::<Result<u64>>();
  let (cmd_tx, mut cmd_rx) = mpsc::channel::<PathWriteCmd>(IO_QUEUE_CHUNKS);
  let writer_task = tokio::task::spawn_blocking(move || -> Result<()> {
    let io = |e| Error::Io {
      path: path.display().to_string(),
      source: e,
    };
    let init = (|| -> Result<(std::fs::File, blake3::Hasher, u64)> {
      if !resumable {
        let _ = std::fs::remove_file(&path);
      }
      if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
      }
      let mut hasher = blake3::Hasher::new();
      let offset = if resumable {
        match std::fs::File::open(&path) {
          Ok(f) => {
            hasher.update_reader(f).map_err(io)?;
            std::fs::metadata(&path).map_err(io)?.len()
          }
          Err(_) => 0,
        }
      } else {
        0
      };
      let mut opts = std::fs::OpenOptions::new();
      if resumable {
        opts.create(true).append(true);
      } else {
        opts.create(true).write(true).truncate(true);
      }
      #[cfg(unix)]
      {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
      }
      let file = opts.open(&path).map_err(io)?;
      Ok((file, hasher, offset))
    })();
    let (mut file, mut hasher, offset) = match init {
      Ok(v) => v,
      Err(e) => {
        let _ = ready_tx.send(Err(e));
        return Ok(());
      }
    };
    if ready_tx.send(Ok(offset)).is_err() {
      return Ok(());
    }
    while let Some(cmd) = cmd_rx.blocking_recv() {
      match cmd {
        PathWriteCmd::Chunk(buf) => {
          hasher.update(&buf);
          file.write_all(&buf).map_err(io)?;
        }
        PathWriteCmd::Finish(expected) => {
          let got = BlobHash(hasher.finalize());
          if got != expected {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(
              StoreError::Mismatch {
                path: expected.to_string(),
                message: format!("content hashes to {got}"),
              }
              .into(),
            );
          }
          file.sync_data().map_err(io)?;
          return Ok(());
        }
        PathWriteCmd::Discard => {
          drop(file);
          let _ = std::fs::remove_file(&path);
          return Ok(());
        }
      }
    }
    // Channel dropped before Finish (e.g. mid-stream network error): flush and
    // preserve partial bytes on disk for the next resume attempt.
    let _ = file.flush();
    Ok(())
  });

  let offset = ready_rx.await.map_err(Error::net)??;
  let (mut send, mut recv) = conn.open_bi().await.map_err(Error::net)?;
  let req = if resumable {
    Frame::GetBlobAt {
      hash: *hash.0.as_bytes(),
      offset,
    }
  } else {
    Frame::GetBlob {
      hash: *hash.0.as_bytes(),
    }
  };
  write_frame(&mut send, &req).await?;
  send.finish().map_err(Error::net)?;
  match read_frame_idle(&mut recv).await? {
    Frame::Blob { size: None, .. } => {
      if offset == 0 {
        let _ = cmd_tx.send(PathWriteCmd::Discard).await;
      }
      drop(cmd_tx);
      let _ = writer_task.await;
      Ok(BlobFetchOutcome {
        found: false,
        resumed_from: offset,
        bytes_received: 0,
        total_bytes: 0,
      })
    }
    Frame::Blob {
      hash: h,
      size: Some(total),
    } if h == *hash.0.as_bytes() => {
      if total < offset {
        let _ = cmd_tx.send(PathWriteCmd::Discard).await;
        drop(cmd_tx);
        let _ = writer_task.await;
        return Err(Error::Protocol(format!(
          "blob {hash} is shorter than what came"
        )));
      }
      let remaining = total - offset;
      let mut left = remaining;
      while left > 0 {
        let n = CHUNK.min(left as usize);
        let mut buf = vec![0u8; n];
        match tokio::time::timeout(crate::proto::IDLE, recv.read_exact(&mut buf)).await {
          Ok(r) => r.map_err(Error::net)?,
          Err(_) => {
            drop(cmd_tx);
            let _ = writer_task.await;
            return Err(Error::Protocol(format!(
              "blob {hash}: nothing for {}s",
              crate::proto::IDLE.as_secs()
            )));
          }
        }
        if cmd_tx.send(PathWriteCmd::Chunk(buf)).await.is_err() {
          break;
        }
        left -= n as u64;
      }
      if left == 0 {
        let _ = cmd_tx.send(PathWriteCmd::Finish(*hash)).await;
      }
      drop(cmd_tx);
      writer_task.await.map_err(Error::net)??;
      Ok(BlobFetchOutcome {
        found: true,
        resumed_from: offset,
        bytes_received: remaining,
        total_bytes: total,
      })
    }
    f => {
      if offset == 0 {
        let _ = cmd_tx.send(PathWriteCmd::Discard).await;
      }
      drop(cmd_tx);
      let _ = writer_task.await;
      Err(unexpected(&f, "the requested Blob"))
    }
  }
}

/// Writes a `Blob` frame (its whole size) and the content from `offset`;
/// false if this node lacks it. All disk opens, seeks, and reads run on a
/// dedicated `spawn_blocking` task so async worker threads are never blocked.
///
/// Lookup order: durable `state.blobs`, then (when `include_transfers`)
/// direct-source `state.transfer_sources`, then `state.transfer_blobs`.
async fn send_blob(
  state: &Arc<NodeState>,
  send: &mut SendStream,
  hash: &BlobHash,
  offset: u64,
  include_transfers: bool,
) -> Result<bool> {
  use std::io::{Read, Seek, SeekFrom};
  let hash_bytes = *hash.0.as_bytes();
  let st = state.clone();
  let h = *hash;
  let (meta_tx, meta_rx) = oneshot::channel::<Result<Option<u64>>>();
  let (chunk_tx, mut chunk_rx) = mpsc::channel::<Result<Vec<u8>>>(IO_QUEUE_CHUNKS);

  let reader_task = tokio::task::spawn_blocking(move || {
    let io = |e| Error::Io {
      path: h.to_string(),
      source: e,
    };
    let mut lease_id: Option<u64> = None;
    let file = st.blobs.open_blob(&h).ok().or_else(|| {
      if !include_transfers {
        return None;
      }
      if let Some((lid, f)) = st.transfer_sources.open(&hash_bytes) {
        lease_id = Some(lid);
        return Some(f);
      }
      st.transfer_blobs.get().and_then(|fb| fb.open_blob(&h).ok())
    });
    let Some(mut file) = file else {
      let _ = meta_tx.send(Ok(None));
      return;
    };
    let size = match file.metadata() {
      Ok(m) => m.len(),
      Err(e) => {
        let _ = meta_tx.send(Err(io(e)));
        return;
      }
    };
    if meta_tx.send(Ok(Some(size))).is_err() || offset >= size {
      return;
    }
    if let Err(e) = file.seek(SeekFrom::Start(offset)) {
      let _ = chunk_tx.blocking_send(Err(io(e)));
      return;
    }
    let mut left = size - offset;
    let mut since_touch = 0u64;
    while left > 0 {
      let want = CHUNK.min(left as usize);
      let mut buf = vec![0u8; want];
      let n = match file.read(&mut buf) {
        Ok(0) => {
          let _ = chunk_tx.blocking_send(Err(Error::Protocol(format!(
            "blob {h} shrank while being sent"
          ))));
          return;
        }
        Ok(n) => n,
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
        Err(e) => {
          let _ = chunk_tx.blocking_send(Err(io(e)));
          return;
        }
      };
      buf.truncate(n);
      left -= n as u64;
      since_touch += n as u64;
      if let Some(lid) = lease_id
        && since_touch >= LEASE_TOUCH_BYTES
      {
        st.transfer_sources.touch_lease(lid);
        since_touch = 0;
      }
      if chunk_tx.blocking_send(Ok(buf)).is_err() {
        return;
      }
    }
  });

  let Some(size) = meta_rx.await.map_err(Error::net)?? else {
    write_frame(
      send,
      &Frame::Blob {
        hash: hash_bytes,
        size: None,
      },
    )
    .await?;
    let _ = reader_task.await;
    return Ok(false);
  };
  write_frame(
    send,
    &Frame::Blob {
      hash: hash_bytes,
      size: Some(size),
    },
  )
  .await?;
  if offset >= size {
    let _ = reader_task.await;
    return Ok(true);
  }
  while let Some(chunk) = chunk_rx.recv().await {
    let buf = chunk?;
    send.write_all(&buf).await.map_err(Error::net)?;
  }
  let _ = reader_task.await;
  Ok(true)
}

enum BlobWriterCmd {
  Chunk(Vec<u8>),
  Finish(BlobHash),
}

/// Reads `size` raw bytes into `writer`; the whole content must hash to
/// `hash`. Each chunk has `IDLE` to come. Hashing, writes, `sync_all`, and
/// rename all run on a dedicated `spawn_blocking` task off async workers.
async fn receive_blob(
  mut writer: stitch_store::BlobWriter,
  recv: &mut RecvStream,
  hash: &BlobHash,
  size: u64,
) -> Result<()> {
  let (tx, mut rx) = mpsc::channel::<BlobWriterCmd>(IO_QUEUE_CHUNKS);
  let writer_task = tokio::task::spawn_blocking(move || -> Result<()> {
    while let Some(cmd) = rx.blocking_recv() {
      match cmd {
        BlobWriterCmd::Chunk(buf) => writer.write(&buf)?,
        BlobWriterCmd::Finish(expected) => {
          writer.finish(Some(&expected))?;
          return Ok(());
        }
      }
    }
    Ok(())
  });

  let mut left = size;
  while left > 0 {
    let n = CHUNK.min(left as usize);
    let mut buf = vec![0u8; n];
    match tokio::time::timeout(crate::proto::IDLE, recv.read_exact(&mut buf)).await {
      Ok(r) => r.map_err(Error::net)?,
      Err(_) => {
        drop(tx);
        let _ = writer_task.await;
        return Err(Error::Protocol(format!(
          "blob {hash}: nothing for {}s",
          crate::proto::IDLE.as_secs()
        )));
      }
    }
    if tx.send(BlobWriterCmd::Chunk(buf)).await.is_err() {
      break;
    }
    left -= n as u64;
  }
  if left == 0 {
    let _ = tx.send(BlobWriterCmd::Finish(*hash)).await;
  }
  drop(tx);
  writer_task.await.map_err(Error::net)??;
  Ok(())
}
