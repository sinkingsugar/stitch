//! A node's identity (design §2.6, Peer identity v2 §1): a stable node ID,
//! and a key bundle of Ed25519 and ML-DSA-65 whose two signatures are both
//! required. The bundle is independent of the iroh key, which stays a
//! routing key.

use std::fmt;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::str::FromStr;

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use ed25519_dalek::Signer as _;
use ml_dsa::{B32, EncodedSignature, EncodedVerifyingKey, MlDsa65};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::{Error, Result};

/// ML-DSA-65's public key, in bytes.
pub const ML_DSA_65_PUBLIC: usize = 1952;
/// ML-DSA-65's signature, in bytes.
pub const ML_DSA_65_SIGNATURE: usize = 3309;
/// The only suite so far: Ed25519 and ML-DSA-65.
pub const SUITE_1: u8 = 1;

/// Every signature signs `PREFIX ‖ 0 ‖ domain ‖ 0 ‖ body`; ML-DSA's context
/// string is the domain too.
const PREFIX: &[u8] = b"stitch-sig-1";

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
  move |source| Error::Io {
    path: path.display().to_string(),
    source,
  }
}

/// Writes `bytes` to a new file readable by the owner only.
fn create_private(path: &Path, bytes: &[u8]) -> Result<()> {
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent).map_err(io(parent))?;
  }
  let mut opts = fs::OpenOptions::new();
  opts.write(true).create_new(true);
  #[cfg(unix)]
  std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
  let mut f = opts.open(path).map_err(io(path))?;
  f.write_all(bytes).map_err(io(path))?;
  f.sync_all().map_err(io(path))
}

macro_rules! bytes_id {
  ($name:ident, $len:expr, $doc:literal) => {
    #[doc = $doc]
    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    pub struct $name(pub [u8; $len]);

    impl fmt::Debug for $name {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}({self})", stringify!($name))
      }
    }
  };
}

bytes_id!(
  NodeId,
  16,
  "A node's stable ID: random, made once, never derived from a key."
);
bytes_id!(
  FleetId,
  16,
  "The fleet's ID: random, made with its genesis."
);
bytes_id!(
  KeyId,
  32,
  "A key bundle's ID: `blake3::derive_key(\"stitch key bundle 1\", suite ‖ ed25519 ‖ ml-dsa-65)`."
);
bytes_id!(
  Hash,
  32,
  "A statement's hash: `blake3(domain ‖ 0 ‖ body)`, of its body, whatever signs it."
);

impl KeyId {
  /// What a user compares between two devices (design §7, step 1): the
  /// first 128 bits, 26 upper case base32 characters, in groups of 5 or 6.
  pub fn fingerprint(&self) -> String {
    fingerprint_of(&self.0)
  }
}

impl Hash {
  /// A genesis's fingerprint, read off the seed to pin it by hand.
  pub fn fingerprint(&self) -> String {
    fingerprint_of(&self.0)
  }
}

fn fingerprint_of(bytes: &[u8; 32]) -> String {
  let s = data_encoding::BASE32_NOPAD.encode(&bytes[..16]);
  let mut out = String::new();
  for (i, c) in s.chars().enumerate() {
    if i > 0 && i % 5 == 0 && i < 25 {
      out.push('-');
    }
    out.push(c);
  }
  out
}

/// Fingerprints compare without their dashes, in any case.
pub fn same_fingerprint(a: &str, b: &str) -> bool {
  let norm = |s: &str| {
    s.chars()
      .filter(|c| c.is_ascii_alphanumeric())
      .map(|c| c.to_ascii_uppercase())
      .collect::<String>()
  };
  norm(a) == norm(b) && !norm(a).is_empty()
}

impl NodeId {
  pub fn generate() -> Self {
    let mut b = [0u8; 16];
    rand::fill(&mut b);
    NodeId(b)
  }

