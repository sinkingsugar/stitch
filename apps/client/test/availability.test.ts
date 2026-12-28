// Per-node availability (src/home/availability.ts): what it says of a node, its
// reads and writes through each host's source (the dashboard's
// /_stitch/live/availability, the client's Live and SetAvailability), and who
// may write.
import { afterEach, beforeEach, expect, test } from "bun:test";
import { effectiveOf, failed, nodes, powerOf, readAvailability, saving, setMode, type NodeAvailability } from "../src/home/availability";
import { Refused, setSource, src } from "../src/home/source";
import { availability } from "../src/dashboard/http";
import { clientSource } from "../src/home/state";
import { remoteSession } from "../src/remote";
import { MockConn } from "../src/mock";

const n = (node: string, over: Partial<NodeAvailability> = {}): NodeAvailability =>
  ({ node, mode: "auto", portable: false, power: "ac", percent: null, local: false, ...over });

const real = globalThis.fetch;
const dashboard = () => setSource({
  live: <T,>() => availability() as Promise<T>,
  looseEnds: async () => {},
  setAvailability: (node, mode) => availability({ node, mode }),
});
let before: typeof src;
beforeEach(() => { before = src; dashboard(); });
afterEach(() => { globalThis.fetch = real; nodes.value = []; failed.value = null; remoteSession.value = null; setSource(before); });
const serve = (f: (init: RequestInit) => Response | Promise<Response>) => {
  globalThis.fetch = (async (_: unknown, init: RequestInit) => f(init)) as unknown as typeof fetch;
};

test("effective status and power, the percent only when known", () => {
  expect(effectiveOf(n("a", { mode: "auto", portable: true }))).toBe("Portable");
  expect(effectiveOf(n("a"))).toBe("Always on");
  expect(powerOf(n("a", { power: "battery", percent: 80 }))).toBe("On battery · 80%");
  expect(powerOf(n("a", { percent: 0 }))).toBe("AC power · 0%");
  expect(powerOf(n("a", { power: "unknown" }))).toBe("Power unknown");
});

test("reads list this node first", async () => {
  serve(() => Response.json([n("a"), n("z", { local: true })]));
  await readAvailability();
  expect(nodes.value.map((x) => x.node)).toEqual(["z", "a"]);
});

test("a change posts the node and mode, and a read begun before it does not undo it", async () => {
  let release!: () => void;
  const held = new Promise<void>((r) => { release = r; });
  let body = "";
  serve(async (init) => {
    if (init.method !== "POST") { await held; return Response.json([n("a")]); }
    body = String(init.body);
    return Response.json([n("a", { mode: "portable", portable: true })]);
  });
  const stale = readAvailability();
  const change = setMode("a", "portable");
  expect(saving.value).toEqual({ a: "portable" });
  await change;
  release();
  await stale;
  expect(JSON.parse(body)).toEqual({ node: "a", mode: "portable" });
  expect(nodes.value[0]!.mode).toBe("portable");
  expect(saving.value).toEqual({});
});

test("a refused change is said and leaves the mode", async () => {
  nodes.value = [n("a")];
  serve(() => new Response("no such node", { status: 400 }));
  await setMode("a", "always");
  expect(failed.value).toBe("a: availability not changed: no such node");
  expect(nodes.value[0]!.mode).toBe("auto");
});

test("a node with no availability state shows nothing", async () => {
  nodes.value = [n("a")];
  serve(() => new Response("no such live state", { status: 404 }));
  await readAvailability();
  expect(nodes.value).toEqual([]);
});

test("a read the node refuses is told apart from a failed poll", async () => {
  serve(() => Response.json({ error: "not allowed" }, { status: 403 }));
  await expect(availability()).rejects.toThrow(Refused);
  nodes.value = [n("a")];
  serve(() => new Response("busy", { status: 500 }));
  await readAvailability();
  expect(nodes.value.length).toBe(1);
});

test("the client reads and writes over its connection; a read-only session only reads", async () => {
  // Do not install the application's long-lived refresh effects in the test process.
  setSource(clientSource(new MockConn(), { open: () => {}, answer: async () => {} }));
  await readAvailability();
  expect(nodes.value.map((x) => x.node)).toEqual(["desk", "devbox-1", "laptop"]);
  await setMode("desk", "portable");
  expect(nodes.value[0]).toMatchObject({ mode: "portable", portable: true });
  await setMode("desk", "auto");
  remoteSession.value = { remote: true, id: "s", label: "l", expires_at: "", read_only: true };
  expect(src.setAvailability).toBeUndefined();
  await setMode("desk", "portable");
  expect(nodes.value[0]!.mode).toBe("auto");
});
