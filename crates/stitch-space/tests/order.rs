//! The design's main property (docs/spaces/store-authority-airlock.md
//! §2.1): any order of delivery, any split into batches and any
//! duplicates give the same view.
//!
//! Histories are generated from a seed (the workspace's way: a small
//! seeded generator, no dependency): members admitted, removed and
//! departed, admins added, demoted and removing each other (two and
//! three), devices delegated and revoked, keys rotated, forks, entries
//! past pins, logs nobody had seen, withdrawals, erasures and restores,
//! the founder erasing alone before and after the first admission. What
//! is generated is not always legitimate, on purpose: the view decides.
//! A failure names its seed.

mod common;

use std::collections::BTreeSet;

use common::{Bag, Item, Kept, Key, LogW, Reissue, World, key};
use stitch_space::envelope::MAX_SEQ;
use stitch_space::statement::{MemberKind, Pins};
use stitch_space::{
  ActMark, Content, Hash, MemberId, RecordHash, Refused, Signed, Status, View, Waiting, kind,
};

/// SplitMix64: small, seeded, the same everywhere.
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
    (self.next() % n.max(1) as u64) as usize
  }
  fn chance(&mut self, percent: u64) -> bool {
    self.next() % 100 < percent
  }
  fn pick<'a, T>(&mut self, v: &'a [T]) -> Option<&'a T> {
    (!v.is_empty()).then(|| &v[self.below(v.len())])
  }
  fn shuffle<T>(&mut self, v: &mut [T]) {
    for i in (1..v.len()).rev() {
      v.swap(i, self.below(i + 1));
    }
  }
}

struct Mem {
  key: Key,
  id: MemberId,
  seq: u64,
  can_act: bool,
  /// A machine of the space, not a person.
  node: bool,
  logs: Vec<usize>,
}

/// A history being made. It tracks what an honest writer would believe
/// (the head, the admins), and now and then writes otherwise.
struct Sim {
  w: World,
  rng: Rng,
  mems: Vec<Mem>,
  logs: Vec<LogW>,
  owner: Vec<usize>,
  /// Earlier states of logs: to fork from, and to pin at.
  snaps: Vec<(usize, LogW)>,
  heads: Vec<Hash>,
  head: Hash,
  admins: Vec<usize>,
  posts: Vec<(RecordHash, usize)>,
  withdrawals: Vec<RecordHash>,
  solo: Option<Pins>,
  /// What this history wrote that no view shows by itself (a statement
  /// that is not read leaves no trace).
  wrote: BTreeSet<&'static str>,
}

impl Sim {
  fn new(seed: u64) -> Sim {
    let w = World::new(key(0));
    let founder = Mem {
      key: key(0),
      id: w.founder,
      seq: 0,
      can_act: true,
      node: false,
      logs: vec![],
    };
    let mut s = Sim {
      head: w.genesis,
      heads: vec![w.genesis],
      w,
      rng: Rng(seed),
      mems: vec![founder],
      logs: vec![],
      owner: vec![],
      snaps: vec![],
      admins: vec![0],
      posts: vec![],
      withdrawals: vec![],
      solo: None,
      wrote: BTreeSet::new(),
    };
    s.new_log(0);
    s
  }

  fn new_log(&mut self, m: usize) -> usize {
    let device = key(6 + self.logs.len() % 10);
    let log = self.w.delegate(self.mems[m].key, self.mems[m].id, device);
    self.logs.push(log);
    self.owner.push(m);
    self.mems[m].logs.push(self.logs.len() - 1);
    self.logs.len() - 1
  }

  /// The roster head an entry names: mostly the current one.
  fn roster(&mut self) -> Hash {
    match self.rng.below(100) {
      0..=1 => Hash([self.rng.below(4) as u8; 32]),
      2..=11 => *self.rng.pick(&self.heads).expect("the genesis"),
      _ => self.head,
    }
  }

  fn any_log(&mut self) -> usize {
    self.rng.below(self.logs.len())
  }

  fn log_of(&mut self, m: usize) -> usize {
    if self.mems[m].logs.is_empty() || self.rng.chance(4) {
      return self.new_log(m);
    }
    *self.rng.pick(&self.mems[m].logs).expect("a log")
  }

  fn wrote(&mut self, li: usize) {
    if self.rng.chance(35) {
      self.snaps.push((li, self.logs[li].clone()));
    }
    if self.rng.chance(12) {
      self.w.checkpoint(&self.logs[li]);
    }
  }

  fn post(&mut self, li: usize) -> RecordHash {
    let roster = self.roster();
    let mut log = self.logs[li].clone();
    let h = match self.rng.below(100) {
      0..=2 => self.w.entry(&mut log, roster, 40),
      3..=4 => self.w.entry(&mut log, roster, 300),
      5..=6 => self
        .w
        .entry_with(&mut log, roster, kind::POST, |h| h.epoch = 1),
      7..=9 => self.w.entry(&mut log, roster, kind::ATTEMPT),
      // What no writer of this version makes: a later version, a
      // contribution that names something, a withdrawal that names nothing.
      10 => self
        .w
        .entry_with(&mut log, roster, kind::POST, |h| h.version = 2),
      11 => self
        .w
        .entry_with(&mut log, roster, kind::POST, |h| h.target = h.prev),
      12 => self.w.entry(&mut log, roster, kind::WITHDRAW),
      // Beside the log, under a checkpoint of its own: an entry whose
      // `prev` is an entry of another log, or one that is not the seq
      // after its `prev`. Held before what it names, it waits for it;
      // once that comes, in whatever batch, it is refused.
      13..=15 if log.has_tip() => {
        let other = self.rng.pick(&self.posts).map(|p| p.0);
        let down = self.rng.chance(50);
        let mut side = log.clone();
        let h = self
          .w
          .entry_with(&mut side, roster, kind::POST, |h| match other {
            Some(o) if down => h.prev = Some(o),
            _ => h.seq = h.seq.saturating_sub(2).max(1),
          });
        if self.rng.chance(60) {
          self.w.post(&mut side, roster);
        }
        self.w.checkpoint(&side);
        self
          .wrote
          .insert("an entry that names what is not before it");
        h
      }
      // Review, group 4: a header's numbers are its writer's word. Beside
      // the log, under a checkpoint of its own: a seq far past the tip,
      // one past the bound, a `prev` that is an entry of this log above
      // it, another space's header, an act of a kind not known.
      16..=19 if log.has_tip() => {
        let mut side = log.clone();
        let (tip, at) = log.writer.tip().expect("a tip");
        let how = self.rng.below(6);
        let far = 1_000 + self.rng.below(2_000_000) as u64;
        let h = match how {
          0 => {
            self.wrote.insert("a seq far past its log's tip");
            self
              .w
              .entry_with(&mut side, roster, kind::POST, |h| h.seq += far)
          }
          1 => {
            self.wrote.insert("a seq past the bound");
            let past = [MAX_SEQ + 1, i64::MAX as u64, i64::MAX as u64 + 1, u64::MAX];
            let seq = past[self.rng.below(4)];
            self
              .w
              .entry_with(&mut side, roster, kind::POST, |h| h.seq = seq)
          }
          2 if at >= 2 => {
            // Two entries: one above the tip whose `prev` nobody holds,
            // and one below it whose `prev` is that: a checkpoint over
            // the lower covers both.
            self.wrote.insert("a prev above its entry");
            let ghost = self.ghost();
            self.w.entry_with(&mut side, roster, kind::POST, |h| {
              h.seq += 5;
              h.prev = Some(ghost);
            });
            let below = self.rng.below(at as usize) as u64 + 1;
            self
              .w
              .entry_with(&mut side, roster, kind::POST, |h| h.seq = below)
          }
          3 => {
            self.wrote.insert("a header of another space");
            self
              .w
              .entry_with(&mut side, roster, kind::POST, |h| h.space.0[0] ^= 1)
          }
          4 => {
            // An author's act, or a space's, of a kind not known: with a
            // target, and without.
            let k = if self.rng.chance(50) { 70 } else { 110 };
            let target = self.rng.chance(70).then_some(tip);
            self
              .w
              .entry_with(&mut side, roster, k, |h| h.target = target)
          }
          _ => {
            // The same seq as the tip, on the entry before it: the
            // smallest fork there is, of an act of another epoch.
            self.w.entry_with(&mut side, roster, kind::DESIGNATE, |h| {
              h.epoch = 1;
              h.target = Some(tip);
            })
          }
        };
        if self.rng.chance(40) && how != 1 && how != 3 {
          self.w.post(&mut side, roster);
        }
        self.w.checkpoint(&side);
        if how >= 4 && self.rng.chance(50) {
          // It is the log from here on.
          log = side;
        }
        h
      }
      _ => self.w.post(&mut log, roster),
    };
    self.logs[li] = log;
    self.posts.push((h, self.owner[li]));
    self.wrote(li);
    h
  }

