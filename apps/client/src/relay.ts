// The web gateway relay (design §2.24, "Through a web gateway"): this page,
// served by a public gateway that holds none of the user's secrets, talks to a
// node end to end encrypted through a WebSocket room the gateway only forwards.
//
// The page makes an ephemeral P-256 key (non-extractable) and a 16-byte psk,
// asks the gateway for a room, joins it as the browser and shows a QR code of
// `stitch://web-relay?g=<host>&r=<room>&t=<node ticket>&k=<psk>&pk=<key>`.
// A device of the user's approves it; the node joins the room, says its key in
// plaintext (`{"v":1,"pk":…}`), and both sides derive the keys: ECDH P-256,
// HKDF-SHA256 of `shared || psk` salted with the SHA-256 of
// `stitch-relay-v1|<host>|<room>|pk_B||pk_N`, AES-256-GCM keys `n2b` and `b2n`
// (the node's `apps/relay.rs`, byte for byte). Frames are `[u64 BE counter]
// [ciphertext || tag]`, nonce `0000 || counter`, AAD
// `stitch-relay-v1|<dir>|<room>|<counter>`; each direction counts from 0 and
// a frame out of order, replayed or forged ends everything.
//
// Trust: the relay never sees plaintext, but the origin that serves this page
// is trusted for the code it delivers (as any web page's origin is).
import { encode } from "uqr";
import { CLIENT_VERSION } from "./version";

const enc = new TextEncoder();
const dec = new TextDecoder("utf-8", { fatal: true });
const PROTO = enc.encode("stitch-relay-v1|");
/** The largest plaintext of a frame, either way (the node's `MAX_PLAINTEXT`). */
export const MAX_PLAINTEXT = 20 << 20;
/** The largest file sent or read through the relay (the node's `MAX_BLOB`):
 * its base64 and the envelope stay well under a frame. */
export const MAX_RELAY_FILE = 14 << 20;
/** The node's plaintext hello: a key and a version, never more than this. */
const MAX_HELLO = 16 << 10;
/** The last counter a frame may carry: past it the channel fails closed. */
export const MAX_COUNTER = 0xffff_ffff_ffff_ffffn;
/** How long asking the gateway for a room may take. */
const RENDEZVOUS_TIMEOUT = 15000;

/** The image types shown inline: raster formats alone (never SVG, HTML or
 * anything a browser could run); everything else is a download. */
export const RASTER = new Set(["image/png", "image/jpeg", "image/gif", "image/webp", "image/avif"]);
export const safeMime = (t: unknown): string => {
  const m = typeof t === "string" ? t.toLowerCase().split(";")[0]!.trim() : "";
  return RASTER.has(m) ? m : "application/octet-stream";
};

// ------------------------------------------------------------------ bytes

