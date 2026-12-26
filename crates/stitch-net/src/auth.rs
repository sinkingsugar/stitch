//! Connection authentication for Peer identity v2 (design §2.6, §4): one
//! helper, run on both sides of every `stitch/node/2` and `stitch/screen/2`
//! connection before anything else is dispatched on it.
//!
//! - **Hybrid key exchange required:** the group TLS negotiated is read
//!   from the connection (`handshake_data`) and must be `X25519MLKEM768`;
//!   anything else is closed at once.
//! - **Exporter-bound, mutual:** each side signs, with both halves of its
//!   bundle (Ed25519 and ML-DSA-65), the transcript of the exchange bound
//!   to the TLS session (`EXPORTER-stitch-auth-2`, the ALPN as context),
//!   the ALPN, the protocol version, the fleet, both node IDs and key IDs,
//!   both endpoints and its role.
//! - **Access by the roster only:** the peer must have access (`evaluate`)
//!   with the key it signed with, judged on this node's ingested set plus
//!   what the peer carried (verified as any statement, within
//!   `Limits::HANDSHAKE` a page, never kept). The remote `EndpointId` is
//!   never consulted.
//! - **Head delta, paged catch-up:** each side says which authority entries
//!   it holds; the other sends only those it lacks on the way to its own
//!   admission, plus that admission (or its batch) and its route, in pages
//!   of at most 64 statements and 128 KiB, `MAX_PAGES` at most. A node that
//!   holds only the genesis catches up on a long chain this way, before
//!   anything is granted; what it held stays (its revocations included).
//!
//! The exchange, on the connection's first bidirectional stream, opened by
//! the initiator (the dialer):
//! 1. I `Hello` (its fleet, genesis, node IDs, key ID, entries held);
//!    R `Hello`, or `Refused`.
//! 2. I `Chain` pages; R judges I's access (`Refused` if none).
//! 3. R `Chain` pages; I judges R's access (closes if none).
//! 4. I `Proof`; R checks it, answers `Proof` (or `Refused`); I checks it.
//!
//! No 0-RTT anywhere: the handlers get handshake-complete connections, and
//! dialers wait for the handshake.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iroh::EndpointId;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde::{Deserialize, Serialize};

use crate::legacy::Legacy;
use crate::node::NodeState;
use crate::trust::{
  self, Cache, DualSignature, FleetId, FleetPin, Hash, IngestLimits, Ingested, KeyId, Limits,
  NodeId, Overflow, Roster, SecretBundle, Signed,
};
use crate::verified::{self, Store};
use crate::{Error, Result};

/// The node protocol behind v2 authentication (frames inside unchanged:
/// version 3 of `proto`).
pub const NODE_ALPN_2: &[u8] = b"stitch/node/2";
/// Screen streaming behind v2 authentication.
pub const SCREEN_ALPN_2: &[u8] = b"stitch/screen/2";
/// Dedicated bulk transfer behind v2 authentication, isolated from sync.
pub const TRANSFER_ALPN_2: &[u8] = b"stitch/transfer/2";
/// The authentication's own version.
pub const AUTH_VERSION: u32 = 2;
/// The exporter's label (RFC 8446 §7.5); its context is the ALPN.
const EXPORTER: &[u8] = b"EXPORTER-stitch-auth-2";
/// The signing domain of a proof.
const DOMAIN: &str = "stitch/auth/2";
/// The whole exchange's time.
pub const HANDSHAKE_TIME: Duration = Duration::from_secs(10);
/// Pages of statements one side may carry: 32 of 128 KiB.
pub const MAX_PAGES: usize = 32;
/// Entries a `Hello` may say it holds; past that it lists its heads.
const MAX_HOLDS: usize = 2048;
/// A frame of the exchange, at most: a page and its envelope.
const MAX_AUTH_FRAME: usize = Limits::HANDSHAKE.bytes + (64 << 10);
/// Failed authentications from one endpoint within a minute before it is
/// closed at once.
const MAX_FAILURES: u32 = 20;
/// The group required on `/2`: `X25519MLKEM768`.
pub const REQUIRED_GROUP: rustls::NamedGroup = rustls::NamedGroup::X25519MLKEM768;

/// A node's v2 identity: its node ID, its bundle, the fleet it pinned.
pub struct Identity {
  pub node: NodeId,
  pub secret: SecretBundle,
  pub pin: FleetPin,
  /// `<data>/identity`.
  pub dir: PathBuf,
}

impl Identity {
  /// The identity in `dir` (`<data>/identity`), only once a fleet is
  /// pinned there (`fleet.toml`): without the pin, nothing is read or made
  /// and the node is exactly as before v2. With it, the node ID and bundle
  /// are made on first use.
  pub fn load(dir: &Path) -> Result<Option<Identity>> {
    let Some(pin) = FleetPin::load(&dir.join("fleet.toml"))? else {
      return Ok(None);
    };
    Ok(Some(Identity {
      node: NodeId::load_or_create(&dir.join("node-id"))?,
      secret: SecretBundle::load_or_create(&dir.join("bundle.key"))?,
      pin,
      dir: dir.to_owned(),
    }))
  }