  fn act(&mut self, li: usize, kind: u16, target: RecordHash) -> RecordHash {
    let roster = self.roster();
    let mut log = self.logs[li].clone();
    let h = self.w.act(&mut log, roster, kind, target);
    self.logs[li] = log;
    self.wrote(li);
    h
  }

  /// Pins of `m`'s logs: tips, earlier states, a log left out.
  fn pins(&mut self, m: usize) -> Pins {
    let mut pins = Vec::new();
    for li in self.mems[m].logs.clone() {
      if self.rng.chance(12) {
        continue;
      }
      let earlier: Vec<&LogW> = self
        .snaps
        .iter()
        .filter(|(l, _)| *l == li)
        .map(|(_, s)| s)
        .collect();
      let at = if self.rng.chance(40) && !earlier.is_empty() {
        earlier[self.rng.below(earlier.len())].writer.tip()
      } else {
        self.logs[li].writer.tip()
      };
      match at {
        // A real entry, or now and then one that nobody holds.
        Some(_) if self.rng.chance(6) => pins.push((self.logs[li].id, self.ghost())),
        // Or an entry of another log: it keeps nothing of this one, once
        // that entry is held.
        Some(_) if self.rng.chance(6) && !self.posts.is_empty() => {
          let other = self.posts[self.rng.below(self.posts.len())].0;
          pins.push((self.logs[li].id, other));
        }
        Some((h, _)) => pins.push((self.logs[li].id, h)),
        None if self.rng.chance(3) => pins.push((self.logs[li].id, self.ghost())),
        None => {}
      }
    }
    pins
  }

  /// The ID of an entry that was written and never sent to anyone.
  fn ghost(&mut self) -> RecordHash {
    RecordHash([0xa0 | self.rng.below(4) as u8; 32])
  }

  fn admin_keys(&self, without: Option<usize>) -> Vec<Key> {
    self
      .admins
      .iter()
      .filter(|a| Some(**a) != without)
      .map(|a| self.mems[*a].key)
      .collect()
  }

  fn admit(&mut self, can_act: bool) -> Option<usize> {
    let people = self.mems.iter().filter(|m| !m.node).count();
    if people >= 6 {
      return None;
    }
    let who = key(people);
    let by = if self.rng.chance(92) {
      self.admins[self.rng.below(self.admins.len())]
    } else {
      self.rng.below(self.mems.len())
    };
    // The first admission pins the founder's logs; later ones say the same.
    let solo = match &self.solo {
      Some(p) if self.rng.chance(85) => p.clone(),
      Some(_) => vec![],
      None => {
        let p = self.pins(0);
        self.solo = Some(p.clone());
        p
      }
    };
    let (by, head) = (self.mems[by].key, self.head);
    self
      .w
      .admit_with(by, head, who, 1, can_act, |a| a.solo_pins = solo);
    let m = self.mems.len();
    self.mems.push(Mem {
      key: who,
      id: self.w.id(who),
      seq: 1,
      can_act,
      node: false,
      logs: vec![],
    });
    self.new_log(m);
    Some(m)
  }

  /// A machine of the space is admitted (docs/spaces.md §6a), with a log.
  /// Now and then the admission says it may act, or a roster head lists
  /// it as an admin: neither holds.
  fn admit_node(&mut self) -> Option<usize> {
    let n = self.mems.iter().filter(|m| m.node).count();
    if n >= 2 {
      return None;
    }
    let who = key(14 + n);
    let kind = match self.rng.below(4) {
      0 => MemberKind::Node {
        storage: false,
        compute: true,
      },
      1 => MemberKind::Unknown(9),
      _ => MemberKind::Node {
        storage: true,
        compute: self.rng.chance(50),
      },
    };
    let by = self.mems[self.admins[self.rng.below(self.admins.len())]].key;
    let s = self.w.signer(by);
    let mut adm = s.node_admission(self.head, who.public(), "machine", 1, kind);
    adm.can_act = self.rng.chance(30);
    let id = adm.member;
    self.w.push(s.sign(&adm));
    if self.solo.is_none() {
      self
        .wrote
        .insert("a machine admitted while the founder is alone");
    }
    if self.rng.chance(40) {
      let mut body = self
        .w
        .authority_body(by, &[self.head], &self.admin_keys(None));
      body.admins.push(stitch_space::statement::Admin {
        member: id,
        bundle: who.public().clone(),
      });
      self.w.push(Signed::sign(by, &body));
      self.wrote.insert("a machine listed as an admin");
    }
    let m = self.mems.len();
    self.mems.push(Mem {
      key: who,
      id,
      seq: 1,
      can_act: false,
      node: true,
      logs: vec![],
    });
    self.new_log(m);
    Some(m)
  }

  /// A machine in a space of one: it posts, the founder goes on erasing
  /// their own alone, and the machine tries to accept an erasure the
  /// founder asked for.
  fn open_node(&mut self) {
    let Some(m) = self.admit_node() else {
      return;
    };
    let li = self.log_of(m);
    self.post(li);
    let mine = self.post(0);
    let other = self.post(0);
    self.act(0, kind::ERASE, mine);
    self.act(0, kind::WITHDRAW, other);
    self.w.checkpoint(&self.logs[0]);
    self.act(li, kind::ERASE, other);
    self.act(li, kind::DESIGNATE, mine);
    self.w.checkpoint(&self.logs[li]);
  }

