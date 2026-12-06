//! The cross-language known-answer vector, `fixtures/crypto-v4.json`. Its `node` part
//! is computed by `fixtures/crypto-v4.mjs` with `node:crypto` (OpenSSL) alone and
//! checked here; its `rust` part (what Node cannot make: derandomized X-Wing
//! encapsulations and ML-DSA signatures) is made here, reproduced here byte for byte,
//! and checked by the Node script. To regenerate:
//! `cargo test -p stitch-vault write_crypto_v4_vectors -- --ignored`, then
//! `node crates/stitch-vault/fixtures/crypto-v4.mjs` (writes the `node` part), then
//! `node crates/stitch-vault/fixtures/crypto-v4.mjs --check`.
use crate::keys::{self, Identity};
use crate::*;
use serde_json::{Value, json};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/crypto-v4.json");

fn seq_bytes<const N: usize>(start: u8) -> [u8; N] {
  std::array::from_fn(|i| start.wrapping_add(i as u8))
}
struct Inputs {
  kit_seed: [u8; 32],
  device_seed: [u8; 32],
  root: [u8; 32],
  root2: [u8; 32],
  plaintext: Vec<u8>,
  device_eseed: [u8; 64],
  request: (String, String, u64, String),
}
fn inputs() -> Inputs {
  Inputs {
    kit_seed: seq_bytes(0x01),
    device_seed: seq_bytes(0x21),
    root: seq_bytes(0x41),
    root2: seq_bytes(0x61),
    plaintext: b"stitch vault v4 known-answer chunk".to_vec(),
    device_eseed: seq_bytes(0x81),
    request: (
      "POST".into(),
      "/members".into(),
      1_790_000_000_000,
      sha256(b"{}"),
    ),
  }
}
/// The signed message: a membership signing text's shape (its domain line first).
fn message(vault: &str) -> String {
  format!("stitch vault member v4\n{vault}\n1\nknown answer\n")
}
fn rust_part(i: &Inputs) -> Result<Value> {
  let kit = Identity::derive(b"stitch vault kit v4", i.kit_seed)?;
  let device = Identity::derive(b"stitch vault device v4", i.device_seed)?;
  let vault = vault_id(&kit.sign.public());
  let kit_seal = b64(&kit.seal.public());
  let kit_envelope = members::seal_root(&vault, "kit", 1, &kit_seal, 1, &i.root)?;
  let device_id = device.sign.id();
  let device_envelope = keys::seal_envelope(
    &vault,
    &device_id,
    2,
    &device.seal.public(),
    1,
    &i.root,
    &i.device_eseed,
  )?;
  let msg = message(&vault);
  Ok(json!({
    "kit_envelope": kit_envelope,
    "device_envelope": device_envelope,
    "signature_deterministic": kit.sign.sign_deterministic(msg.as_bytes())?,
    "signature_hedged": kit.sign.sign(msg.as_bytes())?,
  }))
}

#[test]
#[ignore = "regenerates the fixture's Rust part (then run the Node script)"]
fn write_crypto_v4_vectors() -> Result<()> {
  let i = inputs();
  fn h(b: impl AsRef<[u8]>) -> String {
    hex::encode(b)
  }
  let (method, path, at, digest) = &i.request;
  let out = json!({
    "about": "stitch vault protocol v4 known answers: `node` computed by crypto-v4.mjs (node:crypto/OpenSSL), `rust` made by stitch-vault (deterministic variants) and checked by both",
    "inputs": {
      "kit_seed": h(i.kit_seed),
      "device_seed": h(i.device_seed),
      "root": h(i.root),
      "root2": h(i.root2),
      "plaintext": h(&i.plaintext),
      "device_eseed": h(i.device_eseed),
      "request": {"method": method, "path": path, "at": at, "digest": digest},
    },
    "rust": rust_part(&i)?,
    "node": {},
  });
  std::fs::write(FIXTURE, serde_json::to_string_pretty(&out)? + "\n")?;
  Ok(())
}

