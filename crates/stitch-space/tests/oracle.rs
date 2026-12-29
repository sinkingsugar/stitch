//! The engine against the view, on cases written by hand: each is a way
//! an incremental rule could go wrong that the generated histories must
//! also reach (`tests/order.rs` holds the engine against the view after
//! every batch of every delivery).

mod common;

use common::{Bag, Item, Kept, World, key};
use stitch_space::{ActMark, Content, Refused, Waiting, kind};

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
