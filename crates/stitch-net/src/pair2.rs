//! `stitch/pair/2` (design §2.6, Peer identity v2 §5): enrollment that
//! survives a man in the middle holding the inviter's TLS key.
//!
//! - **Ticket** `STITCH2…`: the inviter's endpoint and addresses, its node
//!   ID, the genesis hash and a 256-bit one-time secret. The secret never
//!   crosses the wire, not even encrypted: it keys HMAC-SHA-256 tags
//!   (`k = HKDF-SHA-256(secret, "stitch/pair/2")`).
//! - **Hybrid key exchange required**, read from the connection.
//! - **Bound to the TLS session:** `E` from `EXPORTER-stitch-pair-2` (the
//!   ALPN as context); the transcript `T` binds the ALPN, `E`, the genesis,
//!   both roles, the inviter's node and bundle, the joiner's bundle and
//!   both endpoints. A relay terminates two sessions with two `E`s.
//! - **The inviter proves first:** its chain (it is in `A*`), `tag_I` and
//!   its bundle's signature over `T`; the joiner checks all of it before it
//!   sends anything but its public keys. Then the joiner's request with
//!   `tag_J` and its signature (it holds the bundle it asks admission for).
//! - The inviter consumes the invitation, signs the admission (never admin:
//!   that is an authority entry), writes its `peer` record and answers with
//!   every statement it holds, so the joiner reaches any node at once, the
//!   inviter offline or not.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, KeyInit, Mac};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{EndpointAddr, EndpointId, PublicKey};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::auth::require_hybrid;
use crate::fleet::{self, Local, Welcome};
use crate::link::{Net, refusal};
use crate::node::{Event, NodeState};
use crate::trust::{self, DualSignature, FleetPin, Hash, KeyBundle, KeyId, NodeId, Reason, Signed};
use crate::{Error, Peer, Result};

pub const PAIR_ALPN_2: &[u8] = b"stitch/pair/2";
const VERSION: u32 = 2;
const TICKET_PREFIX: &str = "STITCH2";
const EXPORTER: &[u8] = b"EXPORTER-stitch-pair-2";
const DOMAIN: &str = "stitch/pair/2";
/// Failed proofs an invitation survives before it is withdrawn.
const MAX_ATTEMPTS: u32 = 5;
/// The whole exchange's time.
const PAIR_TIME: Duration = Duration::from_secs(20);
/// A frame, at most (a welcome carries the fleet's statements).
const MAX_PAIR_FRAME: usize = 8 << 20;
/// The inviter's proof, at most: its chain only (the entries to its
/// admission, that admission, its route).
const MAX_PROOF_FRAME: usize = 1 << 20;
/// The joiner's first frame, at most (public keys only).
const MAX_HELLO: usize = 8 << 10;

/// What a new node needs to enroll: whom to reach, where, under which
/// genesis, and the secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket2 {
  pub id: [u8; 32],
  pub addrs: Vec<SocketAddr>,
  pub inviter: NodeId,
  pub genesis: Hash,
  pub secret: [u8; 32],
}

impl Ticket2 {
  pub fn endpoint_id(&self) -> Result<EndpointId> {
    PublicKey::from_bytes(&self.id)
      .map_err(|e| Error::Config(format!("ticket: bad endpoint ID: {e}")))
  }

  pub fn addr(&self) -> Result<EndpointAddr> {
    let mut addr = EndpointAddr::new(self.endpoint_id()?);
    for a in &self.addrs {
      addr = addr.with_ip_addr(*a);
    }
    Ok(addr)
  }
}

impl std::fmt::Display for Ticket2 {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let bytes = postcard::to_stdvec(self).expect("a ticket serializes");
    write!(f, "{TICKET_PREFIX}{}", BASE32_NOPAD.encode(&bytes))
  }
}