  /// Where verified statements are kept by hash (a pairing's, a test's).
  pub fn statements_dir(&self) -> PathBuf {
    self.dir.join("statements")
  }
}

/// What this node decided from its own statements.
pub struct Trust {
  /// Its trust records and kept statements, ingested.
  pub ingested: Ingested,
  /// The roster from them; `Err` when the input was over its bounds (then
  /// nobody is let in on `/2`: a denial, never an access).
  pub roster: std::result::Result<Roster, Overflow>,
}

/// The v2 state a pinned node keeps.
pub(crate) struct V2 {
  pub id: Identity,
  /// The trust computed, kept a few seconds as `known_peers` is.
  local: Mutex<Option<(Instant, Arc<Trust>)>>,
  /// One refresh at a time: concurrent callers wait for it and share it.
  refreshing: Mutex<()>,
  /// The node's own signature checks. Only checks that succeeded on the
  /// node's own statements, or in a handshake that succeeded, join it
  /// (scratch caches otherwise, `Cache::scratch`).
  pub(crate) cache: Arc<Mutex<Cache>>,
  /// The verified statements, read incrementally (`verified`).
  pub(crate) store: Mutex<Store>,
  /// The frozen legacy list (`legacy.toml`).
  pub(crate) legacy: Mutex<Legacy>,
  failures: Mutex<HashMap<EndpointId, (Instant, u32)>>,
  /// Unauthenticated handshakes in progress, on `/2` and `pair/2`
  /// together: a global cap (endpoint IDs cost nothing to make, so a cap
  /// per endpoint alone bounds nothing).
  pub(crate) handshakes: Arc<tokio::sync::Semaphore>,
  /// The bounds of the verified set's ingest (`IngestLimits::STORE`).
  pub(crate) limits: IngestLimits,
}

/// How long the trust computed is kept before it is read again.
const TRUST_FOR: Duration = Duration::from_secs(5);
/// Unauthenticated handshakes in progress at once, at most.
pub const MAX_HANDSHAKES: usize = 32;
/// The scratch cache of one handshake.
const HANDSHAKE_SCRATCH: usize = 1024;
/// Revocations a handshake reads from the store for entries only its peer
/// carries, at most (past them it is refused).
const MAX_EXTRA_REVOCATIONS: usize = MAX_PAGES * 64;

fn endpoint_string(bytes: &[u8; 32]) -> Option<String> {
  iroh::PublicKey::from_bytes(bytes)
    .ok()
    .map(|k| k.to_string())
}

impl V2 {
  pub(crate) fn new(id: Identity, legacy: Legacy) -> V2 {
    let store = Store::new(&id.dir);
    V2 {
      id,
      local: Mutex::new(None),
      refreshing: Mutex::new(()),
      cache: Arc::new(Mutex::new(Cache::default())),
      store: Mutex::new(store),
      legacy: Mutex::new(legacy),
      failures: Mutex::new(HashMap::new()),
      handshakes: Arc::new(tokio::sync::Semaphore::new(MAX_HANDSHAKES)),
      limits: IngestLimits::STORE,
    }
  }

  pub(crate) fn forget(&self) {
    *self.local.lock().expect("trust lock") = None;
  }

  fn fresh(&self) -> Option<Arc<Trust>> {
    match &*self.local.lock().expect("trust lock") {
      Some((at, t)) if at.elapsed() < TRUST_FOR => Some(t.clone()),
      _ => None,
    }
  }

  /// Too many failed attempts from `remote` lately.
  pub(crate) fn throttled(&self, remote: &EndpointId) -> bool {
    let f = self.failures.lock().expect("failures lock");
    f.get(remote)
      .is_some_and(|(at, n)| at.elapsed() < Duration::from_secs(60) && *n >= MAX_FAILURES)
  }

  pub(crate) fn failed(&self, remote: &EndpointId) {
    let mut f = self.failures.lock().expect("failures lock");
    if f.len() > 4096 {
      f.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
    }
    let e = f.entry(*remote).or_insert((Instant::now(), 0));
    if e.0.elapsed() >= Duration::from_secs(60) {
      *e = (Instant::now(), 0);
    }
    e.1 += 1;
  }

  /// A permit for one unauthenticated handshake, if the global cap allows.
  pub(crate) fn admit_handshake(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
    self.handshakes.clone().try_acquire_owned().ok()
  }

  /// The legacy list, as it stands.
  pub(crate) fn legacy(&self) -> Legacy {
    self.legacy.lock().expect("legacy lock").clone()
  }

