//! Protocol v4's public-key cryptography (docs/vault-protocol.md, "Keys", "Dual
//! signatures", "Envelopes"): one 32-byte seed per kit or device derives an Ed25519 and
//! an ML-DSA-65 signing key and an X-Wing (X25519 + ML-KEM-768) sealing key; every
//! signature is both and both must verify; every envelope is X-Wing with our HKDF
//! binding on top. Bulky values travel as unpadded base64url.
use crate::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa65};
use x_wing::{Decapsulate, Decapsulator, KeyExport};

/// Ed25519 public key.
pub const ED25519_PUBLIC: usize = 32;
/// ML-DSA-65 public key.
pub const MLDSA_PUBLIC: usize = 1952;
/// A dual signing public key: Ed25519 ‖ ML-DSA-65.
pub const SIGN_PUBLIC: usize = ED25519_PUBLIC + MLDSA_PUBLIC;
/// An X-Wing public key: ML-KEM-768 ‖ X25519.
pub const SEAL_PUBLIC: usize = x_wing::ENCAPSULATION_KEY_SIZE;
const ED25519_SIGNATURE: usize = 64;
const MLDSA_SIGNATURE: usize = 3309;
/// A dual signature: Ed25519 ‖ ML-DSA-65.
pub const SIGNATURE: usize = ED25519_SIGNATURE + MLDSA_SIGNATURE;
/// X-Wing ciphertext.
const KEM_CIPHERTEXT: usize = x_wing::CIPHERTEXT_SIZE;
/// An envelope: X-Wing ciphertext ‖ ChaCha20-Poly1305(epoch u32 BE ‖ root).
pub const ENVELOPE: usize = KEM_CIPHERTEXT + 4 + 32 + 16;
/// A history link: ChaCha20-Poly1305(previous root).
pub const LINK: usize = 32 + 16;

/// Unpadded base64url.
pub fn b64(bytes: &[u8]) -> String {
  URL_SAFE_NO_PAD.encode(bytes)
}
/// Decode unpadded base64url of exactly `len` bytes, canonical only (re-encoding gives
/// the same text), so one value has one text.
pub fn unb64(text: &str, len: usize) -> Result<Vec<u8>> {
  let bytes = URL_SAFE_NO_PAD
    .decode(text)
    .map_err(|_| Error::Invalid("base64url"))?;
  if bytes.len() != len || b64(&bytes) != text {
    return Err(Error::Invalid("base64url"));
  }
  Ok(bytes)
}
/// The characters of `len` bytes in base64url.
pub const fn b64_len(len: usize) -> usize {
  (len * 4).div_ceil(3)
}

/// A signer's key ID: what statements, commits and requests name it by.
pub fn key_id(public: &[u8]) -> String {
  sha256(&[b"stitch vault key v4\n".as_slice(), public].concat())
}
/// The vault ID a genesis anchor's dual public key commits to.
pub fn vault_id(public: &[u8]) -> String {
  sha256(&[b"stitch vault id v4\n".as_slice(), public].concat())
}

struct Len(usize);
impl hkdf::KeyType for Len {
  fn len(&self) -> usize {
    self.0
  }
}
/// HKDF-SHA256: extract with `salt`, expand `info` into `out`.
pub(crate) fn hkdf_into(salt: &[u8], ikm: &[u8], info: &[u8], out: &mut [u8]) -> Result<()> {
  let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
  let infos = [info];
  prk
    .expand(&infos, Len(out.len()))
    .and_then(|okm| okm.fill(out))
    .map_err(|_| Error::Crypto)
}
fn hkdf32(salt: &[u8], ikm: &[u8], info: &[u8]) -> Result<Zeroizing<[u8; 32]>> {
  let mut out = Zeroizing::new([0u8; 32]);
  hkdf_into(salt, ikm, info, out.as_mut())?;
  Ok(out)
}
fn vault_bytes(vault: &str) -> Result<Vec<u8>> {
  if !is_hex(vault, 32) {
    return Err(Error::Invalid("vault id"));
  }
  hex::decode(vault).map_err(|_| Error::Invalid("vault id"))
}