impl std::str::FromStr for Ticket2 {
  type Err = Error;
  fn from_str(s: &str) -> Result<Self> {
    let s = s.trim().to_ascii_uppercase();
    let body = s
      .strip_prefix(TICKET_PREFIX)
      .ok_or_else(|| Error::Config("not a STITCH2 pairing ticket".into()))?;
    let bytes = BASE32_NOPAD
      .decode(body.as_bytes())
      .map_err(|e| Error::Config(format!("ticket: {e}")))?;
    postcard::from_bytes(&bytes).map_err(|e| Error::Config(format!("ticket: {e}")))
  }
}

pub(crate) struct Invitation2 {
  /// Which invitation this is: a handshake is bound to the one whose
  /// secret it was served with, and only that one can be taken by it.
  generation: u64,
  secret: [u8; 32],
  expires: Instant,
  failures: u32,
  /// `--existing <name>`: a device of the frozen legacy list (or one that
  /// lost its bundle) enrolling under its own name.
  existing: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
enum Msg {
  Hello {
    version: u32,
    bundle: KeyBundle,
  },
  InviterProof {
    statements: Vec<Signed>,
    tag: [u8; 32],
    sig: DualSignature,
  },
  JoinRequest {
    name: String,
    node: NodeId,
    legacy_endpoint: Option<[u8; 32]>,
    tag: [u8; 32],
    sig: DualSignature,
  },
  Welcome {
    welcome: Welcome,
    peers: Vec<(String, String, Vec<SocketAddr>)>,
  },
  Refused {
    reason: String,
  },
}

async fn send(s: &mut SendStream, m: &Msg) -> Result<()> {
  let bytes = postcard::to_stdvec(m).map_err(|e| Error::Protocol(e.to_string()))?;
  let max = match m {
    Msg::InviterProof { .. } => MAX_PROOF_FRAME,
    _ => MAX_PAIR_FRAME,
  };
  if bytes.len() > max {
    return Err(Error::Protocol("pairing frame too large".into()));
  }
  s.write_all(&(bytes.len() as u32).to_be_bytes())
    .await
    .map_err(Error::net)?;
  s.write_all(&bytes).await.map_err(Error::net)
}

async fn recv(r: &mut RecvStream, max: usize) -> Result<Msg> {
  let mut len = [0u8; 4];
  r.read_exact(&mut len).await.map_err(Error::net)?;
  let len = u32::from_be_bytes(len) as usize;
  if len > max {
    return Err(Error::Protocol(format!("pairing frame of {len} bytes")));
  }
  let mut buf = vec![0u8; len];
  r.read_exact(&mut buf).await.map_err(Error::net)?;
  postcard::from_bytes(&buf).map_err(|e| Error::Protocol(e.to_string()))
}

fn exported(conn: &Connection) -> Result<[u8; 64]> {
  let mut e = [0u8; 64];
  conn
    .export_keying_material(&mut e, EXPORTER, PAIR_ALPN_2)
    .map_err(|e| Error::Protocol(format!("exporter: {e:?}")))?;
  Ok(e)
}

/// `T`: every field length-prefixed, hashed.
fn transcript(
  e: &[u8; 64],
  genesis: &Hash,
  inviter: &NodeId,
  inviter_key: &KeyId,
  joiner_key: &KeyId,
  inviter_endpoint: &EndpointId,
  joiner_endpoint: &EndpointId,
) -> [u8; 32] {
  let mut h = blake3::Hasher::new_derive_key("stitch/pair/2 transcript");
  let mut put = |b: &[u8]| {
    h.update(&(b.len() as u32).to_be_bytes());
    h.update(b);
  };
  put(DOMAIN.as_bytes());
  put(PAIR_ALPN_2);
  put(e);
  put(&genesis.0);
  put(&inviter.0);
  put(&inviter_key.0);
  put(&joiner_key.0);
  put(inviter_endpoint.as_bytes());
  put(joiner_endpoint.as_bytes());
  *h.finalize().as_bytes()
}

fn key_of(secret: &[u8; 32]) -> [u8; 32] {
  let hk = hkdf::Hkdf::<Sha256>::new(None, secret);
  let mut k = [0u8; 32];
  hk.expand(DOMAIN.as_bytes(), &mut k)
    .expect("32 bytes is a valid HKDF length");
  k
}

fn mac(k: &[u8; 32], parts: &[&[u8]]) -> Hmac<Sha256> {
  let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(k).expect("any key length");
  for p in parts {
    m.update(p);
  }
  m
}

fn tag(k: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
  mac(k, parts).finalize().into_bytes().into()
}

/// Constant time, by `hmac`'s own verification.
fn tag_ok(k: &[u8; 32], parts: &[&[u8]], got: &[u8; 32]) -> bool {
  mac(k, parts).verify_slice(got).is_ok()
}

fn request_hash(name: &str, node: &NodeId, legacy: &Option<[u8; 32]>) -> [u8; 32] {
  let bytes = postcard::to_stdvec(&(name, node, legacy)).expect("serializes");
  *blake3::hash(&bytes).as_bytes()
}

/// What enrolling gave: the pin, this node's (possibly kept) node ID, the
/// welcome, and the peers the inviter knows with their addresses.
#[derive(Clone, Debug)]
pub struct Enrolled {
  pub pin: FleetPin,
  pub node: NodeId,
  pub inviter: Peer,
  pub home: Option<String>,
  pub peers: Vec<Peer>,
}

impl Net {
  /// Opens a `stitch/pair/2` invitation for `ttl` (only an admin in `A*`
  /// invites) and returns its ticket. `existing`: a v1 device of the
  /// frozen legacy list (or one that lost its bundle) enrolling under its
  /// name, from its own v1 endpoint.
  pub fn invite2(
    &self,
    ttl: Duration,
    existing: Option<String>,
    addrs: Option<Vec<SocketAddr>>,
  ) -> Result<Ticket2> {
    let state = self.state();
    let v2 = state
      .v2
      .as_ref()
      .ok_or_else(|| Error::Config("no fleet pinned: `stitch fleet genesis` first".into()))?;
    let trust = state
      .trust()
      .ok_or_else(|| Error::Config("trust unreadable".into()))?;
    let roster = trust
      .roster
      .as_ref()
      .map_err(|o| Error::Config(o.to_string()))?;
    if !roster.admins.contains_key(&v2.id.secret.key_id()) {
      return Err(Error::Refused("only an admin of the fleet invites".into()));
    }
    let mut secret = [0u8; 32];
    rand::fill(&mut secret);
    *state.invitation2.lock().expect("invitation lock") = Some(Invitation2 {
      generation: rand::random(),
      secret,
      expires: Instant::now() + ttl,
      failures: 0,
      existing,
    });
    let addrs = addrs.unwrap_or_else(|| self.endpoint().addr().ip_addrs().copied().collect());
    Ok(Ticket2 {
      id: *self.endpoint().id().as_bytes(),
      addrs,
      inviter: v2.id.node,
      genesis: v2.id.pin.genesis,
      secret,
    })
  }

