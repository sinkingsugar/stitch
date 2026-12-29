//! `evaluate` (docs/spaces/identity-protocol-memory.md §1.3): who is in a
//! space, as a pure function of the pinned genesis and the **set** of
//! trust statements. Never of their order, of earlier results, or of where
//! they came from. Generalised from peer identity v2's `evaluate`
//! (`stitch-net`'s `trust`), whose chain, `A*`, candidate and coverage
//! rules these are. In steps:
//!
//! 1. Bounds first: an input over the limits is refused whole
//!    (`Overflow`), never truncated, since a dropped removal is a grant.
//!    Then statements are decoded; those of another space, version or
//!    shape are set aside.
//! 2. Key chains. A member's ID is derived from their first bundle, so
//!    a bundle proves by itself whose first it is; rotations follow from
//!    it, each signed by the bundle before and by the new one. Two
//!    rotations of one bundle to different ones, or a rotation and a
//!    departure, dispute it: the member is not active, and the current
//!    bundle is the disputed one.
//! 3. The authority chain: an entry is valid when its parents are, every
//!    admin it lists signs with a bundle of that member's own key chain,
//!    its signer is in `A*` of the history it names, any endorser is an
//!    admin it lists and endorsed it. The genesis is valid by the pin.
//!    `A*` of a fork is the intersection: what any branch removed is
//!    removed. A fork that leaves `A*` empty is frozen: only an entry
//!    signed by both admins of the one entry it forked from merges it.
//! 4. An admission is well-formed when its member is the one its bundle
//!    derives, its authority entry is valid and its signer an admin of
//!    that entry; a re-issue is one under its entry, by the entry's
//!    attributor. B blocks A (same member) when A's authority is a strict
//!    ancestor of B's, or they share it and B's seq is higher. Candidates:
//!    what nothing blocks.
//! 5. A removal (by an admin of the entry it names) or a departure (by a
//!    bundle of the member's own chain) covers the member's admissions
//!    with `seq <= through_seq` under an authority at or before its own,
//!    and a re-issue carrying a covered admission forward (a departure's
//!    always; a removal's while the re-issuing entry still lists the
//!    remover). A member all of whose candidates a removal covers is
//!    removed, and the pins of those removals bound what stays of their
//!    logs, each on its own (so removals made apart keep what all cover)
//!    until an authority entry descending from a removal's restates them.
//!    A departure's pins bound what the member owns.
//! 6. Logs. Nothing a member signs about their own devices and keys
//!    hides what they wrote: a log bound to two devices is both's, and a
//!    delegation binds from any bundle a valid rotation reached. But a
//!    bundle replaced has had its last word: its rotation's pins say how
//!    far what it delegated is owned, its revocations are not read, and
//!    its departure is none. A revocation and a departure count from the
//!    current bundle alone. A bundle that ends twice is disputed: the
//!    member is not active, and past the pins of the statements that
//!    ended it an entry is disowned, its withdrawals alone still counting.
//!
//! What the view needs of the past is kept: membership, the admins and
//! the power to make the space's acts at any roster head a header names.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use stitch_sig::{Cache, DualSignature, Hash, KeyBundle, KeyId};

use crate::envelope::decode_exact;
use crate::ids::{LogId, MemberId, SpaceId};
use crate::statement::{
  AUTHORITY_ENDORSEMENT, Admission, Authority, Body, Delegation, Departure, DeviceRevocation,
  KeyRotation, Kind, MAX_STATEMENT, Pins, ROTATION_ENDORSEMENT, ReissuedBatch, Removal, Route,
  Signed, VERSION,
};

/// What one `evaluate` call takes. Over any of them the input is refused
/// whole, never truncated. The numbers are peer identity v2's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
  /// Statements given (duplicates counted).
  pub statements: usize,
  /// Their bytes, signatures included.
  pub bytes: usize,
  /// Distinct signature sets for one body: a re-signed statement has a few
  /// (ML-DSA is hedged), a flood has many.
  pub sigs_per_body: usize,
  /// Parents of one authority entry (a merge); more is malformed.
  pub parents: usize,
}

impl Limits {
  /// A node's own statements of one space.
  pub const LOCAL: Limits = Limits {
    statements: 16_384,
    bytes: 64 << 20,
    sigs_per_body: 4,
    parents: 32,
  };
  /// One page of what a handshake may carry.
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
  Statements(usize),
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

/// Where a member stands now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
  /// An admission no removal or departure covers.
  Member,
  /// Left by their own word, no admin's removal yet.
  Departed,
  /// Removed: `cuts` bound what stays of their logs.
  Removed,
}

/// A member, as the statements make them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
  pub name: String,
  pub status: Status,
  /// What a node serves and fetches by: a member, by exactly one
  /// admission whose signer is still an admin, the key chain not in
  /// conflict. Not read by the view: see `view`'s notes.
  pub active: bool,
  /// Two or more candidate admissions.
  pub conflict: bool,
  /// The candidate admissions all let the space's acts.
  pub can_act: bool,
  /// The current bundle of the member's key chain (disputed: the one
  /// that ended twice).
  pub key: KeyBundle,
  /// The member's key is disputed: its current bundle ended twice (two
  /// rotations to different bundles, or a rotation and a departure), and
  /// nothing tells which is the member's. Inactive until an admin
  /// removes them.
  pub key_conflict: bool,
  /// With a disputed key: the pins of each statement that ended it. What
  /// is within all of them is as it was; past any, an entry is disowned,
  /// and only its withdrawals still count.
  pub dispute: Vec<Pins>,
  /// For a removed member: pin sets, each of which an entry must be
  /// within to stay.
  pub cuts: Vec<Pins>,
  /// A departure's pin sets: past any of them an entry is disowned.
  pub disowns: Vec<Pins>,
}

