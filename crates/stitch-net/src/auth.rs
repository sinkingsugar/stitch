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
use stitch_records::kinds;

use crate::node::NodeState;
use crate::trust::{
  self, Cache, DualSignature, FleetId, FleetPin, Hash, IngestLimits, Ingested, KeyId, Limits,
  MAX_STATEMENT, NodeId, Overflow, Roster, SecretBundle, Signed,
};
use crate::{Error, Result};

/// The node protocol behind v2 authentication (frames inside unchanged:
/// version 3 of `proto`).
pub const NODE_ALPN_2: &[u8] = b"stitch/node/2";
/// Screen streaming behind v2 authentication.
pub const SCREEN_ALPN_2: &[u8] = b"stitch/screen/2";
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
  cache: Mutex<Cache>,
  failures: Mutex<HashMap<EndpointId, (Instant, u32)>>,
  /// The bounds of a read pass (`IngestLimits::STORE`; smaller in tests).
  pub(crate) limits: IngestLimits,
}

/// How long the trust computed is kept before it is read again.
const TRUST_FOR: Duration = Duration::from_secs(5);

/// The record kinds and fields that carry statements, base64.
const FIELDS: &[(&str, &str)] = &[
  (kinds::AUTHORITY, "authority"),
  (kinds::AUTHORITY, "batch"),
  (kinds::PEER, "admission"),
  (kinds::REVOKE, "revocation"),
  (kinds::ROUTE, "route"),
  (kinds::DEVICE, "statement"),
];

impl V2 {
  pub(crate) fn new(id: Identity) -> V2 {
    V2 {
      id,
      local: Mutex::new(None),
      cache: Mutex::new(Cache::default()),
      failures: Mutex::new(HashMap::new()),
      limits: IngestLimits::STORE,
    }
  }

  pub(crate) fn forget(&self) {
    *self.local.lock().expect("trust lock") = None;
  }

  /// Too many failed attempts from `remote` lately.
  fn throttled(&self, remote: &EndpointId) -> bool {
    let f = self.failures.lock().expect("failures lock");
    f.get(remote)
      .is_some_and(|(at, n)| at.elapsed() < Duration::from_secs(60) && *n >= MAX_FAILURES)
  }

  fn failed(&self, remote: &EndpointId) {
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
}

/// Reads this node's raw trust statements: the home workspace's trust
/// records, one row at a time, and the statements kept in the identity
/// directory, within `IngestLimits::STORE` (over them: `Overflow`, the
/// whole pass refused). A value too large to be a statement is never read.
pub(crate) fn read_raw(
  state: &NodeState,
  id: &Identity,
  limits: &IngestLimits,
) -> Result<std::result::Result<Vec<Vec<u8>>, Overflow>> {
  let max_b64 = MAX_STATEMENT.div_ceil(3) * 4;
  let mut raw: Vec<Vec<u8>> = Vec::new();
  let (mut records, mut bytes) = (0usize, 0usize);
  let mut over = None;
  let mut take = |bytes_in: Vec<u8>, over: &mut Option<Overflow>| {
    records += 1;
    bytes += bytes_in.len();
    if records > limits.records {
      *over = Some(Overflow::Statements(limits.records));
      return false;
    }
    if bytes > limits.bytes {
      *over = Some(Overflow::Bytes(limits.bytes));
      return false;
    }
    raw.push(bytes_in);
    true
  };
  if let Some(home) = state.home() {
    let mut index = state.index.lock().expect("index lock");
    index.refresh(&home)?;
    'fields: for (kind, field) in FIELDS {
      let mut stop = false;
      index.each_text_field(home.repo(), kind, field, max_b64, |_, value| {
        // Too large to be a statement, or not base64: junk, not read.
        let Some(bytes) = value.and_then(|v| data_encoding::BASE64.decode(v.as_bytes()).ok())
        else {
          return true;
        };
        stop = !take(bytes, &mut over);
        !stop
      })?;
      if stop {
        break 'fields;
      }
    }
  }
  if over.is_none()
    && let Ok(dir) = std::fs::read_dir(id.statements_dir())
  {
    for entry in dir.flatten() {
      let small = entry
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() as usize <= MAX_STATEMENT);
      if small
        && let Ok(bytes) = std::fs::read(entry.path())
        && !take(bytes, &mut over)
      {
        break;
      }
    }
  }
  Ok(match over {
    Some(o) => Err(o),
    None => Ok(raw),
  })
}

impl NodeState {
  /// Loads Peer identity v2 from `dir` (`<data>/identity`): only a node
  /// that pinned a fleet there speaks `/2`; without the pin it is exactly
  /// as before.
  pub fn with_identity(mut self, dir: &Path) -> Result<Self> {
    if let Some(id) = Identity::load(dir)? {
      self.v2 = Some(V2::new(id));
    }
    Ok(self)
  }

