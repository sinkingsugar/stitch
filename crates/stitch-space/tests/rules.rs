//! The rules, one case each: every row of the offline-removal trace
//! (docs/spaces/store-authority-airlock.md §4.2), who a member is, what a
//! disowned entry can do, erasing alone, and whose word counts.

mod common;

use common::{Item, Key, LogW, World, key};
use stitch_space::statement::{Admin, Authority, Kind};
use stitch_space::{
  ActMark, Content, Hash, Limits, MemberId, Overflow, RecordHash, Refused, Signed, Status, View,
  Waiting, evaluate, evaluate_with, kind,
};

/// A founds the space; B and C are admitted; B has a log of `n` entries,
/// covered. The view is C's.
struct Trio {
  w: World,
  a: Key,
  b: Key,
  b_id: MemberId,
  log: LogW,
  entries: Vec<RecordHash>,
}

fn trio(n: usize) -> Trio {
  let (a, b, c) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  w.admit(a, g, c, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  let entries = (0..n).map(|_| w.post(&mut log, g)).collect();
  w.checkpoint(&log);
  Trio {
    w,
    a,
    b,
    b_id,
    log,
    entries,
  }
}

fn stands(v: &View, h: &RecordHash) -> bool {
  v.records.contains_key(h)
}

fn act(v: &View, h: &RecordHash) -> ActMark {
  v.marks[h].act.expect("an act")
}

fn erased(v: &View, h: &RecordHash) -> bool {
  matches!(v.marks[h].content, Content::Erased { .. })
}

fn withdrawn(v: &View, h: &RecordHash) -> bool {
  matches!(v.marks[h].content, Content::Withdrawn { .. })
}

// ---- store §4.2: A removes B with pins; C is offline -----------------

#[test]
fn trace_entries_after_the_pin_stand_until_the_removal_arrives() {
  let mut t = trio(4);
  let g = t.w.genesis;
  let at = t.w.items.len();
  t.w.remove(t.a, g, t.b_id, vec![(t.log.id, t.entries[1])]);
  let before = t.w.view_without(at..at + 1);
  assert!(t.entries.iter().all(|e| stands(&before, e)));
  assert_eq!(before.roster.members[&t.b_id].status, Status::Member);
  let after = t.w.view();
  assert_eq!(after.roster.members[&t.b_id].status, Status::Removed);
  assert!(stands(&after, &t.entries[0]) && stands(&after, &t.entries[1]));
  for e in &t.entries[2..] {
    assert_eq!(after.refused[e], Refused::OutsidePins);
    assert!(!stands(&after, e));
  }
}

#[test]
fn trace_a_fork_at_40_shows_both_branches_marked_then_only_the_pinned_one() {
  let mut t = trio(43);
  let g = t.w.genesis;
  let mut fork = t.w.fork_at(&t.log, t.entries[40]);
  let f41 = t.w.post(&mut fork, g);
  let f42 = t.w.post(&mut fork, g);
  t.w.checkpoint(&fork);
  let at = t.w.items.len();
  t.w.remove(t.a, g, t.b_id, vec![(t.log.id, t.entries[42])]);
  let before = t.w.view_without(at..at + 1);
  assert!(t.entries.iter().all(|e| stands(&before, e)));
  assert!(stands(&before, &f41) && stands(&before, &f42));
  for e in [&t.entries[41], &t.entries[42], &f41, &f42] {
    assert!(before.marks[e].forked);
  }
  assert!(t.entries[..41].iter().all(|e| !before.marks[e].forked));
  let after = t.w.view();
  assert!(t.entries.iter().all(|e| stands(&after, e)));
  assert_eq!(after.refused[&f41], Refused::OutsidePins);
  assert_eq!(after.refused[&f42], Refused::OutsidePins);
  assert!(after.marks.values().all(|m| !m.forked));
}

#[test]
fn trace_a_log_from_an_unseen_device_stands_until_a_removal_does_not_name_it() {
  let mut t = trio(2);
  let g = t.w.genesis;
  let mut unseen = t.w.delegate(t.b, t.b_id, key(9));
  let u0 = t.w.post(&mut unseen, g);
  let u1 = t.w.post(&mut unseen, g);
  t.w.checkpoint(&unseen);
  let at = t.w.items.len();
  t.w.remove(t.a, g, t.b_id, vec![t.log.pin()]);
  let before = t.w.view_without(at..at + 1);
  assert!(stands(&before, &u0) && stands(&before, &u1));
  let after = t.w.view();
  assert!(t.entries.iter().all(|e| stands(&after, e)));
  assert_eq!(after.refused[&u0], Refused::OutsidePins);
  assert_eq!(after.refused[&u1], Refused::OutsidePins);
}

#[test]
fn trace_entries_naming_a_roster_head_not_held_wait_hidden_then_are_out() {
  let mut t = trio(2);
  let g = t.w.genesis;
  let pin = t.log.pin();
  let ahead = t.w.post(&mut t.log, Hash([0xee; 32]));
  let next = t.w.post(&mut t.log, Hash([0xee; 32]));
  t.w.checkpoint(&t.log);
  let at = t.w.items.len();
  t.w.remove(t.a, g, t.b_id, vec![pin]);
  let before = t.w.view_without(at..at + 1);
  assert_eq!(before.waiting[&ahead], Waiting::Roster);
  assert_eq!(before.waiting[&next], Waiting::After);
  assert!(!stands(&before, &ahead) && !stands(&before, &next));
  assert!(t.entries.iter().all(|e| stands(&before, e)));
  let after = t.w.view();
  assert_eq!(after.refused[&ahead], Refused::OutsidePins);
  assert_eq!(after.refused[&next], Refused::OutsidePins);
  assert!(after.waiting.is_empty());
}

#[test]
fn trace_a_member_admitted_by_b_is_one_only_as_the_roster_says() {
  // B is no admin: the admission is refused, before and after.
  let mut t = trio(1);
  let g = t.w.genesis;
  let d = key(3);
  let d_id = t.w.admit(t.b, g, d, 1, false);
  let mut d_log = t.w.delegate(d, d_id, key(10));
  let d0 = t.w.post(&mut d_log, g);
  t.w.checkpoint(&d_log);
  let v = t.w.view();
  assert!(!v.roster.members.contains_key(&d_id));
  assert_eq!(v.waiting[&d0], Waiting::NotAdmitted);
  assert!(
    v.roster
      .rejected
      .values()
      .any(|why| why.contains("by an admin"))
  );
  t.w.remove(t.a, g, t.b_id, vec![t.log.pin()]);
  assert!(!t.w.view().roster.members.contains_key(&d_id));

  // B is an admin: the admission stands, and D's entries under that head.
  let mut t = trio(1);
  let g = t.w.genesis;
  let h1 = t.w.authority(t.a, &[g], &[t.a, t.b]);
  let d_id = t.w.admit(t.b, h1, d, 1, false);
  let mut d_log = t.w.delegate(d, d_id, key(10));
  let early = t.w.post(&mut d_log, g);
  let mut d_log2 = t.w.delegate(d, d_id, key(11));
  let d0 = t.w.post(&mut d_log2, h1);
  t.w.checkpoint(&d_log);
  t.w.checkpoint(&d_log2);
  let v = t.w.view();
  assert_eq!(v.roster.members[&d_id].status, Status::Member);
  assert!(stands(&v, &d0));
  // An entry naming a head from before its member was admitted waits.
  assert_eq!(v.waiting[&early], Waiting::NotAdmitted);
}

// ---- who a member is --------------------------------------------------

#[test]
fn an_admission_under_an_id_its_bundle_does_not_derive_is_rejected() {
  let (a, b, eve) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  // The admin re-admits B's ID under a bundle of their own choosing.
  let forged = w.admit_with(a, g, eve, 2, true, |adm| adm.member = b_id);
  let v = w.view();
  assert!(v.roster.rejected[&forged].contains("derives"));
  assert_eq!(v.roster.members[&b_id].key.key_id(), b.key_id());
  assert!(!v.roster.members[&b_id].can_act);
  assert!(!v.roster.members.contains_key(&w.id(eve)));
}

#[test]
fn an_admin_cannot_act_as_another_member() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut b_log = w.delegate(b, b_id, key(8));
  let post = w.post(&mut b_log, g);
  w.checkpoint(&b_log);
  // A delegation of a log of B's, signed by the admin: no log.
  let mut fake = w.delegate(a, b_id, key(9));
  let spoof = w.post(&mut fake, g);
  let hide = w.act(&mut fake, g, kind::WITHDRAW, post);
  w.checkpoint(&fake);
  // A withdrawal of B's post from the admin's own log: not the author's.
  let mut a_log = w.delegate(a, w.founder, key(10));
  let own = w.act(&mut a_log, g, kind::WITHDRAW, post);
  w.checkpoint(&a_log);
  // A roster head listing B under the admin's bundle: not valid.
  let body = Authority {
    admins: vec![
      Admin {
        member: w.founder,
        bundle: a.public().clone(),
      },
      Admin {
        member: b_id,
        bundle: key(3).public().clone(),
      },
    ],
    ..w.authority_body(a, &[g], &[])
  };
  let listed = w.push(Signed::sign(a, &body));
  // A revocation of B's log and a departure of B, signed by the admin:
  // not B's.
  let revoked = w.revoke(a, &b_log, None);
  let left = w.depart(a, b_id, g, vec![]);
  let v = w.view();
  assert!(!v.roster.logs.contains_key(&(b_id, fake.id)));
  assert_eq!(v.waiting[&spoof], Waiting::Delegation);
  assert_eq!(v.waiting[&hide], Waiting::Delegation);
  assert_eq!(act(&v, &own), ActMark::NotAuthor);
  assert_eq!(v.marks[&post].content, Content::Shown);
  assert!(v.roster.rejected[&listed].contains("that member's key"));
  assert!(v.roster.rejected.contains_key(&revoked) && v.roster.rejected.contains_key(&left));
  assert!(!v.marks[&post].disowned);
  assert_eq!(v.roster.members[&b_id].status, Status::Member);
  assert!(!v.roster.knows(&listed));
  assert_eq!(v.roster.members[&b_id].key.key_id(), b.key_id());
}