  /// Enrolls this (unpinned) node through `ticket` (the joiner's side):
  /// its own node ID and bundle (`identity`, made before), `name`, and its
  /// v1 endpoint as `legacy` for an `--existing` enrollment. On success the
  /// fleet is pinned in `identity`, the legacy list frozen from the v1
  /// peers trusted before, the statements kept, and the inviter's peers
  /// remembered for their addresses. The node must then restart (pinned).
  pub async fn enroll(&self, ticket: &Ticket2, identity: &Path, name: &str) -> Result<Enrolled> {
    let local = Local::load_or_create(identity)?;
    let v1 = {
      let st = self.state().clone();
      tokio::task::spawn_blocking(move || st.v1_peers())
        .await
        .map_err(Error::net)??
    };
    let conn = self
      .endpoint()
      .connect(ticket.addr()?, PAIR_ALPN_2)
      .await
      .map_err(Error::net)?;
    let r = tokio::time::timeout(PAIR_TIME, self.join_inner(&conn, ticket, &local, name))
      .await
      .unwrap_or_else(|_| Err(Error::Net("pairing timed out".into())))
      .map_err(|e| refusal(&conn, e));
    conn.close(0u32.into(), b"done");
    let (welcome, peers) = r?;
    let (pin, node) = fleet::pin_welcome(identity, &local, &welcome, ticket.genesis, &v1)?;
    // This node's route, carried in its handshakes.
    let local = Local::load_or_create(identity)?;
    let route = fleet::route(pin.fleet, &local, self.endpoint().id());
    crate::verified::Store::keep_file(identity, &route)?;
    // Its own admission and route as records in its home workspace (the
    // same repository), so the nodes it syncs with hold them.
    if let (Some(h), Some(want)) = (self.state().home(), &welcome.home)
      && h.repo().as_str() == want
      && let Some(adm) = welcome
        .statements
        .iter()
        .find(|s| s.hash() == welcome.admission)
    {
      fleet::publish_own(self.state(), identity, adm, &route)?;
    }
    let inviter_id = ticket.endpoint_id()?.to_string();
    let own = self.endpoint().id().to_string();
    let mut inviter = Peer {
      name: String::new(),
      id: inviter_id.clone(),
      addrs: ticket.addrs.clone(),
    };
    let mut others = Vec::new();
    for (n, id, addrs) in peers {
      if id == own {
        continue;
      }
      if id == inviter_id {
        inviter.name = n;
      } else {
        others.push(Peer { name: n, id, addrs });
      }
    }
    // Addresses only: the legacy list was frozen before, so these are
    // never v1 peers of this pinned node.
    let remember: Vec<Peer> = std::iter::once(inviter.clone())
      .chain(others.iter().cloned())
      .filter(|p| !p.name.is_empty())
      .collect();
    self.state().remember(remember)?;
    Ok(Enrolled {
      pin,
      node,
      inviter,
      home: welcome.home,
      peers: others,
    })
  }

