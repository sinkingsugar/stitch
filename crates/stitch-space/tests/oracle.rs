//! The engine against the view, on cases written by hand: each is a way
//! an incremental rule could go wrong that the generated histories must
//! also reach (`tests/order.rs` holds the engine against the view after
//! every batch of every delivery).

mod common;

use common::{Bag, Item, Kept, World, key};
use stitch_space::engine::Work;
use stitch_space::envelope::MAX_SEQ;
use stitch_space::{ActMark, Content, RecordHash, Refused, Waiting, kind};

/// Delivers `batches` one after the other, the engine held against the
/// view of what was delivered so far after each.
fn deliver(w: &World, batches: &[Vec<Item>]) -> stitch_space::View {
  let mut bag = Bag::default();
  let mut kept = Kept::new(&w.space);
  let mut v = bag.view(&w.space);
  for (i, batch) in batches.iter().enumerate() {
    bag.take(batch);
    v = bag.view(&w.space);
    kept.step(&v, batch, &format!("batch {i}"));
  }
  v
}

#[test]
fn a_child_held_before_what_it_names_is_judged_again_when_that_comes() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  let mut other = w.delegate(b, b_id, key(9));
  let trust = w.items.clone();
  // The other log's entry, and this log's first three.
  let at = w.items.len();
  let x = w.post(&mut other, g);
  w.checkpoint(&other);
  let theirs = w.items[at..].to_vec();
  let at = w.items.len();
  for _ in 0..3 {
    w.post(&mut log, g);
  }
  w.checkpoint(&log);
  let trunk = w.items[at..].to_vec();
  let tip = w.items[at + 2].clone();
  // Beside the log: an entry whose `prev` is the other log's entry, and
  // one whose seq is below its `prev`'s.
  let at = w.items.len();
  let mut side = log.clone();
  let across = w.entry_with(&mut side, g, kind::POST, |h| h.prev = Some(x));
  w.checkpoint(&side);
  let mut side = log.clone();
  let below = w.entry_with(&mut side, g, kind::POST, |h| h.seq = 1);
  w.checkpoint(&side);
  let children = w.items[at..].to_vec();
  // The children first; then what they name, each in a batch of its own.
  let rest: Vec<Item> = trunk.iter().filter(|i| **i != tip).cloned().collect();
  let v = deliver(&w, &[trust.clone(), rest.clone(), children.clone()]);
  assert_eq!(v.waiting[&across], Waiting::Gap);
  assert_eq!(v.waiting[&below], Waiting::Gap);
  let v = deliver(&w, &[trust, rest, children, vec![tip], theirs]);
  assert_eq!(v.refused[&across], Refused::Link);
  assert_eq!(v.refused[&below], Refused::Link);
}

#[test]
fn a_restore_in_a_later_batch_shows_again_what_its_withdrawal_hid() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  let mut a_log = w.delegate(a, w.founder, key(9));
  let post = w.post(&mut log, g);
  let hide = w.act(&mut log, g, kind::WITHDRAW, post);
  w.checkpoint(&log);
  let first = w.items.clone();
  let at = w.items.len();
  w.act(&mut a_log, g, kind::RESTORE, hide);
  w.checkpoint(&a_log);
  let restore = w.items[at..].to_vec();
  let at = w.items.len();
  w.act(&mut a_log, g, kind::ERASE, post);
  w.checkpoint(&a_log);
  let erase = w.items[at..].to_vec();
  // Two steps from the restore to the post, across batches.
  let v = deliver(&w, std::slice::from_ref(&first));
  assert!(matches!(v.marks[&post].content, Content::Withdrawn { .. }));
  let v = deliver(&w, &[first.clone(), restore.clone()]);
  assert_eq!(v.marks[&post].content, Content::Shown);
  let v = deliver(&w, &[first, restore, erase]);
  assert!(matches!(v.marks[&post].content, Content::Erased { .. }));
}

