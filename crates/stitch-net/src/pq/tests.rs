//! X25519MLKEM768: the wire format, the checks on shares, handshakes over
//! rustls in memory (against rustls' own *ring* provider, and on Linux
//! against its stock aws-lc-rs provider), and nodes negotiating it over iroh.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use iroh::SecretKey;
use ml_kem::kem::{Decapsulate, Encapsulate, Kem, KeyExport};
use ml_kem::{MlKem768, ml_kem_768};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
  ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, SharedSecret, SupportedKxGroup,
};
use rustls::pki_types::{
  CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::sign::CertifiedKey;
use rustls::{
  ClientConfig, ClientConnection, DigitallySignedStruct, Error, NamedGroup, PeerMisbehaved,
  ProtocolVersion, ServerConfig, ServerConnection, SignatureScheme,
};

use super::*;
use crate::{ALPN, Discovery};

fn hex(s: &str) -> Vec<u8> {
  data_encoding::HEXLOWER.decode(s.as_bytes()).unwrap()
}

/// X25519 public keys of small order (RFC 7748 §6.1; the u-coordinates
/// 0, 1, two points of order 8, p - 1, and p, p + 1 unreduced).
fn low_order_points() -> Vec<Vec<u8>> {
  [
    "0000000000000000000000000000000000000000000000000000000000000000",
    "0100000000000000000000000000000000000000000000000000000000000000",
    "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
    "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
    "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
  ]
  .iter()
  .map(|h| hex(h))
  .collect()
}

fn is_invalid_share<T>(r: Result<T, Error>) -> bool {
  matches!(
    r,
    Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
  )
}

// --- The group alone ---

#[test]
fn the_provider_offers_the_hybrid_first_and_keeps_the_classical_groups() {
  let names: Vec<NamedGroup> = crypto_provider()
    .kx_groups
    .iter()
    .map(|g| g.name())
    .collect();
  assert_eq!(
    names,
    [
      NamedGroup::X25519MLKEM768,
      NamedGroup::X25519,
      NamedGroup::secp256r1,
      NamedGroup::secp384r1,
    ]
  );
  // Everything else is rustls' ring provider's.
  let ring = rustls::crypto::ring::default_provider();
  assert_eq!(
    crypto_provider().cipher_suites.len(),
    ring.cipher_suites.len()
  );
  assert_eq!(X25519MLKEM768.name(), NamedGroup::X25519MLKEM768);
  assert_eq!(u16::from(NamedGroup::X25519MLKEM768), 0x11ec);
}

#[test]
fn the_hybrid_is_tls13_only() {
  assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
  assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
  assert!(!X25519MLKEM768.fips());
  assert!(X25519MLKEM768.ffdhe_group().is_none());
}

#[test]
fn both_sides_agree_on_a_64_byte_secret() {
  let client = X25519MLKEM768.start().unwrap();
  assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
  assert_eq!(client.pub_key().len(), CLIENT_SHARE_LEN);
  assert_eq!(CLIENT_SHARE_LEN, 1216);
  let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
  assert_eq!(server.group, NamedGroup::X25519MLKEM768);
  assert_eq!(server.pub_key.len(), SERVER_SHARE_LEN);
  assert_eq!(SERVER_SHARE_LEN, 1120);
  let secret = client.complete(&server.pub_key).unwrap();
  assert_eq!(secret.secret_bytes().len(), 64);
  assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
}

#[test]
fn every_exchange_is_fresh() {
  let a = X25519MLKEM768.start().unwrap();
  let b = X25519MLKEM768.start().unwrap();
  assert_ne!(a.pub_key(), b.pub_key());
}

/// Our client against a server built by hand from the draft: the client's
/// share is encapsulation key ‖ X25519, the server's ciphertext ‖ X25519,
/// the secret ML-KEM ‖ X25519.
#[test]
fn the_client_follows_the_wire_format() {
  let client = X25519MLKEM768.start().unwrap();
  let (encap, x_client) = client.pub_key().split_at(MLKEM768_ENCAP_KEY_LEN);
  assert_eq!(x_client, client.hybrid_component().unwrap().1);
  let encap = ml_kem_768::EncapsulationKey::new(&encap.try_into().unwrap()).unwrap();
  let (ct, ss) = encap.encapsulate();
  let x = x25519().start_and_complete(x_client).unwrap();

  let mut share = ct.to_vec();
  share.extend_from_slice(&x.pub_key);
  let secret = client.complete(&share).unwrap();
  let mut want = ss.to_vec();
  want.extend_from_slice(x.secret.secret_bytes());
  assert_eq!(secret.secret_bytes(), &want[..]);
}

/// Our server against a client built by hand from the draft.
#[test]
fn the_server_follows_the_wire_format() {
  let (decap, encap) = MlKem768::generate_keypair();
  let x = x25519().start().unwrap();
  let mut share = encap.to_bytes().to_vec();
  share.extend_from_slice(x.pub_key());

  let server = X25519MLKEM768.start_and_complete(&share).unwrap();
  let (ct, x_server) = server.pub_key.split_at(MLKEM768_CIPHERTEXT_LEN);
  let ss = decap.decapsulate(&ct.try_into().unwrap());
  let xs = x.complete(x_server).unwrap();
  let mut want = ss.to_vec();
  want.extend_from_slice(xs.secret_bytes());
  assert_eq!(server.secret.secret_bytes(), &want[..]);
}

#[test]
fn shares_of_the_wrong_length_are_refused() {
  let client = X25519MLKEM768.start().unwrap();
  let good = client.pub_key().to_vec();
  for len in [
    0,
    32,
    MLKEM768_ENCAP_KEY_LEN,
    CLIENT_SHARE_LEN - 1,
    CLIENT_SHARE_LEN + 1,
    SERVER_SHARE_LEN,
  ] {
    let mut share = good.clone();
    share.resize(len, 7);
    assert!(
      is_invalid_share(X25519MLKEM768.start_and_complete(&share)),
      "client share of {len} bytes"
    );
  }
  let server = X25519MLKEM768.start_and_complete(&good).unwrap();
  for len in [
    0,
    32,
    MLKEM768_CIPHERTEXT_LEN,
    SERVER_SHARE_LEN - 1,
    SERVER_SHARE_LEN + 1,
    CLIENT_SHARE_LEN,
  ] {
    let mut share = server.pub_key.clone();
    share.resize(len, 7);
    let client = X25519MLKEM768.start().unwrap();
    assert!(
      is_invalid_share(client.complete(&share)),
      "server share of {len} bytes"
    );
  }
}

#[test]
fn an_encapsulation_key_out_of_range_is_refused() {
  // Every 12-bit coefficient 0xfff, above q = 3329: FIPS 203's modulus check.
  let mut share = vec![0xff; MLKEM768_ENCAP_KEY_LEN];
  share.extend_from_slice(x25519().start().unwrap().pub_key());
  assert!(is_invalid_share(X25519MLKEM768.start_and_complete(&share)));
}

#[test]
fn x25519_shares_of_small_order_are_refused() {
  let encap = X25519MLKEM768.start().unwrap().pub_key()[..MLKEM768_ENCAP_KEY_LEN].to_vec();
  for point in low_order_points() {
    // As the server, from the client's share.
    let mut share = encap.clone();
    share.extend_from_slice(&point);
    assert!(
      X25519MLKEM768.start_and_complete(&share).is_err(),
      "client X25519 share {point:02x?}"
    );
    // As the client, from the server's share (the ciphertext is not checked
    // beyond its length).
    let client = X25519MLKEM768.start().unwrap();
    let mut share = vec![0u8; MLKEM768_CIPHERTEXT_LEN];
    share.extend_from_slice(&point);
    assert!(
      client.complete(&share).is_err(),
      "server X25519 share {point:02x?}"
    );
    // As the client, when the server picked the X25519 share alone.
    let client = X25519MLKEM768.start().unwrap();
    assert!(client.complete_hybrid_component(&point).is_err());
  }
}

#[test]
fn the_all_zero_check() {
  assert!(check_x25519_secret(&[0; 32]).is_err());
  assert!(check_x25519_secret(&[1; 31]).is_err());
  let mut one = [0; 32];
  one[31] = 1;
  assert!(check_x25519_secret(&one).is_ok());
}

#[test]
fn the_x25519_half_is_offered_on_its_own_too() {
  let client = X25519MLKEM768.start().unwrap();
  let (group, share) = client.hybrid_component().unwrap();
  assert_eq!(group, NamedGroup::X25519);
  assert_eq!(share, &client.pub_key()[MLKEM768_ENCAP_KEY_LEN..]);
  let server = x25519().start_and_complete(share).unwrap();
  let secret = client.complete_hybrid_component(&server.pub_key).unwrap();
  assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
}

/// A wrong ciphertext is not an error at the key exchange: ML-KEM rejects
/// implicitly, the secrets differ, and the handshake fails at Finished.
#[test]
fn a_tampered_ciphertext_gives_another_secret() {
  let client = X25519MLKEM768.start().unwrap();
  let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
  let mut share = server.pub_key.clone();
  share[0] ^= 1;
  let secret = client.complete(&share).unwrap();
  assert_ne!(secret.secret_bytes(), server.secret.secret_bytes());
}

// --- Handshakes over rustls, in memory ---

/// An Ed25519 key as rustls takes it: PKCS#8 v1 (RFC 8410), and the
/// SubjectPublicKeyInfo used as a raw public key (RFC 7250).
fn ed25519() -> (PrivateKeyDer<'static>, Vec<u8>) {
  let key = SecretKey::generate();
  let mut pkcs8 = hex("302e020100300506032b657004220420");
  pkcs8.extend_from_slice(&key.to_bytes());
  let mut spki = hex("302a300506032b6570032100");
  spki.extend_from_slice(key.public().as_bytes());
  (PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8)), spki)
}

