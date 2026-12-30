//! What the tests write histories with: a fixed pool of key bundles (key
//! generation and ML-DSA signing are the slow part), a `World` that keeps
//! what the crate's writer (`stitch_space::write`) signs as a list of
//! items, and a `Bag` that holds items in the order they were delivered.
//! A `World` also writes what no honest writer would (a header out of
//! place, a statement by the wrong key): the view is to refuse it.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use stitch_space::engine::{Changes, Engine};
use stitch_space::statement::{
  Admin, Admission, Authority, DeviceReason, ReissuedBatch, ReissuedMember, VERSION,
};
use stitch_space::trust::SpaceRoster;
use stitch_space::{
  Cache, Checkpoint, Hash, Header, Limits, LogId, LogWriter, MemberId, Payload, PayloadRef, Pins,
  RecordHash, SecretBundle, Signed, Signer, SpaceId, View, found, kind, record_hash, view_with,
};

pub type Key = &'static SecretBundle;

/// A member to re-issue: their key, the seq, `can_act`, and the admission
/// carried forward (its authority and seq).
pub type Reissue = (Key, u64, bool, Option<(Hash, u64)>);

/// Sixteen bundles, made once.
pub fn pool() -> &'static [SecretBundle] {
  static POOL: OnceLock<Vec<SecretBundle>> = OnceLock::new();
  POOL.get_or_init(|| {
    (0..16u8)
      .map(|i| SecretBundle::from_seeds(&[i.wrapping_mul(37).wrapping_add(11); 64]))
      .collect()
  })
}

pub fn key(i: usize) -> Key {
  &pool()[i]
}

/// One thing a node receives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
  S(Signed),
  H(Vec<u8>),
  C(Checkpoint),
}

/// What a node holds, in the order it came.
#[derive(Clone, Debug, Default)]
pub struct Bag {
  pub statements: Vec<Signed>,
  pub headers: Vec<Vec<u8>>,
  pub checkpoints: Vec<Checkpoint>,
}

impl Bag {
  pub fn of<'a>(items: impl IntoIterator<Item = &'a Item>) -> Bag {
    let mut b = Bag::default();
    b.take(items);
    b
  }

  pub fn take<'a>(&mut self, items: impl IntoIterator<Item = &'a Item>) {
    for i in items {
      match i {
        Item::S(s) => self.statements.push(s.clone()),
        Item::H(h) => self.headers.push(h.clone()),
        Item::C(c) => self.checkpoints.push(c.clone()),
      }
    }
  }

  /// The view of what is held. Signature checks are remembered across
  /// every view of a test binary: the views are the same without.
  pub fn view(&self, space: &SpaceId) -> View {
    let mut cache = cache();
    view_with(
      space,
      &self.statements,
      &self.headers,
      &self.checkpoints,
      &mut cache,
      &Limits::LOCAL,
    )
    .expect("within the limits")
  }
}

/// The signature checks of a test binary.
pub fn cache() -> std::sync::MutexGuard<'static, Cache> {
  static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
  CACHE
    .get_or_init(|| Mutex::new(Cache::default()))
    .lock()
    .unwrap_or_else(|e| e.into_inner())
}

/// The incremental engine, fed what a bag is fed, to be held against
/// the view made from scratch (the oracle).
pub struct Kept {
  pub engine: Engine,
  pub fed: usize,
}

impl Kept {
  pub fn new(space: &SpaceId) -> Kept {
    Kept {
      engine: Engine::in_memory(*space).expect("an engine"),
      fed: 0,
    }
  }

