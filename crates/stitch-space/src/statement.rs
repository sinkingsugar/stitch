//! A space's trust statements (docs/spaces/identity-protocol-memory.md
//! §1.2): postcard bodies, signed by a bundle with both algorithms,
//! self-authenticating wherever they travel. A statement's hash is its
//! body's, so re-signing (ML-DSA's hedged signatures differ each time)
//! does not make another statement. The envelope is peer identity v2's
//! (`stitch-net`'s `trust::Signed`), with a space's own kinds and domains.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use stitch_sig::{DualSignature, Hash, KeyBundle, KeyId, SecretBundle};

use crate::envelope::decode_exact;
use crate::ids::{LogId, MemberId, RecordHash, SpaceId};

/// The largest statement taken, signatures included.
pub const MAX_STATEMENT: usize = 256 << 10;
/// The version every body carries; another is ignored.
pub const VERSION: u32 = 1;
/// What a statement is, to this build. On the wire a kind is a number
/// (`Signed::kind`), so that a kind a later build adds is carried by this
/// one, with no effect, instead of making what holds it unreadable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
  Authority,
  /// A re-issue batch: not signed itself, the authority entry naming its
  /// hash covers it.
  Batch,
  Admission,
  Removal,
  Departure,
  Delegation,
  DeviceRevocation,
  Route,
}

impl Kind {
  /// The number on the wire. Never reused.
  pub const fn code(self) -> u16 {
    match self {
      Kind::Authority => 1,
      Kind::Batch => 2,
      Kind::Admission => 3,
      Kind::Removal => 4,
      Kind::Departure => 5,
      Kind::Delegation => 6,
      Kind::DeviceRevocation => 7,
      Kind::Route => 8,
    }
  }

  /// The kind of a number, if this build knows it.
  pub fn of(code: u16) -> Option<Kind> {
    [
      Kind::Authority,
      Kind::Batch,
      Kind::Admission,
      Kind::Removal,
      Kind::Departure,
      Kind::Delegation,
      Kind::DeviceRevocation,
      Kind::Route,
    ]
    .into_iter()
    .find(|k| k.code() == code)
  }
}

/// A body of a statement.
pub trait Body: Serialize + DeserializeOwned {
  const KIND: Kind;
  fn space(&self) -> SpaceId;
  fn version(&self) -> u32;
}

/// Tip hashes per log. A log named twice keeps what both cover; a log not
/// named keeps nothing.
pub type Pins = Vec<(LogId, RecordHash)>;

/// What a member is: the roster says person or machine (docs/spaces.md
/// §6a), from the first version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MemberKind {
  Person,
  /// A node of the space: a machine the space owns, admitted and removed
  /// by its admins, with a key of its own. It writes contributions under
  /// its own ID. It is never an admin, has no `can_act`, never erases or
  /// restores, is never the other member who accepts an erasure, and its
  /// admission does not end the founder's time alone.
  Node {
    /// Holds a full copy of the space: it is synced content, and whoever
    /// hosts it reads everything.
    storage: bool,
    /// Runs what it is sent: it sees the jobs, not the history. A node
    /// with this role alone must not be synced content.
    compute: bool,
  },
  /// A kind a later build added: to this one a machine with no role (no
  /// power, no content synced to it, and no end of the founder's time
  /// alone).
  Unknown(u8),
}

impl MemberKind {
  pub const STORAGE: u32 = 1;
  pub const COMPUTE: u32 = 2;

  /// The kind of an admission's numbers.
  pub fn of(kind: u8, roles: u32) -> MemberKind {
    match kind {
      0 => MemberKind::Person,
      1 => MemberKind::Node {
        storage: roles & MemberKind::STORAGE != 0,
        compute: roles & MemberKind::COMPUTE != 0,
      },
      k => MemberKind::Unknown(k),
    }
  }

  /// The numbers an admission carries: the kind, and the roles.
  pub fn wire(self) -> (u8, u32) {
    match self {
      MemberKind::Person => (0, 0),
      MemberKind::Node { storage, compute } => (
        1,
        if storage { MemberKind::STORAGE } else { 0 }
          | if compute { MemberKind::COMPUTE } else { 0 },
      ),
      MemberKind::Unknown(k) => (k, 0),
    }
  }

  pub fn is_person(self) -> bool {
    self == MemberKind::Person
  }

  /// Whether the space's content is synced to such a member's devices:
  /// to people, and to machines with the storage role.
  pub fn syncs_content(self) -> bool {
    matches!(
      self,
      MemberKind::Person | MemberKind::Node { storage: true, .. }
    )
  }
}