  /// Changes the legacy list and saves it at once (it holds across
  /// restarts whatever records later say).
  pub(crate) fn update_legacy(&self, f: impl FnOnce(&mut Legacy) -> bool) {
    let mut l = self.legacy.lock().expect("legacy lock");
    if f(&mut l)
      && let Err(e) = l.save(&Legacy::path(&self.id.dir))
    {
      eprintln!("legacy.toml: {e}");
    }
  }
}

/// The v2 state of `dir` when a fleet is pinned there. A pinned node
/// without `legacy.toml` starts with an empty legacy list, never a fresh
/// freeze.
fn load_v2(dir: &Path) -> Result<Option<V2>> {
  let Some(id) = Identity::load(dir)? else {
    return Ok(None);
  };
  let path = Legacy::path(dir);
  // Never frozen afresh here (Fable's review of step 4): the v1 peers
  // now include `peer` records anyone could write since, and a lost
  // file would undo the cutoff. The genesis and the pin write
  // `legacy.toml` before `fleet.toml`; without it a pinned node has
  // no legacy peer at all.
  let legacy = match Legacy::load(&path)? {
    Some(l) => l,
    None => {
      eprintln!(
        "identity: {} missing on a pinned node: no v1 peer is let in",
        path.display()
      );
      let l = Legacy::default();
      l.save(&path)?;
      l
    }
  };
  Ok(Some(V2::new(id, legacy)))
}

impl NodeState {
  /// Loads Peer identity v2 from `dir` (`<data>/identity`): only a node
  /// that pinned a fleet there speaks `/2`; without the pin it is exactly
  /// as before. A pinned node without `legacy.toml` starts with an empty
  /// legacy list (no `/1` at all), never a fresh freeze.
  pub fn with_identity(mut self, dir: &Path) -> Result<Self> {
    self.identity_dir = Some(dir.to_owned());
    if let Some(v2) = load_v2(dir)? {
      let _ = self.v2_cell.set(v2);
    }
    Ok(self)
  }

  /// Peer identity v2, once a fleet is pinned (at start, or live since).
  pub(crate) fn v2(&self) -> Option<&V2> {
    self.v2_cell.get()
  }

  /// Where this node's identity is (`<data>/identity`), when it has one.
  pub fn identity_dir(&self) -> Option<&Path> {
    self.identity_dir.as_deref()
  }

  /// Pins live (design §2.6, *Zero-touch migration*): a node that just
  /// wrote `fleet.toml` (its genesis, or `stitch/migrate/2`) speaks `/2`
  /// from now on, in this process, without a restart: nothing running (a
  /// turn, a connection, a sync) is cut: the next operation with a peer
  /// it now holds upgraded dials it on `/2`, and a `/1` connection kept
  /// with one is closed at the next trust check, as a roster change
  /// closes it. Whether it was activated now (false: pinned already, or
  /// no `fleet.toml`). Blocking.
  pub fn activate_identity(&self) -> Result<bool> {
    let Some(dir) = self.identity_dir.clone() else {
      return Ok(false);
    };
    if self.v2().is_some() {
      return Ok(false);
    }
    let Some(v2) = load_v2(&dir)? else {
      return Ok(false);
    };
    let fresh = self.v2_cell.set(v2).is_ok();
    if fresh {
      self.forget_trusted();
      let _ = self.trust();
    }
    Ok(fresh)
  }

  /// This node's v2 node ID, once it pinned a fleet.
  pub fn node_id(&self) -> Option<NodeId> {
    self.v2().map(|v| v.id.node)
  }

  /// This node's v2 identity, once it pinned a fleet.
  pub fn identity(&self) -> Option<&Identity> {
    self.v2().map(|v| &v.id)
  }

  /// The frozen legacy list, once a fleet is pinned.
  pub fn legacy(&self) -> Option<Legacy> {
    self.v2().map(V2::legacy)
  }

  /// Turns `/1` off for good (`stitch fleet legacy disable`).
  pub fn disable_legacy(&self) -> Result<()> {
    let v2 = self.v2().ok_or_else(no_pin)?;
    v2.update_legacy(|l| !std::mem::replace(&mut l.disabled, true));
    Ok(())
  }

  /// Statements verified so far, kept in `identity/verified/`.
  pub fn verified_len(&self) -> usize {
    self
      .v2()
      .map_or(0, |v| v.store.lock().expect("store lock").len())
  }

