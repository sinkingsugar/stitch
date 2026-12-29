//! The record envelope (docs/spaces/envelope.md): the header, whose hash
//! is the record's ID; the payload, stored apart under a salted hash; the
//! checkpoint a device signs over the tip of its log; the kinds, whose
//! range says whose word a kind is.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use stitch_sig::{Cache, DualSignature, Hash, KeyBundle, SecretBundle};

use crate::ids::{LogId, MemberId, RecordHash, SpaceId};

/// The only header version.
pub const HEADER_VERSION: u16 = 1;
/// The largest header, in bytes as carried.
pub const MAX_HEADER: usize = 4 << 10;
/// The most heads of other logs a header names.
pub const MAX_AFTER: usize = 32;
/// The largest payload (`bytes`, without the salt).
pub const MAX_PAYLOAD: usize = 64 << 10;
/// The greatest `seq` a header may carry (READINGS.md 54): a log of this
/// many entries cannot be, and a store keeps a seq as a signed number.
pub const MAX_SEQ: u64 = 1 << 62;
/// What `HeaderError::Decode` says of a seq past `MAX_SEQ`.
pub const SEQ_PAST_BOUND: &str = "seq past the bound";
/// The domain of a checkpoint's signatures.
pub const CHECKPOINT_DOMAIN: &str = "stitch/space-checkpoint/1";

const RECORD_CONTEXT: &str = "stitch space record 1";
const PAYLOAD_CONTEXT: &str = "stitch space payload 1";

/// Decodes postcard bytes that must be exactly one value.
pub(crate) fn decode_exact<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
  let (v, rest) = postcard::take_from_bytes(bytes).map_err(|e| e.to_string())?;
  if !rest.is_empty() {
    return Err("trailing bytes".into());
  }
  Ok(v)
}

/// Where a record's payload is: its salted hash and its length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PayloadRef {
  pub hash: [u8; 32],
  pub len: u32,
}

impl PayloadRef {
  /// No payload: what a withdrawal, an erasure and a restore carry.
  /// Length 0 and a zero hash: no salt, nothing stored or fetched.
  pub const EMPTY: PayloadRef = PayloadRef {
    hash: [0; 32],
    len: 0,
  };
}

/// A content record's header (envelope §2). No time, author name or source
/// is here: those are claims, in the payload, and no rule reads them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
  pub version: u16,
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  /// 0, 1, 2, … in this log.
  pub seq: u64,
  /// The entry before; none at 0 only.
  pub prev: Option<RecordHash>,
  /// The roster head (an authority entry) the writer had.
  pub roster: Hash,
  /// Heads of other logs the writer had seen: a claim, at most `MAX_AFTER`.
  pub after: Vec<RecordHash>,
  pub kind: u16,
  /// What an act names: for a withdrawal and an erasure the contribution,
  /// for a restore the withdrawal. These three must have it; a
  /// contribution has none.
  pub target: Option<RecordHash>,
  /// 0 in v1.
  pub epoch: u32,
  pub payload: PayloadRef,
}

/// Why bytes are not a header this build takes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeaderError {
  TooLarge,
  Decode(String),
  Version(u16),
  TooManyAfter,
  /// `prev` is none at 0 only.
  PrevAndSeq,
  /// A contribution with a target; or a withdrawal, an erasure or a
  /// restore without one, or with a payload.
  Target,
}

impl Header {
  /// The bytes to carry. What is hashed is always the bytes carried, never
  /// a re-serialization: keep these with the record.
  pub fn encode(&self) -> Vec<u8> {
    postcard::to_stdvec(self).expect("a header serializes")
  }

