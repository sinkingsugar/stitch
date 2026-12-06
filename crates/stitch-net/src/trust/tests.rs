//! `evaluate`'s tests (design §2.6, Peer identity v2 §10): the cases one by
//! one, then the release gates as property tests over generated fleets:
//! order invariance (14) and revocation monotonicity (15).

use std::collections::BTreeSet;
use std::sync::OnceLock;

use super::*;

/// A device of the tests: its node, name, bundle, and a second bundle for
/// rotations.
struct Dev {
  node: NodeId,
  name: String,
  key: SecretBundle,
  alt: SecretBundle,
}

fn dev(name: &str) -> Dev {
  Dev {
    node: NodeId::generate(),
    name: name.into(),
    key: SecretBundle::generate(),
    alt: SecretBundle::generate(),
  }
}

/// Keys are slow to make in debug builds: the devices are made once.
fn devs() -> &'static [Dev] {
  static DEVS: OnceLock<Vec<Dev>> = OnceLock::new();
  DEVS.get_or_init(|| {
    [
      "seed", "phone", "laptop", "server", "tablet", "mini", "outsider",
    ]
    .iter()
    .map(|n| dev(n))
    .collect()
  })
}

const FLEET: FleetId = FleetId([7; 16]);

fn genesis(fleet: FleetId, seed: &Dev) -> Signed {
  Signed::sign(
    &seed.key,
    &Authority {
      version: VERSION,
      fleet,
      parents: vec![],
      admins: vec![Admin {
        node: seed.node,
        bundle: seed.key.public().clone(),
      }],
      home: Some("r-home".into()),
      reissued: vec![],
      issued_at: 0,
      signer: seed.key.key_id(),
    },
  )
}

fn pin_of(g: &Signed) -> FleetPin {
  FleetPin::of(g).unwrap()
}

fn entry(by: &SecretBundle, parents: &[Hash], admins: &[&Dev], reissued: Vec<Reissue>) -> Signed {
  Signed::sign(
    by,
    &Authority {
      version: VERSION,
      fleet: FLEET,
      parents: parents.to_vec(),
      admins: admins
        .iter()
        .map(|d| Admin {
          node: d.node,
          bundle: d.key.public().clone(),
        })
        .collect(),
      home: None,
      reissued,
      issued_at: 1,
      signer: by.key_id(),
    },
  )
}

