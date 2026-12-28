//! What the tests write histories with: a fixed pool of key bundles (key
//! generation and ML-DSA signing are the slow part), a `World` that signs
//! statements, headers and checkpoints into a list of items, and a `Bag`
//! that holds items in the order they were delivered.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use stitch_space::statement::{
  Admin, Admission, Authority, Delegation, Departure, DeviceReason, DeviceRevocation, KeyRotation,
  ReissuedBatch, ReissuedMember, Removal, RemovalReason, VERSION, Visibility,
};
use stitch_space::{
  Act, Cache, Checkpoint, Hash, Header, Limits, LogId, Logs, MemberId, Payload, Pins, RecordHash,
  SecretBundle, Signed, SpaceId, View, found, kind, record_hash, view_with,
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
  P(Payload),
  C(Checkpoint),
}

/// What a node holds, in the order it came.
#[derive(Clone, Debug, Default)]
pub struct Bag {
  pub statements: Vec<Signed>,
  pub logs: Logs,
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
        Item::H(h) => self.logs.headers.push(h.clone()),
        Item::P(p) => self.logs.payloads.push(p.clone()),
        Item::C(c) => self.checkpoints.push(c.clone()),
      }
    }
  }

  /// The view of what is held. Signature checks are remembered across
  /// every view of a test binary: the views are the same without.
  pub fn view(&self, space: &SpaceId) -> View {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let mut cache = CACHE
      .get_or_init(|| Mutex::new(Cache::default()))
      .lock()
      .unwrap_or_else(|e| e.into_inner());
    view_with(
      space,
      &self.statements,
      &self.logs,
      &self.checkpoints,
      &mut cache,
      &Limits::LOCAL,
    )
    .expect("within the limits")
  }
}

/// A log being written: its member, its device, and the tip to write on.
/// A clone of it at an earlier tip writes a fork.
#[derive(Clone, Debug)]
pub struct LogW {
  pub member: MemberId,
  pub id: LogId,
  pub device: Key,
  pub tip: Option<(RecordHash, u64)>,
}