  /// The header in `bytes`, if they are one whole header of this version
  /// within the limits, an act naming what it must. Its space, chain and
  /// roster are the view's to judge.
  pub fn decode(bytes: &[u8]) -> Result<Header, HeaderError> {
    if bytes.len() > MAX_HEADER {
      return Err(HeaderError::TooLarge);
    }
    // The version first: a later one may not decode as this one does, and
    // is to wait, not to be refused (envelope §7, rule 1).
    match postcard::take_from_bytes::<u16>(bytes) {
      Ok((HEADER_VERSION, _)) => {}
      Ok((v, _)) => return Err(HeaderError::Version(v)),
      Err(e) => return Err(HeaderError::Decode(e.to_string())),
    }
    let h: Header = decode_exact(bytes).map_err(HeaderError::Decode)?;
    if h.after.len() > MAX_AFTER {
      return Err(HeaderError::TooManyAfter);
    }
    if h.prev.is_none() != (h.seq == 0) {
      return Err(HeaderError::PrevAndSeq);
    }
    // Past the bound it is no header of this version (no variant of its
    // own: the error's variants are part of the crate's API).
    if h.seq > MAX_SEQ {
      return Err(HeaderError::Decode(SEQ_PAST_BOUND.into()));
    }
    let shaped = match h.kind {
      kind::WITHDRAW | kind::ERASE | kind::RESTORE => {
        h.target.is_some() && h.payload == PayloadRef::EMPTY
      }
      _ => h.class() != KindClass::Contribution || h.target.is_none(),
    };
    if !shaped {
      return Err(HeaderError::Target);
    }
    Ok(h)
  }

  pub fn class(&self) -> KindClass {
    KindClass::of(self.kind)
  }
}

/// The ID of the record whose header is exactly `header_bytes`.
pub fn record_hash(header_bytes: &[u8]) -> RecordHash {
  RecordHash(blake3::derive_key(RECORD_CONTEXT, header_bytes))
}

/// A record's content, stored and fetched apart from its header. The salt
/// is random per record, so a header left after an erasure cannot be used
/// to test a guess at what the record said.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Payload {
  pub salt: [u8; 32],
  pub bytes: Vec<u8>,
}

impl Payload {
  /// What a header of epoch 0 names for this payload:
  /// `blake3::derive_key("stitch space payload 1", salt ‖ bytes)` and the
  /// length of `bytes`.
  pub fn reference(&self) -> PayloadRef {
    let mut h = blake3::Hasher::new_derive_key(PAYLOAD_CONTEXT);
    h.update(&self.salt);
    h.update(&self.bytes);
    PayloadRef {
      hash: *h.finalize().as_bytes(),
      len: self.bytes.len() as u32,
    }
  }

  /// Whether this is the payload `r` names, within the size limit.
  pub fn is(&self, r: &PayloadRef) -> bool {
    self.bytes.len() <= MAX_PAYLOAD && self.reference() == *r
  }
}

/// What a checkpoint signs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CheckpointBody {
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  pub seq: u64,
  pub head: RecordHash,
  pub roster: Hash,
}

/// A device's signature over the tip of its log (envelope §4): it proves
/// the head and, through `prev`, everything before it. A header no valid
/// checkpoint covers is not a record.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Checkpoint {
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  /// The head header's.
  pub seq: u64,
  pub head: RecordHash,
  /// The head header's.
  pub roster: Hash,
  pub sig: DualSignature,
}

impl Checkpoint {
  pub fn body(&self) -> CheckpointBody {
    CheckpointBody {
      space: self.space,
      member: self.member,
      log: self.log,
      seq: self.seq,
      head: self.head,
      roster: self.roster,
    }
  }

  fn signed_bytes(body: &CheckpointBody) -> Vec<u8> {
    postcard::to_stdvec(body).expect("a checkpoint serializes")
  }

  /// A checkpoint of the log whose head is `head` (with the ID `hash`),
  /// signed by a device bundle the log is delegated to.
  pub fn sign(device: &SecretBundle, hash: RecordHash, head: &Header) -> Checkpoint {
    Checkpoint::sign_body(
      device,
      &CheckpointBody {
        space: head.space,
        member: head.member,
        log: head.log,
        seq: head.seq,
        head: hash,
        roster: head.roster,
      },
    )
  }

  pub fn sign_body(device: &SecretBundle, body: &CheckpointBody) -> Checkpoint {
    let sig = device.sign(CHECKPOINT_DOMAIN, &Checkpoint::signed_bytes(body));
    Checkpoint {
      space: body.space,
      member: body.member,
      log: body.log,
      seq: body.seq,
      head: body.head,
      roster: body.roster,
      sig,
    }
  }

  /// Both signatures verify under `device`.
  pub fn verify(&self, device: &KeyBundle, cache: &mut Cache) -> bool {
    cache.verify(
      device,
      CHECKPOINT_DOMAIN,
      &Checkpoint::signed_bytes(&self.body()),
      &self.sig,
    )
  }
}

