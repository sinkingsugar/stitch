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
/// The domain of an authority entry's second signature: by an admin it
/// lists when its signer is not one, or by the other admin of a frozen
/// roster (a recovery).
pub const AUTHORITY_ENDORSEMENT: &str = "stitch/space-authority-endorsement/1";
/// The domain of a key rotation's second signature, by the new bundle
/// (proof of possession).
///
/// identity-protocol-memory.md §1.2 names no domain for it; a separate one
/// keeps it from being read as the old key's signature.
pub const ROTATION_ENDORSEMENT: &str = "stitch/space-key-rotation-endorsement/1";

/// What a statement is, which is also its signing domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Kind {
  Authority,
  /// A re-issue batch: not signed itself, the authority entry naming its
  /// hash covers it.
  Batch,
  Admission,
  KeyRotation,
  Removal,
  Departure,
  Delegation,
  DeviceRevocation,
  Route,
}

impl Kind {
  pub fn domain(self) -> &'static str {
    match self {
      Kind::Authority => "stitch/space-authority/1",
      Kind::Batch => "stitch/space-reissued/1",
      Kind::Admission => "stitch/space-admission/1",
      Kind::KeyRotation => "stitch/space-key-rotation/1",
      Kind::Removal => "stitch/space-removal/1",
      Kind::Departure => "stitch/space-departure/1",
      Kind::Delegation => "stitch/space-delegation/1",
      Kind::DeviceRevocation => "stitch/space-device-revocation/1",
      Kind::Route => "stitch/space-route/1",
    }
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

/// One admin in an authority entry: the member and the bundle they sign
/// with (a bundle of the member's own key chain).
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
  pub signer: KeyId,
}

impl Authority {
  /// The key the entry's re-issues are attributed to.
  pub fn attributor(&self) -> KeyId {
    self.endorser.unwrap_or(self.signer)
  }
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
  /// Whether the member may make the space's acts (kinds 96–127).
  pub can_act: bool,
  /// When this lowers `can_act`: the tips up to which the member's acts
  /// count.
  pub demoted_pins: Pins,
  /// On an admission of someone other than the founder: the founder's
  /// tips, up to which an erasure of their own records, made alone, counts.
  pub solo_pins: Pins,
  pub issued_at: i64,
  pub signer: KeyId,
}

/// A member's next bundle, signed by the one before and (the endorsement)
/// by the new one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyRotation {
  pub version: u32,
  pub space: SpaceId,
  pub member: MemberId,
  pub prev_key: KeyId,
  pub new_bundle: KeyBundle,
  /// 1 for the first rotation.
  pub rotation_seq: u64,
  /// The tips of the logs the bundle before delegated: on one the new
  /// bundle does not delegate again, entries past its pin are disowned
  /// (a log not named: every entry).
  pub pins: Pins,
  pub authority: Hash,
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
  pub signer: KeyId,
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
  pub signer: KeyId,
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
  pub signer: KeyId,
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
  pub signer: KeyId,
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
body!(KeyRotation, Kind::KeyRotation);
body!(Removal, Kind::Removal);
body!(Departure, Kind::Departure);
body!(Delegation, Kind::Delegation);
body!(DeviceRevocation, Kind::DeviceRevocation);
body!(Route, Kind::Route);

/// A statement as carried: its kind, the body's exact bytes, the
/// signatures (an authority entry's or a key rotation's second one too).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
  pub kind: Kind,
  pub body: Vec<u8>,
  pub sig: DualSignature,
  pub endorsement: Option<DualSignature>,
}

/// The hash of a body of a kind: `blake3(domain ‖ 0 ‖ body)`.
pub fn hash_of(kind: Kind, body: &[u8]) -> Hash {
  let mut h = blake3::Hasher::new();
  h.update(kind.domain().as_bytes());
  h.update(&[0]);
  h.update(body);
  Hash(*h.finalize().as_bytes())
}

impl Signed {
  /// Signs `body` with `secret` (the body's `signer` should be its key ID).
  pub fn sign<B: Body>(secret: &SecretBundle, body: &B) -> Signed {
    let bytes = postcard::to_stdvec(body).expect("a statement serializes");
    let sig = secret.sign(B::KIND.domain(), &bytes);
    Signed {
      kind: B::KIND,
      body: bytes,
      sig,
      endorsement: None,
    }
  }

  /// An authority entry signed by `signer` and endorsed by `endorser`.
  pub fn sign_endorsed(signer: &SecretBundle, endorser: &SecretBundle, body: &Authority) -> Signed {
    let mut s = Signed::sign(signer, body);
    s.endorsement = Some(endorser.sign(AUTHORITY_ENDORSEMENT, &s.body));
    s
  }

  /// A key rotation: signed by the bundle before, endorsed by the new one.
  pub fn sign_rotation(prev: &SecretBundle, new: &SecretBundle, body: &KeyRotation) -> Signed {
    let mut s = Signed::sign(prev, body);
    s.endorsement = Some(new.sign(ROTATION_ENDORSEMENT, &s.body));
    s
  }

  /// A re-issue batch, as carried: unsigned (its entry names its hash).
  pub fn batch(batch: &ReissuedBatch) -> Signed {
    Signed {
      kind: Kind::Batch,
      body: postcard::to_stdvec(batch).expect("a batch serializes"),
      sig: DualSignature {
        ed25519: vec![],
        ml_dsa_65: vec![],
      },
      endorsement: None,
    }
  }

  /// Its bytes counted against the limits.
  pub fn size(&self) -> usize {
    self.body.len()
      + self.sig.ed25519.len()
      + self.sig.ml_dsa_65.len()
      + self
        .endorsement
        .as_ref()
        .map_or(0, |e| e.ed25519.len() + e.ml_dsa_65.len())
  }

  pub fn hash(&self) -> Hash {
    hash_of(self.kind, &self.body)
  }

  /// The body, if it is of kind `B` and decodes exactly.
  pub fn decode<B: Body>(&self) -> Result<B, String> {
    if self.kind != B::KIND {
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
      signer: founder.key_id(),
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
      hash_of(Kind::Authority, &g.body),
      hash_of(Kind::Admission, &g.body)
    );
  }

  #[test]
  fn every_kind_signs_under_its_own_domain() {
    let kinds = [
      Kind::Authority,
      Kind::Batch,
      Kind::Admission,
      Kind::KeyRotation,
      Kind::Removal,
      Kind::Departure,
      Kind::Delegation,
      Kind::DeviceRevocation,
      Kind::Route,
    ];
    let mut domains: Vec<_> = kinds.iter().map(|k| k.domain()).collect();
    domains.extend([
      AUTHORITY_ENDORSEMENT,
      ROTATION_ENDORSEMENT,
      crate::envelope::CHECKPOINT_DOMAIN,
    ]);
    let n = domains.len();
    domains.sort();
    domains.dedup();
    assert_eq!(domains.len(), n);
    assert!(domains.iter().all(|d| d.starts_with("stitch/space-")));
  }
}
