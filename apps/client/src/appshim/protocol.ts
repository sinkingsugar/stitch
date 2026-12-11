// Apps through a web gateway (design §2.24, "Apps through a web gateway"): the
// protocol between the client's page (the gateway's origin), the shim page on
// the app's own origin, and the shim's service worker.
//
// The app never runs on the client's origin. The gateway says where its app
// origins are (`/_stitch/session`: `"apps": "https://*.apps.example.net"`);
// each app version gets a host of its own under it, which serves only the
// static shim (`/.stitch/shim.html`, `shim.js`, `sw.js`, this bundle). The
// client frames the shim; the shim says `ready`, the client answers `open`
// with a MessagePort bound to that one app version, the shim registers its
// service worker and loads the app in a frame of its own. Every request of
// the app's pages goes: service worker -> shim (postMessage) -> client (the
// port) -> node (the relay's `app_fetch`) and back. The node decides what is
// answered (the app's tree alone, read-only sessions, the token); the client
// checks the shape and answers only for the version the port was bound to.
//
// Everything here is pure (no globals), so `bun test` drives it.

/** The protocol's version, in `ready` and `open`. */
export const SHIM_V = 1;
/** Where the shim's own files are on an app origin (never an app's: show_app leaves hidden files out). */
export const SHIM_DIR = "/.stitch/";
export const SHIM_PAGE = "/.stitch/shim.html";
export const SHIM_SW = "/.stitch/sw.js";
/** The largest body either way (the node's `relay::MAX_BLOB`). */
export const MAX_BODY = 14 << 20;
/** A request's headers: at most this many, this large in all (the node's). */
export const MAX_HEADERS = 64;
export const MAX_HEADER_BYTES = 16 << 10;
export const MAX_PATH = 8 << 10;
/** Requests one app frame may have waiting at once. */
export const MAX_PENDING = 32;
/** How long the service worker waits for an answer (an app service may take 300 s). */
export const ANSWER_TIMEOUT = 310_000;
/** How long the service worker waits for a shim page to say it serves. */
export const PROBE_TIMEOUT = 3000;
export const METHODS = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"] as const;

/** A request of an app's page, as it crosses the frames. */
export type ShimRequest = {
  id: number;
  method: string;
  /** Path and query, on the app's origin. */
  path: string;
  headers: [string, string][];
  body: ArrayBuffer | null;
};

/** Its answer: a response, or why there is none (the page's fetch fails). */
export type ShimAnswer =
  | { id: number; status: number; headers: [string, string][]; body: ArrayBuffer }
  | { id: number; error: string };

/** Window messages (`type`), between the client's page and the shim page. */
export type ShimReady = { type: "stitch-shim:ready"; v: number };
export type ShimOpen = { type: "stitch-shim:open"; v: number; entry: string };
export type ShimResize = { type: "stitch-shim:resize"; height: number };
export type ShimFailed = { type: "stitch-shim:failed"; why: string };

// ------------------------------------------------------------------ origins