impl LogW {
  pub fn tip(&self) -> RecordHash {
    self.tip.expect("an entry").0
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

  pub fn authority_body(&self, by: Key, parents: &[Hash], admins: &[Key]) -> Authority {
    Authority {
      version: VERSION,
      space: self.space,
      parents: parents.to_vec(),
      admins: admins
        .iter()
        .map(|k| Admin {
          member: self.id(k),
          bundle: k.public().clone(),
        })
        .collect(),
      visibility: Visibility::FullHistory,
      founding: None,
      reissued: None,
      demoted_pins: vec![],
      pin_resolutions: vec![],
      endorser: None,
      issued_at: 0,
      signer: by.key_id(),
    }
  }

  /// A new roster head: `admins` by their first bundles.
  pub fn authority(&mut self, by: Key, parents: &[Hash], admins: &[Key]) -> Hash {
    let body = self.authority_body(by, parents, admins);
    self.push(Signed::sign(by, &body))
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
          source: source.map(|(authority, seq)| stitch_space::statement::Source { authority, seq }),
        })
        .collect(),
    };
    self.push(Signed::batch(&batch))
  }

  pub fn admission(
    &self,
    by: Key,
    authority: Hash,
    who: Key,
    seq: u64,
    can_act: bool,
  ) -> Admission {
    Admission {
      version: VERSION,
      space: self.space,
      member: self.id(who),
      name: "member".into(),
      initial_bundle: who.public().clone(),
      seq,
      authority,
      can_act,
      demoted_pins: vec![],
      solo_pins: vec![],
      issued_at: 0,
      signer: by.key_id(),
    }
  }

  pub fn admit(&mut self, by: Key, authority: Hash, who: Key, seq: u64, can_act: bool) -> MemberId {
    let body = self.admission(by, authority, who, seq, can_act);
    self.push(Signed::sign(by, &body));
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
    let mut body = self.admission(by, authority, who, seq, can_act);
    edit(&mut body);
    self.push(Signed::sign(by, &body))
  }

  pub fn remove(&mut self, by: Key, authority: Hash, member: MemberId, pins: Pins) -> Hash {
    self.push(Signed::sign(
      by,
      &Removal {
        version: VERSION,
        space: self.space,
        member,
        through_seq: u64::MAX,
        authority,
        pins,
        reason: RemovalReason::Removed,
        issued_at: 0,
        signer: by.key_id(),
      },
    ))
  }

  pub fn depart(&mut self, member_key: Key, member: MemberId, authority: Hash, pins: Pins) -> Hash {
    self.push(Signed::sign(
      member_key,
      &Departure {
        version: VERSION,
        space: self.space,
        member,
        through_seq: u64::MAX,
        authority,
        pins,
        issued_at: 0,
        signer: member_key.key_id(),
      },
    ))
  }

  /// A new log of `member`, delegated by `member_key` to `device`.
  pub fn delegate(&mut self, member_key: Key, member: MemberId, device: Key) -> LogW {
    let mut id = [0u8; 16];
    id.copy_from_slice(&self.fresh()[..16]);
    let log = LogW {
      member,
      id: LogId(id),
      device,
      tip: None,
    };
    self.redelegate(member_key, &log, device);
    log
  }

  /// A delegation of an existing log, signed by `member_key`, to `device`.
  pub fn redelegate(&mut self, member_key: Key, log: &LogW, device: Key) -> Hash {
    self.push(Signed::sign(
      member_key,
      &Delegation {
        version: VERSION,
        space: self.space,
        member: log.member,
        log: log.id,
        device_bundle: device.public().clone(),
        authority: self.genesis,
        seq: 1,
        issued_at: 0,
        signer: member_key.key_id(),
      },
    ))
  }

  pub fn revoke(&mut self, member_key: Key, log: &LogW, pin: Option<RecordHash>) -> Hash {
    self.push(Signed::sign(
      member_key,
      &DeviceRevocation {
        version: VERSION,
        space: self.space,
        member: log.member,
        log: log.id,
        pin,
        authority: self.genesis,
        reason: DeviceReason::Lost,
        issued_at: 0,
        signer: member_key.key_id(),
      },
    ))
  }

  pub fn rotate(&mut self, member: MemberId, prev: Key, new: Key, rotation_seq: u64) -> Hash {
    self.push(Signed::sign_rotation(
      prev,
      new,
      &KeyRotation {
        version: VERSION,
        space: self.space,
        member,
        prev_key: prev.key_id(),
        new_bundle: new.public().clone(),
        rotation_seq,
        authority: self.genesis,
        issued_at: 0,
      },
    ))
  }

  /// The next entry of `log`, with its payload; not yet covered.
  pub fn entry(&mut self, log: &mut LogW, roster: Hash, kind: u16, bytes: Vec<u8>) -> RecordHash {
    self.entry_with(log, roster, kind, bytes, |_| {})
  }

  pub fn entry_with(
    &mut self,
    log: &mut LogW,
    roster: Hash,
    kind: u16,
    bytes: Vec<u8>,
    edit: impl FnOnce(&mut Header),
  ) -> RecordHash {
    let payload = Payload {
      salt: self.fresh(),
      bytes,
    };
    let mut header = Header {
      version: 1,
      space: self.space,
      member: log.member,
      log: log.id,
      seq: log.tip.map_or(0, |(_, s)| s + 1),
      prev: log.tip.map(|(h, _)| h),
      roster,
      after: vec![],
      kind,
      epoch: 0,
      payload: payload.reference(),
    };
    edit(&mut header);
    let bytes = header.encode();
    let hash = record_hash(&bytes);
    log.tip = Some((hash, header.seq));
    self.headers.insert(hash, header);
    self.items.push(Item::H(bytes));
    self.items.push(Item::P(payload));
    hash
  }

  pub fn post(&mut self, log: &mut LogW, roster: Hash) -> RecordHash {
    let text = format!("post {}", self.counter).into_bytes();
    self.entry(log, roster, kind::POST, text)
  }

  /// A withdrawal, an erasure or a restore of `target`.
  pub fn act(&mut self, log: &mut LogW, roster: Hash, kind: u16, target: RecordHash) -> RecordHash {
    self.entry(log, roster, kind, Act { target }.encode())
  }

  /// Signs the tip of `log`.
  pub fn checkpoint(&mut self, log: &LogW) {
    self.checkpoint_by(log, log.device);
  }

  pub fn checkpoint_by(&mut self, log: &LogW, device: Key) {
    let hash = log.tip();
    let c = Checkpoint::sign(device, hash, &self.headers[&hash]);
    self.items.push(Item::C(c));
  }
}