export function b64u(b: Uint8Array): string {
  return b64(b).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

export function unb64u(s: string): Uint8Array {
  if (!/^[A-Za-z0-9_-]*$/.test(s)) throw new Error("not base64url");
  return unb64(s.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((s.length + 3) % 4));
}

/** Base64 of any size (chunked: no argument list of millions). */
export function b64(b: Uint8Array): string {
  let s = "";
  for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode(...b.subarray(i, i + 0x8000));
  return btoa(s);
}

export function unb64(s: string): Uint8Array {
  const bin = atob(s);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

export function hex(b: Uint8Array): string {
  return Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
}

const isHex32 = (s: unknown): s is string => typeof s === "string" && /^[0-9a-f]{32}$/.test(s);

function concat(...parts: Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

function be64(n: bigint): Uint8Array {
  const b = new Uint8Array(8);
  new DataView(b.buffer).setBigUint64(0, n);
  return b;
}

/** A copy in a fresh ArrayBuffer (what WebCrypto takes everywhere). */
const buf = (b: Uint8Array): ArrayBuffer => b.slice().buffer as ArrayBuffer;

// ------------------------------------------------------------------ crypto

export type Dir = "n2b" | "b2n";

/** `stitch-relay-v1|<gateway>|<room>|pk_B||pk_N`. */
export function transcript(gateway: string, room: string, pkB: Uint8Array, pkN: Uint8Array): Uint8Array {
  return concat(PROTO, enc.encode(gateway), enc.encode("|"), enc.encode(room), enc.encode("|"), pkB, pkN);
}

/** The two directions' AES-256-GCM keys, from the ECDH secret and the psk. `extractable` only for tests. */
export async function deriveKeys(
  shared: Uint8Array,
  psk: Uint8Array,
  gateway: string,
  room: string,
  pkB: Uint8Array,
  pkN: Uint8Array,
  extractable = false,
): Promise<{ n2b: CryptoKey; b2n: CryptoKey }> {
  const salt = new Uint8Array(await crypto.subtle.digest("SHA-256", buf(transcript(gateway, room, pkB, pkN))));
  const ikm = await crypto.subtle.importKey("raw", buf(concat(shared, psk)), "HKDF", false, ["deriveKey"]);
  const key = (info: string, use: KeyUsage[]) =>
    crypto.subtle.deriveKey({ name: "HKDF", hash: "SHA-256", salt: buf(salt), info: buf(enc.encode(info)) }, ikm, { name: "AES-GCM", length: 256 }, extractable, use);
  return { n2b: await key("n2b", ["encrypt", "decrypt"]), b2n: await key("b2n", ["encrypt", "decrypt"]) };
}

function aad(dir: Dir, room: string, counter: bigint): Uint8Array {
  return concat(PROTO, enc.encode(dir), enc.encode("|"), enc.encode(room), enc.encode("|"), be64(counter));
}

const nonce = (counter: bigint) => concat(new Uint8Array(4), be64(counter));

/** One direction of the channel: frames numbered from 0, sealed or opened in order. */
export class Channel {
  private broken = false;
  private chain: Promise<unknown> = Promise.resolve();
  /** `next`: where the count starts (0; another value in tests only). */
  constructor(
    private key: CryptoKey,
    private dir: Dir,
    private room: string,
    private next = 0n,
  ) {}

  /** The next frame of `plain`, numbered when called (sealed in the order of the calls). */
  seal(plain: Uint8Array): Promise<Uint8Array> {
    if (this.broken) return Promise.reject(new Error("the relay's channel is closed"));
    if (plain.length > MAX_PLAINTEXT) return Promise.reject(new Error("a relay frame too large"));
    if (this.next >= MAX_COUNTER) {
      this.broken = true;
      return Promise.reject(new Error("the relay's counter ran out"));
    }
    const c = this.next++;
    const p = this.chain.then(async () => {
      const ct = await crypto.subtle.encrypt({ name: "AES-GCM", iv: buf(nonce(c)), additionalData: buf(aad(this.dir, this.room, c)) }, this.key, buf(plain));
      return concat(be64(c), new Uint8Array(ct));
    });
    this.chain = p.catch(() => undefined);
    return p;
  }

  /** The plaintext of the next frame, which must carry the next number; the first that does not closes it. */
  open(frame: Uint8Array): Promise<Uint8Array> {
    const p = this.chain.then(async () => {
      if (this.broken) throw new Error("the relay's channel is closed");
      try {
        if (frame.length < 8 + 16) throw new Error("a relay frame too short");
        if (frame.length - 24 > MAX_PLAINTEXT) throw new Error("a relay frame too large");
        const got = new DataView(frame.buffer, frame.byteOffset, 8).getBigUint64(0);
        if (got !== this.next) throw new Error(`relay frame ${got} where ${this.next} was due`);
        if (got >= MAX_COUNTER) throw new Error("the relay's counter ran out");
        let pt: ArrayBuffer;
        try {
          pt = await crypto.subtle.decrypt({ name: "AES-GCM", iv: buf(nonce(got)), additionalData: buf(aad(this.dir, this.room, got)) }, this.key, buf(frame.subarray(8)));
        } catch {
          throw new Error("a relay frame that does not verify");
        }
        this.next++;
        return new Uint8Array(pt);
      } catch (e) {
        this.broken = true;
        throw e;
      }
    });
    this.chain = p.catch(() => undefined);
    return p;
  }
}

// ------------------------------------------------------------------ the QR code

/** The QR code's text. */
export function relayUrl(o: { gateway: string; room: string; ticket: string; psk: Uint8Array; pk: Uint8Array }): string {
  const e = encodeURIComponent;
  return `stitch://web-relay?g=${e(o.gateway)}&r=${o.room}&t=${o.ticket}&k=${b64u(o.psk)}&pk=${b64u(o.pk)}`;
}

/** The QR code of `text` as an SVG: a 4-module quiet zone, white behind, one path. */
export function qrSvg(text: string): string {
  const q = encode(text, { ecc: "M", border: 0 });
  const n = q.size;
  const size = n + 8;
  let d = "";
  for (let y = 0; y < n; y++) {
    const row = q.data[y]!;
    for (let x = 0; x < n; ) {
      if (!row[x]) {
        x++;
        continue;
      }
      const start = x;
      while (x < n && row[x]) x++;
      d += `M${start + 4} ${y + 4}h${x - start}v1h-${x - start}z`;
    }
  }
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${size} ${size}" shape-rendering="crispEdges" role="img" aria-label="QR code to sign in"><rect width="${size}" height="${size}" fill="#fff"/><path fill="#000" d="${d}"/></svg>`;
}

// ------------------------------------------------------------------ the transport

/** What the node said its session is (the `ready` frame). */
export type RelaySession = { id: string; label: string; expires_at: string; read_only: boolean };
export type RelayPhase =
  | { kind: "starting" }
  | { kind: "waiting"; svg: string; url: string; expiresAt: number }
  | { kind: "connecting" }
  | { kind: "open"; node: string; session: RelaySession }
  | { kind: "ended"; why: string; expired?: boolean };

type Rendezvous = { room: string; browser_ticket: string; node_ticket: string; expires_in: number };

/** The socket the client's connection layer drives (`conn.ts`): text in, text out. */
export interface RelaySocket {
  readonly readyState: number;
  send(text: string): void;
  close(): void;
  onopen: (() => void) | null;
  onmessage: ((m: { data: string }) => void) | null;
  onclose: (() => void) | null;
}

/** One sign-in through the gateway: the QR code, the handshake, then the sealed channel. */
export class RelayTransport {
  private ws: WebSocket | null = null;
  private out: Channel | null = null;
  private inn: Channel | null = null;
  private room = "";
  private req = 1;
  private pending = new Map<number, { ok: (v: Record<string, unknown>) => void; err: (e: Error) => void }>();
  private ended = false;
  private timer: ReturnType<typeof setTimeout> | undefined;
  /** The client's socket, once open. */
  private sock: (RelaySocket & { readyState: number }) | null = null;
  onPhase: (p: RelayPhase) => void = () => {};

  /** Starts: keys, a room, the room's socket, the QR code. */
  async start(): Promise<void> {
    this.onPhase({ kind: "starting" });
    const pair = (await crypto.subtle.generateKey({ name: "ECDH", namedCurve: "P-256" }, false, ["deriveBits"])) as CryptoKeyPair;
    const pkB = new Uint8Array(await crypto.subtle.exportKey("raw", pair.publicKey));
    const psk = crypto.getRandomValues(new Uint8Array(16));
    let rv: Rendezvous;
    const abort = new AbortController();
    const slow = setTimeout(() => abort.abort(), RENDEZVOUS_TIMEOUT);
    try {
      const r = await fetch("/api/rendezvous", { method: "POST", cache: "no-store", credentials: "omit", signal: abort.signal });
      if (r.status === 429) return this.end("Too many sign-ins waiting. Try again in a minute.");
      if (!r.ok) return this.end(`Sign-in is not available (${r.status}).`);
      rv = (await r.json()) as Rendezvous;
    } catch {
      return this.end("The gateway could not be reached. Refresh to try again.");
    } finally {
      clearTimeout(slow);
    }
    if (!isHex32(rv.room) || !isHex32(rv.browser_ticket) || !isHex32(rv.node_ticket)) return this.end("The gateway's answer does not read.");
    if (this.ended) return;
    this.room = rv.room;
    const gateway = location.host;
    const scheme = location.protocol === "http:" ? "ws" : "wss";
    const ws = new WebSocket(`${scheme}://${location.host}/api/ws/${rv.room}?role=browser&ticket=${rv.browser_ticket}`);
    ws.binaryType = "arraybuffer";
    this.ws = ws;
    const ttl = Math.max(10, Math.min(600, Number(rv.expires_in) || 180));
    const url = relayUrl({ gateway, room: rv.room, ticket: rv.node_ticket, psk, pk: pkB });
    ws.onopen = () => this.onPhase({ kind: "waiting", svg: qrSvg(url), url, expiresAt: Date.now() + ttl * 1000 });
    this.timer = setTimeout(() => this.end("This code expired. Refresh for a new one.", true), ttl * 1000);
    ws.onclose = () => this.end(this.sock ? "The connection ended." : "The gateway closed the connection. Refresh to try again.");
    let step: "hello" | "ready" | "open" = "hello";
    let pkN: Uint8Array | null = null;
    let queue = Promise.resolve();
    ws.onmessage = (m) => {
      queue = queue.then(async () => {
        if (this.ended) return;
        try {
          if (step === "hello") {
            if (typeof m.data !== "string") throw new Error("a sealed frame before the node's key");
            if (m.data.length > MAX_HELLO) throw new Error("the node's hello is too long");
            const h = JSON.parse(m.data) as { v?: unknown; pk?: unknown };
            if (h.v !== 1 || typeof h.pk !== "string") throw new Error("not the node's key");
            pkN = unb64u(h.pk);
            if (pkN.length !== 65 || pkN[0] !== 4) throw new Error("not a P-256 key");
            clearTimeout(this.timer);
            this.onPhase({ kind: "connecting" });
            const peer = await crypto.subtle.importKey("raw", buf(pkN), { name: "ECDH", namedCurve: "P-256" }, false, []);
            const shared = new Uint8Array(await crypto.subtle.deriveBits({ name: "ECDH", public: peer }, pair.privateKey, 256));
            const k = await deriveKeys(shared, psk, gateway, this.room, pkB, pkN);
            shared.fill(0);
            psk.fill(0);
            this.inn = new Channel(k.n2b, "n2b", this.room);
            this.out = new Channel(k.b2n, "b2n", this.room);
            step = "ready";
            this.timer = setTimeout(() => this.end("The node did not finish signing in. Refresh to try again."), 15000);
            return;
          }
          if (typeof m.data === "string") throw new Error("plaintext where a sealed frame was due");
          const plain = await this.inn!.open(new Uint8Array(m.data as ArrayBuffer));
          const text = dec.decode(plain);
          if (step === "ready") {
            const r = JSON.parse(text) as { ready?: unknown; version?: unknown; node?: unknown; session?: RelaySession };
            if (r.ready !== true || !r.session || typeof r.session.id !== "string") throw new Error("the node is not ready");
            clearTimeout(this.timer);
            if (r.version !== CLIENT_VERSION) {
              const node = typeof r.version === "string" ? r.version : "an older build";
              return this.end(`This page (${CLIENT_VERSION}) does not match the node (${node}): the gateway serves another build of the web client than the node runs. Update one of them, then refresh.`);
            }
            await this.sendSealed(JSON.stringify({ ack: true }));
            step = "open";
            // The session's end, kept here too: a gateway that withholds the
            // close cannot keep this page signed in past it.
            const until = Date.parse(r.session.expires_at);
            if (Number.isFinite(until)) {
              const left = until - Date.now();
              if (left <= 0) return this.end("The session ended.");
              this.timer = setTimeout(() => this.end("The session ended."), Math.min(left, 0x7fffffff));
            }
            this.onPhase({ kind: "open", node: String(r.node ?? ""), session: r.session });
            return;
          }
          this.dispatch(text);
        } catch (e) {
          this.end(`The secure connection failed: ${(e as Error).message}. Refresh to try again.`);
        }
      });
    };
  }

  /** Seals and sends: a frame that cannot go out ends everything (its number
   * is spent, so nothing after it could be opened in order anyway). */
  private async sendSealed(text: string): Promise<void> {
    if (!this.out || this.ended) throw new Error("not connected");
    let f: Uint8Array;
    try {
      f = await this.out.seal(enc.encode(text));
    } catch (e) {
      this.end(`The secure connection failed: ${(e as Error).message}.`);
      throw e;
    }
    if (this.ended) throw new Error("not connected");
    try {
      if (this.ws?.readyState !== WebSocket.OPEN) throw new Error("the gateway's socket is closed");
      this.ws.send(buf(f));
    } catch (e) {
      this.end("The connection ended.");
      throw e;
    }
  }

  /** A frame from the node: the relay's own answers here, the rest to the client. */
  private dispatch(text: string) {
    let o: Record<string, unknown> | null = null;
    if (text.startsWith('{"blob') || text.startsWith('{"app_fetched"')) {
      try {
        o = JSON.parse(text) as Record<string, unknown>;
      } catch {
        o = null;
      }
    }
    const answer = (o?.blob ?? o?.blob_stored ?? o?.app_fetched) as Record<string, unknown> | undefined;
    if (answer && typeof answer.req === "number") {
      const p = this.pending.get(answer.req);
      this.pending.delete(answer.req);
      if (!p) return;
      if (answer.ok === true) p.ok(answer);
      else p.err(new Error(String(answer.error ?? "refused")));
      return;
    }
    this.sock?.onmessage?.({ data: text });
  }

  /** The client's socket over this channel (once open). */
  socket(): RelaySocket {
    const self = this;
    const s: RelaySocket & { readyState: number } = {
      readyState: 0,
      send: (text: string) => void self.sendSealed(text).catch((e) => self.end(`The secure connection failed: ${(e as Error).message}.`)),
      close: () => self.close(),
      onopen: null,
      onmessage: null,
      onclose: null,
    };
    this.sock = s;
    queueMicrotask(() => {
      if (self.ended) return s.onclose?.();
      s.readyState = 1;
      s.onopen?.();
    });
    return s;
  }

  private ask(frame: (req: number) => object): Promise<Record<string, unknown>> {
    const req = this.req++;
    return new Promise((ok, err) => {
      this.pending.set(req, { ok, err });
      this.sendSealed(JSON.stringify(frame(req))).catch((e) => {
        this.pending.delete(req);
        err(e as Error);
      });
    });
  }

  /** A blob of the node's, by its hash. */
  async blobGet(hash: string): Promise<Blob> {
    const a = await this.ask((req) => ({ blob_get: { req, hash } }));
    const bytes = unb64(String(a.data));
    if (bytes.length > MAX_RELAY_FILE) throw new Error("a file too large for the relay");
    return new Blob([buf(bytes)], { type: safeMime(a.mime) });
  }

  /** Stores a file; its hash (`blake3:…`), type and size. */
  async blobPut(name: string | null, bytes: Uint8Array): Promise<{ hash: string; type: string; bytes: number }> {
    if (bytes.length > MAX_RELAY_FILE) throw new Error(`${name ?? "file"}: more than 14 MB through the gateway`);
    const a = await this.ask((req) => ({ blob_put: { req, name, data: b64(bytes) } }));
    return { hash: String(a.hash), type: String(a.type ?? "application/octet-stream"), bytes: Number(a.bytes ?? bytes.length) };
  }

  /** A request of an app's page (design §2.24, "Apps through a web gateway"), for
   * one app version (its manifest's hash): the node answers it as the app's
   * origin would, or refuses it (read-only, outside the app). */
  async appFetch(
    manifest: string,
    r: { method: string; path: string; headers: [string, string][]; body: Uint8Array | null },
  ): Promise<{ status: number; headers: [string, string][]; body: Uint8Array }> {
    if (r.body && r.body.length > MAX_RELAY_FILE) throw new Error("at most 14 MB through the gateway");
    const a = await this.ask((req) => ({
      app_fetch: { req, app: manifest, method: r.method, path: r.path, headers: r.headers, ...(r.body ? { body: b64(r.body) } : {}) },
    }));
    const body = unb64(String(a.body ?? ""));
    if (body.length > MAX_RELAY_FILE) throw new Error("an answer too large for the relay");
    const headers = Array.isArray(a.headers)
      ? (a.headers as unknown[]).filter((h): h is [string, string] => Array.isArray(h) && typeof h[0] === "string" && typeof h[1] === "string")
      : [];
    return { status: Number(a.status), headers, body };
  }

  /** Signs out: the node revokes the session and cuts the connection. */
  async logout(): Promise<void> {
    try {
      await this.sendSealed(JSON.stringify({ logout: true }));
    } catch {
      /* closed already */
    }
    setTimeout(() => this.end("Signed out."), 300);
  }

  close() {
    this.end("Closed.");
  }

  private end(why: string, expired = false) {
    if (this.ended) return;
    this.ended = true;
    clearTimeout(this.timer);
    this.out = this.inn = null;
    for (const p of this.pending.values()) p.err(new Error("connection closed"));
    this.pending.clear();
    try {
      this.ws?.close();
    } catch {
      /* none */
    }
    if (this.sock) {
      this.sock.readyState = 3;
      this.sock.onclose?.();
    }
    this.onPhase({ kind: "ended", why, expired });
  }
}