/// The OS randomness (ring's) as a `rand_core` generator, for hedged ML-DSA signing.
struct OsRandom;
#[derive(Debug)]
struct RandomError;
impl std::fmt::Display for RandomError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.write_str("system randomness unavailable")
  }
}
impl std::error::Error for RandomError {}
impl rand_core::TryRng for OsRandom {
  type Error = RandomError;
  fn try_next_u32(&mut self) -> std::result::Result<u32, RandomError> {
    let mut b = [0u8; 4];
    self.try_fill_bytes(&mut b)?;
    Ok(u32::from_le_bytes(b))
  }
  fn try_next_u64(&mut self) -> std::result::Result<u64, RandomError> {
    let mut b = [0u8; 8];
    self.try_fill_bytes(&mut b)?;
    Ok(u64::from_le_bytes(b))
  }
  fn try_fill_bytes(&mut self, dst: &mut [u8]) -> std::result::Result<(), RandomError> {
    SystemRandom::new().fill(dst).map_err(|_| RandomError)
  }
}
impl rand_core::TryCryptoRng for OsRandom {}

/// A signing text's domain: its first line (`stitch vault {kind} v4`), the ML-DSA
/// context string.
fn domain(text: &[u8]) -> Result<&[u8]> {
  let end = text
    .iter()
    .position(|b| *b == b'\n')
    .ok_or(Error::Invalid("signing text"))?;
  let d = &text[..end];
  if !d.starts_with(b"stitch vault ") || !d.ends_with(b" v4") || d.len() > 255 {
    return Err(Error::Invalid("signing text"));
  }
  Ok(d)
}

/// A dual signing key: Ed25519 and ML-DSA-65, each from its own 32-byte seed.
pub(crate) struct SignKeys {
  ed: signature::Ed25519KeyPair,
  ml: ml_dsa::SigningKey<MlDsa65>,
}
impl SignKeys {
  fn from_seeds(ed: &[u8; 32], xi: &[u8; 32]) -> Result<Self> {
    Ok(Self {
      ed: signature::Ed25519KeyPair::from_seed_unchecked(ed).map_err(|_| Error::Crypto)?,
      ml: ml_dsa::SigningKey::<MlDsa65>::from_seed(&(*xi).into()),
    })
  }
  /// Ed25519 ‖ ML-DSA-65 public keys.
  pub(crate) fn public(&self) -> Vec<u8> {
    use ml_dsa::Keypair;
    [
      self.ed.public_key().as_ref(),
      self.ml.verifying_key().encode().as_slice(),
    ]
    .concat()
  }
  pub(crate) fn id(&self) -> String {
    key_id(&self.public())
  }
  /// The production signature: Ed25519 and hedged ML-DSA-65 (fresh randomness, the
  /// domain as context), base64url.
  pub(crate) fn sign(&self, text: &[u8]) -> Result<String> {
    let ctx = domain(text)?;
    let ml = self
      .ml
      .expanded_key()
      .sign_randomized(text, ctx, &mut OsRandom)
      .map_err(|_| Error::Crypto)?;
    Ok(b64(
      &[self.ed.sign(text).as_ref(), ml.encode().as_slice()].concat(),
    ))
  }
  /// The deterministic variant (rnd = 0): known-answer vectors only.
  #[cfg(test)]
  pub(crate) fn sign_deterministic(&self, text: &[u8]) -> Result<String> {
    let ctx = domain(text)?;
    let ml = self
      .ml
      .expanded_key()
      .sign_deterministic(text, ctx)
      .map_err(|_| Error::Crypto)?;
    Ok(b64(
      &[self.ed.sign(text).as_ref(), ml.encode().as_slice()].concat(),
    ))
  }
}