#[test]
fn crypto_v4_known_answers() -> Result<()> {
  let v: Value = serde_json::from_str(include_str!("../fixtures/crypto-v4.json"))?;
  let i = inputs();
  let node = &v["node"];
  let rust = &v["rust"];
  let s = |x: &Value| x.as_str().unwrap_or_default().to_string();
  fn h(b: impl AsRef<[u8]>) -> String {
    hex::encode(b)
  }
  // Seeds → keys: what Node derived with OpenSSL from the same seeds.
  let kit = Identity::derive(b"stitch vault kit v4", i.kit_seed)?;
  let device = Identity::derive(b"stitch vault device v4", i.device_seed)?;
  let mut okm = [0u8; 32];
  for (name, info) in [
    ("kit_ed25519_seed", "ed25519 sign"),
    ("kit_mldsa_xi", "ml-dsa-65 sign"),
    ("kit_xwing_sk", "x-wing seal"),
  ] {
    keys::hkdf_into(
      b"stitch vault kit v4",
      &i.kit_seed,
      info.as_bytes(),
      &mut okm,
    )?;
    assert_eq!(h(okm), s(&node[name]), "{name}");
  }
  assert_eq!(b64(&kit.sign.public()), s(&node["kit_anchor_public"]));
  assert_eq!(kit.sign.id(), s(&node["kit_anchor_id"]));
  assert_eq!(b64(&kit.seal.public()), s(&node["kit_seal"]));
  let vault = vault_id(&kit.sign.public());
  assert_eq!(vault, s(&node["vault"]));
  let k = Kit::parse(&s(&node["kit_text"]))?;
  assert_eq!(
    (k.vault(), k.anchor_public()),
    (vault.as_str(), b64(&kit.sign.public()))
  );
  assert_eq!(b64(&device.sign.public()), s(&node["device_public"]));
  assert_eq!(device.sign.id(), s(&node["device_id"]));
  assert_eq!(b64(&device.seal.public()), s(&node["device_seal"]));
  let d = Device::from_secret_text(&s(&node["device_text"]))?;
  assert_eq!(d.id(), device.sign.id());
  // Content keys: epoch subkeys, chunk ID, a chunk Node sealed, the commitment, a link.
  let key = VaultKey::new(&vault, 1, i.root);
  assert_eq!(h(*key.subkey("dedup")?), s(&node["dedup"]));
  assert_eq!(h(*key.subkey("aead")?), s(&node["aead"]));
  let chunk = key.chunk_id(&i.plaintext)?;
  assert_eq!(chunk, s(&node["chunk"]));
  let sealed = hex::decode(s(&node["sealed_chunk"])).map_err(|_| Error::Crypto)?;
  assert_eq!(key.open_chunk(1, &chunk, &sealed)?, i.plaintext);
  assert_eq!(
    members::root_commitment(&vault, 1, &i.root),
    s(&node["commitment"])
  );
  assert_eq!(
    keys::seal_link(&vault, 2, &i.root2, &i.root)?,
    s(&node["link"])
  );
  assert_eq!(
    h(*keys::kit_eseed(&vault, &i.root, "kit", 1, 1)?),
    s(&node["kit_eseed"])
  );
  let (method, path, at, digest) = &i.request;
  assert_eq!(
    RequestSigner::text(&vault, method, path, *at, digest),
    s(&node["request_text"])
  );
  // The Rust part reproduces byte for byte (deterministic variants), and opens.
  let again = rust_part(&i)?;
  for name in ["kit_envelope", "device_envelope", "signature_deterministic"] {
    assert_eq!(again[name], rust[name], "{name} reproduces");
  }
  let (e, r) = kit.seal.open(&vault, "kit", 1, &s(&rust["kit_envelope"]))?;
  assert_eq!((e, *r), (1, i.root));
  let (e, r) = device
    .seal
    .open(&vault, &device.sign.id(), 2, &s(&rust["device_envelope"]))?;
  assert_eq!((e, *r), (1, i.root));
  let msg = message(&vault);
  for name in ["signature_deterministic", "signature_hedged"] {
    verify_dual(&kit.sign.public(), msg.as_bytes(), &s(&rust[name]))?;
  }
  // And Node checked the Rust part (the script refuses to write otherwise).
  assert_eq!(node["checked_rust_part"], Value::Bool(true));
  Ok(())
}