  fn reissues(&mut self, members: &[usize], source: bool) -> Vec<Reissue> {
    let genesis = self.w.genesis;
    members
      .iter()
      .map(|m| {
        let mem = &mut self.mems[*m];
        mem.seq += 1;
        (
          mem.key,
          mem.seq,
          mem.can_act,
          source.then_some((genesis, mem.seq - 1)),
        )
      })
      .collect()
  }

  fn authority(
    &mut self,
    by: usize,
    parents: &[Hash],
    admins: &[Key],
    edit: impl FnOnce(&mut stitch_space::statement::Authority),
  ) -> Hash {
    let h = self
      .w
      .authority_with(self.mems[by].key, parents, admins, edit);
    self.heads.push(h);
    h
  }

  /// An admin joins, or one is dropped (with pins for their acts).
  fn change_admins(&mut self) {
    let by = self.admins[self.rng.below(self.admins.len())];
    let outside: Vec<usize> = (0..self.mems.len())
      .filter(|m| !self.admins.contains(m) && !self.mems[*m].node)
      .collect();
    let head = self.head;
    if !outside.is_empty() && (self.admins.len() < 2 || self.rng.chance(60)) {
      let m = outside[self.rng.below(outside.len())];
      self.admins.push(m);
      let admins = self.admin_keys(None);
      self.head = self.authority(by, &[head], &admins, |_| {});
    } else if self.admins.len() > 1 {
      let m = self.admins[self.rng.below(self.admins.len())];
      let admins = self.admin_keys(Some(m));
      let pins = self.pins(m);
      let (id, stated) = (self.mems[m].id, self.rng.chance(75));
      let batch = if self.rng.chance(50) {
        let everyone: Vec<usize> = (0..self.mems.len())
          .filter(|m| !self.mems[*m].node)
          .collect();
        let source = self.rng.chance(60);
        let items = self.reissues(&everyone, source);
        Some(self.w.batch(&items))
      } else {
        None
      };
      self.head = self.authority(by, &[head], &admins, |e| {
        e.reissued = batch;
        if stated {
          e.demoted_pins = vec![(id, pins)];
        }
      });
      self.admins.retain(|a| *a != m);
    } else {
      let admins = self.admin_keys(None);
      self.head = self.authority(by, &[head], &admins, |e| e.issued_at = 7);
    }
  }

  /// Two admins remove each other, each offline from the other.
  fn mutual_removal(&mut self) {
    if self.admins.len() < 2 {
      return self.change_admins();
    }
    let mut two = self.admins.clone();
    self.rng.shuffle(&mut two);
    let (x, y) = (two[0], two[1]);
    let head = self.head;
    let (x_key, y_key) = (self.mems[x].key, self.mems[y].key);
    let (x_id, y_id) = (self.mems[x].id, self.mems[y].id);
    let without_y = self.admin_keys(Some(y));
    let without_x = self.admin_keys(Some(x));
    let h_x = self.authority(x, &[head], &without_y, |_| {});
    let y_pins = self.pins(y);
    self.w.remove(x_key, h_x, y_id, y_pins.clone());
    let h_y = self.authority(y, &[head], &without_x, |_| {});
    let x_pins = self.pins(x);
    self.w.remove(y_key, h_y, x_id, x_pins);
    let third: Vec<usize> = self
      .admins
      .iter()
      .copied()
      .filter(|a| *a != x && *a != y)
      .collect();
    if let Some(&z) = self.rng.pick(&third) {
      // Three or more: the rest merge, or not yet.
      if self.rng.chance(70) {
        let items = self.reissues(&[x], false);
        let batch = self.w.batch(&items);
        let stated = self.rng.chance(70);
        self.head = self.authority(z, &[h_x, h_y], &without_y, |e| {
          e.reissued = Some(batch);
          if stated {
            e.pin_resolutions = vec![(y_id, y_pins)];
          }
        });
        self.admins.retain(|a| *a != y);
        return;
      }
    } else if self.rng.chance(50) {
      // Exactly two: frozen, until both sign.
      let items = self.reissues(&[x, y], false);
      let batch = self.w.batch(&items);
      let mut body = self.w.authority_body(x_key, &[h_x, h_y], &[x_key, y_key]);
      body.reissued = Some(batch);
      body.endorser = Some(y_key.key_id());
      let merge = if self.rng.chance(85) {
        Signed::sign_endorsed(x_key, y_key, &body)
      } else {
        Signed::sign(x_key, &body)
      };
      self.head = self.w.push(merge);
      self.heads.push(self.head);
      return;
    }
    // Left forked: this writer goes on from one side.
    self.head = h_x;
    self.admins.retain(|a| *a != y);
  }

  fn remove(&mut self) {
    if self.mems.len() < 2 {
      return;
    }
    let m = 1 + self.rng.below(self.mems.len() - 1);
    let by = self.admins[self.rng.below(self.admins.len())];
    let pins = self.pins(m);
    let (id, head) = (self.mems[m].id, self.head);
    self.w.remove(self.mems[by].key, head, id, pins);
    if self.rng.chance(30) {
      // Another admin removes them too, having seen something else.
      let by = self.admins[self.rng.below(self.admins.len())];
      let pins = self.pins(m);
      let at = *self.rng.pick(&self.heads).expect("the genesis");
      self.w.remove(self.mems[by].key, at, id, pins);
    }
    if self.rng.chance(20) {
      let pins = self.pins(m);
      let by = self.admins[self.rng.below(self.admins.len())];
      let admins = self.admin_keys(None);
      self.head = self.authority(by, &[head], &admins, |e| {
        e.pin_resolutions = vec![(id, pins)];
      });
    }
  }

  /// Where to dial a log's device: by its device, now and then by
  /// another's; the same seq twice; of whoever, removed or not.
  fn route(&mut self) {
    let li = self.any_log();
    let log = self.logs[li].clone();
    let device = if self.rng.chance(90) {
      log.device
    } else {
      key(6 + self.rng.below(10))
    };
    let seq = self.rng.below(4) as u64;
    let endpoint = [self.rng.below(3) as u8; 32];
    let s = stitch_space::write::route(self.w.space, log.member, log.id, device, endpoint, seq);
    self.w.push(s);
    self.wrote.insert("a route");
  }