// ---- disowned entries speak and do not act -----------------------------

#[test]
fn past_a_revocation_a_post_stands_disowned_and_an_act_counts_for_nothing() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  // Two admins, so that each may erase the other's.
  let h1 = w.authority(a, &[g], &[a, b]);
  let b_id = w.admit(a, h1, b, 1, true);
  let mut a_log = w.delegate(a, w.founder, key(8));
  let a_post = w.post(&mut a_log, h1);
  w.checkpoint(&a_log);
  let mut log = w.delegate(b, b_id, key(9));
  let p0 = w.post(&mut log, h1);
  let p1 = w.post(&mut log, h1);
  let pin = log.tip();
  // The device is stolen: it posts, hides its member's post and erases
  // the other admin's.
  let late = w.post(&mut log, h1);
  let hide = w.act(&mut log, h1, kind::WITHDRAW, p0);
  let wipe = w.act(&mut log, h1, kind::ERASE, a_post);
  w.checkpoint(&log);
  let before = w.view();
  assert!(withdrawn(&before, &p0) && erased(&before, &a_post));
  assert_eq!(act(&before, &wipe), ActMark::Counts);
  w.revoke(b, &log, Some(pin));
  let v = w.view();
  assert!(stands(&v, &late) && v.marks[&late].disowned);
  assert!(!v.marks[&p0].disowned && !v.marks[&p1].disowned);
  assert_eq!(act(&v, &hide), ActMark::Disowned);
  assert_eq!(act(&v, &wipe), ActMark::Disowned);
  assert_eq!(v.marks[&p0].content, Content::Shown);
  assert_eq!(v.marks[&a_post].content, Content::Shown);
  // What the member would state of their own logs stops at the pin; what
  // an admin would pin does not.
  assert_eq!(v.own_pins(&b_id), vec![(log.id, pin)]);
  assert_eq!(v.pins(&b_id), vec![log.pin()]);
  // A revocation with no pin owns nothing of the log.
  w.revoke(b, &log, None);
  let v = w.view();
  assert!(stands(&v, &p0) && v.marks[&p0].disowned && v.marks[&p1].disowned);
}