fn reissue(d: &Dev, bundle: &KeyBundle, seq: u64) -> Reissue {
  Reissue {
    node: d.node,
    name: d.name.clone(),
    bundle: bundle.clone(),
    seq,
    legacy_endpoint: None,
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
  evaluate(pin, set.iter().copied())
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
  let mut other_fleet = Admission {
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
  };
  let other = Signed::sign(&d[0].key, &other_fleet);
  other_fleet.fleet = FLEET;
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
  let forged = Signed {
    sig: d[6].key.sign(Kind::Admission.domain(), &good.body),
    ..good.clone()
  };
  let ed_only = Signed {
    sig: DualSignature {
      ed25519: good.sig.ed25519.clone(),
      ml_dsa_65: forged.sig.ml_dsa_65.clone(),
    },
    ..good.clone()
  };
  let ml_only = Signed {
    sig: DualSignature {
      ed25519: forged.sig.ed25519.clone(),
      ml_dsa_65: good.sig.ml_dsa_65.clone(),
    },
    ..good.clone()
  };
  for s in [&ed_only, &ml_only] {
    let r = ev(&b.pin, &[&b.g, &b.seed_in, s]);
    assert!(!r.access.contains_key(&d[1].node));
    assert!(r.rejected.contains_key(&s.hash()));
  }
  // With the genuine signature too, the statement stands (one valid
  // signature pair is enough; the others are only ignored).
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
  // Without the pinned genesis, nothing.
  let r = ev(&b.pin, &[&b.seed_in]);
  assert!(r.access.is_empty() && r.admins.is_empty());
  // A genesis of another fleet does not count under this pin either.
  let foreign = genesis(FleetId([1; 16]), &d[0]);
  let r = ev(&pin_of(&foreign), &[&b.g, &b.seed_in]);
  assert!(r.access.is_empty());
}

#[test]
fn a_conflict_stays_denied_whatever_is_revoked_until_resolved() {
  let d = devs();
  let b = base();
  let (seed, q, c) = (&d[0], &d[1], &d[3]);
  // The seed makes q an admin; both admit c at seq 1, with different bundles.
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, q], vec![]);
  let q_in = admit(&seed.key, q, q.key.public(), 1, h1.hash());
  let by_seed = admit(&seed.key, c, c.key.public(), 1, h1.hash());
  let by_q = admit(&q.key, c, c.alt.public(), 1, h1.hash());
  // q removed (re-issuing seed and q's own access is not needed: q goes),
  // then q's node revoked.
  let h2 = entry(
    &seed.key,
    &[h1.hash()],
    &[seed],
    vec![reissue(seed, seed.key.public(), 2)],
  );
  let q_out = revoke(&seed.key, q, 1, h2.hash());
  let all = [&b.g, &b.seed_in, &h1, &q_in, &by_seed, &by_q, &h2, &q_out];
  // Every order, every prefix: c never has access (seeded permutations).
  let mut rng = Rng(11);
  for _ in 0..200 {
    let mut order = all.to_vec();
    rng.shuffle(&mut order);
    let mut cache = Cache::default();
    for i in 1..=order.len() {
      let r = evaluate_with(&b.pin, order[..i].iter().copied(), &mut cache);
      let held = |s: &Signed| order[..i].contains(&s);
      // Once both admissions and their authority are held, c is in
      // conflict and never has access, whatever else came or comes.
      let at: Vec<_> = order[..i]
        .iter()
        .map(|s| all.iter().position(|t| t == s).unwrap())
        .collect();
      if held(&b.g) && held(&by_seed) && held(&by_q) && held(&h1) {
        assert!(r.conflicts.contains(&c.node), "{at:?}");
      }
      if held(&by_seed) && held(&by_q) {
        assert!(!r.access.contains_key(&c.node), "{at:?}");
      }
    }
  }
  let r = ev(&b.pin, &all);
  assert!(r.conflicts.contains(&c.node));
  assert!(!r.admins.contains_key(&q.key.key_id()));
  // Across a restart (statements read back from bytes): the same.
  let back: Vec<Signed> = all
    .iter()
    .map(|s| Signed::from_bytes(&s.to_bytes()).unwrap())
    .collect();
  assert_eq!(evaluate(&b.pin, &back), r);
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
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, x], vec![]);
  let x_in = admit(&seed.key, x, x.key.public(), 1, h1.hash());
  let n_in = admit(&x.key, n, n.key.public(), 1, h1.hash());
  // x removed; the seed re-issues everyone who keeps access (n and itself).
  let h2 = entry(
    &seed.key,
    &[h1.hash()],
    &[seed],
    vec![
      reissue(seed, seed.key.public(), 2),
      reissue(n, n.key.public(), 2),
    ],
  );
  let x_out = revoke(&seed.key, x, 1, h2.hash());
  let mut set = vec![&b.g, &b.seed_in, &h1, &x_in, &n_in, &h2, &x_out];
  let r = ev(&b.pin, &set);
  assert!(
    has(&r, n, n.key.public()),
    "n keeps access through the re-issue"
  );
  assert!(!r.access.contains_key(&x.node));
  assert_eq!(r.admins.keys().collect::<Vec<_>>(), [&seed.key.key_id()]);

  // What x signs afterwards, on the heads it had: an admission of an
  // outsider, a high-seq admission and a revocation of n, and an entry on
  // an old parent making the outsider an admin.
  let z_in = admit(&x.key, z, z.key.public(), 1, h1.hash());
  let n_hijack = admit(&x.key, n, z.key.public(), 99, h1.hash());
  let n_cut = revoke(&x.key, n, 99, h1.hash());
  let fork = entry(&x.key, &[h1.hash()], &[seed, x, z], vec![]);
  let z_by_z = admit(&z.key, z, z.key.public(), 1, fork.hash());
  set.extend([&z_in, &n_hijack, &n_cut, &fork, &z_by_z]);
  let r2 = ev(&b.pin, &set);
  assert!(
    !r2.access.contains_key(&z.node),
    "the outsider never gets in"
  );
  assert!(
    has(&r2, n, n.key.public()),
    "n untouched: re-issued under h2"
  );
  assert!(r2.forked());
  assert_eq!(r2.admins.keys().collect::<Vec<_>>(), [&seed.key.key_id()]);
  assert!(!r2.admins.contains_key(&z.key.key_id()));

  // The kill switch it keeps (accepted, recovery is a new genesis): a fork
  // on an old parent that drops the seed suspends what the seed signed. It
  // denies; it grants nothing.
  let drop_seed = entry(&x.key, &[h1.hash()], &[x], vec![]);
  set.push(&drop_seed);
  let r3 = ev(&b.pin, &set);
  assert!(r3.admins.is_empty());
  assert!(r3.access.is_empty());
}