  #[allow(clippy::type_complexity)]
  async fn join_inner(
    &self,
    conn: &Connection,
    ticket: &Ticket2,
    local: &Local,
    name: &str,
  ) -> Result<(Welcome, Vec<(String, String, Vec<SocketAddr>)>)> {
    require_hybrid(conn)?;
    let e = exported(conn)?;
    let (mut s, mut r) = conn.open_bi().await.map_err(Error::net)?;
    send(
      &mut s,
      &Msg::Hello {
        version: VERSION,
        bundle: local.secret.public().clone(),
      },
    )
    .await?;
    let (statements, tag_i, sig_i) = match recv(&mut r, MAX_PROOF_FRAME).await? {
      Msg::InviterProof {
        statements,
        tag,
        sig,
      } => (statements, tag, sig),
      Msg::Refused { reason } => return Err(Error::Refused(reason)),
      _ => return Err(Error::Protocol("expected InviterProof".into())),
    };
    // The inviter proves first: its chain under the ticket's genesis, it
    // is the ticket's node, its key in `A*`, the tag and its signature.
    let inviter_bundle = check_inviter(ticket, &statements)?;
    let k = key_of(&ticket.secret);
    let t = transcript(
      &e,
      &ticket.genesis,
      &ticket.inviter,
      &inviter_bundle.key_id(),
      &local.secret.key_id(),
      &conn.remote_id(),
      &self.endpoint().id(),
    );
    if !tag_ok(&k, &[b"inviter", &t], &tag_i) {
      return Err(Error::Refused(
        "the inviter does not know the ticket's secret: not the inviter, or a man in the middle"
          .into(),
      ));
    }
    if !inviter_bundle.verify(DOMAIN, &[&t[..], b"inviter"].concat(), &sig_i) {
      return Err(Error::Refused(
        "the inviter's signature does not verify".into(),
      ));
    }
    let legacy = Some(*self.endpoint().id().as_bytes());
    let h = request_hash(name, &local.node, &legacy);
    let tag_j = tag(&k, &[b"joiner", &t, &h]);
    let sig_j = local
      .secret
      .sign(DOMAIN, &[&t[..], b"joiner", &h[..]].concat());
    send(
      &mut s,
      &Msg::JoinRequest {
        name: name.to_owned(),
        node: local.node,
        legacy_endpoint: legacy,
        tag: tag_j,
        sig: sig_j,
      },
    )
    .await?;
    let _ = s.finish();
    match recv(&mut r, MAX_PAIR_FRAME).await? {
      Msg::Welcome { welcome, peers } => Ok((welcome, peers)),
      Msg::Refused { reason } => Err(Error::Refused(reason)),
      _ => Err(Error::Protocol("expected Welcome".into())),
    }
  }
}

/// The inviter's bundle, if its chain makes it an admin in `A*` under the
/// ticket's genesis.
fn check_inviter(ticket: &Ticket2, statements: &[Signed]) -> Result<KeyBundle> {
  let g = statements
    .iter()
    .find(|s| s.hash() == ticket.genesis)
    .ok_or_else(|| Error::Refused("the inviter's chain lacks the ticket's genesis".into()))?;
  let pin = FleetPin::of(g)?;
  let mut cache = trust::Cache::with_capacity(4096);
  let ingested = trust::ingest_signed(&pin, statements, &mut cache, &trust::IngestLimits::STORE)
    .map_err(|o| Error::Refused(o.to_string()))?;
  let roster = trust::evaluate_with(
    &pin,
    &ingested.statements,
    &mut cache,
    &trust::Limits::LOCAL,
  )
  .map_err(|o| Error::Refused(o.to_string()))?;
  let m = roster
    .access
    .get(&ticket.inviter)
    .ok_or_else(|| Error::Refused("the inviter has no access under the genesis".into()))?;
  if !roster.admins.contains_key(&m.key) {
    return Err(Error::Refused("the inviter is not an admin".into()));
  }
  Ok(m.bundle.clone())
}

#[derive(Clone)]
pub(crate) struct Pair2Handler {
  pub(crate) state: Arc<NodeState>,
  pub(crate) id: EndpointId,
}

impl std::fmt::Debug for Pair2Handler {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "Pair2Handler({})", self.state.node)
  }
}

