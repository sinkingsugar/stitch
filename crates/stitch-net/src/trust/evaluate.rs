//! `evaluate` (design §2.6, Peer identity v2 §3): who has access, as a pure
//! function of the pinned genesis and the **set** of statements. Never of
//! their order, of earlier results, or of where they came from.
//!
//! The admin set alone is ordered, by the authority chain; admissions and
//! revocations are sets, each naming the authority head it was signed
//! under. In steps:
//! 1. Statements are decoded; those of another fleet, version or shape are
//!    set aside. Signatures are checked once the signer's bundle is known.
//! 2. An authority entry is valid when its parents are, and its signer is
//!    in `A*` of the history it names (for one parent: an admin of it). The
//!    genesis is valid by the pin.
//! 3. `A*`: with one head, its admins; with a fork, the intersection over
//!    every entry not settled (an ancestor of every head) and the latest
//!    settled ones. What any branch removed is removed.
//! 4. An admission is well-formed when its authority entry is valid and
//!    its signer an admin of that entry (re-issues inside an entry are its
//!    signer's). B blocks A (same node) when A's authority is a strict
//!    ancestor of B's, or they share it and B's seq is higher. Candidates:
//!    what nothing blocks (two different ones at one authority and seq are
//!    both candidates: a conflict).
//! 5. A revocation is well-formed when its authority entry is valid and its
//!    signer an admin of it, or a bundle of the node itself (which revokes
//!    only admissions binding that bundle). It covers admissions of its
//!    node with `seq <= through_seq` under an authority at or before its
//!    own. A covered admission's bundle is dead under that authority and
//!    before it, whatever admission binds it there.
//! 6. Access: exactly one candidate, one of whose signers is in `A*`, not
//!    covered, its bundle not dead. Two or more: a conflict, denied.

use std::collections::{BTreeMap, BTreeSet};

use super::keys::{DualSignature, Hash, KeyBundle, KeyId, NodeId};
use super::statement::{
  Admission, Authority, Body, DeviceKey, FleetPin, Kind, MAX_STATEMENT, Revocation, Route, Signed,
  VERSION, decode_exact,
};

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

/// One statement's body bytes and every signature seen for it.
struct Parsed<T> {
  body: T,
  sigs: Vec<DualSignature>,
  kind: Kind,
  bytes: Vec<u8>,
}

impl<T> Parsed<T> {
  /// Verifies with any of the signatures seen (one statement can arrive
  /// signed twice: hedged signatures differ).
  fn verifies(&self, bundle: &KeyBundle, cache: &mut Cache) -> bool {
    self
      .sigs
      .iter()
      .any(|s| cache.verify(bundle, self.kind, &self.bytes, s))
  }
}

/// Signature checks already made, by what was checked: `evaluate` runs
/// again whenever a statement arrives, and an ML-DSA verification is the
/// costly part. Only a memo: the roster is the same with or without it.
#[derive(Default)]
pub struct Cache {
  seen: BTreeMap<[u8; 32], bool>,
}

impl Cache {
  fn verify(&mut self, bundle: &KeyBundle, kind: Kind, body: &[u8], sig: &DualSignature) -> bool {
    let mut h = blake3::Hasher::new_derive_key("stitch trust verification cache 1");
    h.update(&bundle.key_id().0);
    h.update(&super::statement::hash_of(kind, body).0);
    h.update(&(sig.ed25519.len() as u64).to_le_bytes());
    h.update(&sig.ed25519);
    h.update(&sig.ml_dsa_65);
    *self
      .seen
      .entry(*h.finalize().as_bytes())
      .or_insert_with(|| bundle.verify(kind.domain(), body, sig))
  }
}

#[derive(Default)]
struct Bodies {
  authority: BTreeMap<Hash, Parsed<Authority>>,
  admission: BTreeMap<Hash, Parsed<Admission>>,
  revocation: BTreeMap<Hash, Parsed<Revocation>>,
  route: BTreeMap<Hash, Parsed<Route>>,
  device: BTreeMap<Hash, Parsed<DeviceKey>>,
}

