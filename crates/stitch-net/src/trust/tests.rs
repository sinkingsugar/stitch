//! `evaluate`'s tests (design §2.6, Peer identity v2 §10): the cases one by
//! one, the regressions the review asked for by name, the bounds, then the
//! release gates as property tests over generated fleets: order invariance
//! (14) and revocation monotonicity (15).

use std::collections::BTreeSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::*;

/// A device of the tests: its node, name, bundle, and a second bundle for
/// rotations.
struct Dev {
  node: NodeId,
  name: String,
  key: SecretBundle,
  alt: SecretBundle,
}

/// Keys are slow to make in debug builds: the devices are made once.
fn devs() -> &'static [Dev] {
  static DEVS: OnceLock<Vec<Dev>> = OnceLock::new();
  DEVS.get_or_init(|| {
    [
      "seed", "phone", "laptop", "server", "tablet", "mini", "outsider",
    ]
    .iter()
    .map(|n| Dev {
      node: NodeId::generate(),
      name: (*n).into(),
      key: SecretBundle::generate(),
      alt: SecretBundle::generate(),
    })
    .collect()
  })
}

/// The secret of a bundle the tests hold.
fn secret_of(key: &KeyId) -> Option<&'static SecretBundle> {
  devs()
    .iter()
    .flat_map(|d| [&d.key, &d.alt])
    .find(|s| s.key_id() == *key)
}

const FLEET: FleetId = FleetId([7; 16]);

/// An admin as an entry lists it.
type Adm<'a> = (NodeId, &'a KeyBundle);

fn adm(d: &Dev) -> Adm<'_> {
  (d.node, d.key.public())
}

fn adm_alt(d: &Dev) -> Adm<'_> {
  (d.node, d.alt.public())
}

fn body(
  by: &SecretBundle,
  parents: &[Hash],
  admins: &[Adm],
  reissued: Option<Hash>,
  endorser: Option<KeyId>,
) -> Authority {
  Authority {
    version: VERSION,
    fleet: FLEET,
    parents: parents.to_vec(),
    admins: admins
      .iter()
      .map(|(node, bundle)| Admin {
        node: *node,
        bundle: (*bundle).clone(),
      })
      .collect(),
    home: None,
    reissued,
    endorser,
    issued_at: 1,
    signer: by.key_id(),
  }
}

fn genesis(fleet: FleetId, seed: &Dev) -> Signed {
  let mut b = body(&seed.key, &[], &[adm(seed)], None, None);
  b.fleet = fleet;
  b.home = Some("r-home".into());
  Signed::sign(&seed.key, &b)
}

fn pin_of(g: &Signed) -> FleetPin {
  FleetPin::of(g).unwrap()
}

/// An entry that re-issues nothing.
fn entry(by: &SecretBundle, parents: &[Hash], admins: &[&Dev]) -> Signed {
  let admins: Vec<Adm> = admins.iter().map(|d| adm(d)).collect();
  Signed::sign(by, &body(by, parents, &admins, None, None))
}

/// An entry that re-issues, and its batch: one record.
struct Re {
  e: Signed,
  b: Signed,
}

impl Re {
  fn hash(&self) -> Hash {
    self.e.hash()
  }
}

fn batch(items: Vec<Reissue>) -> Signed {
  Signed::batch(&ReissuedBatch {
    version: VERSION,
    fleet: FLEET,
    items,
  })
}

fn entry_re(by: &SecretBundle, parents: &[Hash], admins: &[Adm], items: Vec<Reissue>) -> Re {
  let b = batch(items);
  let e = Signed::sign(by, &body(by, parents, admins, Some(b.hash()), None));
  Re { e, b }
}

fn entry_endorsed(
  by: &SecretBundle,
  endorser: &SecretBundle,
  parents: &[Hash],
  admins: &[Adm],
  items: Vec<Reissue>,
) -> Re {
  let b = batch(items);
  let a = body(by, parents, admins, Some(b.hash()), Some(endorser.key_id()));
  Re {
    e: Signed::sign_endorsed(by, endorser, &a),
    b,
  }
}

/// A re-issue; `from`: the admission it carries forward (authority, seq).
fn reissue(d: &Dev, bundle: &KeyBundle, seq: u64, from: Option<(Hash, u64)>) -> Reissue {
  Reissue {
    node: d.node,
    name: d.name.clone(),
    bundle: bundle.clone(),
    seq,
    legacy_endpoint: None,
    source: from.map(|(authority, seq)| Source { authority, seq }),
  }
}

fn admit(by: &SecretBundle, d: &Dev, bundle: &KeyBundle, seq: u64, authority: Hash) -> Signed {
  Signed::sign(
    by,
    &Admission {
      version: VERSION,
      fleet: FLEET,
      node: d.node,
      name: d.name.clone(),
      bundle: bundle.clone(),
      seq,
      authority,
      issued_at: 2,
      legacy_endpoint: None,
      signer: by.key_id(),
    },
  )
}

fn revoke(by: &SecretBundle, d: &Dev, through_seq: u64, authority: Hash) -> Signed {
  Signed::sign(
    by,
    &Revocation {
      version: VERSION,
      fleet: FLEET,
      node: d.node,
      through_seq,
      authority,
      reason: Reason::Compromised,
      issued_at: 3,
      signer: by.key_id(),
    },
  )
}

fn ev(pin: &FleetPin, set: &[&Signed]) -> Roster {
  evaluate(pin, set.iter().copied()).unwrap()
}

fn has(r: &Roster, d: &Dev, bundle: &KeyBundle) -> bool {
  r.access
    .get(&d.node)
    .is_some_and(|m| m.key == bundle.key_id())
}

/// The base of most cases: the seed, and an admission of it (its access).
struct Base {
  g: Signed,
  pin: FleetPin,
  seed_in: Signed,
}

fn base() -> Base {
  let d = devs();
  let g = genesis(FLEET, &d[0]);
  let pin = pin_of(&g);
  let seed_in = admit(&d[0].key, &d[0], d[0].key.public(), 1, g.hash());
  Base { g, pin, seed_in }
}

/// splitmix64.
struct Rng(u64);

impl Rng {
  fn next(&mut self) -> u64 {
    self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = self.0;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
  }

  fn below(&mut self, n: usize) -> usize {
    (self.next() % n as u64) as usize
  }

  fn chance(&mut self, num: u64, den: u64) -> bool {
    self.next() % den < num
  }

  fn shuffle<T>(&mut self, v: &mut [T]) {
    for i in (1..v.len()).rev() {
      v.swap(i, self.below(i + 1));
    }
  }
}

/// Every order of `set` (200 seeded ones), every prefix: `check` holds.
fn in_every_order(pin: &FleetPin, set: &[&Signed], seed: u64, check: impl Fn(&[&Signed], &Roster)) {
  let mut rng = Rng(seed);
  for _ in 0..200 {
    let mut order = set.to_vec();
    rng.shuffle(&mut order);
    let mut cache = Cache::default();
    for i in 1..=order.len() {
      let r = evaluate_with(
        &pin.clone(),
        order[..i].iter().copied(),
        &mut cache,
        &Limits::LOCAL,
      )
      .unwrap();
      check(&order[..i], &r);
    }
  }
}

// --- The cases -------------------------------------------------------

#[test]
fn the_seed_admits_and_only_signed_statements_count() {
  let d = devs();
  let b = base();
  let phone = admit(&d[0].key, &d[1], d[1].key.public(), 1, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &phone]);
  assert!(has(&r, &d[0], d[0].key.public()) && has(&r, &d[1], d[1].key.public()));
  assert_eq!(r.admins.len(), 1);
  assert_eq!(r.heads, BTreeSet::from([b.g.hash()]));

  // No signatures at all (an unsigned `peer` record), a bad signature,
  // another fleet, a signer who is not an admin: nothing.
  let mut unsigned = admit(&d[0].key, &d[3], d[3].key.public(), 1, b.g.hash());
  unsigned.sig = DualSignature {
    ed25519: vec![],
    ml_dsa_65: vec![],
  };
  let mut bad = admit(&d[0].key, &d[4], d[4].key.public(), 1, b.g.hash());
  bad.sig.ml_dsa_65[10] ^= 1;
  let other = Signed::sign(
    &d[0].key,
    &Admission {
      version: VERSION,
      fleet: FleetId([9; 16]),
      node: d[5].node,
      name: "mini".into(),
      bundle: d[5].key.public().clone(),
      seq: 1,
      authority: b.g.hash(),
      issued_at: 0,
      legacy_endpoint: None,
      signer: d[0].key.key_id(),
    },
  );
  let by_outsider = admit(&d[6].key, &d[6], d[6].key.public(), 1, b.g.hash());
  let r = ev(
    &b.pin,
    &[&b.g, &b.seed_in, &unsigned, &bad, &other, &by_outsider],
  );
  assert_eq!(r.access.len(), 1, "{r:?}");
  for s in [&unsigned, &bad, &other, &by_outsider] {
    assert!(r.rejected.contains_key(&s.hash()), "{:?}", r.rejected);
  }
}

