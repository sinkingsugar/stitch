//! Hybrid post-quantum key exchange (`X25519MLKEM768`) and TLS exporter
//! helpers for the dedicated spaces endpoint (docs/spaces/identity-protocol-memory.md
//! §2.2, §3.2). Built on pure-Rust `ml-kem` + rustls' *ring* provider (no C
//! toolchain, cross-compiles cleanly for iOS and visionOS).

use std::sync::Arc;

use iroh::endpoint::Connection;
use ml_kem::kem::{Decapsulate, Encapsulate, Kem, KeyExport};
use ml_kem::{MlKem768, ml_kem_768};
use rustls::crypto::{
  ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::{Error as TlsError, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroizing;

use crate::{Error, Result};

pub const MLKEM768_ENCAP_KEY_LEN: usize = 1184;
pub const MLKEM768_CIPHERTEXT_LEN: usize = 1088;
pub const X25519_LEN: usize = 32;
const SECRET_LEN: usize = 32;
pub const CLIENT_SHARE_LEN: usize = MLKEM768_ENCAP_KEY_LEN + X25519_LEN;
pub const SERVER_SHARE_LEN: usize = MLKEM768_CIPHERTEXT_LEN + X25519_LEN;

/// The required TLS 1.3 key exchange group for `stitch/space/1` and
/// `stitch/space-join/1`.
pub const REQUIRED_GROUP: NamedGroup = NamedGroup::X25519MLKEM768;

/// The hybrid `X25519MLKEM768` key exchange group.
pub static X25519MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768;

fn x25519() -> &'static dyn SupportedKxGroup {
  rustls::crypto::ring::kx_group::X25519
}

/// Rustls *ring* provider with `X25519MLKEM768` offered first and classical
/// groups retained after it (iroh uses the same provider for relay/lookup TLS).
pub fn crypto_provider() -> CryptoProvider {
  let mut provider = rustls::crypto::ring::default_provider();
  provider.kx_groups.insert(0, X25519MLKEM768);
  provider
}

pub fn shared_crypto_provider() -> Arc<CryptoProvider> {
  Arc::new(crypto_provider())
}

/// The negotiated key exchange group of an iroh QUIC connection.
pub fn negotiated_group(conn: &Connection) -> Option<NamedGroup> {
  conn
    .handshake_data()?
    .downcast::<noq_proto::crypto::rustls::HandshakeData>()
    .ok()?
    .negotiated_key_exchange_group
}

/// Closes and refuses any connection that did not negotiate `X25519MLKEM768`.
pub fn require_hybrid(conn: &Connection) -> Result<()> {
  match negotiated_group(conn) {
    Some(g) if g == REQUIRED_GROUP => Ok(()),
    other => {
      conn.close(3u32.into(), b"hybrid key exchange required");
      Err(Error::Refused(format!(
        "hybrid key exchange required, negotiated {other:?}"
      )))
    }
  }
}

/// RFC 8446 §7.5 TLS exporter bound to `label` and `alpn`.
pub fn export_keying_material(conn: &Connection, label: &[u8], alpn: &[u8]) -> Result<[u8; 64]> {
  let mut out = [0u8; 64];
  conn
    .export_keying_material(&mut out, label, alpn)
    .map_err(|e| Error::Protocol(format!("exporter: {e:?}")))?;
  Ok(out)
}

fn invalid_share() -> TlsError {
  TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)
}

fn check_x25519_secret(secret: &[u8]) -> std::result::Result<(), TlsError> {
  if secret.len() != SECRET_LEN {
    return Err(invalid_share());
  }
  let any = secret.iter().fold(0u8, |acc, b| acc | b);
  if any == 0 {
    return Err(invalid_share());
  }
  Ok(())
}

fn combine(mlkem: &[u8], x25519: &[u8]) -> SharedSecret {
  let mut secret = Vec::with_capacity(2 * SECRET_LEN);
  secret.extend_from_slice(mlkem);
  secret.extend_from_slice(x25519);
  SharedSecret::from(secret)
}

#[derive(Debug)]
struct X25519MlKem768;

impl SupportedKxGroup for X25519MlKem768 {
  fn start(&self) -> std::result::Result<Box<dyn ActiveKeyExchange>, TlsError> {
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

  fn start_and_complete(
    &self,
    client_share: &[u8],
  ) -> std::result::Result<CompletedKeyExchange, TlsError> {
    if client_share.len() != CLIENT_SHARE_LEN {
      return Err(invalid_share());
    }
    let (encap, classical_share) = client_share.split_at(MLKEM768_ENCAP_KEY_LEN);
    let encap =
      ml_kem::Key::<ml_kem_768::EncapsulationKey>::try_from(encap).map_err(|_| invalid_share())?;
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

struct Active {
  decap: ml_kem_768::DecapsulationKey,
  classical: Box<dyn ActiveKeyExchange>,
  pub_key: Vec<u8>,
}

impl ActiveKeyExchange for Active {
  fn complete(self: Box<Self>, server_share: &[u8]) -> std::result::Result<SharedSecret, TlsError> {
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

  fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
    Some((self.classical.group(), self.classical.pub_key()))
  }

  fn complete_hybrid_component(
    self: Box<Self>,
    peer_pub_key: &[u8],
  ) -> std::result::Result<SharedSecret, TlsError> {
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
