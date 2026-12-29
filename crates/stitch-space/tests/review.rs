//! Opus's review of the view, 2026-12-29: what must hold and does not yet.
//! Each is ignored until the crate follows; the rule is in
//! docs/spaces/envelope.md §7 (1, 5, 7) and
//! docs/spaces/store-authority-airlock.md §2.2. When one passes, it loses
//! its `ignore`.

mod common;

use common::{World, key};
use stitch_space::{ActMark, Content, kind};

/// What is published stays with the space: a member's own statement about
/// their own log never hides what they wrote.
#[test]
#[ignore = "a second delegation of a log hides all of it"]
fn delegating_a_log_twice_does_not_wipe_it() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  let post = w.post(&mut log, g);
  w.checkpoint(&log);
  assert!(w.view().records.contains_key(&post));
  w.redelegate(b, &log, key(9));
  assert!(w.view().records.contains_key(&post));
}

#[test]
#[ignore = "a revocation or a departure pinning a header nobody holds hides the log"]
fn a_pin_nobody_holds_does_not_wipe_the_member_s_own_log() {
  let (a, b) = (key(0), key(1));
  for departs in [false, true] {
    let mut w = World::new(a);
    let g = w.genesis;
    let b_id = w.admit(a, g, b, 1, false);
    let mut log = w.delegate(b, b_id, key(8));
    let post = w.post(&mut log, g);
    let hide = w.act(&mut log, g, kind::WITHDRAW, post);
    w.checkpoint(&log);
    // A real entry of the log, never sent to anyone.
    let mut kept = log.clone();
    let at = w.items.len();
    let ghost = w.post(&mut kept, g);
    w.items.truncate(at);
    if departs {
      w.depart(b, b_id, g, vec![(log.id, ghost)]);
    } else {
      w.revoke(b, &log, Some(ghost));
    }
    let v = w.view();
    assert!(v.records.contains_key(&post), "departs: {departs}");
    // An act that cannot be placed does not count yet.
    assert_eq!(v.marks[&hide].act, Some(ActMark::Unplaced));
  }
}

/// Whoever holds a key the member rotated away from years ago must not be
/// able to hide what was written since.
#[test]
#[ignore = "a second rotation of an old key hides every log delegated since"]
fn an_old_key_rotated_again_does_not_wipe_what_came_after() {
  let (a, b, b2, thief) = (key(0), key(1), key(4), key(5));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  w.rotate(b_id, b, b2, 1);
  let mut log = w.delegate(b2, b_id, key(8));
  let post = w.post(&mut log, g);
  w.checkpoint(&log);
  assert!(w.view().records.contains_key(&post));
  w.rotate(b_id, b, thief, 1);
  let v = w.view();
  assert!(v.roster.members[&b_id].key_conflict && !v.roster.members[&b_id].active);
  assert!(v.records.contains_key(&post));
}

/// The exception for a sole admin is not for a member whose log still
/// names the head from when there was one.
#[test]
#[ignore = "the sole-admin exception is read only at the head the act names"]
fn a_stale_head_does_not_let_a_plain_member_restore() {
  let (a, b, c) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  w.admit(a, g, c, 1, false);
  let mut a_log = w.delegate(a, w.founder, key(8));
  let leaked = w.post(&mut a_log, g);
  let hide = w.act(&mut a_log, g, kind::WITHDRAW, leaked);
  w.checkpoint(&a_log);
  // Now there is a second admin, C; B's log goes on naming the genesis.
  w.authority(a, &[g], &[a, c]);
  let mut b_log = w.delegate(b, b_id, key(9));
  let back = w.act(&mut b_log, g, kind::RESTORE, hide);
  w.checkpoint(&b_log);
  let v = w.view();
  assert_eq!(v.marks[&back].act, Some(ActMark::NoPower));
  assert!(matches!(
    v.marks[&leaked].content,
    Content::Withdrawn { .. }
  ));
}