#[test]
fn past_a_departure_a_post_stands_disowned_and_an_act_counts_for_nothing() {
  let mut t = trio(2);
  let g = t.w.genesis;
  let pin = t.log.pin();
  let late = t.w.post(&mut t.log, g);
  let hide = t.w.act(&mut t.log, g, kind::WITHDRAW, t.entries[0]);
  t.w.checkpoint(&t.log);
  // A second device the departure does not name.
  let mut other = t.w.delegate(t.b, t.b_id, key(9));
  let o0 = t.w.post(&mut other, g);
  t.w.checkpoint(&other);
  assert!(withdrawn(&t.w.view(), &t.entries[0]));
  t.w.depart(t.b, t.b_id, g, vec![pin]);
  let v = t.w.view();
  let m = &v.roster.members[&t.b_id];
  assert_eq!(m.status, Status::Departed);
  assert!(!m.active);
  assert!(stands(&v, &late) && v.marks[&late].disowned);
  assert!(stands(&v, &o0) && v.marks[&o0].disowned);
  assert!(!v.marks[&t.entries[1]].disowned);
  assert_eq!(act(&v, &hide), ActMark::Disowned);
  assert_eq!(v.marks[&t.entries[0]].content, Content::Shown);
  // An admin seals it with a removal: what is past its pins goes.
  t.w.remove(t.a, g, t.b_id, vec![pin]);
  let v = t.w.view();
  assert_eq!(v.roster.members[&t.b_id].status, Status::Removed);
  assert!(!stands(&v, &late) && !stands(&v, &o0));
  assert!(stands(&v, &t.entries[1]));
}

// ---- erasing alone ----------------------------------------------------

#[test]
fn alone_the_founder_erases_their_own_up_to_the_first_admission_s_pins() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let f = w.founder;
  let mut log = w.delegate(a, f, key(8));
  let p0 = w.post(&mut log, g);
  let p1 = w.post(&mut log, g);
  let p2 = w.post(&mut log, g);
  let e0 = w.act(&mut log, g, kind::ERASE, p0);
  w.checkpoint(&log);
  // A second device of the founder's, offline.
  let mut offline = w.delegate(a, f, key(9));
  let q0 = w.post(&mut offline, g);
  w.checkpoint(&offline);
  let v = w.view();
  assert_eq!(act(&v, &e0), ActMark::Counts);
  assert!(erased(&v, &p0));
  assert_eq!(v.roster.solo, None);

  // B is admitted: the admission pins what the admitting device had.
  let solo = vec![log.pin(), offline.pin()];
  w.admit_with(a, g, b, 1, false, |adm| adm.solo_pins = solo.clone());
  // After it: the same device, and the offline one that has not seen the
  // admission, each erase one of the founder's own.
  let e1 = w.act(&mut log, g, kind::ERASE, p1);
  w.checkpoint(&log);
  let e2 = w.act(&mut offline, g, kind::ERASE, p2);
  w.checkpoint(&offline);
  let v = w.view();
  assert_eq!(act(&v, &e0), ActMark::Counts, "before the pins");
  assert!(erased(&v, &p0));
  assert_eq!(act(&v, &e1), ActMark::NoPower);
  assert_eq!(act(&v, &e2), ActMark::NoPower);
  assert!(!erased(&v, &p1) && !erased(&v, &p2) && stands(&v, &q0));

  // B leaves: the space is one member again, and the rule of two holds.
  w.remove(a, g, w.id(b), vec![]);
  let e3 = w.act(&mut log, g, kind::ERASE, p1);
  w.checkpoint(&log);
  let v = w.view();
  assert_eq!(act(&v, &e3), ActMark::NoPower);
  assert!(!erased(&v, &p1));
}

#[test]
fn a_log_the_first_admission_does_not_pin_erases_nothing_alone() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let mut log = w.delegate(a, w.founder, key(8));
  let p0 = w.post(&mut log, g);
  let mut offline = w.delegate(a, w.founder, key(9));
  let e = w.act(&mut offline, g, kind::ERASE, p0);
  w.checkpoint(&log);
  w.checkpoint(&offline);
  assert!(erased(&w.view(), &p0));
  let pin = log.pin();
  w.admit_with(a, g, b, 1, false, |adm| adm.solo_pins = vec![pin]);
  let v = w.view();
  assert_eq!(act(&v, &e), ActMark::NoPower);
  assert!(!erased(&v, &p0));
}

// ---- whose word counts --------------------------------------------------

