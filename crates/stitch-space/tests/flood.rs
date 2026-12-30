//! One member's statements must not stop the space's (docs/spaces/
//! store-authority-airlock.md §1.3): the bound on trust statements is the
//! whole space's, and any member can sign as many as they like.

mod common;

use common::key;
use stitch_space::statement::DeviceReason;
use stitch_space::trust::Limits;
use stitch_space::{Caps, Hash, LogId, MemberId, Signed, Signer, Status, Store, found};
use tempfile::TempDir;

/// B, a plain member, delegates logs until the store takes no more; then
/// the admin removes B.
#[test]
fn a_member_who_floods_statements_can_still_be_removed() {
  let (a, b) = (key(0), key(1));
  let genesis = found(a, "ada", [4; 32], 0);
  let dir = TempDir::new().unwrap();
  let mut store = Store::create(dir.path(), &genesis, Caps::default()).unwrap();
  let space = store.space();
  let head: Hash = *store.view().roster.heads.iter().next().unwrap();
  let admin = Signer::new(space, a, 0);
  let b_id = MemberId::derive(&space, b.public());
  store
    .ingest_statements(&[admin.sign(&admin.admission(head, b.public(), "bob", 1, false))])
    .unwrap();

  // As many as an admin may sign: the bound that was the whole space's.
  let n = Limits::LOCAL.per_signer;
  let threads = std::thread::available_parallelism().map_or(4, |p| p.get());
  let flood: Vec<Signed> = std::thread::scope(|s| {
    let parts: Vec<_> = (0..threads)
      .map(|t| {
        s.spawn(move || {
          let me = Signer::new(space, b, 0);
          (t..n)
            .step_by(threads)
            .map(|i| {
              let mut id = [0u8; 16];
              id[..8].copy_from_slice(&(i as u64).to_le_bytes());
              me.sign(&me.revocation(head, LogId(id), None, DeviceReason::Retired))
            })
            .collect::<Vec<_>>()
        })
      })
      .collect();
    parts.into_iter().flat_map(|p| p.join().unwrap()).collect()
  });
  // As a peer would hand them on: in pages, until one is refused.
  for page in [4096, 1024, 256, 64, 16, 4, 1] {
    let held = store.statements().len();
    for batch in flood[held.min(flood.len())..].chunks(page) {
      if store.ingest_statements(batch).is_err() {
        break;
      }
    }
  }
  let removal = admin.sign(&admin.removal(head, b_id, vec![]));
  let took = store.ingest_statements(&[removal]);
  assert!(took.is_ok(), "{:?}", took.err());
  assert_eq!(store.view().roster.members[&b_id].status, Status::Removed);
}

/// Review H4b: what the roster costs at the bound of one admin's
/// statements, in three shapes: a chain of roster heads, each on the one
/// before; a ladder of them, each on the two before (no entry has one
/// parent); and as many revocations under one head.
///
/// ```text
/// cargo test -p stitch-space --release --test flood -- --ignored --nocapture
/// ```
#[test]
#[ignore = "a measurement: release mode, a minute of signing"]
fn the_roster_at_the_bound_of_one_admin() {
  use stitch_space::statement::{Authority, Kind, hash_of};
  let a = key(0);
  let genesis = found(a, "ada", [4; 32], 0);
  let space = stitch_space::SpaceId::of_genesis(genesis.hash());
  let admin = Signer::new(space, a, 0);
  let n = Limits::LOCAL.per_signer - 1;
  let sign_all = |bodies: Vec<Authority>| -> Vec<Signed> {
    let threads = std::thread::available_parallelism().map_or(4, |p| p.get());
    let bodies = &bodies;
    std::thread::scope(|s| {
      let parts: Vec<_> = (0..threads)
        .map(|t| {
          s.spawn(move || {
            let me = Signer::new(space, a, 0);
            (t..bodies.len())
              .step_by(threads)
              .map(|i| (i, me.sign(&bodies[i])))
              .collect::<Vec<_>>()
          })
        })
        .collect();
      let mut all: Vec<(usize, Signed)> =
        parts.into_iter().flat_map(|p| p.join().unwrap()).collect();
      all.sort_by_key(|(i, _)| *i);
      all.into_iter().map(|(_, s)| s).collect()
    })
  };
  let chain = |parents: usize| -> Vec<Signed> {
    let mut heads = vec![genesis.hash()];
    let mut bodies = Vec::with_capacity(n);
    for i in 0..n {
      let from = heads.len().saturating_sub(parents);
      let mut body = admin.authority(&heads[from..], vec![admin.admin()]);
      body.issued_at = i as i64;
      let bytes = postcard::to_stdvec(&body).unwrap();
      heads.push(hash_of(Kind::Authority.code(), &bytes));
      bodies.push(body);
    }
    let mut out = vec![genesis.clone()];
    out.extend(sign_all(bodies));
    out
  };
  let revocations: Vec<Signed> = {
    let threads = std::thread::available_parallelism().map_or(4, |p| p.get());
    let head = genesis.hash();
    let mut out = vec![genesis.clone()];
    out.extend(std::thread::scope(|s| {
      let parts: Vec<_> = (0..threads)
        .map(|t| {
          s.spawn(move || {
            let me = Signer::new(space, a, 0);
            (t..n)
              .step_by(threads)
              .map(|i| {
                let mut id = [0u8; 16];
                id[..8].copy_from_slice(&(i as u64).to_le_bytes());
                me.sign(&me.revocation(head, LogId(id), None, DeviceReason::Retired))
              })
              .collect::<Vec<_>>()
          })
        })
        .collect();
      parts
        .into_iter()
        .flat_map(|p| p.join().unwrap())
        .collect::<Vec<_>>()
    }));
    out
  };
  for (what, statements) in [
    ("a chain of heads", chain(1)),
    ("a ladder of heads", chain(2)),
    ("revocations", revocations),
  ] {
    let mut cache = stitch_space::Cache::default();
    let first = std::time::Instant::now();
    let roster =
      stitch_space::evaluate_with(&space, &statements, &mut cache, &Limits::LOCAL).unwrap();
    let first = first.elapsed();
    let again = std::time::Instant::now();
    let same =
      stitch_space::evaluate_with(&space, &statements, &mut cache, &Limits::LOCAL).unwrap();
    let again = again.elapsed();
    let copy = std::time::Instant::now();
    let copied = roster.clone();
    let copy = copy.elapsed();
    assert!(roster == same && copied == same);
    assert_eq!(roster.used.len(), statements.len(), "{what}");
    eprintln!(
      "{what}: {} statements; verified and evaluated in {first:.1?}, evaluated again in {again:.1?}, a copy of the roster in {copy:.1?}",
      statements.len()
    );
  }
}
