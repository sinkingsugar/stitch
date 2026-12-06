//! Signed statements (design §2.6, Peer identity v2 §2): postcard bodies,
//! signed by a bundle with both algorithms, self-authenticating wherever
//! they travel. A statement's hash is its body's, so re-signing (ML-DSA's
//! hedged signatures differ each time) does not make another statement.

use std::fs;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::keys::{DualSignature, FleetId, Hash, KeyBundle, KeyId, NodeId, SecretBundle};
use crate::{Error, Result};

/// The largest statement taken, signatures included: a re-issue batch
/// (~2 KB a node) is the large one.
pub const MAX_STATEMENT: usize = 256 << 10;
/// The domain of an authority entry's endorsement (its second signature,
/// by an admin it lists, when its signer is not one).
pub const ENDORSEMENT: &str = "stitch/authority-endorsement/1";
/// The version every body carries; another is ignored.
pub const VERSION: u32 = 1;

/// What a statement is, which is also its signing domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Kind {
  Authority,
  Admission,
  Revocation,
  Route,
  Device,
  /// A re-issue batch: not signed itself, the authority entry naming its
  /// hash covers it.
  Batch,
}

impl Kind {
  pub fn domain(self) -> &'static str {
    match self {
      Kind::Authority => "stitch/authority/1",
      Kind::Admission => "stitch/admission/1",
      Kind::Revocation => "stitch/revocation/1",
      Kind::Route => "stitch/route/1",
      Kind::Device => "stitch/device/1",
      Kind::Batch => "stitch/reissued/1",
    }
  }
}

/// A body of a statement.
pub trait Body: Serialize + DeserializeOwned {
  const KIND: Kind;
  fn fleet(&self) -> FleetId;
  fn version(&self) -> u32;
}

/// One admin in an authority entry: the node and its bundle (the bundle, not
/// only its ID, so what the admins sign can be verified from the chain).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Admin {
  pub node: NodeId,
  pub bundle: KeyBundle,
}

/// The admission a re-issue carries forward: the one first enrolled (a
/// carry-forward of a carry-forward names the same root), by its authority
/// and seq (its node and grant are the re-issue's own). A revocation of the
/// source reaches the carry-forward (design §2.6, Peer identity v2 §3)
/// with no intermediate batch needed, as a handshake carries only one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Source {
  pub authority: Hash,
  pub seq: u64,
}

/// An admission re-issued by an authority entry: its authority is that
/// entry, its signer the entry's attributor (the endorser, else the
/// signer), its signature the entry's. `source`: the admission it carries
/// forward (the same node and grant, under an earlier head); `None` is an
/// explicit enrollment (a new bundle).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reissue {
  pub node: NodeId,
  pub name: String,
  pub bundle: KeyBundle,
  pub seq: u64,
  pub legacy_endpoint: Option<[u8; 32]>,
  pub source: Option<Source>,
}

/// The re-issues of one authority entry, which names this batch's hash.
/// A record carries the entry and its batch together; a handshake carries
/// the entries and only the batch that holds the dialer's own admission.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReissuedBatch {
  pub version: u32,
  pub fleet: FleetId,
  pub items: Vec<Reissue>,
}

/// The whole admin set after a change, linked to the head(s) its signer
/// had. The genesis has no parents, its seed as the only admin, and the
/// home workspace's repository ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authority {
  pub version: u32,
  pub fleet: FleetId,
  pub parents: Vec<Hash>,
  pub admins: Vec<Admin>,
  /// The genesis only.
  pub home: Option<String>,
  /// When an admin is removed or rotated: the hash of the batch that
  /// re-issues every node keeping access (design §2.6, Peer identity v2 §6).
  pub reissued: Option<Hash>,
  /// An admin this entry lists who endorses it (a second signature), when
  /// its signer is not one: an admin rotating or removing itself. The
  /// re-issues are the endorser's.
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Admission {
  pub version: u32,
  pub fleet: FleetId,
  pub node: NodeId,
  pub name: String,
  pub bundle: KeyBundle,
  pub seq: u64,
  /// The authority head the signer had.
  pub authority: Hash,
  pub issued_at: i64,
  /// The v1 endpoint ID the node had (the legacy cutoff).
  pub legacy_endpoint: Option<[u8; 32]>,
  pub signer: KeyId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
  Lost,
  Compromised,
  Retired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revocation {
  pub version: u32,
  pub fleet: FleetId,
  pub node: NodeId,
  pub through_seq: u64,
  pub authority: Hash,
  pub reason: Reason,
  pub issued_at: i64,
  pub signer: KeyId,
}

/// Where to dial a node, signed by the node's own current bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
  pub version: u32,
  pub fleet: FleetId,
  pub node: NodeId,
  /// The bundle that signs: the node's current one.
  pub key: KeyId,
  pub endpoint: [u8; 32],
  pub seq: u64,
}

/// A node's X25519 key for pushes and sealed secrets (`device` records,
/// design §2.19), signed by its current bundle so a sandbox cannot swap it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceKey {
  pub version: u32,
  pub fleet: FleetId,
  pub node: NodeId,
  pub key: KeyId,
  pub x25519: [u8; 32],
  pub seq: u64,
}

macro_rules! body {
  ($t:ty, $kind:expr) => {
    impl Body for $t {
      const KIND: Kind = $kind;
      fn fleet(&self) -> FleetId {
        self.fleet
      }
      fn version(&self) -> u32 {
        self.version
      }
    }
  };
}

body!(Authority, Kind::Authority);
body!(Admission, Kind::Admission);
body!(Revocation, Kind::Revocation);
body!(Route, Kind::Route);
body!(DeviceKey, Kind::Device);
body!(ReissuedBatch, Kind::Batch);