#[test]
fn one_algorithm_alone_is_not_a_signature() {
  let d = devs();
  let b = base();
  let good = admit(&d[0].key, &d[1], d[1].key.public(), 1, b.g.hash());
  // The same body signed by another key: graft one half of each.
  let forged = d[6].key.sign(Kind::Admission.domain(), &good.body);
  let ed_only = Signed {
    sig: DualSignature {
      ed25519: good.sig.ed25519.clone(),
      ml_dsa_65: forged.ml_dsa_65.clone(),
    },
    ..good.clone()
  };
  let ml_only = Signed {
    sig: DualSignature {
      ed25519: forged.ed25519.clone(),
      ml_dsa_65: good.sig.ml_dsa_65.clone(),
    },
    ..good.clone()
  };
  for s in [&ed_only, &ml_only] {
    let r = ev(&b.pin, &[&b.g, &b.seed_in, s]);
    assert!(!r.access.contains_key(&d[1].node));
    assert!(r.rejected.contains_key(&s.hash()));
  }
  // With the genuine signature too, the statement stands.
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &ed_only, &good]);
  assert!(has(&r, &d[1], d[1].key.public()));
}

#[test]
fn only_the_pinned_genesis_roots_the_fleet() {
  let d = devs();
  let b = base();
  // Another genesis of the same fleet ID (a sandbox writing an `authority`
  // record), and what it would admit.
  let rogue = genesis(FLEET, &d[6]);
  let rogue_in = admit(&d[6].key, &d[6], d[6].key.public(), 1, rogue.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &rogue, &rogue_in]);
  assert!(!r.access.contains_key(&d[6].node));
  assert!(r.rejected.contains_key(&rogue.hash()));
  assert_eq!(r.heads, BTreeSet::from([b.g.hash()]));
  let r = ev(&b.pin, &[&b.seed_in]);
  assert!(r.access.is_empty() && r.admins.is_empty());
  let foreign = genesis(FleetId([1; 16]), &d[0]);
  let r = ev(&pin_of(&foreign), &[&b.g, &b.seed_in]);
  assert!(r.access.is_empty());
}

#[test]
fn a_conflict_stays_denied_whatever_is_revoked_until_resolved() {
  let d = devs();
  let b = base();
  let (seed, q, c) = (&d[0], &d[1], &d[3]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, q]);
  let q_in = admit(&seed.key, q, q.key.public(), 1, h1.hash());
  let by_seed = admit(&seed.key, c, c.key.public(), 1, h1.hash());
  let by_q = admit(&q.key, c, c.alt.public(), 1, h1.hash());
  let h2 = entry_re(
    &seed.key,
    &[h1.hash()],
    &[adm(seed)],
    vec![reissue(seed, seed.key.public(), 2, Some((b.g.hash(), 1)))],
  );
  let q_out = revoke(&seed.key, q, 1, h2.hash());
  let all = [
    &b.g, &b.seed_in, &h1, &q_in, &by_seed, &by_q, &h2.e, &h2.b, &q_out,
  ];
  in_every_order(&b.pin, &all, 11, |held, r| {
    let has_it = |s: &Signed| held.contains(&s);
    if has_it(&b.g) && has_it(&by_seed) && has_it(&by_q) && has_it(&h1) {
      assert!(r.conflicts.contains(&c.node));
    }
    if has_it(&by_seed) && has_it(&by_q) {
      assert!(!r.access.contains_key(&c.node));
    }
  });
  let r = ev(&b.pin, &all);
  assert!(r.conflicts.contains(&c.node));
  assert!(!r.admins.contains_key(&q.key.key_id()));
  let back: Vec<Signed> = all
    .iter()
    .map(|s| Signed::from_bytes(&s.to_bytes()).unwrap())
    .collect();
  assert_eq!(evaluate(&b.pin, &back).unwrap(), r);
  // The resolution: a current admin, a later authority.
  let fix = admit(&seed.key, c, c.key.public(), 2, h2.hash());
  let mut with_fix = all.to_vec();
  with_fix.push(&fix);
  let r = ev(&b.pin, &with_fix);
  assert!(has(&r, c, c.key.public()) && r.conflicts.is_empty());
}

#[test]
fn a_removed_admin_is_powerless() {
  let d = devs();
  let b = base();
  let (seed, x, n, z) = (&d[0], &d[2], &d[3], &d[6]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, x]);
  let x_in = admit(&seed.key, x, x.key.public(), 1, h1.hash());
  let n_in = admit(&x.key, n, n.key.public(), 1, h1.hash());
  // x removed; the seed carries everyone who keeps access forward.
  let h2 = entry_re(
    &seed.key,
    &[h1.hash()],
    &[adm(seed)],
    vec![
      reissue(seed, seed.key.public(), 2, Some((b.g.hash(), 1))),
      reissue(n, n.key.public(), 2, Some((h1.hash(), 1))),
    ],
  );
  let x_out = revoke(&seed.key, x, 1, h2.hash());
  let mut set = vec![&b.g, &b.seed_in, &h1, &x_in, &n_in, &h2.e, &h2.b, &x_out];
  let r = ev(&b.pin, &set);
  assert!(
    has(&r, n, n.key.public()),
    "n keeps access through the re-issue"
  );
  assert!(!r.access.contains_key(&x.node));
  assert_eq!(r.admins.keys().collect::<Vec<_>>(), [&seed.key.key_id()]);

  // What x signs afterwards, on the heads it had.
  let z_in = admit(&x.key, z, z.key.public(), 1, h1.hash());
  let n_hijack = admit(&x.key, n, z.key.public(), 99, h1.hash());
  let fork = entry(&x.key, &[h1.hash()], &[seed, x, z]);
  let z_by_z = admit(&z.key, z, z.key.public(), 1, fork.hash());
  set.extend([&z_in, &n_hijack, &fork, &z_by_z]);
  let r2 = ev(&b.pin, &set);
  assert!(
    !r2.access.contains_key(&z.node),
    "the outsider never gets in"
  );
  assert!(has(&r2, n, n.key.public()));
  assert!(r2.forked());
  assert_eq!(r2.admins.keys().collect::<Vec<_>>(), [&seed.key.key_id()]);

  // The kill switch it keeps (accepted; recovery is a new genesis).
  let drop_seed = entry(&x.key, &[h1.hash()], &[x]);
  set.push(&drop_seed);
  let r3 = ev(&b.pin, &set);
  assert!(r3.admins.is_empty() && r3.access.is_empty());
}

#[test]
fn a_fork_intersects_and_a_merge_by_a_current_admin_settles_it() {
  let d = devs();
  let b = base();
  let (seed, p, l, t) = (&d[0], &d[1], &d[2], &d[4]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, p]);
  let a = entry(&seed.key, &[h1.hash()], &[seed, p, l]);
  let bb = entry(&p.key, &[h1.hash()], &[seed, p, t]);
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb]);
  assert!(r.forked());
  let ids: BTreeSet<_> = r.admins.keys().copied().collect();
  assert_eq!(ids, BTreeSet::from([seed.key.key_id(), p.key.key_id()]));
  // No pause: a current admin still admits during the fork.
  let n_in = admit(&p.key, &d[3], d[3].key.public(), 1, bb.hash());
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb, &n_in]);
  assert!(has(&r, &d[3], d[3].key.public()));
  // ... and admissions on two branches for one node are a conflict.
  let n_in_a = admit(&seed.key, &d[3], d[3].alt.public(), 1, a.hash());
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb, &n_in, &n_in_a]);
  assert!(r.conflicts.contains(&d[3].node));
  // l, added on one branch only, cannot merge; the seed can.
  let by_l = entry(&l.key, &[a.hash(), bb.hash()], &[seed, p, l, t]);
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb, &by_l]);
  assert!(r.forked() && r.rejected.contains_key(&by_l.hash()));
  let m = entry(&seed.key, &[a.hash(), bb.hash()], &[seed, p, l, t]);
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb, &m]);
  assert_eq!(r.heads, BTreeSet::from([m.hash()]));
  assert_eq!(r.admins.len(), 4);
}