/// One admin in an authority entry: the member and their key bundle (the
/// one their ID derives from).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Admin {
  pub member: MemberId,
  pub bundle: KeyBundle,
}

/// What newcomers read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Visibility {
  FullHistory,
}

/// What only the genesis carries: the salt that makes the space's ID its
/// own, and the founder's admission (their name; the bundle is the one
/// admin's, the member ID derived from it and the genesis's hash).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Founding {
  pub salt: [u8; 32],
  pub name: String,
}

/// The whole admin set after a change, linked to the head(s) its signer
/// had. The genesis has no parents, one admin (the founder) and a
/// `founding`; its `space` is `SpaceId::UNSET` and its admin's member
/// `MemberId::UNSET`, both being functions of its own hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authority {
  pub version: u32,
  pub space: SpaceId,
  pub parents: Vec<Hash>,
  pub admins: Vec<Admin>,
  pub visibility: Visibility,
  pub founding: Option<Founding>,
  /// The hash of the batch that re-issues the admissions signed by an
  /// admin this entry removes or rotates.
  pub reissued: Option<Hash>,
  /// For each admin this entry drops who stays a member: the tips up to
  /// which their space's acts count (envelope §7, rule 4). A dropped
  /// admin not named here keeps none.
  pub demoted_pins: Vec<(MemberId, Pins)>,
  /// The pins of removed members stated anew: they replace those of every
  /// removal signed under a strict ancestor of this entry.
  pub pin_resolutions: Vec<(MemberId, Pins)>,
  pub endorser: Option<KeyId>,
  pub issued_at: i64,
}

/// The admission a re-issue carries forward: the one first made, by its
/// authority and seq.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Source {
  pub authority: Hash,
  pub seq: u64,
}

/// An admission re-issued by an authority entry: its authority is that
/// entry, its signer the entry's attributor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReissuedMember {
  pub member: MemberId,
  pub name: String,
  pub initial_bundle: KeyBundle,
  pub seq: u64,
  pub can_act: bool,
  /// `MemberKind::wire`: as the admission's.
  pub kind: u8,
  pub roles: u32,
  pub source: Option<Source>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReissuedBatch {
  pub version: u32,
  pub space: SpaceId,
  pub items: Vec<ReissuedMember>,
}

/// Admits a member, or changes whether they may make the space's acts.
/// It can never change a member's key: `member` is derived from
/// `initial_bundle`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Admission {
  pub version: u32,
  pub space: SpaceId,
  pub member: MemberId,
  /// Permanent in the trust plane.
  pub name: String,
  pub initial_bundle: KeyBundle,
  pub seq: u64,
  /// The authority head the signer had.
  pub authority: Hash,
  /// Whether the member may make the space's acts (kinds 96–127). A
  /// machine has none, whatever this says.
  pub can_act: bool,
  /// A person or a machine (`MemberKind::wire`): 0 a person, 1 a node of
  /// the space. As numbers, so that a kind a later build adds is read by
  /// this one, as a machine with no role. `member` is derived with it.
  pub kind: u8,
  /// A machine's roles, as bits (`MemberKind`); bits not known are
  /// ignored. 0 for a person.
  pub roles: u32,
  /// When this lowers `can_act`: the tips up to which the member's acts
  /// count.
  pub demoted_pins: Pins,
  /// On an admission of someone other than the founder: the founder's
  /// tips, up to which an erasure of their own records, made alone, counts.
  pub solo_pins: Pins,
  pub issued_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemovalReason {
  Left,
  Removed,
  Compromised,
}

/// Ends a membership and pins each known log's accepted tip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
  pub version: u32,
  pub space: SpaceId,
  pub member: MemberId,
  pub through_seq: u64,
  pub authority: Hash,
  pub pins: Pins,
  pub reason: RemovalReason,
  pub issued_at: i64,
}

/// A member leaving by their own word, with their own tips.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Departure {
  pub version: u32,
  pub space: SpaceId,
  pub member: MemberId,
  pub through_seq: u64,
  pub authority: Hash,
  pub pins: Pins,
  pub issued_at: i64,
}

/// Binds a log to a device bundle. A log bound to two devices is both's:
/// checkpoints of either count, and where they part it is a fork.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegation {
  pub version: u32,
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  pub device_bundle: KeyBundle,
  pub issued_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceReason {
  Lost,
  Compromised,
  Retired,
}

/// Ends one device's log: entries past `pin` are disowned by their author
/// (none: every entry).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRevocation {
  pub version: u32,
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  pub pin: Option<RecordHash>,
  pub authority: Hash,
  pub reason: DeviceReason,
  pub issued_at: i64,
}