/// Verify a dual signature (base64url) over `text` by `public` (Ed25519 ‖ ML-DSA-65):
/// both must verify; there is no single-algorithm mode.
pub fn verify_dual(public: &[u8], text: &[u8], signature: &str) -> Result<()> {
  if public.len() != SIGN_PUBLIC {
    return Err(Error::Invalid("signing key"));
  }
  let ctx = domain(text)?;
  let sig = unb64(signature, SIGNATURE).map_err(|_| Error::Invalid("signature"))?;
  let ed_ok = signature::UnparsedPublicKey::new(&signature::ED25519, &public[..ED25519_PUBLIC])
    .verify(text, &sig[..ED25519_SIGNATURE])
    .is_ok();
  let vk = EncodedVerifyingKey::<MlDsa65>::try_from(&public[ED25519_PUBLIC..])
    .map_err(|_| Error::Invalid("signing key"))?;
  let vk = ml_dsa::VerifyingKey::<MlDsa65>::decode(&vk);
  let encoded = EncodedSignature::<MlDsa65>::try_from(&sig[ED25519_SIGNATURE..])
    .map_err(|_| Error::Invalid("signature"))?;
  let ml_ok = ml_dsa::Signature::<MlDsa65>::decode(&encoded)
    .is_some_and(|s| vk.verify_with_context(text, ctx, &s));
  if ed_ok && ml_ok {
    Ok(())
  } else {
    Err(Error::Crypto)
  }
}
/// `verify_dual` with the public key as base64url.
pub fn verify_dual_text(public: &str, text: &[u8], signature: &str) -> Result<()> {
  verify_dual(&unb64(public, SIGN_PUBLIC)?, text, signature)
}