/// Where to dial a log's device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteHint {
  pub endpoint: [u8; 32],
  pub seq: u64,
}

/// How far a delegation binds a device to a log.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hold {
  /// By the member's current bundle (or, with a disputed key, one of
  /// those that claim to follow it): the whole log.
  Live,
  /// By a bundle since replaced: up to the pins of the rotation that
  /// replaced it, each of these sets, and no further, whatever it signed
  /// and whenever.
  Until(Vec<Pins>),
}

/// A device a log is delegated to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
  pub bundle: KeyBundle,
  /// One for each bundle of the member's that delegated it.
  pub holds: Vec<Hold>,
}

/// One log, as the statements make it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Log {
  /// The devices its delegations bind it to: a checkpoint of any makes
  /// records of what it covers, and an entry is owned through a device
  /// that holds it. A delegation by a bundle of the member's since
  /// replaced still binds (nothing a member signs about their keys hides
  /// what they wrote), up to the pins of the rotation that replaced it.
  pub devices: Vec<Device>,
  /// Whether the member's current bundle (not disputed) delegates it:
  /// what a connection is served by. Not read by the view.
  pub current: bool,
  /// The pins of each revocation by the member's current bundle (one
  /// without a pin: no entry is owned). A revocation by a bundle since
  /// replaced is not read: the rotation's pins carry it.
  pub disowns: Vec<Pins>,
  pub route: Option<RouteHint>,
}

/// The power to make the space's acts at a roster head: each path with the
/// pin sets an entry must be within for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Power {
  /// As an admin the head lists.
  pub admin: Option<Vec<Pins>>,
  /// By an admission that lets it: any one of these.
  pub can_act: Vec<Vec<Pins>>,
}

/// What `evaluate` decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceRoster {
  pub space: SpaceId,
  /// None while the genesis is not held.
  pub founder: Option<MemberId>,
  /// The authority chain's heads; more than one is a fork.
  pub heads: BTreeSet<Hash>,
  /// `A*`: the currently authorized admins.
  pub admins: BTreeMap<MemberId, KeyId>,
  pub members: BTreeMap<MemberId, Member>,
  pub logs: BTreeMap<(MemberId, LogId), Log>,
  /// None while nobody but the founder was ever admitted; else the pin
  /// sets an erasure of the founder's own records must be within.
  pub solo: Option<Vec<Pins>>,
  /// Statements set aside, and why. Statements waiting on something not
  /// known yet are not all listed.
  pub rejected: BTreeMap<Hash, String>,
  history: History,
}

impl SpaceRoster {
  pub fn forked(&self) -> bool {
    self.heads.len() > 1
  }

  /// A fork left no admin: nothing advances the roster but a recovery.
  pub fn frozen(&self) -> bool {
    !self.heads.is_empty() && self.admins.is_empty()
  }

  /// Whether `roster` is a valid authority entry held.
  pub fn knows(&self, roster: &Hash) -> bool {
    self.history.index.contains_key(roster)
  }

  /// Whether `later` is `earlier` or a descendant of it; none when either
  /// is not known.
  pub fn descends(&self, later: &Hash, earlier: &Hash) -> Option<bool> {
    let l = *self.history.index.get(later)?;
    let e = *self.history.index.get(earlier)?;
    Some(self.history.le(e, l))
  }

  /// Whether `member` had been admitted at `roster`: by a well-formed
  /// admission under that head or an ancestor of it.
  pub fn member_at(&self, member: &MemberId, roster: &Hash) -> bool {
    let Some(&r) = self.history.index.get(roster) else {
      return false;
    };
    self
      .history
      .admissions
      .get(member)
      .is_some_and(|list| list.iter().any(|a| self.history.le(a.auth, r)))
  }

  /// The admins `roster` lists.
  pub fn admins_at(&self, roster: &Hash) -> Option<&BTreeSet<MemberId>> {
    let r = *self.history.index.get(roster)?;
    Some(&self.history.admins[r])
  }

  /// `member`'s power to make the space's acts in an entry naming `roster`.
  pub fn power_at(&self, member: &MemberId, roster: &Hash) -> Power {
    let h = &self.history;
    let Some(&r) = h.index.get(roster) else {
      return Power::default();
    };
    // A demotion binds an entry unless the head it names already has it.
    let admin = h.admins[r].contains(member).then(|| {
      h.demotions
        .get(member)
        .into_iter()
        .flatten()
        .filter(|(e, _)| !h.le(*e, r))
        .map(|(_, pins)| pins.clone())
        .collect()
    });
    let none = Vec::new();
    let list = h.admissions.get(member).unwrap_or(&none);
    let blocks = |d: &Adm, t: &Adm| {
      (t.auth != d.auth && h.le(t.auth, d.auth)) || (t.auth == d.auth && d.seq > t.seq)
    };
    // An admission that lowers `can_act`: one without it that blocks one
    // with it.
    let demotions: Vec<&Adm> = list
      .iter()
      .filter(|d| !d.can_act && list.iter().any(|t| t.can_act && blocks(d, t)))
      .collect();
    let can_act = list
      .iter()
      .filter(|a| a.can_act && h.le(a.auth, r))
      .map(|a| {
        // The power comes back only under a later head: the roster head is
        // all an entry says of when it was written, and under one head a
        // grant after a demotion cannot be told from the grant before it.
        demotions
          .iter()
          .filter(|d| !(d.auth != a.auth && h.le(d.auth, a.auth)))
          .flat_map(|d| d.pins.iter().cloned())
          .collect()
      })
      .collect();
    Power { admin, can_act }
  }
}