/// Where to dial a log's device, signed by that device's bundle. Grants
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
  pub version: u32,
  pub space: SpaceId,
  pub member: MemberId,
  pub log: LogId,
  pub endpoint: [u8; 32],
  pub seq: u64,
}

macro_rules! body {
  ($t:ty, $kind:expr) => {
    impl Body for $t {
      const KIND: Kind = $kind;
      fn space(&self) -> SpaceId {
        self.space
      }
      fn version(&self) -> u32 {
        self.version
      }
    }
  };
}

body!(Authority, Kind::Authority);
body!(ReissuedBatch, Kind::Batch);
body!(Admission, Kind::Admission);
body!(Removal, Kind::Removal);
body!(Departure, Kind::Departure);
body!(Delegation, Kind::Delegation);
body!(DeviceRevocation, Kind::DeviceRevocation);
body!(Route, Kind::Route);

/// The one domain every statement is signed under: what is signed is
/// `kind ‖ signer ‖ body` (the kind as two little-endian bytes, the
/// signer's key ID), so the number keeps the kinds apart and a build that
/// does not know a kind can still check who signed it.
pub const DOMAIN: &str = "stitch/space-statement/1";
/// The domain of a second signature (an authority entry's), over the same
/// bytes.
pub const ENDORSEMENT: &str = "stitch/space-statement-endorsement/1";

/// A statement as carried: its kind (a number: `Kind::code`), who signed
/// it (beside the kind, outside the body), the body's exact bytes, the
/// signatures (an authority entry's second one too). One of a kind this
/// build does not know decodes all the same, can be checked against its
/// signer, and is kept and passed on exactly as it came.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
  pub kind: u16,
  /// The key ID of the bundle that signed; none only for a re-issue
  /// batch, which the authority entry naming its hash covers.
  pub signer: Option<KeyId>,
  pub body: Vec<u8>,
  pub sig: Option<DualSignature>,
  pub endorsement: Option<DualSignature>,
}

/// The hash of a body of a kind:
/// `blake3::derive_key("stitch space statement 1", kind ‖ body)`, the kind
/// as two little-endian bytes. Of the number and the body alone, so that
/// a build that does not know a kind names its statements as one that
/// does; who signed is not in it (one body signed by two is one
/// statement, with two signatures).
pub fn hash_of(kind: u16, body: &[u8]) -> Hash {
  let mut h = blake3::Hasher::new_derive_key("stitch space statement 1");
  h.update(&kind.to_le_bytes());
  h.update(body);
  Hash(*h.finalize().as_bytes())
}

/// What a signer signs: `kind ‖ signer ‖ body`.
pub fn signed_bytes(kind: u16, signer: &KeyId, body: &[u8]) -> Vec<u8> {
  let mut m = Vec::with_capacity(34 + body.len());
  m.extend_from_slice(&kind.to_le_bytes());
  m.extend_from_slice(&signer.0);
  m.extend_from_slice(body);
  m
}

impl Signed {
  /// Signs `body` with `secret`, as its signer.
  pub fn sign<B: Body>(secret: &SecretBundle, body: &B) -> Signed {
    let bytes = postcard::to_stdvec(body).expect("a statement serializes");
    Signed::sign_raw(secret, B::KIND.code(), bytes)
  }

  /// Signs a body of any kind, as bytes: for a kind this build does not
  /// know the type of.
  pub fn sign_raw(secret: &SecretBundle, kind: u16, body: Vec<u8>) -> Signed {
    let signer = secret.key_id();
    let sig = secret.sign(DOMAIN, &signed_bytes(kind, &signer, &body));
    Signed {
      kind,
      signer: Some(signer),
      body,
      sig: Some(sig),
      endorsement: None,
    }
  }

  /// An authority entry signed by `signer` and endorsed by `endorser`
  /// (whose key ID the body's `endorser` should be).
  pub fn sign_endorsed(signer: &SecretBundle, endorser: &SecretBundle, body: &Authority) -> Signed {
    let mut s = Signed::sign(signer, body);
    let m = signed_bytes(s.kind, &signer.key_id(), &s.body);
    s.endorsement = Some(endorser.sign(ENDORSEMENT, &m));
    s
  }

  /// A re-issue batch, as carried: unsigned (its entry names its hash).
  pub fn batch(batch: &ReissuedBatch) -> Signed {
    Signed {
      kind: Kind::Batch.code(),
      signer: None,
      body: postcard::to_stdvec(batch).expect("a batch serializes"),
      sig: None,
      endorsement: None,
    }
  }