#[test]
fn a_fork_intersects_and_a_merge_by_a_current_admin_settles_it() {
  let d = devs();
  let b = base();
  let (seed, p, l, t) = (&d[0], &d[1], &d[2], &d[4]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, p], vec![]);
  // Concurrently: the seed adds l, p adds t.
  let a = entry(&seed.key, &[h1.hash()], &[seed, p, l], vec![]);
  let bb = entry(&p.key, &[h1.hash()], &[seed, p, t], vec![]);
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb]);
  assert!(r.forked());
  let ids: BTreeSet<_> = r.admins.keys().copied().collect();
  assert_eq!(ids, BTreeSet::from([seed.key.key_id(), p.key.key_id()]));
  // No pause: a current admin still admits during the fork.
  let n_in = admit(&p.key, &d[3], d[3].key.public(), 1, bb.hash());
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb, &n_in]);
  assert!(has(&r, &d[3], d[3].key.public()));
  // l, added on one branch only, cannot merge; the seed can.
  let by_l = entry(&l.key, &[a.hash(), bb.hash()], &[seed, p, l, t], vec![]);
  let r = ev(&b.pin, &[&b.g, &h1, &a, &bb, &by_l]);
  assert!(r.forked() && r.rejected.contains_key(&by_l.hash()));
  let m = entry(&seed.key, &[a.hash(), bb.hash()], &[seed, p, l, t], vec![]);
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
  // `--compromised`: the old seq revoked, so the old bundle is dead, even
  // if an admission later binds it again.
  let cut = revoke(&seed.key, n, 1, b.g.hash());
  let again = admit(&seed.key, n, n.key.public(), 3, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &cut, &again]);
  assert!(
    !r.access.contains_key(&n.node),
    "the old bundle never returns"
  );
  // A replay of the old admission after the revocation: still denied, and
  // only a fresh bundle comes back.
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
  // The rotated-out bundle revoking "everything": only its own admission.
  let by_old = revoke(&n.key, n, 99, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &by_old]);
  assert!(has(&r, n, n.alt.public()));
  // The current bundle revoking itself.
  let by_new = revoke(&n.alt, n, 99, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &by_new]);
  assert!(!r.access.contains_key(&n.node));
  // Nobody else's bundle revokes a node.
  let by_other = revoke(&d[4].key, n, 99, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &old, &new, &by_other]);
  assert!(has(&r, n, n.alt.public()) && r.rejected.contains_key(&by_other.hash()));
}