#[test]
fn rotation_blocks_the_old_bundle_and_compromise_kills_it() {
  let d = devs();
  let b = base();
  let (seed, n) = (&d[0], &d[3]);
  let old = admit(&seed.key, n, n.key.public(), 1, b.g.hash());
  let new = admit(&seed.key, n, n.alt.public(), 2, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new]);
  assert!(has(&r, n, n.alt.public()));
  let cut = revoke(&seed.key, n, 1, b.g.hash());
  let again = admit(&seed.key, n, n.key.public(), 3, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &cut, &again]);
  assert!(
    !r.access.contains_key(&n.node),
    "the old bundle never returns"
  );
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &cut]);
  assert!(!r.access.contains_key(&n.node));
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &cut, &new]);
  assert!(has(&r, n, n.alt.public()));
}

#[test]
fn a_node_revokes_itself_with_its_own_bundle_only() {
  let d = devs();
  let b = base();
  let (seed, n) = (&d[0], &d[3]);
  let old = admit(&seed.key, n, n.key.public(), 1, b.g.hash());
  let new = admit(&seed.key, n, n.alt.public(), 2, b.g.hash());
  let by_old = revoke(&n.key, n, 99, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &by_old]);
  assert!(has(&r, n, n.alt.public()));
  let by_new = revoke(&n.alt, n, 99, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &by_new]);
  assert!(!r.access.contains_key(&n.node));
  let by_other = revoke(&d[4].key, n, 99, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &by_other]);
  assert!(has(&r, n, n.alt.public()) && r.rejected.contains_key(&by_other.hash()));
}

/// Test 19: an admin removed while a node is offline; the node regains
/// access with no user action through any peer that has the removal: a
/// record carries the entry and its batch together.
#[test]
fn partial_sync_of_an_admin_removal_never_locks_a_node_out() {
  let d = devs();
  let b = base();
  let (seed, x, off) = (&d[0], &d[2], &d[3]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, x]);
  let x_in = admit(&seed.key, x, x.key.public(), 1, h1.hash());
  let off_in = admit(&x.key, off, off.key.public(), 1, h1.hash());
  let h2 = entry_re(
    &seed.key,
    &[h1.hash()],
    &[adm(seed)],
    vec![
      reissue(seed, seed.key.public(), 2, Some((b.g.hash(), 1))),
      reissue(off, off.key.public(), 2, Some((h1.hash(), 1))),
    ],
  );
  let x_out = revoke(&seed.key, x, 1, h2.hash());
  let before = [&b.g, &b.seed_in, &h1, &x_in, &off_in];
  for got in [vec![], vec![&h2.e, &h2.b], vec![&h2.e, &h2.b, &x_out]] {
    let mut set = before.to_vec();
    set.extend(got);
    assert!(has(&ev(&b.pin, &set), off, off.key.public()));
  }
  // An entry held without its batch (learned from a handshake: phase 2
  // keeps such an entry only for that handshake) locks the node out until
  // the batch comes.
  let mut set = before.to_vec();
  set.push(&h2.e);
  assert!(!ev(&b.pin, &set).access.contains_key(&off.node));
  set.push(&h2.b);
  assert!(has(&ev(&b.pin, &set), off, off.key.public()));
}

// --- Review regressions: carry-forward ---------------------------------

/// 1a: admin A revokes a stolen device while admin B, concurrently, changes
/// the admin set (keeping A) and carries every node forward: the stolen
/// device stays revoked, in every order.
#[test]
fn a_concurrent_bulk_reissue_does_not_resurrect_a_revoked_device() {
  let d = devs();
  let b = base();
  let (a, bb, stolen, ok, c) = (&d[0], &d[1], &d[3], &d[4], &d[2]);
  let h1 = entry(&a.key, &[b.g.hash()], &[a, bb]);
  let bb_in = admit(&a.key, bb, bb.key.public(), 1, h1.hash());
  let stolen_in = admit(&a.key, stolen, stolen.key.public(), 1, h1.hash());
  let ok_in = admit(&a.key, ok, ok.key.public(), 1, h1.hash());
  // A, under h1: the stolen device revoked.
  let cut = revoke(&a.key, stolen, 1, h1.hash());
  // B, from h1, not knowing it: adds c, carries everyone forward.
  let h2 = entry_re(
    &bb.key,
    &[h1.hash()],
    &[adm(a), adm(bb), adm(c)],
    vec![
      reissue(a, a.key.public(), 2, Some((b.g.hash(), 1))),
      reissue(bb, bb.key.public(), 2, Some((h1.hash(), 1))),
      reissue(stolen, stolen.key.public(), 2, Some((h1.hash(), 1))),
      reissue(ok, ok.key.public(), 2, Some((h1.hash(), 1))),
    ],
  );
  let all = [
    &b.g, &b.seed_in, &h1, &bb_in, &stolen_in, &ok_in, &cut, &h2.e, &h2.b,
  ];
  in_every_order(&b.pin, &all, 21, |held, r| {
    if held.contains(&&cut) {
      assert!(!r.access.contains_key(&stolen.node), "resurrected");
    }
  });
  let r = ev(&b.pin, &all);
  assert!(!r.access.contains_key(&stolen.node));
  assert!(
    has(&r, ok, ok.key.public()),
    "the healthy node keeps access"
  );
  // Chained: a later admin change carrying the carry-forward forward again.
  let h3 = entry_re(
    &a.key,
    &[h2.hash()],
    &[adm(a), adm(bb)],
    vec![reissue(
      stolen,
      stolen.key.public(),
      3,
      Some((h1.hash(), 1)),
    )],
  );
  let mut more = all.to_vec();
  more.extend([&h3.e, &h3.b]);
  assert!(!ev(&b.pin, &more).access.contains_key(&stolen.node));

  // The documented edge: had B also removed A, A's revocation would not
  // follow B's carry-forward; the device survives until revoked again.
  let h2x = entry_re(
    &bb.key,
    &[h1.hash()],
    &[adm(bb)],
    vec![reissue(
      stolen,
      stolen.key.public(),
      2,
      Some((h1.hash(), 1)),
    )],
  );
  let r = ev(
    &b.pin,
    &[
      &b.g, &b.seed_in, &h1, &bb_in, &stolen_in, &cut, &h2x.e, &h2x.b,
    ],
  );
  assert!(has(&r, stolen, stolen.key.public()), "the documented edge");
  let again = revoke(&bb.key, stolen, 2, h2x.hash());
  let r = ev(
    &b.pin,
    &[
      &b.g, &b.seed_in, &h1, &bb_in, &stolen_in, &cut, &h2x.e, &h2x.b, &again,
    ],
  );
  assert!(!r.access.contains_key(&stolen.node));
}

/// 1b: a retired admin's backdated revocation does not reach what the entry
/// that removed it carried forward.
#[test]
fn a_retired_admin_cannot_revoke_a_carry_forward() {
  let d = devs();
  let b = base();
  let (seed, x, n) = (&d[0], &d[2], &d[3]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, x]);
  let n_in = admit(&x.key, n, n.key.public(), 1, h1.hash());
  let h2 = entry_re(
    &seed.key,
    &[h1.hash()],
    &[adm(seed)],
    vec![
      reissue(seed, seed.key.public(), 2, Some((b.g.hash(), 1))),
      reissue(n, n.key.public(), 2, Some((h1.hash(), 1))),
    ],
  );
  let backdated = revoke(&x.key, n, 99, h1.hash());
  let all = [&b.g, &b.seed_in, &h1, &n_in, &h2.e, &h2.b, &backdated];
  in_every_order(&b.pin, &all, 31, |held, r| {
    if held.len() == all.len() {
      assert!(has(r, n, n.key.public()));
    }
  });
}