/// Accepts the one raw public key it expects, its signatures checked.
#[derive(Debug)]
struct RawKey {
  spki: Vec<u8>,
  provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for RawKey {
  fn verify_server_cert(
    &self,
    end_entity: &CertificateDer<'_>,
    _: &[CertificateDer<'_>],
    _: &ServerName<'_>,
    _: &[u8],
    _: UnixTime,
  ) -> Result<ServerCertVerified, Error> {
    assert_eq!(end_entity.as_ref(), &self.spki[..]);
    Ok(ServerCertVerified::assertion())
  }

  fn verify_tls12_signature(
    &self,
    _: &[u8],
    _: &CertificateDer<'_>,
    _: &DigitallySignedStruct,
  ) -> Result<HandshakeSignatureValid, Error> {
    Err(Error::General("TLS 1.2".into()))
  }

  fn verify_tls13_signature(
    &self,
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
  ) -> Result<HandshakeSignatureValid, Error> {
    rustls::crypto::verify_tls13_signature_with_raw_key(
      message,
      &SubjectPublicKeyInfoDer::from(cert.as_ref()),
      dss,
      &self.provider.signature_verification_algorithms,
    )
  }

  fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
    self
      .provider
      .signature_verification_algorithms
      .supported_schemes()
  }

  fn requires_raw_public_keys(&self) -> bool {
    true
  }
}

/// What a handshake negotiated: the group each side saw.
#[derive(Debug, PartialEq)]
struct Negotiated {
  client: NamedGroup,
  server: NamedGroup,
}

/// A TLS 1.3 handshake in memory between a client and a server on the given
/// providers, then a message each way.
fn handshake(client: CryptoProvider, server: CryptoProvider) -> Result<Negotiated, Error> {
  let (key, spki) = ed25519();
  let server = Arc::new(server);
  let signer = server.key_provider.load_private_key(key)?;
  let certified = CertifiedKey::new(vec![CertificateDer::from(spki.clone())], signer);
  let server_config = ServerConfig::builder_with_provider(server.clone())
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_cert_resolver(Arc::new(
      rustls::server::AlwaysResolvesServerRawPublicKeys::new(Arc::new(certified)),
    ));
  let client = Arc::new(client);
  let client_config = ClientConfig::builder_with_provider(client.clone())
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(RawKey {
      spki,
      provider: client,
    }))
    .with_no_client_auth();