/// An X-Wing sealing key (the decapsulation key from its 32-byte seed).
pub(crate) struct SealKey {
  dk: x_wing::DecapsulationKey,
}
impl SealKey {
  fn from_seed(seed: &[u8; 32]) -> Self {
    Self {
      dk: x_wing::DecapsulationKey::from(*seed),
    }
  }
  pub(crate) fn public(&self) -> Vec<u8> {
    self.dk.encapsulation_key().to_bytes().to_vec()
  }
  /// Open an envelope sealed to this key at (`to`, `seq`): its epoch and root.
  pub(crate) fn open(
    &self,
    vault: &str,
    to: &str,
    seq: u64,
    sealed: &str,
  ) -> Result<(u32, Zeroizing<[u8; 32]>)> {
    let bytes = unb64(sealed, ENVELOPE).map_err(|_| Error::Crypto)?;
    let ct = x_wing::Ciphertext::try_from(&bytes[..KEM_CIPHERTEXT]).map_err(|_| Error::Crypto)?;
    let ss = Zeroizing::new(self.dk.decapsulate(&ct));
    let (key, nonce) = envelope_key(
      vault,
      to,
      seq,
      &ss,
      &bytes[..KEM_CIPHERTEXT],
      &self.public(),
    )?;
    let mut body = Zeroizing::new(bytes[KEM_CIPHERTEXT..].to_vec());
    let plain = key
      .open_in_place(
        aead::Nonce::assume_unique_for_key(nonce),
        aead::Aad::from(envelope_label(vault, to, seq).as_bytes()),
        &mut body,
      )
      .map_err(|_| Error::Crypto)?;
    let epoch = u32::from_be_bytes(plain[..4].try_into().map_err(|_| Error::Crypto)?);
    let mut root = Zeroizing::new([0u8; 32]);
    root.copy_from_slice(&plain[4..36]);
    Ok((epoch, root))
  }
}
/// Refuse sealing keys an envelope must not be sealed to: the wrong size, an ML-KEM-768
/// half that fails FIPS 203's encapsulation-key check, a low-order X25519 half.
pub fn check_seal_public(public: &[u8]) -> Result<()> {
  if public.len() != SEAL_PUBLIC || x_wing::EncapsulationKey::try_from(public).is_err() {
    return Err(Error::Invalid("sealing key"));
  }
  let x: [u8; 32] = public[SEAL_PUBLIC - 32..]
    .try_into()
    .map_err(|_| Error::Invalid("sealing key"))?;
  // Clamping makes every scalar a multiple of 8: a low-order point gives all zeros.
  let probe = x25519_dalek::StaticSecret::from([1u8; 32]);
  if !probe
    .diffie_hellman(&x25519_dalek::PublicKey::from(x))
    .was_contributory()
  {
    return Err(Error::Invalid("sealing key"));
  }
  Ok(())
}
fn envelope_label(vault: &str, to: &str, seq: u64) -> String {
  format!("stitch vault envelope v4\n{vault}\n{to}\n{seq}\n")
}
fn envelope_key(
  vault: &str,
  to: &str,
  seq: u64,
  ss: &[u8],
  ct: &[u8],
  public: &[u8],
) -> Result<(aead::LessSafeKey, [u8; 12])> {
  let ikm = Zeroizing::new([ss, ct, public].concat());
  let mut okm = Zeroizing::new([0u8; 44]);
  hkdf_into(
    &vault_bytes(vault)?,
    &ikm,
    envelope_label(vault, to, seq).as_bytes(),
    okm.as_mut(),
  )?;
  let key = aead::LessSafeKey::new(
    aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &okm[..32]).map_err(|_| Error::Crypto)?,
  );
  let nonce: [u8; 12] = okm[32..].try_into().map_err(|_| Error::Crypto)?;
  Ok((key, nonce))
}
/// Seal (`epoch`, `root`) to an X-Wing public key, as envelope (`to`, `seq`) of `vault`,
/// with the encapsulation's 64 bytes of randomness given (random, or derived for the
/// kit's envelopes).
pub(crate) fn seal_envelope(
  vault: &str,
  to: &str,
  seq: u64,
  public: &[u8],
  epoch: u32,
  root: &[u8; 32],
  eseed: &[u8; 64],
) -> Result<String> {
  check_seal_public(public)?;
  let ek = x_wing::EncapsulationKey::try_from(public).map_err(|_| Error::Invalid("sealing key"))?;
  let (ct, ss) = ek.encapsulate_deterministic(&(*eseed).into());
  let ss = Zeroizing::new(ss);
  let (key, nonce) = envelope_key(vault, to, seq, &ss, &ct, public)?;
  let mut body = Zeroizing::new([epoch.to_be_bytes().as_slice(), root].concat());
  key
    .seal_in_place_append_tag(
      aead::Nonce::assume_unique_for_key(nonce),
      aead::Aad::from(envelope_label(vault, to, seq).as_bytes()),
      &mut *body,
    )
    .map_err(|_| Error::Crypto)?;
  Ok(b64(&[ct.as_slice(), &body].concat()))
}
/// The kit's envelopes are deterministic (every holder of the root can recompute and
/// check them): their encapsulation randomness comes from the root.
pub(crate) fn kit_eseed(
  vault: &str,
  root: &[u8; 32],
  to: &str,
  seq: u64,
  epoch: u32,
) -> Result<Zeroizing<[u8; 64]>> {
  let mut out = Zeroizing::new([0u8; 64]);
  hkdf_into(
    &vault_bytes(vault)?,
    root,
    format!("stitch vault kit envelope v4\n{to}\n{seq}\n{epoch}\n").as_bytes(),
    out.as_mut(),
  )?;
  Ok(out)
}

