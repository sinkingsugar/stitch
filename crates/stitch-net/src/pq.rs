//! Hybrid post-quantum key exchange for the node's TLS (design §2.6):
//! `X25519MLKEM768` (IANA `0x11ec`, draft-ietf-tls-ecdhe-mlkem), built from
//! ML-KEM-768 (FIPS 203, the pure-Rust `ml-kem` crate) and *ring*'s X25519,
//! offered first on top of rustls' *ring* provider.
//!
//! Neither *ring* nor rustls' *ring* provider has ML-KEM, and the providers
//! that do bring C (`aws-lc-sys`) into a crate that must cross-compile for
//! iOS and visionOS; hence this group.
//!
//! The wire format, per the draft (ML-KEM part first, unlike
//! `SecP256r1MLKEM768`):
//! - client key share: ML-KEM-768 encapsulation key (1184 bytes) ‖ X25519
//!   public key (32), 1216 bytes;
//! - server key share: ML-KEM-768 ciphertext (1088) ‖ X25519 public key (32),
//!   1120 bytes;
//! - shared secret: ML-KEM shared secret (32) ‖ X25519 shared secret (32).
//!
//! A share of any other length, an encapsulation key that fails FIPS 203's
//! modulus check, and an X25519 share of small order (an all-zero X25519
//! secret) fail the handshake with `PeerMisbehaved::InvalidKeyShare`. A
//! ciphertext is not checked beyond its length: ML-KEM decapsulation rejects
//! implicitly (a wrong ciphertext gives an unrelated secret and the handshake
//! fails at Finished).
//!
//! The group is TLS 1.3 only. As a client, it also lends its X25519 half to
//! the ClientHello as a separate `X25519` share (rustls' hybrid component),
//! so a classical peer picks X25519 without a HelloRetryRequest.

use std::sync::Arc;

use ml_kem::kem::{Decapsulate, Encapsulate, Kem, KeyExport};
use ml_kem::{MlKem768, ml_kem_768};
use rustls::crypto::{
  ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroizing;

/// The ML-KEM-768 encapsulation key's length.
pub const MLKEM768_ENCAP_KEY_LEN: usize = 1184;
/// The ML-KEM-768 ciphertext's length.
pub const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
/// An X25519 public key's length.
pub const X25519_LEN: usize = 32;
/// A shared secret's length, each half.
const SECRET_LEN: usize = 32;
/// The client's key share: encapsulation key ‖ X25519 public key.
pub const CLIENT_SHARE_LEN: usize = MLKEM768_ENCAP_KEY_LEN + X25519_LEN;
/// The server's key share: ciphertext ‖ X25519 public key.
pub const SERVER_SHARE_LEN: usize = MLKEM768_CIPHERTEXT_LEN + X25519_LEN;

/// The hybrid `X25519MLKEM768` key exchange group.
pub static X25519MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768;

/// The classical half: rustls' *ring* X25519, which rejects shares of small
/// order (an all-zero result) itself; checked again here all the same.
fn x25519() -> &'static dyn SupportedKxGroup {
  rustls::crypto::ring::kx_group::X25519
}

/// The node's crypto provider: rustls' *ring* provider with `X25519MLKEM768`
/// first and *ring*'s classical groups (X25519, P-256, P-384) after it. The
/// classical groups stay: the endpoint's provider also serves the TLS of
/// relays and address lookup, which may not speak the hybrid, and nodes of
/// earlier versions only speak X25519.
pub fn crypto_provider() -> CryptoProvider {
  let mut provider = rustls::crypto::ring::default_provider();
  provider.kx_groups.insert(0, X25519MLKEM768);
  provider
}

/// [`crypto_provider`], shared.
pub fn shared_crypto_provider() -> Arc<CryptoProvider> {
  Arc::new(crypto_provider())
}