/// Test 19: an admin removed while a node is offline; the node regains
/// access with no user action, through any peer that has the removal,
/// however much of the batch it synced: the re-issues are inside the
/// authority entry, so no peer holds the new head without them.
#[test]
fn partial_sync_of_an_admin_removal_never_locks_a_node_out() {
  let d = devs();
  let b = base();
  let (seed, x, off) = (&d[0], &d[2], &d[3]);
  let h1 = entry(&seed.key, &[b.g.hash()], &[seed, x], vec![]);
  let x_in = admit(&seed.key, x, x.key.public(), 1, h1.hash());
  let off_in = admit(&x.key, off, off.key.public(), 1, h1.hash());
  let h2 = entry(
    &seed.key,
    &[h1.hash()],
    &[seed],
    vec![
      reissue(seed, seed.key.public(), 2),
      reissue(off, off.key.public(), 2),
    ],
  );
  let x_out = revoke(&seed.key, x, 1, h2.hash());
  let before = [&b.g, &b.seed_in, &h1, &x_in, &off_in];
  // A peer that synced nothing of the removal, one that has only the
  // entry, one with the entry and the revocation: the offline node, which
  // carries its old admission, has access with each.
  for got in [vec![], vec![&h2], vec![&h2, &x_out]] {
    let mut set = before.to_vec();
    set.extend(got);
    let r = ev(&b.pin, &set);
    assert!(has(&r, off, off.key.public()), "{set:?}");
  }
  // Had the re-issue been a separate admission, a peer with the entry but
  // not it would lock the node out until it synced the rest.
  let h2_bare = entry(&seed.key, &[h1.hash()], &[seed], vec![]);
  let off_again = admit(&seed.key, off, off.key.public(), 2, h2_bare.hash());
  let mut set = before.to_vec();
  set.push(&h2_bare);
  assert!(!ev(&b.pin, &set).access.contains_key(&off.node));
  set.push(&off_again);
  assert!(has(&ev(&b.pin, &set), off, off.key.public()));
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
  let mut twin = admit(&d[0].key, &d[4], d[4].key.public(), 1, b.g.hash());
  let body = Admission {
    name: d[3].name.clone(),
    ..twin.decode::<Admission>().unwrap()
  };
  twin = Signed::sign(&d[0].key, &body);
  let n_in = admit(&d[0].key, &d[3], d[3].key.public(), 1, b.g.hash());
  let r = ev(&b.pin, &[&b.g, &b.seed_in, &n_in, &twin]);
  assert!(r.access.contains_key(&d[3].node) && r.access.contains_key(&d[4].node));
  assert_eq!(r.name_clashes, BTreeSet::from([d[3].name.clone()]));
}

// ---------------------------------------------------------------------
// Property tests over generated fleets (no proptest in the lock: a seeded
// generator, so a failure names its seed and reproduces).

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

/// A generated fleet: its statements, and the entries made (with the admin
/// set each lists) to build more on.
struct World {
  pin: FleetPin,
  statements: Vec<Signed>,
  entries: Vec<(Hash, Vec<usize>)>,
}

fn key_of(i: usize, alt: bool) -> &'static SecretBundle {
  let d = &devs()[i];
  if alt { &d.alt } else { &d.key }
}

fn entry_of(rng: &mut Rng, w: &World, parents: &[Hash], admins: &[usize]) -> Signed {
  let signer = if rng.chance(3, 4) {
    // An admin of the (first) parent: usually a valid entry.
    let listed = &w.entries.iter().find(|(h, _)| *h == parents[0]).unwrap().1;
    listed[rng.below(listed.len())]
  } else {
    rng.below(devs().len())
  };
  let d = devs();
  let reissued = if rng.chance(1, 2) {
    let mut out = Vec::new();
    for (i, dev) in d.iter().enumerate().take(6) {
      if rng.chance(1, 2) {
        let alt = rng.chance(1, 6);
        out.push(reissue(
          dev,
          key_of(i, alt).public(),
          1 + rng.below(4) as u64,
        ));
      }
    }
    out
  } else {
    vec![]
  };
  let admins: Vec<&Dev> = admins.iter().map(|i| &d[*i]).collect();
  entry(key_of(signer, false), parents, &admins, reissued)
}

