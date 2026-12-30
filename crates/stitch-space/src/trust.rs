//! `evaluate` (docs/spaces/identity-protocol-memory.md §1.3): who is in a
//! space, as a pure function of the pinned genesis and the **set** of
//! trust statements. Never of their order, of earlier results, or of where
//! they came from. Generalised from peer identity v2's `evaluate`
//! (`stitch-net`'s `trust`), whose chain, `A*`, candidate and coverage
//! rules these are. In steps:
//!
//! 1. Bounds first: an input over the limits is refused whole
//!    (`Overflow`), never truncated, since a dropped removal is a grant.
//!    Then statements are decoded; those of another space or shape are
//!    set aside. A statement of a kind, or of a version of a kind, this
//!    build does not know has no effect and is not an error: it is
//!    listed (`SpaceRoster::newer`), for the space uses something newer.
//! 2. Keys. A member has one key bundle in a space, for good; their ID
//!    is derived from it, so a bundle proves by itself whose it is.
//! 3. The authority chain: an entry is valid when its parents are, every
//!    admin it lists is listed with that member's own key, its signer is
//!    in `A*` of the history it names, any endorser is an admin it lists
//!    and endorsed it. The genesis is valid by the pin. `A*` of a fork is
//!    the intersection: what any branch removed is removed. A fork that
//!    leaves `A*` empty is frozen: only an entry signed by both admins of
//!    the one entry it forked from merges it.
//! 4. An admission is well-formed when its member is the one its bundle
//!    derives, its authority entry is valid and its signer an admin of
//!    that entry; a re-issue is one under its entry, by the entry's
//!    attributor. B blocks A (same member) when A's authority is a strict
//!    ancestor of B's, or they share it and B's seq is higher. Candidates:
//!    what nothing blocks.
//! 5. A removal (by an admin of the entry it names) or a departure (by
//!    the member's key) covers the member's admissions with
//!    `seq <= through_seq` under an authority at or before its own, and a
//!    re-issue carrying a covered admission forward (a departure's
//!    always; a removal's while the re-issuing entry still lists the
//!    remover). A member all of whose candidates a removal covers is
//!    removed, and the pins of those removals bound what stays of their
//!    logs, each on its own (so removals made apart keep what all cover)
//!    until an authority entry descending from a removal's restates them.
//!    A departure's pins bound what the member owns.
//! 6. Logs. A delegation and a device revocation count when signed by
//!    the member's key. A log bound to two devices is both's. Nothing a
//!    member signs about their own devices hides what they wrote: past a
//!    revocation's or a departure's pin an entry speaks and does not act.
//!
//! What the view needs of the past is kept: membership, the admins and
//! the power to make the space's acts at any roster head a header names.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;

use stitch_sig::{Cache, DualSignature, Hash, KeyBundle, KeyId};

use crate::envelope::{Checkpoint, decode_exact};
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};
use crate::statement::{
  Admission, Authority, Body, Delegation, Departure, DeviceRevocation, Kind, MAX_STATEMENT,
  MemberKind, Pins, ReissuedBatch, ReissuedMember, Removal, Route, Signed, Source, VERSION,
};
use crate::statement::{DOMAIN, ENDORSEMENT, signed_bytes};

/// What one `evaluate` call takes. Over any of them the input is refused
/// whole, never truncated. Every bound is someone's: a page's is its
/// sender's, a statement's its signer's; a node's own statements have no
/// bound on the whole, which any member could use up for the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
  /// Statements given in all (duplicates counted).
  pub statements: usize,
  /// Their bytes, signatures included.
  pub bytes: usize,
  /// Distinct signature sets of one signer for one body: a re-signed
  /// statement has a few (ML-DSA is hedged), a flood has many.
  pub sigs_per_body: usize,
  /// Parents of one authority entry (a merge); more is malformed.
  pub parents: usize,
  /// Statements of one signer (the key ID beside the kind).
  pub per_signer: usize,
}

impl Limits {
  /// What a plain member may have signed of the statements a node keeps.
  pub const PLAIN: usize = 256;
  /// What an admin may have.
  pub const ADMIN: usize = 16_384;