  /// What this node's own statements decide (`None`: no fleet pinned),
  /// read afresh at most every few seconds, one refresh at a time (a
  /// caller arriving during one waits for it and shares it). Blocking: it
  /// reads the index.
  pub fn trust(&self) -> Option<Arc<Trust>> {
    let v2 = self.v2()?;
    if let Some(t) = v2.fresh() {
      return Some(t);
    }
    let _one = v2.refreshing.lock().expect("refresh lock");
    if let Some(t) = v2.fresh() {
      return Some(t);
    }
    let pin = v2.id.pin;
    let read = {
      let mut store = v2.store.lock().expect("store lock");
      verified::refresh(self, &pin, &mut store, &v2.cache, &v2.limits)
    };
    let trust = match read {
      Ok(Ok(ingested)) => {
        let roster = {
          let mut cache = v2.cache.lock().expect("cache lock");
          trust::evaluate_with(&pin, &ingested.statements, &mut cache, &Limits::LOCAL)
        };
        Trust { ingested, roster }
      }
      Ok(Err(o)) => Trust {
        ingested: Ingested::default(),
        roster: Err(o),
      },
      Err(e) => {
        eprintln!("trust: reading the trust records: {e}");
        return None;
      }
    };
    match &trust.roster {
      Err(o) => eprintln!("trust: {o}: nobody is let in on stitch/node/2 or stitch/screen/2"),
      Ok(roster) => self.mark_upgraded(roster),
    }
    self.shrink_legacy();
    let trust = Arc::new(trust);
    *v2.local.lock().expect("trust lock") = Some((Instant::now(), trust.clone()));
    Some(trust)
  }

  /// Every node with access in `roster` is upgraded for this one (design
  /// §7, step 5): its legacy endpoint and route endpoints are refused on
  /// `/1` from now on, saved at once.
  fn mark_upgraded(&self, roster: &Roster) {
    let Some(v2) = self.v2() else { return };
    let me = v2.id.node;
    v2.update_legacy(|l| {
      let mut changed = false;
      for (n, m) in roster.access.iter().filter(|(n, _)| **n != me) {
        let endpoints: Vec<String> = m
          .legacy_endpoint
          .iter()
          .chain(roster.routes.get(n).map(|r| &r.endpoint))
          .filter_map(endpoint_string)
          .collect();
        changed |= l.upgrade(&n.to_string(), &endpoints);
      }
      changed
    });
  }

  /// A frozen peer no longer among the v1 peers trusted (a v1 `revoke`,
  /// removed from the local list) leaves the legacy list for good.
  fn shrink_legacy(&self) {
    let Some(v2) = self.v2() else { return };
    // The trust records' read just indexed the home workspace.
    let Ok(v1) = self.v1_peers_with(false) else {
      return;
    };
    let ids: std::collections::BTreeSet<String> = v1.into_iter().map(|p| p.id).collect();
    v2.update_legacy(|l| l.shrink_to(&ids));
  }

  /// The node an endpoint ID routes to (its latest route, else the legacy
  /// endpoint its admission names), among those with access. Only for
  /// dialing: access is never judged by it. Blocking.
  pub fn node_for_endpoint(&self, endpoint: &EndpointId) -> Option<NodeId> {
    let trust = self.trust()?;
    let roster = trust.roster.as_ref().ok()?;
    let e = *endpoint.as_bytes();
    let me = self.node_id()?;
    roster
      .routes
      .iter()
      .find(|(n, r)| r.endpoint == e && roster.access.contains_key(n))
      .map(|(n, _)| *n)
      .or_else(|| {
        roster
          .access
          .iter()
          .find(|(_, m)| m.legacy_endpoint == Some(e))
          .map(|(n, _)| *n)
      })
      .filter(|n| *n != me)
  }

  /// The roster a handshake judges by: this node's ingested statements,
  /// those it set aside as pending, the revocations of its store signed by
  /// admins of entries only the peer carries, and what the peer carried,
  /// ingested together, never kept. Its signature checks go to a scratch
  /// cache (returned: the caller gives the node's cache its successes once
  /// the handshake succeeded). Blocking.
  pub(crate) fn handshake_roster(
    &self,
    trust: &Trust,
    carried: &[Signed],
  ) -> Result<(Roster, Cache)> {
    let v2 = self.v2().ok_or_else(no_pin)?;
    let pin = v2.id.pin;
    let mut scratch = Cache::scratch(v2.cache.clone(), HANDSHAKE_SCRATCH);
    let held: std::collections::HashSet<Hash> =
      trust.ingested.statements.iter().map(Signed::hash).collect();
    let new_entries: Vec<Signed> = carried
      .iter()
      .filter(|s| s.kind == trust::Kind::Authority && !held.contains(&s.hash()))
      .cloned()
      .collect();
    let extra = if new_entries.is_empty() {
      Vec::new()
    } else {
      let known = verified::bundles(&pin, &trust.ingested.statements);
      let mut signers = verified::bundles(&pin, &new_entries);
      signers.retain(|k, _| !known.contains_key(k));
      if signers.is_empty() {
        Vec::new()
      } else {
        let r = verified::revocations_by(self, &pin, &signers, &mut scratch)?;
        if r.len() > MAX_EXTRA_REVOCATIONS {
          return Err(Error::Protocol("too many revocations to judge".into()));
        }
        r
      }
    };
    let more = MAX_PAGES * Limits::HANDSHAKE.statements + extra.len();
    let more_bytes =
      MAX_PAGES * Limits::HANDSHAKE.bytes + extra.iter().map(Signed::size).sum::<usize>();
    let ingest_limits = IngestLimits {
      records: v2.limits.records + more,
      bytes: v2.limits.bytes + more_bytes,
      // One more: the peer may carry a body held here pending.
      pending_variants: v2.limits.pending_variants + 1,
    };
    let eval_limits = Limits {
      statements: Limits::LOCAL.statements + more,
      bytes: Limits::LOCAL.bytes + more_bytes,
      ..Limits::LOCAL
    };
    let all = trust
      .ingested
      .statements
      .iter()
      .chain(&trust.ingested.pending)
      .chain(&extra)
      .chain(carried);
    let ingested = trust::ingest_signed(&pin, all, &mut scratch, &ingest_limits)
      .map_err(|o| Error::Protocol(o.to_string()))?;
    let roster = trust::evaluate_with(&pin, &ingested.statements, &mut scratch, &eval_limits)
      .map_err(|o| Error::Protocol(o.to_string()))?;
    Ok((roster, scratch))
  }