#[test]
fn an_act_waiting_for_a_pin_counts_once_the_pinned_entry_is_placed() {
  // The founder, alone, erases their own; the first admission pins the
  // founder's log at an entry that is held, and placed only later (an
  // entry before it is missing).
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let f = w.founder;
  let mut log = w.delegate(a, f, key(8));
  let trust = w.items.clone();
  let at = w.items.len();
  let post = w.post(&mut log, g);
  let erase = w.act(&mut log, g, kind::ERASE, post);
  w.checkpoint(&log);
  let early = w.items[at..].to_vec();
  let at = w.items.len();
  w.post(&mut log, g);
  let missing = vec![w.items[at].clone()];
  let at = w.items.len();
  w.post(&mut log, g);
  w.checkpoint(&log);
  let tip = w.items[at..].to_vec();
  let pin = log.pin();
  let at = w.items.len();
  w.admit_with(a, g, b, 1, false, |adm| adm.solo_pins = vec![pin]);
  let admission = w.items[at..].to_vec();
  let batches = [trust, early, tip, admission];
  let v = deliver(&w, &batches);
  assert_eq!(v.marks[&erase].act, Some(ActMark::Unplaced));
  assert_eq!(v.marks[&post].content, Content::Shown);
  let mut all = batches.to_vec();
  all.push(missing);
  let v = deliver(&w, &all);
  assert_eq!(v.marks[&erase].act, Some(ActMark::Counts));
  assert!(matches!(v.marks[&post].content, Content::Erased { .. }));
}

#[test]
fn a_removal_s_pin_brings_back_what_an_entry_past_it_had_hidden() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  let post = w.post(&mut log, g);
  let pin = log.pin();
  let hide = w.act(&mut log, g, kind::WITHDRAW, post);
  w.checkpoint(&log);
  let first = w.items.clone();
  let at = w.items.len();
  w.remove(a, g, b_id, vec![pin]);
  let removal = w.items[at..].to_vec();
  let v = deliver(&w, &[first, removal]);
  assert_eq!(v.refused[&hide], Refused::OutsidePins);
  assert_eq!(v.marks[&post].content, Content::Shown);
}

/// As `deliver`, giving the engine's work too.
fn deliver_counted(w: &World, batches: &[Vec<Item>]) -> (stitch_space::View, Work) {
  let mut bag = Bag::default();
  let mut kept = Kept::new(&w.space);
  let mut v = bag.view(&w.space);
  for (i, batch) in batches.iter().enumerate() {
    bag.take(batch);
    v = bag.view(&w.space);
    kept.step(&v, batch, &format!("batch {i}"));
  }
  (v, kept.engine.work())
}

/// Review C1: a seq is its header's word. One no chain reaches (far past
/// the tip, the greatest a signed number holds, past that) is judged as
/// one entry, never by counting up to it.
#[test]
fn a_seq_no_chain_reaches_costs_one_entry() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  w.post(&mut log, g);
  w.checkpoint(&log);
  let mut batches = vec![w.items.clone()];
  let mut far = Vec::new();
  for seq in [
    10_000_000,
    10_000_000_000,
    MAX_SEQ,
    MAX_SEQ + 1,
    i64::MAX as u64,
    i64::MAX as u64 + 1,
    u64::MAX,
  ] {
    let at = w.items.len();
    let mut side = log.clone();
    let h = w.entry_with(&mut side, g, kind::POST, |h| h.seq = seq);
    w.checkpoint(&side);
    // And one that builds on it, exactly.
    let next = (seq < MAX_SEQ).then(|| {
      let next = w.post(&mut side, g);
      w.checkpoint(&side);
      next
    });
    far.push((seq, h, next));
    batches.push(w.items[at..].to_vec());
  }
  let (v, work) = deliver_counted(&w, &batches);
  for (seq, h, next) in far {
    if seq <= MAX_SEQ {
      assert_eq!(v.refused[&h], Refused::Link, "{seq}");
      if let Some(next) = next {
        assert_eq!(v.refused[&next], Refused::BuildsOnRefused, "{seq}");
      }
    } else {
      assert!(matches!(v.refused[&h], Refused::Malformed(_)), "{seq}");
    }
  }
  assert!(work.pages < 64, "{work:?}");
  assert!(work.entries < 64, "{work:?}");
}

