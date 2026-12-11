// `bun test`: apps through a web gateway (src/appshim/protocol.ts, design §2.24
// "Apps through a web gateway"): the app origins a gateway may name, the
// requests the frames carry, the answers the service worker makes, and the
// client's port, which answers for its one app version alone.
import { expect, test } from "bun:test";
import {
  appLabel,
  appOrigin,
  checkRequest,
  checkTemplate,
  fromRequest,
  MAX_BODY,
  MAX_PENDING,
  servePort,
  shimMessage,
  type AppFetcher,
  type ShimAnswer,
  toResponse,
} from "../src/appshim/protocol";

const M = "blake3:" + "0123456789abcdef".repeat(4);
const OTHER = "blake3:" + "f".repeat(64);

test("a gateway's app origins: a wildcard https host, one label per version", () => {
  expect(checkTemplate("https://*.apps.example.net")).toBe("https://*.apps.example.net");
  expect(checkTemplate("https://*.example.net:8443")).toBe("https://*.example.net:8443");
  for (const bad of [
    "http://*.apps.example.net",
    "https://apps.example.net",
    "https://*.apps.example.net/",
    "https://*.apps.example.net/x",
    "https://x*.example.net",
    "https://*.*.example.net",
    "https://*.Apps.example.net",
    "https://*.apps.example.net?x",
    "https://user@*.example.net",
    "javascript:alert(1)",
    "",
    7,
    null,
  ])
    expect(checkTemplate(bad)).toBeNull();
  expect(appLabel(M)).toBe("a0123456789abcdef0123456789abcdef");
  expect(appLabel(M.slice(7))).toBe("a0123456789abcdef0123456789abcdef");
  expect(appLabel("p0123456789abcdef")).toBeNull();
  expect(appLabel("blake3:../../x")).toBeNull();
  expect(appOrigin("https://*.apps.example.net", M, "stitch.example.net")).toBe("https://a0123456789abcdef0123456789abcdef.apps.example.net");
  expect(appOrigin("https://*.apps.example.net", OTHER, "stitch.example.net")).not.toBe(appOrigin("https://*.apps.example.net", M, "stitch.example.net"));
  expect(appOrigin(null, M, "stitch.example.net")).toBeNull();
  // Never the page's own origin.
  expect(appOrigin("https://*.example.net", M, "a0123456789abcdef0123456789abcdef.example.net")).toBeNull();
});

test("requests are checked in every frame they cross", () => {
  const ok = { id: 1, method: "GET", path: "/js/a.js?x=1", headers: [["accept", "*/*"]], body: null };
  expect(checkRequest(ok)).toEqual(ok as never);
  for (const bad of [
    null,
    { ...ok, id: "1" },
    { ...ok, method: "TRACE" },
    { ...ok, method: "get" },
    { ...ok, path: "js/a.js" },
    { ...ok, path: "//evil.example/x" },
    { ...ok, path: "/a#b" },
    { ...ok, headers: [["a"]] },
    { ...ok, headers: Array.from({ length: 65 }, (_, i) => [`x-${i}`, "v"]) },
    { ...ok, body: "text" },
    { ...ok, method: "POST", body: new ArrayBuffer(MAX_BODY + 1) },
  ])
    expect(typeof checkRequest(bad)).toBe("string");
});

test("the service worker sends what the page asked, path and body", async () => {
  const r = await fromRequest(
    new Request("https://a1.apps.example.net/_stitch/state?x=1", { method: "POST", headers: { "Content-Type": "application/json" }, body: '{"set":{}}' }),
    7,
  );
  if (typeof r === "string") throw new Error(r);
  expect(r.id).toBe(7);
  expect(r.path).toBe("/_stitch/state?x=1");
  expect(r.headers).toContainEqual(["content-type", "application/json"]);
  expect(new TextDecoder().decode(r.body!)).toBe('{"set":{}}');
  const g = await fromRequest(new Request("https://a1.apps.example.net/"), 8);
  expect(typeof g !== "string" && g.body).toBeNull();
});