  /// This node's v2 node ID, once it pinned a fleet.
  pub fn node_id(&self) -> Option<NodeId> {
    self.v2.as_ref().map(|v| v.id.node)
  }

  /// This node's v2 identity, once it pinned a fleet.
  pub fn identity(&self) -> Option<&Identity> {
    self.v2.as_ref().map(|v| &v.id)
  }

  /// What this node's own statements decide (`None`: no fleet pinned),
  /// read afresh at most every few seconds. Blocking: it reads the index.
  pub fn trust(&self) -> Option<Arc<Trust>> {
    let v2 = self.v2.as_ref()?;
    if let Some((at, t)) = &*v2.local.lock().expect("trust lock")
      && at.elapsed() < TRUST_FOR
    {
      return Some(t.clone());
    }
    let pin = v2.id.pin;
    let trust = match read_raw(self, &v2.id, &v2.limits) {
      Ok(Ok(raw)) => {
        let mut cache = v2.cache.lock().expect("cache lock");
        match trust::ingest_with(&pin, raw.iter().map(Vec::as_slice), &mut cache, &v2.limits) {
          Ok(ingested) => {
            let roster =
              trust::evaluate_with(&pin, &ingested.statements, &mut cache, &Limits::LOCAL);
            Trust { ingested, roster }
          }
          Err(o) => Trust {
            ingested: Ingested::default(),
            roster: Err(o),
          },
        }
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
    if let Err(o) = &trust.roster {
      eprintln!("trust: {o}: nobody is let in on stitch/node/2 or stitch/screen/2");
    }
    let trust = Arc::new(trust);
    *v2.local.lock().expect("trust lock") = Some((Instant::now(), trust.clone()));
    Some(trust)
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
  /// those it set aside as pending, and what the peer carried, ingested
  /// together (so a revocation held here whose entry only the peer carries
  /// counts), never kept. Blocking.
  pub(crate) fn handshake_roster(&self, trust: &Trust, carried: &[Signed]) -> Result<Roster> {
    let v2 = self.v2.as_ref().ok_or_else(no_pin)?;
    let extra = MAX_PAGES * Limits::HANDSHAKE.statements;
    let extra_bytes = MAX_PAGES * Limits::HANDSHAKE.bytes;
    let ingest_limits = IngestLimits {
      records: v2.limits.records + extra,
      bytes: v2.limits.bytes + extra_bytes,
      // One more: the peer may carry a body held here pending.
      pending_variants: v2.limits.pending_variants + 1,
    };
    let eval_limits = Limits {
      statements: Limits::LOCAL.statements + extra,
      bytes: Limits::LOCAL.bytes + extra_bytes,
      ..Limits::LOCAL
    };
    let mut cache = v2.cache.lock().expect("cache lock");
    let all = trust
      .ingested
      .statements
      .iter()
      .chain(&trust.ingested.pending)
      .chain(carried);
    let ingested = trust::ingest_signed(&v2.id.pin, all, &mut cache, &ingest_limits)
      .map_err(|o| Error::Protocol(o.to_string()))?;
    trust::evaluate_with(&v2.id.pin, &ingested.statements, &mut cache, &eval_limits)
      .map_err(|o| Error::Protocol(o.to_string()))
  }
}

fn no_pin() -> Error {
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
  let v2 = state.v2.as_ref().ok_or_else(no_pin)?;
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
  let roster = blocking(move || st.handshake_roster(&tr, &c)).await??;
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
  let Some(v2) = state.v2.as_ref() else {
    conn.close(1u32.into(), b"no fleet pinned");
    return Err(no_pin());
  };
  let remote = conn.remote_id();
  if v2.throttled(&remote) {
    conn.close(1u32.into(), b"too many attempts");
    return Err(Error::Refused("too many attempts".into()));
  }
  if let Err(e) = require_hybrid(conn) {
    v2.failed(&remote);
    return Err(e);
  }
  let r = tokio::time::timeout(HANDSHAKE_TIME, async {
    let (s, r) = conn.accept_bi().await.map_err(Error::net)?;
    // Until the initiator's proof is checked, a stream beside this one
    // closes the connection; it opens the next only once it has this
    // node's proof, sent after.
    let (authed, mut s, proof) = tokio::select! {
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
) -> Result<(Authed, SendStream, DualSignature)> {
  let v2 = state.v2.as_ref().ok_or_else(no_pin)?;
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
  let roster = blocking(move || st.handshake_roster(&tr, &c)).await??;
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
  ))
}

#[cfg(test)]
mod tests;
