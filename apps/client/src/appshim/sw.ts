// The app origin's service worker (design §2.24, "Apps through a web gateway"),
// served by the gateway at `/.stitch/sw.js` (with `Service-Worker-Allowed: /`)
// and registered by the shim page for the whole origin. Every request of the
// app's pages to their own origin goes to the shim page (which hands it to the
// client's page and so, through the relay, to the node); requests to other
// origins (an app with networking) are the browser's own, and the shim's files
// come from the gateway. Nothing is cached: what the app is, is the node's.
import { ANSWER_TIMEOUT, fromRequest, plain, PROBE_TIMEOUT, SHIM_DIR, SHIM_PAGE, type ShimAnswer, toResponse } from "./protocol";

type Client = { id: string; url: string; postMessage(m: unknown, transfer: Transferable[]): void };
type FetchEvent = Event & { request: Request; respondWith(r: Promise<Response>): void };
type ExtendableEvent = Event & { waitUntil(p: Promise<unknown>): void };
type Scope = {
  location: Location;
  clients: {
    matchAll(o: { type: "window"; includeUncontrolled: boolean }): Promise<Client[]>;
    get(id: string): Promise<Client | undefined>;
    claim(): Promise<void>;
  };
  skipWaiting(): Promise<void>;
  addEventListener(t: "install" | "activate", f: (e: ExtendableEvent) => void): void;
  addEventListener(t: "fetch", f: (e: FetchEvent) => void): void;
};
const sw = self as unknown as Scope;

let next = 1;

/** The shim page that answers last time. */
let chosen: string | null = null;

/** Whether a shim page serves (it was opened by the client's page): it answers
 * a probe; one that was not (a shim opened on its own) never does. */
function probe(c: Client): Promise<Client | null> {
  return new Promise((ok) => {
    const ch = new MessageChannel();
    const timer = setTimeout(() => ok(null), PROBE_TIMEOUT);
    ch.port1.onmessage = () => {
      clearTimeout(timer);
      ch.port1.close();
      ok(c);
    };
    c.postMessage({ type: "stitch-sw:probe" }, [ch.port2]);
  });
}

/** The shim page that hands requests on: each app origin serves one app
 * version, so any shim page the client's page opened will do. */
async function shim(): Promise<Client | null> {
  if (chosen) {
    const c = await sw.clients.get(chosen);
    if (c) return c;
    chosen = null;
  }
  const all = (await sw.clients.matchAll({ type: "window", includeUncontrolled: true })).filter(
    (c) => new URL(c.url).pathname === SHIM_PAGE,
  );
  if (all.length === 0) return null;
  const first = await new Promise<Client | null>((ok) => {
    let left = all.length;
    for (const c of all)
      void probe(c).then((r) => {
        if (r) ok(r);
        else if (--left === 0) ok(null);
      });
  });
  chosen = first?.id ?? null;
  return first;
}

async function forward(req: Request): Promise<Response> {
  const r = await fromRequest(req, next++);
  if (typeof r === "string") return plain(r.startsWith("at most") ? 413 : 400, r);
  const to = await shim();
  if (!to) return plain(503, "This app runs inside the Stitch page.");
  const answer = await new Promise<ShimAnswer>((ok) => {
    const ch = new MessageChannel();
    const timer = setTimeout(() => ok({ id: r.id, error: "no answer in time" }), ANSWER_TIMEOUT);
    ch.port1.onmessage = (e: MessageEvent) => {
      clearTimeout(timer);
      ch.port1.close();
      ok(e.data as ShimAnswer);
    };
    const transfer: Transferable[] = [ch.port2];
    if (r.body) transfer.push(r.body);
    to.postMessage({ type: "stitch-sw:fetch", request: r }, transfer);
  });
  return toResponse(answer, r.method);
}

sw.addEventListener("install", (e) => e.waitUntil(sw.skipWaiting()));
sw.addEventListener("activate", (e) => e.waitUntil(sw.clients.claim()));
sw.addEventListener("fetch", (e) => {
  const u = new URL(e.request.url);
  if (u.origin !== sw.location.origin || u.pathname.startsWith(SHIM_DIR)) return;
  e.respondWith(forward(e.request).catch(() => plain(502, "the app's request failed")));
});
