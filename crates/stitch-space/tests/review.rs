//! Opus's review of the view, 2026-12-29: what must hold. What is ignored
//! does not yet; when it passes, it loses its `ignore`.
//! The rule is in docs/spaces/envelope.md §7 (1, 5, 7) and
//! docs/spaces/store-authority-airlock.md §2.2.

mod common;

use common::{LogW, World, key};
use stitch_space::{ActMark, Content, Hash, MemberId, RecordHash, kind};

/// What is published stays with the space: a member's own statement about
/// their own log never hides what they wrote.
#[test]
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

// ---- a key rotated away has had its last word (envelope §7, rule 5) ----

/// B, admitted by A, rotated K1 (`key(1)`) to K2 (`key(4)`), and is an
/// admin; their log, delegated by both, hides a leaked post and erases one
/// of A's that A withdrew.
struct Rotated {
  w: World,
  b_id: MemberId,
  head: Hash,
  log: LogW,
  leaked: RecordHash,
  a_post: RecordHash,
}

fn rotated() -> Rotated {
  let (a, k1, k2) = (key(0), key(1), key(4));
  let mut w = World::new(a);
  let g = w.genesis;
  let head = w.authority(a, &[g], &[a, k1]);
  let b_id = w.admit(a, head, k1, 1, false);
  let mut a_log = w.delegate(a, w.founder, key(8));
  let a_post = w.post(&mut a_log, head);
  w.checkpoint(&a_log);
  let mut log = w.delegate(k1, b_id, key(9));
  let leaked = w.post(&mut log, head);
  w.rotate_with(b_id, k1, k2, 1, vec![log.pin()]);
  w.redelegate(k2, &log, key(9));
  w.act(&mut log, head, kind::WITHDRAW, leaked);
  w.act(&mut log, head, kind::ERASE, a_post);
  w.checkpoint(&log);
  let v = w.view();
  assert!(matches!(
    v.marks[&leaked].content,
    Content::Withdrawn { .. }
  ));
  assert!(matches!(v.marks[&a_post].content, Content::Erased { .. }));
  Rotated {
    w,
    b_id,
    head,
    log,
    leaked,
    a_post,
  }
}

#[test]
#[ignore = "a superseded key's revocation counts"]
fn an_old_key_s_revocation_does_not_bring_back_what_was_hidden() {
  let mut r = rotated();
  r.w.revoke(key(1), &r.log, None);
  let v = r.w.view();
  assert!(matches!(
    v.marks[&r.leaked].content,
    Content::Withdrawn { .. }
  ));
  assert!(matches!(v.marks[&r.a_post].content, Content::Erased { .. }));
}

#[test]
#[ignore = "a superseded key's departure, or second rotation, un-counts withdrawals"]
fn a_disputed_key_leaves_hidden_what_was_hidden() {
  for departs in [false, true] {
    let mut r = rotated();
    if departs {
      r.w.depart(key(1), r.b_id, r.head, vec![]);
    } else {
      r.w.rotate(r.b_id, key(1), key(5), 1);
    }
    let v = r.w.view();
    assert!(!v.roster.members[&r.b_id].active, "departs: {departs}");
    assert!(v.records.contains_key(&r.leaked), "departs: {departs}");
    assert!(
      matches!(v.marks[&r.leaked].content, Content::Withdrawn { .. }),
      "departs: {departs}"
    );
  }
}

#[test]
#[ignore = "a superseded key's delegation binds a live log to another device"]
fn an_old_key_does_not_give_a_live_log_to_another_device() {
  let mut r = rotated();
  r.w.redelegate(key(1), &r.log, key(10));
  let mut stolen = LogW {
    device: key(10),
    ..r.log.clone()
  };
  let mut a_log = r.w.delegate(key(0), r.w.founder, key(11));
  let mine = r.w.post(&mut a_log, r.head);
  r.w.checkpoint(&a_log);
  let post = r.w.post(&mut stolen, r.head);
  let wipe = r.w.act(&mut stolen, r.head, kind::ERASE, mine);
  r.w.checkpoint(&stolen);
  let v = r.w.view();
  assert_eq!(v.marks[&mine].content, Content::Shown);
  assert_eq!(v.marks[&wipe].act, Some(ActMark::Disowned));
  assert!(v.marks[&post].disowned);
}