  /// A handshake succeeded: its signature checks join the node's cache.
  pub(crate) fn keep_checks(&self, scratch: Cache) {
    if let Some(v2) = self.v2() {
      v2.cache.lock().expect("cache lock").absorb(scratch);
    }
  }
}

pub(crate) fn no_pin() -> Error {
  Error::Config("no fleet pinned".into())
}

/// A peer that authenticated.
#[derive(Clone, Debug)]
pub struct Authed {
  pub node: NodeId,
  pub name: String,
  /// The bundle it authenticated with.
  pub key: KeyId,
  /// Statements it carried, and in how many pages.
  pub carried: usize,
  pub pages: usize,
  /// What it carried, kept with the connection (never in the node's own
  /// set): its access is judged again on them when the roster changes.
  pub(crate) statements: Arc<Vec<Signed>>,
}

#[derive(Debug, Serialize, Deserialize)]
enum AuthMsg {
  Hello {
    version: u32,
    fleet: FleetId,
    genesis: Hash,
    from: NodeId,
    to: NodeId,
    key: KeyId,
    /// The authority entries the sender holds (else its heads).
    holds: Vec<Hash>,
  },
  Chain {
    statements: Vec<Signed>,
    more: bool,
  },
  Proof {
    sig: DualSignature,
  },
  Refused {
    reason: String,
  },
}

/// The negotiated key exchange group of a connection.
pub fn negotiated_group(conn: &Connection) -> Option<rustls::NamedGroup> {
  conn
    .handshake_data()?
    .downcast::<noq_proto::crypto::rustls::HandshakeData>()
    .ok()?
    .negotiated_key_exchange_group
}

/// The hybrid key exchange is required on `/2`: anything else is closed.
pub(crate) fn require_hybrid(conn: &Connection) -> Result<()> {
  match negotiated_group(conn) {
    Some(g) if g == REQUIRED_GROUP => Ok(()),
    other => {
      conn.close(3u32.into(), b"hybrid key exchange required");
      Err(Error::Refused(format!(
        "hybrid key exchange required, negotiated {other:?}"
      )))
    }
  }
}

fn exported(conn: &Connection, alpn: &[u8]) -> Result<[u8; 64]> {
  let mut e = [0u8; 64];
  conn
    .export_keying_material(&mut e, EXPORTER, alpn)
    .map_err(|e| Error::Protocol(format!("exporter: {e:?}")))?;
  Ok(e)
}

/// What a proof signs: every field length-prefixed.
#[allow(clippy::too_many_arguments)]
fn transcript(
  role: &str,
  alpn: &[u8],
  fleet: &FleetId,
  initiator: &NodeId,
  responder: &NodeId,
  keys: (&KeyId, &KeyId),
  endpoints: (&EndpointId, &EndpointId),
  exporter: &[u8; 64],
  hellos: &blake3::Hash,
  before: Option<&DualSignature>,
) -> Vec<u8> {
  let mut t = Vec::new();
  let mut put = |b: &[u8]| {
    t.extend_from_slice(&(b.len() as u32).to_be_bytes());
    t.extend_from_slice(b);
  };
  put(DOMAIN.as_bytes());
  put(alpn);
  put(&AUTH_VERSION.to_be_bytes());
  put(&fleet.0);
  put(role.as_bytes());
  put(&initiator.0);
  put(&responder.0);
  put(&keys.0.0);
  put(&keys.1.0);
  put(endpoints.0.as_bytes());
  put(endpoints.1.as_bytes());
  put(exporter);
  put(hellos.as_bytes());
  if let Some(sig) = before {
    put(&sig.ed25519);
    put(&sig.ml_dsa_65);
  }
  t
}

async fn send(s: &mut SendStream, m: &AuthMsg) -> Result<()> {
  let bytes = postcard::to_stdvec(m).map_err(|e| Error::Protocol(e.to_string()))?;
  if bytes.len() > MAX_AUTH_FRAME {
    return Err(Error::Protocol("authentication frame too large".into()));
  }
  s.write_all(&(bytes.len() as u32).to_be_bytes())
    .await
    .map_err(Error::net)?;
  s.write_all(&bytes).await.map_err(Error::net)
}