  /// A node's own statements of one space: bounded signer by signer. An
  /// admin's bound here; a plain member's (`PLAIN`) is kept by the store,
  /// which knows who is one.
  pub const LOCAL: Limits = Limits {
    statements: usize::MAX,
    bytes: usize::MAX,
    sigs_per_body: 4,
    parents: 32,
    per_signer: Limits::ADMIN,
  };
  /// One page of what a handshake may carry.
  pub const HANDSHAKE: Limits = Limits {
    statements: 64,
    bytes: 128 << 10,
    sigs_per_body: 1,
    parents: 32,
    per_signer: 64,
  };

  /// Whether `statements` is within these limits.
  pub fn check<'s>(
    &self,
    statements: impl IntoIterator<Item = &'s Signed>,
  ) -> Result<(), Overflow> {
    let mut count = 0usize;
    let mut bytes = 0usize;
    let mut variants: HashMap<(Hash, KeyId), BTreeSet<Sigs<'s>>> = HashMap::new();
    let mut signed: HashMap<KeyId, HashSet<Hash>> = HashMap::new();
    for s in statements {
      count += 1;
      bytes = bytes.saturating_add(s.size());
      if count > self.statements {
        return Err(Overflow::Statements(self.statements));
      }
      if bytes > self.bytes {
        return Err(Overflow::Bytes(self.bytes));
      }
      let (Some(signer), Some(sig)) = (s.signer, &s.sig) else {
        continue;
      };
      let hash = s.hash();
      let v = variants.entry((hash, signer)).or_default();
      v.insert((sig, &s.endorsement));
      if v.len() > self.sigs_per_body {
        return Err(Overflow::Signatures(hash));
      }
      let of = signed.entry(signer).or_default();
      of.insert(hash);
      if of.len() > self.per_signer {
        return Err(Overflow::Signer(signer));
      }
    }
    Ok(())
  }
}

type Sigs<'s> = (&'s DualSignature, &'s Option<DualSignature>);

/// An input refused for its size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overflow {
  Statements(usize),
  Bytes(usize),
  /// One body with more distinct signatures of one signer than the limit.
  Signatures(Hash),
  /// One signer with more statements than the limit.
  Signer(KeyId),
}

impl fmt::Display for Overflow {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Overflow::Statements(n) => write!(f, "more than {n} trust statements"),
      Overflow::Bytes(n) => write!(f, "trust statements over {n} bytes"),
      Overflow::Signatures(h) => write!(f, "statement {h} carries too many signatures"),
      Overflow::Signer(k) => write!(f, "too many trust statements signed by {k}"),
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
  /// admission whose signer is still an admin. Not read by the view.
  pub active: bool,
  /// Two or more candidate admissions.
  pub conflict: bool,
  /// The candidate admissions all let the space's acts.
  pub can_act: bool,
  /// A person or a machine, and a machine's roles (those every
  /// candidate admission gives).
  pub kind: MemberKind,
  /// The member's key bundle: one in a space, for good. It signs their
  /// delegations, revocations and departure, and their ID derives from it.
  pub key: KeyBundle,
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

/// One log, as the statements make it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Log {
  /// The device bundles its delegations bind it to: a checkpoint of any
  /// counts, and where two devices part it is a fork.
  pub devices: Vec<KeyBundle>,
  /// The pins of each revocation (one without a pin: no entry is owned).
  pub disowns: Vec<Pins>,
  pub route: Option<RouteHint>,
}

impl Log {
  /// The device of this log that signed `checkpoint`, if one did. A
  /// store keeps, for each device of a log, the checkpoints of its tips:
  /// the newest of the log alone could be another device's branch.
  pub fn signer(&self, checkpoint: &Checkpoint, cache: &mut Cache) -> Option<&KeyBundle> {
    self.devices.iter().find(|d| checkpoint.verify(d, cache))
  }
}

/// By what a member is in the space: their candidate admissions, taken
/// together.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Grant {
  /// Who signed them.
  by: BTreeSet<KeyId>,
  kind: u8,
  roles: u32,
  seq: u64,
  /// The admission first made.
  source: Source,
}