impl ProtocolHandler for Pair2Handler {
  async fn accept(&self, conn: Connection) -> std::result::Result<(), AcceptError> {
    let Some(v2) = self.state.v2.as_ref() else {
      conn.close(1u32.into(), b"no fleet pinned");
      return Ok(());
    };
    if self
      .state
      .invitation2
      .lock()
      .expect("invitation lock")
      .is_none()
    {
      conn.close(1u32.into(), b"not accepting new nodes");
      return Ok(());
    }
    // The global cap on unauthenticated handshakes, shared with `/2`.
    let Some(_permit) = v2.admit_handshake() else {
      conn.close(1u32.into(), b"busy");
      return Ok(());
    };
    if require_hybrid(&conn).is_err() {
      return Ok(());
    }
    let r = tokio::time::timeout(PAIR_TIME, self.serve(&conn))
      .await
      .unwrap_or_else(|_| Err(Error::Net("pairing timed out".into())));
    if let Err(e) = r {
      eprintln!("stitch/pair/2 from {}: {e}", conn.remote_id().fmt_short());
      // The joiner reads the reason sent, then closes; else it is closed.
      let _ = tokio::time::timeout(Duration::from_millis(500), conn.closed()).await;
      let reason = match &e {
        Error::Refused(r) => r.clone(),
        _ => "refused".into(),
      };
      conn.close(1u32.into(), reason.as_bytes());
    } else {
      let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
    }
    Ok(())
  }
}

