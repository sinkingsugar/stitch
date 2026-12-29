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
#[ignore = "a member who fills the statements' bound cannot be removed"]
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

  let n = Limits::LOCAL.statements;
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