/// A signature, and a second one (an authority entry's or a rotation's).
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

  fn endorsed_by(&self, bundle: &KeyBundle, domain: &str, cache: &mut Cache) -> bool {
    self
      .variants
      .iter()
      .filter_map(|(_, e)| e.as_ref())
      .any(|e| cache.verify(bundle, domain, &self.bytes, e))
  }
}

#[derive(Default)]
struct Bodies {
  authority: BTreeMap<Hash, Parsed<Authority>>,
  batch: BTreeMap<Hash, ReissuedBatch>,
  admission: BTreeMap<Hash, Parsed<Admission>>,
  rotation: BTreeMap<Hash, Parsed<KeyRotation>>,
  removal: BTreeMap<Hash, Parsed<Removal>>,
  departure: BTreeMap<Hash, Parsed<Departure>>,
  delegation: BTreeMap<Hash, Parsed<Delegation>>,
  revocation: BTreeMap<Hash, Parsed<DeviceRevocation>>,
  route: BTreeMap<Hash, Parsed<Route>>,
}

fn decode_body<T: Body>(
  pin: &SpaceId,
  hash: Hash,
  bytes: &[u8],
  rejected: &mut BTreeMap<Hash, String>,
) -> Option<T> {
  let body: T = match decode_exact(bytes) {
    Ok(b) => b,
    Err(e) => {
      rejected.insert(hash, e);
      return None;
    }
  };
  if body.version() != VERSION {
    rejected.insert(hash, format!("version {}", body.version()));
    return None;
  }
  // The genesis cannot hold its own hash: it carries the placeholder, and
  // is this space's by being the pinned one.
  let space = if T::KIND == Kind::Authority && hash == pin.genesis() {
    SpaceId::UNSET
  } else {
    *pin
  };
  if body.space() != space {
    rejected.insert(hash, "another space".into());
    return None;
  }
  Some(body)
}