fn link_key(vault: &str, newer: &[u8; 32], epoch: u32) -> Result<(aead::LessSafeKey, String)> {
  let key = hkdf32(
    &vault_bytes(vault)?,
    newer,
    format!("stitch vault history v4\n{epoch}\n").as_bytes(),
  )?;
  Ok((
    aead::LessSafeKey::new(
      aead::UnboundKey::new(&aead::CHACHA20_POLY1305, key.as_ref()).map_err(|_| Error::Crypto)?,
    ),
    format!("stitch vault history v4\n{vault}\n{epoch}\n"),
  ))
}
/// Epoch `epoch`'s history link: the previous root sealed under a key from this
/// epoch's root (one key per epoch, used once: zero nonce).
pub(crate) fn seal_link(
  vault: &str,
  epoch: u32,
  root: &[u8; 32],
  previous: &[u8; 32],
) -> Result<String> {
  let (key, aad) = link_key(vault, root, epoch)?;
  let mut body = Zeroizing::new(previous.to_vec());
  key
    .seal_in_place_append_tag(
      aead::Nonce::assume_unique_for_key([0; 12]),
      aead::Aad::from(aad.as_bytes()),
      &mut *body,
    )
    .map_err(|_| Error::Crypto)?;
  Ok(b64(&body))
}
/// Open epoch `epoch`'s history link with its root: the previous epoch's root.
pub(crate) fn open_link(
  vault: &str,
  epoch: u32,
  root: &[u8; 32],
  link: &str,
) -> Result<Zeroizing<[u8; 32]>> {
  let (key, aad) = link_key(vault, root, epoch)?;
  let mut body = Zeroizing::new(unb64(link, LINK).map_err(|_| Error::Crypto)?);
  let plain = key
    .open_in_place(
      aead::Nonce::assume_unique_for_key([0; 12]),
      aead::Aad::from(aad.as_bytes()),
      &mut body,
    )
    .map_err(|_| Error::Crypto)?;
  let mut out = Zeroizing::new([0u8; 32]);
  out.copy_from_slice(plain);
  Ok(out)
}