/// Review H1: a `prev` in the same log at a higher seq (a link that does
/// not hold). A checkpoint over the lower entry covers both, and the
/// lower one is judged, not left as it was.
#[test]
fn a_checkpoint_over_an_entry_whose_prev_is_above_it_judges_both() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let log = w.delegate(b, b_id, key(8));
  let trust = w.items.clone();
  let at = w.items.len();
  let ghost = RecordHash([7; 32]);
  let mut side = log.clone();
  let high = w.entry_with(&mut side, g, kind::POST, |h| {
    h.seq = 10;
    h.prev = Some(ghost);
  });
  let low = w.entry_with(&mut side, g, kind::POST, |h| h.seq = 5);
  let headers = w.items[at..].to_vec();
  let at = w.items.len();
  w.checkpoint(&side);
  let seal = w.items[at..].to_vec();
  let v = deliver(&w, &[trust, headers, seal]);
  assert_eq!(v.refused[&low], Refused::Link);
  assert_eq!(v.waiting[&high], Waiting::Gap);
}

/// Review L1: a record of a kind of no class (kept so the chain holds) is
/// no act, and is not told as one.
#[test]
fn a_record_of_no_class_is_not_told_as_an_act() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  let post = w.post(&mut log, g);
  let odd = w.entry(&mut log, g, 200);
  let hide = w.act(&mut log, g, kind::WITHDRAW, post);
  w.checkpoint(&log);
  let mut bag = Bag::default();
  let mut kept = Kept::new(&w.space);
  bag.take(&w.items);
  let v = bag.view(&w.space);
  let changes = kept.step(&v, &w.items, "all");
  assert!(v.records.contains_key(&odd) && v.marks[&odd].act.is_none());
  assert_eq!(changes.acts, vec![hide]);
  assert_eq!(changes.carried, vec![odd]);
}

/// Review H4c: a log a pin bounds (its device revoked, here) is judged
/// from the entry that came, like any other: one revocation does not make
/// every later tip cost the whole log.
#[test]
fn a_pinned_log_is_judged_from_what_came() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  for _ in 0..40 {
    w.post(&mut log, g);
  }
  w.checkpoint(&log);
  w.revoke(b, &log, Some(log.tip()));
  let mut bag = Bag::default();
  let mut kept = Kept::new(&w.space);
  bag.take(&w.items);
  kept.step(&bag.view(&w.space), &w.items, "the log");
  let before = kept.engine.work();
  for i in 0..20 {
    let at = w.items.len();
    let last = w.post(&mut log, g);
    w.checkpoint(&log);
    let batch = w.items[at..].to_vec();
    bag.take(&batch);
    let v = bag.view(&w.space);
    kept.step(&v, &batch, &format!("tip {i}"));
    assert!(v.marks[&last].disowned);
  }
  let work = kept.engine.work();
  assert_eq!(work.logs_whole, before.logs_whole, "judged whole: {work:?}");
  assert!(work.entries - before.entries <= 4 * 20, "{work:?}");
}