  /// Reads the node ID, making it on first use.
  pub fn load_or_create(path: &Path) -> Result<Self> {
    match fs::read_to_string(path) {
      Ok(text) => text.trim().parse(),
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
        let id = NodeId::generate();
        create_private(path, format!("{id}\n").as_bytes())?;
        Ok(id)
      }
      Err(e) => Err(io(path)(e)),
    }
  }
}

/// `nid-` and 26 lower case base32 characters.
impl fmt::Display for NodeId {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "nid-{}",
      BASE32_NOPAD.encode(&self.0).to_ascii_lowercase()
    )
  }
}

impl FromStr for NodeId {
  type Err = Error;
  fn from_str(s: &str) -> Result<Self> {
    let body = s
      .strip_prefix("nid-")
      .ok_or_else(|| Error::Config(format!("`{s}` is not a node ID")))?;
    let bytes = BASE32_NOPAD
      .decode(body.to_ascii_uppercase().as_bytes())
      .map_err(|e| Error::Config(format!("node ID `{s}`: {e}")))?;
    Ok(NodeId(bytes.try_into().map_err(|_| {
      Error::Config(format!("node ID `{s}`: not 16 bytes"))
    })?))
  }
}

macro_rules! hex_display {
  ($name:ident) => {
    impl fmt::Display for $name {
      fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&HEXLOWER.encode(&self.0))
      }
    }

    impl FromStr for $name {
      type Err = Error;
      fn from_str(s: &str) -> Result<Self> {
        let bytes = HEXLOWER
          .decode(s.trim().as_bytes())
          .map_err(|e| Error::Config(format!("{}: {e}", stringify!($name))))?;
        Ok($name(bytes.try_into().map_err(|_| {
          Error::Config(format!("{}: wrong length", stringify!($name)))
        })?))
      }
    }
  };
}

hex_display!(FleetId);
hex_display!(KeyId);
hex_display!(Hash);

impl FleetId {
  pub fn generate() -> Self {
    let mut b = [0u8; 16];
    rand::fill(&mut b);
    FleetId(b)
  }
}

/// The public half of a node's bundle.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyBundle {
  pub suite: u8,
  pub ed25519: [u8; 32],
  /// `ML_DSA_65_PUBLIC` bytes.
  pub ml_dsa_65: Vec<u8>,
}

impl fmt::Debug for KeyBundle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "KeyBundle({})", self.key_id())
  }
}

/// The two signatures of one statement.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DualSignature {
  /// 64 bytes.
  pub ed25519: Vec<u8>,
  /// `ML_DSA_65_SIGNATURE` bytes.
  pub ml_dsa_65: Vec<u8>,
}

impl fmt::Debug for DualSignature {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("DualSignature")
  }
}

fn message(domain: &str, body: &[u8]) -> Vec<u8> {
  let mut m = Vec::with_capacity(PREFIX.len() + domain.len() + body.len() + 2);
  m.extend_from_slice(PREFIX);
  m.push(0);
  m.extend_from_slice(domain.as_bytes());
  m.push(0);
  m.extend_from_slice(body);
  m
}

impl KeyBundle {
  pub fn key_id(&self) -> KeyId {
    let mut h = blake3::Hasher::new_derive_key("stitch key bundle 1");
    h.update(&[self.suite]);
    h.update(&self.ed25519);
    h.update(&self.ml_dsa_65);
    KeyId(*h.finalize().as_bytes())
  }

  /// Well-formed: the suite known and the keys of their sizes.
  pub fn check(&self) -> Result<()> {
    if self.suite != SUITE_1 {
      return Err(Error::Protocol(format!("key suite {}", self.suite)));
    }
    if self.ml_dsa_65.len() != ML_DSA_65_PUBLIC {
      return Err(Error::Protocol("ML-DSA-65 key of the wrong size".into()));
    }
    ed25519_dalek::VerifyingKey::from_bytes(&self.ed25519)
      .map_err(|_| Error::Protocol("not an Ed25519 key".into()))?;
    Ok(())
  }