/// 1c: a node's own revocation follows every carry-forward of its grant.
#[test]
fn a_self_revocation_follows_carry_forwards() {
  let d = devs();
  let b = base();
  let (seed, x, n) = (&d[0], &d[2], &d[3]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, x]);
  let n_in = admit(&seed.key, n, n.key.public(), 1, h1.hash());
  // x removed: n carried forward; then x added back and removed again:
  // carried forward once more, naming the same root.
  let h2 = entry_re(
    &seed.key,
    &[h1.hash()],
    &[adm(seed)],
    vec![reissue(n, n.key.public(), 2, Some((h1.hash(), 1)))],
  );
  let h3 = entry(&seed.key, &[h2.hash()], &[seed, x]);
  let h4 = entry_re(
    &seed.key,
    &[h3.hash()],
    &[adm(seed)],
    vec![reissue(n, n.key.public(), 3, Some((h1.hash(), 1)))],
  );
  // n revokes itself with what it knew: its first admission.
  let own = revoke(&n.key, n, 1, h1.hash());
  let all = [
    &b.g, &b.seed_in, &h1, &n_in, &h2.e, &h2.b, &h3, &h4.e, &h4.b, &own,
  ];
  in_every_order(&b.pin, &all, 41, |held, r| {
    if held.contains(&&own) {
      assert!(!r.access.contains_key(&n.node));
    }
  });
  // An explicit enrollment (a fresh bundle, no source) is not a
  // carry-forward: the old bundle's revocation does not reach it.
  let h5 = entry_re(
    &seed.key,
    &[h4.hash()],
    &[adm(seed)],
    vec![reissue(n, n.alt.public(), 4, None)],
  );
  let mut more = all.to_vec();
  more.extend([&h5.e, &h5.b]);
  assert!(has(&ev(&b.pin, &more), n, n.alt.public()));
}

/// An admin revoking its own device is a self-revocation too: after that
/// admin is removed, and another admin (not knowing of the revocation)
/// carries the device forward, the device stays revoked, in every order.
#[test]
fn an_admins_revocation_of_its_own_device_survives_its_removal() {
  let d = devs();
  let b = base();
  let (seed, p, n) = (&d[0], &d[1], &d[3]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, p]);
  let p_in = admit(&seed.key, p, p.key.public(), 1, h1.hash());
  let n_in = admit(&seed.key, n, n.key.public(), 1, h1.hash());
  // p, an admin, revokes its own device with its own bundle.
  let own = revoke(&p.key, p, 1, h1.hash());
  // The seed, from h1 and stale: removes p as an admin and carries every
  // node forward, p's device included.
  let h2 = entry_re(
    &seed.key,
    &[h1.hash()],
    &[adm(seed)],
    vec![
      reissue(seed, seed.key.public(), 2, Some((b.g.hash(), 1))),
      reissue(p, p.key.public(), 2, Some((h1.hash(), 1))),
      reissue(n, n.key.public(), 2, Some((h1.hash(), 1))),
    ],
  );
  let all = [&b.g, &b.seed_in, &h1, &p_in, &n_in, &own, &h2.e, &h2.b];
  in_every_order(&b.pin, &all, 51, |held, r| {
    if held.contains(&&own) {
      assert!(!r.access.contains_key(&p.node), "p's device came back");
    }
  });
  let r = ev(&b.pin, &all);
  assert!(has(&r, n, n.key.public()) && has(&r, seed, seed.key.public()));
  // The same revocation as another admin's (the seed's own key, revoking
  // p) would not follow that carry-forward if the seed were removed; as
  // p's own it always does. A revocation of p by the seed, still listed,
  // does too.
  let by_seed = revoke(&seed.key, p, 1, h1.hash());
  let r = ev(
    &b.pin,
    &[&b.g, &b.seed_in, &h1, &p_in, &n_in, &by_seed, &h2.e, &h2.b],
  );
  assert!(!r.access.contains_key(&p.node));
}

/// Fable's guard: a home workspace flooded with junk trust records (v1
/// `peer` records, unsigned and badly signed statements, a rogue
/// `authority` root, one body under a flood of signatures, oversized blobs,
/// garbage, statements validly signed by an outsider's own key) changes
/// nothing once ingested, and overflows nothing, though the raw set would.
#[test]
fn junk_records_change_nothing_and_overflow_nothing() {
  let d = devs();
  let b = base();
  let (seed, n, out) = (&d[0], &d[3], &d[6]);
  let h1 = entry_re(
    &seed.key,
    &[b.g.hash()],
    &[adm(seed), adm(&d[1])],
    vec![reissue(n, n.key.public(), 1, None)],
  );
  let p_in = admit(&seed.key, &d[1], d[1].key.public(), 1, h1.hash());
  let cut = revoke(&seed.key, &d[4], 1, h1.hash());
  let route = Signed::sign(
    &n.key,
    &Route {
      version: VERSION,
      fleet: FLEET,
      node: n.node,
      key: n.key.key_id(),
      endpoint: [3; 32],
      seq: 1,
    },
  );
  let good: Vec<&Signed> = vec![&b.g, &b.seed_in, &h1.e, &h1.b, &p_in, &cut, &route];
  let clean = ev(&b.pin, &good);
  assert!(has(&clean, n, n.key.public()) && clean.routes.contains_key(&n.node));

  let mut junk: Vec<Vec<u8>> = Vec::new();
  // v1 `peer` records and garbage.
  junk.push(b"name = \"evil\"\nendpoint = \"00ff\"\n".to_vec());
  junk.push(vec![0xff; 300]);
  junk.push(vec![]);
  // Unsigned and badly signed statements, a rogue genesis and what it
  // admits, an entry signed by an outsider on the real genesis.
  let mut unsigned = admit(&seed.key, out, out.key.public(), 1, b.g.hash());
  unsigned.sig = DualSignature {
    ed25519: vec![],
    ml_dsa_65: vec![],
  };
  junk.push(unsigned.to_bytes());
  let mut bad = admit(&seed.key, out, out.key.public(), 1, b.g.hash());
  bad.sig.ml_dsa_65[7] ^= 1;
  junk.push(bad.to_bytes());
  let rogue = genesis(FLEET, out);
  junk.push(rogue.to_bytes());
  junk.push(admit(&out.key, out, out.key.public(), 1, rogue.hash()).to_bytes());
  junk.push(entry(&out.key, &[b.g.hash()], &[seed, out]).to_bytes());
  // A batch no entry names, and one forged under the real entry's hash.
  junk.push(batch(vec![reissue(out, out.key.public(), 9, None)]).to_bytes());
  // One body (a real admission) under a flood of junk signatures, and a
  // copy of a real revocation with a damaged one.
  for i in 0..40u8 {
    let mut s = p_in.clone();
    s.sig.ml_dsa_65[i as usize] ^= 1;
    s.sig.ed25519[0] ^= i;
    junk.push(s.to_bytes());
  }
  let mut cut_bad = cut.clone();
  cut_bad.sig.ed25519[3] ^= 1;
  junk.push(cut_bad.to_bytes());
  // Oversized: a real-looking statement past the size limit.
  let mut huge = p_in.clone();
  huge.body.extend(std::iter::repeat_n(0u8, MAX_STATEMENT));
  junk.push(huge.to_bytes());
  // Validly signed by the outsider's own key: admissions of itself under
  // the real genesis, a self-revocation of a member it is not, routes.
  for seq in 1..=60 {
    junk.push(admit(&out.key, out, out.key.public(), seq, b.g.hash()).to_bytes());
  }
  junk.push(revoke(&out.key, n, 99, b.g.hash()).to_bytes());
  // Exact duplicates of good records.
  for s in &good {
    junk.push(s.to_bytes());
  }

  let mut raw: Vec<Vec<u8>> = good.iter().map(|s| s.to_bytes()).collect();
  raw.extend(junk);
  // The raw set, evaluated as it is, overflows (the signature flood).
  let parsed: Vec<Signed> = raw
    .iter()
    .filter_map(|r| Signed::from_bytes(r).ok())
    .collect();
  assert!(matches!(
    evaluate(&b.pin, &parsed),
    Err(Overflow::Signatures(_))
  ));
  // Ingested, in any order: exactly the good set's roster, well within
  // even a handshake's per-body limit.
  let mut rng = Rng(61);
  for _ in 0..8 {
    rng.shuffle(&mut raw);
    let mut cache = Cache::default();
    let got = ingest(&b.pin, raw.iter().map(Vec::as_slice), &mut cache).unwrap();
    assert_eq!(got.statements.len(), good.len(), "{:?}", got.dropped);
    let mut want: Vec<Signed> = good.iter().map(|s| (*s).clone()).collect();
    want.sort_by_key(|s| s.hash());
    assert_eq!(
      got.statements.iter().map(Signed::hash).collect::<Vec<_>>(),
      want.iter().map(Signed::hash).collect::<Vec<_>>()
    );
    let r = evaluate(&b.pin, &got.statements).unwrap();
    assert_eq!(r.access, clean.access);
    assert_eq!(r.admins, clean.admins);
    assert_eq!(r.routes, clean.routes);
    assert!(r.rejected.is_empty(), "{:?}", r.rejected);
    Limits {
      sigs_per_body: 1,
      ..Limits::LOCAL
    }
    .check(&got.statements)
    .unwrap();
  }
}

