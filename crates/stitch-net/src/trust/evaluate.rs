//! `evaluate` (design §2.6, Peer identity v2 §3): who has access, as a pure
//! function of the pinned genesis and the **set** of statements. Never of
//! their order, of earlier results, or of where they came from.
//!
//! The admin set alone is ordered, by the authority chain; admissions and
//! revocations are sets, each naming the authority head it was signed
//! under. In steps:
//! 1. Statements are decoded; those of another fleet, version or shape are
//!    set aside. An input over the limits is refused whole (`Overflow`):
//!    nothing is ever dropped from a set, since a dropped revocation would
//!    be a grant. Signatures are checked once the signer's bundle is known.
//! 2. An authority entry is valid when its parents are, its signer is in
//!    `A*` of the history it names (for one parent: an admin of it), any
//!    endorser is an admin it lists and endorsed it, and, if it re-issues,
//!    its attributor (the endorser, else the signer) is an admin it lists.
//!    The genesis is valid by the pin.
//! 3. `A*`: with one head, its admins; with a fork, the intersection over
//!    every entry not settled (an ancestor of every head) and the latest
//!    settled ones. What any branch removed is removed.
//! 4. An admission is well-formed when its authority entry is valid and
//!    its signer an admin of that entry; a re-issue is one under its entry,
//!    by the entry's attributor. B blocks A (same node) when A's authority
//!    is a strict ancestor of B's, or they share it and B's seq is higher.
//!    Candidates: what nothing blocks (two different ones at one authority
//!    and seq are both candidates: a conflict).
//! 5. A revocation is well-formed when its authority entry is valid and its
//!    signer an admin of it, or a bundle of the node itself (which revokes
//!    only admissions binding that bundle). It covers admissions of its
//!    node with `seq <= through_seq` under an authority at or before its
//!    own, and a re-issue carrying a covered admission forward (its source,
//!    the admission first enrolled, however many times carried) when it is
//!    the node's own or its signer is an admin of the re-issuing entry. A
//!    covered admission's bundle is dead under that authority and before
//!    it.
//! 6. Access: exactly one candidate, one of whose signers is in `A*`, not
//!    covered, its bundle not dead. Two or more: a conflict, denied.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;

use super::keys::{DualSignature, Hash, KeyBundle, KeyId, NodeId};
use super::statement::{
  Admission, Authority, Body, DeviceKey, ENDORSEMENT, FleetPin, Kind, MAX_STATEMENT, ReissuedBatch,
  Revocation, Route, Signed, VERSION, decode_exact,
};

/// What one `evaluate` call takes. Over any of them the input is refused
/// whole, never truncated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
  /// Statements given (duplicates counted).
  pub statements: usize,
  /// Their bytes, signatures included.
  pub bytes: usize,
  /// Distinct signature sets (signature and endorsement) for one body: a
  /// re-signed statement has a few (ML-DSA is hedged), a flood has many.
  pub sigs_per_body: usize,
  /// Parents of one authority entry (a merge); more is malformed.
  pub parents: usize,
}

impl Limits {
  /// A node's own statements: its records and what it cached.
  pub const LOCAL: Limits = Limits {
    statements: 16_384,
    bytes: 64 << 20,
    sigs_per_body: 4,
    parents: 32,
  };
  /// What a handshake may carry (`AuthHello`, design §2.6, Peer identity
  /// v2 §4): the entries from the genesis, one admission, one batch, a
  /// route. Checked on what is carried before it joins the node's own.
  pub const HANDSHAKE: Limits = Limits {
    statements: 64,
    bytes: 128 << 10,
    sigs_per_body: 1,
    parents: 32,
  };

  /// Whether `statements` is within these limits.
  pub fn check<'s>(
    &self,
    statements: impl IntoIterator<Item = &'s Signed>,
  ) -> Result<(), Overflow> {
    let mut count = 0;
    let mut bytes = 0;
    let mut variants: HashMap<Hash, BTreeSet<Variant>> = HashMap::new();
    for s in statements {
      count += 1;
      bytes += s.size();
      if count > self.statements {
        return Err(Overflow::Statements(self.statements));
      }
      if bytes > self.bytes {
        return Err(Overflow::Bytes(self.bytes));
      }
      if s.kind != Kind::Batch {
        let v = variants.entry(s.hash()).or_default();
        v.insert((s.sig.clone(), s.endorsement.clone()));
        if v.len() > self.sigs_per_body {
          return Err(Overflow::Signatures(s.hash()));
        }
      }
    }
    Ok(())
  }
}