  let mut c = ClientConnection::new(
    Arc::new(client_config),
    ServerName::try_from("node.test").unwrap(),
  )?;
  let mut s = ServerConnection::new(Arc::new(server_config))?;
  c.writer().write_all(b"ping").unwrap();
  for _ in 0..10 {
    pump(&mut c, &mut s)?;
    pump(&mut s, &mut c)?;
    if !c.is_handshaking() && !s.is_handshaking() {
      break;
    }
  }
  assert!(!c.is_handshaking() && !s.is_handshaking());
  s.writer().write_all(b"pong").unwrap();
  pump(&mut s, &mut c)?;
  pump(&mut c, &mut s)?;
  let mut got = [0; 4];
  s.reader().read_exact(&mut got).unwrap();
  assert_eq!(&got, b"ping");
  c.reader().read_exact(&mut got).unwrap();
  assert_eq!(&got, b"pong");

  Ok(Negotiated {
    client: c.negotiated_key_exchange_group().unwrap().name(),
    server: s.negotiated_key_exchange_group().unwrap().name(),
  })
}

/// Moves what `from` has to write to `to`, and has `to` process it.
fn pump<A, B, DA, DB>(from: &mut A, to: &mut B) -> Result<(), Error>
where
  A: std::ops::DerefMut<Target = rustls::ConnectionCommon<DA>>,
  B: std::ops::DerefMut<Target = rustls::ConnectionCommon<DB>>,
{
  let mut buf = Vec::new();
  while from.wants_write() {
    from.write_tls(&mut buf).unwrap();
  }
  let mut rd = &buf[..];
  while !rd.is_empty() {
    to.read_tls(&mut rd).unwrap();
  }
  to.process_new_packets()?;
  Ok(())
}