#[test]
fn the_author_hides_and_another_member_accepts_the_erasure() {
  let (a, b, c) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  let (b_id, c_id) = (w.admit(a, g, b, 1, false), w.admit(a, g, c, 1, true));
  let mut a_log = w.delegate(a, w.founder, key(8));
  let mut b_log = w.delegate(b, b_id, key(9));
  let mut c_log = w.delegate(c, c_id, key(10));
  let a_post = w.post(&mut a_log, g);
  let b_post = w.post(&mut b_log, g);
  let b_post2 = w.post(&mut b_log, g);

  // The only admin's own record: not erased by themself with others in
  // the space, nor by another member unasked.
  w.admit_with(a, g, key(3), 1, false, |_| {});
  let own = w.act(&mut a_log, g, kind::ERASE, a_post);
  let unasked = w.act(&mut b_log, g, kind::ERASE, a_post);
  for l in [&a_log, &b_log, &c_log] {
    if l.has_tip() {
      w.checkpoint(l);
    }
  }
  let v = w.view();
  assert_eq!(act(&v, &own), ActMark::NoPower);
  assert_eq!(act(&v, &unasked), ActMark::NoPower);
  assert_eq!(v.marks[&a_post].content, Content::Shown);
  // The author withdraws: hidden at once; then another member's erasure
  // (the same one, as it happens) counts.
  let hide = w.act(&mut a_log, g, kind::WITHDRAW, a_post);
  w.checkpoint(&a_log);
  let v = w.view();
  assert_eq!(act(&v, &hide), ActMark::Counts);
  assert_eq!(act(&v, &unasked), ActMark::Counts);
  assert!(erased(&v, &a_post));
  assert_eq!(v.visible().count(), 2);

  // Another member's record: the admin erases it under their own name; a
  // member who may make the space's other acts may not.
  let by_c = w.act(&mut c_log, g, kind::ERASE, b_post);
  let named = w.act(&mut c_log, g, kind::DESIGNATE, b_post2);
  w.checkpoint(&c_log);
  let v = w.view();
  assert_eq!(act(&v, &by_c), ActMark::NoPower);
  assert_eq!(act(&v, &named), ActMark::Counts);
  let by_a = w.act(&mut a_log, g, kind::ERASE, b_post);
  w.checkpoint(&a_log);
  let v = w.view();
  assert_eq!(act(&v, &by_a), ActMark::Counts);
  assert_eq!(
    v.marks[&b_post].content,
    Content::Erased {
      by: [by_a].into_iter().collect()
    }
  );
  // A member without the power designates nothing.
  let no = w.act(&mut b_log, g, kind::DESIGNATE, b_post2);
  w.checkpoint(&b_log);
  assert_eq!(act(&w.view(), &no), ActMark::NoPower);
}

#[test]
fn a_restore_undoes_a_withdrawal_and_an_erasure_wins_over_it() {
  let mut t = trio(2);
  let g = t.w.genesis;
  let hide = t.w.act(&mut t.log, g, kind::WITHDRAW, t.entries[0]);
  let hide1 = t.w.act(&mut t.log, g, kind::WITHDRAW, t.entries[1]);
  // The author does not restore their own withdrawal.
  let own = t.w.act(&mut t.log, g, kind::RESTORE, hide);
  t.w.checkpoint(&t.log);
  let v = t.w.view();
  assert!(withdrawn(&v, &t.entries[0]) && withdrawn(&v, &t.entries[1]));
  assert_eq!(act(&v, &own), ActMark::NoPower);
  let mut a_log = t.w.delegate(t.a, t.w.founder, key(9));
  let back = t.w.act(&mut a_log, g, kind::RESTORE, hide);
  let back1 = t.w.act(&mut a_log, g, kind::RESTORE, hide1);
  t.w.checkpoint(&a_log);
  let v = t.w.view();
  assert_eq!(act(&v, &back), ActMark::Counts);
  assert_eq!(v.marks[&t.entries[0]].content, Content::Shown);
  // A restore names a withdrawal, not a contribution.
  let wrong = t.w.act(&mut a_log, g, kind::RESTORE, t.entries[1]);
  // An erasure from another device that does not know of the restore.
  let mut a_other = t.w.delegate(t.a, t.w.founder, key(10));
  let wipe = t.w.act(&mut a_other, g, kind::ERASE, t.entries[1]);
  t.w.checkpoint(&a_log);
  t.w.checkpoint(&a_other);
  let v = t.w.view();
  assert_eq!(act(&v, &wrong), ActMark::NoTarget);
  assert_eq!(act(&v, &back1), ActMark::Counts);
  assert_eq!(act(&v, &wipe), ActMark::Counts);
  assert!(erased(&v, &t.entries[1]));
}

#[test]
fn an_act_names_its_target_in_its_header_and_needs_no_payload() {
  let mut t = trio(1);
  let g = t.w.genesis;
  // No payload is ever given to the view: a node with headers alone
  // shows what is hidden.
  let hide = t.w.act(&mut t.log, g, kind::WITHDRAW, t.entries[0]);
  let ahead = t.w.act(&mut t.log, g, kind::WITHDRAW, RecordHash([7; 32]));
  let unknown = t.w.entry(&mut t.log, g, 70);
  let none = t.w.entry(&mut t.log, g, 300);
  let future = t.w.entry_with(&mut t.log, g, kind::POST, |h| h.epoch = 1);
  t.w.checkpoint(&t.log);
  let v = t.w.view();
  assert_eq!(act(&v, &hide), ActMark::Counts);
  assert!(withdrawn(&v, &t.entries[0]));
  assert_eq!(act(&v, &ahead), ActMark::NoTarget);
  assert_eq!(act(&v, &unknown), ActMark::Unknown);
  assert!(v.marks[&unknown].newer && v.marks[&none].newer && v.marks[&future].newer);
  assert_eq!(v.marks[&none].act, None);
  assert!(stands(&v, &none) && stands(&v, &future));

  // A withdrawal that names nothing, and a contribution that names
  // something, are refused with what builds on them.
  let mut second = t.w.delegate(t.b, t.b_id, key(9));
  let bare = t.w.entry(&mut second, g, kind::WITHDRAW);
  let on_it = t.w.post(&mut second, g);
  t.w.checkpoint(&second);
  let mut third = t.w.delegate(t.b, t.b_id, key(10));
  let target = t.entries[0];
  let aimed = t
    .w
    .entry_with(&mut third, g, kind::POST, |h| h.target = Some(target));
  let loaded = t
    .w
    .entry_with(&mut third, g, kind::ERASE, |h| h.target = Some(target));
  t.w.checkpoint(&third);
  // A version this build does not know waits, with what follows it.
  let mut fourth = t.w.delegate(t.b, t.b_id, key(11));
  let newer = t
    .w
    .entry_with(&mut fourth, g, kind::POST, |h| h.version = 2);
  let after = t.w.post(&mut fourth, g);
  t.w.checkpoint(&fourth);
  let v = t.w.view();
  let shape = Refused::Malformed(stitch_space::HeaderError::Target);
  assert_eq!(v.refused[&bare], shape);
  assert_eq!(v.refused[&on_it], Refused::BuildsOnRefused);
  assert_eq!(v.refused[&aimed], shape);
  assert_eq!(v.refused[&loaded], shape, "an erasure carries no payload");
  assert_eq!(v.waiting[&newer], Waiting::Version);
  assert_eq!(v.waiting[&after], Waiting::Gap);
}