/// The numbers product.md §3 assigns.
pub mod kind {
  pub const POST: u16 = 1;
  pub const ATTEMPT: u16 = 2;
  /// A conversation a member works on in the open: a `Post` with its
  /// title. One that replies to another gives that one a new title.
  pub const THREAD: u16 = 3;
  /// A message of one, which it replies to. `used` names the model when an
  /// agent wrote it, and is empty when a person did.
  pub const MESSAGE: u16 = 4;
  pub const WITHDRAW: u16 = 64;
  pub const PROJECT: u16 = 96;
  pub const DESIGNATE: u16 = 97;
  pub const ERASE: u16 = 98;
  pub const RESTORE: u16 = 99;
}

/// Whose word a kind is, by its range (envelope §5), so a build knows it
/// for a kind it has never seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KindClass {
  /// 1–63: any member's. It says something and changes nothing else.
  Contribution,
  /// 64–95: the author's act on their own record.
  AuthorAct,
  /// 96–127: the space's act, from whom the roster lets.
  SpaceAct,
  /// Anything else: kept so the chain holds, no effect.
  None,
}

impl KindClass {
  pub fn of(kind: u16) -> KindClass {
    match kind {
      1..=63 => KindClass::Contribution,
      64..=95 => KindClass::AuthorAct,
      96..=127 => KindClass::SpaceAct,
      _ => KindClass::None,
    }
  }