impl Pair2Handler {
  async fn serve(&self, conn: &Connection) -> Result<()> {
    let state = &self.state;
    let v2 = state.v2.as_ref().ok_or_else(crate::auth::no_pin)?;
    let e = exported(conn)?;
    let (mut s, mut r) = conn.accept_bi().await.map_err(Error::net)?;
    let joiner_bundle = match recv(&mut r, MAX_HELLO).await? {
      Msg::Hello {
        version: VERSION,
        bundle,
      } if bundle.check().is_ok() => bundle,
      _ => return Err(Error::Protocol("expected Hello".into())),
    };
    let st = state.clone();
    let statements = tokio::task::spawn_blocking(move || st.inviter_chain())
      .await
      .map_err(Error::net)??;
    let Some((generation, secret, existing)) = state
      .invitation2
      .lock()
      .expect("invitation lock")
      .as_ref()
      .map(|i| (i.generation, i.secret, i.existing.clone()))
    else {
      return Err(Error::Refused("not accepting new nodes".into()));
    };
    let k = key_of(&secret);
    let t = transcript(
      &e,
      &v2.id.pin.genesis,
      &v2.id.node,
      &v2.id.secret.key_id(),
      &joiner_bundle.key_id(),
      &self.id,
      &conn.remote_id(),
    );
    send(
      &mut s,
      &Msg::InviterProof {
        statements,
        tag: tag(&k, &[b"inviter", &t]),
        sig: v2.id.secret.sign(DOMAIN, &[&t[..], b"inviter"].concat()),
      },
    )
    .await?;
    let (name, node, legacy, tag_j, sig_j) = match recv(&mut r, MAX_HELLO).await? {
      Msg::JoinRequest {
        name,
        node,
        legacy_endpoint,
        tag,
        sig,
      } => (name, node, legacy_endpoint, tag, sig),
      _ => return Err(Error::Protocol("expected JoinRequest".into())),
    };
    let reply = match self
      .admit(
        conn,
        generation,
        existing,
        &k,
        &t,
        &joiner_bundle,
        &name,
        node,
        legacy,
        tag_j,
        sig_j,
      )
      .await
    {
      Ok(m) => m,
      Err(Error::Refused(reason)) => Msg::Refused { reason },
      Err(e) => Msg::Refused {
        reason: e.to_string(),
      },
    };
    let refused = match &reply {
      Msg::Refused { reason } => Some(reason.clone()),
      _ => None,
    };
    send(&mut s, &reply).await?;
    let _ = s.finish();
    match refused {
      Some(reason) => Err(Error::Refused(reason)),
      None => Ok(()),
    }
  }

