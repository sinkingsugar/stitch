// `bun test`: the web gateway relay's crypto (src/relay.ts) against the fixed
// vector the node's tests check too (crates/stitch-node/tests/web_relay.rs),
// computed apart with another implementation: WebCrypto must agree byte for byte.
import { expect, test } from "bun:test";
import { b64, b64u, Channel, deriveKeys, hex, MAX_COUNTER, qrSvg, relayUrl, safeMime, transcript, unb64, unb64u } from "../src/relay";

const unhex = (s: string) => new Uint8Array(s.match(/../g)!.map((h) => parseInt(h, 16)));
const PKB = unhex("040217e617f0b6443928278f96999e69a23a4f2c152bdf6d6cdf66e5b80282d4ed194a7debcb97712d2dda3ca85aa8765a56f45fc758599652f2897c65306e5794");
const PKN = unhex("04d65a93977caa3d1b081852ff57a79e465f1660577304baead505dd3a48589cf350185e895372df6221ea3a137557e473fddb6755f05bd507c3c533fce9c91285");
const SHARED = "ccfc261f58193c98ca4ad4a53bbac6f0ee29bc4d48438090446908622ca79af6";
const PSK = new Uint8Array([...Array(16).keys()]);
const GW = "relay.example.com";
const ROOM = "00112233445566778899aabbccddeeff";
const F0 = "0000000000000000b43e0962464dadcd79dd4e6c609675de3c88b83529e48fdd3aa221be1d73";
const F1 = "00000000000000018842f8a84cc20487d67c6b0ed4c13eaad8d7b28e96990b0bca47439d";

test("ECDH with the browser's key gives the vector's secret", async () => {
  // sk_B = 0x11…11; its public half is PKB.
  const jwk: JsonWebKey = { kty: "EC", crv: "P-256", d: "ERERERERERERERERERERERERERERERERERERERERERE", x: b64u(PKB.slice(1, 33)), y: b64u(PKB.slice(33)), ext: true };
  const sk = await crypto.subtle.importKey("jwk", jwk, { name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"]);
  const pk = await crypto.subtle.importKey("raw", PKN, { name: "ECDH", namedCurve: "P-256" }, false, []);
  const shared = new Uint8Array(await crypto.subtle.deriveBits({ name: "ECDH", public: pk }, sk, 256));
  expect(hex(shared)).toBe(SHARED);
});

test("the keys and frames match the node's byte for byte", async () => {
  const k = await deriveKeys(unhex(SHARED), PSK, GW, ROOM, PKB, PKN, true);
  expect(hex(new Uint8Array(await crypto.subtle.exportKey("raw", k.n2b)))).toBe("8431bc42d3707a786335106b1b2600416ecf43697af6901116afd6ba0625a30b");
  expect(hex(new Uint8Array(await crypto.subtle.exportKey("raw", k.b2n)))).toBe("b6f8f42a4b302e8b8949401fc0c8ba4c263bd1ba94c936c7bbd195fa1182ea58");
  // The node's frame 0 opens; the browser's frame 1 is the vector's.
  const inn = new Channel(k.n2b, "n2b", ROOM);
  expect(new TextDecoder().decode(await inn.open(unhex(F0)))).toBe('{"ready":true}');
  const out = new Channel(k.b2n, "b2n", ROOM);
  await out.seal(new TextEncoder().encode("first"));
  expect(hex(await out.seal(new TextEncoder().encode('{"ack":true}')))).toBe(F1);
  expect(transcript(GW, ROOM, PKB, PKN).length).toBe(16 + GW.length + 1 + 32 + 1 + 130);
});

test("frames out of order, replayed or forged close the channel", async () => {
  const k = await deriveKeys(unhex(SHARED), PSK, GW, ROOM, PKB, PKN);
  const seal = new Channel(k.n2b, "n2b", ROOM);
  const f0 = await seal.seal(new Uint8Array([1]));
  const f1 = await seal.seal(new Uint8Array([2]));
  const replay = new Channel(k.n2b, "n2b", ROOM);
  await replay.open(f0);
  await expect(replay.open(f0)).rejects.toThrow("where 1 was due");
  await expect(replay.open(f1)).rejects.toThrow("closed");
  const reorder = new Channel(k.n2b, "n2b", ROOM);
  await expect(reorder.open(f1)).rejects.toThrow("where 0 was due");
  const forged = new Channel(k.n2b, "n2b", ROOM);
  const bad = f0.slice();
  bad[bad.length - 1]! ^= 1;
  await expect(forged.open(bad)).rejects.toThrow("does not verify");
  const wrongDir = new Channel(k.n2b, "b2n", ROOM);
  await expect(wrongDir.open(f0)).rejects.toThrow("does not verify");
  await expect(new Channel(k.n2b, "n2b", ROOM).open(f0.slice(0, 20))).rejects.toThrow("too short");
});

test("the QR code's text and encodings", () => {
  const url = relayUrl({ gateway: "relay.example.com:8443", room: ROOM, ticket: "ffeeddccbbaa99887766554433221100", psk: PSK, pk: PKB });
  expect(url).toBe(`stitch://web-relay?g=relay.example.com%3A8443&r=${ROOM}&t=ffeeddccbbaa99887766554433221100&k=AAECAwQFBgcICQoLDA0ODw&pk=${b64u(PKB)}`);
  expect(b64u(PKB).length).toBe(87);
  expect(unb64u(b64u(PKB))).toEqual(PKB);
  const big = new Uint8Array(100_000).map((_, i) => i * 7);
  expect(unb64(b64(big))).toEqual(big);
  const svg = qrSvg(url);
  expect(svg.startsWith("<svg")).toBe(true);
  expect(svg.match(/<path/g)!.length).toBe(1);
});

test("the counter fails closed before it runs out", async () => {
  const k = await deriveKeys(unhex(SHARED), PSK, GW, ROOM, PKB, PKN);
  const last = new Channel(k.n2b, "n2b", ROOM, MAX_COUNTER - 1n);
  const f = await last.seal(new Uint8Array([1]));
  expect(new DataView(f.buffer).getBigUint64(0)).toBe(MAX_COUNTER - 1n);
  await expect(last.seal(new Uint8Array([2]))).rejects.toThrow("ran out");
  // Closed for good after.
  await expect(last.seal(new Uint8Array([3]))).rejects.toThrow("closed");
  const opener = new Channel(k.n2b, "n2b", ROOM, MAX_COUNTER - 1n);
  expect(await opener.open(f)).toEqual(new Uint8Array([1]));
});

test("only raster images keep their type", () => {
  for (const t of ["image/png", "image/jpeg", "image/gif", "image/webp", "image/avif", "IMAGE/PNG; x=1"]) expect(safeMime(t)).toBe(t.toLowerCase().split(";")[0]!);
  for (const t of ["image/svg+xml", "text/html", "application/pdf", "image/heic", "", null, 5]) expect(safeMime(t)).toBe("application/octet-stream");
});