/// A statement as carried: its kind, the body's exact bytes, the signatures
/// (an authority entry's endorsement too).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
  pub kind: Kind,
  pub body: Vec<u8>,
  pub sig: DualSignature,
  pub endorsement: Option<DualSignature>,
}

/// The hash of a body of a kind.
pub fn hash_of(kind: Kind, body: &[u8]) -> Hash {
  let mut h = blake3::Hasher::new();
  h.update(kind.domain().as_bytes());
  h.update(&[0]);
  h.update(body);
  Hash(*h.finalize().as_bytes())
}

/// Decodes a body that must be exactly these bytes (nothing after it).
pub fn decode_exact<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
  let (v, rest) =
    postcard::take_from_bytes(bytes).map_err(|e| Error::Protocol(format!("statement: {e}")))?;
  if !rest.is_empty() {
    return Err(Error::Protocol("statement: trailing bytes".into()));
  }
  Ok(v)
}

impl Signed {
  /// Signs `body` with `secret` (the body's `signer` or `key` should be its
  /// key ID: verification looks the bundle up by it).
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

  /// An authority entry signed by `signer` and endorsed by `endorser` (its
  /// `endorser` should be `endorser`'s key ID).
  pub fn sign_endorsed(signer: &SecretBundle, endorser: &SecretBundle, body: &Authority) -> Signed {
    let mut s = Signed::sign(signer, body);
    s.endorsement = Some(endorser.sign(ENDORSEMENT, &s.body));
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

  pub fn verify(&self, bundle: &KeyBundle) -> bool {
    bundle.verify(self.kind.domain(), &self.body, &self.sig)
  }

  /// The body, if it is of kind `B` and decodes exactly.
  pub fn decode<B: Body>(&self) -> Result<B> {
    if self.kind != B::KIND {
      return Err(Error::Protocol(format!("not a {:?} statement", B::KIND)));
    }
    decode_exact(&self.body)
  }

  pub fn to_bytes(&self) -> Vec<u8> {
    postcard::to_stdvec(self).expect("a statement serializes")
  }

  pub fn from_bytes(bytes: &[u8]) -> Result<Signed> {
    if bytes.len() > MAX_STATEMENT {
      return Err(Error::Protocol("statement too large".into()));
    }
    decode_exact(bytes)
  }
}

/// What a node pinned out of band: its fleet and the genesis's hash
/// (`<data>/identity/fleet.toml`, never taken from records).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FleetPin {
  pub fleet: FleetId,
  pub genesis: Hash,
}

#[derive(Serialize, Deserialize)]
struct PinFile {
  fleet: String,
  genesis: String,
}

impl FleetPin {
  /// The pin of a genesis statement (made by this node, or checked against
  /// a ticket's hash).
  pub fn of(genesis: &Signed) -> Result<FleetPin> {
    let body: Authority = genesis.decode()?;
    if !body.parents.is_empty() {
      return Err(Error::Protocol("not a genesis: it has parents".into()));
    }
    Ok(FleetPin {
      fleet: body.fleet,
      genesis: genesis.hash(),
    })
  }

  pub fn load(path: &Path) -> Result<Option<FleetPin>> {
    let text = match fs::read_to_string(path) {
      Ok(t) => t,
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
      Err(source) => {
        return Err(Error::Io {
          path: path.display().to_string(),
          source,
        });
      }
    };
    let f: PinFile =
      toml::from_str(&text).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
    Ok(Some(FleetPin {
      fleet: f.fleet.parse()?,
      genesis: f.genesis.parse()?,
    }))
  }

  pub fn save(&self, path: &Path) -> Result<()> {
    let text = toml::to_string(&PinFile {
      fleet: self.fleet.to_string(),
      genesis: self.genesis.to_string(),
    })
    .map_err(|e| Error::Config(e.to_string()))?;
    let io = |source| Error::Io {
      path: path.display().to_string(),
      source,
    };
    if let Some(parent) = path.parent() {
      fs::create_dir_all(parent).map_err(io)?;
    }
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, text).map_err(io)?;
    fs::rename(&tmp, path).map_err(io)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn statements_round_trip_and_hash_their_body() {
    let seed = SecretBundle::generate();
    let body = Authority {
      version: VERSION,
      fleet: FleetId([1; 16]),
      parents: vec![],
      admins: vec![Admin {
        node: NodeId([2; 16]),
        bundle: seed.public().clone(),
      }],
      home: Some("r-home".into()),
      reissued: None,
      endorser: None,
      issued_at: 0,
      signer: seed.key_id(),
    };
    let a = Signed::sign(&seed, &body);
    let b = Signed::sign(&seed, &body);
    assert_ne!(a.sig, b.sig, "hedged");
    assert_eq!(a.hash(), b.hash(), "the body's hash");
    let back = Signed::from_bytes(&a.to_bytes()).unwrap();
    assert_eq!(back, a);
    assert_eq!(back.decode::<Authority>().unwrap(), body);
    assert!(back.decode::<Admission>().is_err());
    assert!(a.verify(seed.public()));
    let mut trailing = a.clone();
    trailing.body.push(0);
    assert!(trailing.decode::<Authority>().is_err());
    // Another kind with the same bytes is another statement.
    assert_ne!(
      hash_of(Kind::Authority, &a.body),
      hash_of(Kind::Admission, &a.body)
    );
  }

  #[test]
  fn the_pin_is_saved_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("identity/fleet.toml");
    assert_eq!(FleetPin::load(&path).unwrap(), None);
    let pin = FleetPin {
      fleet: FleetId([3; 16]),
      genesis: Hash([4; 32]),
    };
    pin.save(&path).unwrap();
    assert_eq!(FleetPin::load(&path).unwrap(), Some(pin));
  }
}
