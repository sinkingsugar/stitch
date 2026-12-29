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