/// An input refused for its size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overflow {
  /// More statements than the limit.
  Statements(usize),
  /// More bytes than the limit.
  Bytes(usize),
  /// One body with more distinct signatures than the limit.
  Signatures(Hash),
}

impl fmt::Display for Overflow {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Overflow::Statements(n) => write!(f, "more than {n} trust statements"),
      Overflow::Bytes(n) => write!(f, "trust statements over {n} bytes"),
      Overflow::Signatures(h) => write!(f, "statement {h} carries too many signatures"),
    }
  }
}

impl std::error::Error for Overflow {}

/// A node with access, and what it was admitted as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
  pub name: String,
  pub bundle: KeyBundle,
  pub key: KeyId,
  pub seq: u64,
  /// The authority entry its admission names.
  pub authority: Hash,
  pub legacy_endpoint: Option<[u8; 32]>,
}

/// Where to dial a node, from its latest route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteHint {
  pub endpoint: [u8; 32],
  pub seq: u64,
}

/// What `evaluate` decided.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Roster {
  /// The authority chain's heads; more than one is a fork.
  pub heads: BTreeSet<Hash>,
  /// `A*`: the currently authorized admins' bundles, with their nodes.
  pub admins: BTreeMap<KeyId, NodeId>,
  /// The nodes with access.
  pub access: BTreeMap<NodeId, Member>,
  /// Nodes denied for having two or more candidate admissions.
  pub conflicts: BTreeSet<NodeId>,
  /// Names bound to more than one node with access (the user renames one).
  pub name_clashes: BTreeSet<String>,
  pub routes: BTreeMap<NodeId, RouteHint>,
  /// Each node's X25519 key for pushes and sealed secrets.
  pub devices: BTreeMap<NodeId, [u8; 32]>,
  /// Statements set aside, and why (malformed, another fleet, a bad
  /// signature). Statements waiting on an authority entry not known yet are
  /// not listed.
  pub rejected: BTreeMap<Hash, String>,
}

impl Roster {
  pub fn forked(&self) -> bool {
    self.heads.len() > 1
  }

  /// The node with access whose current bundle is `key`.
  pub fn member_by_key(&self, key: &KeyId) -> Option<(&NodeId, &Member)> {
    self.access.iter().find(|(_, m)| &m.key == key)
  }
}

/// Signature checks already made, by what was checked: `evaluate` runs
/// again whenever a statement arrives, and an ML-DSA verification is the
/// costly part. Only a memo: the roster is the same with or without it.
/// Bounded: past its capacity, the oldest checks are forgotten.
pub struct Cache {
  seen: HashMap<[u8; 32], bool>,
  order: VecDeque<[u8; 32]>,
  capacity: usize,
  /// A scratch cache's base: read through (only what it verified), never
  /// written; what the scratch verified joins it only through `absorb`
  /// (design §2.6, §4: an unauthenticated handshake's checks must not
  /// evict a node's own).
  base: Option<std::sync::Arc<std::sync::Mutex<Cache>>>,
}

impl Default for Cache {
  fn default() -> Self {
    Cache::with_capacity(Cache::CAPACITY)
  }
}

impl Cache {
  /// The default capacity: ~2.5 MB of memo.
  pub const CAPACITY: usize = 1 << 16;

  pub fn with_capacity(capacity: usize) -> Self {
    Cache {
      seen: HashMap::new(),
      order: VecDeque::new(),
      capacity,
      base: None,
    }
  }

  /// A scratch cache over `base`: it reads `base`'s successful checks but
  /// writes only itself (at most `capacity`), so whatever it is made to
  /// verify (junk, a stranger's handshake) never evicts `base`'s entries.
  /// `absorb` hands its successes to `base` once they are known to be
  /// worth keeping.
  pub fn scratch(base: std::sync::Arc<std::sync::Mutex<Cache>>, capacity: usize) -> Self {
    Cache {
      base: Some(base),
      ..Cache::with_capacity(capacity)
    }
  }

  /// Takes `other`'s successful checks (a scratch cache's, after the
  /// handshake it served succeeded). Failed checks are never taken.
  pub fn absorb(&mut self, other: Cache) {
    for key in other.order {
      if other.seen.get(&key) == Some(&true) && !self.seen.contains_key(&key) {
        self.insert(key, true);
      }
    }
  }