/// What a log's entries are judged by, acts aside (`SpaceRoster::basis`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Basis {
  devices: Vec<KeyId>,
  revoked: Vec<Pins>,
  /// The member's removals' and departure's pins; none: not a member.
  member: Option<(Vec<Pins>, Vec<Pins>)>,
  /// The roster heads the member was admitted under.
  under: Vec<Hash>,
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
  /// Statements of a kind, or of a version of a kind, this build does not
  /// know: kept and passed on as they are, with no effect here. Not
  /// empty: the space uses something newer, and what this build shows of
  /// it may lack a restriction it cannot read.
  pub newer: BTreeSet<Hash>,
  /// The statements that count: valid entries and the batches they
  /// name, well-formed admissions, removals, departures, delegations,
  /// revocations and routes. What is neither here, nor rejected, nor
  /// newer, waits for something not held (a roster head, a member).
  pub used: BTreeSet<Hash>,
  counted: BTreeMap<Hash, BTreeSet<KeyId>>,
  signers: BTreeMap<KeyId, MemberId>,
  history: History,
  grants: BTreeMap<MemberId, Grant>,
}

impl SpaceRoster {
  /// The admins any current head lists: `admins`, and those a fork leaves
  /// out.
  pub fn listed_admins(&self) -> BTreeSet<MemberId> {
    self
      .heads
      .iter()
      .filter_map(|h| self.admins_at(h))
      .flatten()
      .copied()
      .collect()
  }

  /// The members an entry listing `admins` has to re-issue, or they would
  /// not be active under it: those no admin of it admitted, and those with
  /// more than one admission standing.
  pub fn to_carry(&self, admins: &BTreeSet<MemberId>) -> Vec<ReissuedMember> {
    let keys: BTreeSet<KeyId> = admins
      .iter()
      .filter_map(|m| self.members.get(m))
      .map(|m| m.key.key_id())
      .collect();
    self
      .members
      .iter()
      .filter(|(_, m)| m.status == Status::Member)
      .filter_map(|(id, m)| Some((id, m, self.grants.get(id)?)))
      .filter(|(_, m, g)| m.conflict || g.by.is_disjoint(&keys))
      .map(|(id, m, g)| ReissuedMember {
        member: *id,
        name: m.name.clone(),
        initial_bundle: m.key.clone(),
        seq: g.seq,
        can_act: m.can_act,
        kind: g.kind,
        roles: g.roles,
        source: Some(g.source),
      })
      .collect()
  }

  pub fn forked(&self) -> bool {
    self.heads.len() > 1
  }

  /// A fork left no admin: nothing advances the roster but a recovery.
  pub fn frozen(&self) -> bool {
    !self.heads.is_empty() && self.admins.is_empty()
  }

  /// What the entries of a log are judged by (acts aside): two rosters
  /// with the same basis for a log place its entries alike.
  pub(crate) fn basis(&self, key: &(MemberId, LogId)) -> Basis {
    let log = self.logs.get(key);
    let under: Vec<Hash> = {
      let at: BTreeSet<usize> = self
        .history
        .admissions
        .get(&key.0)
        .into_iter()
        .flatten()
        .map(|a| a.auth)
        .collect();
      // By the entries' own hashes: nothing here is in proportion to
      // the roster's history.
      let mut under: Vec<Hash> = at.iter().map(|i| self.history.hashes[*i]).collect();
      under.sort();
      under
    };
    Basis {
      devices: log.map_or(vec![], |l| l.devices.iter().map(|d| d.key_id()).collect()),
      revoked: log.map_or(vec![], |l| l.disowns.clone()),
      member: self
        .members
        .get(&key.0)
        .map(|m| (m.cuts.clone(), m.disowns.clone())),
      under,
    }
  }

  /// Whether the two know the same roster heads.
  pub(crate) fn knows_alike(&self, other: &SpaceRoster) -> bool {
    self.history.index.len() == other.history.index.len()
      && self.history.index.keys().eq(other.history.index.keys())
  }

  /// Whether the space's acts count alike under the two.
  pub(crate) fn acts_alike(&self, other: &SpaceRoster) -> bool {
    self.heads == other.heads
      && self.solo == other.solo
      && self.founder == other.founder
      && self.history == other.history
  }