  /// One body, two signers (READINGS.md 45): an admission or a removal
  /// two admins signed, or one an admin and someone who may not signed.
  fn signed_by_two(&mut self) {
    if self.mems.len() < 2 {
      return;
    }
    let m = 1 + self.rng.below(self.mems.len() - 1);
    if self.mems[m].node {
      return;
    }
    let first = self.admins[self.rng.below(self.admins.len())];
    let second = if self.admins.len() > 1 && self.rng.chance(70) {
      self.admins[self.rng.below(self.admins.len())]
    } else {
      self.rng.below(self.mems.len())
    };
    let head = self.head;
    let (a, b) = (self.mems[first].key, self.mems[second].key);
    let signer = self.w.signer(a);
    if self.rng.chance(50) {
      let pins = self.pins(m);
      let body = signer.removal(head, self.mems[m].id, pins);
      self.w.push(Signed::sign(a, &body));
      self.w.push(Signed::sign(b, &body));
    } else {
      let mem = &mut self.mems[m];
      mem.seq += 1;
      let body = signer.admission(head, mem.key.public(), "member", mem.seq, mem.can_act);
      self.w.push(Signed::sign(a, &body));
      self.w.push(Signed::sign(b, &body));
    }
    self.wrote.insert("a statement two signed");
  }

  /// A log bound to a second device, which goes on from where the first
  /// is, or from before: a fork between two devices.
  fn second_device(&mut self) {
    let li = self.any_log();
    let m = self.owner[li];
    let device = key(6 + self.rng.below(10));
    let log = self.logs[li].clone();
    self.w.redelegate(self.mems[m].key, &log, device);
    let mut other = match self.rng.pick(&self.snaps) {
      Some((l, at)) if *l == li => at.clone(),
      _ => log,
    };
    other.device = device;
    self.logs.push(other);
    self.owner.push(m);
    let second = self.logs.len() - 1;
    self.mems[m].logs.push(second);
    self.post(second);
    self.w.checkpoint(&self.logs[second]);
  }

  fn step(&mut self) {
    match self.rng.below(100) {
      0..=1 => self.route(),
      2 => self.signed_by_two(),
      3..=33 => {
        let m = self.rng.below(self.mems.len());
        let li = self.log_of(m);
        self.post(li);
      }
      34..=41 => {
        let li = self.any_log();
        if self.logs[li].has_tip() {
          self.w.checkpoint(&self.logs[li]);
        }
      }
      42..=48 => {
        // A withdrawal: the author's, now and then someone else's.
        if let Some(&(post, author)) = self.rng.pick(&self.posts) {
          let li = if self.rng.chance(85) {
            self.log_of(author)
          } else {
            self.any_log()
          };
          let w = self.act(li, kind::WITHDRAW, post);
          self.withdrawals.push(w);
        }
      }
      49..=56 => {
        if let Some(&(post, _)) = self.rng.pick(&self.posts) {
          let li = if self.rng.chance(60) {
            let a = self.admins[self.rng.below(self.admins.len())];
            self.log_of(a)
          } else {
            self.any_log()
          };
          self.act(li, kind::ERASE, post);
        }
      }
      57..=59 => {
        if let Some(&w) = self.rng.pick(&self.withdrawals) {
          let li = self.any_log();
          self.act(li, kind::RESTORE, w);
        }
      }
      60..=62 => {
        if let Some(&(post, _)) = self.rng.pick(&self.posts) {
          let li = self.any_log();
          self.act(li, kind::DESIGNATE, post);
        }
      }
      63..=68 => {
        let can_act = self.rng.chance(50);
        self.admit(can_act);
      }
      69..=71 => {
        let m = self.rng.below(self.mems.len());
        self.new_log(m);
      }
      72..=75 => {
        // A fork: a log goes on from an earlier state too.
        if let Some((li, at)) = self.rng.pick(&self.snaps).cloned() {
          self.logs.push(at);
          self.owner.push(self.owner[li]);
          let fork = self.logs.len() - 1;
          self.post(fork);
          self.w.checkpoint(&self.logs[fork]);
        }
      }
      76..=78 => {
        let li = self.any_log();
        let m = self.owner[li];
        let pin = match self.rng.below(10) {
          0 => None,
          1 => Some(self.ghost()),
          2..=4 => self.logs[li].writer.tip().map(|t| t.0),
          _ => {
            let snaps: Vec<_> = self.snaps.iter().filter(|(l, _)| *l == li).collect();
            self
              .rng
              .pick(&snaps)
              .and_then(|(_, s)| s.writer.tip())
              .or(self.logs[li].writer.tip())
              .map(|t| t.0)
          }
        };
        let log = self.logs[li].clone();
        self.w.revoke(self.mems[m].key, &log, pin);
      }
      79..=81 => self.remove(),
      82..=83 => {
        if self.mems.len() > 1 {
          let m = 1 + self.rng.below(self.mems.len() - 1);
          let pins = self.pins(m);
          let (k, id, head) = (self.mems[m].key, self.mems[m].id, self.head);
          self.w.depart(k, id, head, pins);
        }
      }
      84..=88 => self.change_admins(),
      89..=91 => self.mutual_removal(),
      92..=94 => {
        // `can_act` given or taken by an admission.
        let m = 1 + self.rng.below(self.mems.len().max(2) - 1);
        if self.mems.len() > 1 && !self.mems[m].node {
          let by = self.admins[self.rng.below(self.admins.len())];
          let pins = self.pins(m);
          let mem = &mut self.mems[m];
          mem.seq += 1;
          mem.can_act = !mem.can_act;
          let (who, seq, can_act) = (mem.key, mem.seq, mem.can_act);
          let (by, head) = (self.mems[by].key, self.head);
          self.w.admit_with(by, head, who, seq, can_act, |a| {
            if !can_act {
              a.demoted_pins = pins;
            }
          });
        }
      }
      95..=96 => self.second_device(),
      97 => {
        self.admit_node();
      }
      _ => {
        // The founder erases their own.
        let own: Vec<RecordHash> = self
          .posts
          .iter()
          .filter(|(_, m)| *m == 0)
          .map(|(h, _)| *h)
          .collect();
        if let Some(&post) = self.rng.pick(&own) {
          let li = self.log_of(0);
          self.act(li, kind::ERASE, post);
        }
      }
    }
  }

  /// The founder with two devices, erasing alone; someone is admitted;
  /// the device that has not seen it erases again.
  fn open_solo(&mut self) {
    let offline = self.new_log(0);
    let a = self.post(0);
    let b = self.post(0);
    let c = self.post(offline);
    self.act(0, kind::ERASE, a);
    self.w.checkpoint(&self.logs[0]);
    self.w.checkpoint(&self.logs[offline]);
    self.admit(true);
    self.act(offline, kind::ERASE, b);
    self.act(0, kind::ERASE, c);
  }

  /// The only admin hides a record of theirs; a second admin is named;
  /// a plain member whose log still names the old head restores it.
  fn open_stale_restore(&mut self) {
    self.admit(false);
    self.admit(false);
    let old = self.head;
    let leaked = self.post(0);
    let hide = self.act(0, kind::WITHDRAW, leaked);
    self.withdrawals.push(hide);
    self.w.checkpoint(&self.logs[0]);
    self.admins.push(2);
    let admins = self.admin_keys(None);
    self.head = self.authority(0, &[old], &admins, |_| {});
    let li = self.log_of(1);
    let mut log = self.logs[li].clone();
    self.w.act(&mut log, old, kind::RESTORE, hide);
    self.logs[li] = log;
    self.w.checkpoint(&self.logs[li]);
  }