  /// The checks remembered, oldest first.
  pub fn keys(&self) -> impl Iterator<Item = &[u8; 32]> {
    self.order.iter()
  }

  fn insert(&mut self, key: [u8; 32], v: bool) {
    if self.capacity == 0 {
      return;
    }
    while self.seen.len() >= self.capacity {
      let Some(old) = self.order.pop_front() else {
        break;
      };
      self.seen.remove(&old);
    }
    self.seen.insert(key, v);
    self.order.push_back(key);
  }

  /// Checks remembered.
  pub fn len(&self) -> usize {
    self.seen.len()
  }

  pub fn is_empty(&self) -> bool {
    self.seen.is_empty()
  }

  pub(super) fn verify(
    &mut self,
    bundle: &KeyBundle,
    domain: &str,
    body: &[u8],
    sig: &DualSignature,
  ) -> bool {
    let mut h = blake3::Hasher::new_derive_key("stitch trust verification cache 1");
    h.update(domain.as_bytes());
    h.update(&[0]);
    h.update(&bundle.key_id().0);
    h.update(blake3::hash(body).as_bytes());
    h.update(&(sig.ed25519.len() as u64).to_le_bytes());
    h.update(&sig.ed25519);
    h.update(&sig.ml_dsa_65);
    let key = *h.finalize().as_bytes();
    if let Some(v) = self.seen.get(&key) {
      return *v;
    }
    if let Some(base) = &self.base
      && base.lock().expect("cache lock").seen.get(&key) == Some(&true)
    {
      return true;
    }
    let v = bundle.verify(domain, body, sig);
    self.insert(key, v);
    v
  }
}

/// A signature, and an authority entry's endorsement.
type Variant = (DualSignature, Option<DualSignature>);

/// One statement's body and every signature set seen for it.
struct Parsed<T> {
  body: T,
  bytes: Vec<u8>,
  kind: Kind,
  variants: Vec<Variant>,
}

impl<T> Parsed<T> {
  /// Signed by `bundle`, in any of the variants seen (one statement can
  /// arrive signed twice: hedged signatures differ).
  fn signed_by(&self, bundle: &KeyBundle, cache: &mut Cache) -> bool {
    self
      .variants
      .iter()
      .any(|(s, _)| cache.verify(bundle, self.kind.domain(), &self.bytes, s))
  }

  fn endorsed_by(&self, bundle: &KeyBundle, cache: &mut Cache) -> bool {
    self
      .variants
      .iter()
      .filter_map(|(_, e)| e.as_ref())
      .any(|e| cache.verify(bundle, ENDORSEMENT, &self.bytes, e))
  }
}

#[derive(Default)]
struct Bodies {
  authority: BTreeMap<Hash, Parsed<Authority>>,
  admission: BTreeMap<Hash, Parsed<Admission>>,
  revocation: BTreeMap<Hash, Parsed<Revocation>>,
  route: BTreeMap<Hash, Parsed<Route>>,
  device: BTreeMap<Hash, Parsed<DeviceKey>>,
  batch: BTreeMap<Hash, ReissuedBatch>,
}

pub(super) fn decode_body<T: Body>(
  pin: &FleetPin,
  hash: Hash,
  bytes: &[u8],
  rejected: &mut BTreeMap<Hash, String>,
) -> Option<T> {
  let body: T = match decode_exact(bytes) {
    Ok(b) => b,
    Err(e) => {
      rejected.insert(hash, e.to_string());
      return None;
    }
  };
  if body.version() != VERSION {
    rejected.insert(hash, format!("version {}", body.version()));
    return None;
  }
  if body.fleet() != pin.fleet {
    rejected.insert(hash, "another fleet".into());
    return None;
  }
  Some(body)
}

fn add<T: Body>(
  map: &mut BTreeMap<Hash, Parsed<T>>,
  pin: &FleetPin,
  hash: Hash,
  s: &Signed,
  rejected: &mut BTreeMap<Hash, String>,
) {
  // Only an authority entry takes an endorsement; a variant with one on
  // anything else is not a signature of it.
  if s.endorsement.is_some() && T::KIND != Kind::Authority {
    return;
  }
  let variant = (s.sig.clone(), s.endorsement.clone());
  if let Some(p) = map.get_mut(&hash) {
    if !p.variants.contains(&variant) {
      p.variants.push(variant);
    }
    return;
  }
  if rejected.contains_key(&hash) {
    return;
  }
  if let Some(body) = decode_body::<T>(pin, hash, &s.body, rejected) {
    map.insert(
      hash,
      Parsed {
        body,
        bytes: s.body.clone(),
        kind: s.kind,
        variants: vec![variant],
      },
    );
  }
}