  /// Every pin the roster states, by the entry it names, with the logs
  /// it bounds.
  pub(crate) fn pin_tips(&self) -> HashMap<RecordHash, BTreeSet<(MemberId, LogId)>> {
    let mut out: HashMap<RecordHash, BTreeSet<(MemberId, LogId)>> = HashMap::new();
    let mut put = |m: &MemberId, sets: &[Pins]| {
      for (l, tip) in sets.iter().flatten() {
        out.entry(*tip).or_default().insert((*m, *l));
      }
    };
    for (m, member) in &self.members {
      put(m, &member.cuts);
      put(m, &member.disowns);
    }
    for ((m, _), log) in &self.logs {
      put(m, &log.disowns);
    }
    if let (Some(f), Some(solo)) = (&self.founder, &self.solo) {
      put(f, solo);
    }
    for (m, list) in &self.history.demotions {
      for (_, pins) in list {
        put(m, std::slice::from_ref(pins));
      }
    }
    for (m, list) in &self.history.admissions {
      for a in list {
        put(m, &a.pins);
      }
    }
    out
  }

  /// Takes the route statement `new` (signed by `device`, verified by the
  /// caller) as its log's, in place of `old`: what `evaluate` gives of
  /// the same statements with `new` for `old`, when `new` is the newer.
  /// A route grants nothing and bounds nothing, so a store need not
  /// evaluate the roster again for one.
  pub(crate) fn set_route(
    &mut self,
    key: &(MemberId, LogId),
    old: &[Hash],
    new: Hash,
    device: KeyId,
    hint: RouteHint,
  ) {
    for h in old {
      self.used.remove(h);
      self.counted.remove(h);
      self.rejected.remove(h);
    }
    self.used.insert(new);
    self.counted.insert(new, BTreeSet::from([device]));
    if let Some(log) = self.logs.get_mut(key) {
      log.route = Some(hint);
    }
  }

  /// The member a key signs for: their own key, or a device of a log of
  /// theirs. None: nobody of the space.
  pub fn whose(&self, key: &KeyId) -> Option<MemberId> {
    self.signers.get(key).copied()
  }

  /// Whether `signer`'s signature of the statement `hash` is one that
  /// counts (or, for one of a kind not known, verifies).
  pub fn counts(&self, hash: &Hash, signer: &KeyId) -> bool {
    self.counted.get(hash).is_some_and(|s| s.contains(signer))
  }

  /// The same roster with nothing said of the statements it could not
  /// read: what it would be had they never come.
  pub fn without_unread(mut self) -> SpaceRoster {
    for h in std::mem::take(&mut self.newer) {
      self.counted.remove(&h);
    }
    self
  }