/// On generated fleets (within the limits), ingest keeps what decides:
/// the roster from the ingested set is the raw set's.
#[test]
fn ingest_keeps_the_roster() {
  for seed in 200..212u64 {
    let w = world(seed, 36);
    let raw: Vec<Vec<u8>> = w.statements.iter().map(Signed::to_bytes).collect();
    let mut cache = Cache::default();
    let got = ingest(&w.pin, raw.iter().map(Vec::as_slice), &mut cache).unwrap();
    let a = evaluate(&w.pin, &w.statements).unwrap();
    let b = evaluate(&w.pin, &got.statements).unwrap();
    assert_eq!(a.access, b.access, "seed {seed}");
    assert_eq!(a.admins, b.admins, "seed {seed}");
    assert_eq!(a.heads, b.heads, "seed {seed}");
    assert_eq!(a.conflicts, b.conflicts, "seed {seed}");
    assert_eq!(a.routes, b.routes, "seed {seed}");
    assert_eq!(a.devices, b.devices, "seed {seed}");
    assert_eq!(a.name_clashes, b.name_clashes, "seed {seed}");
  }
}

/// Fable's note on `ingest`: its memory is bounded before anything is
/// verified. Past the records or bytes a pass may read it is refused whole
/// (`Overflow`, never truncated); a body that can be judged keeps one
/// signature however many are flooded on it; one whose signer is named
/// nowhere keeps at most `pending_variants`, past which the pass is
/// refused too.
#[test]
fn ingest_bounds_its_memory_before_verifying() {
  let d = devs();
  let b = base();
  let (seed, phone, out) = (&d[0], &d[1], &d[6]);
  let p_in = admit(&seed.key, phone, phone.key.public(), 1, b.g.hash());
  let good = [&b.g, &b.seed_in, &p_in];
  let raw: Vec<Vec<u8>> = good.iter().map(|s| s.to_bytes()).collect();
  let size: usize = good.iter().map(|s| s.size()).sum();
  let tight = IngestLimits {
    records: 3,
    bytes: size,
    pending_variants: 2,
  };
  let mut cache = Cache::default();
  let got = ingest_with(&b.pin, raw.iter().map(Vec::as_slice), &mut cache, &tight).unwrap();
  assert_eq!(got.statements.len(), 3);

  // One record more, junk or not: refused whole.
  let mut more = raw.clone();
  more.push(vec![0xff; 8]);
  assert_eq!(
    ingest_with(&b.pin, more.iter().map(Vec::as_slice), &mut cache, &tight),
    Err(Overflow::Statements(3))
  );
  // One byte more.
  let bytes = IngestLimits {
    records: 10,
    bytes: size - 1,
    ..tight
  };
  assert_eq!(
    ingest_with(&b.pin, raw.iter().map(Vec::as_slice), &mut cache, &bytes),
    Err(Overflow::Bytes(size - 1))
  );

  // A flood of signatures on a body that can be judged: one kept, the
  // roster the same, within a handshake's one-per-body.
  let roomy = IngestLimits {
    records: 1000,
    bytes: 64 << 20,
    pending_variants: 2,
  };
  let mut flood = raw.clone();
  for i in 0..200usize {
    let mut s = p_in.clone();
    s.sig.ml_dsa_65[i % 3000] ^= 1 + (i / 3000) as u8;
    flood.push(s.to_bytes());
  }
  let got = ingest_with(&b.pin, flood.iter().map(Vec::as_slice), &mut cache, &roomy).unwrap();
  assert_eq!(got.statements.len(), 3);
  assert!(got.pending.is_empty());
  assert_eq!(
    got.statements.iter().find(|s| s.hash() == p_in.hash()),
    Some(&p_in)
  );
  Limits::HANDSHAKE.check(&got.statements).unwrap();

  // A body whose signer is named nowhere: its variants are pending, up to
  // the bound.
  let mut orphan = revoke(&out.key, phone, 1, b.g.hash());
  orphan.sig.ed25519[0] ^= 1;
  let mut pend = raw.clone();
  pend.push(orphan.to_bytes());
  orphan.sig.ed25519[1] ^= 1;
  pend.push(orphan.to_bytes());
  let got = ingest_with(&b.pin, pend.iter().map(Vec::as_slice), &mut cache, &roomy).unwrap();
  assert_eq!(got.pending.len(), 2);
  orphan.sig.ed25519[2] ^= 1;
  pend.push(orphan.to_bytes());
  assert!(matches!(
    ingest_with(&b.pin, pend.iter().map(Vec::as_slice), &mut cache, &roomy),
    Err(Overflow::Signatures(_))
  ));
}

/// What `ingest` sets aside for want of an entry (here a revocation under
/// an entry this node does not hold) is `pending`, and counts as soon as
/// the entry comes with a peer's statements (`ingest_signed`): a node
/// catching up in a handshake keeps its revocations.
#[test]
fn a_pending_revocation_counts_once_its_entry_arrives() {
  let d = devs();
  let b = base();
  let (seed, phone) = (&d[0], &d[1]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed]);
  let p_in = admit(&seed.key, phone, phone.key.public(), 1, h1.hash());
  let cut = revoke(&seed.key, phone, 1, h1.hash());
  // This node holds the genesis, its admission and the revocation.
  let raw: Vec<Vec<u8>> = [&b.g, &b.seed_in, &cut]
    .iter()
    .map(|s| s.to_bytes())
    .collect();
  let mut cache = Cache::default();
  let got = ingest(&b.pin, raw.iter().map(Vec::as_slice), &mut cache).unwrap();
  assert_eq!(got.statements.len(), 2);
  assert_eq!(
    got.pending.iter().map(Signed::hash).collect::<Vec<_>>(),
    vec![cut.hash()]
  );
  // The phone carries the entry and its admission: without the pending
  // set it would have access; with it, it does not.
  let carried = [h1.clone(), p_in.clone()];
  let without = ingest_signed(
    &b.pin,
    got.statements.iter().chain(&carried),
    &mut cache,
    &IngestLimits::STORE,
  )
  .unwrap();
  assert!(has(
    &ev(&b.pin, &without.statements.iter().collect::<Vec<_>>()),
    phone,
    phone.key.public()
  ));
  let with = ingest_signed(
    &b.pin,
    got.statements.iter().chain(&got.pending).chain(&carried),
    &mut cache,
    &IngestLimits::STORE,
  )
  .unwrap();
  assert!(!has(
    &ev(&b.pin, &with.statements.iter().collect::<Vec<_>>()),
    phone,
    phone.key.public()
  ));
}

// --- Review regressions: endorsed self-rotation ------------------------

/// 2a: the only admin rotates its own bundle; the fleet keeps access.
#[test]
fn a_single_admin_rotates_itself() {
  let d = devs();
  let b = base();
  let (seed, n1, n2) = (&d[0], &d[3], &d[4]);
  let n1_in = admit(&seed.key, n1, n1.key.public(), 1, b.g.hash());
  let n2_in = admit(&seed.key, n2, n2.key.public(), 1, b.g.hash());
  let rot = entry_endorsed(
    &seed.key,
    &seed.alt,
    &[b.g.hash()],
    &[adm_alt(seed)],
    vec![
      reissue(seed, seed.alt.public(), 2, None),
      reissue(n1, n1.key.public(), 2, Some((b.g.hash(), 1))),
      reissue(n2, n2.key.public(), 2, Some((b.g.hash(), 1))),
    ],
  );
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &n1_in, &n2_in, &rot.e, &rot.b]);
  assert!(has(&r, seed, seed.alt.public()));
  assert!(has(&r, n1, n1.key.public()) && has(&r, n2, n2.key.public()));
  assert_eq!(r.admins.keys().collect::<Vec<_>>(), [&seed.alt.key_id()]);
  // The old key has no power left.
  let late = admit(&seed.key, &d[6], d[6].key.public(), 1, b.g.hash());
  let r = ev(
    &b.pin,
    &[&b.g, &b.seed_in, &n1_in, &n2_in, &rot.e, &rot.b, &late],
  );
  assert!(!r.access.contains_key(&d[6].node));
}