/// A fixed-size set of entry indexes.
#[derive(Clone, PartialEq, Eq)]
struct Bits(Vec<u64>);

impl Bits {
  fn new(n: usize) -> Self {
    Bits(vec![0; n.div_ceil(64)])
  }
  fn insert(&mut self, i: usize) {
    self.0[i / 64] |= 1 << (i % 64);
  }
  fn contains(&self, i: usize) -> bool {
    self.0.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
  }
  fn union(&mut self, o: &Bits) {
    for (a, b) in self.0.iter_mut().zip(&o.0) {
      *a |= b;
    }
  }
  fn intersect(&mut self, o: &Bits) {
    for (a, b) in self.0.iter_mut().zip(&o.0) {
      *a &= b;
    }
  }
  fn iter(&self) -> impl Iterator<Item = usize> + '_ {
    self.0.iter().enumerate().flat_map(|(w, bits)| {
      (0..64)
        .filter(move |b| bits & (1 << b) != 0)
        .map(move |b| w * 64 + b)
    })
  }
}

/// An admin as `A*` holds it.
type AdminSet = BTreeMap<KeyId, (NodeId, KeyBundle)>;

fn admins_of(a: &Authority) -> AdminSet {
  a.admins
    .iter()
    .map(|ad| (ad.bundle.key_id(), (ad.node, ad.bundle.clone())))
    .collect()
}

/// A valid authority entry. Entries are indexed in a topological order
/// (an ancestor's index is lower), which is a function of the set alone.
struct Entry<'a> {
  hash: Hash,
  body: &'a Authority,
  parents: Vec<usize>,
  /// Its ancestors and itself.
  anc: Bits,
  admins: AdminSet,
}

struct Chain<'a> {
  entries: Vec<Entry<'a>>,
  index: HashMap<Hash, usize>,
  /// The bit sets' size: every authority body given.
  size: usize,
}

impl Chain<'_> {
  /// `a <= b`: `a` is `b` or an ancestor of it.
  fn le(&self, a: usize, b: usize) -> bool {
    self.entries[b].anc.contains(a)
  }

  /// `A*` of `sub` (a set closed under ancestry): one head, its admins;
  /// several, the intersection over the entries not settled and the latest
  /// settled ones. Linear in the entries and their links.
  fn astar(&self, sub: &Bits) -> AdminSet {
    let members: Vec<usize> = sub.iter().collect();
    let latest = |set: &[usize]| {
      let mut parent = Bits::new(self.size);
      for &f in set {
        for &p in &self.entries[f].parents {
          parent.insert(p);
        }
      }
      set
        .iter()
        .copied()
        .filter(|e| !parent.contains(*e))
        .collect::<Vec<_>>()
    };
    let heads = latest(&members);
    let mut settled = sub.clone();
    for &h in &heads {
      settled.intersect(&self.entries[h].anc);
    }
    let settled_list: Vec<usize> = settled.iter().collect();
    let latest_settled = latest(&settled_list);
    let mut out: Option<AdminSet> = None;
    for e in members
      .iter()
      .filter(|e| !settled.contains(**e) || latest_settled.contains(e))
    {
      let admins = &self.entries[*e].admins;
      out = Some(match out {
        None => admins.clone(),
        Some(acc) => acc
          .into_iter()
          .filter(|(k, v)| admins.get(k).is_some_and(|w| w.0 == v.0))
          .collect(),
      });
    }
    out.unwrap_or_default()
  }
}

/// An authority entry's own shape: admins well-formed and distinct, its
/// parents distinct and not too many.
fn entry_shape(a: &Authority, limits: &Limits) -> Result<(), String> {
  if a.admins.is_empty() {
    return Err("no admins".into());
  }
  let mut keys = BTreeSet::new();
  for ad in &a.admins {
    ad.bundle.check().map_err(|e| e.to_string())?;
    if !keys.insert(ad.bundle.key_id()) {
      return Err("an admin listed twice".into());
    }
  }
  if a.parents.len() > limits.parents {
    return Err("too many parents".into());
  }
  let parents: BTreeSet<_> = a.parents.iter().collect();
  if parents.len() != a.parents.len() {
    return Err("a parent listed twice".into());
  }
  Ok(())
}