fn add<T: Body>(
  map: &mut BTreeMap<Hash, Parsed<T>>,
  pin: &SpaceId,
  hash: Hash,
  s: &Signed,
  rejected: &mut BTreeMap<Hash, String>,
) {
  // Only an authority entry and a key rotation take a second signature; a
  // variant with one on anything else is not a signature of it.
  if s.endorsement.is_some() && !matches!(T::KIND, Kind::Authority | Kind::KeyRotation) {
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
#[derive(Clone, Debug, PartialEq, Eq)]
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

/// A member's bundles: every one a valid rotation reaches, and the chain
/// of those that are settled.
struct KeyChain {
  tree: BTreeMap<KeyId, KeyBundle>,
  /// The current bundle: the last of the chain.
  head: KeyBundle,
  /// The current bundle ended twice (two rotations to different bundles,
  /// or a rotation and a departure): nothing tells which is the member's.
  conflict: bool,
  /// The pins of each statement that ends a disputed bundle.
  dispute: BTreeSet<Pins>,
  /// The bundles replaced, in order, each with the pins of the rotation
  /// that replaced it (of each statement of it).
  replaced: BTreeMap<KeyId, BTreeSet<Pins>>,
  /// The valid rotations away from each bundle: the new one, and the pins
  /// each statement of it states.
  rotations: BTreeMap<KeyId, BTreeMap<KeyId, BTreeSet<Pins>>>,
}

impl KeyChain {
  fn new(first: &KeyBundle) -> KeyChain {
    KeyChain {
      tree: BTreeMap::from([(first.key_id(), first.clone())]),
      head: first.clone(),
      conflict: false,
      dispute: BTreeSet::new(),
      replaced: BTreeMap::new(),
      rotations: BTreeMap::new(),
    }
  }

  /// The current bundle, when nothing ended it: the only one whose
  /// revocations and departure are read.
  fn current(&self, k: &KeyId) -> bool {
    !self.conflict && *k == self.head.key_id()
  }
}

fn key_chains(pin: &SpaceId, bodies: &Bodies, cache: &mut Cache) -> BTreeMap<MemberId, KeyChain> {
  // A first bundle proves by itself whose it is, wherever it is read.
  let mut chains: BTreeMap<MemberId, KeyChain> = BTreeMap::new();
  let mut first = |b: &KeyBundle| {
    if b.check().is_ok() {
      chains
        .entry(MemberId::derive(pin, b))
        .or_insert_with(|| KeyChain::new(b));
    }
  };
  for p in bodies.authority.values() {
    p.body.admins.iter().for_each(|a| first(&a.bundle));
  }
  for b in bodies.batch.values() {
    b.items.iter().for_each(|i| first(&i.initial_bundle));
  }
  for p in bodies.admission.values() {
    first(&p.body.initial_bundle);
  }
  let mut rotations: BTreeMap<(MemberId, KeyId, u64), Vec<&Parsed<KeyRotation>>> = BTreeMap::new();
  for p in bodies.rotation.values() {
    let r = &p.body;
    rotations
      .entry((r.member, r.prev_key, r.rotation_seq))
      .or_default()
      .push(p);
  }
  let mut departures: BTreeMap<(MemberId, KeyId), Vec<&Parsed<Departure>>> = BTreeMap::new();
  for p in bodies.departure.values() {
    departures
      .entry((p.body.member, p.body.signer))
      .or_default()
      .push(p);
  }
  for (member, chain) in chains.iter_mut() {
    // Every bundle a valid rotation reaches, each once.
    let root = chain.head.clone();
    let mut frontier = vec![(root.clone(), 0u64)];
    while let Some((bundle, depth)) = frontier.pop() {
      let from = bundle.key_id();
      for p in rotations
        .get(&(*member, from, depth + 1))
        .into_iter()
        .flatten()
      {
        let new = &p.body.new_bundle;
        let to = new.key_id();
        let known = chain
          .rotations
          .get(&from)
          .is_some_and(|r| r.contains_key(&to));
        if new.check().is_ok()
          && (known || !chain.tree.contains_key(&to))
          && p.signed_by(&bundle, cache)
          && p.endorsed_by(new, ROTATION_ENDORSEMENT, cache)
        {
          if !known {
            chain.tree.insert(to, new.clone());
            frontier.push((new.clone(), depth + 1));
          }
          chain
            .rotations
            .entry(from)
            .or_default()
            .entry(to)
            .or_default()
            .insert(sorted(p.body.pins.clone()));
        }
      }
    }
    // The chain: from the first bundle while exactly one thing ends
    // each. A bundle replaced has had its last word; one that ends twice
    // (two successors, or a successor and a departure) is disputed.
    let none = BTreeMap::new();
    let mut at = root;
    loop {
      let id = at.key_id();
      let next = chain.rotations.get(&id).unwrap_or(&none);
      let left: BTreeSet<Pins> = departures
        .get(&(*member, id))
        .into_iter()
        .flatten()
        .filter(|p| p.signed_by(&at, cache))
        .map(|p| sorted(p.body.pins.clone()))
        .collect();
      if next.len() == 1 && left.is_empty() {
        let (to, pins) = next.iter().next().expect("one");
        chain.replaced.insert(id, pins.clone());
        at = chain.tree[to].clone();
        continue;
      }
      if !next.is_empty() {
        chain.conflict = true;
        chain.dispute = next.values().flatten().cloned().chain(left).collect();
      }
      break;
    }
    chain.head = at;
  }
  chains
}

/// An admin as `A*` holds it.
type AdminSet = BTreeMap<KeyId, (MemberId, KeyBundle)>;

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

impl<'a> Chain<'a> {
  /// `a <= b`: `a` is `b` or an ancestor of it.
  fn le(&self, a: usize, b: usize) -> bool {
    self.entries[b].anc.contains(a)
  }

  fn lt(&self, a: usize, b: usize) -> bool {
    a != b && self.le(a, b)
  }

  /// `A*` of `sub` (a set closed under ancestry): one head, its admins;
  /// several, the intersection over the entries not settled (not an
  /// ancestor of every head) and the latest settled ones, which are
  /// returned too.
  fn astar(&self, sub: &Bits) -> (AdminSet, Vec<usize>) {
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
    (out.unwrap_or_default(), latest_settled)
  }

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

/// An authority entry's admins, if its shape is right: admins well-formed
/// and distinct, each bundle one of its member's own key chain (so an
/// admin cannot be listed under someone else's ID), parents distinct and
/// not too many.
fn entry_admins(
  pin: &SpaceId,
  a: &Authority,
  limits: &Limits,
  keys: &BTreeMap<MemberId, KeyChain>,
) -> Result<AdminSet, String> {
  if a.admins.is_empty() {
    return Err("no admins".into());
  }
  if a.parents.len() > limits.parents {
    return Err("too many parents".into());
  }
  let parents: BTreeSet<_> = a.parents.iter().collect();
  if parents.len() != a.parents.len() {
    return Err("a parent listed twice".into());
  }
  let genesis = a.parents.is_empty();
  if genesis != a.founding.is_some() {
    return Err("the genesis, and only it, founds the space".into());
  }
  if genesis && a.admins.len() != 1 {
    return Err("a genesis has one admin, its founder".into());
  }
  let mut out = AdminSet::new();
  let mut members = BTreeSet::new();
  for ad in &a.admins {
    ad.bundle.check().map_err(|e| e.to_string())?;
    let member = if genesis {
      if ad.member != MemberId::UNSET {
        return Err("a genesis names its founder by the bundle alone".into());
      }
      MemberId::derive(pin, &ad.bundle)
    } else {
      ad.member
    };
    let key = ad.bundle.key_id();
    if !keys.get(&member).is_some_and(|c| c.tree.contains_key(&key)) {
      return Err("an admin's bundle is not of that member's key chain".into());
    }
    if !members.insert(member) || out.insert(key, (member, ad.bundle.clone())).is_some() {
      return Err("an admin listed twice".into());
    }
  }
  Ok(out)
}

/// Why a well-shaped entry is not valid, else `None`.
fn entry_fault(
  p: &Parsed<Authority>,
  own: &AdminSet,
  history_astar: &AdminSet,
  settled: Option<&AdminSet>,
  cache: &mut Cache,
) -> Option<&'static str> {
  let a = &p.body;
  if history_astar.is_empty() {
    // A frozen roster (identity §1.4): only an entry signed by every admin
    // of the entry the fork left merges it. A statement carries two
    // signatures, so this is possible when that entry lists exactly two.
    let Some(settled) = settled.filter(|s| s.len() == 2) else {
      return Some("the roster is frozen, and not by a fork of two admins");
    };
    let (Some((_, signer)), Some(endorser)) = (settled.get(&a.signer), a.endorser) else {
      return Some("a recovery is signed by both admins of the frozen roster");
    };
    let Some((_, other)) = settled.get(&endorser).filter(|_| endorser != a.signer) else {
      return Some("a recovery is signed by both admins of the frozen roster");
    };
    if !p.signed_by(signer, cache) || !p.endorsed_by(other, AUTHORITY_ENDORSEMENT, cache) {
      return Some("bad signature");
    }
  } else {
    match history_astar.get(&a.signer) {
      Some((_, bundle)) if p.signed_by(bundle, cache) => {}
      Some(_) => return Some("bad signature"),
      None => return Some("its signer is not an admin of the history it names"),
    }
    if let Some(e) = &a.endorser {
      match own.get(e) {
        Some((_, bundle)) if p.endorsed_by(bundle, AUTHORITY_ENDORSEMENT, cache) => {}
        Some(_) => return Some("bad endorsement"),
        None => return Some("its endorser is not an admin it lists"),
      }
    }
  }
  if a.reissued.is_some() && !own.contains_key(&a.attributor()) {
    return Some("it re-issues, but neither its signer nor an endorser is an admin it lists");
  }
  None
}

fn build_chain<'a>(
  pin: &SpaceId,
  bodies: &'a Bodies,
  limits: &Limits,
  keys: &BTreeMap<MemberId, KeyChain>,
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
  let mut admins: HashMap<Hash, AdminSet> = HashMap::new();
  for (h, p) in &bodies.authority {
    match entry_admins(pin, &p.body, limits, keys) {
      Ok(set) => admins.insert(*h, set),
      Err(why) => {
        rejected.insert(*h, why);
        continue;
      }
    };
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
  while let Some(h) = ready.pop_first() {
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
    let own = admins.remove(&h).expect("shaped");
    if a.parents.is_empty() {
      if h != pin.genesis() {
        rejected.insert(h, "a root that is not the pinned genesis".into());
        continue;
      }
      if let Some(why) = entry_fault(p, &own, &own, None, cache) {
        rejected.insert(h, format!("the genesis: {why}"));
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
    let mut history = Bits::new(size);
    for &q in &parents {
      history.union(&chain.entries[q].anc);
    }
    let (astar, settled) = chain.astar(&history);
    let settled = match settled.as_slice() {
      [one] => Some(&chain.entries[*one].admins),
      _ => None,
    };
    if let Some(why) = entry_fault(p, &own, &astar, settled, cache) {
      rejected.insert(h, why.into());
      continue;
    }
    history.insert(chain.entries.len());
    chain.push(h, a, parents, history, own);
  }
  chain
}

/// What an admission grants, compared to tell a conflict from a duplicate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Content {
  name: String,
  can_act: bool,
}

/// Where one copy of an admission came from: who signed it, and for a
/// re-issue, its entry and the admission it carries forward.
struct Origin {
  by: KeyId,
  entry: Option<usize>,
  source: Option<(usize, u64)>,
}

#[derive(Default)]
struct Group {
  origins: Vec<Origin>,
  /// The `demoted_pins` of each copy.
  demoted: BTreeSet<Pins>,
  /// The `solo_pins` of each copy (a re-issue's: none, which keeps nothing).
  solo: BTreeSet<Pins>,
}

/// Well-formed admissions by `(member, authority, seq, content)`.
type Groups = BTreeMap<(MemberId, usize, u64, Content), Group>;

/// A well-formed removal or departure.
struct Cover {
  through_seq: u64,
  authority: usize,
  /// A removal's signer; none for a departure, which follows every
  /// carry-forward.
  by: Option<KeyId>,
  pins: Pins,
}

/// One well-formed admission, as the history keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Adm {
  auth: usize,
  seq: u64,
  can_act: bool,
  pins: Vec<Pins>,
}

/// What of the past the view asks about.
#[derive(Clone, Debug, PartialEq, Eq)]
struct History {
  index: BTreeMap<Hash, usize>,
  anc: Vec<Bits>,
  admins: Vec<BTreeSet<MemberId>>,
  /// Per member: the entries that dropped them from the admins, with the
  /// pins each states for them.
  demotions: BTreeMap<MemberId, Vec<(usize, Pins)>>,
  admissions: BTreeMap<MemberId, Vec<Adm>>,
}

impl History {
  fn le(&self, a: usize, b: usize) -> bool {
    self.anc[b].contains(a)
  }
}

/// A log's delegations: the devices they bind with how far each holds,
/// and whether the member's current bundle signed one.
type Bound = (BTreeMap<KeyId, (KeyBundle, BTreeSet<Hold>)>, bool);

fn sorted(mut pins: Pins) -> Pins {
  pins.sort();
  pins.dedup();
  pins
}

/// Decides who is in the space, within `Limits::LOCAL`.
pub fn evaluate<'s>(
  genesis_pin: &SpaceId,
  statements: impl IntoIterator<Item = &'s Signed>,
) -> Result<SpaceRoster, Overflow> {
  evaluate_with(
    genesis_pin,
    statements,
    &mut Cache::default(),
    &Limits::LOCAL,
  )
}

/// `evaluate`, with signature checks remembered in `cache` from one call to
/// the next (only a memo: the roster is the same without it), within
/// `limits`.
pub fn evaluate_with<'s>(
  pin: &SpaceId,
  statements: impl IntoIterator<Item = &'s Signed>,
  cache: &mut Cache,
  limits: &Limits,
) -> Result<SpaceRoster, Overflow> {
  let statements: Vec<&Signed> = statements.into_iter().collect();
  limits.check(statements.iter().copied())?;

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
      Kind::KeyRotation => add(&mut bodies.rotation, pin, hash, s, &mut rejected),
      Kind::Removal => add(&mut bodies.removal, pin, hash, s, &mut rejected),
      Kind::Departure => add(&mut bodies.departure, pin, hash, s, &mut rejected),
      Kind::Delegation => add(&mut bodies.delegation, pin, hash, s, &mut rejected),
      Kind::DeviceRevocation => add(&mut bodies.revocation, pin, hash, s, &mut rejected),
      Kind::Route => add(&mut bodies.route, pin, hash, s, &mut rejected),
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

  let keys = key_chains(pin, &bodies, cache);
  let chain = build_chain(pin, &bodies, limits, &keys, &mut rejected, cache);
  let n = chain.entries.len();
  let mut all = Bits::new(chain.size);
  (0..n).for_each(|i| all.insert(i));
  let heads: BTreeSet<Hash> = {
    let mut parent = Bits::new(chain.size);
    for e in &chain.entries {
      for &p in &e.parents {
        parent.insert(p);
      }
    }
    (0..n)
      .filter(|i| !parent.contains(*i))
      .map(|i| chain.entries[i].hash)
      .collect()
  };
  let (astar, _) = chain.astar(&all);
  let founder = chain
    .entries
    .first()
    .and_then(|g| g.admins.values().next())
    .map(|(m, _)| *m);

  // Admissions: the founder's (the genesis), re-issues of valid entries
  // whose batch is held, then separate ones.
  let mut groups: Groups = BTreeMap::new();
  if let (Some(g), Some(founder)) = (chain.entries.first(), founder) {
    let name = g.body.founding.as_ref().map(|f| f.name.clone());
    let c = Content {
      name: name.unwrap_or_default(),
      can_act: true,
    };
    let group = groups.entry((founder, 0, 0, c)).or_default();
    group.origins.push(Origin {
      by: g.body.signer,
      entry: None,
      source: None,
    });
    group.demoted.insert(vec![]);
  }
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
      if r.initial_bundle.check().is_err() || MemberId::derive(pin, &r.initial_bundle) != r.member {
        fault = Some("a re-issue's member is not the one its bundle derives".to_owned());
        break;
      }
      let source = match &r.source {
        None => None,
        Some(s) => match chain.index.get(&s.authority) {
          Some(&si) if chain.lt(si, i) => Some((si, s.seq)),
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
    let by = e.body.attributor();
    for (r, source) in items {
      let c = Content {
        name: r.name.clone(),
        can_act: r.can_act,
      };
      let group = groups.entry((r.member, i, r.seq, c)).or_default();
      group.origins.push(Origin {
        by,
        entry: Some(i),
        source,
      });
      group.demoted.insert(vec![]);
      group.solo.insert(vec![]);
    }
  }
  for (h, p) in &bodies.admission {
    let a = &p.body;
    // The key binding: nobody is admitted under an ID their own first
    // bundle does not derive.
    if a.initial_bundle.check().is_err() || MemberId::derive(pin, &a.initial_bundle) != a.member {
      rejected.insert(*h, "its member is not the one its bundle derives".into());
      continue;
    }
    let Some(&ai) = chain.index.get(&a.authority) else {
      continue; // its authority entry is not known (yet), or not valid
    };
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
      can_act: a.can_act,
    };
    let group = groups.entry((a.member, ai, a.seq, c)).or_default();
    group.origins.push(Origin {
      by: a.signer,
      entry: None,
      source: None,
    });
    group.demoted.insert(sorted(a.demoted_pins.clone()));
    group.solo.insert(sorted(a.solo_pins.clone()));
  }

  // Removals and departures, by member.
  let mut removals: BTreeMap<MemberId, Vec<Cover>> = BTreeMap::new();
  for (h, p) in &bodies.removal {
    let r = &p.body;
    let Some(&ri) = chain.index.get(&r.authority) else {
      continue;
    };
    let ok = chain.entries[ri]
      .admins
      .get(&r.signer)
      .is_some_and(|(_, b)| p.signed_by(b, cache));
    if !ok {
      rejected.insert(*h, "not signed by an admin of its authority".into());
      continue;
    }
    removals.entry(r.member).or_default().push(Cover {
      through_seq: r.through_seq,
      authority: ri,
      by: Some(r.signer),
      pins: sorted(r.pins.clone()),
    });
  }
  let mut departures: BTreeMap<MemberId, Vec<Cover>> = BTreeMap::new();
  for (h, p) in &bodies.departure {
    let d = &p.body;
    let Some(&di) = chain.index.get(&d.authority) else {
      continue;
    };
    // The member's current bundle only. One by a bundle since replaced
    // is no departure: it disputes the key (see `key_chains`).
    let Some(key) = keys
      .get(&d.member)
      .filter(|c| c.tree.contains_key(&d.signer))
    else {
      rejected.insert(*h, "not signed by a bundle of the member".into());
      continue;
    };
    if !key.current(&d.signer) || !p.signed_by(&key.head, cache) {
      continue;
    }
    departures.entry(d.member).or_default().push(Cover {
      through_seq: d.through_seq,
      authority: di,
      by: None,
      pins: sorted(d.pins.clone()),
    });
  }
  // Pins restated by authority entries, by member.
  let mut resolutions: BTreeMap<MemberId, Vec<(usize, Pins)>> = BTreeMap::new();
  for (i, e) in chain.entries.iter().enumerate() {
    for (m, pins) in &e.body.pin_resolutions {
      resolutions
        .entry(*m)
        .or_default()
        .push((i, sorted(pins.clone())));
    }
  }

  let mut by_member: BTreeMap<MemberId, Vec<(usize, u64, &Content, &Group)>> = BTreeMap::new();
  for ((m, a, s, c), g) in &groups {
    by_member.entry(*m).or_default().push((*a, *s, c, g));
  }
  let mut members = BTreeMap::new();
  let none = Vec::new();
  let no_res = Vec::new();
  let chain = &chain;
  for (member, group) in &by_member {
    let Some(key) = keys.get(member) else {
      continue; // unreachable: an admission carries the first bundle
    };
    // Which of `covers` reach an admission: directly, or through what a
    // re-issue carries forward.
    let reach = |covers: &[Cover], a: usize, s: u64, g: &Group| -> BTreeSet<usize> {
      let direct = |a: usize, s: u64| {
        covers
          .iter()
          .enumerate()
          .filter(move |(_, c)| s <= c.through_seq && chain.le(a, c.authority))
      };
      let mut set: BTreeSet<usize> = direct(a, s).map(|(i, _)| i).collect();
      for o in &g.origins {
        let (Some((sa, ss)), Some(entry)) = (o.source, o.entry) else {
          continue;
        };
        for (i, c) in direct(sa, ss) {
          // A departure always follows the grant; an admin's removal,
          // while the re-issuing entry still lists that admin.
          if c
            .by
            .is_none_or(|by| chain.entries[entry].admins.contains_key(&by))
          {
            set.insert(i);
          }
        }
      }
      set
    };
    let blocked = |(a, s, _, _): &(usize, u64, &Content, &Group)| {
      group
        .iter()
        .any(|(b, t, _, _)| chain.lt(*a, *b) || (a == b && *t > *s))
    };
    let candidates: Vec<_> = group.iter().filter(|x| !blocked(x)).collect();
    let rems = removals.get(member).unwrap_or(&none);
    let deps = departures.get(member).unwrap_or(&none);
    let mut removed = true;
    let mut gone = true;
    let mut by_rem = BTreeSet::new();
    let mut by_dep = BTreeSet::new();
    for (a, s, _, g) in &candidates {
      let r = reach(rems, *a, *s, g);
      let d = reach(deps, *a, *s, g);
      removed &= !r.is_empty();
      gone &= !r.is_empty() || !d.is_empty();
      by_rem.extend(r);
      by_dep.extend(d);
    }
    let status = if removed {
      Status::Removed
    } else if gone {
      Status::Departed
    } else {
      Status::Member
    };
    let mut cuts = BTreeSet::new();
    if removed {
      let res = resolutions.get(member).unwrap_or(&no_res);
      // A resolution replaces the removals signed under a strict ancestor
      // of its entry, and gives way to a resolution descending from it.
      let mut used = BTreeSet::new();
      for &i in &by_rem {
        let r = &rems[i];
        let over: Vec<usize> = (0..res.len())
          .filter(|j| chain.lt(r.authority, res[*j].0))
          .collect();
        if over.is_empty() {
          cuts.insert(r.pins.clone());
        }
        used.extend(over);
      }
      for &j in &used {
        if !res.iter().any(|(e, _)| chain.lt(res[j].0, *e)) {
          cuts.insert(res[j].1.clone());
        }
      }
    }
    let disowns: BTreeSet<Pins> = by_dep.iter().map(|i| deps[*i].pins.clone()).collect();
    let conflict = candidates.len() > 1;
    let current = candidates
      .iter()
      .any(|(_, _, _, g)| g.origins.iter().any(|o| astar.contains_key(&o.by)));
    let name = candidates
      .iter()
      .map(|(_, _, c, _)| c.name.clone())
      .min()
      .unwrap_or_default();
    members.insert(
      *member,
      Member {
        name,
        status,
        active: status == Status::Member && !conflict && current && !key.conflict,
        conflict,
        can_act: candidates.iter().all(|(_, _, c, _)| c.can_act),
        key: key.head.clone(),
        key_conflict: key.conflict,
        dispute: key.dispute.iter().cloned().collect(),
        cuts: cuts.into_iter().collect(),
        disowns: disowns.into_iter().collect(),
      },
    );
  }

  // The founder's erasures of their own records, alone: until someone
  // else is admitted, then up to the pins of the earliest such admissions
  // (those under no later head than another), each on its own.
  let others: Vec<(usize, &Group)> = groups
    .iter()
    .filter(|((m, ..), _)| Some(*m) != founder)
    .map(|((_, a, ..), g)| (*a, g))
    .collect();
  let solo = (!others.is_empty()).then(|| {
    others
      .iter()
      .filter(|(a, _)| !others.iter().any(|(b, _)| chain.lt(*b, *a)))
      .flat_map(|(_, g)| g.solo.iter().cloned())
      .collect::<BTreeSet<Pins>>()
      .into_iter()
      .collect()
  });

  // Logs. A delegation binds from any bundle of the member's key tree:
  // from one since replaced, up to its rotation's pins. A revocation is
  // read from the current bundle alone: a key rotated away has had its
  // last word (envelope §7, rule 5).
  let mut bound: BTreeMap<(MemberId, LogId), Bound> = BTreeMap::new();
  for (h, p) in &bodies.delegation {
    let d = &p.body;
    let Some(key) = keys.get(&d.member) else {
      continue;
    };
    let Some(by) = key.tree.get(&d.signer) else {
      continue; // by no bundle of the member (yet)
    };
    if d.device_bundle.check().is_err() || !p.signed_by(by, cache) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
    let hold = match key.replaced.get(&d.signer) {
      Some(pins) => Hold::Until(pins.iter().cloned().collect()),
      None => Hold::Live,
    };
    let (devices, current) = bound.entry((d.member, d.log)).or_default();
    let (_, holds) = devices
      .entry(d.device_bundle.key_id())
      .or_insert_with(|| (d.device_bundle.clone(), BTreeSet::new()));
    holds.insert(hold);
    *current |= key.current(&d.signer);
  }
  let mut logs: BTreeMap<(MemberId, LogId), Log> = BTreeMap::new();
  for (k, (devices, current)) in bound {
    let devices = devices
      .into_values()
      .map(|(bundle, holds)| Device {
        bundle,
        holds: holds.into_iter().collect(),
      })
      .collect();
    logs.insert(
      k,
      Log {
        devices,
        current,
        disowns: vec![],
        route: None,
      },
    );
  }
  let mut revoked: BTreeMap<(MemberId, LogId), BTreeSet<Pins>> = BTreeMap::new();
  for (h, p) in &bodies.revocation {
    let r = &p.body;
    let Some(key) = keys
      .get(&r.member)
      .filter(|c| c.tree.contains_key(&r.signer))
    else {
      rejected.insert(*h, "not signed by a bundle of the member".into());
      continue;
    };
    if !key.current(&r.signer) || !p.signed_by(&key.head, cache) {
      continue; // a bundle since replaced, or disputed: not read
    }
    let pins = r.pin.iter().map(|pin| (r.log, *pin)).collect();
    revoked.entry((r.member, r.log)).or_default().insert(pins);
  }
  for (k, pins) in revoked {
    let log = logs.entry(k).or_insert(Log {
      devices: vec![],
      current: false,
      disowns: vec![],
      route: None,
    });
    log.disowns = pins.into_iter().collect();
  }
  for (h, p) in &bodies.route {
    let r = &p.body;
    let Some(log) = logs.get_mut(&(r.member, r.log)) else {
      continue;
    };
    if !log.devices.iter().any(|d| p.signed_by(&d.bundle, cache)) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
    let hint = RouteHint {
      endpoint: r.endpoint,
      seq: r.seq,
    };
    if log
      .route
      .as_ref()
      .is_none_or(|e| (hint.seq, hint.endpoint) > (e.seq, e.endpoint))
    {
      log.route = Some(hint);
    }
  }

  // What the view asks of the past.
  let admins_at: Vec<BTreeSet<MemberId>> = chain
    .entries
    .iter()
    .map(|e| e.admins.values().map(|(m, _)| *m).collect())
    .collect();
  let mut demotions: BTreeMap<MemberId, Vec<(usize, Pins)>> = BTreeMap::new();
  for (i, e) in chain.entries.iter().enumerate() {
    let dropped: BTreeSet<MemberId> = e
      .parents
      .iter()
      .flat_map(|p| admins_at[*p].iter().copied())
      .filter(|m| !admins_at[i].contains(m))
      .collect();
    for m in dropped {
      // A dropped admin the entry states no pins for keeps none.
      let pins: Pins = e
        .body
        .demoted_pins
        .iter()
        .filter(|(who, _)| *who == m)
        .flat_map(|(_, pins)| pins.iter().copied())
        .collect();
      demotions.entry(m).or_default().push((i, sorted(pins)));
    }
  }
  let mut admissions: BTreeMap<MemberId, Vec<Adm>> = BTreeMap::new();
  for ((m, a, s, c), g) in &groups {
    admissions.entry(*m).or_default().push(Adm {
      auth: *a,
      seq: *s,
      can_act: c.can_act,
      pins: g.demoted.iter().cloned().collect(),
    });
  }
  let history = History {
    index: chain
      .entries
      .iter()
      .enumerate()
      .map(|(i, e)| (e.hash, i))
      .collect(),
    anc: chain.entries.iter().map(|e| e.anc.clone()).collect(),
    admins: admins_at,
    demotions,
    admissions,
  };

  Ok(SpaceRoster {
    space: *pin,
    founder,
    heads,
    admins: astar.into_iter().map(|(k, (m, _))| (m, k)).collect(),
    members,
    logs,
    solo,
    rejected,
    history,
  })
}