/// Review H4d: many acts naming one record. A new one is judged, and the
/// record's content; the others are not judged again for it.
#[test]
fn an_act_does_not_judge_again_every_act_of_its_target() {
  let (a, b) = (key(0), key(1));
  let mut w = World::new(a);
  let g = w.genesis;
  let b_id = w.admit(a, g, b, 1, false);
  let mut log = w.delegate(b, b_id, key(8));
  let mut a_log = w.delegate(a, w.founder, key(9));
  let post = w.post(&mut log, g);
  w.checkpoint(&log);
  let mut bag = Bag::default();
  let mut kept = Kept::new(&w.space);
  bag.take(&w.items);
  kept.step(&bag.view(&w.space), &w.items, "the post");
  let before = kept.engine.work();
  let n = 60;
  for i in 0..n {
    let at = w.items.len();
    let act = w.act(&mut a_log, g, kind::DESIGNATE, post);
    w.checkpoint(&a_log);
    let batch = w.items[at..].to_vec();
    bag.take(&batch);
    let v = bag.view(&w.space);
    kept.step(&v, &batch, &format!("designation {i}"));
    assert_eq!(v.marks[&act].act, Some(ActMark::Counts));
  }
  let work = kept.engine.work();
  assert!(
    work.acts - before.acts <= 4 * n,
    "each judged them all: {work:?}"
  );
  // A withdrawal is what decides the erasures of others: those are judged
  // again when it comes, and the record's content with them.
  let at = w.items.len();
  let hide = w.act(&mut log, g, kind::WITHDRAW, post);
  w.checkpoint(&log);
  let batch = w.items[at..].to_vec();
  bag.take(&batch);
  let v = bag.view(&w.space);
  kept.step(&v, &batch, "the withdrawal");
  assert_eq!(v.marks[&hide].act, Some(ActMark::Counts));
  assert!(matches!(v.marks[&post].content, Content::Withdrawn { .. }));
}

// ---- review, group 4: every order of the parts of a small history ----------

fn permutations(n: usize) -> Vec<Vec<usize>> {
  if n == 0 {
    return vec![vec![]];
  }
  let mut out = Vec::new();
  for p in permutations(n - 1) {
    for at in 0..n {
      let mut q = p.clone();
      q.insert(at, n - 1);
      out.push(q);
    }
  }
  out
}

