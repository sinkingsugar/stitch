//! Changing who is in a space (`stitch_space::change`), between stores
//! that hold it each on their own: what an entry of the authority chain
//! must not forget, or somebody else lapses.

mod common;

use std::collections::BTreeSet;

use common::{Key, key};
use stitch_space::{
  ActMark, Caps, Content, LogId, MemberId, Payload, Post, RecordHash, RosterChange, Signed, Signer,
  Status, Store, found, kind,
};
use tempfile::TempDir;

struct Peer {
  _dir: TempDir,
  store: Store,
  key: Key,
  device: Key,
  id: MemberId,
  log: LogId,
  n: u8,
}

impl Peer {
  fn over(store: Store, dir: TempDir, k: usize) -> Peer {
    Peer {
      _dir: dir,
      id: MemberId::derive(&store.space(), key(k).public()),
      store,
      key: key(k),
      device: key(k + 8),
      log: LogId([k as u8 + 1; 16]),
      n: 0,
    }
  }

  fn founder(k: usize) -> Peer {
    let dir = TempDir::new().unwrap();
    let genesis = found(key(k), "founder", [3; 32], 0);
    let store = Store::create(dir.path(), &genesis, Caps::default()).unwrap();
    let mut p = Peer::over(store, dir, k);
    p.take(&[p.delegation()]);
    p
  }

  fn signer(&self) -> Signer<'static> {
    Signer::new(self.store.space(), self.key, 0)
  }

  fn delegation(&self) -> Signed {
    let s = self.signer();
    s.sign(&s.delegation(self.log, self.device.public()))
  }

  fn take(&mut self, statements: &[Signed]) {
    let i = self.store.ingest_statements(statements).unwrap();
    assert!(i.rejected.is_empty(), "{:?}", i.rejected);
  }

  /// Admits the member key `k` makes, who starts from what this one has.
  fn admit(&mut self, k: usize, can_act: bool) -> Peer {
    let s = self.signer();
    let head = *self.store.roster().heads.first().unwrap();
    let mut a = s.admission(head, key(k).public(), &format!("m{k}"), 1, can_act);
    if self.store.roster().solo.is_none() {
      let founder = self.store.roster().founder.unwrap();
      a.solo_pins = self.store.pins(&founder, false).unwrap();
    }
    self.take(&[s.sign(&a)]);
    let dir = TempDir::new().unwrap();
    let store = Store::join(dir.path(), self.store.space(), Caps::default()).unwrap();
    let mut p = Peer::over(store, dir, k);
    p.pull(self);
    p.take(&[p.delegation()]);
    self.pull(&p);
    p
  }

  /// Everything `from` has that this one lacks.
  fn pull(&mut self, from: &Peer) {
    let s = &mut self.store;
    s.ingest_statements(&from.store.statements()).unwrap();
    for c in from.store.checkpoints() {
      let _ = s.ingest_checkpoint(&c);
    }
    for (m, l, h) in s.wanted_headers() {
      let headers = from.store.headers_from(m, l, h, 1000);
      let _ = s.ingest_headers(m, l, &headers);
    }
    for m in from.store.roster().members.keys() {
      for r in from.store.by_member(m, 1000).unwrap() {
        if let Ok(Some(p)) = from.store.payload_for_peer(&r) {
          let _ = s.ingest_payload(r, &p);
        }
      }
    }
  }

  fn post(&mut self, text: &str) -> RecordHash {
    self.n += 1;
    let payload = Payload {
      salt: [self.n; 32],
      bytes: Post::text(text).encode(),
    };
    let r = self
      .store
      .write(self.id, self.log, kind::POST, &payload, &[])
      .unwrap();
    self.store.seal(self.id, self.log, self.device).unwrap();
    r
  }

  fn act(&mut self, k: u16, on: RecordHash) -> RecordHash {
    let r = self.store.write_act(self.id, self.log, k, on).unwrap();
    self.store.seal(self.id, self.log, self.device).unwrap();
    r
  }

  fn change(&mut self, c: RosterChange) -> Vec<Signed> {
    let s = c.sign(self.key, 0).unwrap();
    self.take(&s);
    assert_eq!(self.store.roster().heads.len(), 1);
    s
  }

  fn admins(&self, ids: &[MemberId]) -> RosterChange {
    self.try_admins(ids).unwrap()
  }

  fn try_admins(&self, ids: &[MemberId]) -> Result<RosterChange, String> {
    let ids: BTreeSet<MemberId> = ids.iter().copied().collect();
    let plan = self.store.plan_admins(self.id, &ids);
    plan.map_err(|e| e.to_string())
  }

  fn active(&self, m: &MemberId) -> bool {
    self.store.roster().members[m].active
  }

  fn is_admin(&self, m: &MemberId) -> bool {
    self.store.roster().admins.contains_key(m)
  }

  fn content(&self, r: &RecordHash) -> Option<Content> {
    self.store.record(r).unwrap().map(|(_, m)| m.content)
  }
}