  /// A member's own word about their own log: a withdrawal, then a
  /// revocation whose pin nobody holds, then more.
  fn open_own_word(&mut self) {
    self.admit(true);
    let li = self.log_of(1);
    let post = self.post(li);
    self.act(li, kind::WITHDRAW, post);
    self.w.checkpoint(&self.logs[li]);
    let ghost = self.ghost();
    let log = self.logs[li].clone();
    self.w.revoke(self.mems[1].key, &log, Some(ghost));
    let more = self.post(li);
    self.act(li, kind::WITHDRAW, more);
    self.act(li, kind::DESIGNATE, post);
  }

  /// An admin restores what a member hid; and a member's own word about
  /// a log (a revocation) whose pin is held before a checkpoint covers
  /// it: the withdrawal before the pin waits for it, then counts.
  fn open_chains(&mut self) {
    self.admit(false);
    let li = self.mems[1].logs[0];
    let p = self.post(li);
    let w = self.act(li, kind::WITHDRAW, p);
    self.withdrawals.push(w);
    self.w.checkpoint(&self.logs[li]);
    self.act(0, kind::RESTORE, w);
    self.w.checkpoint(&self.logs[0]);
    let q = self.post(li);
    self.act(li, kind::WITHDRAW, q);
    self.w.checkpoint(&self.logs[li]);
    let head = self.head;
    let mut log = self.logs[li].clone();
    self.w.post(&mut log, head);
    self.w.post(&mut log, head);
    self.logs[li] = log.clone();
    self.w.revoke(self.mems[1].key, &log, Some(log.tip()));
    self.post(0);
    self.w.checkpoint(&self.logs[li]);
  }

  /// Members with logs, and `n` admins, who then remove each other.
  fn open_admins(&mut self, n: usize) {
    for _ in 1..n.max(3) {
      self.admit(true);
    }
    for m in 0..self.mems.len() {
      let li = self.log_of(m);
      self.post(li);
      self.post(li);
    }
    while self.admins.len() < n {
      self.change_admins();
    }
    self.mutual_removal();
  }

  fn finish(mut self) -> (World, Vec<Item>, BTreeSet<&'static str>) {
    for li in 0..self.logs.len() {
      if self.logs[li].has_tip() && self.rng.chance(93) {
        self.w.checkpoint(&self.logs[li]);
      }
    }
    // A statement arrives once more with a broken signature; a few
    // things never arrive.
    let mut items = self.w.items.clone();
    for _ in 0..self.rng.below(3) {
      let i = self.rng.below(items.len());
      if let Item::S(s) = &items[i] {
        let mut bad = s.clone();
        if let Some(b) = bad.sig.as_mut().and_then(|x| x.ed25519.first_mut()) {
          *b ^= 1;
        }
        items.push(Item::S(bad));
      }
    }
    // What a later build signs, which this one carries.
    let mut newer = 0;
    for _ in 0..self.rng.below(3) {
      let at = self.w.items.len();
      if self.rng.chance(70) {
        self
          .w
          .unknown(100 + self.rng.below(900) as u16, key(self.rng.below(16)));
      } else {
        self.w.newer_version(key(self.rng.below(6)));
      }
      items.extend(self.w.items[at..].iter().cloned());
      newer += 1;
    }
    if newer > 0 {
      self
        .wrote
        .insert("a statement of a kind or version not known");
    }
    // A log's delegation never arrives: its entries wait for it.
    if self.rng.chance(25) {
      let delegations: Vec<usize> = (0..items.len())
        .filter(
          |i| matches!(&items[*i], Item::S(s) if s.kind() == Some(stitch_space::Kind::Delegation)),
        )
        .collect();
      if let Some(&i) = self.rng.pick(&delegations) {
        items.remove(i);
      }
    }
    if self.rng.chance(35) {
      for _ in 0..1 + self.rng.below(3) {
        let i = self.rng.below(items.len());
        if i > 0 || self.rng.chance(5) {
          items.remove(i);
        }
      }
    }
    (self.w, items, self.wrote)
  }
}

fn history(seed: u64) -> (World, Vec<Item>, BTreeSet<&'static str>) {
  let mut s = Sim::new(seed);
  match seed % 8 {
    1 => s.open_solo(),
    2 => s.open_admins(3),
    3 => s.open_admins(2),
    4 => s.open_stale_restore(),
    5 => s.open_own_word(),
    6 => s.open_node(),
    7 => s.open_chains(),
    _ => {}
  }
  for _ in 0..20 + s.rng.below(40) {
    s.step();
  }
  s.finish()
}

/// What every view holds, whatever it was given.
fn sane(v: &View) {
  assert_eq!(
    v.records.keys().collect::<Vec<_>>(),
    v.marks.keys().collect::<Vec<_>>()
  );
  for h in v.records.keys() {
    assert!(!v.waiting.contains_key(h) && !v.refused.contains_key(h));
  }
  assert!(v.waiting.keys().all(|h| !v.refused.contains_key(h)));
  for (h, m) in &v.marks {
    let r = &v.records[h];
    assert_eq!(m.act.is_some(), r.class().acts());
    // A disowned entry speaks and does not act.
    if m.disowned && r.class().acts() {
      assert_eq!(m.act, Some(ActMark::Disowned));
    }
    // What hides or erases is a standing act that counts, of the kind.
    let by = match &m.content {
      Content::Shown => continue,
      Content::Withdrawn { by } => by.iter().map(|w| (w, kind::WITHDRAW)).collect::<Vec<_>>(),
      Content::Erased { by } => by.iter().map(|e| (e, kind::ERASE)).collect(),
    };
    assert!(!by.is_empty());
    for (act, k) in by {
      assert_eq!(v.records[act].kind, k);
      assert_eq!(v.marks[act].act, Some(ActMark::Counts));
      if k == kind::WITHDRAW {
        assert_eq!(v.records[act].member, r.member, "only the author hides");
      }
    }
  }
}

