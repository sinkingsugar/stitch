// Independent implementation of vault protocol v4's derivations with node:crypto
// (OpenSSL) alone, for the cross-language known-answer vector crypto-v4.json
// (docs/vault-protocol.md, "Known-answer vectors"). Needs a Node whose OpenSSL has
// ML-KEM and ML-DSA (verified with Node 26 / OpenSSL 4.1).
//
//   node crypto-v4.mjs          compute the `node` part from `inputs`, check the `rust`
//                               part (envelopes opened, signatures verified), write it
//   node crypto-v4.mjs --check  the same, but fail unless the file already says so
//
// The `rust` part (derandomized X-Wing encapsulation and deterministic ML-DSA, which
// node:crypto cannot make) is written by
// `cargo test -p stitch-vault write_crypto_v4_vectors -- --ignored`.
import crypto from 'node:crypto';
import fs from 'node:fs';
import assert from 'node:assert/strict';

const file = new URL('./crypto-v4.json', import.meta.url);
const check = process.argv.includes('--check');
const v = JSON.parse(fs.readFileSync(file, 'utf8'));
const hex = (s) => Buffer.from(s, 'hex');
const b64 = (b) => Buffer.from(b).toString('base64url');
const unb64 = (s) => Buffer.from(s, 'base64url');
const sha256 = (...parts) => crypto.createHash('sha256').update(Buffer.concat(parts)).digest();
const str = (s) => Buffer.from(s, 'utf8');
const hkdf = (ikm, salt, info, len) =>
  Buffer.from(crypto.hkdfSync('sha256', ikm, salt, str(info), len));

// A private key of `type` from its seed, through the PKCS#8 seed-only form (the
// prefix taken from a generated key of the same type).
function fromSeed(type, seed) {
  const der = crypto.generateKeyPairSync(type).privateKey.export({ format: 'der', type: 'pkcs8' });
  const prefix = der.subarray(0, der.length - seed.length);
  return crypto.createPrivateKey({ key: Buffer.concat([prefix, seed]), format: 'der', type: 'pkcs8' });
}
const rawPublic = (key) => {
  const jwk = crypto.createPublicKey(key).export({ format: 'jwk' });
  return Buffer.from(jwk.pub ?? jwk.x, 'base64url');
};

// One seed → Ed25519, ML-DSA-65 and X-Wing (ML-KEM-768 + X25519 via SHAKE256).
function identity(salt, seed) {
  const ed = hkdf(seed, str(salt), 'ed25519 sign', 32);
  const xi = hkdf(seed, str(salt), 'ml-dsa-65 sign', 32);
  const xsk = hkdf(seed, str(salt), 'x-wing seal', 32);
  const edKey = fromSeed('ed25519', ed);
  const mlKey = fromSeed('ml-dsa-65', xi);
  const expanded = crypto.createHash('shake256', { outputLength: 96 }).update(xsk).digest();
  const kem = fromSeed('ml-kem-768', expanded.subarray(0, 64));
  const x = fromSeed('x25519', expanded.subarray(64, 96));
  const signPublic = Buffer.concat([rawPublic(edKey), rawPublic(mlKey)]);
  const xPublic = rawPublic(x);
  const sealPublic = Buffer.concat([rawPublic(kem), xPublic]);
  return { ed, xi, xsk, edKey, mlKey, kem, x, xPublic, signPublic, sealPublic };
}
const keyId = (pub) => sha256(str('stitch vault key v4\n'), pub).toString('hex');
const vaultId = (pub) => sha256(str('stitch vault id v4\n'), pub).toString('hex');
const checksummed = (body) => `${body}:${sha256(str(body)).toString('hex').slice(0, 16)}`;

function aead(key, nonce, aad, plain) {
  const c = crypto.createCipheriv('chacha20-poly1305', key, nonce, { authTagLength: 16 });
  c.setAAD(str(aad));
  return Buffer.concat([c.update(plain), c.final(), c.getAuthTag()]);
}
function unaead(key, nonce, aad, sealed) {
  const d = crypto.createDecipheriv('chacha20-poly1305', key, nonce, { authTagLength: 16 });
  d.setAAD(str(aad));
  d.setAuthTag(sealed.subarray(sealed.length - 16));
  return Buffer.concat([d.update(sealed.subarray(0, sealed.length - 16)), d.final()]);
}
function padme(n) {
  if (n < 2) return n;
  const e = Math.floor(Math.log2(n));
  const s = Math.floor(Math.log2(e)) + 1;
  const mask = 2 ** (e - s) - 1;
  return Math.ceil(n / (mask + 1)) * (mask + 1);
}