  /// True only if **both** signatures verify over `domain` and `body`.
  pub fn verify(&self, domain: &str, body: &[u8], sig: &DualSignature) -> bool {
    if self.check().is_err() {
      return false;
    }
    let m = message(domain, body);
    let ed_ok = (|| {
      let vk = ed25519_dalek::VerifyingKey::from_bytes(&self.ed25519).ok()?;
      let s: [u8; 64] = sig.ed25519.as_slice().try_into().ok()?;
      vk.verify_strict(&m, &ed25519_dalek::Signature::from_bytes(&s))
        .ok()
    })()
    .is_some();
    let ml_ok = (|| {
      let enc = EncodedVerifyingKey::<MlDsa65>::try_from(self.ml_dsa_65.as_slice()).ok()?;
      let vk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&enc);
      let es = EncodedSignature::<MlDsa65>::try_from(sig.ml_dsa_65.as_slice()).ok()?;
      let s = ml_dsa::Signature::<MlDsa65>::decode(&es)?;
      vk.verify_with_context(&m, domain.as_bytes(), &s)
        .then_some(())
    })()
    .is_some();
    ed_ok & ml_ok
  }
}

/// The secret half: two 32-byte seeds (Ed25519's, and ML-DSA-65's ξ),
/// 64 bytes on disk.
pub struct SecretBundle {
  ed25519: ed25519_dalek::SigningKey,
  ml_dsa_65: ml_dsa::SigningKey<MlDsa65>,
  public: KeyBundle,
}

impl fmt::Debug for SecretBundle {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "SecretBundle({})", self.public.key_id())
  }
}

impl SecretBundle {
  pub fn generate() -> Self {
    let mut seeds = [0u8; 64];
    rand::fill(&mut seeds);
    let b = SecretBundle::from_seeds(&seeds);
    seeds.zeroize();
    b
  }

  pub fn from_seeds(seeds: &[u8; 64]) -> Self {
    let mut ed = [0u8; 32];
    ed.copy_from_slice(&seeds[..32]);
    let ed25519 = ed25519_dalek::SigningKey::from_bytes(&ed);
    ed.zeroize();
    let mut xi = B32::default();
    xi.copy_from_slice(&seeds[32..]);
    let ml_dsa_65 = ml_dsa::SigningKey::<MlDsa65>::from_seed(&xi);
    xi.zeroize();
    let public = KeyBundle {
      suite: SUITE_1,
      ed25519: ed25519.verifying_key().to_bytes(),
      ml_dsa_65: ml_dsa_65.expanded_key().verifying_key().encode().to_vec(),
    };
    SecretBundle {
      ed25519,
      ml_dsa_65,
      public,
    }
  }

  /// The 64 bytes kept: zeroize what you are given once written.
  pub fn to_seeds(&self) -> [u8; 64] {
    let mut out = [0u8; 64];
    out[..32].copy_from_slice(&self.ed25519.to_bytes());
    out[32..].copy_from_slice(self.ml_dsa_65.as_seed());
    out
  }