#[test]
fn a_demotion_pins_the_space_s_acts_of_whoever_stays() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let h1 = w.authority(a, &[g], &[a, b]);
  let mut log = w.delegate(b, b_id, key(8));
  let post = w.post(&mut log, h1);
  let early = w.act(&mut log, h1, kind::DESIGNATE, post);
  let pin = log.pin();
  // B is no longer an admin, and goes on naming the old head.
  let late = w.act(&mut log, h1, kind::DESIGNATE, post);
  w.checkpoint(&log);
  let v = w.view();
  assert_eq!(act(&v, &early), ActMark::Counts);
  assert_eq!(act(&v, &late), ActMark::Counts);
  let h2 = w.authority_with(a, &[h1], &[a], |e| e.demoted_pins = vec![(b_id, vec![pin])]);
  let under_new = w.act(&mut log, h2, kind::DESIGNATE, post);
  w.checkpoint(&log);
  let v = w.view();
  assert_eq!(act(&v, &early), ActMark::Counts);
  assert_eq!(act(&v, &late), ActMark::NoPower);
  assert_eq!(act(&v, &under_new), ActMark::NoPower);
  assert!(
    stands(&v, &late),
    "the entry stands; its word does not count"
  );

  // The same for `can_act` lowered by an admission, which no roster head
  // records: only the pins bound it.
  let c = key(2);
  let c_id = w.admit(a, h2, c, 1, true);
  let mut c_log = w.delegate(c, c_id, key(9));
  let c_early = w.act(&mut c_log, h2, kind::DESIGNATE, post);
  let c_pin = c_log.pin();
  let c_late = w.act(&mut c_log, h2, kind::DESIGNATE, post);
  w.checkpoint(&c_log);
  assert_eq!(act(&w.view(), &c_late), ActMark::Counts);
  w.admit_with(a, h2, c, 2, false, |adm| adm.demoted_pins = vec![c_pin]);
  let v = w.view();
  assert_eq!(act(&v, &c_early), ActMark::Counts);
  assert_eq!(act(&v, &c_late), ActMark::NoPower);
  assert!(!v.roster.members[&c_id].can_act);
  // Given back under the same head, it cannot be told from the grant
  // before: the power returns under a later head.
  w.admit(a, h2, c, 3, true);
  assert_eq!(act(&w.view(), &c_late), ActMark::NoPower);
  let h3 = w.authority(a, &[h2], &[a]);
  w.admit(a, h3, c, 4, true);
  let again = w.act(&mut c_log, h3, kind::DESIGNATE, post);
  w.checkpoint(&c_log);
  let v = w.view();
  assert_eq!(act(&v, &again), ActMark::Counts);
  assert_eq!(act(&v, &c_late), ActMark::NoPower);
}

// ---- removals made apart ----------------------------------------------------

#[test]
fn removals_made_apart_keep_what_all_cover_until_the_pins_are_stated_anew() {
  let (a, d) = (key(0), key(3));
  let mut t = trio(4);
  let g = t.w.genesis;
  let h1 = t.w.authority(a, &[g], &[a, d]);
  let mut other = t.w.delegate(t.b, t.b_id, key(9));
  let o0 = t.w.post(&mut other, g);
  t.w.checkpoint(&other);
  // One admin saw entry 3 of the first log and the second log; the other
  // saw entry 1 only.
  t.w
    .remove(a, h1, t.b_id, vec![(t.log.id, t.entries[3]), other.pin()]);
  t.w.remove(d, h1, t.b_id, vec![(t.log.id, t.entries[1])]);
  let v = t.w.view();
  assert_eq!(v.roster.members[&t.b_id].cuts.len(), 2);
  assert!(stands(&v, &t.entries[1]) && !stands(&v, &t.entries[2]) && !stands(&v, &o0));
  // A later roster entry restates them.
  let pins = vec![(t.log.id, t.entries[2]), other.pin()];
  t.w.authority_with(a, &[h1], &[a, d], |e| {
    e.pin_resolutions = vec![(t.b_id, pins.clone())]
  });
  let v = t.w.view();
  assert_eq!(v.roster.members[&t.b_id].cuts, vec![pins]);
  assert!(stands(&v, &t.entries[2]) && !stands(&v, &t.entries[3]) && stands(&v, &o0));
}

#[test]
fn three_admins_two_remove_each_other_and_the_third_merges() {
  let (a, b, c) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  let (b_id, c_id) = (w.admit(a, g, b, 1, true), w.admit(a, g, c, 1, true));
  let s = w.authority(a, &[g], &[a, b, c]);
  let mut a_log = w.delegate(a, w.founder, key(8));
  let mut b_log = w.delegate(b, b_id, key(9));
  let a0 = w.post(&mut a_log, s);
  let a1 = w.post(&mut a_log, s);
  let b0 = w.post(&mut b_log, s);
  let b1 = w.post(&mut b_log, s);
  w.checkpoint(&a_log);
  w.checkpoint(&b_log);
  let f = w.founder;
  let h_a = w.authority(a, &[s], &[a, c]);
  w.remove(a, h_a, b_id, vec![(b_log.id, b0)]);
  let h_b = w.authority(b, &[s], &[b, c]);
  w.remove(b, h_b, f, vec![(a_log.id, a0)]);
  let v = w.view();
  assert!(v.roster.forked() && !v.roster.frozen());
  assert_eq!(v.roster.admins.keys().collect::<Vec<_>>(), [&c_id]);
  assert_eq!(v.roster.members[&f].status, Status::Removed);
  assert_eq!(v.roster.members[&b_id].status, Status::Removed);
  assert!(stands(&v, &a0) && !stands(&v, &a1) && stands(&v, &b0) && !stands(&v, &b1));
  // Neither of the two merges; the third does, keeps A (re-issued out of
  // B's removal's reach) and finalizes B's pins.
  let by_a = w.authority(a, &[h_a, h_b], &[a, c]);
  assert!(!w.view().roster.knows(&by_a));
  let batch = w.batch(&[(a, 1, true, None)]);
  let h_m = w.authority_with(c, &[h_a, h_b], &[a, c], |e| {
    e.reissued = Some(batch);
    e.pin_resolutions = vec![(b_id, vec![(b_log.id, b1)])];
  });
  let v = w.view();
  assert_eq!(v.roster.heads, [h_m].into_iter().collect());
  assert_eq!(v.roster.members[&f].status, Status::Member);
  assert!(v.roster.members[&f].active);
  assert_eq!(v.roster.members[&b_id].status, Status::Removed);
  assert!(stands(&v, &a1) && stands(&v, &b1));
  assert_eq!(v.roster.admins.keys().copied().collect::<Vec<_>>(), {
    let mut x = vec![f, c_id];
    x.sort();
    x
  });
}