/// What a batch is said to have changed is what changed between the two
/// views, for what a node derives from them.
fn told(changes: &stitch_space::engine::Changes, before: &View, after: &View) {
  let shown = |v: &View| -> BTreeSet<RecordHash> { v.visible().map(|(h, _)| *h).collect() };
  let state = |v: &View, k: fn(&Content) -> bool| -> BTreeSet<RecordHash> {
    let of = v.marks.iter().filter(|(_, m)| k(&m.content));
    of.map(|(h, _)| *h).collect()
  };
  let set = |l: &Vec<RecordHash>| -> BTreeSet<RecordHash> {
    let s: BTreeSet<RecordHash> = l.iter().copied().collect();
    assert_eq!(s.len(), l.len(), "a record told twice");
    s
  };
  let (was, is) = (shown(before), shown(after));
  assert_eq!(set(&changes.appeared), &is - &was, "appeared");
  let erased = |c: &Content| matches!(c, Content::Erased { .. });
  let hidden = |c: &Content| matches!(c, Content::Withdrawn { .. });
  assert_eq!(
    set(&changes.erased),
    &state(after, erased) - &state(before, erased),
    "erased"
  );
  assert_eq!(
    set(&changes.hidden),
    &state(after, hidden) - &state(before, hidden),
    "hidden"
  );
  let stood: BTreeSet<RecordHash> = before.records.keys().copied().collect();
  let stands: BTreeSet<RecordHash> = after.records.keys().copied().collect();
  assert_eq!(set(&changes.fell), &stood - &stands, "fell");
  assert_eq!(changes.roster, before.roster != after.roster, "roster");
  // Everything whose marks differ is told, one way or another.
  let mut all = set(&changes.marked);
  all.extend(set(&changes.acts));
  all.extend(set(&changes.carried));
  for h in &changes.acts {
    assert!(after.records[h].class().acts(), "told as an act, and none");
  }
  for h in &changes.carried {
    assert!(after.records[h].class() == stitch_space::KindClass::None);
  }
  for l in [&changes.appeared, &changes.hidden, &changes.erased] {
    all.extend(l.iter().copied());
  }
  // (Who hid or erased a record may change with nothing told of the
  // record itself: the act is what is told.)
  let plain = |v: &View, h: &RecordHash| {
    v.marks.get(h).map(|m| {
      let content = std::mem::discriminant(&m.content);
      (m.forked, m.disowned, m.newer, m.act, content)
    })
  };
  for h in &stands {
    if plain(before, h) != plain(after, h) {
      assert!(all.contains(h), "a change of marks not told");
    }
  }
}

/// What the histories reached, so that a generator gone quiet is noticed.
#[derive(Default)]
struct Reached(BTreeSet<&'static str>);

impl Reached {
  /// What a delivery passed through from one batch to the next: a pin
  /// that was not held, and is now placed.
  fn pass(&mut self, before: &View, after: &View) {
    for (h, w) in &before.waiting {
      if *w != Waiting::Pin {
        continue;
      }
      if after.records.contains_key(h) {
        self.0.insert("a removal's pin placed late: within it");
      }
      if after.refused.get(h) == Some(&Refused::OutsidePins) {
        self.0.insert("a removal's pin placed late: outside it");
      }
    }
    for (h, m) in &before.marks {
      if m.act != Some(ActMark::Unplaced) {
        continue;
      }
      match after.marks.get(h).and_then(|m| m.act) {
        Some(ActMark::Counts) => self.0.insert("an act's pin placed late: it counts"),
        Some(ActMark::Disowned | ActMark::NoPower) => {
          self.0.insert("an act's pin placed late: it does not")
        }
        _ => false,
      };
    }
  }

  fn see(&mut self, v: &View) {
    let mut put = |what: &'static str, yes: bool| {
      if yes {
        self.0.insert(what);
      }
    };
    put("a fork of the roster", v.roster.forked());
    put("a frozen roster", v.roster.frozen());
    put("pins for the founder alone", v.roster.solo.is_some());
    for (id, m) in &v.roster.members {
      put("a machine in the roster", !m.kind.is_person());
      put(
        "a machine that is not synced content",
        !m.kind.syncs_content(),
      );
      assert!(m.kind.is_person() || (!m.can_act && !v.roster.ever_admin(id)));
      put("a removed member", m.status == Status::Removed);
      put("a departed member", m.status == Status::Departed);
      put("removals made apart", m.cuts.len() > 1);
    }
    for l in v.roster.logs.values() {
      put("a log of two devices", l.devices.len() > 1);
    }
    for m in v.marks.values() {
      put(
        "an act paused by a pin not held",
        m.act == Some(ActMark::Unplaced),
      );
      put("a forked log", m.forked);
      put("a disowned entry", m.disowned);
      put(
        "a withdrawn record",
        matches!(m.content, Content::Withdrawn { .. }),
      );
      put(
        "an erased record",
        matches!(m.content, Content::Erased { .. }),
      );
      put("an act that counts", m.act == Some(ActMark::Counts));
      put("an act with no power", m.act == Some(ActMark::NoPower));
      put("a disowned act", m.act == Some(ActMark::Disowned));
      put("a withdrawal by another", m.act == Some(ActMark::NotAuthor));
    }
    for (h, r) in &v.records {
      let counts = v.marks[h].act == Some(ActMark::Counts);
      put("a restore that counts", counts && r.kind == kind::RESTORE);
      let machine = !v.roster.members[&r.member].kind.is_person();
      put(
        "a machine's erasure, which does not count",
        machine && r.kind == kind::ERASE && v.marks[h].act == Some(ActMark::NoPower),
      );
      put("a machine's record", machine && r.kind == kind::POST);
      // A machine acts for nobody: only its own withdrawals count.
      assert!(!(machine && counts && r.kind != kind::WITHDRAW));
      // A plain member's restore of what the only admin of the head it
      // names hid, refused because that is no longer the only admin.
      let stale = r.kind == kind::RESTORE
        && v.marks[h].act == Some(ActMark::NoPower)
        && r.target.and_then(|w| v.records.get(&w)).is_some_and(|w| {
          w.member != r.member
            && v.marks[&r.target.expect("a target")].act == Some(ActMark::Counts)
            && v
              .roster
              .admins_at(&r.roster)
              .is_some_and(|a| a.len() == 1 && a.contains(&w.member) && !a.contains(&r.member))
        });
      put("a restore refused on a stale head", stale);
      put(
        "the founder's own erasure",
        counts && r.kind == kind::ERASE && Some(r.member) == v.roster.founder,
      );
    }
    for w in v.waiting.values() {
      put("waiting for a roster head", *w == Waiting::Roster);
      put("waiting for a pin", *w == Waiting::Pin);
      put("waiting for an entry", *w == Waiting::Gap);
      put("waiting for a delegation", *w == Waiting::Delegation);
      put("not covered", *w == Waiting::Uncovered);
      put("a later version", *w == Waiting::Version);
    }
    for l in v.roster.logs.values() {
      put("a route kept", l.route.is_some());
    }
    for (h, m) in &v.marks {
      let r = &v.records[h];
      put(
        "an act of a kind not known",
        m.act == Some(ActMark::Unknown) && r.epoch == 0,
      );
      put(
        "an act of another epoch",
        m.act == Some(ActMark::Unknown) && r.epoch != 0,
      );
      put(
        "a record of no class",
        r.class() == stitch_space::KindClass::None,
      );
    }
    for r in v.refused.values() {
      put("outside the pins", *r == Refused::OutsidePins);
      put("a roster going back", *r == Refused::RosterBackwards);
      put("a link that does not hold", *r == Refused::Link);
      put("another space's header", *r == Refused::AnotherSpace);
      put(
        "a seq past the bound, refused",
        *r == Refused::Malformed(stitch_space::HeaderError::Decode(
          stitch_space::envelope::SEQ_PAST_BOUND.into(),
        )),
      );
      put("built on what was refused", *r == Refused::BuildsOnRefused);
      put(
        "an act that names nothing",
        *r == Refused::Malformed(stitch_space::HeaderError::Target),
      );
    }
  }
}