  /// Gives the engine a batch, with the roster of everything delivered
  /// so far.
  pub fn feed<'a>(
    &mut self,
    roster: SpaceRoster,
    batch: impl IntoIterator<Item = &'a Item>,
  ) -> Changes {
    let mut headers = Vec::new();
    let mut checkpoints = Vec::new();
    for i in batch {
      match i {
        Item::S(_) => {}
        Item::H(h) => headers.push(h.clone()),
        Item::C(c) => checkpoints.push(c.clone()),
      }
    }
    self.fed += 1;
    self
      .engine
      .apply(Some(roster), &headers, &checkpoints, &mut cache())
      .expect("applied")
  }

  /// Holds what the engine keeps against `oracle`: the view of everything
  /// delivered so far, made from scratch.
  pub fn check(&self, oracle: &View, what: &str) {
    let kept = self.engine.view().expect("a view");
    if kept != *oracle {
      panic!("{what}, step {}: {}", self.fed, differ(&kept, oracle));
    }
  }

  /// `feed`, then `check`.
  pub fn step<'a>(
    &mut self,
    oracle: &View,
    batch: impl IntoIterator<Item = &'a Item>,
    what: &str,
  ) -> Changes {
    let changes = self.feed(oracle.roster.clone(), batch);
    self.check(oracle, what);
    changes
  }
}

impl Bag {
  /// The roster of what is held.
  pub fn roster(&self, space: &SpaceId) -> SpaceRoster {
    stitch_space::evaluate_with(space, &self.statements, &mut cache(), &Limits::LOCAL)
      .expect("within the limits")
  }
}

/// Where two views part, briefly.
pub fn differ(kept: &View, oracle: &View) -> String {
  if kept.roster != oracle.roster {
    return "the rosters differ".into();
  }
  let mut out = String::new();
  let keys = |v: &View| -> Vec<RecordHash> {
    let all = v
      .records
      .keys()
      .chain(v.waiting.keys())
      .chain(v.refused.keys());
    all.copied().collect()
  };
  let mut all = keys(kept);
  all.extend(keys(oracle));
  all.sort();
  all.dedup();
  for h in all {
    let of = |v: &View| {
      format!(
        "{:?} {:?} {:?} {:?}",
        v.records.get(&h).map(|r| (r.kind, r.seq)),
        v.marks.get(&h),
        v.waiting.get(&h),
        v.refused.get(&h)
      )
    };
    let (a, b) = (of(kept), of(oracle));
    if a != b && out.len() < 1500 {
      out.push_str(&format!("\n  kept:   {a}\n  oracle: {b}"));
    }
  }
  out
}

/// A log being written, and the device that signs its checkpoints. A
/// clone of it at an earlier tip writes a fork.
#[derive(Clone, Debug)]
pub struct LogW {
  pub member: MemberId,
  pub id: LogId,
  pub device: Key,
  pub writer: LogWriter,
}

impl LogW {
  pub fn has_tip(&self) -> bool {
    self.writer.tip().is_some()
  }

  pub fn tip(&self) -> RecordHash {
    self.writer.tip().expect("an entry").0
  }

  pub fn pin(&self) -> (LogId, RecordHash) {
    (self.id, self.tip())
  }
}

/// A space being written.
pub struct World {
  pub space: SpaceId,
  /// The genesis entry's hash: the first roster head.
  pub genesis: Hash,
  pub founder: MemberId,
  pub items: Vec<Item>,
  pub headers: HashMap<RecordHash, Header>,
  counter: u64,
}

impl World {
  pub fn new(founder: Key) -> World {
    let g = found(founder, "founder", [9; 32], 0);
    let space = SpaceId::of_genesis(g.hash());
    World {
      space,
      genesis: g.hash(),
      founder: MemberId::derive(&space, founder.public()),
      items: vec![Item::S(g)],
      headers: HashMap::new(),
      counter: 0,
    }
  }

  pub fn id(&self, member_key: Key) -> MemberId {
    MemberId::derive(&self.space, member_key.public())
  }