/// Why a valid-looking entry is not valid, else `None`.
fn entry_fault(
  p: &Parsed<Authority>,
  history_astar: &AdminSet,
  cache: &mut Cache,
) -> Option<&'static str> {
  let a = &p.body;
  let own = admins_of(a);
  match history_astar.get(&a.signer) {
    Some((_, bundle)) if p.signed_by(bundle, cache) => {}
    Some(_) => return Some("bad signature"),
    None => return Some("its signer is not an admin of the history it names"),
  }
  if let Some(e) = &a.endorser {
    match own.get(e) {
      Some((_, bundle)) if p.endorsed_by(bundle, cache) => {}
      Some(_) => return Some("bad endorsement"),
      None => return Some("its endorser is not an admin it lists"),
    }
  }
  if a.reissued.is_some() && !own.contains_key(&a.attributor()) {
    return Some("it re-issues, but neither its signer nor an endorser is an admin it lists");
  }
  None
}

fn build_chain<'a>(
  pin: &FleetPin,
  bodies: &'a Bodies,
  limits: &Limits,
  rejected: &mut BTreeMap<Hash, String>,
  cache: &mut Cache,
) -> Chain<'a> {
  let size = bodies.authority.len();
  let mut chain = Chain {
    entries: Vec::new(),
    index: HashMap::new(),
    size,
  };
  // Kahn's order over the entries whose parents are all known, the
  // smallest hash first among those ready: a function of the set alone.
  let mut waiting: HashMap<Hash, usize> = HashMap::new();
  let mut children: HashMap<Hash, Vec<Hash>> = HashMap::new();
  let mut ready = BTreeSet::new();
  for (h, p) in &bodies.authority {
    if let Err(why) = entry_shape(&p.body, limits) {
      rejected.insert(*h, why);
      continue;
    }
    if !p
      .body
      .parents
      .iter()
      .all(|q| bodies.authority.contains_key(q))
    {
      continue; // waits for a parent not known yet
    }
    waiting.insert(*h, p.body.parents.len());
    for q in &p.body.parents {
      children.entry(*q).or_default().push(*h);
    }
    if p.body.parents.is_empty() {
      ready.insert(*h);
    }
  }
  let mut done: BTreeSet<Hash> = BTreeSet::new();
  while let Some(h) = ready.pop_first() {
    done.insert(h);
    for c in children.get(&h).into_iter().flatten() {
      if let Some(n) = waiting.get_mut(c) {
        *n -= 1;
        if *n == 0 {
          ready.insert(*c);
        }
      }
    }
    let p = &bodies.authority[&h];
    let a = &p.body;
    if a.parents.is_empty() {
      if h != pin.genesis {
        rejected.insert(h, "a root that is not the pinned genesis".into());
        continue;
      }
      let own = admins_of(a);
      let ok = a.home.is_some()
        && own
          .get(&a.signer)
          .is_some_and(|(_, bundle)| p.signed_by(bundle, cache));
      if !ok {
        rejected.insert(h, "the genesis is not signed by its seed".into());
        continue;
      }
      if let Some(why) = entry_fault(p, &own, cache) {
        rejected.insert(h, why.into());
        continue;
      }
      let mut anc = Bits::new(size);
      anc.insert(chain.entries.len());
      chain.push(h, a, vec![], anc, own);
      continue;
    }
    let Some(parents) = a
      .parents
      .iter()
      .map(|q| chain.index.get(q).copied())
      .collect::<Option<Vec<usize>>>()
    else {
      continue; // a parent is not valid
    };
    if a.home.is_some() {
      rejected.insert(h, "only the genesis names the home workspace".into());
      continue;
    }
    let mut history = Bits::new(size);
    for &q in &parents {
      history.union(&chain.entries[q].anc);
    }
    let astar = chain.astar(&history);
    if let Some(why) = entry_fault(p, &astar, cache) {
      rejected.insert(h, why.into());
      continue;
    }
    history.insert(chain.entries.len());
    chain.push(h, a, parents, history, admins_of(a));
  }
  chain
}

impl<'a> Chain<'a> {
  fn push(
    &mut self,
    hash: Hash,
    body: &'a Authority,
    parents: Vec<usize>,
    anc: Bits,
    admins: AdminSet,
  ) {
    self.index.insert(hash, self.entries.len());
    self.entries.push(Entry {
      hash,
      body,
      parents,
      anc,
      admins,
    });
  }
}