/// A kit's or a device's keys, all from one 32-byte seed.
pub(crate) struct Identity {
  seed: Zeroizing<[u8; 32]>,
  pub(crate) sign: SignKeys,
  pub(crate) seal: SealKey,
}
impl Identity {
  /// `salt`: `stitch vault kit v4` or `stitch vault device v4`.
  pub(crate) fn derive(salt: &[u8], seed: [u8; 32]) -> Result<Self> {
    let seed = Zeroizing::new(seed);
    let ed = hkdf32(salt, seed.as_ref(), b"ed25519 sign")?;
    let xi = hkdf32(salt, seed.as_ref(), b"ml-dsa-65 sign")?;
    let seal = hkdf32(salt, seed.as_ref(), b"x-wing seal")?;
    Ok(Self {
      sign: SignKeys::from_seeds(&ed, &xi)?,
      seal: SealKey::from_seed(&seal),
      seed,
    })
  }
  pub(crate) fn seed(&self) -> &[u8; 32] {
    &self.seed
  }
}
/// A text secret with a checksum: `{prefix}:{fields}:{first 8 bytes of SHA256 of the
/// rest, hex}`. The checksum catches transcription errors only.
pub(crate) fn checksummed(body: &str) -> Zeroizing<String> {
  let sum = sha256(body.as_bytes());
  Zeroizing::new(format!("{body}:{}", &sum[..16]))
}
/// The body of a checksummed text whose checksum holds.
pub(crate) fn check_sum(text: &str) -> Result<&str> {
  let (body, sum) = text.rsplit_once(':').ok_or(Error::Invalid("checksum"))?;
  if !is_hex(sum, 8) || sha256(body.as_bytes())[..16] != *sum {
    return Err(Error::Invalid("checksum"));
  }
  Ok(body)
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn dual_signatures_need_both_halves() -> Result<()> {
    let id = Identity::derive(b"stitch vault device v4", [5; 32])?;
    let public = id.sign.public();
    assert_eq!(public.len(), SIGN_PUBLIC);
    let text = b"stitch vault commit v4\nbody\n";
    let sig = id.sign.sign(text)?;
    verify_dual(&public, text, &sig)?;
    // Hedged: two signatures of one text differ (ML-DSA), both verify.
    let again = id.sign.sign(text)?;
    assert_ne!(sig, again);
    verify_dual(&public, text, &again)?;
    // Deterministic for vectors: reproducible, and verifies the same way.
    let det = id.sign.sign_deterministic(text)?;
    assert_eq!(det, id.sign.sign_deterministic(text)?);
    verify_dual(&public, text, &det)?;
    let bytes = unb64(&sig, SIGNATURE)?;
    // Either half alone (the other zeroed or taken from another key) is refused.
    let other = Identity::derive(b"stitch vault device v4", [6; 32])?;
    let foreign = unb64(&other.sign.sign(text)?, SIGNATURE)?;
    for (ed, ml) in [
      (&bytes[..64], &foreign[64..]),
      (&foreign[..64], &bytes[64..]),
      (&[0u8; 64][..], &bytes[64..]),
      (&bytes[..64], &[0u8; 3309][..]),
    ] {
      let mixed = b64(&[ed, ml].concat());
      assert!(verify_dual(&public, text, &mixed).is_err());
    }
    // An Ed25519-only or ML-DSA-only signature (the wrong length) is refused.
    assert!(verify_dual(&public, text, &b64(&bytes[..64])).is_err());
    assert!(verify_dual(&public, text, &b64(&bytes[64..])).is_err());
    // Another text, another domain (context): refused.
    assert!(verify_dual(&public, b"stitch vault commit v4\nother\n", &sig).is_err());
    let member = b"stitch vault member v4\nbody\n";
    let m = id.sign.sign(member)?;
    let swapped = b64(&[&bytes[..64], &unb64(&m, SIGNATURE)?[64..]].concat());
    assert!(verify_dual(&public, text, &swapped).is_err());
    assert!(id.sign.sign(b"no domain").is_err());
    Ok(())
  }
  #[test]
  fn envelopes_open_only_for_their_key_and_slot() -> Result<()> {
    let vault = "ab".repeat(32);
    let id = Identity::derive(b"stitch vault device v4", [7; 32])?;
    let public = id.seal.public();
    check_seal_public(&public)?;
    let root = [9u8; 32];
    let sealed = seal_envelope(&vault, "dev", 5, &public, 3, &root, &[1; 64])?;
    assert_eq!(sealed.len(), b64_len(ENVELOPE));
    let (epoch, opened) = id.seal.open(&vault, "dev", 5, &sealed)?;
    assert_eq!((epoch, *opened), (3, root));
    assert!(id.seal.open(&vault, "dev", 6, &sealed).is_err(), "slot");
    assert!(
      id.seal.open(&vault, "kit", 5, &sealed).is_err(),
      "recipient"
    );
    assert!(
      id.seal.open(&"cd".repeat(32), "dev", 5, &sealed).is_err(),
      "vault"
    );
    let other = Identity::derive(b"stitch vault device v4", [8; 32])?;
    assert!(other.seal.open(&vault, "dev", 5, &sealed).is_err(), "key");
    // A low-order X25519 half, a bad ML-KEM half, a short key: refused.
    let mut low = public.clone();
    low[SEAL_PUBLIC - 32..].copy_from_slice(&[0; 32]);
    assert!(check_seal_public(&low).is_err());
    let mut bad = public.clone();
    bad[..2].copy_from_slice(&[0xff, 0xff]);
    assert!(check_seal_public(&bad).is_err());
    assert!(check_seal_public(&public[1..]).is_err());
    // Links: the previous root, only with the newer one, only for its epoch.
    let prev = [4u8; 32];
    let link = seal_link(&vault, 2, &root, &prev)?;
    assert_eq!(link.len(), b64_len(LINK));
    assert_eq!(*open_link(&vault, 2, &root, &link)?, prev);
    assert!(open_link(&vault, 3, &root, &link).is_err());
    assert!(open_link(&vault, 2, &prev, &link).is_err());
    Ok(())
  }
  #[test]
  fn base64url_is_canonical_and_exact() {
    let text = b64(&[0xfb, 0xff]);
    assert_eq!(text, "-_8");
    assert!(unb64(&text, 2).is_ok());
    assert!(unb64("-_9", 2).is_err(), "non-canonical trailing bits");
    assert!(unb64("-_8=", 2).is_err(), "padding");
    assert!(unb64(&text, 3).is_err(), "length");
    assert_eq!(b64_len(SIGNATURE), 4498);
    assert_eq!(b64_len(SIGN_PUBLIC), 2646);
    assert_eq!(b64_len(SEAL_PUBLIC), 1622);
    assert_eq!(b64_len(ENVELOPE), 1563);
  }
}