#[test]
fn two_admins_who_remove_each_other_freeze_the_roster_until_both_sign() {
  let (a, b, c) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, true);
  w.admit(a, g, c, 1, false);
  let s = w.authority(a, &[g], &[a, b]);
  let mut a_log = w.delegate(a, w.founder, key(8));
  let a0 = w.post(&mut a_log, s);
  w.checkpoint(&a_log);
  let f = w.founder;
  let h_a = w.authority(a, &[s], &[a]);
  w.remove(a, h_a, b_id, vec![]);
  let h_b = w.authority(b, &[s], &[b]);
  w.remove(b, h_b, f, vec![a_log.pin()]);
  let v = w.view();
  assert!(v.roster.frozen() && v.roster.admins.is_empty());
  // What stood up to the pins is still read.
  assert!(stands(&v, &a0));
  // Neither advances it alone.
  let alone = w.authority(a, &[h_a, h_b], &[a, b]);
  let v = w.view();
  assert!(!v.roster.knows(&alone) && v.roster.frozen());
  // Both sign a recovery.
  let mut body = w.authority_body(a, &[h_a, h_b], &[a, b]);
  body.issued_at = 1;
  body.endorser = Some(b.key_id());
  let batch = w.batch(&[(a, 1, true, None), (b, 2, true, None)]);
  body.reissued = Some(batch);
  let merge = w.push(Signed::sign_endorsed(a, b, &body));
  let v = w.view();
  assert!(
    v.roster.knows(&merge),
    "{:?}",
    v.roster.rejected.get(&merge)
  );
  assert!(!v.roster.frozen() && !v.roster.forked());
  assert_eq!(v.roster.admins.len(), 2);
  assert_eq!(v.roster.members[&f].status, Status::Member);
  assert_eq!(v.roster.members[&b_id].status, Status::Member);
}

// ---- the chain, and bounds ------------------------------------------------------

#[test]
fn a_header_is_a_record_only_in_its_chain_under_a_checkpoint() {
  let mut t = trio(2);
  let g = t.w.genesis;
  let h1 = t.w.authority(t.a, &[g], &[t.a]);
  // Not covered: not a record.
  let loose = t.w.post(&mut t.log, h1);
  assert_eq!(t.w.view().waiting[&loose], Waiting::Uncovered);
  // A checkpoint by another device covers nothing.
  t.w.checkpoint_by(&t.log, key(12));
  assert_eq!(t.w.view().waiting[&loose], Waiting::Uncovered);
  t.w.checkpoint(&t.log);
  assert!(stands(&t.w.view(), &loose));
  // The roster only moves forward in a log.
  let back = t.w.post(&mut t.log, g);
  let on_it = t.w.post(&mut t.log, h1);
  t.w.checkpoint(&t.log);
  let v = t.w.view();
  assert_eq!(v.refused[&back], Refused::RosterBackwards);
  assert_eq!(v.refused[&on_it], Refused::BuildsOnRefused);
  // `seq` exact; another space; a missing entry.
  let mut other = t.w.delegate(t.b, t.b_id, key(9));
  let o0 = t.w.post(&mut other, g);
  let skip = t.w.entry_with(&mut other, g, kind::POST, |h| h.seq = 5);
  t.w.checkpoint(&other);
  let mut third = t.w.delegate(t.b, t.b_id, key(10));
  let at = t.w.items.len();
  let t0 = t.w.post(&mut third, g);
  let t1 = t.w.post(&mut third, g);
  t.w.checkpoint(&third);
  let v = t.w.view_without(at..at + 1);
  assert!(stands(&v, &o0));
  assert_eq!(v.refused[&skip], Refused::Link);
  assert_eq!(v.waiting[&t1], Waiting::Gap);
  let v = t.w.view();
  assert!(stands(&v, &t0) && stands(&v, &t1));
  // The same log ID under another member is another log.
  let c_id = t.w.id(key(2));
  let mut theirs = t.w.log_as(&third, c_id);
  let x = t.w.post(&mut theirs, g);
  t.w.checkpoint(&theirs);
  assert_eq!(t.w.view().waiting[&x], Waiting::Delegation);
}

#[test]
fn bounds_come_first_and_fail_closed() {
  let t = trio(1);
  let statements: Vec<Signed> = t
    .w
    .items
    .iter()
    .filter_map(|i| match i {
      Item::S(s) => Some(s.clone()),
      _ => None,
    })
    .collect();
  let roster = evaluate(&t.w.space, &statements).unwrap();
  assert_eq!(roster.members.len(), 3);
  let tight = Limits {
    statements: statements.len() - 1,
    ..Limits::LOCAL
  };
  let mut cache = stitch_space::Cache::default();
  assert_eq!(
    evaluate_with(&t.w.space, &statements, &mut cache, &tight),
    Err(Overflow::Statements(statements.len() - 1))
  );
  // Only the pinned genesis roots the space.
  let other = World::new(key(5));
  let roster = evaluate(&other.space, &statements).unwrap();
  assert!(roster.members.is_empty() && roster.heads.is_empty());
  assert!(statements.iter().all(|s| s.kind() != Some(Kind::Route)));
}