  #[allow(clippy::too_many_arguments)]
  async fn admit(
    &self,
    conn: &Connection,
    generation: u64,
    existing: Option<String>,
    k: &[u8; 32],
    t: &[u8; 32],
    bundle: &KeyBundle,
    name: &str,
    node: NodeId,
    legacy: Option<[u8; 32]>,
    tag_j: [u8; 32],
    sig_j: DualSignature,
  ) -> Result<Msg> {
    let state = &self.state;
    let h = request_hash(name, &node, &legacy);
    // The tag, against this handshake's own invitation: a wrong one counts
    // a failure against that generation only.
    if !tag_ok(k, &[b"joiner", t, &h], &tag_j) {
      let mut slot = state.invitation2.lock().expect("invitation lock");
      if let Some(inv) = slot.as_mut().filter(|i| i.generation == generation) {
        inv.failures += 1;
        if inv.failures >= MAX_ATTEMPTS {
          *slot = None;
        }
      }
      return Err(Error::Refused("wrong or expired invitation".into()));
    }
    if !bundle.verify(DOMAIN, &[&t[..], b"joiner", &h[..]].concat(), &sig_j) {
      return Err(Error::Refused(
        "the joiner's signature does not verify".into(),
      ));
    }
    let remote = conn.remote_id();
    // The endpoint the joiner says it has is the one it connected from:
    // its admission names it (the cutoff refuses it on `/1` from then on).
    if legacy != Some(*remote.as_bytes()) {
      return Err(Error::Refused(
        "the joiner's endpoint is not the one it connected from".into(),
      ));
    }
    let legacy_list = state.legacy().unwrap_or_default();
    let roster = state
      .trust()
      .and_then(|t| t.roster.clone().ok())
      .ok_or_else(|| Error::Config("no roster".into()))?;
    let taken = roster.access.values().any(|m| m.name == name)
      || legacy_list.peers.iter().any(|p| p.name == name)
      || name == state.node.as_str();
    match &existing {
      Some(want) => {
        if want != name {
          return Err(Error::Refused(format!(
            "this invitation is for `{want}`, not `{name}`"
          )));
        }
        // A device of the frozen list: from its own v1 endpoint, keeping
        // its name. A member re-enrolling (a lost bundle): its name.
        let frozen = legacy_list
          .peers
          .iter()
          .find(|p| p.name == name && !p.removed);
        let member = roster.access.values().any(|m| m.name == name);
        match frozen {
          Some(p) => {
            if p.endpoint != remote.to_string() {
              return Err(Error::Refused(format!(
                "`{name}` must join from its own v1 endpoint"
              )));
            }
          }
          None if member => {}
          None => {
            return Err(Error::Refused(format!(
              "`{name}` is neither on the legacy list nor a member"
            )));
          }
        }
      }
      None if taken => {
        return Err(Error::Refused(format!(
          "the name `{name}` is taken by another node"
        )));
      }
      None => {}
    }
    // A node ID already someone's is never taken from the joiner: only a
    // member re-enrolling under its name keeps one, and `fleet_admit`
    // picks it from the name. Refused before the invitation is consumed,
    // as any refused request.
    let member = roster.access.values().any(|m| m.name == name);
    if !(existing.is_some() && member) && state.node_id_taken(&node) {
      return Err(Error::Refused(
        "that node ID is already another node's: refused".into(),
      ));
    }
    #[cfg(test)]
    {
      let gate = state.pair2_gate.lock().expect("gate lock").clone();
      if let Some((reached, go)) = gate {
        reached.wait().await;
        go.wait().await;
      }
    }
    // Taken exactly once, before anything is signed, under one lock: only
    // if the slot still holds this handshake's own invitation, live (not
    // replaced, withdrawn, expired or taken by another handshake). Its own
    // `existing` is what the admission follows.
    let taken = {
      let mut slot = state.invitation2.lock().expect("invitation lock");
      match slot.as_ref() {
        Some(i) if i.generation == generation && i.expires > Instant::now() => slot.take(),
        _ => None,
      }
    };
    let Some(taken) = taken else {
      return Err(Error::Refused("wrong or expired invitation".into()));
    };
    let existing = taken.existing;
    let (st, n, b) = (state.clone(), name.to_owned(), bundle.clone());
    let direct = crate::seen::paths(conn).2;
    let welcome = tokio::task::spawn_blocking(move || -> Result<Welcome> {
      let (adm, rev) = st.fleet_admit(&n, node, &b, legacy, Reason::Lost, existing.is_some())?;
      st.forget_trusted();
      let mut statements = st.welcome_statements()?;
      for s in std::iter::once(&adm).chain(rev.as_ref()) {
        if !statements.iter().any(|x| x.hash() == s.hash()) {
          statements.push(s.clone());
        }
      }
      Ok(Welcome {
        statements,
        home: st.home().map(|h| h.repo().to_string()),
        admission: adm.hash(),
      })
    })
    .await
    .map_err(Error::net)??;
    // Its addresses, for this node and those it welcomes later.
    let _ = state.remember([Peer {
      name: name.to_owned(),
      id: remote.to_string(),
      addrs: direct,
    }]);
    let st = state.clone();
    let peers = tokio::task::spawn_blocking(move || st.known_peers())
      .await
      .map_err(Error::net)??;
    let mut out: Vec<(String, String, Vec<SocketAddr>)> = peers
      .into_iter()
      .filter(|p| p.id != remote.to_string())
      .map(|p| (p.name, p.id, p.addrs))
      .collect();
    out.push((state.node.to_string(), self.id.to_string(), Vec::new()));
    state.emit(Event::Paired(Peer {
      name: name.to_owned(),
      id: remote.to_string(),
      addrs: Vec::new(),
    }));
    Ok(Msg::Welcome {
      welcome,
      peers: out,
    })
  }
}