/// Signing is what costs (two signatures a statement, ML-DSA's the slow
/// one): fewer histories, each delivered more ways.
const HISTORIES: u64 = 72;
const ORDERS: usize = 6;

/// How a run delivers and checks.
struct Run {
  histories: std::ops::Range<u64>,
  orders: usize,
  /// Whether a delivery (by its order) comes in batches of one to three
  /// items: many steps, each thing mostly held before or after what it
  /// depends on, in a batch of its own.
  small: fn(usize) -> bool,
  /// Of the shuffled deliveries, how many hold the engine against the
  /// view after every batch (the first three orders always do; the rest
  /// at their end).
  every_step: usize,
}

#[test]
fn any_order_any_batches_and_any_duplicates_give_the_same_view() {
  run(Run {
    histories: 0..HISTORIES,
    orders: ORDERS,
    // As written and backwards in small batches, a shuffle in batches of
    // any size, two shuffles in small ones: each held against the view
    // after every batch. A last shuffle, of any size, at its end.
    small: |order| order != 2 && order != 5,
    every_step: 2,
  });
}

/// The same, longer: more histories, more orders, every batch of one to
/// three items, the engine held against the view after each.
///
/// ```text
/// cargo test -p stitch-space --release --test order -- --ignored
/// ```
#[test]
#[ignore = "minutes: every step of many small batches"]
fn any_order_in_many_small_batches_the_engine_against_the_view_at_every_step() {
  run(Run {
    histories: 0..3 * HISTORIES,
    orders: 8,
    small: |_| true,
    every_step: usize::MAX,
  });
}

fn run(how: Run) {
  let mut reached = Reached::default();
  let mut steps = 0u64;
  let mut work = stitch_space::engine::Work::default();
  for seed in how.histories.clone() {
    let (w, items, wrote) = history(seed);
    reached.0.extend(wrote);
    let expected = Bag::of(&items).view(&w.space);
    sane(&expected);
    reached.see(&expected);
    // What this build does not know changes nothing but the list of it.
    // (One nobody of the space signed is refused, and listed as that.)
    let unread = |s: &Signed| {
      let h = s.hash();
      s.kind().is_none() || expected.roster.newer.contains(&h)
    };
    let known: Vec<Item> = items
      .iter()
      .filter(|i| !matches!(i, Item::S(s) if unread(s)))
      .cloned()
      .collect();
    let mut without = expected.clone();
    without.roster = without.roster.without_unread();
    for i in &items {
      if let Item::S(s) = i
        && unread(s)
      {
        without.roster.rejected.remove(&s.hash());
      }
    }
    assert!(
      Bag::of(&known).view(&w.space) == without,
      "seed {seed}: a statement not known had an effect"
    );
    let mut rng = Rng(seed ^ 0x5eed);
    for order in 0..how.orders {
      let mut delivery: Vec<&Item> = items.iter().collect();
      // Duplicates: some things arrive twice, a few three times.
      for item in &items {
        while rng.chance(12) {
          delivery.push(item);
        }
      }
      match order {
        // As written, and as written backwards (headers before their
        // checkpoints and their statements, children before parents).
        0 => {}
        1 => delivery.reverse(),
        _ => rng.shuffle(&mut delivery),
      }
      // Batches: the view is taken after each, as a node would.
      let mut bag = Bag::default();
      let mut kept = Kept::new(&w.space);
      let mut before = bag.view(&w.space);
      let mut rest = delivery.as_slice();
      while !rest.is_empty() {
        let n = match rng.below(4) {
          _ if (how.small)(order) => 1 + rng.below(3),
          0 => 1,
          1 => rest.len(),
          _ => 1 + rng.below(rest.len()),
        };
        let (batch, after) = rest.split_at(n.min(rest.len()));
        bag.take(batch.iter().copied());
        rest = after;
        steps += 1;
        let what = format!("seed {seed}, order {order}");
        if order >= 3 + how.every_step.min(how.orders) && !rest.is_empty() {
          // Sampled: the engine is fed, and held against the view at the
          // end of the delivery only.
          kept.feed(bag.roster(&w.space), batch.iter().copied());
          continue;
        }
        // After the batch: the view of what was delivered so far, made
        // from scratch, and what the engine keeps of it.
        let v = bag.view(&w.space);
        sane(&v);
        if order >= 3 + how.every_step.min(how.orders) {
          kept.step(&v, batch.iter().copied(), &what);
        } else {
          let changes = kept.step(&v, batch.iter().copied(), &what);
          told(&changes, &before, &v);
        }
        reached.pass(&before, &v);
        before = v;
        if rest.is_empty() {
          assert!(
            before == expected,
            "seed {seed}, order {order}: the view depends on the delivery"
          );
        }
      }
      let w = kept.engine.work();
      // A log's entries are read by the page, of what is held: never in
      // proportion to their seqs (review C1).
      assert!(
        w.pages <= 4 * (w.logs_from_seq + w.logs_whole) + w.entries / 64,
        "seed {seed}, order {order}: pages read for no entries: {w:?}"
      );
      work.pages += w.pages;
      work.batches += w.batches;
      work.logs_from_seq += w.logs_from_seq;
      work.logs_whole += w.logs_whole;
      work.entries += w.entries;
      work.acts += w.acts;
      work.all_space_acts += w.all_space_acts;
    }
  }
  eprintln!(
    "{} histories, {} deliveries, {steps} batches; the engine: {work:?}",
    how.histories.end - how.histories.start,
    (how.histories.end - how.histories.start) as usize * how.orders,
  );
  let all = [
    "a fork of the roster",
    "a frozen roster",
    "pins for the founder alone",
    "a removed member",
    "a machine in the roster",
    "a machine that is not synced content",
    "a machine's erasure, which does not count",
    "a machine's record",
    "a machine admitted while the founder is alone",
    "a machine listed as an admin",
    "a departed member",
    "removals made apart",
    "a log of two devices",
    "an act paused by a pin not held",
    "a restore refused on a stale head",
    "a later version",
    "a statement of a kind or version not known",
    "an act that names nothing",
    "a forked log",
    "a disowned entry",
    "a withdrawn record",
    "an erased record",
    "an act that counts",
    "an act with no power",
    "a disowned act",
    "a withdrawal by another",
    "a restore that counts",
    "the founder's own erasure",
    "waiting for a roster head",
    "waiting for a pin",
    "waiting for an entry",
    "waiting for a delegation",
    "not covered",
    "outside the pins",
    "a roster going back",
    "a link that does not hold",
    "an entry that names what is not before it",
    "a seq far past its log's tip",
    "a seq past the bound",
    "a seq past the bound, refused",
    "a prev above its entry",
    "a header of another space",
    "another space's header",
    "an act of a kind not known",
    "an act of another epoch",
    "a record of no class",
    "built on what was refused",
    "a route",
    "a route kept",
    "a statement two signed",
    // What a delivery passed through, a batch to the next:
    "a removal's pin placed late: within it",
    "a removal's pin placed late: outside it",
    "an act's pin placed late: it counts",
    "an act's pin placed late: it does not",
  ];
  let missing: Vec<_> = all.iter().filter(|x| !reached.0.contains(*x)).collect();
  assert!(missing.is_empty(), "no history reached: {missing:?}");
}