/// A founder, an admin they made, and one that admin let in.
fn three() -> (Peer, Peer, Peer) {
  let mut a = Peer::founder(0);
  let mut b = a.admit(1, true);
  a.change(a.admins(&[a.id, b.id]));
  b.pull(&a);
  assert!(b.is_admin(&b.id) && b.active(&a.id));
  let c = b.admit(2, false);
  a.pull(&b);
  (a, b, c)
}

#[test]
fn dropping_an_admin_keeps_who_they_let_in_and_what_they_did() {
  let (mut a, mut b, mut c) = three();
  // An erasure b accepted as an admin.
  let gone = a.post("hidden");
  a.act(kind::WITHDRAW, gone);
  b.pull(&a);
  let erase = b.act(kind::ERASE, gone);
  a.pull(&b);
  assert!(matches!(a.content(&gone), Some(Content::Erased { .. })));

  // What an entry alone would do: c lapses, and b's act counts no more.
  let s = a.signer();
  let head = *a.store.roster().heads.first().unwrap();
  let bare = s.sign(&s.authority(&[head], vec![s.admin()]));
  let all: Vec<Signed> = a.store.statements().into_iter().chain([bare]).collect();
  let r = stitch_space::evaluate(&a.store.space(), &all).unwrap();
  assert!(!r.members[&c.id].active && r.members[&b.id].active);

  a.change(a.admins(&[a.id]));
  assert!(!a.is_admin(&b.id));
  for m in [&a, &b, &c].map(|p| p.id) {
    assert!(a.active(&m));
  }
  assert!(matches!(a.content(&gone), Some(Content::Erased { .. })));
  let act = a.store.record(&erase).unwrap().unwrap().1.act;
  assert_eq!(act, Some(ActMark::Counts));
  // Everyone reads it so, whatever they had; and b acts no more.
  c.pull(&a);
  b.pull(&a);
  assert_eq!(b.store.roster(), a.store.roster());
  assert_eq!(c.store.roster(), a.store.roster());
  let other = c.post("another");
  c.act(kind::WITHDRAW, other);
  b.pull(&c);
  b.act(kind::ERASE, other);
  a.pull(&b);
  assert!(matches!(a.content(&other), Some(Content::Withdrawn { .. })));
  assert!(b.try_admins(&[b.id]).unwrap_err().contains("only an admin"));
}

#[test]
fn removing_an_admin_is_both_and_who_they_let_in_stays() {
  let (mut a, mut b, mut c) = three();
  let before = b.post("before");
  let theirs = c.post("theirs");
  b.pull(&c);
  a.pull(&b);
  assert_eq!(a.store.kept_and_cut(&b.id).unwrap(), (1, 0));
  let plan = a.store.plan_removal(a.id, b.id).unwrap();
  assert!(plan.entry.is_some());
  a.change(plan);
  let after = b.post("after");
  c.pull(&b);
  assert!(c.content(&after).is_some());
  c.pull(&a);
  for p in [&a, &c] {
    let r = p.store.roster();
    assert_eq!(r.members[&b.id].status, Status::Removed);
    assert!(!r.admins.contains_key(&b.id) && p.active(&c.id));
    assert_eq!(p.content(&before), Some(Content::Shown));
    assert_eq!(p.content(&theirs), Some(Content::Shown));
    assert_eq!(p.content(&after), None);
  }
  assert!(a.store.plan_removal(a.id, b.id).is_err());
  assert!(c.store.plan_removal(c.id, a.id).is_err());
}

/// The founder let everyone in, the one who removes them included.
#[test]
fn the_founder_can_be_removed_and_nobody_lapses() {
  let (a, mut b, mut c) = three();
  b.change(b.store.plan_removal(b.id, a.id).unwrap());
  c.pull(&b);
  for p in [&b, &c] {
    assert!(p.active(&b.id) && p.active(&c.id) && !p.active(&a.id));
    assert_eq!(p.store.roster().admins.keys().collect::<Vec<_>>(), [&b.id]);
  }
  // Carried on twice, still the admission first made.
  let d = b.admit(3, false);
  b.change(b.admins(&[b.id, c.id]));
  c.pull(&b);
  c.change(c.store.plan_removal(c.id, b.id).unwrap());
  assert!(c.active(&c.id) && c.active(&d.id));
}

#[test]
fn admins_made_apart_are_settled_by_the_next_entry() {
  let (mut a, mut b, mut c) = three();
  let d = b.admit(3, false);
  a.pull(&b);
  a.change(a.admins(&[a.id, b.id, c.id]));
  // Meanwhile b makes d one, and lets someone in under its own head.
  b.change(b.admins(&[a.id, b.id, d.id]));
  let e = b.admit(4, false);
  a.pull(&b);
  assert!(a.store.roster().forked());
  assert!(!a.is_admin(&c.id) && !a.is_admin(&d.id) && a.is_admin(&b.id));
  a.change(a.admins(&[a.id, b.id, c.id, d.id]));
  b.pull(&a);
  c.pull(&a);
  for p in [&a, &b, &c] {
    assert!(!p.store.roster().forked());
    assert!(p.is_admin(&c.id) && p.is_admin(&d.id) && p.active(&e.id));
  }
}

