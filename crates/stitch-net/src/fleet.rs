//! The fleet's changes (design §2.6, Peer identity v2 §6 and §7): the
//! genesis and the legacy freeze, admissions (a pairing's, or by a
//! fingerprint read off the device), revocations, admins added and
//! removed with the re-issue, rotations, the pin taken from a welcome, and
//! the fleet's state for `stitch fleet status`. Every statement is signed
//! here with this node's bundle, kept in `identity/verified/` and written
//! as a record into the home workspace, which spreads it.
//!
//! These are the user's actions (§6): the commands that call them refuse
//! from a thread's own process.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use data_encoding::BASE32_NOPAD;
use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use stitch_records::{Author, Draft, kinds};

use crate::auth::{Trust, no_pin};
use crate::legacy::Legacy;
use crate::node::NodeState;
use crate::trust::{
  self, Admin, Admission, Authority, DeviceKey, DualSignature, FleetId, FleetPin, Hash, KeyBundle,
  Kind, NodeId, Reason, Reissue, ReissuedBatch, Revocation, Roster, Route, SecretBundle, Signed,
  Source, VERSION,
};
use crate::verified::Store;
use crate::{Error, Peer, Result};

/// A node's own v2 identity, pinned or not: its node ID and bundle,
/// made on first use (`stitch identity`, before any fleet).
pub struct Local {
  pub node: NodeId,
  pub secret: SecretBundle,
  pub dir: PathBuf,
}

impl Local {
  pub fn load_or_create(dir: &Path) -> Result<Local> {
    Ok(Local {
      node: NodeId::load_or_create(&dir.join("node-id"))?,
      secret: SecretBundle::load_or_create(&dir.join("bundle.key"))?,
      dir: dir.to_owned(),
    })
  }

  /// The bundle's fingerprint, to compare with what an admin reads.
  pub fn fingerprint(&self) -> String {
    self.secret.key_id().fingerprint()
  }
}

/// Milliseconds since the epoch (informational in statements; a route's
/// and a device key's seq).
pub fn now_ms() -> i64 {
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_millis() as i64)
    .unwrap_or(0)
}

/// The kind of a node's sealing-key record (design §2.19).
pub const SEAL_KEY_KIND: &str = "seal-key";

/// The effective registrations, one whole record per node. A `device`
/// with neither token (or a `seal-key` without a key) isn't a registration.
/// Never merge a superseded token back into the current APNs registration.
pub fn active_registrations(
  index: &stitch_store::Index,
  kind: &str,
) -> Result<Vec<stitch_store::IndexedRecord>> {
  let mut records = index.records(Some(kind))?;
  // Index::records orders by (created, id); take the first eligible
  // record per node from the end, then restore chronological order.
  let mut seen = std::collections::BTreeSet::new();
  records.reverse();
  records.retain(|r| {
    let has = |k: &str| r.fields[k].is_string();
    let eligible = match kind {
      kinds::DEVICE => has("token") || has("voip"),
      SEAL_KEY_KIND => has("key"),
      _ => false,
    };
    eligible && seen.insert(r.node.clone())
  });
  records.reverse();
  Ok(records)
}

fn b64(s: &Signed) -> String {
  data_encoding::BASE64.encode(&s.to_bytes())
}

/// Writes statements: kept in `identity/verified/`, and as a record of
/// `kind` with `fields` (each a statement's field, or a plain value) in
/// the home workspace when this node holds one.
fn publish(
  state: &NodeState,
  identity: &Path,
  kind: &str,
  fields: &[(&str, String)],
  statements: &[&Signed],
) -> Result<()> {
  for s in statements {
    Store::keep_file(identity, s)?;
  }
  if let Some(home) = state.home() {
    let mut draft = Draft::new(kind, Author::node(state.node.clone()))?;
    for (k, v) in fields {
      draft = draft.field(k, v.as_str())?;
    }
    home.publish(&state.node, draft)?;
    state.index.lock().expect("index lock").refresh(&home)?;
  }
  state.forget_trusted();
  Ok(())
}

fn publish_admission(state: &NodeState, identity: &Path, s: &Signed) -> Result<()> {
  let a: Admission = s.decode()?;
  publish(
    state,
    identity,
    kinds::PEER,
    &[
      ("name", a.name.clone()),
      ("node", a.node.to_string()),
      ("admission", b64(s)),
    ],
    &[s],
  )
}

fn publish_revocation(state: &NodeState, identity: &Path, s: &Signed) -> Result<()> {
  let r: Revocation = s.decode()?;
  publish(
    state,
    identity,
    kinds::REVOKE,
    &[("node", r.node.to_string()), ("revocation", b64(s))],
    &[s],
  )
}

fn publish_entry(
  state: &NodeState,
  identity: &Path,
  entry: &Signed,
  batch: Option<&Signed>,
) -> Result<()> {
  let mut fields = vec![("authority", b64(entry))];
  let mut all = vec![entry];
  if let Some(b) = batch {
    fields.push(("batch", b64(b)));
    all.push(b);
  }
  publish(state, identity, kinds::AUTHORITY, &fields, &all)
}

fn publish_route(state: &NodeState, identity: &Path, s: &Signed) -> Result<()> {
  let r: Route = s.decode()?;
  publish(
    state,
    identity,
    kinds::ROUTE,
    &[("node", r.node.to_string()), ("route", b64(s))],
    &[s],
  )
}

/// A node just enrolled: its admission and route as records in its home
/// workspace.
pub(crate) fn publish_own(
  state: &NodeState,
  identity: &Path,
  admission: &Signed,
  route: &Signed,
) -> Result<()> {
  publish_admission(state, identity, admission)?;
  publish_route(state, identity, route)
}