/// Tests: connects to `ticket`'s inviter as a joiner that does not hold
/// the secret (a wrong one), sends a `JoinRequest` with a wrong tag, and
/// returns every statement it received and how the exchange ended.
#[cfg(test)]
pub(crate) async fn probe_without_secret(
  ep: &iroh::Endpoint,
  ticket: &Ticket2,
) -> (Vec<Signed>, String) {
  let conn = ep
    .connect(ticket.addr().unwrap(), PAIR_ALPN_2)
    .await
    .unwrap();
  let mut got = Vec::new();
  let end = async {
    let (mut s, mut r) = conn.open_bi().await.map_err(Error::net)?;
    let me = trust::SecretBundle::generate();
    send(
      &mut s,
      &Msg::Hello {
        version: VERSION,
        bundle: me.public().clone(),
      },
    )
    .await?;
    match recv(&mut r, MAX_PAIR_FRAME).await? {
      Msg::InviterProof { statements, .. } => got.extend(statements),
      m => return Ok(format!("{m:?}")),
    }
    send(
      &mut s,
      &Msg::JoinRequest {
        name: "probe".into(),
        node: NodeId::generate(),
        legacy_endpoint: Some(*ep.id().as_bytes()),
        tag: [0; 32],
        sig: me.sign(DOMAIN, b"nothing"),
      },
    )
    .await?;
    match recv(&mut r, MAX_PAIR_FRAME).await? {
      Msg::Welcome { welcome, .. } => {
        got.extend(welcome.statements);
        Ok("welcomed".into())
      }
      m => Ok(format!("{m:?}")),
    }
  }
  .await;
  conn.close(0u32.into(), b"");
  let end = match end {
    Ok(s) => s,
    Err(e) => refusal(&conn, e).to_string(),
  };
  (got, end)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn stitch2_tickets_round_trip() {
    let t = Ticket2 {
      id: *iroh::SecretKey::generate().public().as_bytes(),
      addrs: vec!["192.168.0.20:47123".parse().unwrap()],
      inviter: NodeId([3; 16]),
      genesis: Hash([4; 32]),
      secret: [9; 32],
    };
    let s = t.to_string();
    assert!(s.starts_with("STITCH2"));
    assert_eq!(s.parse::<Ticket2>().unwrap(), t);
    assert!(
      s.parse::<crate::Ticket>().is_err(),
      "a STITCH1 parser refuses it"
    );
    assert!("STITCH1AAAA".parse::<Ticket2>().is_err());
  }

  #[test]
  fn tags_need_the_secret_and_the_session() {
    let k = key_of(&[1; 32]);
    let t = [2; 32];
    let good = tag(&k, &[b"inviter", &t]);
    assert!(tag_ok(&k, &[b"inviter", &t], &good));
    assert!(!tag_ok(&key_of(&[3; 32]), &[b"inviter", &t], &good));
    assert!(!tag_ok(&k, &[b"inviter", &[5; 32]], &good));
    assert!(!tag_ok(&k, &[b"joiner", &t], &good), "roles differ");
  }
}