  /// Whether a member is an admin in any roster head held.
  pub fn ever_admin(&self, member: &MemberId) -> bool {
    self.history.admins.iter().any(|a| a.contains(member))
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

/// Who signed, the signature, and a second one (an authority entry's).
type Variant = (KeyId, DualSignature, Option<DualSignature>);

/// One statement's body and every signature set seen for it.
struct Parsed<T> {
  body: T,
  bytes: Vec<u8>,
  code: u16,
  variants: Vec<Variant>,
}

impl<T> Parsed<T> {
  /// Signed by `bundle` as its signer, in any of the variants seen (one
  /// statement can arrive signed twice: hedged signatures differ).
  fn signed_by(&self, bundle: &KeyBundle, cache: &mut Cache) -> bool {
    let id = bundle.key_id();
    let m = signed_bytes(self.code, &id, &self.bytes);
    self
      .variants
      .iter()
      .any(|(by, s, _)| *by == id && cache.verify(bundle, DOMAIN, &m, s))
  }

  /// Endorsed by `bundle`, in a variant signed by `signer`.
  fn endorsed_by(&self, bundle: &KeyBundle, signer: &KeyId, cache: &mut Cache) -> bool {
    let m = signed_bytes(self.code, signer, &self.bytes);
    self
      .variants
      .iter()
      .filter(|(by, ..)| by == signer)
      .filter_map(|(_, _, e)| e.as_ref())
      .any(|e| cache.verify(bundle, ENDORSEMENT, &m, e))
  }

  /// Who claims to have signed it, each once, in order.
  fn signers(&self) -> BTreeSet<KeyId> {
    self.variants.iter().map(|v| v.0).collect()
  }
}

#[derive(Default)]
struct Bodies {
  authority: BTreeMap<Hash, Parsed<Authority>>,
  batch: BTreeMap<Hash, ReissuedBatch>,
  admission: BTreeMap<Hash, Parsed<Admission>>,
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
  // Only an authority entry takes a second signature; a
  // variant with one on anything else is not a signature of it.
  if s.endorsement.is_some() && T::KIND != Kind::Authority {
    return;
  }
  let (Some(signer), Some(sig)) = (s.signer, &s.sig) else {
    return; // not signed: nothing of it counts
  };
  let variant = (signer, sig.clone(), s.endorsement.clone());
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
        code: T::KIND.code(),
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

/// Each member's key bundle. A member's ID is derived from it, so a
/// bundle proves by itself whose it is, wherever it is read.
fn member_keys(pin: &SpaceId, bodies: &Bodies) -> BTreeMap<MemberId, KeyBundle> {
  let mut keys: BTreeMap<MemberId, KeyBundle> = BTreeMap::new();
  let mut put = |b: &KeyBundle, kind: u8| {
    if b.check().is_ok() {
      keys
        .entry(MemberId::derive_as(pin, b, kind))
        .or_insert_with(|| b.clone());
    }
  };
  for p in bodies.authority.values() {
    p.body.admins.iter().for_each(|a| put(&a.bundle, 0));
  }
  for b in bodies.batch.values() {
    b.items.iter().for_each(|i| put(&i.initial_bundle, i.kind));
  }
  for p in bodies.admission.values() {
    put(&p.body.initial_bundle, p.body.kind);
  }
  keys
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
  /// The admin by whom it is valid.
  signer: KeyId,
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
    signer: KeyId,
  ) {
    self.index.insert(hash, self.entries.len());
    self.entries.push(Entry {
      hash,
      body,
      parents,
      anc,
      admins,
      signer,
    });
  }
}

/// An authority entry's admins, if its shape is right: admins well-formed
/// and distinct, each bundle one of its member's own key chain (so an
/// admin cannot be listed under someone else's ID), parents distinct and
/// not too many.
fn entry_admins(pin: &SpaceId, a: &Authority, limits: &Limits) -> Result<AdminSet, String> {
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
    if MemberId::derive(pin, &ad.bundle) != member {
      return Err("an admin's bundle is not that member's key".into());
    }
    if !members.insert(member) || out.insert(key, (member, ad.bundle.clone())).is_some() {
      return Err("an admin listed twice".into());
    }
  }
  Ok(out)
}

/// The signer by whom a well-shaped entry is valid (the least such key),
/// else why it is not.
fn entry_signer(
  p: &Parsed<Authority>,
  own: &AdminSet,
  history_astar: &AdminSet,
  settled: Option<&AdminSet>,
  cache: &mut Cache,
) -> Result<KeyId, &'static str> {
  let mut why = "not signed";
  for signer in p.signers() {
    match entry_fault(p, &signer, own, history_astar, settled, cache) {
      None => return Ok(signer),
      Some(w) => why = w,
    }
  }
  Err(why)
}

/// Why a well-shaped entry is not valid as signed by `by`, else `None`.
fn entry_fault(
  p: &Parsed<Authority>,
  by: &KeyId,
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
    let (Some((_, signer)), Some(endorser)) = (settled.get(by), a.endorser) else {
      return Some("a recovery is signed by both admins of the frozen roster");
    };
    let Some((_, other)) = settled.get(&endorser).filter(|_| endorser != *by) else {
      return Some("a recovery is signed by both admins of the frozen roster");
    };
    if !p.signed_by(signer, cache) || !p.endorsed_by(other, by, cache) {
      return Some("bad signature");
    }
  } else {
    match history_astar.get(by) {
      Some((_, bundle)) if p.signed_by(bundle, cache) => {}
      Some(_) => return Some("bad signature"),
      None => return Some("its signer is not an admin of the history it names"),
    }
    if let Some(e) = &a.endorser {
      match own.get(e) {
        Some((_, bundle)) if p.endorsed_by(bundle, by, cache) => {}
        Some(_) => return Some("bad endorsement"),
        None => return Some("its endorser is not an admin it lists"),
      }
    }
  }
  if a.reissued.is_some() && !own.contains_key(&a.endorser.unwrap_or(*by)) {
    return Some("it re-issues, but neither its signer nor an endorser is an admin it lists");
  }
  None
}