// ---- a member's own devices and keys ----------------------------------

#[test]
fn a_log_of_two_devices_is_both_s_and_forks_where_they_part() {
  let mut t = trio(2);
  let g = t.w.genesis;
  let second = key(9);
  t.w.redelegate(t.b, &t.log, second);
  // The second device goes on from the first entry; the first from the tip.
  let mut other = t.w.fork_at(&t.log, t.entries[0]);
  other.device = second;
  let o1 = t.w.post(&mut other, g);
  t.w.checkpoint(&other);
  let mine = t.w.post(&mut t.log, g);
  t.w.checkpoint(&t.log);
  let v = t.w.view();
  assert_eq!(v.roster.logs[&(t.b_id, t.log.id)].devices.len(), 2);
  assert!(stands(&v, &o1) && stands(&v, &mine) && stands(&v, &t.entries[1]));
  assert!(v.marks[&o1].forked && v.marks[&t.entries[1]].forked && v.marks[&mine].forked);
  assert!(!v.marks[&t.entries[0]].forked);
  // What a writer pins of a forked log: the last entry before the fork.
  assert_eq!(v.pins(&t.b_id), vec![(t.log.id, t.entries[0])]);
}

// ---- the writer -----------------------------------------------------------

#[test]
fn the_writer_makes_only_what_every_node_takes() {
  use stitch_space::{HeaderError, LogId, LogWriter, PayloadRef};
  let t = trio(3);
  let g = t.w.genesis;
  let v = t.w.view();
  // Pins are the tips the view has.
  assert_eq!(v.pins(&t.b_id), vec![(t.log.id, t.entries[2])]);
  assert!(v.pins(&t.w.founder).is_empty());
  let mut log = LogWriter::new(t.w.space, t.b_id, LogId([1; 16]));
  assert!(log.checkpoint(key(8)).is_none());
  let some = PayloadRef {
    hash: [1; 32],
    len: 4,
  };
  // A contribution names nothing; a withdrawal names something; the log
  // is unchanged by what is refused.
  let mut aimed = log.draft(g, kind::POST, some);
  aimed.target = Some(t.entries[0]);
  assert_eq!(log.commit(aimed), Err(HeaderError::Target));
  let bare = log.draft(g, kind::WITHDRAW, PayloadRef::EMPTY);
  assert_eq!(log.commit(bare), Err(HeaderError::Target));
  assert_eq!(log.tip(), None);
  let first = log.contribution(g, kind::POST, some).unwrap();
  assert_eq!((first.header.seq, first.header.prev), (0, None));
  assert_eq!(first.hash, stitch_space::record_hash(&first.bytes));
  // A header that is not the next one is not written.
  let mut skipped = log.draft(g, kind::POST, some);
  skipped.seq = 7;
  assert_eq!(log.commit(skipped), Err(HeaderError::PrevAndSeq));
  let hide = log.withdraw(g, first.hash).unwrap();
  assert_eq!(hide.header.target, Some(first.hash));
  assert_eq!(hide.header.payload, PayloadRef::EMPTY);
  assert_eq!((hide.header.seq, hide.header.prev), (1, Some(first.hash)));
  let c = log.checkpoint(key(8)).unwrap();
  assert_eq!((c.head, c.seq, c.roster), (hide.hash, 1, g));
  // A writer resumed from its tip goes on from it.
  let mut again = LogWriter::resume(hide.hash, &hide.header);
  assert_eq!(again, log);
  let next = again.erase(g, first.hash).unwrap();
  assert_eq!(next.header.seq, 2);
}

// ---- what a later build adds ------------------------------------------

#[test]
fn a_statement_of_a_kind_not_known_is_carried_and_changes_nothing() {
  let mut t = trio(2);
  let g = t.w.genesis;
  t.w.remove(t.a, g, t.b_id, vec![(t.log.id, t.entries[0])]);
  let before = t.w.view();
  assert!(before.roster.newer.is_empty());
  let at = t.w.items.len();
  let odd = t.w.unknown(900, t.b);
  let odder = t.w.unknown(u16::MAX, key(7));
  let later = t.w.newer_version(t.b);
  let mut after = t.w.view();
  // Carried when someone of the space signed it; refused when nobody
  // did (anyone can make those up).
  assert_eq!(after.roster.newer, [odd, later].into_iter().collect());
  assert!(!after.roster.rejected.contains_key(&odd));
  assert!(after.roster.rejected.remove(&odder).is_some());
  assert!(after.roster.counts(&odd, &t.b.key_id()));
  after.roster = after.roster.without_unread();
  assert!(after == before, "no effect on the roster or the view");
  // It is kept and passed on byte for byte, and named as a build that
  // knows the kind would name it.
  for item in &t.w.items[at..] {
    let Item::S(s) = item else { unreachable!() };
    let bytes = s.to_bytes();
    let back = Signed::from_bytes(&bytes).unwrap();
    assert_eq!(&back, s);
    assert_eq!(back.to_bytes(), bytes);
    assert_eq!(back.hash(), s.hash());
  }
  let Item::S(s) = &t.w.items[at] else {
    unreachable!()
  };
  assert_eq!((s.kind, s.kind()), (900, None));
  // It counts against the bounds like any other.
  let statements: Vec<Signed> = t
    .w
    .items
    .iter()
    .filter_map(|i| match i {
      Item::S(s) => Some(s.clone()),
      _ => None,
    })
    .collect();
  let tight = Limits {
    statements: statements.len() - 1,
    ..Limits::LOCAL
  };
  let mut cache = stitch_space::Cache::default();
  assert!(evaluate_with(&t.w.space, &statements, &mut cache, &tight).is_err());
  // A known kind is not passed off under another number: the number is
  // in the hash, and the signature is under the kind's own domain.
  let Item::S(removal) = t.w.items[at - 1].clone() else {
    unreachable!()
  };
  let mut renumbered = removal.clone();
  renumbered.kind = Kind::Departure.code();
  assert_ne!(renumbered.hash(), removal.hash());
  t.w.push(renumbered);
  let mut v = t.w.view();
  v.roster = v.roster.without_unread();
  v.roster.rejected.clear();
  let mut plain = before.clone();
  plain.roster.rejected.clear();
  assert!(v == plain);
}