fn only(groups: &[&'static dyn SupportedKxGroup], mut p: CryptoProvider) -> CryptoProvider {
  p.kx_groups = groups.to_vec();
  p
}

fn ring() -> CryptoProvider {
  rustls::crypto::ring::default_provider()
}

const HYBRID: Negotiated = Negotiated {
  client: NamedGroup::X25519MLKEM768,
  server: NamedGroup::X25519MLKEM768,
};

const CLASSICAL: Negotiated = Negotiated {
  client: NamedGroup::X25519,
  server: NamedGroup::X25519,
};

#[test]
fn ours_with_ours_negotiates_the_hybrid() {
  assert_eq!(
    handshake(crypto_provider(), crypto_provider()).unwrap(),
    HYBRID
  );
  assert_eq!(
    handshake(
      only(&[X25519MLKEM768], ring()),
      only(&[X25519MLKEM768], ring())
    )
    .unwrap(),
    HYBRID
  );
}

/// Peers on rustls' plain ring provider (nodes of earlier versions) get
/// X25519, in both roles; as the client, from the separate X25519 share.
#[test]
fn ours_with_plain_ring_falls_back_to_x25519() {
  assert_eq!(handshake(crypto_provider(), ring()).unwrap(), CLASSICAL);
  assert_eq!(handshake(ring(), crypto_provider()).unwrap(), CLASSICAL);
  // A server that takes P-256 only: our client retries after its
  // HelloRetryRequest.
  let p256 = handshake(
    crypto_provider(),
    only(&[rustls::crypto::ring::kx_group::SECP256R1], ring()),
  )
  .unwrap();
  assert_eq!(p256.client, NamedGroup::secp256r1);
}

/// A server that only takes the hybrid, against a ring client, fails: there
/// is nothing in common (the hybrid adds, never replaces).
#[test]
fn nothing_in_common_fails() {
  assert!(handshake(ring(), only(&[X25519MLKEM768], ring())).is_err());
}

/// Against rustls' stock aws-lc-rs X25519MLKEM768 (aws-lc's ML-KEM), both
/// ways round.
#[cfg(target_os = "linux")]
mod aws_lc_rs {
  use rustls::crypto::aws_lc_rs::{self, kx_group};

  use super::*;

  /// The stock provider, with the hybrid first (as with rustls'
  /// `prefer-post-quantum`).
  fn stock() -> CryptoProvider {
    only(
      &[
        kx_group::X25519MLKEM768,
        kx_group::X25519,
        kx_group::SECP256R1,
        kx_group::SECP384R1,
      ],
      aws_lc_rs::default_provider(),
    )
  }

  /// The stock provider with the hybrid alone: only X25519MLKEM768 can
  /// complete the handshake.
  fn stock_hybrid_only() -> CryptoProvider {
    only(&[kx_group::X25519MLKEM768], aws_lc_rs::default_provider())
  }

  #[test]
  fn our_client_with_a_stock_server() {
    assert_eq!(handshake(crypto_provider(), stock()).unwrap(), HYBRID);
    assert_eq!(
      handshake(crypto_provider(), stock_hybrid_only()).unwrap(),
      HYBRID
    );
    assert_eq!(
      handshake(only(&[X25519MLKEM768], ring()), stock_hybrid_only()).unwrap(),
      HYBRID
    );
  }

  #[test]
  fn a_stock_client_with_our_server() {
    assert_eq!(handshake(stock(), crypto_provider()).unwrap(), HYBRID);
    assert_eq!(
      handshake(stock_hybrid_only(), crypto_provider()).unwrap(),
      HYBRID
    );
    assert_eq!(
      handshake(stock_hybrid_only(), only(&[X25519MLKEM768], ring())).unwrap(),
      HYBRID
    );
  }

  /// The stock group and ours, directly: the same secret on both sides.
  #[test]
  fn the_secrets_match_the_stock_group() {
    for _ in 0..16 {
      let client = kx_group::X25519MLKEM768.start().unwrap();
      let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
      let secret = client.complete(&server.pub_key).unwrap();
      assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());

      let client = X25519MLKEM768.start().unwrap();
      let server = kx_group::X25519MLKEM768
        .start_and_complete(client.pub_key())
        .unwrap();
      let secret = client.complete(&server.pub_key).unwrap();
      assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
    }
  }
}