/// 2b: one of two admins rotates itself, endorsed by its new bundle, or
/// by the other admin.
#[test]
fn one_of_two_admins_rotates_itself() {
  let d = devs();
  let b = base();
  let (seed, p, n) = (&d[0], &d[1], &d[3]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, p]);
  let p_in = admit(&seed.key, p, p.key.public(), 1, h1.hash());
  let n_in = admit(&p.key, n, n.key.public(), 1, h1.hash());
  for endorser in [&p.alt, &seed.key] {
    let rot = entry_endorsed(
      &p.key,
      endorser,
      &[h1.hash()],
      &[adm(seed), adm_alt(p)],
      vec![
        reissue(seed, seed.key.public(), 2, Some((b.g.hash(), 1))),
        reissue(p, p.alt.public(), 2, None),
        reissue(n, n.key.public(), 2, Some((h1.hash(), 1))),
      ],
    );
    let r = ev(
      &b.pin,
      &[&b.g, &b.seed_in, &h1, &p_in, &n_in, &rot.e, &rot.b],
    );
    assert!(has(&r, p, p.alt.public()) && has(&r, n, n.key.public()));
    assert!(has(&r, seed, seed.key.public()));
    let ids: BTreeSet<_> = r.admins.keys().copied().collect();
    assert_eq!(ids, BTreeSet::from([seed.key.key_id(), p.alt.key_id()]));
  }
}

/// 2c: a self-rotation that re-issues without an endorsement is refused up
/// front: the fleet stays as it was, never locked out.
#[test]
fn an_unendorsed_self_rotation_is_refused() {
  let d = devs();
  let b = base();
  let (seed, n) = (&d[0], &d[3]);
  let n_in = admit(&seed.key, n, n.key.public(), 1, b.g.hash());
  let items = || {
    vec![
      reissue(seed, seed.alt.public(), 2, None),
      reissue(n, n.key.public(), 2, Some((b.g.hash(), 1))),
    ]
  };
  let bare = entry_re(&seed.key, &[b.g.hash()], &[adm_alt(seed)], items());
  // Endorsed by a key it does not list, and with a forged endorsement.
  let wrong = entry_endorsed(
    &seed.key,
    &d[6].key,
    &[b.g.hash()],
    &[adm_alt(seed)],
    items(),
  );
  let mut forged = entry_endorsed(
    &seed.key,
    &seed.alt,
    &[b.g.hash()],
    &[adm_alt(seed)],
    items(),
  );
  if let Some(e) = forged.e.endorsement.as_mut() {
    e.ml_dsa_65[5] ^= 1;
  }
  for rot in [&bare, &wrong, &forged] {
    let r = ev(&b.pin, &[&b.g, &b.seed_in, &n_in, &rot.e, &rot.b]);
    assert!(r.rejected.contains_key(&rot.hash()), "{:?}", r.rejected);
    assert_eq!(r.heads, BTreeSet::from([b.g.hash()]));
    assert!(has(&r, seed, seed.key.public()) && has(&r, n, n.key.public()));
  }
}

// --- Batches, sizes and bounds -------------------------------------------

#[test]
fn a_batch_counts_only_through_the_entry_naming_it_and_whole() {
  let d = devs();
  let b = base();
  let (seed, n) = (&d[0], &d[3]);
  // A batch no entry names grants nothing.
  let stray = batch(vec![reissue(n, n.key.public(), 1, None)]);
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &stray]);
  assert!(!r.access.contains_key(&n.node));
  // A batch with an item whose source is not under an earlier head is
  // refused whole.
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed]);
  let bad = entry_re(
    &seed.key,
    &[h1.hash()],
    &[adm(seed)],
    vec![
      reissue(seed, seed.key.public(), 2, Some((b.g.hash(), 1))),
      reissue(n, n.key.public(), 1, Some((Hash([5; 32]), 1))),
    ],
  );
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &h1, &bad.e, &bad.b]);
  assert!(r.rejected.contains_key(&bad.b.hash()));
  assert!(!r.access.contains_key(&n.node));
}

/// What a handshake carries stays small however many admin changes a fleet
/// of 20 went through: the entries are small, and only one batch rides.
#[test]
fn a_handshake_chain_stays_within_its_limits() {
  let d = devs();
  let b = base();
  let seed = &d[0];
  let items: Vec<Reissue> = (0..20)
    .map(|i| Reissue {
      node: NodeId([i as u8; 16]),
      name: format!("n{i}"),
      bundle: d[i % d.len()].key.public().clone(),
      seq: 2,
      legacy_endpoint: None,
      source: None,
    })
    .collect();
  let mut chain = vec![b.g.clone()];
  let mut last = None;
  for _ in 0..8 {
    let parent = chain.last().unwrap().hash();
    let re = entry_re(
      &seed.key,
      &[parent],
      &[adm(seed), adm(&d[1])],
      items.clone(),
    );
    assert!(re.e.size() < 12 << 10, "an entry is {} bytes", re.e.size());
    chain.push(re.e);
    last = Some(re.b);
  }
  let batch = last.unwrap();
  let mut carried: Vec<&Signed> = chain.iter().collect();
  carried.push(&batch);
  let own = admit(
    &seed.key,
    &d[3],
    d[3].key.public(),
    3,
    chain.last().unwrap().hash(),
  );
  carried.push(&own);
  Limits::HANDSHAKE.check(carried.iter().copied()).unwrap();
  let total: usize = carried.iter().map(|s| s.size()).sum();
  eprintln!(
    "handshake: {} statements, {total} bytes (batch {} bytes)",
    carried.len(),
    batch.size()
  );
}

#[test]
fn inputs_over_the_limits_are_refused_whole() {
  let d = devs();
  let b = base();
  let n_in = admit(&d[0].key, &d[3], d[3].key.public(), 1, b.g.hash());
  let tight = Limits {
    statements: 2,
    ..Limits::LOCAL
  };
  let mut cache = Cache::default();
  let set = [&b.g, &b.seed_in, &n_in];
  assert_eq!(
    evaluate_with(&b.pin, set, &mut cache, &tight),
    Err(Overflow::Statements(2))
  );
  let small = Limits {
    bytes: 10_000,
    ..Limits::LOCAL
  };
  assert_eq!(
    evaluate_with(&b.pin, set, &mut cache, &small),
    Err(Overflow::Bytes(10_000))
  );
  // A signature flood on one body: five hedged signatures of it (a
  // forger's would do as well) is over the four a body may carry. Refused
  // whole, never truncated: dropping a revocation would be a grant.
  let mut flood: Vec<Signed> = (0..5)
    .map(|_| admit(&d[0].key, &d[3], d[3].key.public(), 1, b.g.hash()))
    .collect();
  let body0 = flood[0].body.clone();
  for s in &mut flood {
    s.body = body0.clone();
    s.sig = d[0].key.sign(Kind::Admission.domain(), &body0);
  }
  let mut set: Vec<&Signed> = vec![&b.g, &b.seed_in];
  set.extend(flood.iter().take(4));
  let r = evaluate_with(&b.pin, set.iter().copied(), &mut cache, &Limits::LOCAL).unwrap();
  assert!(has(&r, &d[3], d[3].key.public()), "four are fine");
  set.push(&flood[4]);
  assert_eq!(
    evaluate_with(&b.pin, set.iter().copied(), &mut cache, &Limits::LOCAL),
    Err(Overflow::Signatures(flood[0].hash()))
  );
  // A handshake takes one signature a body.
  assert!(Limits::HANDSHAKE.check(flood.iter().take(2)).is_err());
  // Too many parents: the entry is malformed.
  let parents: Vec<Hash> = (0..33).map(|i| Hash([i; 32])).collect();
  let wide = entry(&d[0].key, &parents, &[&d[0]]);
  let r = ev(&b.pin, &[&b.g, &wide]);
  assert_eq!(
    r.rejected.get(&wide.hash()).map(String::as_str),
    Some("too many parents")
  );
}