// Open an envelope with an identity's X-Wing key: ML-KEM-768 decapsulation, X25519,
// the X-Wing combiner (SHA3-256), then our HKDF binding and ChaCha20-Poly1305.
function openEnvelope(vault, to, seq, id, sealed) {
  const bytes = unb64(sealed);
  assert.equal(bytes.length, 1120 + 36 + 16);
  const ctM = bytes.subarray(0, 1088);
  const ctX = bytes.subarray(1088, 1120);
  const ssM = crypto.decapsulate(id.kem, ctM);
  const peer = crypto.createPublicKey({ key: { kty: 'OKP', crv: 'X25519', x: b64(ctX) }, format: 'jwk' });
  const ssX = crypto.diffieHellman({ privateKey: id.x, publicKey: peer });
  const ss = crypto.createHash('sha3-256')
    .update(Buffer.concat([ssM, ssX, ctX, id.xPublic, str('\\.//^\\')])).digest();
  const label = `stitch vault envelope v4\n${vault}\n${to}\n${seq}\n`;
  const okm = hkdf(Buffer.concat([ss, bytes.subarray(0, 1120), id.sealPublic]), hex(vault), label, 44);
  const plain = unaead(okm.subarray(0, 32), okm.subarray(32), label, bytes.subarray(1120));
  return { epoch: plain.readUInt32BE(0), root: plain.subarray(4).toString('hex'), ctX };
}
function verifyDual(pub, text, signature) {
  const sig = unb64(signature);
  assert.equal(sig.length, 64 + 3309);
  const edPub = crypto.createPublicKey({ key: { kty: 'OKP', crv: 'Ed25519', x: b64(pub.subarray(0, 32)) }, format: 'jwk' });
  const mlPub = crypto.createPublicKey({ key: { kty: 'AKP', alg: 'ML-DSA-65', pub: b64(pub.subarray(32)) }, format: 'jwk' });
  const context = str(text.split('\n')[0]);
  assert.ok(crypto.verify(null, str(text), edPub, sig.subarray(0, 64)), 'Ed25519 half');
  assert.ok(crypto.verify(null, str(text), { key: mlPub, context }, sig.subarray(64)), 'ML-DSA-65 half');
}

const i = v.inputs;
const kit = identity('stitch vault kit v4', hex(i.kit_seed));
const device = identity('stitch vault device v4', hex(i.device_seed));
const vault = vaultId(kit.signPublic);
const root = hex(i.root);
const root2 = hex(i.root2);
const salt = hex(vault);
const dedup = hkdf(root, salt, 'stitch vault v4 dedup', 32);
const aeadKey = hkdf(root, salt, 'stitch vault v4 aead', 32);
const plaintext = hex(i.plaintext);
const chunk = crypto.createHmac('sha256', dedup)
  .update(Buffer.concat([str('chunk\0'), sha256(plaintext)])).digest('hex');
const chunkKey = crypto.createHmac('sha256', aeadKey).update(str(`stitch vault chunk key v4\n1\n${chunk}\n`)).digest();
const frame = Buffer.alloc(padme(plaintext.length + 1));
plaintext.copy(frame);
frame[plaintext.length] = 0x80;
// The nonce is the sealer's choice: fixed here so the vector is reproducible.
const nonce = Buffer.alloc(12, 0x33);
const sealedChunk = Buffer.concat([nonce, aead(chunkKey, nonce, `stitch vault chunk v4\n${vault}\n1\n${chunk}\n`, frame)]);
const linkKey = hkdf(root2, salt, 'stitch vault history v4\n2\n', 32);
const link = b64(aead(linkKey, Buffer.alloc(12), `stitch vault history v4\n${vault}\n2\n`, root));
const kitEseed = hkdf(root, salt, 'stitch vault kit envelope v4\nkit\n1\n1\n', 64);
const r = i.request;

const node = {
  kit_ed25519_seed: kit.ed.toString('hex'),
  kit_mldsa_xi: kit.xi.toString('hex'),
  kit_xwing_sk: kit.xsk.toString('hex'),
  kit_anchor_public: b64(kit.signPublic),
  kit_anchor_id: keyId(kit.signPublic),
  kit_seal: b64(kit.sealPublic),
  vault,
  kit_text: checksummed(`sv4:${vault}:${i.kit_seed}`),
  device_public: b64(device.signPublic),
  device_id: keyId(device.signPublic),
  device_seal: b64(device.sealPublic),
  device_text: checksummed(`sd4:${i.device_seed}`),
  dedup: dedup.toString('hex'),
  aead: aeadKey.toString('hex'),
  chunk,
  sealed_chunk: sealedChunk.toString('hex'),
  commitment: sha256(str(`stitch vault root v4\n${vault}\n1\n`), root).toString('hex'),
  link,
  kit_eseed: kitEseed.toString('hex'),
  request_text: `stitch vault request v4\n${vault}\n${r.method}\n/v1/vaults/${vault}${r.path}\n${r.at}\n${r.digest}\n`,
};

// The Rust part: the envelopes open to the root (the kit's with the X25519 ephemeral
// its derived encapsulation randomness names), and both signatures verify, both halves.
const rust = v.rust;
const kitEnv = openEnvelope(vault, 'kit', 1, kit, rust.kit_envelope);
assert.deepEqual([kitEnv.epoch, kitEnv.root], [1, i.root]);
const eph = fromSeed('x25519', kitEseed.subarray(32, 64));
assert.ok(rawPublic(eph).equals(kitEnv.ctX), 'the kit envelope used its derived randomness');
const devEnv = openEnvelope(vault, node.device_id, 2, device, rust.device_envelope);
assert.deepEqual([devEnv.epoch, devEnv.root], [1, i.root]);
const ephD = fromSeed('x25519', hex(i.device_eseed).subarray(32, 64));
assert.ok(rawPublic(ephD).equals(devEnv.ctX));
const message = `stitch vault member v4\n${vault}\n1\nknown answer\n`;
verifyDual(kit.signPublic, message, rust.signature_deterministic);
verifyDual(kit.signPublic, message, rust.signature_hedged);
// A half from another key fails (both are required).
const other = unb64(rust.signature_hedged);
other[70] ^= 1;
assert.throws(() => verifyDual(kit.signPublic, message, b64(other)));
node.checked_rust_part = true;

if (check) {
  assert.deepEqual(v.node, node, 'crypto-v4.json node part is current');
  console.log('crypto-v4.json: node part matches, rust part checked');
} else {
  v.node = node;
  fs.writeFileSync(file, `${JSON.stringify(v, null, 2)}\n`);
  console.log('crypto-v4.json: node part written, rust part checked');
}