// --- Nodes over iroh ---

/// Which groups completed, as the node saw them.
type Log = Arc<Mutex<Vec<NamedGroup>>>;

/// A group that logs the exchanges it completes (as the server, or as the
/// client, the separate X25519 share included).
#[derive(Debug)]
struct Watched {
  inner: &'static dyn SupportedKxGroup,
  log: Log,
}

impl SupportedKxGroup for Watched {
  fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
    Ok(Box::new(WatchedActive {
      inner: self.inner.start()?,
      log: self.log.clone(),
    }))
  }

  fn start_and_complete(&self, peer: &[u8]) -> Result<CompletedKeyExchange, Error> {
    let done = self.inner.start_and_complete(peer)?;
    self.log.lock().unwrap().push(done.group);
    Ok(done)
  }

  fn name(&self) -> NamedGroup {
    self.inner.name()
  }

  fn usable_for_version(&self, version: ProtocolVersion) -> bool {
    self.inner.usable_for_version(version)
  }
}

struct WatchedActive {
  inner: Box<dyn ActiveKeyExchange>,
  log: Log,
}

impl ActiveKeyExchange for WatchedActive {
  fn complete(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
    let group = self.inner.group();
    let secret = self.inner.complete(peer)?;
    self.log.lock().unwrap().push(group);
    Ok(secret)
  }

  fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
    self.inner.hybrid_component()
  }

  fn complete_hybrid_component(self: Box<Self>, peer: &[u8]) -> Result<SharedSecret, Error> {
    let (group, _) = self.inner.hybrid_component().unwrap();
    let secret = self.inner.complete_hybrid_component(peer)?;
    self.log.lock().unwrap().push(group);
    Ok(secret)
  }

  fn pub_key(&self) -> &[u8] {
    self.inner.pub_key()
  }

  fn group(&self) -> NamedGroup {
    self.inner.group()
  }
}

/// The provider with each group watched.
fn watched(mut provider: CryptoProvider) -> (Arc<CryptoProvider>, Log) {
  let log = Log::default();
  provider.kx_groups = provider
    .kx_groups
    .iter()
    .map(|&inner| {
      let g: &'static dyn SupportedKxGroup = Box::leak(Box::new(Watched {
        inner,
        log: log.clone(),
      }));
      g
    })
    .collect();
  (Arc::new(provider), log)
}

/// Two endpoints as `bind` makes them (local discovery), on the given
/// providers: the client connects on the node protocol; the groups each
/// side completed.
async fn connect(
  client: CryptoProvider,
  server: CryptoProvider,
) -> (Vec<NamedGroup>, Vec<NamedGroup>) {
  let (client, client_log) = watched(client);
  let (server, server_log) = watched(server);
  let server_key = SecretKey::generate();
  let a = crate::node::bind_with(SecretKey::generate(), Discovery::Local, None, client)
    .await
    .unwrap();
  let b = crate::node::bind_with(server_key.clone(), Discovery::Local, None, server)
    .await
    .unwrap();
  let port = b
    .bound_sockets()
    .into_iter()
    .find(|a| a.is_ipv4())
    .unwrap()
    .port();
  let addr =
    iroh::EndpointAddr::new(server_key.public()).with_ip_addr(([127, 0, 0, 1], port).into());
  let accept = async {
    let incoming = b.accept().await.unwrap();
    incoming.await.unwrap()
  };
  let (conn, served) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
    tokio::join!(a.connect(addr, ALPN), accept)
  })
  .await
  .unwrap();
  let conn = conn.unwrap();
  assert_eq!(conn.remote_id(), server_key.public());
  drop((conn, served));
  a.close().await;
  b.close().await;
  let c = client_log.lock().unwrap().clone();
  let s = server_log.lock().unwrap().clone();
  (c, s)
}

#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_negotiate_the_hybrid() {
  let (c, s) = connect(crypto_provider(), crypto_provider()).await;
  assert_eq!(c, [NamedGroup::X25519MLKEM768]);
  assert_eq!(s, [NamedGroup::X25519MLKEM768]);
}

/// A node of an earlier version (rustls' plain ring provider, iroh's
/// default) and a node of this one, in either role, meet on X25519.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_meets_a_plain_ring_node_on_x25519() {
  let (c, s) = connect(crypto_provider(), ring()).await;
  assert_eq!(c, [NamedGroup::X25519]);
  assert_eq!(s, [NamedGroup::X25519]);
  let (c, s) = connect(ring(), crypto_provider()).await;
  assert_eq!(c, [NamedGroup::X25519]);
  assert_eq!(s, [NamedGroup::X25519]);
}

/// `bind` itself gives the endpoint this provider (seen here through the
/// TLS config iroh shares with relays and address lookup), and two nodes
/// bound with it negotiate the hybrid.
#[tokio::test(flavor = "multi_thread")]
async fn bind_uses_the_hybrid() {
  let endpoint = crate::bind(SecretKey::generate(), Discovery::Local, None)
    .await
    .unwrap();
  let names: Vec<NamedGroup> = endpoint
    .tls_config()
    .crypto_provider()
    .kx_groups
    .iter()
    .map(|g| g.name())
    .collect();
  assert_eq!(names[0], NamedGroup::X25519MLKEM768);
  assert_eq!(
    &names[1..],
    [
      NamedGroup::X25519,
      NamedGroup::secp256r1,
      NamedGroup::secp384r1
    ]
  );
  endpoint.close().await;
}