/// What an admission grants, compared to tell a conflict from a duplicate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Content {
  name: String,
  key: KeyId,
  legacy_endpoint: Option<[u8; 32]>,
}

/// Where one copy of an admission came from: who signed it, and for a
/// re-issue, its entry and the admission it carries forward.
struct Origin {
  by: KeyId,
  entry: Option<usize>,
  source: Option<(usize, u64)>,
}

struct Group {
  bundle: KeyBundle,
  origins: Vec<Origin>,
}

/// Well-formed admissions by `(node, authority, seq, content)`.
type Groups = BTreeMap<(NodeId, usize, u64, Content), Group>;

/// A well-formed revocation: its node, through seq, authority, signer, and
/// for a node revoking itself, the only bundle it reaches.
struct Rev {
  through_seq: u64,
  authority: usize,
  by: KeyId,
  only: Option<KeyId>,
}

/// Decides who has access (design §2.6, Peer identity v2 §3), within
/// `Limits::LOCAL`.
pub fn evaluate<'s>(
  pin: &FleetPin,
  statements: impl IntoIterator<Item = &'s Signed>,
) -> Result<Roster, Overflow> {
  evaluate_with(pin, statements, &mut Cache::default(), &Limits::LOCAL)
}

/// `evaluate`, with signature checks remembered in `cache` from one call to
/// the next, within `limits`.
pub fn evaluate_with<'s>(
  pin: &FleetPin,
  statements: impl IntoIterator<Item = &'s Signed>,
  cache: &mut Cache,
  limits: &Limits,
) -> Result<Roster, Overflow> {
  let statements: Vec<&Signed> = statements.into_iter().collect();
  limits.check(statements.iter().copied())?;
  Ok(evaluate_inner(
    pin,
    statements,
    cache,
    limits,
    &mut BTreeSet::new(),
  ))
}