// ---- people and machines (docs/spaces.md §6a) --------------------------

#[test]
fn the_roster_says_person_or_machine_and_a_machine_has_no_power() {
  use stitch_space::statement::Admin;
  use stitch_space::{MemberKind, Signer};
  let (a, b, box_key) = (key(0), key(1), key(12));
  let mut w = World::new(a);
  let g = w.genesis;
  let f = w.founder;
  let admin = w.signer(a);
  let mut log = w.delegate(a, f, key(8));
  let p0 = w.post(&mut log, g);
  let p1 = w.post(&mut log, g);
  let p2 = w.post(&mut log, g);
  let e0 = w.act(&mut log, g, kind::ERASE, p0);
  w.checkpoint(&log);

  // A machine is admitted: storage and compute. The admission says it may
  // act, which a machine cannot.
  let roles = MemberKind::Node {
    storage: true,
    compute: true,
  };
  let mut adm = admin.node_admission(g, box_key.public(), "the gpu box", 1, roles);
  adm.can_act = true;
  let node = adm.member;
  assert_ne!(
    node,
    w.id(box_key),
    "not the member that key makes as a person"
  );
  w.push(admin.sign(&adm));
  let v = w.view();
  let m = &v.roster.members[&node];
  assert_eq!(m.kind, roles);
  assert!(!m.can_act && m.kind.syncs_content() && !m.kind.is_person());
  assert_eq!(v.roster.members[&f].kind, MemberKind::Person);
  // It does not end the founder's time alone.
  assert_eq!(v.roster.solo, None);
  let e1 = w.act(&mut log, g, kind::ERASE, p1);
  let hide = w.act(&mut log, g, kind::WITHDRAW, p2);
  w.checkpoint(&log);
  assert_eq!(act(&w.view(), &e1), ActMark::Counts);

  // It writes under its own ID; it withdraws its own; it designates
  // nothing, erases nothing, and is not the other member who accepts an
  // erasure the only admin asked for, nor restores.
  let me = Signer::node(w.space, box_key, 0);
  assert_eq!(me.member, node);
  let mut n_log = w.delegate(box_key, node, key(9));
  let result = w.post(&mut n_log, g);
  let own = w.post(&mut n_log, g);
  let took_back = w.act(&mut n_log, g, kind::WITHDRAW, own);
  let accept = w.act(&mut n_log, g, kind::ERASE, p2);
  let back = w.act(&mut n_log, g, kind::RESTORE, hide);
  let names = w.act(&mut n_log, g, kind::DESIGNATE, result);
  w.checkpoint(&n_log);
  let v = w.view();
  assert!(stands(&v, &result) && v.visible().any(|(h, _)| *h == result));
  assert_eq!(act(&v, &took_back), ActMark::Counts);
  assert!(withdrawn(&v, &own));
  for h in [accept, back, names] {
    assert_eq!(act(&v, &h), ActMark::NoPower);
  }
  assert!(withdrawn(&v, &p2) && erased(&v, &p0) && erased(&v, &p1));
  let _ = e0;

  // A roster head that lists it as an admin is not one, under its own ID
  // or as the person its key would make.
  let mut body = w.authority_body(a, &[g], &[a]);
  body.admins.push(Admin {
    member: node,
    bundle: box_key.public().clone(),
  });
  let listed = w.push(Signed::sign(a, &body));
  let v = w.view();
  assert!(!v.roster.knows(&listed));
  assert!(v.roster.rejected[&listed].contains("that member's key"));
  // A machine's admission under the ID of a person, or a person's under a
  // machine's: not the member its bundle derives.
  let mut wrong = admin.node_admission(g, key(13).public(), "x", 1, roles);
  wrong.member = w.id(key(13));
  let wrong = w.push(admin.sign(&wrong));
  let mut as_person = admin.admission(g, box_key.public(), "x", 2, true);
  as_person.member = node;
  let as_person = w.push(admin.sign(&as_person));
  let v = w.view();
  assert!(v.roster.rejected.contains_key(&wrong) && v.roster.rejected.contains_key(&as_person));
  assert!(!v.roster.members[&node].can_act);

  // Roles: a machine that only computes is not synced content; a kind a
  // later build adds is, to this one, a machine with no role.
  let compute = MemberKind::Node {
    storage: false,
    compute: true,
  };
  let c = admin.node_admission(g, key(13).public(), "runner", 1, compute);
  let later = admin.node_admission(g, key(14).public(), "?", 1, MemberKind::Unknown(7));
  let (c_id, later_id) = (c.member, later.member);
  w.push(admin.sign(&c));
  w.push(admin.sign(&later));
  let v = w.view();
  assert_eq!(v.roster.members[&c_id].kind, compute);
  assert!(!v.roster.members[&c_id].kind.syncs_content());
  assert_eq!(v.roster.members[&later_id].kind, MemberKind::Unknown(7));
  assert!(!v.roster.members[&later_id].kind.syncs_content());
  assert_eq!(v.roster.solo, None, "still alone, among machines");
  assert_eq!(
    MemberKind::of(1, 0xff00 | MemberKind::STORAGE).wire(),
    (1, 1)
  );

  // The first PERSON ends it, with the pins their admission carries.
  let pin = log.pin();
  w.admit_with(a, g, b, 1, false, |adm| adm.solo_pins = vec![pin]);
  let late = w.act(&mut log, g, kind::ERASE, result);
  let own_late = w.act(&mut log, g, kind::RESTORE, hide);
  w.checkpoint(&log);
  let v = w.view();
  assert_eq!(v.roster.solo, Some(vec![vec![pin]]));
  assert_eq!(act(&v, &e1), ActMark::Counts);
  // (The founder, an admin, erases what the machine wrote.)
  assert_eq!(act(&v, &late), ActMark::Counts);
  assert_eq!(act(&v, &own_late), ActMark::NoPower);
}