fn add<T: Body>(
  map: &mut BTreeMap<Hash, Parsed<T>>,
  pin: &FleetPin,
  hash: Hash,
  s: &Signed,
  rejected: &mut BTreeMap<Hash, String>,
) {
  if let Some(p) = map.get_mut(&hash) {
    if !p.sigs.contains(&s.sig) {
      p.sigs.push(s.sig.clone());
    }
    return;
  }
  let body: T = match decode_exact(&s.body) {
    Ok(b) => b,
    Err(e) => {
      rejected.insert(hash, e.to_string());
      return;
    }
  };
  if body.version() != VERSION {
    rejected.insert(hash, format!("version {}", body.version()));
    return;
  }
  if body.fleet() != pin.fleet {
    rejected.insert(hash, "another fleet".into());
    return;
  }
  map.insert(
    hash,
    Parsed {
      body,
      sigs: vec![s.sig.clone()],
      kind: s.kind,
      bytes: s.body.clone(),
    },
  );
}

/// The valid authority entries, with each one's ancestors (itself included).
struct Chain<'a> {
  entries: BTreeMap<Hash, (&'a Authority, BTreeSet<Hash>)>,
}

/// An admin as `A*` holds it.
type AdminSet = BTreeMap<KeyId, (NodeId, KeyBundle)>;

fn admins_of(a: &Authority) -> AdminSet {
  a.admins
    .iter()
    .map(|ad| (ad.bundle.key_id(), (ad.node, ad.bundle.clone())))
    .collect()
}

impl Chain<'_> {
  /// `a <= b`: `a` is `b` or an ancestor of it.
  fn le(&self, a: &Hash, b: &Hash) -> bool {
    self.entries.get(b).is_some_and(|(_, anc)| anc.contains(a))
  }

  /// The heads of `sub` (a set closed under ancestry): no entry of it
  /// descends from them.
  fn heads(&self, sub: &BTreeSet<Hash>) -> BTreeSet<Hash> {
    sub
      .iter()
      .filter(|e| !sub.iter().any(|f| f != *e && self.le(e, f)))
      .copied()
      .collect()
  }

  /// `A*` of `sub`: one head, its admins; several, the intersection over
  /// the entries not settled and the latest settled ones.
  fn astar(&self, sub: &BTreeSet<Hash>) -> AdminSet {
    let heads = self.heads(sub);
    let settled: BTreeSet<Hash> = sub
      .iter()
      .filter(|e| heads.iter().all(|h| self.le(e, h)))
      .copied()
      .collect();
    let latest_settled = self.heads(&settled);
    let mut out: Option<AdminSet> = None;
    for e in sub
      .iter()
      .filter(|e| !settled.contains(e) || latest_settled.contains(e))
    {
      let admins = admins_of(self.entries[e].0);
      out = Some(match out {
        None => admins,
        Some(acc) => acc
          .into_iter()
          .filter(|(k, v)| admins.get(k).is_some_and(|w| w.0 == v.0))
          .collect(),
      });
    }
    out.unwrap_or_default()
  }
}

/// An authority entry's own shape: admins well-formed and distinct.
fn entry_shape(a: &Authority) -> Result<(), String> {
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
  let parents: BTreeSet<_> = a.parents.iter().collect();
  if parents.len() != a.parents.len() {
    return Err("a parent listed twice".into());
  }
  Ok(())
}

fn validate_chain<'a>(
  pin: &FleetPin,
  bodies: &'a Bodies,
  rejected: &mut BTreeMap<Hash, String>,
  cache: &mut Cache,
) -> Chain<'a> {
  let mut chain = Chain {
    entries: BTreeMap::new(),
  };
  for (h, p) in &bodies.authority {
    if let Err(why) = entry_shape(&p.body) {
      rejected.insert(*h, why);
    }
  }
  // Valid entries are added in waves: an entry once its parents are all
  // valid. The result is the same set whatever the waves' order.
  loop {
    let mut added = Vec::new();
    for (h, p) in &bodies.authority {
      if chain.entries.contains_key(h) || rejected.contains_key(h) {
        continue;
      }
      let a = &p.body;
      if a.parents.is_empty() {
        if *h != pin.genesis {
          rejected.insert(*h, "a root that is not the pinned genesis".into());
          continue;
        }
        let admins = admins_of(a);
        let ok = a.home.is_some()
          && admins
            .get(&a.signer)
            .is_some_and(|(_, bundle)| p.verifies(bundle, cache));
        if ok {
          added.push((*h, BTreeSet::from([*h])));
        } else {
          rejected.insert(*h, "the genesis is not signed by its seed".into());
        }
        continue;
      }
      if !a.parents.iter().all(|q| chain.entries.contains_key(q)) {
        continue;
      }
      if a.home.is_some() {
        rejected.insert(*h, "only the genesis names the home workspace".into());
        continue;
      }
      let mut history = BTreeSet::new();
      for q in &a.parents {
        history.extend(chain.entries[q].1.iter().copied());
      }
      let astar = chain.astar(&history);
      match astar.get(&a.signer) {
        Some((_, bundle)) if p.verifies(bundle, cache) => {
          history.insert(*h);
          added.push((*h, history));
        }
        Some(_) => {
          rejected.insert(*h, "bad signature".into());
        }
        None => {
          rejected.insert(
            *h,
            "its signer is not an admin of the history it names".into(),
          );
        }
      }
    }
    if added.is_empty() {
      break;
    }
    for (h, anc) in added {
      chain.entries.insert(h, (&bodies.authority[&h].body, anc));
    }
  }
  chain
}