  /// An act: it would change something beside itself.
  pub fn acts(self) -> bool {
    matches!(self, KindClass::AuthorAct | KindClass::SpaceAct)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn header() -> Header {
    Header {
      version: HEADER_VERSION,
      space: SpaceId([1; 32]),
      member: MemberId([2; 16]),
      log: LogId([3; 16]),
      seq: 1,
      prev: Some(RecordHash([4; 32])),
      roster: Hash([5; 32]),
      after: vec![RecordHash([6; 32]), RecordHash([7; 32])],
      kind: kind::POST,
      target: None,
      epoch: 0,
      payload: PayloadRef {
        hash: [8; 32],
        len: 9,
      },
    }
  }

  #[test]
  fn a_header_round_trips_and_its_id_is_of_the_bytes_carried() {
    let h = header();
    let bytes = h.encode();
    assert!(bytes.len() < 260, "{}", bytes.len());
    let mut act = h.clone();
    act.kind = kind::WITHDRAW;
    act.target = Some(RecordHash([9; 32]));
    act.payload = PayloadRef::EMPTY;
    assert_eq!(
      act.encode().len(),
      bytes.len() + 32,
      "a target is 32 bytes more"
    );
    assert_eq!(Header::decode(&bytes).unwrap(), h);
    assert_eq!(
      record_hash(&bytes),
      RecordHash(blake3::derive_key("stitch space record 1", &bytes))
    );
    let mut other = h.clone();
    other.seq = 2;
    assert_ne!(record_hash(&other.encode()), record_hash(&bytes));
  }

  #[test]
  fn headers_outside_the_limits_are_not_headers() {
    let h = header();
    let mut trailing = h.encode();
    trailing.push(0);
    assert!(matches!(
      Header::decode(&trailing),
      Err(HeaderError::Decode(_))
    ));
    let mut v = h.clone();
    v.version = 2;
    assert_eq!(Header::decode(&v.encode()), Err(HeaderError::Version(2)));
    // Whatever follows the version of a later format.
    assert_eq!(Header::decode(&[3, 0xff]), Err(HeaderError::Version(3)));
    // A contribution names nothing; a withdrawal, an erasure and a restore
    // name a record and carry no payload; other acts may name one.
    let mut c = h.clone();
    c.target = Some(RecordHash([9; 32]));
    assert_eq!(Header::decode(&c.encode()), Err(HeaderError::Target));
    for k in [kind::WITHDRAW, kind::ERASE, kind::RESTORE] {
      let mut a = h.clone();
      a.kind = k;
      assert_eq!(Header::decode(&a.encode()), Err(HeaderError::Target));
      a.target = Some(RecordHash([9; 32]));
      assert_eq!(Header::decode(&a.encode()), Err(HeaderError::Target));
      a.payload.len = 0;
      assert_eq!(Header::decode(&a.encode()), Err(HeaderError::Target));
      a.payload = PayloadRef::EMPTY;
      assert!(Header::decode(&a.encode()).is_ok());
    }
    for k in [kind::DESIGNATE, kind::PROJECT, 70, 300] {
      let mut a = h.clone();
      a.kind = k;
      assert!(Header::decode(&a.encode()).is_ok());
      a.target = Some(RecordHash([9; 32]));
      assert!(Header::decode(&a.encode()).is_ok());
    }
    let mut many = h.clone();
    many.after = vec![RecordHash([9; 32]); MAX_AFTER + 1];
    assert_eq!(
      Header::decode(&many.encode()),
      Err(HeaderError::TooManyAfter)
    );
    many.after = vec![RecordHash([9; 32]); MAX_AFTER];
    assert!(Header::decode(&many.encode()).is_ok());
    let mut first = h.clone();
    first.seq = 0;
    assert_eq!(
      Header::decode(&first.encode()),
      Err(HeaderError::PrevAndSeq)
    );
    first.prev = None;
    assert!(Header::decode(&first.encode()).is_ok());
    let mut orphan = h.clone();
    orphan.prev = None;
    assert_eq!(
      Header::decode(&orphan.encode()),
      Err(HeaderError::PrevAndSeq)
    );
    assert_eq!(
      Header::decode(&vec![0u8; MAX_HEADER + 1]),
      Err(HeaderError::TooLarge)
    );
  }

  #[test]
  fn a_payload_is_named_by_its_salted_hash() {
    let p = Payload {
      salt: [1; 32],
      bytes: b"what was tried".to_vec(),
    };
    let r = p.reference();
    assert_eq!(r.len, 14);
    let mut m = Vec::from([1u8; 32]);
    m.extend_from_slice(b"what was tried");
    assert_eq!(r.hash, blake3::derive_key("stitch space payload 1", &m));
    assert!(p.is(&r));
    let resalted = Payload {
      salt: [2; 32],
      bytes: p.bytes.clone(),
    };
    assert_ne!(resalted.reference().hash, r.hash);
    assert!(!resalted.is(&r));
    let big = Payload {
      salt: [0; 32],
      bytes: vec![0; MAX_PAYLOAD + 1],
    };
    assert!(!big.is(&big.reference()));
  }

  #[test]
  fn a_checkpoint_needs_both_signatures_of_its_device() {
    let device = SecretBundle::generate();
    let other = SecretBundle::generate();
    let h = header();
    let hash = record_hash(&h.encode());
    let c = Checkpoint::sign(&device, hash, &h);
    let mut cache = Cache::default();
    assert_eq!((c.seq, c.roster, c.head), (h.seq, h.roster, hash));
    assert!(c.verify(device.public(), &mut cache));
    assert!(!c.verify(other.public(), &mut cache));
    let mut moved = c.clone();
    moved.seq += 1;
    assert!(!moved.verify(device.public(), &mut cache));
    let mut half = c.clone();
    half.sig.ml_dsa_65 = Checkpoint::sign(&other, hash, &h).sig.ml_dsa_65;
    assert!(!half.verify(device.public(), &mut cache));
    // Another domain's signature over the same bytes is not a checkpoint's.
    let mut cross = c.clone();
    cross.sig = device.sign(
      "stitch/space-delegation/1",
      &Checkpoint::signed_bytes(&c.body()),
    );
    assert!(!cross.verify(device.public(), &mut cache));
  }

  #[test]
  fn the_range_gives_the_class() {
    use KindClass::*;
    for (k, c) in [
      (0, None),
      (1, Contribution),
      (kind::ATTEMPT, Contribution),
      (63, Contribution),
      (kind::WITHDRAW, AuthorAct),
      (95, AuthorAct),
      (kind::PROJECT, SpaceAct),
      (kind::ERASE, SpaceAct),
      (kind::RESTORE, SpaceAct),
      (127, SpaceAct),
      (128, None),
      (u16::MAX, None),
    ] {
      assert_eq!(KindClass::of(k), c, "{k}");
    }
    assert!(AuthorAct.acts() && SpaceAct.acts() && !Contribution.acts() && !None.acts());
  }
}