/// A random fleet: authority changes by current and former admins (forks,
/// merges), admissions and revocations by admins, former admins, nodes and
/// outsiders, under any entry, with clashing seqs; routes, device keys, and
/// a few bad signatures.
fn world(seed: u64, ops: usize) -> World {
  let d = devs();
  let mut rng = Rng(seed);
  let g = genesis(FLEET, &d[0]);
  let mut w = World {
    pin: pin_of(&g),
    statements: vec![g.clone()],
    entries: vec![(g.hash(), vec![0])],
  };
  w.statements
    .push(admit(&d[0].key, &d[0], d[0].key.public(), 1, g.hash()));
  for _ in 0..ops {
    let pick = |rng: &mut Rng, w: &World| w.entries[rng.below(w.entries.len())].clone();
    match rng.below(12) {
      0 | 1 => {
        let (parent, mut admins) = pick(&mut rng, &w);
        let mut parents = vec![parent];
        if rng.chance(1, 4) {
          let (other, more) = pick(&mut rng, &w);
          if other != parent {
            parents.push(other);
            admins.retain(|a| more.contains(a));
          }
        }
        let who = rng.below(6);
        if admins.contains(&who) && admins.len() > 1 {
          admins.retain(|a| *a != who);
        } else if !admins.contains(&who) {
          admins.push(who);
        }
        let s = entry_of(&mut rng, &w, &parents, &admins);
        w.entries.push((s.hash(), admins));
        w.statements.push(s);
      }
      2..=6 => {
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
      }
      7 | 8 => {
        let (auth, _) = pick(&mut rng, &w);
        let node = rng.below(d.len());
        // An admin or former one, the node itself (either bundle), anyone.
        let by = match rng.below(3) {
          0 => key_of(rng.below(6), false),
          1 => key_of(node, rng.chance(1, 2)),
          _ => key_of(rng.below(d.len()), rng.chance(1, 3)),
        };
        let through = rng.below(4) as u64;
        w.statements.push(revoke(by, &d[node], through, auth));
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
        // A copy of a statement with a damaged signature.
        let mut s = w.statements[rng.below(w.statements.len())].clone();
        let at = rng.below(s.sig.ml_dsa_65.len());
        s.sig.ml_dsa_65[at] ^= 1;
        w.statements.push(s);
      }
    }
  }
  w
}

/// What must match between two evaluations.
fn same(a: &Roster, b: &Roster, what: &str) {
  assert_eq!(a.access, b.access, "{what}: access");
  assert_eq!(a.admins, b.admins, "{what}: A*");
  assert_eq!(a.conflicts, b.conflicts, "{what}: conflicts");
  assert_eq!(a, b, "{what}: the whole roster");
}