#[test]
fn the_cache_is_bounded_and_changes_nothing() {
  let w = world(7, 40);
  let mut small = Cache::with_capacity(3);
  let a = evaluate_with(&w.pin, &w.statements, &mut small, &Limits::LOCAL).unwrap();
  assert!(small.len() <= 3);
  let b = evaluate_with(&w.pin, &w.statements, &mut small, &Limits::LOCAL).unwrap();
  let mut none = Cache::with_capacity(0);
  let c = evaluate_with(&w.pin, &w.statements, &mut none, &Limits::LOCAL).unwrap();
  assert!(none.is_empty());
  assert_eq!(a, b);
  assert_eq!(a, c);
  assert_eq!(a, evaluate(&w.pin, &w.statements).unwrap());
}

/// A long authority chain evaluates in time linear in its links (each
/// entry's `A*` from its parents' ancestry bit sets, once).
#[test]
fn a_long_chain_evaluates_quickly() {
  let d = devs();
  let b = base();
  let mut chain = vec![b.g.clone()];
  for i in 0..300 {
    let parent = chain.last().unwrap().hash();
    let admins: Vec<&Dev> = if i % 2 == 0 {
      vec![&d[0], &d[1]]
    } else {
      vec![&d[0]]
    };
    chain.push(entry(&d[0].key, &[parent], &admins));
  }
  let t = Instant::now();
  let mut cache = Cache::default();
  let r = evaluate_with(&b.pin, &chain, &mut cache, &Limits::LOCAL).unwrap();
  let cold = t.elapsed();
  let t = Instant::now();
  evaluate_with(&b.pin, &chain, &mut cache, &Limits::LOCAL).unwrap();
  let warm = t.elapsed();
  assert_eq!(r.heads.len(), 1);
  eprintln!("301 entries: {cold:?} cold, {warm:?} warm");
  assert!(warm < Duration::from_secs(2), "{warm:?}");
}

#[test]
fn routes_and_device_keys_need_the_current_bundle() {
  let d = devs();
  let b = base();
  let n = &d[3];
  let old = admit(&d[0].key, n, n.key.public(), 1, b.g.hash());
  let new = admit(&d[0].key, n, n.alt.public(), 2, b.g.hash());
  let route = |by: &SecretBundle, endpoint: u8, seq: u64| {
    Signed::sign(
      by,
      &Route {
        version: VERSION,
        fleet: FLEET,
        node: n.node,
        key: by.key_id(),
        endpoint: [endpoint; 32],
        seq,
      },
    )
  };
  let device = |by: &SecretBundle, key: u8, seq: u64| {
    Signed::sign(
      by,
      &DeviceKey {
        version: VERSION,
        fleet: FLEET,
        node: n.node,
        key: by.key_id(),
        x25519: [key; 32],
        seq,
      },
    )
  };
  let (r_old, r1, r2) = (
    route(&n.key, 9, 50),
    route(&n.alt, 1, 1),
    route(&n.alt, 2, 2),
  );
  let (d_old, d1) = (device(&n.key, 9, 50), device(&n.alt, 1, 1));
  let r = ev(
    &b.pin,
    &[&b.g, &b.seed_in, &old, &new, &r_old, &r2, &r1, &d_old, &d1],
  );
  assert_eq!(r.routes[&n.node].endpoint, [2; 32]);
  assert_eq!(r.devices[&n.node], [1; 32]);
}

#[test]
fn a_name_clash_keeps_both_and_is_told() {
  let d = devs();
  let b = base();
  let twin = Signed::sign(
    &d[0].key,
    &Admission {
      name: d[3].name.clone(),
      ..admit(&d[0].key, &d[4], d[4].key.public(), 1, b.g.hash())
        .decode::<Admission>()
        .unwrap()
    },
  );
  let n_in = admit(&d[0].key, &d[3], d[3].key.public(), 1, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &n_in, &twin]);
  assert!(r.access.contains_key(&d[3].node) && r.access.contains_key(&d[4].node));
  assert_eq!(r.name_clashes, BTreeSet::from([d[3].name.clone()]));
}

// --- Property tests over generated fleets ---------------------------------
// No proptest in the lock: a seeded generator, so a failure names its seed
// and reproduces.

/// A generated fleet: its statements, the entries made (with the admins
/// each lists), and the admissions made (to carry forward).
struct World {
  pin: FleetPin,
  statements: Vec<Signed>,
  entries: Vec<(Hash, Vec<usize>)>,
  admitted: Vec<(usize, Hash, u64)>,
}

fn key_of(i: usize, alt: bool) -> &'static SecretBundle {
  let d = &devs()[i];
  if alt { &d.alt } else { &d.key }
}

/// A random fleet: authority changes by current and former admins (forks,
/// merges, removals carrying nodes forward or re-enrolling them, endorsed
/// or not), admissions and revocations by admins, former admins, nodes and
/// outsiders, under any entry, with clashing seqs; routes, device keys,
/// and damaged signatures.
fn world(seed: u64, ops: usize) -> World {
  let d = devs();
  let mut rng = Rng(seed);
  let g = genesis(FLEET, &d[0]);
  let mut w = World {
    pin: pin_of(&g),
    statements: vec![g.clone()],
    entries: vec![(g.hash(), vec![0])],
    admitted: vec![(0, g.hash(), 1)],
  };
  w.statements
    .push(admit(&d[0].key, &d[0], d[0].key.public(), 1, g.hash()));
  for _ in 0..ops {
    let pick = |rng: &mut Rng, w: &World| w.entries[rng.below(w.entries.len())].clone();
    match rng.below(12) {
      0..=2 => {
        let (parent, parent_admins) = pick(&mut rng, &w);
        let mut admins = parent_admins.clone();
        let mut parents = vec![parent];
        if rng.chance(1, 4) {
          let (other, more) = pick(&mut rng, &w);
          if other != parent {
            parents.push(other);
            admins.retain(|a| more.contains(a));
          }
        }
        if admins.is_empty() {
          admins.push(0);
        }
        let who = rng.below(6);
        if admins.contains(&who) && admins.len() > 1 {
          admins.retain(|a| *a != who);
        } else if !admins.contains(&who) {
          admins.push(who);
        }
        // Usually an admin of the parent signs; sometimes anyone.
        let signer = if rng.chance(3, 4) {
          parent_admins[rng.below(parent_admins.len())]
        } else {
          rng.below(d.len())
        };
        let listed: Vec<Adm> = admins.iter().map(|i| adm(&d[*i])).collect();
        if rng.chance(1, 2) {
          // Re-issues: carry-forwards of admissions made, or enrollments.
          let mut items = Vec::new();
          for _ in 0..rng.below(4) {
            let (node, auth, seq) = w.admitted[rng.below(w.admitted.len())];
            let source = rng.chance(3, 4).then_some((auth, seq));
            let alt = source.is_none() && rng.chance(1, 2);
            items.push(reissue(
              &d[node],
              key_of(node, alt).public(),
              seq + 1,
              source,
            ));
          }
          let endorse = !admins.contains(&signer) || rng.chance(1, 8);
          let re = if endorse {
            let by = admins[rng.below(admins.len())];
            entry_endorsed(
              key_of(signer, false),
              key_of(by, false),
              &parents,
              &listed,
              items.clone(),
            )
          } else {
            entry_re(key_of(signer, false), &parents, &listed, items.clone())
          };
          for it in &items {
            let node = d.iter().position(|x| x.node == it.node).unwrap();
            w.admitted.push((node, re.hash(), it.seq));
          }
          w.entries.push((re.hash(), admins));
          w.statements.push(re.e);
          w.statements.push(re.b);
        } else {
          let by = key_of(signer, false);
          let s = Signed::sign(by, &body(by, &parents, &listed, None, None));
          w.entries.push((s.hash(), admins));
          w.statements.push(s);
        }
      }
      3..=6 => {
        let (auth, admins) = pick(&mut rng, &w);
        let signer = if rng.chance(4, 5) {
          admins[rng.below(admins.len())]
        } else {
          rng.below(d.len())
        };
        let node = 1 + rng.below(d.len() - 1);
        let bundle = key_of(node, rng.chance(1, 5)).public();
        let seq = 1 + rng.below(4) as u64;
        w.statements
          .push(admit(key_of(signer, false), &d[node], bundle, seq, auth));
        w.admitted.push((node, auth, seq));
      }
      7 | 8 => {
        let (auth, _) = pick(&mut rng, &w);
        let node = rng.below(d.len());
        let by = match rng.below(3) {
          0 => key_of(rng.below(6), false),
          1 => key_of(node, rng.chance(1, 2)),
          _ => key_of(rng.below(d.len()), rng.chance(1, 3)),
        };
        w.statements
          .push(revoke(by, &d[node], rng.below(4) as u64, auth));
      }
      9 => {
        let node = rng.below(d.len());
        let by = key_of(node, rng.chance(1, 3));
        w.statements.push(Signed::sign(
          by,
          &Route {
            version: VERSION,
            fleet: FLEET,
            node: d[node].node,
            key: by.key_id(),
            endpoint: [rng.below(4) as u8; 32],
            seq: rng.below(3) as u64,
          },
        ));
      }
      10 => {
        let node = rng.below(d.len());
        let by = key_of(node, rng.chance(1, 3));
        w.statements.push(Signed::sign(
          by,
          &DeviceKey {
            version: VERSION,
            fleet: FLEET,
            node: d[node].node,
            key: by.key_id(),
            x25519: [rng.below(4) as u8; 32],
            seq: rng.below(3) as u64,
          },
        ));
      }
      _ => {
        // A copy of a statement with a damaged signature (at most one per
        // body stays within the limits).
        let mut s = w.statements[rng.below(w.statements.len())].clone();
        if s.kind != Kind::Batch {
          let at = rng.below(s.sig.ml_dsa_65.len());
          s.sig.ml_dsa_65[at] ^= 1;
          w.statements.push(s);
        }
      }
    }
  }
  w
}