async fn recv(r: &mut RecvStream) -> Result<(AuthMsg, Vec<u8>)> {
  let mut len = [0u8; 4];
  r.read_exact(&mut len).await.map_err(Error::net)?;
  let len = u32::from_be_bytes(len) as usize;
  if len > MAX_AUTH_FRAME {
    return Err(Error::Protocol(format!(
      "authentication frame of {len} bytes"
    )));
  }
  let mut buf = vec![0u8; len];
  r.read_exact(&mut buf).await.map_err(Error::net)?;
  let m = postcard::from_bytes(&buf).map_err(|e| Error::Protocol(e.to_string()))?;
  Ok((m, buf))
}

/// The entries a node says it holds.
fn holds(trust: &Trust) -> Vec<Hash> {
  let all = trust::entries_held(&trust.ingested.statements);
  if all.len() <= MAX_HOLDS {
    return all.into_iter().collect();
  }
  match &trust.roster {
    Ok(r) => r.heads.iter().copied().take(MAX_HOLDS).collect(),
    Err(_) => Vec::new(),
  }
}

/// Sends what this node carries to a peer holding `peer_holds`, in pages.
async fn send_chain(
  s: &mut SendStream,
  trust: &Trust,
  me: &NodeId,
  peer_holds: &[Hash],
) -> Result<()> {
  let statements = match &trust.roster {
    Ok(roster) => {
      let holds: BTreeSet<Hash> = peer_holds.iter().copied().collect();
      trust::carry(&trust.ingested.statements, roster, me, &holds)
    }
    Err(_) => Vec::new(),
  };
  let pages = trust::pages(statements, &Limits::HANDSHAKE)
    .filter(|p| p.len() <= MAX_PAGES)
    .ok_or_else(|| Error::Protocol("this node's chain is too long to carry".into()))?;
  if pages.is_empty() {
    return send(
      s,
      &AuthMsg::Chain {
        statements: vec![],
        more: false,
      },
    )
    .await;
  }
  let n = pages.len();
  for (i, statements) in pages.into_iter().enumerate() {
    send(
      s,
      &AuthMsg::Chain {
        statements,
        more: i + 1 < n,
      },
    )
    .await?;
  }
  Ok(())
}

/// What the peer carries, page by page, each within `Limits::HANDSHAKE`,
/// one signature a body over all of them, `MAX_PAGES` at most.
async fn recv_chain(r: &mut RecvStream) -> Result<(Vec<Signed>, usize)> {
  let mut carried: Vec<Signed> = Vec::new();
  let mut seen: HashMap<Hash, usize> = HashMap::new();
  let mut pages = 0;
  loop {
    match recv(r).await?.0 {
      AuthMsg::Chain { statements, more } => {
        pages += 1;
        if pages > MAX_PAGES {
          return Err(Error::Protocol("too many pages of statements".into()));
        }
        Limits::HANDSHAKE
          .check(&statements)
          .map_err(|o| Error::Protocol(format!("carried: {o}")))?;
        for s in statements {
          let h = s.hash();
          match seen.get(&h) {
            Some(&i) if carried[i] == s => continue,
            Some(_) => return Err(Error::Protocol(format!("carried {h} twice"))),
            None => {
              seen.insert(h, carried.len());
              carried.push(s);
            }
          }
        }
        if !more {
          return Ok((carried, pages));
        }
      }
      AuthMsg::Refused { reason } => return Err(Error::Refused(reason)),
      _ => return Err(Error::Protocol("expected Chain".into())),
    }
  }
}

/// Whether `node` has access in `roster` with `key`: its name.
fn admitted(roster: &Roster, node: &NodeId, key: &KeyId) -> Option<String> {
  roster
    .access
    .get(node)
    .filter(|m| m.key == *key)
    .map(|m| m.name.clone())
}

fn well_sized(sig: &DualSignature) -> bool {
  sig.ed25519.len() == 64 && sig.ml_dsa_65.len() == trust::ML_DSA_65_SIGNATURE
}

/// Refuses the peer: says why (only "not admitted" to it), and closes.
async fn refuse(conn: &Connection, s: &mut SendStream, reason: &str) {
  let _ = send(
    s,
    &AuthMsg::Refused {
      reason: reason.into(),
    },
  )
  .await;
  let _ = s.finish();
  let _ = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
  conn.close(1u32.into(), reason.as_bytes());
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
  tokio::task::spawn_blocking(f).await.map_err(Error::net)
}

/// The initiator's side: authenticates `to` on `conn` (just dialed on
/// `alpn`) and is authenticated by it. `local` is this node's endpoint.
pub(crate) async fn initiate(
  state: &Arc<NodeState>,
  conn: &Connection,
  alpn: &[u8],
  local: EndpointId,
  to: NodeId,
) -> Result<Authed> {
  let r = tokio::time::timeout(HANDSHAKE_TIME, initiate_inner(state, conn, alpn, local, to))
    .await
    .unwrap_or_else(|_| Err(Error::Net("authentication timed out".into())));
  if r.is_err() {
    conn.close(1u32.into(), b"authentication failed");
  }
  r
}