  /// Writes the bundle to `path` (owner-only), replacing what is there.
  pub fn save(&self, path: &Path) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut seeds = self.to_seeds();
    let r = create_private(&tmp, &seeds);
    seeds.zeroize();
    r?;
    fs::rename(&tmp, path).map_err(io(path))
  }

  /// Reads the bundle, making it (readable by the owner only) on first use.
  pub fn load_or_create(path: &Path) -> Result<Self> {
    match fs::read(path) {
      Ok(mut bytes) => {
        let seeds: Result<[u8; 64]> = bytes
          .as_slice()
          .try_into()
          .map_err(|_| Error::Config(format!("{}: not a 64-byte bundle", path.display())));
        bytes.zeroize();
        let mut seeds = seeds?;
        let b = SecretBundle::from_seeds(&seeds);
        seeds.zeroize();
        Ok(b)
      }
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
        let b = SecretBundle::generate();
        let mut seeds = b.to_seeds();
        let written = create_private(path, &seeds);
        seeds.zeroize();
        written.map(|()| b)
      }
      Err(e) => Err(io(path)(e)),
    }
  }

  pub fn public(&self) -> &KeyBundle {
    &self.public
  }

  pub fn key_id(&self) -> KeyId {
    self.public.key_id()
  }

  /// Both signatures over `domain` and `body`; ML-DSA hedged (fresh
  /// randomness mixed into each signature), its context the domain.
  pub fn sign(&self, domain: &str, body: &[u8]) -> DualSignature {
    let m = message(domain, body);
    let ed = self.ed25519.sign(&m);
    let ml = self
      .ml_dsa_65
      .expanded_key()
      .sign_randomized(&m, domain.as_bytes(), &mut rand::rng())
      .expect("a domain is under 256 bytes and the system has randomness");
    DualSignature {
      ed25519: ed.to_bytes().to_vec(),
      ml_dsa_65: ml.encode().to_vec(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn both_signatures_are_required() {
    let a = SecretBundle::generate();
    let b = SecretBundle::generate();
    let sig = a.sign("stitch/test/1", b"body");
    assert!(a.public().verify("stitch/test/1", b"body", &sig));
    assert!(!a.public().verify("stitch/test/1", b"other", &sig));
    assert!(!a.public().verify("stitch/test/2", b"body", &sig));
    assert!(!b.public().verify("stitch/test/1", b"body", &sig));
    // A valid Ed25519 signature with a bad ML-DSA one, and the reverse.
    let other = b.sign("stitch/test/1", b"body");
    let mixed = DualSignature {
      ed25519: sig.ed25519.clone(),
      ml_dsa_65: other.ml_dsa_65.clone(),
    };
    assert!(!a.public().verify("stitch/test/1", b"body", &mixed));
    let mixed = DualSignature {
      ed25519: other.ed25519.clone(),
      ml_dsa_65: sig.ml_dsa_65.clone(),
    };
    assert!(!a.public().verify("stitch/test/1", b"body", &mixed));
    // Missing or truncated halves.
    let mut cut = sig.clone();
    cut.ml_dsa_65.truncate(100);
    assert!(!a.public().verify("stitch/test/1", b"body", &cut));
    let mut cut = sig.clone();
    cut.ed25519.clear();
    assert!(!a.public().verify("stitch/test/1", b"body", &cut));
  }

  #[test]
  fn ml_dsa_signing_is_hedged() {
    let a = SecretBundle::generate();
    let s1 = a.sign("stitch/test/1", b"body");
    let s2 = a.sign("stitch/test/1", b"body");
    assert_ne!(s1.ml_dsa_65, s2.ml_dsa_65);
    assert_eq!(s1.ed25519, s2.ed25519);
    assert_eq!(s1.ml_dsa_65.len(), ML_DSA_65_SIGNATURE);
    assert_eq!(a.public().ml_dsa_65.len(), ML_DSA_65_PUBLIC);
  }

  #[test]
  fn the_bundle_is_kept_as_64_bytes_owner_only_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("identity/bundle.key");
    let a = SecretBundle::load_or_create(&path).unwrap();
    let b = SecretBundle::load_or_create(&path).unwrap();
    assert_eq!(a.key_id(), b.key_id());
    assert_eq!(fs::read(&path).unwrap().len(), 64);
    #[cfg(unix)]
    {
      use std::os::unix::fs::PermissionsExt;
      assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
      );
    }
    fs::write(&path, [0u8; 10]).unwrap();
    assert!(SecretBundle::load_or_create(&path).is_err());
  }

  #[test]
  fn node_ids_are_stable_and_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("identity/node-id");
    let a = NodeId::load_or_create(&path).unwrap();
    let b = NodeId::load_or_create(&path).unwrap();
    assert_eq!(a, b);
    let s = a.to_string();
    assert!(s.starts_with("nid-") && s.len() == 30, "{s}");
    assert_eq!(s.parse::<NodeId>().unwrap(), a);
    assert!("nid-abc".parse::<NodeId>().is_err());
    let k = SecretBundle::generate().key_id();
    assert_eq!(k.to_string().parse::<KeyId>().unwrap(), k);
  }
}