/** The gateway's app origins: `https://*.<host>[:port]`, the `*` one label per app. */
export function checkTemplate(t: unknown): string | null {
  if (typeof t !== "string" || t.length > 200) return null;
  return /^https:\/\/\*(\.[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?)+(:[0-9]{1,5})?$/.test(t) ? t : null;
}

/** An app version's label: `a` and the first 32 hex digits of its manifest's hash (one DNS label). */
export function appLabel(manifest: string): string | null {
  const m = /^(?:blake3:)?([0-9a-f]{64})$/.exec(manifest);
  return m ? `a${m[1]!.slice(0, 32)}` : null;
}

/** The origin an app version runs on, or null (no template, not a version, or the page's own host). */
export function appOrigin(template: string | null, manifest: string, pageHost: string): string | null {
  const t = checkTemplate(template);
  const label = appLabel(manifest);
  if (!t || !label) return null;
  const origin = t.replace("*", label);
  return new URL(origin).host === pageHost ? null : origin;
}

// ------------------------------------------------------------------ requests

const isHeaders = (h: unknown): h is [string, string][] =>
  Array.isArray(h) &&
  h.length <= MAX_HEADERS &&
  h.every((p) => Array.isArray(p) && p.length === 2 && typeof p[0] === "string" && typeof p[1] === "string") &&
  h.reduce((n, p) => n + (p as string[])[0]!.length + (p as string[])[1]!.length, 0) <= MAX_HEADER_BYTES;

/** A request from the shim, checked; or why it is not one. */
export function checkRequest(m: unknown): ShimRequest | string {
  const r = m as Partial<ShimRequest> | null;
  if (!r || typeof r !== "object" || typeof r.id !== "number" || !Number.isSafeInteger(r.id)) return "not a request";
  if (typeof r.method !== "string" || !(METHODS as readonly string[]).includes(r.method)) return "not a method an app may use";
  if (typeof r.path !== "string" || !r.path.startsWith("/") || r.path.startsWith("//") || r.path.length > MAX_PATH || r.path.includes("#"))
    return "not a path of the app's";
  if (!isHeaders(r.headers)) return "headers too many, too large, or not headers";
  if (r.body !== null && r.body !== undefined && !(r.body instanceof ArrayBuffer)) return "a body that is not bytes";
  if (r.body && r.body.byteLength > MAX_BODY) return "at most 14 MB through the gateway";
  return { id: r.id, method: r.method, path: r.path, headers: r.headers, body: r.body ?? null };
}

/** What the service worker sends of a request of the app's page (its own origin's alone). */
export async function fromRequest(req: Request, id: number): Promise<ShimRequest | string> {
  const u = new URL(req.url);
  const headers: [string, string][] = [];
  req.headers.forEach((v, k) => void headers.push([k, v]));
  let body: ArrayBuffer | null = null;
  if (req.method !== "GET" && req.method !== "HEAD") {
    body = await req.arrayBuffer();
    if (body.byteLength > MAX_BODY) return "at most 14 MB through the gateway";
    if (body.byteLength === 0) body = null;
  }
  return checkRequest({ id, method: req.method, path: u.pathname + u.search, headers, body });
}

/** Statuses whose responses have no body. */
const NULL_BODY = new Set([101, 103, 204, 205, 304]);
/** Headers the browser sets itself, or that no longer hold once inflated. */
const DROPPED = new Set(["content-encoding", "content-length", "transfer-encoding", "connection", "keep-alive", "set-cookie", "set-cookie2"]);

/** The answer as the page's Response (gzip inflated: a Response made in a service worker is not). */
export function toResponse(a: ShimAnswer, method: string): Response {
  if ("error" in a) return Response.error();
  const status = Number.isInteger(a.status) && a.status >= 200 && a.status <= 599 ? a.status : 502;
  const headers = new Headers();
  let gzip = false;
  for (const [k, v] of a.headers) {
    const n = k.toLowerCase();
    if (n === "content-encoding") gzip = /^\s*(x-)?gzip\s*$/i.test(v);
    if (DROPPED.has(n)) continue;
    try {
      headers.append(k, v);
    } catch {
      /* a header the browser refuses */
    }
  }
  if (NULL_BODY.has(status) || method === "HEAD") return new Response(null, { status, headers });
  const bytes = new Blob([a.body]);
  const body = gzip ? bytes.stream().pipeThrough(new DecompressionStream("gzip")) : bytes;
  return new Response(body, { status, headers });
}

/** A local answer (the service worker's own: no shim, a timeout). */
export function plain(status: number, text: string): Response {
  return new Response(text, { status, headers: { "Content-Type": "text/plain; charset=utf-8" } });
}

// ------------------------------------------------------------------ the client's side

/** What answers an app's request: the relay's `app_fetch` for one version. */
export type AppFetcher = (
  manifest: string,
  r: { method: string; path: string; headers: [string, string][]; body: Uint8Array | null },
) => Promise<{ status: number; headers: [string, string][]; body: Uint8Array }>;

/** Serves one app frame's port: every request it sends is answered for `manifest` alone,
 * whatever the frame says, at most `MAX_PENDING` at once. Returns a function that closes it. */
export function servePort(port: MessagePort, manifest: string, fetch: AppFetcher): () => void {
  let pending = 0;
  let closed = false;
  const reply = (a: ShimAnswer) => {
    if (closed) return;
    if ("body" in a) port.postMessage(a, [a.body]);
    else port.postMessage(a);
  };
  port.onmessage = (e: MessageEvent) => {
    const r = checkRequest(e.data);
    if (typeof r === "string") {
      const id = (e.data as { id?: unknown } | null)?.id;
      if (typeof id === "number") reply({ id, error: r });
      return;
    }
    if (pending >= MAX_PENDING) return reply({ id: r.id, error: `busy: ${MAX_PENDING} requests waiting` });
    pending++;
    fetch(manifest, { method: r.method, path: r.path, headers: r.headers, body: r.body ? new Uint8Array(r.body) : null }).then(
      (a) => {
        if (a.body.byteLength > MAX_BODY) return reply({ id: r.id, error: "an answer over 14 MB" });
        const body = a.body.slice().buffer as ArrayBuffer;
        reply({ id: r.id, status: a.status, headers: a.headers, body });
      },
      (e: unknown) => reply({ id: r.id, error: e instanceof Error ? e.message : String(e) }),
    ).finally(() => pending--);
  };
  port.start?.();
  return () => {
    closed = true;
    port.onmessage = null;
    port.close();
  };
}

/** A window message from the shim, by its type; null for anything else. */
export function shimMessage(d: unknown): ShimReady | ShimResize | ShimFailed | null {
  const m = d as { type?: unknown; v?: unknown; height?: unknown; why?: unknown } | null;
  if (!m || typeof m !== "object") return null;
  if (m.type === "stitch-shim:ready" && m.v === SHIM_V) return { type: m.type, v: SHIM_V };
  if (m.type === "stitch-shim:resize" && typeof m.height === "number" && Number.isFinite(m.height))
    return { type: m.type, height: Math.round(Math.min(1600, Math.max(120, m.height))) };
  if (m.type === "stitch-shim:failed" && typeof m.why === "string") return { type: m.type, why: m.why.slice(0, 300) };
  return null;
}