  /// Whether `bundle` is the signer and both its signatures verify.
  pub fn verify(&self, bundle: &KeyBundle, cache: &mut stitch_sig::Cache) -> bool {
    match (&self.signer, &self.sig) {
      (Some(signer), Some(sig)) if *signer == bundle.key_id() => cache.verify(
        bundle,
        DOMAIN,
        &signed_bytes(self.kind, signer, &self.body),
        sig,
      ),
      _ => false,
    }
  }

  /// Its bytes counted against the limits.
  pub fn size(&self) -> usize {
    let of = |s: &Option<DualSignature>| {
      s.as_ref()
        .map_or(0, |e| e.ed25519.len() + e.ml_dsa_65.len())
    };
    self.body.len() + 34 + of(&self.sig) + of(&self.endorsement)
  }

  pub fn hash(&self) -> Hash {
    hash_of(self.kind, &self.body)
  }

  /// Its kind, if this build knows it.
  pub fn kind(&self) -> Option<Kind> {
    Kind::of(self.kind)
  }

  /// The body, if it is of kind `B` and decodes exactly.
  pub fn decode<B: Body>(&self) -> Result<B, String> {
    if self.kind != B::KIND.code() {
      return Err(format!("not a {:?} statement", B::KIND));
    }
    decode_exact(&self.body)
  }

  pub fn to_bytes(&self) -> Vec<u8> {
    postcard::to_stdvec(self).expect("a statement serializes")
  }

  pub fn from_bytes(bytes: &[u8]) -> Result<Signed, String> {
    if bytes.len() > MAX_STATEMENT {
      return Err("statement too large".into());
    }
    decode_exact(bytes)
  }
}

/// A new space: its genesis statement, signed by the founder's member
/// bundle, and what follows from its hash.
pub fn found(founder: &SecretBundle, name: &str, salt: [u8; 32], issued_at: i64) -> Signed {
  Signed::sign(
    founder,
    &Authority {
      version: VERSION,
      space: SpaceId::UNSET,
      parents: vec![],
      admins: vec![Admin {
        member: MemberId::UNSET,
        bundle: founder.public().clone(),
      }],
      visibility: Visibility::FullHistory,
      founding: Some(Founding {
        salt,
        name: name.to_owned(),
      }),
      reissued: None,
      demoted_pins: vec![],
      pin_resolutions: vec![],
      endorser: None,
      issued_at,
    },
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn statements_round_trip_and_hash_their_body() {
    let k = SecretBundle::generate();
    let g = found(&k, "ada", [7; 32], 0);
    let again = found(&k, "ada", [7; 32], 0);
    assert_ne!(g.sig, again.sig, "hedged");
    assert_eq!(g.hash(), again.hash(), "the body's hash");
    assert_ne!(g.hash(), found(&k, "ada", [8; 32], 0).hash(), "the salt");
    let back = Signed::from_bytes(&g.to_bytes()).unwrap();
    assert_eq!(back, g);
    assert!(back.decode::<Authority>().unwrap().founding.is_some());
    assert!(back.decode::<Admission>().is_err());
    let mut trailing = g.clone();
    trailing.body.push(0);
    assert!(trailing.decode::<Authority>().is_err());
    assert_ne!(
      hash_of(Kind::Authority.code(), &g.body),
      hash_of(Kind::Admission.code(), &g.body)
    );
  }

  #[test]
  fn every_kind_signs_alike_and_the_number_keeps_them_apart() {
    let k = SecretBundle::generate();
    let mut cache = stitch_sig::Cache::default();
    let body = vec![1u8, 2, 3];
    let a = Signed::sign_raw(&k, Kind::Removal.code(), body.clone());
    assert!(a.verify(k.public(), &mut cache));
    assert_eq!(a.signer, Some(k.key_id()));
    // The same body and signature under another number, or another
    // signer's name, is not signed.
    let mut other = a.clone();
    other.kind = Kind::Departure.code();
    assert!(!other.verify(k.public(), &mut cache));
    let thief = SecretBundle::generate();
    let mut renamed = a.clone();
    renamed.signer = Some(thief.key_id());
    assert!(!renamed.verify(thief.public(), &mut cache) && !renamed.verify(k.public(), &mut cache));
    // A kind no build knows yet is signed and checked the same way.
    let newer = Signed::sign_raw(&k, 900, body);
    assert!(newer.verify(k.public(), &mut cache));
    assert_ne!(newer.hash(), a.hash());
    assert_ne!(DOMAIN, ENDORSEMENT);
    assert_ne!(DOMAIN, crate::envelope::CHECKPOINT_DOMAIN);
  }
}