/// What an admission grants, compared to tell a conflict from a duplicate.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Content {
  name: String,
  key: KeyId,
  legacy_endpoint: Option<[u8; 32]>,
}

/// A well-formed admission, with every signer that signed the same thing.
struct Wf {
  bundle: KeyBundle,
  signers: BTreeSet<KeyId>,
}

/// Well-formed admissions grouped by `(node, authority, seq, content)`.
type Admissions = BTreeMap<(NodeId, Hash, u64, Content), Wf>;

/// A well-formed revocation: its node, through seq, authority, and for a
/// node revoking itself, the only bundle it reaches.
struct Rev {
  node: NodeId,
  through_seq: u64,
  authority: Hash,
  only: Option<KeyId>,
}

/// Decides who has access (design §2.6, Peer identity v2 §3).
pub fn evaluate<'s>(pin: &FleetPin, statements: impl IntoIterator<Item = &'s Signed>) -> Roster {
  evaluate_with(pin, statements, &mut Cache::default())
}

/// `evaluate`, with signature checks remembered in `cache` from one call to
/// the next.
pub fn evaluate_with<'s>(
  pin: &FleetPin,
  statements: impl IntoIterator<Item = &'s Signed>,
  cache: &mut Cache,
) -> Roster {
  let mut rejected = BTreeMap::new();
  let mut bodies = Bodies::default();
  for s in statements {
    let hash = s.hash();
    if s.body.len() + s.sig.ed25519.len() + s.sig.ml_dsa_65.len() > MAX_STATEMENT {
      rejected.insert(hash, "too large".into());
      continue;
    }
    match s.kind {
      Kind::Authority => add(&mut bodies.authority, pin, hash, s, &mut rejected),
      Kind::Admission => add(&mut bodies.admission, pin, hash, s, &mut rejected),
      Kind::Revocation => add(&mut bodies.revocation, pin, hash, s, &mut rejected),
      Kind::Route => add(&mut bodies.route, pin, hash, s, &mut rejected),
      Kind::Device => add(&mut bodies.device, pin, hash, s, &mut rejected),
    }
  }

  let chain = validate_chain(pin, &bodies, &mut rejected, cache);
  let all: BTreeSet<Hash> = chain.entries.keys().copied().collect();
  let heads = chain.heads(&all);
  let astar = chain.astar(&all);

  // Admissions: re-issues inside valid entries, then separate ones.
  let mut adms: Admissions = BTreeMap::new();
  let mut put = |node: NodeId, authority: Hash, seq: u64, c: Content, b: &KeyBundle, by: KeyId| {
    adms
      .entry((node, authority, seq, c))
      .or_insert_with(|| Wf {
        bundle: b.clone(),
        signers: BTreeSet::new(),
      })
      .signers
      .insert(by);
  };
  for (h, (a, _)) in &chain.entries {
    for r in &a.reissued {
      if r.bundle.check().is_err() {
        continue;
      }
      let c = Content {
        name: r.name.clone(),
        key: r.bundle.key_id(),
        legacy_endpoint: r.legacy_endpoint,
      };
      put(r.node, *h, r.seq, c, &r.bundle, a.signer);
    }
  }
  for (h, p) in &bodies.admission {
    let a = &p.body;
    let Some((entry, _)) = chain.entries.get(&a.authority) else {
      continue; // its authority entry is not known (yet), or not valid
    };
    if let Err(e) = a.bundle.check() {
      rejected.insert(*h, e.to_string());
      continue;
    }
    let Some((_, bundle)) = admins_of(entry).remove(&a.signer) else {
      rejected.insert(*h, "its signer is not an admin of its authority".into());
      continue;
    };
    if !p.verifies(&bundle, cache) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
    let c = Content {
      name: a.name.clone(),
      key: a.bundle.key_id(),
      legacy_endpoint: a.legacy_endpoint,
    };
    put(a.node, a.authority, a.seq, c, &a.bundle, a.signer);
  }

  // Revocations.
  let mut revs = Vec::new();
  for (h, p) in &bodies.revocation {
    let r = &p.body;
    let Some((entry, _)) = chain.entries.get(&r.authority) else {
      continue;
    };
    let as_admin = admins_of(entry)
      .remove(&r.signer)
      .is_some_and(|(_, b)| p.verifies(&b, cache));
    let only = if as_admin {
      None
    } else {
      // A node revoking itself, with a bundle one of its admissions binds.
      let own = adms
        .iter()
        .find(|((n, ..), wf)| *n == r.node && wf.bundle.key_id() == r.signer);
      match own {
        Some((_, wf)) if p.verifies(&wf.bundle, cache) => Some(r.signer),
        _ => {
          rejected.insert(
            *h,
            "not signed by an admin of its authority nor by the node".into(),
          );
          continue;
        }
      }
    };
    revs.push(Rev {
      node: r.node,
      through_seq: r.through_seq,
      authority: r.authority,
      only,
    });
  }
  let covered = |node: &NodeId, authority: &Hash, seq: u64, key: &KeyId| {
    revs.iter().any(|r| {
      r.node == *node
        && seq <= r.through_seq
        && chain.le(authority, &r.authority)
        && r.only.as_ref().is_none_or(|k| k == key)
    })
  };
  // A covered admission's bundle is dead under that revocation's authority
  // and before it: a replay, or a new admission binding it there, is
  // denied. Not after: a revocation reaches only what its signer could
  // have known (a removed admin's, nothing re-issued since).
  let mut dead: Vec<(KeyId, Hash)> = Vec::new();
  for (n, a, s, c) in adms.keys() {
    for r in &revs {
      let covers = r.node == *n
        && *s <= r.through_seq
        && chain.le(a, &r.authority)
        && r.only.as_ref().is_none_or(|k| *k == c.key);
      if covers {
        dead.push((c.key, r.authority));
      }
    }
  }
  let is_dead = |key: &KeyId, authority: &Hash| {
    dead
      .iter()
      .any(|(k, at)| k == key && chain.le(authority, at))
  };

  // Candidates, and access.
  let mut by_node: BTreeMap<NodeId, Vec<(&Hash, u64, &Content, &Wf)>> = BTreeMap::new();
  for ((n, a, s, c), wf) in &adms {
    by_node.entry(*n).or_default().push((a, *s, c, wf));
  }
  let mut access = BTreeMap::new();
  let mut conflicts = BTreeSet::new();
  for (node, group) in &by_node {
    // Two different admissions at one authority and seq block neither:
    // both stay candidates, which is the conflict.
    let blocked = |(a, s, _, _): &(&Hash, u64, &Content, &Wf)| {
      group
        .iter()
        .any(|(b, t, _, _)| (a != b && chain.le(a, b)) || (a == b && *t > *s))
    };
    let candidates: Vec<_> = group.iter().filter(|x| !blocked(x)).collect();
    match candidates.as_slice() {
      [] => {}
      [(a, s, c, wf)] => {
        let current = wf.signers.iter().any(|k| astar.contains_key(k));
        if current && !covered(node, a, *s, &c.key) && !is_dead(&c.key, a) {
          access.insert(
            *node,
            Member {
              name: c.name.clone(),
              bundle: wf.bundle.clone(),
              key: c.key,
              seq: *s,
              authority: **a,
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
    if !p.verifies(&m.bundle, cache) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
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
    if !p.verifies(&m.bundle, cache) {
      rejected.insert(*h, "bad signature".into());
      continue;
    }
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