/// The same history read twice is the same view, and a view does not
/// depend on the signature memo.
#[test]
fn a_view_is_a_function_of_what_is_held() {
  for seed in [1, 2, 3, 7] {
    let (w, items, _) = history(seed);
    let bag = Bag::of(&items);
    let fresh =
      stitch_space::view(&w.space, &bag.statements, &bag.headers, &bag.checkpoints).unwrap();
    assert!(fresh == bag.view(&w.space), "seed {seed}");
    // The generator is seeded: the same history, signed afresh (ML-DSA's
    // signatures are hedged), is the same view.
    let (w2, items2, _) = history(seed);
    assert_eq!(w.space, w2.space);
    assert!(fresh == Bag::of(&items2).view(&w2.space), "seed {seed}");
  }
}

// ---- the store, fed the same histories -------------------------------------

use stitch_space::store::Error;
use stitch_space::{Caps, Local, Store};

fn local() -> Local {
  Local {
    secret: Some([0x51; 32]),
    index: None,
  }
}

/// Gives a store what came, and what it would not take before: a store
/// takes nothing it cannot prove yet (a header no checkpoint leads to, a
/// statement of nobody it knows), so those are offered again, as a peer
/// would. What it still does not take.
fn offer(store: &mut Store, items: Vec<Item>) -> Result<Vec<Item>, Error> {
  let (left, _) = store.batch(|t| {
    let mut waiting = items;
    loop {
      let mut left = Vec::new();
      let before = waiting.len();
      for item in waiting {
        let taken = match &item {
          Item::S(s) => {
            let r = t.ingest_statements(std::slice::from_ref(s))?;
            r.dropped == 0
          }
          Item::C(c) => match t.ingest_checkpoint(c) {
            Ok(_) => true,
            Err(Error::Refused(_) | Error::Limit(_)) => false,
            Err(e) => return Err(e),
          },
          Item::H(bytes) => {
            let hash = stitch_space::record_hash(bytes);
            let wanted = t.wanted_headers();
            match wanted.iter().find(|(_, _, h)| *h == hash) {
              Some((m, l, _)) => match t.ingest_headers(*m, *l, std::slice::from_ref(bytes)) {
                Ok(n) => n == 1,
                Err(Error::Refused(_) | Error::Limit(_)) => false,
                Err(e) => return Err(e),
              },
              None => false,
            }
          }
        };
        if !taken {
          left.push(item);
        }
      }
      if left.len() == before || left.is_empty() {
        return Ok(left);
      }
      waiting = left;
    }
  })?;
  Ok(left)
}

/// A store fed a history in shuffled small batches: after every batch
/// its index is what its files make (`audit`: the pure view of the
/// statements, packs and checkpoints on disk). Now and then it is
/// closed and opened, dies (and is opened), or a batch's commit fails
/// (with the process dying, or going on).
fn stores(seeds: std::ops::Range<u64>) {
  let mut events: BTreeSet<&'static str> = BTreeSet::new();
  let mut batches = 0;
  for seed in seeds {
    let (w, items, _) = history(seed);
    let mut rng = Rng(seed ^ 0x570e);
    let mut delivery: Vec<Item> = items.clone();
    for item in &items {
      if rng.chance(8) {
        delivery.push(item.clone());
      }
    }
    if seed % 3 != 0 {
      rng.shuffle(&mut delivery);
    }
    let dir = tempfile::TempDir::new().unwrap();
    let mut store = Store::join_with(dir.path(), w.space, Caps::default(), local()).unwrap();
    let open = |events: &mut BTreeSet<&'static str>| {
      let s = Store::open_with(dir.path(), Caps::default(), local()).unwrap();
      if s.opened().repaired > 0 {
        events.insert("an opening that took in what the index did not know");
      }
      assert!(!s.opened().rebuilt, "seed {seed}: the index was made again");
      s
    };
    let mut left: Vec<Item> = Vec::new();
    let mut rest = delivery.as_slice();
    while !rest.is_empty() {
      let n = (1 + rng.below(4)).min(rest.len());
      let (batch, after) = rest.split_at(n);
      rest = after;
      batches += 1;
      let mut given = std::mem::take(&mut left);
      given.extend(batch.iter().cloned());
      let what = format!("seed {seed}, batch {batches}");
      match rng.below(100) {
        0..=5 => {
          // The commit fails, and the store goes on: nothing of the
          // batch is in it, and the same things are taken when they
          // come again.
          let before = store.view().clone();
          store.fail_commits(1);
          assert!(offer(&mut store, given.clone()).is_err());
          assert!(
            *store.view() == before,
            "{what}: a failed batch left something"
          );
          left = offer(&mut store, given).unwrap();
          events.insert("a commit that failed");
        }
        6..=11 => {
          // The commit fails and the process dies: what the batch
          // wrote is on the disk, and the next opening takes it in.
          store.fail_commits(1);
          assert!(offer(&mut store, given.clone()).is_err());
          store.crash();
          store = open(&mut events);
          assert!(store.audit().unwrap(), "{what}: after a crash");
          left = offer(&mut store, given).unwrap();
          events.insert("a crash before the commit");
        }
        12..=17 => {
          left = offer(&mut store, given).unwrap();
          store.crash();
          store = open(&mut events);
          events.insert("a crash after the commit");
        }
        18..=25 => {
          left = offer(&mut store, given).unwrap();
          drop(store);
          store = open(&mut events);
          assert_eq!(store.opened().verified, 0, "{what}: verified twice");
          events.insert("closed and opened");
        }
        _ => left = offer(&mut store, given).unwrap(),
      }
      assert!(
        store.audit().unwrap(),
        "{what}: the index is not what the files make"
      );
    }
    // What it holds is a function of the files: opened with no index,
    // and with nothing remembered, it is the same.
    let v = store.view().clone();
    assert!(
      !v.records.is_empty() || items.len() < 8,
      "seed {seed}: nothing stands"
    );
    drop(store);
    std::fs::remove_file(dir.path().join("index.sqlite")).unwrap();
    let again = Store::open(dir.path(), Caps::default()).unwrap();
    assert!(
      *again.view() == v,
      "seed {seed}: the index made again is another"
    );
  }
  eprintln!("{batches} batches through stores; {events:?}");
  assert_eq!(events.len(), 5, "{events:?}");
}

#[test]
fn a_store_fed_a_history_is_what_its_files_make_after_every_batch() {
  stores(0..6);
}

/// The same, over every history of the long run.
#[test]
#[ignore = "minutes: with the long run"]
fn stores_fed_every_history() {
  stores(0..3 * HISTORIES);
}