/// The evaluation itself; `used` gets the hashes of the statements it took
/// (valid entries and their batches, well-formed admissions and
/// revocations, routes and device keys of members): what `ingest` keeps.
pub(super) fn evaluate_inner(
  pin: &FleetPin,
  statements: Vec<&Signed>,
  cache: &mut Cache,
  limits: &Limits,
  used: &mut BTreeSet<Hash>,
) -> Roster {
  let mut rejected = BTreeMap::new();
  let mut bodies = Bodies::default();
  for s in statements {
    let hash = s.hash();
    if s.size() > MAX_STATEMENT {
      rejected.insert(hash, "too large".into());
      continue;
    }
    match s.kind {
      Kind::Authority => add(&mut bodies.authority, pin, hash, s, &mut rejected),
      Kind::Admission => add(&mut bodies.admission, pin, hash, s, &mut rejected),
      Kind::Revocation => add(&mut bodies.revocation, pin, hash, s, &mut rejected),
      Kind::Route => add(&mut bodies.route, pin, hash, s, &mut rejected),
      Kind::Device => add(&mut bodies.device, pin, hash, s, &mut rejected),
      Kind::Batch => {
        if !bodies.batch.contains_key(&hash)
          && !rejected.contains_key(&hash)
          && let Some(b) = decode_body::<ReissuedBatch>(pin, hash, &s.body, &mut rejected)
        {
          bodies.batch.insert(hash, b);
        }
      }
    }
  }

  let chain = build_chain(pin, &bodies, limits, &mut rejected, cache);
  let mut all = Bits::new(chain.size);
  for i in 0..chain.entries.len() {
    all.insert(i);
  }
  let heads: BTreeSet<Hash> = {
    let mut parent = Bits::new(chain.size);
    for e in &chain.entries {
      for &p in &e.parents {
        parent.insert(p);
      }
    }
    (0..chain.entries.len())
      .filter(|i| !parent.contains(*i))
      .map(|i| chain.entries[i].hash)
      .collect()
  };
  let astar = chain.astar(&all);
  used.extend(chain.entries.iter().map(|e| e.hash));

  // Admissions: re-issues of valid entries whose batch is held, then
  // separate ones.
  let mut groups: Groups = BTreeMap::new();
  let mut put = |node: NodeId, auth: usize, seq: u64, c: Content, b: &KeyBundle, o: Origin| {
    groups
      .entry((node, auth, seq, c))
      .or_insert_with(|| Group {
        bundle: b.clone(),
        origins: Vec::new(),
      })
      .origins
      .push(o);
  };
  for (i, e) in chain.entries.iter().enumerate() {
    let Some(bh) = e.body.reissued else {
      continue;
    };
    let Some(batch) = bodies.batch.get(&bh) else {
      continue; // its batch is not held (yet)
    };
    // A batch is taken whole or not at all.
    let mut items = Vec::new();
    let mut fault = None;
    for r in &batch.items {
      if let Err(err) = r.bundle.check() {
        fault = Some(err.to_string());
        break;
      }
      let source = match &r.source {
        None => None,
        Some(s) => match chain.index.get(&s.authority) {
          Some(&si) if si != i && chain.le(si, i) => Some((si, s.seq)),
          _ => {
            fault = Some("a re-issue carries forward what is not under an earlier head".into());
            break;
          }
        },
      };
      items.push((r, source));
    }
    if let Some(why) = fault {
      rejected.insert(bh, why);
      continue;
    }
    used.insert(bh);
    let by = e.body.attributor();
    for (r, source) in items {
      let c = Content {
        name: r.name.clone(),
        key: r.bundle.key_id(),
        legacy_endpoint: r.legacy_endpoint,
      };
      let o = Origin {
        by,
        entry: Some(i),
        source,
      };
      put(r.node, i, r.seq, c, &r.bundle, o);
    }
  }
  for (h, p) in &bodies.admission {
    let a = &p.body;
    let Some(&ai) = chain.index.get(&a.authority) else {
      continue; // its authority entry is not known (yet), or not valid
    };
    if let Err(e) = a.bundle.check() {
      rejected.insert(*h, e.to_string());
      continue;
    }
    let Some((_, bundle)) = chain.entries[ai].admins.get(&a.signer) else {
      rejected.insert(*h, "its signer is not an admin of its authority".into());
      continue;
    };
    if !p.signed_by(bundle, cache) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
    let c = Content {
      name: a.name.clone(),
      key: a.bundle.key_id(),
      legacy_endpoint: a.legacy_endpoint,
    };
    used.insert(*h);
    let o = Origin {
      by: a.signer,
      entry: None,
      source: None,
    };
    put(a.node, ai, a.seq, c, &a.bundle, o);
  }

  // Revocations, by node.
  let mut own_bundles: HashMap<(NodeId, KeyId), &KeyBundle> = HashMap::new();
  for ((n, _, _, c), g) in &groups {
    own_bundles.entry((*n, c.key)).or_insert(&g.bundle);
  }
  let mut revs: BTreeMap<NodeId, Vec<Rev>> = BTreeMap::new();
  for (h, p) in &bodies.revocation {
    let r = &p.body;
    let Some(&ri) = chain.index.get(&r.authority) else {
      continue;
    };
    let as_admin = chain.entries[ri]
      .admins
      .get(&r.signer)
      .is_some_and(|(_, b)| p.signed_by(b, cache));
    // A node revoking itself, with a bundle one of its admissions binds:
    // judged apart from being an admin, so an admin revoking its own
    // device keeps the self-revocation's effect (it follows every
    // carry-forward) after it is removed as an admin.
    let own = own_bundles
      .get(&(r.node, r.signer))
      .is_some_and(|b| p.signed_by(b, cache));
    if !as_admin && !own {
      rejected.insert(
        *h,
        "not signed by an admin of its authority nor by the node".into(),
      );
      continue;
    }
    used.insert(*h);
    let node_revs = revs.entry(r.node).or_default();
    if as_admin {
      node_revs.push(Rev {
        through_seq: r.through_seq,
        authority: ri,
        by: r.signer,
        only: None,
      });
    }
    if own {
      node_revs.push(Rev {
        through_seq: r.through_seq,
        authority: ri,
        by: r.signer,
        only: Some(r.signer),
      });
    }
  }

  // Coverage, node by node. A carry-forward names its root (the
  // admission first enrolled), so no intermediate batch is needed.
  let mut covered: HashMap<(NodeId, usize, u64, Content), BTreeSet<usize>> = HashMap::new();
  let mut dead: Vec<(KeyId, usize)> = Vec::new();
  let mut by_node: BTreeMap<NodeId, Vec<(usize, u64, &Content, &Group)>> = BTreeMap::new();
  for ((n, a, s, c), g) in &groups {
    by_node.entry(*n).or_default().push((*a, *s, c, g));
  }
  for (node, group) in &by_node {
    let none = Vec::new();
    let node_revs = revs.get(node).unwrap_or(&none);
    let direct = |auth: usize, seq: u64, key: &KeyId| -> BTreeSet<usize> {
      node_revs
        .iter()
        .enumerate()
        .filter(|(_, r)| {
          seq <= r.through_seq
            && chain.le(auth, r.authority)
            && r.only.as_ref().is_none_or(|k| k == key)
        })
        .map(|(i, _)| i)
        .collect()
    };
    for (a, s, c, g) in group.iter() {
      let mut set = direct(*a, *s, &c.key);
      for o in &g.origins {
        let (Some((sa, ss)), Some(entry)) = (o.source, o.entry) else {
          continue;
        };
        for ri in direct(sa, ss, &c.key) {
          let r = &node_revs[ri];
          // The node's own revocation always follows its grant; an
          // admin's, while the re-issuing entry still lists that admin.
          if r.only.is_some() || chain.entries[entry].admins.contains_key(&r.by) {
            set.insert(ri);
          }
        }
      }
      if !set.is_empty() {
        dead.push((c.key, *a));
        for ri in &set {
          dead.push((c.key, node_revs[*ri].authority));
        }
        covered.insert((*node, *a, *s, (*c).clone()), set);
      }
    }
  }
  let is_dead =
    |key: &KeyId, auth: usize| dead.iter().any(|(k, at)| k == key && chain.le(auth, *at));

  // Candidates, and access.
  let mut access = BTreeMap::new();
  let mut conflicts = BTreeSet::new();
  for (node, group) in &by_node {
    // Two different admissions at one authority and seq block neither:
    // both stay candidates, which is the conflict.
    let blocked = |(a, s, _, _): &(usize, u64, &Content, &Group)| {
      group
        .iter()
        .any(|(b, t, _, _)| (a != b && chain.le(*a, *b)) || (a == b && *t > *s))
    };
    let candidates: Vec<_> = group.iter().filter(|x| !blocked(x)).collect();
    match candidates.as_slice() {
      [] => {}
      [(a, s, c, g)] => {
        let current = g.origins.iter().any(|o| astar.contains_key(&o.by));
        let is_covered = covered.contains_key(&(*node, *a, *s, (*c).clone()));
        if current && !is_covered && !is_dead(&c.key, *a) {
          access.insert(
            *node,
            Member {
              name: c.name.clone(),
              bundle: g.bundle.clone(),
              key: c.key,
              seq: *s,
              authority: chain.entries[*a].hash,
              legacy_endpoint: c.legacy_endpoint,
            },
          );
        }
      }
      _ => {
        conflicts.insert(*node);
      }
    }
  }

  let mut names: BTreeMap<&str, usize> = BTreeMap::new();
  for m in access.values() {
    *names.entry(m.name.as_str()).or_default() += 1;
  }
  let name_clashes = names
    .into_iter()
    .filter(|(_, n)| *n > 1)
    .map(|(name, _)| name.to_owned())
    .collect();

  // Routes and device keys: signed by the node's current bundle; the
  // highest seq (then the greatest value) stands.
  let mut routes: BTreeMap<NodeId, RouteHint> = BTreeMap::new();
  for (h, p) in &bodies.route {
    let r = &p.body;
    let Some(m) = access.get(&r.node).filter(|m| m.key == r.key) else {
      continue;
    };
    if !p.signed_by(&m.bundle, cache) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
    used.insert(*h);
    let hint = RouteHint {
      endpoint: r.endpoint,
      seq: r.seq,
    };
    let e = routes.entry(r.node).or_insert_with(|| hint.clone());
    if (hint.seq, hint.endpoint) > (e.seq, e.endpoint) {
      *e = hint;
    }
  }
  let mut devices: BTreeMap<NodeId, (u64, [u8; 32])> = BTreeMap::new();
  for (h, p) in &bodies.device {
    let d = &p.body;
    let Some(m) = access.get(&d.node).filter(|m| m.key == d.key) else {
      continue;
    };
    if !p.signed_by(&m.bundle, cache) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
    used.insert(*h);
    let e = devices.entry(d.node).or_insert((d.seq, d.x25519));
    if (d.seq, d.x25519) > *e {
      *e = (d.seq, d.x25519);
    }
  }

  Roster {
    heads,
    admins: astar.into_iter().map(|(k, (n, _))| (k, n)).collect(),
    access,
    conflicts,
    name_clashes,
    routes,
    devices: devices.into_iter().map(|(n, (_, k))| (n, k)).collect(),
    rejected,
  }
}