async fn initiate_inner(
  state: &Arc<NodeState>,
  conn: &Connection,
  alpn: &[u8],
  local: EndpointId,
  to: NodeId,
) -> Result<Authed> {
  let v2 = state.v2().ok_or_else(no_pin)?;
  require_hybrid(conn)?;
  let e = exported(conn, alpn)?;
  let st = state.clone();
  let trust = blocking(move || st.trust())
    .await?
    .ok_or_else(|| Error::Config("trust unreadable".into()))?;
  let me = v2.id.node;
  let my_key = v2.id.secret.key_id();
  let (mut s, mut r) = conn.open_bi().await.map_err(Error::net)?;
  let hello = AuthMsg::Hello {
    version: AUTH_VERSION,
    fleet: v2.id.pin.fleet,
    genesis: v2.id.pin.genesis,
    from: me,
    to,
    key: my_key,
    holds: holds(&trust),
  };
  let hello_bytes = postcard::to_stdvec(&hello).map_err(|e| Error::Protocol(e.to_string()))?;
  send(&mut s, &hello).await?;
  let (their_hello, their_bytes) = recv(&mut r).await?;
  let (their_key, their_holds) = match their_hello {
    AuthMsg::Hello {
      version,
      fleet,
      genesis,
      from,
      to: them_to,
      key,
      holds,
    } => {
      if version != AUTH_VERSION
        || fleet != v2.id.pin.fleet
        || genesis != v2.id.pin.genesis
        || from != to
        || them_to != me
      {
        return Err(Error::Refused("the peer is not the node dialed".into()));
      }
      (key, holds)
    }
    AuthMsg::Refused { reason } => return Err(Error::Refused(reason)),
    _ => return Err(Error::Protocol("expected Hello".into())),
  };
  send_chain(&mut s, &trust, &me, &their_holds).await?;
  let (carried, pages) = recv_chain(&mut r).await?;
  let n = carried.len();
  let carried = Arc::new(carried);
  let (st, tr, c) = (state.clone(), trust.clone(), carried.clone());
  let (roster, checks) = blocking(move || st.handshake_roster(&tr, &c)).await??;
  let name = admitted(&roster, &to, &their_key)
    .ok_or_else(|| Error::Refused("the peer is not admitted".into()))?;
  let bundle = roster.access[&to].bundle.clone();
  let hellos = {
    let mut h = blake3::Hasher::new();
    h.update(&hello_bytes);
    h.update(&their_bytes);
    h.finalize()
  };
  let remote = conn.remote_id();
  let t_i = transcript(
    "initiator",
    alpn,
    &v2.id.pin.fleet,
    &me,
    &to,
    (&my_key, &their_key),
    (&local, &remote),
    &e,
    &hellos,
    None,
  );
  let my_sig = v2.id.secret.sign(DOMAIN, &t_i);
  send(
    &mut s,
    &AuthMsg::Proof {
      sig: my_sig.clone(),
    },
  )
  .await?;
  let sig = match recv(&mut r).await?.0 {
    AuthMsg::Proof { sig } => sig,
    AuthMsg::Refused { reason } => return Err(Error::Refused(reason)),
    _ => return Err(Error::Protocol("expected Proof".into())),
  };
  let t_r = transcript(
    "responder",
    alpn,
    &v2.id.pin.fleet,
    &me,
    &to,
    (&my_key, &their_key),
    (&local, &remote),
    &e,
    &hellos,
    Some(&my_sig),
  );
  if !well_sized(&sig) || !bundle.verify(DOMAIN, &t_r, &sig) {
    return Err(Error::Refused("the peer's proof does not verify".into()));
  }
  let _ = s.finish();
  state.keep_checks(checks);
  Ok(Authed {
    node: to,
    name,
    key: their_key,
    carried: n,
    pages,
    statements: carried,
  })
}