test("answers become responses: gzip inflated, no body where none may be, errors fail the fetch", async () => {
  const text = "var x = 1;".repeat(100);
  const gz = new Uint8Array(await new Response(new Blob([text]).stream().pipeThrough(new CompressionStream("gzip"))).arrayBuffer());
  const r = toResponse(
    { id: 1, status: 200, headers: [["Content-Type", "text/javascript"], ["Content-Encoding", "gzip"], ["Content-Length", "9"], ["Set-Cookie", "a=b"]], body: gz.buffer as ArrayBuffer },
    "GET",
  );
  expect(r.status).toBe(200);
  expect(r.headers.get("content-encoding")).toBeNull();
  expect(r.headers.get("content-length")).toBeNull();
  expect(r.headers.get("set-cookie")).toBeNull();
  expect(r.headers.get("content-type")).toBe("text/javascript");
  expect(await r.text()).toBe(text);
  const csp = "default-src 'self'; frame-ancestors 'self' https://relay.example.com";
  const page = toResponse({ id: 2, status: 200, headers: [["Content-Security-Policy", csp]], body: new TextEncoder().encode("<p>").buffer as ArrayBuffer }, "GET");
  expect(page.headers.get("content-security-policy")).toBe(csp);
  expect(toResponse({ id: 3, status: 204, headers: [], body: new ArrayBuffer(3) }, "GET").body).toBeNull();
  expect(toResponse({ id: 4, status: 200, headers: [], body: new ArrayBuffer(3) }, "HEAD").body).toBeNull();
  expect(toResponse({ id: 5, status: 99, headers: [], body: new ArrayBuffer(0) }, "GET").status).toBe(502);
  expect(toResponse({ id: 6, error: "refused" }, "GET").type).toBe("error");
});

/** A port pair with the client's side served: what the shim sends, what it gets back. */
function served(fetch: AppFetcher) {
  const ch = new MessageChannel();
  const close = servePort(ch.port1, M, fetch);
  const answers: ShimAnswer[] = [];
  const waiters: (() => void)[] = [];
  ch.port2.onmessage = (e) => {
    answers.push(e.data as ShimAnswer);
    waiters.splice(0).forEach((w) => w());
  };
  const until = async (n: number) => {
    while (answers.length < n) await new Promise<void>((ok) => waiters.push(ok));
  };
  return { shim: ch.port2, answers, until, close };
}

test("the client answers a frame's requests for its one app version, whatever it asks", async () => {
  const asked: string[] = [];
  const s = served(async (manifest, r) => {
    asked.push(`${manifest} ${r.method} ${r.path} ${r.body ? new TextDecoder().decode(r.body) : "-"}`);
    return { status: 200, headers: [["Content-Type", "text/plain"]], body: new TextEncoder().encode("hi") };
  });
  s.shim.postMessage({ id: 1, method: "GET", path: "/", headers: [], body: null });
  // An `app` in the message changes nothing: the port's version is the one asked.
  s.shim.postMessage({ id: 2, method: "POST", path: "/_stitch/state", headers: [], body: new TextEncoder().encode("{}").buffer, app: OTHER });
  s.shim.postMessage({ id: 3, method: "GET", path: "//evil.example/", headers: [], body: null });
  s.shim.postMessage("nonsense");
  await s.until(3);
  expect(asked).toEqual([`${M} GET / -`, `${M} POST /_stitch/state {}`]);
  const by = new Map(s.answers.map((a) => [a.id, a]));
  const one = by.get(1)!;
  expect("body" in one && new TextDecoder().decode(one.body)).toBe("hi");
  expect("error" in by.get(3)! && by.get(3)).toMatchObject({ error: "not a path of the app's" });
  s.close();
});

test("a frame has at most MAX_PENDING requests waiting; a failed fetch fails its request", async () => {
  const hold: (() => void)[] = [];
  const s = served(
    (_m, r) =>
      new Promise((ok, err) => {
        if (r.path === "/fail") return err(new Error("connection closed"));
        hold.push(() => ok({ status: 200, headers: [], body: new Uint8Array() }));
      }),
  );
  for (let i = 1; i <= MAX_PENDING + 1; i++) s.shim.postMessage({ id: i, method: "GET", path: "/_stitch/events", headers: [], body: null });
  await s.until(1);
  expect(s.answers[0]).toEqual({ id: MAX_PENDING + 1, error: `busy: ${MAX_PENDING} requests waiting` });
  hold.forEach((h) => h());
  await s.until(MAX_PENDING + 1);
  s.shim.postMessage({ id: 99, method: "GET", path: "/fail", headers: [], body: null });
  await s.until(MAX_PENDING + 2);
  expect(s.answers.at(-1)).toEqual({ id: 99, error: "connection closed" });
  s.close();
});

test("the shim's window messages are read strictly", () => {
  expect(shimMessage({ type: "stitch-shim:ready", v: 1 })).toEqual({ type: "stitch-shim:ready", v: 1 });
  expect(shimMessage({ type: "stitch-shim:ready", v: 2 })).toBeNull();
  expect(shimMessage({ type: "stitch-shim:resize", height: 99999 })).toEqual({ type: "stitch-shim:resize", height: 1600 });
  expect(shimMessage({ type: "stitch-shim:resize", height: "9" })).toBeNull();
  expect(shimMessage({ type: "stitch-shim:failed", why: "x".repeat(400) })).toMatchObject({ why: "x".repeat(300) });
  expect(shimMessage({ type: "stitch:open-thread", id: "t" })).toBeNull();
  expect(shimMessage(null)).toBeNull();
});