fn same(a: &Roster, b: &Roster, what: &str) {
  assert_eq!(a.access, b.access, "{what}: access");
  assert_eq!(a.admins, b.admins, "{what}: A*");
  assert_eq!(a.conflicts, b.conflicts, "{what}: conflicts");
  assert_eq!(a, b, "{what}: the whole roster");
}

fn run(pin: &FleetPin, set: &[&Signed], cache: &mut Cache) -> Roster {
  evaluate_with(pin, set.iter().copied(), cache, &Limits::LOCAL).unwrap()
}

/// Test 14 (release gate): every order, batching, duplicate and restart of
/// one statement set gives the same roster.
#[test]
fn order_invariance() {
  let (mut granted, mut forks, mut conflicts, mut carried) = (0, 0, 0, 0);
  for seed in 0..24u64 {
    let w = world(seed, 36);
    let base = evaluate(&w.pin, &w.statements).unwrap();
    granted += base.access.len();
    forks += usize::from(base.forked());
    conflicts += base.conflicts.len();
    carried += base
      .access
      .values()
      .filter(|m| m.authority != w.pin.genesis)
      .count();
    let mut rng = Rng(seed ^ 0xa5a5);
    let mut cache = Cache::default();
    for round in 0..16 {
      let mut order: Vec<&Signed> = w.statements.iter().collect();
      rng.shuffle(&mut order);
      for _ in 0..rng.below(4) {
        order.push(order[rng.below(order.len())]);
      }
      same(
        &run(&w.pin, &order, &mut cache),
        &base,
        &format!("seed {seed}, permutation {round}"),
      );
      let mut held: Vec<&Signed> = Vec::new();
      let mut at = 0;
      while at < order.len() {
        let n = 1 + rng.below(8);
        held.extend(order[at..(at + n).min(order.len())].iter().copied());
        at += n;
        run(&w.pin, &held, &mut cache);
      }
      same(
        &run(&w.pin, &held, &mut cache),
        &base,
        &format!("seed {seed}, batches {round}"),
      );
    }
    let back: Vec<Signed> = w
      .statements
      .iter()
      .map(|s| Signed::from_bytes(&s.to_bytes()).unwrap())
      .collect();
    same(
      &evaluate(&w.pin, &back).unwrap(),
      &base,
      &format!("seed {seed}, restart"),
    );
  }
  eprintln!(
    "order invariance: 24 worlds, {granted} grants ({carried} past the genesis), {forks} forks, {conflicts} conflicts"
  );
  assert!(granted > 24, "access granted {granted} times");
  assert!(forks > 0 && conflicts > 0 && carried > 0);
}

/// No node gains access, or another bundle, from `after` over `before`.
fn grants_nothing(before: &Roster, after: &Roster, what: &str) {
  for (node, m) in &after.access {
    assert_eq!(
      before.access.get(node),
      Some(m),
      "{what}: {node} gained access"
    );
  }
}

/// Test 15 (release gate): adding a revocation, or any statement signed by
/// a key outside `A*`, never gives a node access. Most additions aim at a
/// node that has access (by a current admin under a head, or by the node
/// itself), so many really take access away.
#[test]
fn revocation_monotonicity() {
  let d = devs();
  let (mut checked, mut denied) = (0, 0);
  for seed in 100..124u64 {
    let w = world(seed, 30);
    let mut cache = Cache::default();
    let all: Vec<&Signed> = w.statements.iter().collect();
    let before = run(&w.pin, &all, &mut cache);
    let mut rng = Rng(seed ^ 0x5a5a);
    let outside: Vec<usize> = (0..d.len())
      .filter(|i| !before.admins.contains_key(&d[*i].key.key_id()))
      .collect();
    let members: Vec<(NodeId, Member)> =
      before.access.iter().map(|(n, m)| (*n, m.clone())).collect();
    let heads: Vec<Hash> = before.heads.iter().copied().collect();
    for k in 0..20 {
      let (auth, admins) = w.entries[rng.below(w.entries.len())].clone();
      let node = rng.below(d.len());
      let extra = match k % 10 {
        // Aimed: the node itself, revoking its current admission.
        0..=2 if !members.is_empty() => {
          let (n, m) = &members[rng.below(members.len())];
          let dev = d.iter().find(|x| x.node == *n).unwrap();
          revoke(secret_of(&m.key).unwrap(), dev, m.seq, m.authority)
        }
        // Aimed: a current admin, under a head.
        3..=5 if !members.is_empty() && !before.admins.is_empty() => {
          let (n, m) = &members[rng.below(members.len())];
          let dev = d.iter().find(|x| x.node == *n).unwrap();
          let keys: Vec<&KeyId> = before.admins.keys().collect();
          let by = secret_of(keys[rng.below(keys.len())]).unwrap();
          revoke(by, dev, m.seq, heads[rng.below(heads.len())])
        }
        // A revocation by anyone, under any entry.
        6 | 7 => revoke(
          key_of(rng.below(d.len()), rng.chance(1, 4)),
          &d[node],
          rng.below(4) as u64,
          auth,
        ),
        // An admission by a key outside A*.
        8 if !outside.is_empty() => {
          let by = outside[rng.below(outside.len())];
          admit(
            key_of(by, false),
            &d[node],
            key_of(node, rng.chance(1, 2)).public(),
            1 + rng.below(6) as u64,
            auth,
          )
        }
        // An authority entry by a key outside A*, granting someone admin.
        9 if !outside.is_empty() => {
          let by = outside[rng.below(outside.len())];
          let mut more = admins.clone();
          if !more.contains(&by) {
            more.push(by);
          }
          let listed: Vec<&Dev> = more.iter().map(|i| &d[*i]).collect();
          entry(key_of(by, false), &[auth], &listed)
        }
        _ => continue,
      };
      let mut set = all.clone();
      set.push(&extra);
      let after = run(&w.pin, &set, &mut cache);
      grants_nothing(&before, &after, &format!("seed {seed}, addition {k}"));
      denied += before.access.len() - after.access.len();
      checked += 1;
      rng.shuffle(&mut set);
      same(
        &evaluate(&w.pin, set.iter().copied()).unwrap(),
        &after,
        &format!("seed {seed}, addition {k}, reordered"),
      );
    }
  }
  eprintln!("monotonicity: {checked} additions checked, {denied} grants taken away, none given");
  assert!(checked > 300, "{checked}");
  assert!(
    denied * 4 > checked,
    "too few additions took access away: {denied} of {checked}"
  );
}