/// This node's route: where to dial it, signed by its bundle.
pub fn route(fleet: FleetId, local: &Local, endpoint: EndpointId) -> Signed {
  Signed::sign(
    &local.secret,
    &Route {
      version: VERSION,
      fleet,
      node: local.node,
      key: local.secret.key_id(),
      endpoint: *endpoint.as_bytes(),
      seq: now_ms() as u64,
    },
  )
}

/// A signed `stitch/device/1` key: what a `device` or `seal-key` record
/// carries (`statement`) on a pinned node.
pub fn device_key(fleet: FleetId, node: NodeId, secret: &SecretBundle, x25519: [u8; 32]) -> Signed {
  Signed::sign(
    secret,
    &DeviceKey {
      version: VERSION,
      fleet,
      node,
      key: secret.key_id(),
      x25519,
      seq: now_ms() as u64,
    },
  )
}

/// Makes the fleet on its seed device (design §7, step 2): a fleet ID,
/// the genesis listing this node as its only admin (with the home
/// workspace), this node's admission and route; pins it, and freezes the
/// legacy list from the v1 peers trusted now. Nothing changes for any
/// other node until it enrolls. `replace`: a new genesis over a pinned one
/// (recovery from a stolen admin key, §6): the old verified statements are
/// set aside, the legacy list kept as it is (it only shrinks).
pub fn genesis(
  state: &NodeState,
  identity: &Path,
  endpoint: EndpointId,
  replace: bool,
) -> Result<FleetPin> {
  let pin_path = identity.join("fleet.toml");
  if FleetPin::load(&pin_path)?.is_some() && !replace {
    return Err(Error::Config(
      "a fleet is pinned here already (`--replace` makes a new genesis)".into(),
    ));
  }
  let local = Local::load_or_create(identity)?;
  let fleet = FleetId::generate();
  let me = Admin {
    node: local.node,
    bundle: local.secret.public().clone(),
  };
  let g = Signed::sign(
    &local.secret,
    &Authority {
      version: VERSION,
      fleet,
      parents: vec![],
      admins: vec![me],
      home: state.home().map(|h| h.repo().to_string()),
      reissued: None,
      endorser: None,
      issued_at: now_ms(),
      signer: local.secret.key_id(),
    },
  );
  let pin = FleetPin::of(&g)?;
  let adm = Signed::sign(
    &local.secret,
    &Admission {
      version: VERSION,
      fleet,
      node: local.node,
      name: state.node.to_string(),
      bundle: local.secret.public().clone(),
      seq: 1,
      authority: pin.genesis,
      issued_at: now_ms(),
      legacy_endpoint: Some(*endpoint.as_bytes()),
      signer: local.secret.key_id(),
    },
  );
  let r = route(fleet, &local, endpoint);
  if replace {
    let v = identity.join("verified");
    if v.exists() {
      let _ = std::fs::rename(&v, identity.join(format!("verified.replaced-{}", now_ms())));
    }
  }
  // The legacy list before the pin, durably: a crash between the two
  // leaves an unpinned node (the list unused, frozen again by the next
  // genesis), never a pinned one without its list. A new genesis over a
  // pinned one keeps the list (it only shrinks); one that finds no
  // `legacy.toml` starts with an empty list, never a fresh freeze, which
  // would take in `peer` records written since (as `with_identity` and
  // `pin_welcome` do; Fable's review of steps 3 and 4).
  let legacy_path = Legacy::path(identity);
  if !replace {
    Legacy::freeze(&state.v1_peers()?).save(&legacy_path)?;
  } else if Legacy::load(&legacy_path)?.is_none() {
    Legacy::default().save(&legacy_path)?;
  }
  publish_entry(state, identity, &g, None)?;
  publish_admission(state, identity, &adm)?;
  publish_route(state, identity, &r)?;
  pin.save(&pin_path)?;
  Ok(pin)
}

/// What a device asks an admin for (`stitch fleet request`, shown as text
/// and scanned or pasted on the admin): its name, node ID, bundle and v1
/// endpoint, signed by the bundle (it holds it). The admin checks the
/// fingerprint the user reads off the device.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
  pub name: String,
  pub node: NodeId,
  pub bundle: KeyBundle,
  pub legacy_endpoint: Option<[u8; 32]>,
  pub sig: DualSignature,
}

const REQUEST_PREFIX: &str = "STITCHREQ";
const WELCOME_PREFIX: &str = "STITCHW";
const REQUEST_DOMAIN: &str = "stitch/enroll-request/1";

fn request_body(
  name: &str,
  node: &NodeId,
  bundle: &KeyBundle,
  legacy: &Option<[u8; 32]>,
) -> Vec<u8> {
  postcard::to_stdvec(&(name, node, bundle, legacy)).expect("serializes")
}

impl Request {
  pub fn new(name: &str, local: &Local, legacy_endpoint: Option<EndpointId>) -> Request {
    let legacy_endpoint = legacy_endpoint.map(|e| *e.as_bytes());
    let bundle = local.secret.public().clone();
    let sig = local.secret.sign(
      REQUEST_DOMAIN,
      &request_body(name, &local.node, &bundle, &legacy_endpoint),
    );
    Request {
      name: name.into(),
      node: local.node,
      bundle,
      legacy_endpoint,
      sig,
    }
  }

  /// The request's own signature (it holds the bundle).
  pub fn verify(&self) -> bool {
    self.bundle.check().is_ok()
      && self.bundle.verify(
        REQUEST_DOMAIN,
        &request_body(&self.name, &self.node, &self.bundle, &self.legacy_endpoint),
        &self.sig,
      )
  }
}

fn encode_text<T: Serialize>(prefix: &str, v: &T) -> String {
  format!(
    "{prefix}{}",
    BASE32_NOPAD.encode(&postcard::to_stdvec(v).expect("serializes"))
  )
}