/// Delivers `first`, then `parts` in every order, each a batch, the
/// engine held against the view after each. The view at the end, which
/// is the same in every order.
fn every_order(w: &World, first: &[Item], parts: &[Vec<Item>]) -> stitch_space::View {
  let mut end: Option<stitch_space::View> = None;
  for order in permutations(parts.len()) {
    let mut batches = vec![first.to_vec()];
    batches.extend(order.iter().map(|i| parts[*i].clone()));
    let v = deliver(w, &batches);
    match &end {
      Some(e) => assert!(*e == v, "the order {order:?} gives another view"),
      None => end = Some(v),
    }
  }
  end.expect("an order")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pin {
  Removal,
  Departure,
  Revocation,
  DemotedAdmin,
  DemotedMember,
  Solo,
}

/// A log with an act, then the entry a pin names, and beside that entry
/// a fork with another act; the statement that pins; an entry of another
/// log. In every order, so that the pinned entry comes late (the act
/// waits, then is within the pin, and the fork's outside it), and early.
/// `other`: the pin names the other log's entry, which keeps nothing.
fn a_pin_of(kind: Pin, other: bool) {
  let (a, b, c) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  // (Alone, for the first admission's pins: nobody is admitted before.)
  let solo = kind == Pin::Solo;
  let b_id = w.id(b);
  if !solo {
    w.admit(a, g, b, 1, kind == Pin::DemotedMember);
  }
  let head = if kind == Pin::DemotedAdmin {
    w.authority(a, &[g], &[a, b])
  } else {
    g
  };
  let (who, id) = if solo { (a, w.founder) } else { (b, b_id) };
  let mut log = w.delegate(who, id, key(8));
  let mut x_log = w.delegate(a, w.founder, key(9));
  let trust = w.items.clone();
  let act = match kind {
    Pin::Removal | Pin::Departure | Pin::Revocation => kind::WITHDRAW,
    Pin::DemotedAdmin | Pin::DemotedMember => kind::DESIGNATE,
    Pin::Solo => kind::ERASE,
  };
  let at = w.items.len();
  let p0 = w.post(&mut log, head);
  let a1 = w.act(&mut log, head, act, p0);
  w.checkpoint(&log);
  let low = w.items[at..].to_vec();
  let at = w.items.len();
  let mut main = log.clone();
  let e2 = w.post(&mut main, head);
  w.checkpoint(&main);
  let pinned = w.items[at..].to_vec();
  let at = w.items.len();
  let mut fork = log.clone();
  let f2 = w.act(&mut fork, head, act, p0);
  w.checkpoint(&fork);
  let forked = w.items[at..].to_vec();
  let at = w.items.len();
  let x = w.post(&mut x_log, g);
  w.checkpoint(&x_log);
  let xs = w.items[at..].to_vec();
  let at = w.items.len();
  let tip = if other { x } else { e2 };
  let pins = vec![(log.id, tip)];
  match kind {
    Pin::Removal => {
      w.remove(a, g, b_id, pins);
    }
    Pin::Departure => {
      w.depart(b, b_id, g, pins);
    }
    Pin::Revocation => {
      w.revoke(b, &log, Some(tip));
    }
    Pin::DemotedAdmin => {
      w.authority_with(a, &[head], &[a], |e| e.demoted_pins = vec![(b_id, pins)]);
    }
    Pin::DemotedMember => {
      w.admit_with(a, g, b, 2, false, |adm| adm.demoted_pins = pins);
    }
    Pin::Solo => {
      w.admit_with(a, g, c, 1, false, |adm| adm.solo_pins = pins);
    }
  }
  let stated = w.items[at..].to_vec();
  let what = format!("{kind:?}, other log: {other}");
  // The pin stated and its entry not held: what waits for it.
  let waits = deliver(&w, &[trust.clone(), low.clone(), stated.clone()]);
  if kind == Pin::Removal {
    assert_eq!(waits.waiting[&a1], Waiting::Pin, "{what}");
  } else {
    assert_eq!(waits.marks[&a1].act, Some(ActMark::Unplaced), "{what}");
  }
  let mut parts = vec![low, pinned, forked, stated];
  if other {
    parts.push(xs);
  }
  let v = every_order(&w, &trust, &parts);
  let out = match kind {
    Pin::Removal => None,
    Pin::Departure | Pin::Revocation => Some(ActMark::Disowned),
    _ => Some(ActMark::NoPower),
  };
  let outside = |h: &RecordHash| match out {
    None => assert_eq!(v.refused[h], Refused::OutsidePins, "{what}"),
    Some(mark) => assert_eq!(v.marks[h].act, Some(mark), "{what}"),
  };
  outside(&f2);
  if other {
    outside(&a1);
    assert_eq!(
      v.marks.get(&p0).map(|m| &m.content),
      out.map(|_| &Content::Shown)
    );
  } else {
    assert_eq!(v.marks[&a1].act, Some(ActMark::Counts), "{what}");
    assert!(v.records.contains_key(&e2));
  }
}

#[test]
fn a_removal_s_pin_in_every_order() {
  a_pin_of(Pin::Removal, false);
  a_pin_of(Pin::Removal, true);
}

#[test]
fn a_departure_s_pin_in_every_order() {
  a_pin_of(Pin::Departure, false);
  a_pin_of(Pin::Departure, true);
}

#[test]
fn a_revocation_s_pin_in_every_order() {
  a_pin_of(Pin::Revocation, false);
  a_pin_of(Pin::Revocation, true);
}

#[test]
fn a_demotion_s_pin_in_every_order() {
  a_pin_of(Pin::DemotedAdmin, false);
  a_pin_of(Pin::DemotedAdmin, true);
  a_pin_of(Pin::DemotedMember, false);
  a_pin_of(Pin::DemotedMember, true);
}

#[test]
fn the_first_admission_s_pin_in_every_order() {
  a_pin_of(Pin::Solo, false);
  a_pin_of(Pin::Solo, true);
}

/// The only admin hides a record of theirs, another member accepts its
/// erasure, restores it, or both; then what that rested on goes: the
/// withdrawal is disowned, another admin is named, the roster forks.
/// Each in every order of its parts.
#[test]
fn chains_of_acts_in_every_order() {
  chains_of_acts(false);
}

/// And all of them at once (720 orders).
#[test]
#[ignore = "a minute: with the long run of tests/order.rs"]
fn chains_of_acts_all_at_once_in_every_order() {
  chains_of_acts(true);
}

fn chains_of_acts(at_once: bool) {
  let (a, b, c) = (key(0), key(1), key(2));
  let mut w = World::new(a);
  let g = w.genesis;
  let f = w.founder;
  let b_id = w.admit(a, g, b, 1, false);
  let c_id = w.admit(a, g, c, 1, false);
  let mut a_log = w.delegate(a, f, key(8));
  let mut b_log = w.delegate(b, b_id, key(9));
  let mut c_log = w.delegate(c, c_id, key(10));
  let trust = w.items.clone();
  let part = |w: &mut World, f: &mut dyn FnMut(&mut World) -> RecordHash| {
    let at = w.items.len();
    let h = f(w);
    (h, w.items[at..].to_vec())
  };
  let (post, posted) = part(&mut w, &mut |w| {
    let h = w.post(&mut a_log, g);
    w.checkpoint(&a_log);
    h
  });
  let (hide, hidden) = part(&mut w, &mut |w| {
    let h = w.act(&mut a_log, g, kind::WITHDRAW, post);
    w.checkpoint(&a_log);
    h
  });
  let (erase, erased) = part(&mut w, &mut |w| {
    let h = w.act(&mut c_log, g, kind::ERASE, post);
    w.checkpoint(&c_log);
    h
  });
  let (restore, restored) = part(&mut w, &mut |w| {
    let h = w.act(&mut b_log, g, kind::RESTORE, hide);
    w.checkpoint(&b_log);
    h
  });
  // The author's device revoked, pinned at the post: the withdrawal is
  // past it.
  let (_, disowned) = part(&mut w, &mut |w| {
    w.revoke(a, &a_log, Some(post));
    post
  });
  let (_, second_admin) = part(&mut w, &mut |w| {
    w.authority(a, &[g], &[a, c]);
    post
  });
  let (_, other_side) = part(&mut w, &mut |w| {
    w.authority_with(a, &[g], &[a], |e| e.issued_at = 9);
    post
  });
  let all =
    |parts: &[&Vec<Item>]| -> Vec<Vec<Item>> { parts.iter().map(|p| (*p).clone()).collect() };

  if at_once {
    every_order(
      &w,
      &trust,
      &all(&[
        &posted,
        &hidden,
        &restored,
        &erased,
        &disowned,
        &second_admin,
      ]),
    );
    return;
  }
  // An erasure the author asked for: before and after the asking.
  let v = every_order(&w, &trust, &all(&[&posted, &hidden, &erased]));
  assert_eq!(v.marks[&erase].act, Some(ActMark::Counts));
  assert!(matches!(v.marks[&post].content, Content::Erased { .. }));
  // The asking disowned: nobody asked.
  let v = every_order(&w, &trust, &all(&[&posted, &hidden, &erased, &disowned]));
  assert_eq!(v.marks[&hide].act, Some(ActMark::Disowned));
  assert_eq!(v.marks[&erase].act, Some(ActMark::NoPower));
  assert_eq!(v.marks[&post].content, Content::Shown);
  // A restore by another member, while the author is the only admin.
  let v = every_order(&w, &trust, &all(&[&posted, &hidden, &restored]));
  assert_eq!(v.marks[&restore].act, Some(ActMark::Counts));
  assert_eq!(v.marks[&post].content, Content::Shown);
  // Another admin since: the restore no longer holds.
  let v = every_order(
    &w,
    &trust,
    &all(&[&posted, &hidden, &restored, &second_admin]),
  );
  assert_eq!(v.marks[&restore].act, Some(ActMark::NoPower));
  assert!(matches!(v.marks[&post].content, Content::Withdrawn { .. }));
  // The roster forked, the author the only admin of one side alone.
  let v = every_order(
    &w,
    &trust,
    &all(&[&posted, &hidden, &restored, &second_admin, &other_side]),
  );
  assert!(v.roster.forked());
  assert_eq!(v.marks[&restore].act, Some(ActMark::NoPower));
  // An erasure and a restore that do not know of each other: erased.
  let v = every_order(&w, &trust, &all(&[&posted, &hidden, &restored, &erased]));
  assert_eq!(v.marks[&restore].act, Some(ActMark::Counts));
  assert!(matches!(v.marks[&post].content, Content::Erased { .. }));
}
