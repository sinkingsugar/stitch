//! A node's identity (design §2.6, Peer identity v2 §1): a stable node ID,
//! and a key bundle of Ed25519 and ML-DSA-65 whose two signatures are both
//! required. The bundle is independent of the iroh key, which stays a
//! routing key. The bundle and its signatures are `stitch-sig`'s, shared
//! with what else signs statements; the node and fleet IDs are here.

use std::fmt;
use std::fs;
use std::path::Path;
use std::str::FromStr;

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use serde::{Deserialize, Serialize};
pub use stitch_sig::{
  DualSignature, Hash, KeyBundle, KeyId, ML_DSA_65_PUBLIC, ML_DSA_65_SIGNATURE, SUITE_1,
  SecretBundle, same_fingerprint,
};

use crate::{Error, Result};

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
  move |source| Error::Io {
    path: path.display().to_string(),
    source,
  }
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
        stitch_sig::create_private(path, format!("{id}\n").as_bytes())?;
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

impl fmt::Display for FleetId {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&HEXLOWER.encode(&self.0))
  }
}

impl FromStr for FleetId {
  type Err = Error;
  fn from_str(s: &str) -> Result<Self> {
    let bytes = HEXLOWER
      .decode(s.trim().as_bytes())
      .map_err(|e| Error::Config(format!("FleetId: {e}")))?;
    Ok(FleetId(bytes.try_into().map_err(|_| {
      Error::Config("FleetId: wrong length".into())
    })?))
  }
}

impl FleetId {
  pub fn generate() -> Self {
    let mut b = [0u8; 16];
    rand::fill(&mut b);
    FleetId(b)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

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