  /// `key` signing as the member it makes.
  pub fn signer(&self, key: Key) -> Signer<'static> {
    Signer::new(self.space, key, 0)
  }

  /// `key` signing as `member`: someone else's, for what must be refused.
  pub fn signer_as(&self, key: Key, member: MemberId) -> Signer<'static> {
    Signer {
      member,
      ..self.signer(key)
    }
  }

  fn fresh(&mut self) -> [u8; 32] {
    self.counter += 1;
    *blake3::hash(&self.counter.to_le_bytes()).as_bytes()
  }

  pub fn push(&mut self, s: Signed) -> Hash {
    let h = s.hash();
    self.items.push(Item::S(s));
    h
  }

  pub fn view(&self) -> View {
    Bag::of(&self.items).view(&self.space)
  }

  /// The view of the items but those at `without` (a range of `items`).
  pub fn view_without(&self, without: std::ops::Range<usize>) -> View {
    let kept = self
      .items
      .iter()
      .enumerate()
      .filter(|(i, _)| !without.contains(i))
      .map(|(_, x)| x);
    Bag::of(kept).view(&self.space)
  }

  pub fn admins(&self, admins: &[Key]) -> Vec<Admin> {
    admins.iter().map(|k| self.signer(k).admin()).collect()
  }

  pub fn authority_body(&self, by: Key, parents: &[Hash], admins: &[Key]) -> Authority {
    self.signer(by).authority(parents, self.admins(admins))
  }

  /// A statement of a kind no build knows yet, as a later one might sign
  /// it: carried, with no effect.
  pub fn unknown(&mut self, kind: u16, by: Key) -> Hash {
    let body = self.fresh().to_vec();
    self.push(Signed::sign_raw(by, kind, body))
  }

  /// A known kind in a version this build does not know.
  pub fn newer_version(&mut self, by: Key) -> Hash {
    let mut body = self.signer(by).delegation(LogId([7; 16]), by.public());
    body.version = VERSION + 1;
    self.push(Signed::sign(by, &body))
  }

  /// A new roster head: `admins` by their keys.
  pub fn authority(&mut self, by: Key, parents: &[Hash], admins: &[Key]) -> Hash {
    self.authority_with(by, parents, admins, |_| {})
  }

  pub fn authority_with(
    &mut self,
    by: Key,
    parents: &[Hash],
    admins: &[Key],
    edit: impl FnOnce(&mut Authority),
  ) -> Hash {
    let mut body = self.authority_body(by, parents, admins);
    edit(&mut body);
    self.push(Signed::sign(by, &body))
  }

  /// A batch re-issuing `members` (carried forward from `source`), and
  /// its hash for an entry's `reissued`.
  pub fn batch(&mut self, members: &[Reissue]) -> Hash {
    let batch = ReissuedBatch {
      version: VERSION,
      space: self.space,
      items: members
        .iter()
        .map(|(k, seq, can_act, source)| ReissuedMember {
          member: self.id(k),
          name: "re".into(),
          initial_bundle: k.public().clone(),
          seq: *seq,
          can_act: *can_act,
          kind: 0,
          roles: 0,
          source: source.map(|(authority, seq)| stitch_space::statement::Source { authority, seq }),
        })
        .collect(),
    };
    self.push(Signed::batch(&batch))
  }

  pub fn admit(&mut self, by: Key, authority: Hash, who: Key, seq: u64, can_act: bool) -> MemberId {
    self.admit_with(by, authority, who, seq, can_act, |_| {});
    self.id(who)
  }

  pub fn admit_with(
    &mut self,
    by: Key,
    authority: Hash,
    who: Key,
    seq: u64,
    can_act: bool,
    edit: impl FnOnce(&mut Admission),
  ) -> Hash {
    let mut body = self
      .signer(by)
      .admission(authority, who.public(), "member", seq, can_act);
    edit(&mut body);
    self.push(Signed::sign(by, &body))
  }

  pub fn remove(&mut self, by: Key, authority: Hash, member: MemberId, pins: Pins) -> Hash {
    let s = self.signer(by);
    self.push(s.sign(&s.removal(authority, member, pins)))
  }

  pub fn depart(&mut self, member_key: Key, member: MemberId, authority: Hash, pins: Pins) -> Hash {
    let s = self.signer_as(member_key, member);
    self.push(s.sign(&s.departure(authority, pins)))
  }

  /// A new log of `member`, delegated by `member_key` to `device`.
  pub fn delegate(&mut self, member_key: Key, member: MemberId, device: Key) -> LogW {
    let mut id = [0u8; 16];
    id.copy_from_slice(&self.fresh()[..16]);
    let log = LogW {
      member,
      id: LogId(id),
      device,
      writer: LogWriter::new(self.space, member, LogId(id)),
    };
    self.redelegate(member_key, &log, device);
    log
  }

  /// A delegation of an existing log, signed by `member_key`, to `device`.
  pub fn redelegate(&mut self, member_key: Key, log: &LogW, device: Key) -> Hash {
    let s = self.signer_as(member_key, log.member);
    self.push(s.sign(&s.delegation(log.id, device.public())))
  }

  pub fn revoke(&mut self, member_key: Key, log: &LogW, pin: Option<RecordHash>) -> Hash {
    let s = self.signer_as(member_key, log.member);
    self.push(s.sign(&s.revocation(self.genesis, log.id, pin, DeviceReason::Lost)))
  }

  /// The same log as `log`, from the entry `at` on: a fork.
  pub fn fork_at(&self, log: &LogW, at: RecordHash) -> LogW {
    LogW {
      writer: LogWriter::resume(at, &self.headers[&at]),
      ..log.clone()
    }
  }

  /// The same log ID with no entry, under another member.
  pub fn log_as(&self, log: &LogW, member: MemberId) -> LogW {
    LogW {
      member,
      writer: LogWriter::new(self.space, member, log.id),
      ..log.clone()
    }
  }

  /// The next entry of `log` as the crate's writer makes it, edited:
  /// written whatever it then is, valid or not. Not yet covered.
  pub fn entry_with(
    &mut self,
    log: &mut LogW,
    roster: Hash,
    kind: u16,
    edit: impl FnOnce(&mut Header),
  ) -> RecordHash {
    let payload = Payload {
      salt: self.fresh(),
      bytes: format!("entry {}", self.counter).into_bytes(),
    };
    let mut header = log.writer.draft(roster, kind, payload.reference());
    edit(&mut header);
    let bytes = header.encode();
    let hash = record_hash(&bytes);
    log.writer = LogWriter::resume(hash, &header);
    self.headers.insert(hash, header);
    self.items.push(Item::H(bytes));
    hash
  }

  pub fn entry(&mut self, log: &mut LogW, roster: Hash, kind: u16) -> RecordHash {
    self.entry_with(log, roster, kind, |_| {})
  }

  /// A contribution, by the crate's writer.
  pub fn post(&mut self, log: &mut LogW, roster: Hash) -> RecordHash {
    let payload = Payload {
      salt: self.fresh(),
      bytes: format!("post {}", self.counter).into_bytes(),
    };
    let w = log
      .writer
      .contribution(roster, kind::POST, payload.reference())
      .expect("a post is written");
    self.headers.insert(w.hash, w.header);
    self.items.push(Item::H(w.bytes));
    w.hash
  }

  /// A withdrawal, an erasure or a restore of `target` (or another act
  /// naming it), by the crate's writer.
  pub fn act(&mut self, log: &mut LogW, roster: Hash, kind: u16, target: RecordHash) -> RecordHash {
    let w = log
      .writer
      .act(roster, kind, target)
      .expect("an act is written");
    self.headers.insert(w.hash, w.header);
    self.items.push(Item::H(w.bytes));
    w.hash
  }

  /// Signs the tip of `log`.
  pub fn checkpoint(&mut self, log: &LogW) {
    self.checkpoint_by(log, log.device);
  }

  pub fn checkpoint_by(&mut self, log: &LogW, device: Key) {
    let c = log.writer.checkpoint(device).expect("an entry");
    self.items.push(Item::C(c));
  }
}

/// No payload reference at all, for a header made by hand.
pub const NO_PAYLOAD: PayloadRef = PayloadRef::EMPTY;
