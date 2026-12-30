//! The signature primitives of Stitch's identities: a key bundle of
//! Ed25519 and ML-DSA-65 whose two signatures are both required, the
//! hashes naming bundles and statements, and a memo of verifications.
//!
//! Pure Rust, no store and no network: what signs a fleet's statements
//! (`stitch-net`'s `trust`, design §2.6) and a space's (`stitch-space`,
//! design §2.38) is the same bundle format and the same signed message
//! (`"stitch-sig-1" ‖ 0 ‖ domain ‖ 0 ‖ body`), told apart by the domain.

mod cache;
mod keys;

pub use cache::Cache;
pub use keys::{
  DualSignature, Hash, KeyBundle, KeyId, ML_DSA_65_PUBLIC, ML_DSA_65_SIGNATURE, SUITE_1,
  SecretBundle, create_private, same_fingerprint,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("{path}: {source}")]
  Io {
    path: String,
    source: std::io::Error,
  },
  /// Bytes from elsewhere that are not what they should be.
  #[error("protocol: {0}")]
  Protocol(String),
  #[error("{0}")]
  Config(String),
}

pub type Result<T> = std::result::Result<T, Error>;