fn build_chain<'a>(
  pin: &SpaceId,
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
  let mut admins: HashMap<Hash, AdminSet> = HashMap::new();
  for (h, p) in &bodies.authority {
    match entry_admins(pin, &p.body, limits) {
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
      let signer = match entry_signer(p, &own, &own, None, cache) {
        Ok(s) => s,
        Err(why) => {
          rejected.insert(h, format!("the genesis: {why}"));
          continue;
        }
      };
      let mut anc = Bits::new(size);
      anc.insert(chain.entries.len());
      chain.push(h, a, vec![], anc, own, signer);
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
    // One parent that has every other as an ancestor (always so for an
    // entry of one parent): the history is that parent's, its one head,
    // and `astar` of it is that entry's admins, the latest settled entry
    // being it. What `astar` would give, without a pass over the history
    // for every entry of a long chain.
    let top = parents
      .iter()
      .copied()
      .find(|p| parents.iter().all(|q| chain.le(*q, *p)));
    let (astar, settled) = match top {
      Some(p) => (chain.entries[p].admins.clone(), vec![p]),
      None => chain.astar(&history),
    };
    // (Held against the pass it stands for wherever the tests run.)
    debug_assert!(top.is_none() || chain.astar(&history) == (astar.clone(), settled.clone()));
    let settled = match settled.as_slice() {
      [one] => Some(&chain.entries[*one].admins),
      _ => None,
    };
    let signer = match entry_signer(p, &own, &astar, settled, cache) {
      Ok(s) => s,
      Err(why) => {
        rejected.insert(h, why.into());
        continue;
      }
    };
    history.insert(chain.entries.len());
    chain.push(h, a, parents, history, own, signer);
  }
  chain
}

/// What an admission grants, compared to tell a conflict from a duplicate.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Content {
  name: String,
  can_act: bool,
  kind: u8,
  roles: u32,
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
  /// The entries' hashes, by index.
  hashes: Vec<Hash>,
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