fn decode_text<T: for<'de> Deserialize<'de>>(prefix: &str, s: &str) -> Result<T> {
  let s: String = s
    .split_whitespace()
    .collect::<String>()
    .to_ascii_uppercase();
  let body = s
    .strip_prefix(prefix)
    .ok_or_else(|| Error::Config(format!("not a {prefix} text")))?;
  let bytes = BASE32_NOPAD
    .decode(body.as_bytes())
    .map_err(|e| Error::Config(format!("{prefix}: {e}")))?;
  postcard::from_bytes(&bytes).map_err(|e| Error::Config(format!("{prefix}: {e}")))
}

impl std::fmt::Display for Request {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&encode_text(REQUEST_PREFIX, self))
  }
}

impl std::str::FromStr for Request {
  type Err = Error;
  fn from_str(s: &str) -> Result<Request> {
    decode_text(REQUEST_PREFIX, s)
  }
}

/// What an admin hands a device it admitted (a pairing's reply, or
/// `stitch fleet admit`'s text): every statement it holds (the genesis,
/// the authority chain, admissions, revocations, routes) and the home
/// workspace; the device checks it all under the genesis it pinned by
/// hand.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Welcome {
  pub statements: Vec<Signed>,
  pub home: Option<String>,
  /// The admission made for this device.
  pub admission: Hash,
}

impl std::fmt::Display for Welcome {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str(&encode_text(WELCOME_PREFIX, self))
  }
}

impl std::str::FromStr for Welcome {
  type Err = Error;
  fn from_str(s: &str) -> Result<Welcome> {
    decode_text(WELCOME_PREFIX, s)
  }
}

/// The highest seq known for `node` among `statements` (admissions and
/// re-issues).
pub(crate) fn max_seq(statements: &[Signed], node: &NodeId) -> u64 {
  let mut max = 0;
  for s in statements {
    match s.kind {
      Kind::Admission => {
        if let Ok(a) = s.decode::<Admission>()
          && a.node == *node
        {
          max = max.max(a.seq);
        }
      }
      Kind::Batch => {
        if let Ok(b) = postcard::from_bytes::<ReissuedBatch>(&s.body) {
          for i in b.items.iter().filter(|i| i.node == *node) {
            max = max.max(i.seq);
          }
        }
      }
      _ => {}
    }
  }
  max
}

/// Whether `node` is already used by any statement this node knows: an
/// admission (with access or not, pending included), a re-issue, an admin
/// of an authority entry.
fn node_id_in_use(trust: &Trust, node: &NodeId) -> bool {
  trust
    .ingested
    .statements
    .iter()
    .chain(&trust.ingested.pending)
    .any(|s| match s.kind {
      Kind::Admission => s.decode::<Admission>().is_ok_and(|a| a.node == *node),
      Kind::Authority => s
        .decode::<Authority>()
        .is_ok_and(|a| a.admins.iter().any(|ad| ad.node == *node)),
      Kind::Batch => postcard::from_bytes::<ReissuedBatch>(&s.body)
        .is_ok_and(|b| b.items.iter().any(|i| i.node == *node)),
      _ => false,
    })
}

/// The root a carry-forward of `node`'s current admission names.
fn root_of(statements: &[Signed], node: &NodeId, authority: Hash, seq: u64) -> Source {
  // A re-issue of the entry `authority` carrying it: its own source.
  let batch = statements
    .iter()
    .filter(|s| s.kind == Kind::Authority && s.hash() == authority)
    .find_map(|s| s.decode::<Authority>().ok()?.reissued);
  if let Some(bh) = batch
    && let Some(b) = statements
      .iter()
      .find(|s| s.kind == Kind::Batch && s.hash() == bh)
    && let Ok(b) = postcard::from_bytes::<ReissuedBatch>(&b.body)
    && let Some(i) = b.items.iter().find(|i| i.node == *node && i.seq == seq)
    && let Some(src) = i.source
  {
    return src;
  }
  Source { authority, seq }
}

/// The fleet's state, for `stitch fleet status` and `stitch peer ls`.
#[derive(Clone, Debug)]
pub struct Status {
  pub pin: FleetPin,
  pub node: NodeId,
  pub fingerprint: String,
  pub admin: bool,
  /// `A*`: (name, fingerprint).
  pub admins: Vec<(String, String)>,
  pub heads: usize,
  /// The nodes with access: (name, node, fingerprint, seq, admin).
  pub members: Vec<(String, NodeId, String, u64, bool)>,
  pub conflicts: Vec<NodeId>,
  pub name_clashes: Vec<String>,
  pub legacy: Legacy,
  /// The roster refused (over its bounds).
  pub overflow: Option<String>,
  /// Statements kept verified.
  pub verified: usize,
  /// An admission of this node's ID binding another bundle.
  pub foreign_bundle: bool,
}

impl NodeState {
  fn v2_parts(&self) -> Result<(&crate::auth::Identity, Arc<Trust>, Roster)> {
    let v2 = self.v2().ok_or_else(no_pin)?;
    let trust = self
      .trust()
      .ok_or_else(|| Error::Config("trust unreadable".into()))?;
    let roster = trust
      .roster
      .clone()
      .map_err(|o| Error::Config(format!("the roster is refused: {o}")))?;
    Ok((&v2.id, trust, roster))
  }

  /// This node, as an admin in `A*`, with its single head.
  fn as_admin(&self) -> Result<(&crate::auth::Identity, Arc<Trust>, Roster, Hash)> {
    let (id, trust, roster) = self.v2_parts()?;
    if !roster.admins.contains_key(&id.secret.key_id()) {
      return Err(Error::Refused(
        "this node is not an admin of the fleet (only an admin admits, revokes and changes admins)"
          .into(),
      ));
    }
    let head = match roster.heads.iter().collect::<Vec<_>>()[..] {
      [h] => *h,
      _ => {
        return Err(Error::Refused(
          "the authority chain is forked: an admin must merge it first".into(),
        ));
      }
    };
    Ok((id, trust, roster, head))
  }