/// Test 14 (release gate): every order, batching, duplicate and restart of
/// one statement set gives the same roster.
#[test]
fn order_invariance() {
  let mut granted = 0;
  let mut forks = 0;
  let mut conflicts = 0;
  for seed in 0..24u64 {
    let w = world(seed, 36);
    let base = evaluate(&w.pin, &w.statements);
    granted += base.access.len();
    forks += usize::from(base.forked());
    conflicts += base.conflicts.len();
    let mut rng = Rng(seed ^ 0xa5a5);
    let mut cache = Cache::default();
    for round in 0..16 {
      let mut order: Vec<&Signed> = w.statements.iter().collect();
      rng.shuffle(&mut order);
      // Duplicates, as two peers delivering the same record do.
      for _ in 0..rng.below(4) {
        order.push(order[rng.below(order.len())]);
      }
      same(
        &evaluate_with(&w.pin, order.iter().copied(), &mut cache),
        &base,
        &format!("seed {seed}, permutation {round}"),
      );
      // Batches: what a node holds grows by syncs; after the last, the
      // roster is the same as from scratch.
      let mut held: Vec<&Signed> = Vec::new();
      let mut at = 0;
      while at < order.len() {
        let n = 1 + rng.below(8);
        held.extend(order[at..(at + n).min(order.len())].iter().copied());
        at += n;
        evaluate_with(&w.pin, held.iter().copied(), &mut cache);
      }
      same(
        &evaluate_with(&w.pin, held.iter().copied(), &mut cache),
        &base,
        &format!("seed {seed}, batches {round}"),
      );
    }
    // A restart: statements read back from their bytes, nothing cached.
    let back: Vec<Signed> = w
      .statements
      .iter()
      .map(|s| Signed::from_bytes(&s.to_bytes()).unwrap())
      .collect();
    same(
      &evaluate(&w.pin, &back),
      &base,
      &format!("seed {seed}, restart"),
    );
  }
  eprintln!("order invariance: 24 worlds, {granted} grants, {forks} forks, {conflicts} conflicts");
  // The generator must reach the interesting cases, or this proves little.
  assert!(granted > 24, "access granted {granted} times");
  assert!(forks > 0, "no forks generated");
  assert!(conflicts > 0, "no conflicts generated");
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
/// a key outside `A*`, never gives a node access.
#[test]
fn revocation_monotonicity() {
  let d = devs();
  let mut checked = 0;
  let mut denied = 0;
  for seed in 100..124u64 {
    let w = world(seed, 30);
    let mut cache = Cache::default();
    let before = evaluate_with(&w.pin, &w.statements, &mut cache);
    let mut rng = Rng(seed ^ 0x5a5a);
    let outside: Vec<usize> = (0..d.len())
      .filter(|i| !before.admins.contains_key(&d[*i].key.key_id()))
      .collect();
    for k in 0..14 {
      let (auth, admins) = w.entries[rng.below(w.entries.len())].clone();
      let node = rng.below(d.len());
      let extra = match k % 4 {
        // A revocation, by anyone.
        0 | 1 => revoke(
          key_of(rng.below(d.len()), rng.chance(1, 4)),
          &d[node],
          rng.below(4) as u64,
          auth,
        ),
        // An admission by a key outside A*.
        2 if !outside.is_empty() => {
          let by = outside[rng.below(outside.len())];
          admit(
            key_of(by, false),
            &d[node],
            key_of(node, rng.chance(1, 2)).public(),
            1 + rng.below(6) as u64,
            auth,
          )
        }
        // An authority entry by a key outside A* (an old admin on an old
        // parent), granting someone admin.
        _ if !outside.is_empty() => {
          let by = outside[rng.below(outside.len())];
          let mut more = admins.clone();
          if !more.contains(&by) {
            more.push(by);
          }
          let listed: Vec<&Dev> = more.iter().map(|i| &d[*i]).collect();
          entry(key_of(by, false), &[auth], &listed, vec![])
        }
        _ => continue,
      };
      let mut set: Vec<&Signed> = w.statements.iter().collect();
      set.push(&extra);
      let after = evaluate_with(&w.pin, set.iter().copied(), &mut cache);
      grants_nothing(&before, &after, &format!("seed {seed}, addition {k}"));
      denied += before.access.len() - after.access.len();
      checked += 1;
      // And in another order, from scratch: the same.
      rng.shuffle(&mut set);
      same(
        &evaluate(&w.pin, set.iter().copied()),
        &after,
        &format!("seed {seed}, addition {k}, reordered"),
      );
    }
  }
  eprintln!("monotonicity: {checked} additions checked, {denied} grants taken away, none given");
  assert!(checked > 200, "{checked}");
  assert!(
    denied > 0,
    "no addition ever took access away: the generator is too weak"
  );
}

#[test]
fn the_cache_changes_nothing() {
  let w = world(7, 40);
  let mut cache = Cache::default();
  let a = evaluate_with(&w.pin, &w.statements, &mut cache);
  let b = evaluate_with(&w.pin, &w.statements, &mut cache);
  assert_eq!(a, evaluate(&w.pin, &w.statements));
  assert_eq!(a, b);
}