/// A log's delegations: the device bundles they bind.
type Bound = BTreeMap<KeyId, KeyBundle>;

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
  let mut newer = BTreeSet::new();
  // Of a kind or version not known: checked against their signer below.
  let mut unread: Vec<&Signed> = Vec::new();
  let mut bodies = Bodies::default();
  for s in statements {
    let hash = s.hash();
    if s.size() > MAX_STATEMENT {
      rejected.insert(hash, "too large".into());
      continue;
    }
    // A kind, or a version of a kind, this build does not know: carried,
    // counted in the bounds above, with no effect, and said.
    let Some(kind) = s.kind() else {
      unread.push(s);
      continue;
    };
    match postcard::take_from_bytes::<u32>(&s.body) {
      Ok((VERSION, _)) => {}
      Ok(_) => {
        unread.push(s);
        continue;
      }
      Err(e) => {
        rejected.insert(hash, e.to_string());
        continue;
      }
    }
    match kind {
      Kind::Authority => add(&mut bodies.authority, pin, hash, s, &mut rejected),
      Kind::Admission => add(&mut bodies.admission, pin, hash, s, &mut rejected),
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

  let keys = member_keys(pin, &bodies);
  let chain = build_chain(pin, &bodies, limits, &mut rejected, cache);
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
  let mut used: BTreeSet<Hash> = chain.entries.iter().map(|e| e.hash).collect();
  let mut counted: BTreeMap<Hash, BTreeSet<KeyId>> = chain
    .entries
    .iter()
    .map(|e| (e.hash, BTreeSet::from([e.signer])))
    .collect();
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
      kind: 0,
      roles: 0,
    };
    let group = groups.entry((founder, 0, 0, c)).or_default();
    group.origins.push(Origin {
      by: g.signer,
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
      if r.initial_bundle.check().is_err()
        || MemberId::derive_as(pin, &r.initial_bundle, r.kind) != r.member
      {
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
    used.insert(bh);
    let by = e.body.endorser.unwrap_or(e.signer);
    for (r, source) in items {
      let c = Content {
        name: r.name.clone(),
        // A machine has no power to act for the space.
        can_act: r.can_act && r.kind == 0,
        kind: r.kind,
        roles: r.roles,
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
    if a.initial_bundle.check().is_err()
      || MemberId::derive_as(pin, &a.initial_bundle, a.kind) != a.member
    {
      rejected.insert(*h, "its member is not the one its bundle derives".into());
      continue;
    }
    let Some(&ai) = chain.index.get(&a.authority) else {
      continue; // its authority entry is not known (yet), or not valid
    };
    // Every admin of that entry who signed it.
    let admins = &chain.entries[ai].admins;
    let signers: Vec<KeyId> = p
      .signers()
      .into_iter()
      .filter(|s| admins.get(s).is_some_and(|(_, b)| p.signed_by(b, cache)))
      .collect();
    if signers.is_empty() {
      rejected.insert(*h, "not signed by an admin of its authority".into());
      continue;
    }
    used.insert(*h);
    counted
      .entry(*h)
      .or_default()
      .extend(signers.iter().copied());
    let c = Content {
      name: a.name.clone(),
      can_act: a.can_act && a.kind == 0,
      kind: a.kind,
      roles: a.roles,
    };
    let group = groups.entry((a.member, ai, a.seq, c)).or_default();
    for by in signers {
      group.origins.push(Origin {
        by,
        entry: None,
        source: None,
      });
    }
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
    let admins = &chain.entries[ri].admins;
    let signers: Vec<KeyId> = p
      .signers()
      .into_iter()
      .filter(|s| admins.get(s).is_some_and(|(_, b)| p.signed_by(b, cache)))
      .collect();
    if signers.is_empty() {
      rejected.insert(*h, "not signed by an admin of its authority".into());
      continue;
    }
    used.insert(*h);
    for by in signers {
      counted.entry(*h).or_default().insert(by);
      removals.entry(r.member).or_default().push(Cover {
        through_seq: r.through_seq,
        authority: ri,
        by: Some(by),
        pins: sorted(r.pins.clone()),
      });
    }
  }
  let mut departures: BTreeMap<MemberId, Vec<Cover>> = BTreeMap::new();
  for (h, p) in &bodies.departure {
    let d = &p.body;
    let Some(&di) = chain.index.get(&d.authority) else {
      continue;
    };
    let ok = keys.get(&d.member).is_some_and(|k| p.signed_by(k, cache));
    if !ok {
      rejected.insert(*h, "not signed by the member's key".into());
      continue;
    }
    used.insert(*h);
    counted
      .entry(*h)
      .or_default()
      .insert(keys[&d.member].key_id());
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
  let mut grants = BTreeMap::new();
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
    // The kind is the ID's; of the roles, those every candidate gives.
    let roles = candidates
      .iter()
      .fold(u32::MAX, |r, (_, _, c, _)| r & c.roles);
    let kind = MemberKind::of(candidates.first().map_or(0, |(_, _, c, _)| c.kind), roles);
    let first = candidates
      .iter()
      .flat_map(|(a, s, _, g)| {
        g.origins.iter().map(|o| {
          let (at, seq) = o.source.unwrap_or((*a, *s));
          Source {
            authority: chain.entries[at].hash,
            seq,
          }
        })
      })
      .min();
    if let Some(source) = first {
      let grant = Grant {
        by: candidates
          .iter()
          .flat_map(|(_, _, _, g)| g.origins.iter().map(|o| o.by))
          .collect(),
        kind: candidates[0].2.kind,
        roles,
        seq: candidates.iter().map(|c| c.1).max().unwrap_or_default(),
        source,
      };
      grants.insert(*member, grant);
    }
    members.insert(
      *member,
      Member {
        name,
        status,
        active: status == Status::Member && !conflict && current,
        conflict,
        can_act: candidates.iter().all(|(_, _, c, _)| c.can_act),
        kind,
        key: key.clone(),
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
    // Of a person: admitting a machine does not end the founder's time
    // alone.
    .filter(|((m, _, _, c), _)| Some(*m) != founder && c.kind == 0)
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

  // Logs. A member's one key signs their delegations and revocations.
  // Two delegations of a log to different devices both hold.
  let mut bound: BTreeMap<(MemberId, LogId), Bound> = BTreeMap::new();
  for (h, p) in &bodies.delegation {
    let d = &p.body;
    let Some(key) = keys.get(&d.member) else {
      continue; // the member is not known (yet)
    };
    if d.device_bundle.check().is_err() || !p.signed_by(key, cache) {
      rejected.insert(*h, "not signed by the member's key".into());
      continue;
    }
    used.insert(*h);
    counted.entry(*h).or_default().insert(key.key_id());
    bound
      .entry((d.member, d.log))
      .or_default()
      .insert(d.device_bundle.key_id(), d.device_bundle.clone());
  }
  let mut logs: BTreeMap<(MemberId, LogId), Log> = bound
    .into_iter()
    .map(|(k, devices)| {
      let log = Log {
        devices: devices.into_values().collect(),
        disowns: vec![],
        route: None,
      };
      (k, log)
    })
    .collect();
  let mut revoked: BTreeMap<(MemberId, LogId), BTreeSet<Pins>> = BTreeMap::new();
  for (h, p) in &bodies.revocation {
    let r = &p.body;
    let ok = keys.get(&r.member).is_some_and(|k| p.signed_by(k, cache));
    if !ok {
      rejected.insert(*h, "not signed by the member's key".into());
      continue;
    }
    used.insert(*h);
    counted
      .entry(*h)
      .or_default()
      .insert(keys[&r.member].key_id());
    let pins = r.pin.iter().map(|pin| (r.log, *pin)).collect();
    revoked.entry((r.member, r.log)).or_default().insert(pins);
  }
  for (k, pins) in revoked {
    let log = logs.entry(k).or_insert(Log {
      devices: vec![],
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
    // A route grants nothing, and nobody who left or was removed has one
    // kept for them.
    if members
      .get(&r.member)
      .is_some_and(|m| m.status != Status::Member)
    {
      rejected.insert(*h, "its member is not in the space".into());
      continue;
    }
    let Some(device) = log.devices.iter().find(|d| p.signed_by(d, cache)) else {
      rejected.insert(*h, "not signed by a device of its log".into());
      continue;
    };
    used.insert(*h);
    counted.entry(*h).or_default().insert(device.key_id());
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

  // Who signs for whom: a member by their key, a log's devices for its
  // member. Then what could not be read: carried when one of them signed
  // it, refused otherwise (nobody of the space vouches for it).
  let mut signers: BTreeMap<KeyId, MemberId> = BTreeMap::new();
  let mut bundles: BTreeMap<KeyId, &KeyBundle> = BTreeMap::new();
  for ((m, _), log) in &logs {
    for d in &log.devices {
      signers.insert(d.key_id(), *m);
      bundles.insert(d.key_id(), d);
    }
  }
  for m in members.keys() {
    if let Some(k) = keys.get(m) {
      signers.insert(k.key_id(), *m);
      bundles.insert(k.key_id(), k);
    }
  }
  for s in unread {
    let hash = s.hash();
    let by = s.signer.and_then(|k| bundles.get(&k).map(|b| (k, *b)));
    match by {
      Some((k, bundle)) if s.verify(bundle, cache) => {
        newer.insert(hash);
        counted.entry(hash).or_default().insert(k);
      }
      _ => {
        rejected
          .entry(hash)
          .or_insert_with(|| "of a kind not known, and signed by nobody of the space".into());
      }
    }
  }
  // One body may come signed by several: what one signer makes count is
  // not set aside for another's bad signature.
  rejected.retain(|h, _| !used.contains(h) && !newer.contains(h));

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
    hashes: chain.entries.iter().map(|e| e.hash).collect(),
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
    newer,
    used,
    counted,
    signers,
    history,
    grants,
  })
}