  /// Whether `node` is this node's, or used by any statement it knows
  /// (`node_id_in_use`).
  pub(crate) fn node_id_taken(&self, node: &NodeId) -> bool {
    let Some(v2) = self.v2() else { return false };
    *node == v2.id.node || self.trust().is_none_or(|t| node_id_in_use(&t, node))
  }

  /// The fleet's state.
  pub fn fleet_status(&self) -> Result<Status> {
    let v2 = self.v2().ok_or_else(no_pin)?;
    let trust = self
      .trust()
      .ok_or_else(|| Error::Config("trust unreadable".into()))?;
    let me = v2.id.node;
    let mine = v2.id.secret.key_id();
    let foreign_bundle = trust.ingested.statements.iter().any(|s| {
      s.kind == Kind::Admission
        && s
          .decode::<Admission>()
          .is_ok_and(|a| a.node == me && a.bundle.key_id() != mine)
    });
    let mut st = Status {
      pin: v2.id.pin,
      node: me,
      fingerprint: mine.fingerprint(),
      admin: false,
      admins: vec![],
      heads: 0,
      members: vec![],
      conflicts: vec![],
      name_clashes: vec![],
      legacy: v2.legacy(),
      overflow: None,
      verified: self.verified_len(),
      foreign_bundle,
    };
    match &trust.roster {
      Err(o) => st.overflow = Some(o.to_string()),
      Ok(r) => {
        st.admin = r.admins.contains_key(&mine);
        st.heads = r.heads.len();
        for (k, n) in &r.admins {
          let name = r
            .access
            .get(n)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| n.to_string());
          st.admins.push((name, k.fingerprint()));
        }
        for (n, m) in &r.access {
          st.members.push((
            m.name.clone(),
            *n,
            m.key.fingerprint(),
            m.seq,
            r.admins.contains_key(&m.key),
          ));
        }
        st.conflicts = r.conflicts.iter().copied().collect();
        st.name_clashes = r.name_clashes.iter().cloned().collect();
      }
    }
    Ok(st)
  }

  /// What a joiner needs to check this inviter, and nothing else (Fable's
  /// review of step 4: the fleet's statements go only in the welcome,
  /// after the joiner proved the secret): the authority entries from the
  /// genesis to this node's admission's authority, that admission (or the
  /// batch re-issuing it) and this node's route.
  pub fn inviter_chain(&self) -> Result<Vec<Signed>> {
    let (id, trust, roster) = self.v2_parts()?;
    Ok(trust::carry(
      &trust.ingested.statements,
      &roster,
      &id.node,
      &Default::default(),
    ))
  }

  /// Every statement this node holds verified (a welcome's).
  pub fn welcome_statements(&self) -> Result<Vec<Signed>> {
    let (_, trust, _) = self.v2_parts()?;
    Ok(trust.ingested.statements.clone())
  }

  /// Admits a node (design §5, step 4, and `stitch fleet admit`): an
  /// admission under this admin's head at a seq above any known for it,
  /// written as a `peer` record. `name` must not be taken by another node
  /// with access. A node already admitted under that name (`--existing`,
  /// a lost bundle) keeps its node ID: its previous admissions are revoked
  /// (their bundles dead) and the new one binds the fresh bundle. Returns
  /// the admission and, for a re-enrollment, the revocation.
  pub fn fleet_admit(
    &self,
    name: &str,
    node: NodeId,
    bundle: &KeyBundle,
    legacy_endpoint: Option<[u8; 32]>,
    reason: Reason,
    existing: bool,
  ) -> Result<(Signed, Option<Signed>)> {
    let (id, trust, roster, head) = self.as_admin()?;
    let _: stitch_records::NodeName = name
      .parse()
      .map_err(|_| Error::Refused(format!("`{name}` is not a valid node name")))?;
    bundle
      .check()
      .map_err(|_| Error::Refused("not a valid bundle".into()))?;
    // A node ID is never taken from what the joiner says when it is
    // already someone's (Fable's review of step 4): only a re-enrollment
    // the user asked for (`existing`) keeps one, and then it is the
    // member's of that name, picked here.
    let member = roster
      .access
      .iter()
      .find(|(_, m)| m.name == name)
      .map(|(n, m)| (*n, m.clone()));
    let node = match &member {
      Some(_) if !existing => {
        return Err(Error::Refused(format!(
          "the name `{name}` is taken by another node"
        )));
      }
      Some((n, _)) => *n,
      None => {
        if node == id.node || node_id_in_use(&trust, &node) {
          return Err(Error::Refused(
            "that node ID is already another node's: refused".into(),
          ));
        }
        node
      }
    };
    if let Some((_, m)) = &member
      && m.key == bundle.key_id()
    {
      return Err(Error::Refused(format!(
        "`{name}` is admitted with this bundle already"
      )));
    }
    let existing = member;
    let all: Vec<Signed> = trust
      .ingested
      .statements
      .iter()
      .chain(&trust.ingested.pending)
      .cloned()
      .collect();
    let prev = max_seq(&all, &node);
    let now = now_ms();
    let revocation = (prev > 0).then(|| {
      Signed::sign(
        &id.secret,
        &Revocation {
          version: VERSION,
          fleet: id.pin.fleet,
          node,
          through_seq: prev,
          authority: head,
          reason,
          issued_at: now,
          signer: id.secret.key_id(),
        },
      )
    });
    let admission = Signed::sign(
      &id.secret,
      &Admission {
        version: VERSION,
        fleet: id.pin.fleet,
        node,
        name: name.to_owned(),
        bundle: bundle.clone(),
        seq: prev + 1,
        authority: head,
        issued_at: now,
        legacy_endpoint: legacy_endpoint.or(existing.and_then(|(_, m)| m.legacy_endpoint)),
        signer: id.secret.key_id(),
      },
    );
    if let Some(r) = &revocation {
      publish_revocation(self, &id.dir, r)?;
    }
    publish_admission(self, &id.dir, &admission)?;
    Ok((admission, revocation))
  }

  /// `stitch fleet admit <name> --fingerprint … --request …`: the request
  /// checked (its signature, the fingerprint the user read off the
  /// device), then admitted; the welcome the device pins from.
  pub fn fleet_admit_request(
    &self,
    req: &Request,
    fingerprint: &str,
    reason: Reason,
  ) -> Result<Welcome> {
    if !req.verify() {
      return Err(Error::Refused(
        "the request's signature does not verify".into(),
      ));
    }
    if !trust::same_fingerprint(&req.bundle.key_id().fingerprint(), fingerprint) {
      return Err(Error::Refused(format!(
        "fingerprint mismatch: the request's bundle is {}, not {fingerprint}",
        req.bundle.key_id().fingerprint()
      )));
    }
    // The user named the device and read its fingerprint: a member of
    // that name keeps its node ID (a lost or compromised bundle).
    let (adm, _) = self.fleet_admit(
      &req.name,
      req.node,
      &req.bundle,
      req.legacy_endpoint,
      reason,
      true,
    )?;
    self.forget_trusted();
    let mut statements = self.welcome_statements()?;
    if !statements.iter().any(|s| s.hash() == adm.hash()) {
      statements.push(adm.clone());
    }
    Ok(Welcome {
      statements,
      home: self.home().map(|h| h.repo().to_string()),
      admission: adm.hash(),
    })
  }

  /// Signs the admission `stitch/migrate/2` holds for a peer of the frozen
  /// legacy list (design §2.6, *Zero-touch migration*): under this admin's
  /// head, at a seq above any known for `node`, binding `legacy_endpoint`.
  /// Nothing is published: the seed keeps it until the peer confirms over
  /// `/2`. Refused when the name is taken by another node with access or
  /// the node ID is already used.
  pub(crate) fn sign_migration_admission(
    &self,
    name: &str,
    node: NodeId,
    bundle: &KeyBundle,
    legacy_endpoint: [u8; 32],
  ) -> Result<Signed> {
    let (id, trust, roster, head) = self.as_admin()?;
    let _: stitch_records::NodeName = name
      .parse()
      .map_err(|_| Error::Refused(format!("`{name}` is not a valid node name")))?;
    bundle
      .check()
      .map_err(|_| Error::Refused("not a valid bundle".into()))?;
    if roster.access.values().any(|m| m.name == name) {
      return Err(Error::Refused(format!(
        "the name `{name}` is taken by a node with access already"
      )));
    }
    if node == id.node || node_id_in_use(&trust, &node) {
      return Err(Error::Refused(
        "that node ID is already another node's: refused".into(),
      ));
    }
    let all: Vec<Signed> = trust
      .ingested
      .statements
      .iter()
      .chain(&trust.ingested.pending)
      .cloned()
      .collect();
    Ok(Signed::sign(
      &id.secret,
      &Admission {
        version: VERSION,
        fleet: id.pin.fleet,
        node,
        name: name.to_owned(),
        bundle: bundle.clone(),
        seq: max_seq(&all, &node) + 1,
        authority: head,
        issued_at: now_ms(),
        legacy_endpoint: Some(legacy_endpoint),
        signer: id.secret.key_id(),
      },
    ))
  }

  /// Publishes an admission `stitch/migrate/2` held, once its peer
  /// confirmed over `/2`: as a `peer` record in the home workspace, which
  /// spreads it (and with it the per-peer `/1` cutoff).
  pub(crate) fn publish_migration_admission(&self, admission: &Signed) -> Result<()> {
    let v2 = self.v2().ok_or_else(no_pin)?;
    publish_admission(self, &v2.id.dir, admission)
  }

  /// Signs, with this node's current bundle, the X25519 keys its own
  /// latest `device` (push, VoIP) and `seal-key` records give, when their
  /// `statement` is missing or not this bundle's: each such record is
  /// written again, every other field kept, with the statement (design
  /// §2.6, *Zero-touch migration*: pushes and sealed secrets do not drop
  /// when a node pins, nobody having to register again). How many were
  /// written. Blocking.
  pub fn resign_device_keys(&self) -> Result<usize> {
    let Some(v2) = self.v2() else { return Ok(0) };
    let Some(home) = self.home() else {
      return Ok(0);
    };
    let mut written = 0;
    for kind in [kinds::DEVICE, SEAL_KEY_KIND] {
      let latest = {
        let mut index = self.index.lock().expect("index lock");
        index.refresh(&home)?;
        active_registrations(&index, kind)?
          .into_iter()
          .find(|r| r.node == self.node.as_str())
      };
      let Some(r) = latest else { continue };
      let Some(key) = r.fields.get("key").and_then(|v| v.as_str()) else {
        continue;
      };
      let Ok(Ok(x)) = data_encoding::BASE64
        .decode(key.trim().as_bytes())
        .map(<[u8; 32]>::try_from)
      else {
        continue;
      };
      let signed_here = r
        .fields
        .get("statement")
        .and_then(|v| v.as_str())
        .and_then(|t| data_encoding::BASE64.decode(t.trim().as_bytes()).ok())
        .and_then(|b| Signed::from_bytes(&b).ok())
        .is_some_and(|s| {
          s.decode::<DeviceKey>().is_ok_and(|d| {
            s.kind == Kind::Device
              && d.fleet == v2.id.pin.fleet
              && d.node == v2.id.node
              && d.key == v2.id.secret.key_id()
              && d.x25519 == x
              && s.endorsement.is_none()
              && v2
                .id
                .secret
                .public()
                .verify(s.kind.domain(), &s.body, &s.sig)
          })
        });
      if signed_here {
        continue;
      }
      let statement = b64(&device_key(v2.id.pin.fleet, v2.id.node, &v2.id.secret, x));
      let mut draft = Draft::new(kind, Author::node(self.node.clone()))?;
      if let Some(fields) = r.fields.as_object() {
        for (k, v) in fields {
          if k != "statement"
            && let Some(s) = v.as_str()
          {
            draft = draft.field(k, s)?;
          }
        }
      }
      draft = draft.field("statement", statement.as_str())?;
      if kind == SEAL_KEY_KIND {
        draft = draft.body(format!(
          "# {}'s sealing key\n\nWhat other nodes seal secrets for it with.\n",
          self.node
        ));
      }
      // After the record it replaces, so it is the latest.
      let now = stitch_records::millis(jiff::Timestamp::now());
      let at = if r.created >= now {
        r.created
          .checked_add(jiff::SignedDuration::from_millis(1))
          .unwrap_or(now)
      } else {
        now
      };
      home.publish_at(&self.node, draft, at)?;
      self.index.lock().expect("index lock").refresh(&home)?;
      written += 1;
    }
    Ok(written)
  }

  /// Revokes a node through its highest known seq, under this admin's
  /// head (§6). An admin is also removed from the admin set, with the
  /// re-issue.
  pub fn fleet_revoke(&self, name: &str, reason: Reason) -> Result<Signed> {
    let (id, trust, roster, head) = self.as_admin()?;
    let (node, m) = member_named(&roster, name)?;
    if node == id.node {
      return Err(Error::Refused(
        "a node does not revoke itself here: rotate its bundle (`stitch fleet rotate --compromised`)"
          .into(),
      ));
    }
    let head = if roster.admins.contains_key(&m.key) {
      self.change_admins(|admins| admins.retain(|a| a.node != node), Some(node))?
    } else {
      head
    };
    let all: Vec<Signed> = trust
      .ingested
      .statements
      .iter()
      .chain(&trust.ingested.pending)
      .cloned()
      .collect();
    let r = Signed::sign(
      &id.secret,
      &Revocation {
        version: VERSION,
        fleet: id.pin.fleet,
        node,
        through_seq: max_seq(&all, &node).max(m.seq),
        authority: head,
        reason,
        issued_at: now_ms(),
        signer: id.secret.key_id(),
      },
    );
    publish_revocation(self, &id.dir, &r)?;
    Ok(r)
  }

  /// Makes `name` an admin: an entry adding its current bundle.
  pub fn fleet_admin_add(&self, name: &str) -> Result<Hash> {
    let (_, _, roster, _) = self.as_admin()?;
    let (node, m) = member_named(&roster, name)?;
    if roster.admins.contains_key(&m.key) {
      return Err(Error::Refused(format!("`{name}` is an admin already")));
    }
    let bundle = m.bundle.clone();
    self.change_admins(move |admins| admins.push(Admin { node, bundle }), None)
  }

  /// Removes `name` from the admins: an entry without it, carrying the
  /// re-issue of every node with access (§6). An admin does not remove
  /// itself here (that needs another admin's endorsement: run it there).
  pub fn fleet_admin_remove(&self, name: &str) -> Result<Hash> {
    let (id, _, roster, _) = self.as_admin()?;
    let (node, m) = member_named(&roster, name)?;
    if !roster.admins.contains_key(&m.key) {
      return Err(Error::Refused(format!("`{name}` is not an admin")));
    }
    if node == id.node {
      return Err(Error::Refused(
        "an admin removing itself needs another admin's endorsement: run this on another admin"
          .into(),
      ));
    }
    self.change_admins(|admins| admins.retain(|a| a.node != node), None)
  }

  /// A new authority entry after this admin's head with `change` applied
  /// to its admins; a removal (fewer admins) re-issues every node with
  /// access but `drop` in a batch the entry names. Returns its hash.
  fn change_admins(
    &self,
    change: impl FnOnce(&mut Vec<Admin>),
    drop: Option<NodeId>,
  ) -> Result<Hash> {
    let (id, trust, roster, head) = self.as_admin()?;
    let all: Vec<Signed> = trust
      .ingested
      .statements
      .iter()
      .chain(&trust.ingested.pending)
      .cloned()
      .collect();
    let current: Authority = trust
      .ingested
      .statements
      .iter()
      .find(|s| s.kind == Kind::Authority && s.hash() == head)
      .ok_or_else(|| Error::Config("the head entry is not held".into()))?
      .decode()?;
    let mut admins = current.admins.clone();
    let before = admins.len();
    change(&mut admins);
    if admins.is_empty() {
      return Err(Error::Refused("the fleet would have no admin left".into()));
    }
    let removal = admins.len() < before;
    let batch = removal.then(|| {
      let items = roster
        .access
        .iter()
        .filter(|(n, _)| Some(**n) != drop)
        .map(|(n, m)| Reissue {
          node: *n,
          name: m.name.clone(),
          bundle: m.bundle.clone(),
          seq: max_seq(&all, n).max(m.seq) + 1,
          legacy_endpoint: m.legacy_endpoint,
          source: Some(root_of(&all, n, m.authority, m.seq)),
        })
        .collect();
      Signed::batch(&ReissuedBatch {
        version: VERSION,
        fleet: id.pin.fleet,
        items,
      })
    });
    let entry = Signed::sign(
      &id.secret,
      &Authority {
        version: VERSION,
        fleet: id.pin.fleet,
        parents: vec![head],
        admins,
        home: None,
        reissued: batch.as_ref().map(Signed::hash),
        endorser: None,
        issued_at: now_ms(),
        signer: id.secret.key_id(),
      },
    );
    publish_entry(self, &id.dir, &entry, batch.as_ref())?;
    Ok(entry.hash())
  }

  /// Rotates this node's bundle (§6). An admin does it alone: an entry
  /// swapping its key ID, signed by the old bundle and endorsed by the new
  /// one, re-issuing every node (itself with the new bundle, explicitly),
  /// and with `compromised` a revocation through its old seq. The new
  /// bundle replaces `bundle.key` (the old kept as `bundle.key.old`); the
  /// node must restart to use it. A node that is not an admin gets a
  /// request for an admin instead (`stitch fleet rotate` shows it).
  pub fn fleet_rotate_admin(&self, compromised: bool) -> Result<SecretBundle> {
    let (id, trust, roster, head) = self.as_admin()?;
    let all: Vec<Signed> = trust
      .ingested
      .statements
      .iter()
      .chain(&trust.ingested.pending)
      .cloned()
      .collect();
    let current: Authority = trust
      .ingested
      .statements
      .iter()
      .find(|s| s.kind == Kind::Authority && s.hash() == head)
      .ok_or_else(|| Error::Config("the head entry is not held".into()))?
      .decode()?;
    let new = SecretBundle::generate();
    let old_key = id.secret.key_id();
    let admins: Vec<Admin> = current
      .admins
      .iter()
      .map(|a| {
        if a.bundle.key_id() == old_key {
          Admin {
            node: a.node,
            bundle: new.public().clone(),
          }
        } else {
          a.clone()
        }
      })
      .collect();
    let mine = roster
      .access
      .get(&id.node)
      .ok_or_else(|| Error::Config("this node has no access itself".into()))?
      .clone();
    let items = roster
      .access
      .iter()
      .map(|(n, m)| {
        let seq = max_seq(&all, n).max(m.seq) + 1;
        if *n == id.node {
          Reissue {
            node: *n,
            name: m.name.clone(),
            bundle: new.public().clone(),
            seq,
            legacy_endpoint: m.legacy_endpoint,
            source: None,
          }
        } else {
          Reissue {
            node: *n,
            name: m.name.clone(),
            bundle: m.bundle.clone(),
            seq,
            legacy_endpoint: m.legacy_endpoint,
            source: Some(root_of(&all, n, m.authority, m.seq)),
          }
        }
      })
      .collect();
    let batch = Signed::batch(&ReissuedBatch {
      version: VERSION,
      fleet: id.pin.fleet,
      items,
    });
    let entry = Signed::sign_endorsed(
      &id.secret,
      &new,
      &Authority {
        version: VERSION,
        fleet: id.pin.fleet,
        parents: vec![head],
        admins,
        home: None,
        reissued: Some(batch.hash()),
        endorser: Some(new.key_id()),
        issued_at: now_ms(),
        signer: old_key,
      },
    );
    publish_entry(self, &id.dir, &entry, Some(&batch))?;
    if compromised {
      let r = Signed::sign(
        &new,
        &Revocation {
          version: VERSION,
          fleet: id.pin.fleet,
          node: id.node,
          through_seq: max_seq(&all, &id.node).max(mine.seq),
          authority: entry.hash(),
          reason: Reason::Compromised,
          issued_at: now_ms(),
          signer: new.key_id(),
        },
      );
      publish_revocation(self, &id.dir, &r)?;
    }
    let path = id.dir.join("bundle.key");
    let _ = std::fs::copy(&path, id.dir.join("bundle.key.old"));
    new.save(&path)?;
    Ok(new)
  }

  /// At start, on a pinned node: publishes its route when the latest one
  /// its roster holds does not name `endpoint` (a new iroh key, a first
  /// start after enrolling). Whether it wrote one. Blocking.
  pub fn ensure_route(&self, endpoint: EndpointId) -> Result<bool> {
    let Some(v2) = self.v2() else {
      return Ok(false);
    };
    let Some(trust) = self.trust() else {
      return Ok(false);
    };
    let Ok(roster) = &trust.roster else {
      return Ok(false);
    };
    if !roster.access.contains_key(&v2.id.node)
      || roster
        .routes
        .get(&v2.id.node)
        .is_some_and(|r| r.endpoint == *endpoint.as_bytes())
    {
      return Ok(false);
    }
    self.publish_route(endpoint)?;
    Ok(true)
  }

  /// Publishes this node's route (where to dial it), signed by its bundle.
  pub fn publish_route(&self, endpoint: EndpointId) -> Result<()> {
    let v2 = self.v2().ok_or_else(no_pin)?;
    let local = Local {
      node: v2.id.node,
      secret: SecretBundle::from_seeds(&v2.id.secret.to_seeds()),
      dir: v2.id.dir.clone(),
    };
    publish_route(self, &v2.id.dir, &route(v2.id.pin.fleet, &local, endpoint))
  }

  /// This node's X25519 key (a push key, a sealing key) signed by its
  /// bundle, base64, for a `device` or `seal-key` record's `statement`;
  /// `None` when no fleet is pinned (the record stays as it always was).
  pub fn sign_device_key(&self, x25519: &[u8; 32]) -> Option<String> {
    let v2 = self.v2()?;
    Some(b64(&device_key(
      v2.id.pin.fleet,
      v2.id.node,
      &v2.id.secret,
      *x25519,
    )))
  }

  /// Whether the X25519 key a `device` or `seal-key` record of `node`
  /// (its author's name) gives may be pushed to or sealed for (design
  /// §11, test 17). Unpinned: always, as before. Pinned: this node's own,
  /// a peer of the legacy list not upgraded (its records stay unsigned
  /// until it enrolls), or a key signed (`statement`) by the current
  /// bundle of the node with access of that name; anything else, never.
  pub fn device_key_ok(&self, node: &str, x25519_b64: &str, statement: Option<&str>) -> bool {
    let Some(v2) = self.v2() else { return true };
    if node == self.node.as_str() {
      return true;
    }
    let Ok(Ok(x)) = data_encoding::BASE64
      .decode(x25519_b64.trim().as_bytes())
      .map(<[u8; 32]>::try_from)
    else {
      return false;
    };
    let Some(trust) = self.trust() else {
      return false;
    };
    let Ok(roster) = &trust.roster else {
      return false;
    };
    let member = roster.access.iter().find(|(_, m)| m.name == node);
    let Some((n, m)) = member else {
      // Not a v2 node: a legacy peer still on `/1` keeps its v1 format.
      return v2.legacy().active().any(|p| p.name == node);
    };
    let Some(s) = statement
      .and_then(|t| data_encoding::BASE64.decode(t.trim().as_bytes()).ok())
      .and_then(|b| Signed::from_bytes(&b).ok())
    else {
      return false;
    };
    let Ok(d) = s.decode::<DeviceKey>() else {
      return false;
    };
    s.kind == Kind::Device
      && d.fleet == v2.id.pin.fleet
      && d.node == *n
      && d.key == m.key
      && d.x25519 == x
      && s.endorsement.is_none()
      && m.bundle.verify(s.kind.domain(), &s.body, &s.sig)
  }

  /// `stitch fleet legacy disable`: `/1` off for good. Refused with fewer
  /// than two admins in `A*` unless `force` (one lost admin would then
  /// leave the fleet with no way to admit anyone).
  pub fn fleet_legacy_disable(&self, force: bool) -> Result<()> {
    let (_, _, roster) = self.v2_parts()?;
    if roster.admins.len() < 2 && !force {
      return Err(Error::Refused(format!(
        "only {} verified admin(s): make a second admin first (`stitch fleet admin add <name>`), or --force",
        roster.admins.len()
      )));
    }
    self.disable_legacy()
  }
}

