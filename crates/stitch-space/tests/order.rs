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

use common::{Bag, Item, Key, LogW, Reissue, World, key};
use stitch_space::statement::Pins;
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
  /// The first bundle: what admins and admissions name.
  key: Key,
  /// The current one: what signs delegations.
  cur: Key,
  id: MemberId,
  seq: u64,
  can_act: bool,
  rotations: u64,
  /// Bundles rotated away from, with the seq of the rotation that did.
  past: Vec<(Key, u64)>,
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
      cur: key(0),
      id: w.founder,
      seq: 0,
      can_act: true,
      rotations: 0,
      past: vec![],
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
    let log = self.w.delegate(self.mems[m].cur, self.mems[m].id, device);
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
    if self.mems.len() >= 6 {
      return None;
    }
    let who = key(self.mems.len());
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
      cur: who,
      id: self.w.id(who),
      seq: 1,
      can_act,
      rotations: 0,
      past: vec![],
      logs: vec![],
    });
    self.new_log(m);
    Some(m)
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
      .filter(|m| !self.admins.contains(m))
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
        let everyone: Vec<usize> = (0..self.mems.len()).collect();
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

  fn rotate(&mut self) {
    let m = self.rng.below(self.mems.len());
    let new = key(6 + self.rng.below(10));
    if new.key_id() == self.mems[m].cur.key_id() {
      return;
    }
    let id = self.mems[m].id;
    // Whoever holds a key the member rotated away from rotates it again,
    // to a bundle of their own: a split.
    if self.rng.chance(30)
      && let Some(&(old, seq)) = self.rng.pick(&self.mems[m].past)
    {
      self.w.rotate(id, old, new, seq);
      self.wrote.insert("an old key rotates again");
      return;
    }
    let pins = self.pins(m);
    let mem = &mut self.mems[m];
    mem.rotations += 1;
    let (prev, seq) = (mem.cur, mem.rotations);
    mem.past.push((prev, seq));
    mem.cur = new;
    self.w.rotate_with(id, prev, new, seq, pins);
    if self.rng.chance(12) {
      // The same key rotates to a second bundle too: two successors, and
      // nothing tells which is the member's.
      let other = key(6 + self.rng.below(10));
      if other.key_id() != new.key_id() && other.key_id() != prev.key_id() {
        let pins = self.pins(m);
        self.w.rotate_with(id, prev, other, seq, pins);
        self.wrote.insert("two successors of one key");
      }
    }
    // The new bundle delegates the logs again, or some of them.
    for li in self.mems[m].logs.clone() {
      if self.rng.chance(70) {
        let log = self.logs[li].clone();
        self.w.redelegate(new, &log, log.device);
      }
    }
  }

  /// Whoever holds a bundle a member rotated away from signs with it: a
  /// revocation, a departure, a delegation of a log the member still
  /// writes to a device of their own, from which they then post, hide
  /// and erase.
  fn old_key_speaks(&mut self) {
    let with_past: Vec<usize> = (0..self.mems.len())
      .filter(|m| !self.mems[*m].past.is_empty() && !self.mems[*m].logs.is_empty())
      .collect();
    let Some(&m) = self.rng.pick(&with_past) else {
      return self.rotate();
    };
    let (old, _) = *self.rng.pick(&self.mems[m].past).expect("a past key");
    let id = self.mems[m].id;
    let li = *self.rng.pick(&self.mems[m].logs).expect("a log");
    match self.rng.below(4) {
      0 => {
        let log = self.logs[li].clone();
        let pin = self.rng.chance(50).then(|| log.writer.tip().map(|t| t.0));
        self.w.revoke(old, &log, pin.flatten());
        self.wrote.insert("an old key revokes");
      }
      1 => {
        let pins = self.pins(m);
        let head = self.head;
        self.w.depart(old, id, head, pins);
        self.wrote.insert("an old key departs");
      }
      _ => {
        let device = key(6 + self.rng.below(10));
        let mut theirs = self.logs[li].clone();
        self.w.redelegate(old, &theirs, device);
        theirs.device = device;
        self.logs.push(theirs);
        self.owner.push(m);
        let stolen = self.logs.len() - 1;
        self.post(stolen);
        if let Some(&(post, _)) = self.rng.pick(&self.posts) {
          let k = if self.rng.chance(50) {
            kind::ERASE
          } else {
            kind::WITHDRAW
          };
          self.act(stolen, k, post);
        }
        self.w.checkpoint(&self.logs[stolen]);
        self.wrote.insert("an old key delegates a log to a device");
      }
    }
  }

  /// A log bound to a second device, which goes on from where the first
  /// is, or from before: a fork between two devices.
  fn second_device(&mut self) {
    let li = self.any_log();
    let m = self.owner[li];
    let device = key(6 + self.rng.below(10));
    let log = self.logs[li].clone();
    self.w.redelegate(self.mems[m].cur, &log, device);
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
      0..=33 => {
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
        self.w.revoke(self.mems[m].cur, &log, pin);
      }
      79..=81 => self.remove(),
      82..=83 => {
        if self.mems.len() > 1 {
          let m = 1 + self.rng.below(self.mems.len() - 1);
          let pins = self.pins(m);
          let (k, id, head) = (self.mems[m].cur, self.mems[m].id, self.head);
          self.w.depart(k, id, head, pins);
        }
      }
      84..=88 => self.change_admins(),
      89..=91 => self.mutual_removal(),
      92..=94 => {
        // `can_act` given or taken by an admission.
        if self.mems.len() > 1 {
          let m = 1 + self.rng.below(self.mems.len() - 1);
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
      95..=96 => self.rotate(),
      97 => self.second_device(),
      98 => self.old_key_speaks(),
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

  /// A member with two devices on one log, a key rotated and then
  /// rotated again by its old holder, a departure whose pin nobody holds.
  fn open_own_word(&mut self) {
    self.admit(true);
    let li = self.log_of(1);
    let post = self.post(li);
    self.act(li, kind::WITHDRAW, post);
    self.w.checkpoint(&self.logs[li]);
    let (id, old, new, thief) = (self.mems[1].id, self.mems[1].cur, key(14), key(15));
    let pins = vec![self.logs[li].pin()];
    self.w.rotate_with(id, old, new, 1, pins);
    self.mems[1].rotations = 1;
    self.mems[1].past.push((old, 1));
    self.mems[1].cur = new;
    self.new_log(1);
    self.post(li);
    match self.rng.below(4) {
      0 => {
        self.w.rotate(id, old, thief, 1);
        self.wrote.insert("an old key rotates again");
      }
      1 | 2 => self.old_key_speaks(),
      _ => {}
    }
    // The member goes on, hiding and naming things, whatever was signed
    // with the old key.
    let li2 = self.log_of(1);
    let more = self.post(li2);
    self.act(li2, kind::WITHDRAW, more);
    self.act(li2, kind::DESIGNATE, post);
    let ghost = self.ghost();
    let log = self.logs[0].clone();
    self.w.revoke(key(0), &log, Some(ghost));
    let own = self.post(0);
    self.act(0, kind::WITHDRAW, own);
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
        if let Some(b) = bad.sig.ed25519.first_mut() {
          *b ^= 1;
        }
        items.push(Item::S(bad));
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
    // In the disputed part of a disputed key, a withdrawal alone may count.
    if m.disowned && r.class().acts() {
      let hides = m.disputed && r.kind == kind::WITHDRAW;
      assert!(m.act == Some(ActMark::Disowned) || hides, "{m:?}");
    }
    assert!(!m.disputed || (m.disowned && v.roster.members[&r.member].key_conflict));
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

/// What the histories reached, so that a generator gone quiet is noticed.
#[derive(Default)]
struct Reached(BTreeSet<&'static str>);

impl Reached {
  fn see(&mut self, v: &View) {
    let mut put = |what: &'static str, yes: bool| {
      if yes {
        self.0.insert(what);
      }
    };
    put("a fork of the roster", v.roster.forked());
    put("a frozen roster", v.roster.frozen());
    put("pins for the founder alone", v.roster.solo.is_some());
    for m in v.roster.members.values() {
      put("a removed member", m.status == Status::Removed);
      put("a departed member", m.status == Status::Departed);
      put("removals made apart", m.cuts.len() > 1);
      put("a disputed key", m.key_conflict);
    }
    for l in v.roster.logs.values() {
      let until = |d: &stitch_space::trust::Device| {
        d.holds
          .iter()
          .any(|h| matches!(h, stitch_space::trust::Hold::Until(_)))
      };
      put(
        "a device held up to a rotation's pins",
        l.devices.iter().any(until),
      );
      put(
        "a replaced key's device on a log the current key delegates",
        l.current && l.devices.iter().any(|d| until(d) && d.holds.len() == 1),
      );
      put("a log of two devices", l.devices.len() > 1);
      put(
        "a log the current key does not delegate",
        !l.current && !l.devices.is_empty(),
      );
    }
    for m in v.marks.values() {
      put(
        "an act paused by a pin not held",
        m.act == Some(ActMark::Unplaced),
      );
      put("a forked log", m.forked);
      put(
        "a withdrawal that counts under a disputed key",
        m.disputed && m.act == Some(ActMark::Counts),
      );
      put(
        "an act of the space that a disputed key stops",
        m.disputed && m.act == Some(ActMark::Disowned),
      );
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
    for r in v.refused.values() {
      put("outside the pins", *r == Refused::OutsidePins);
      put("a roster going back", *r == Refused::RosterBackwards);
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

#[test]
fn any_order_any_batches_and_any_duplicates_give_the_same_view() {
  let mut reached = Reached::default();
  for seed in 0..HISTORIES {
    let (w, items, wrote) = history(seed);
    reached.0.extend(wrote);
    let expected = Bag::of(&items).view(&w.space);
    sane(&expected);
    reached.see(&expected);
    let mut rng = Rng(seed ^ 0x5eed);
    for order in 0..ORDERS {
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
      let mut rest = delivery.as_slice();
      while !rest.is_empty() {
        let n = match rng.below(4) {
          0 => 1,
          1 => rest.len(),
          _ => 1 + rng.below(rest.len()),
        };
        let (batch, after) = rest.split_at(n.min(rest.len()));
        bag.take(batch.iter().copied());
        rest = after;
        // Not every partial view (their number is what costs): the
        // last, and some on the way.
        if rest.is_empty() || rng.chance(25) {
          let v = bag.view(&w.space);
          sane(&v);
          if rest.is_empty() {
            assert!(
              v == expected,
              "seed {seed}, order {order}: the view depends on the delivery"
            );
          }
        }
      }
    }
  }
  let all = [
    "a fork of the roster",
    "a frozen roster",
    "pins for the founder alone",
    "a removed member",
    "a departed member",
    "removals made apart",
    "a disputed key",
    "a device held up to a rotation's pins",
    "a replaced key's device on a log the current key delegates",
    "a withdrawal that counts under a disputed key",
    "an act of the space that a disputed key stops",
    "an old key revokes",
    "an old key departs",
    "an old key rotates again",
    "an old key delegates a log to a device",
    "two successors of one key",
    "a log of two devices",
    "a log the current key does not delegate",
    "an act paused by a pin not held",
    "a restore refused on a stale head",
    "a later version",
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