/// The responder's side, on a connection accepted on `alpn`: nothing else
/// on it is served before this passes, and a stream opened beside the
/// authentication's closes the connection.
pub(crate) async fn respond(
  state: &Arc<NodeState>,
  conn: &Connection,
  alpn: &[u8],
  local: EndpointId,
) -> Result<Authed> {
  let Some(v2) = state.v2() else {
    conn.close(1u32.into(), b"no fleet pinned");
    return Err(no_pin());
  };
  let remote = conn.remote_id();
  if v2.throttled(&remote) {
    conn.close(1u32.into(), b"too many attempts");
    return Err(Error::Refused("too many attempts".into()));
  }
  // The global cap on handshakes in progress, before anything costs.
  let Some(_permit) = v2.admit_handshake() else {
    conn.close(1u32.into(), b"busy");
    return Err(Error::Refused(
      "busy: too many handshakes in progress".into(),
    ));
  };
  if let Err(e) = require_hybrid(conn) {
    v2.failed(&remote);
    return Err(e);
  }
  let r = tokio::time::timeout(HANDSHAKE_TIME, async {
    let (s, r) = conn.accept_bi().await.map_err(Error::net)?;
    // Until the initiator's proof is checked, a stream beside this one
    // closes the connection; it opens the next only once it has this
    // node's proof, sent after.
    let (authed, mut s, proof, checks) = tokio::select! {
      r = respond_inner(state, conn, alpn, local, s, r) => r?,
      _ = conn.accept_bi() => {
        return Err(Error::Protocol("a stream opened before authentication".into()))
      }
      _ = conn.accept_uni() => {
        return Err(Error::Protocol("a stream opened before authentication".into()))
      }
    };
    send(&mut s, &AuthMsg::Proof { sig: proof }).await?;
    let _ = s.finish();
    state.keep_checks(checks);
    Ok(authed)
  })
  .await
  .unwrap_or_else(|_| Err(Error::Net("authentication timed out".into())));
  if let Err(e) = &r {
    v2.failed(&remote);
    if !matches!(e, Error::Refused(_)) {
      conn.close(1u32.into(), b"not admitted");
    }
  }
  r
}

async fn respond_inner(
  state: &Arc<NodeState>,
  conn: &Connection,
  alpn: &[u8],
  local: EndpointId,
  mut s: SendStream,
  mut r: RecvStream,
) -> Result<(Authed, SendStream, DualSignature, Cache)> {
  let v2 = state.v2().ok_or_else(no_pin)?;
  let e = exported(conn, alpn)?;
  let me = v2.id.node;
  let my_key = v2.id.secret.key_id();
  let (hello, hello_bytes) = recv(&mut r).await?;
  let AuthMsg::Hello {
    version,
    fleet,
    genesis,
    from,
    to,
    key: their_key,
    holds: their_holds,
  } = hello
  else {
    return Err(Error::Protocol("expected Hello".into()));
  };
  if version != AUTH_VERSION || fleet != v2.id.pin.fleet || genesis != v2.id.pin.genesis || to != me
  {
    refuse(conn, &mut s, "not admitted").await;
    return Err(Error::Refused(format!(
      "{from}: another fleet, version or node"
    )));
  }
  let st = state.clone();
  let trust = blocking(move || st.trust())
    .await?
    .ok_or_else(|| Error::Config("trust unreadable".into()))?;
  let mine = AuthMsg::Hello {
    version: AUTH_VERSION,
    fleet: v2.id.pin.fleet,
    genesis: v2.id.pin.genesis,
    from: me,
    to: from,
    key: my_key,
    holds: holds(&trust),
  };
  let mine_bytes = postcard::to_stdvec(&mine).map_err(|e| Error::Protocol(e.to_string()))?;
  send(&mut s, &mine).await?;
  let (carried, pages) = recv_chain(&mut r).await?;
  let n = carried.len();
  let carried = Arc::new(carried);
  let (st, tr, c) = (state.clone(), trust.clone(), carried.clone());
  let (roster, checks) = blocking(move || st.handshake_roster(&tr, &c)).await??;
  let Some(name) = admitted(&roster, &from, &their_key) else {
    refuse(conn, &mut s, "not admitted").await;
    return Err(Error::Refused(format!("{from}: not admitted")));
  };
  let bundle = roster.access[&from].bundle.clone();
  send_chain(&mut s, &trust, &me, &their_holds).await?;
  let sig = match recv(&mut r).await?.0 {
    AuthMsg::Proof { sig } => sig,
    _ => return Err(Error::Protocol("expected Proof".into())),
  };
  let hellos = {
    let mut h = blake3::Hasher::new();
    h.update(&hello_bytes);
    h.update(&mine_bytes);
    h.finalize()
  };
  let t_i = transcript(
    "initiator",
    alpn,
    &v2.id.pin.fleet,
    &from,
    &me,
    (&their_key, &my_key),
    (&conn.remote_id(), &local),
    &e,
    &hellos,
    None,
  );
  if !well_sized(&sig) || !bundle.verify(DOMAIN, &t_i, &sig) {
    refuse(conn, &mut s, "not admitted").await;
    return Err(Error::Refused(format!("{from}: its proof does not verify")));
  }
  let t_r = transcript(
    "responder",
    alpn,
    &v2.id.pin.fleet,
    &from,
    &me,
    (&their_key, &my_key),
    (&conn.remote_id(), &local),
    &e,
    &hellos,
    Some(&sig),
  );
  let proof = v2.id.secret.sign(DOMAIN, &t_r);
  Ok((
    Authed {
      node: from,
      name,
      key: their_key,
      carried: n,
      pages,
      statements: carried,
    },
    s,
    proof,
    checks,
  ))
}

#[cfg(test)]
pub(crate) mod tests;