fn member_named(roster: &Roster, name: &str) -> Result<(NodeId, trust::Member)> {
  let found: Vec<_> = roster
    .access
    .iter()
    .filter(|(_, m)| m.name == name)
    .collect();
  match found[..] {
    [(n, m)] => Ok((*n, m.clone())),
    [] => Err(Error::Refused(format!("no node `{name}` has access"))),
    _ => Err(Error::Refused(format!(
      "`{name}` names more than one node: rename one first"
    ))),
  }
}

/// Pins a fleet from a welcome (a pairing's reply, `stitch fleet pin`):
/// every statement checked under `genesis` (the ticket's, or the one the
/// user read off the seed), this node having access with its own bundle;
/// then the pin saved, the legacy list frozen from `v1` (the v1 peers it
/// trusts now) and the statements kept. Returns the pin and this node's
/// node ID as admitted (a re-enrolled node takes its old one).
pub fn pin_welcome(
  identity: &Path,
  local: &Local,
  welcome: &Welcome,
  genesis: Hash,
  v1: &[Peer],
) -> Result<(FleetPin, NodeId)> {
  let g = welcome
    .statements
    .iter()
    .find(|s| s.kind == Kind::Authority && s.hash() == genesis)
    .ok_or_else(|| Error::Refused("the welcome lacks the expected genesis".into()))?;
  let pin = FleetPin::of(g)?;
  let mut cache = trust::Cache::default();
  let limits = trust::IngestLimits::STORE;
  let ingested = trust::ingest_signed(&pin, &welcome.statements, &mut cache, &limits)
    .map_err(|o| Error::Refused(o.to_string()))?;
  let roster = trust::evaluate_with(
    &pin,
    &ingested.statements,
    &mut cache,
    &trust::Limits::LOCAL,
  )
  .map_err(|o| Error::Refused(o.to_string()))?;
  let adm: Admission = welcome
    .statements
    .iter()
    .find(|s| s.hash() == welcome.admission)
    .ok_or_else(|| Error::Refused("the welcome lacks this node's admission".into()))?
    .decode()?;
  let node = adm.node;
  let ok = roster
    .access
    .get(&node)
    .is_some_and(|m| m.key == local.secret.key_id());
  if !ok {
    return Err(Error::Refused(
      "this node has no access with its own bundle under that genesis".into(),
    ));
  }
  if FleetPin::load(&identity.join("fleet.toml"))?.is_some_and(|p| p != pin) {
    return Err(Error::Refused(
      "another fleet is pinned here (a new genesis is pinned with `stitch fleet pin --replace`)"
        .into(),
    ));
  }
  if node != local.node {
    std::fs::write(identity.join("node-id"), format!("{node}\n")).map_err(|e| Error::Io {
      path: identity.join("node-id").display().to_string(),
      source: e,
    })?;
  }
  // Before the pin, durably (as in `genesis`): frozen afresh while no
  // fleet is pinned here; under the same pin kept as it is (empty if lost,
  // never frozen again).
  let legacy_path = Legacy::path(identity);
  let pinned = FleetPin::load(&identity.join("fleet.toml"))?.is_some();
  if !pinned {
    Legacy::freeze(v1).save(&legacy_path)?;
  } else if Legacy::load(&legacy_path)?.is_none() {
    Legacy::default().save(&legacy_path)?;
  }
  for s in &ingested.statements {
    Store::keep_file(identity, s)?;
  }
  pin.save(&identity.join("fleet.toml"))?;
  Ok((pin, node))
}

/// Reads statement maps: the members of a roster by their endpoint, for
/// tests and the CLI.
pub fn endpoints(roster: &Roster) -> BTreeMap<NodeId, String> {
  roster
    .access
    .iter()
    .filter_map(|(n, m)| {
      let e = roster
        .routes
        .get(n)
        .map(|r| r.endpoint)
        .or(m.legacy_endpoint)?;
      Some((*n, iroh::PublicKey::from_bytes(&e).ok()?.to_string()))
    })
    .collect()
}