fn invalid_share() -> Error {
  Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

/// Fails on an all-zero X25519 shared secret (a peer share of small order),
/// without branching on the secret's bytes.
fn check_x25519_secret(secret: &[u8]) -> Result<(), Error> {
  if secret.len() != SECRET_LEN {
    return Err(invalid_share());
  }
  let any = secret.iter().fold(0u8, |acc, b| acc | b);
  if any == 0 {
    return Err(invalid_share());
  }
  Ok(())
}

/// ML-KEM shared secret ‖ X25519 shared secret.
fn combine(mlkem: &[u8], x25519: &[u8]) -> SharedSecret {
  // `SharedSecret` zeroizes its bytes on drop.
  let mut secret = Vec::with_capacity(2 * SECRET_LEN);
  secret.extend_from_slice(mlkem);
  secret.extend_from_slice(x25519);
  SharedSecret::from(secret)
}

#[derive(Debug)]
struct X25519MlKem768;

impl SupportedKxGroup for X25519MlKem768 {
  /// The client's side: a fresh ML-KEM-768 key pair and X25519 key.
  fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
    let classical = x25519().start()?;
    let (decap, encap) = MlKem768::generate_keypair();
    let mut pub_key = Vec::with_capacity(CLIENT_SHARE_LEN);
    pub_key.extend_from_slice(&encap.to_bytes());
    pub_key.extend_from_slice(classical.pub_key());
    debug_assert_eq!(pub_key.len(), CLIENT_SHARE_LEN);
    Ok(Box::new(Active {
      decap,
      classical,
      pub_key,
    }))
  }

  /// The server's side: encapsulates to the client's key and answers its
  /// X25519 share.
  fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
    if client_share.len() != CLIENT_SHARE_LEN {
      return Err(invalid_share());
    }
    let (encap, classical_share) = client_share.split_at(MLKEM768_ENCAP_KEY_LEN);
    let encap =
      ml_kem::Key::<ml_kem_768::EncapsulationKey>::try_from(encap).map_err(|_| invalid_share())?;
    // FIPS 203 §7.2 input check (the modulus check) on decoding.
    let encap = ml_kem_768::EncapsulationKey::new(&encap).map_err(|_| invalid_share())?;

    let classical = x25519().start_and_complete(classical_share)?;
    check_x25519_secret(classical.secret.secret_bytes())?;
    let (ciphertext, mlkem_secret) = encap.encapsulate();
    let mlkem_secret = Zeroizing::new(mlkem_secret);

    let mut pub_key = Vec::with_capacity(SERVER_SHARE_LEN);
    pub_key.extend_from_slice(&ciphertext);
    pub_key.extend_from_slice(&classical.pub_key);
    debug_assert_eq!(pub_key.len(), SERVER_SHARE_LEN);
    Ok(CompletedKeyExchange {
      group: NamedGroup::X25519MLKEM768,
      pub_key,
      secret: combine(&mlkem_secret, classical.secret.secret_bytes()),
    })
  }

  fn name(&self) -> NamedGroup {
    NamedGroup::X25519MLKEM768
  }

  fn usable_for_version(&self, version: ProtocolVersion) -> bool {
    version == ProtocolVersion::TLSv1_3
  }
}

/// The client's key exchange in progress.
struct Active {
  decap: ml_kem_768::DecapsulationKey,
  classical: Box<dyn ActiveKeyExchange>,
  pub_key: Vec<u8>,
}

impl ActiveKeyExchange for Active {
  fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
    if server_share.len() != SERVER_SHARE_LEN {
      return Err(invalid_share());
    }
    let (ciphertext, classical_share) = server_share.split_at(MLKEM768_CIPHERTEXT_LEN);
    let ciphertext =
      ml_kem::Ciphertext::<MlKem768>::try_from(ciphertext).map_err(|_| invalid_share())?;
    let classical = self.classical.complete(classical_share)?;
    check_x25519_secret(classical.secret_bytes())?;
    let mlkem_secret = Zeroizing::new(self.decap.decapsulate(&ciphertext));
    Ok(combine(&mlkem_secret, classical.secret_bytes()))
  }

  /// The X25519 half, offered as a separate `X25519` share too.
  fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
    Some((self.classical.group(), self.classical.pub_key()))
  }

  /// The server chose the separate `X25519` share.
  fn complete_hybrid_component(
    self: Box<Self>,
    peer_pub_key: &[u8],
  ) -> Result<SharedSecret, Error> {
    let secret = self.classical.complete(peer_pub_key)?;
    check_x25519_secret(secret.secret_bytes())?;
    Ok(secret)
  }

  fn pub_key(&self) -> &[u8] {
    &self.pub_key
  }

  fn group(&self) -> NamedGroup {
    NamedGroup::X25519MLKEM768
  }
}

#[cfg(test)]
mod tests;