/// One dropped by an entry made apart had let someone in meanwhile: they
/// lapse, and the next entry lets them back in.
#[test]
fn who_lapsed_is_let_in_again_by_the_next_entry() {
  let (mut a, mut b, _) = three();
  a.change(a.admins(&[a.id]));
  let late = b.admit(3, false);
  a.pull(&b);
  assert!(!a.active(&late.id) && !a.store.roster().forked());
  a.change(a.admins(&[a.id]));
  assert!(a.active(&late.id));
}

#[test]
fn two_admins_removing_each_other_freeze_the_roster() {
  let (mut a, mut b, mut c) = three();
  let post = c.post("still here");
  a.pull(&c);
  a.change(a.store.plan_removal(a.id, b.id).unwrap());
  b.change(b.store.plan_removal(b.id, a.id).unwrap());
  a.pull(&b);
  c.pull(&a);
  for p in [&a, &c] {
    assert!(p.store.roster().frozen());
    assert!(!p.active(&c.id));
    assert_eq!(p.content(&post), Some(Content::Shown));
  }
  for e in [
    a.try_admins(&[a.id]).unwrap_err(),
    a.store.plan_removal(a.id, c.id).unwrap_err().to_string(),
  ] {
    assert!(e.contains("frozen"), "{e}");
  }
}

#[test]
fn who_may_leave_and_what_it_takes() {
  let (mut a, mut b, mut c) = three();
  let kept = c.post("kept");
  a.pull(&c);
  // Others hang on what a and b signed.
  for p in [&a, &b] {
    let e = p.store.plan_departure(p.id).unwrap_err().to_string();
    assert!(e.contains("hang on"), "{e}");
  }
  // A plain member's word is enough.
  let plan = c.store.plan_departure(c.id).unwrap();
  assert!(plan.entry.is_none());
  a.take(&plan.sign(c.key, 0).unwrap());
  assert_eq!(a.store.roster().members[&c.id].status, Status::Departed);
  assert_eq!(a.content(&kept), Some(Content::Shown));
  // Nobody hangs on b now: it stops being an admin and leaves, at once.
  b.pull(&a);
  let acts = b.store.plan_departure(b.id).unwrap();
  a.take(&acts.sign(b.key, 0).unwrap());
  let r = a.store.roster();
  assert_eq!(r.members[&b.id].status, Status::Departed);
  assert_eq!(r.admins.keys().collect::<Vec<_>>(), [&a.id]);
  assert!(a.active(&a.id));
  // The founder's own admission is theirs: alone, they cannot.
  assert!(a.store.plan_departure(a.id).is_err());
  // An admin settles what a departure left.
  let sealed = a.store.plan_removal(a.id, c.id).unwrap();
  a.change(sealed);
  assert_eq!(a.store.roster().members[&c.id].status, Status::Removed);
  assert_eq!(a.content(&kept), Some(Content::Shown));
}

/// What the founder erased while alone stays erased, and nothing more,
/// through every change of the admins.
#[test]
fn what_was_erased_alone_stays_so_after_a_second_admin() {
  let mut a = Peer::founder(0);
  let old = a.post("said alone");
  a.act(kind::ERASE, old);
  assert!(matches!(a.content(&old), Some(Content::Erased { .. })));
  let mut b = a.admit(1, true);
  let new = a.post("said together");
  a.act(kind::ERASE, new);
  let solo = a.store.roster().solo.clone();
  let holds = |p: &Peer| {
    assert_eq!(p.store.roster().solo, solo);
    assert!(matches!(p.content(&old), Some(Content::Erased { .. })));
    assert_eq!(p.content(&new), Some(Content::Shown));
  };
  holds(&a);
  a.change(a.admins(&[a.id, b.id]));
  holds(&a);
  b.pull(&a);
  let c = b.admit(2, false);
  holds(&b);
  holds(&c);
  b.change(b.admins(&[b.id]));
  holds(&b);
  b.change(b.store.plan_removal(b.id, a.id).unwrap());
  holds(&b);
}

#[test]
fn a_machine_is_never_an_admin() {
  let mut a = Peer::founder(0);
  let s = a.signer();
  let head = *a.store.roster().heads.first().unwrap();
  let kind = stitch_space::MemberKind::Node {
    storage: true,
    compute: false,
  };
  let adm = s.node_admission(head, key(1).public(), "box", 1, kind);
  let id = adm.member;
  a.take(&[s.sign(&adm)]);
  let e = a.try_admins(&[a.id, id]).unwrap_err();
  assert!(e.contains("machine"), "{e}");
}
