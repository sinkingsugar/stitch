// `bun test`: making, joining and looking after spaces from the client
// (src/spaces/admin.ts), on a fake node.
import { beforeEach, expect, test } from "bun:test";
import type { Request } from "../src/api/Request";
import { formatRoute, parseRoute } from "../src/route";

const kept = new Map<string, string>();
(globalThis as any).localStorage ??= { getItem: (k: string) => kept.get(k) ?? null, setItem: (k: string, v: string) => void kept.set(k, v), removeItem: (k: string) => void kept.delete(k) };
(globalThis as any).sessionStorage ??= (globalThis as any).localStorage;
const P = await import("../src/spaces/state");
const A = await import("../src/spaces/admin");
const { where } = await import("../src/remote");

let asked: any[] = [];
let answers: Record<string, (op: any) => unknown> = {};
const node = async (req: Request) => {
  const op = (req as any).Space.op;
  asked.push(op);
  const name = typeof op === "string" ? op : Object.keys(op)[0]!;
  const f = answers[name];
  if (!f) throw new Error(`not expected: ${name}`);
  return { Lines: [JSON.stringify(await f(op[name]))] };
};
beforeEach(() => {
  where.value = "local";
  P.init(node);
  asked = [];
  answers = { list: () => [{ id: "s1", name: "atlas" }], threads: () => [] };
  A.requests.value = [];
  A.changing.value = null;
  A.dismissJoin();
});
const bea = { request: "r1", space: { id: "s1", name: "atlas" }, who: { id: "mid-b", name: "bea", machine: false }, words: "one two three", reads_history: true, second: true };

test("the spaces' route", () => {
  expect(formatRoute({ kind: "spaces" })).toBe("#/spaces");
  expect(parseRoute("#/spaces")).toEqual({ kind: "spaces" });
  expect(parseRoute("#/spaces/x")).toEqual({ kind: "home" });
});

test("names as the node takes them, and a ticket as pasted", () => {
  expect(A.nameError("Our team")).toBeNull();
  for (const bad of ["", "a\nb", "é".repeat(33)]) expect(A.nameError(bad)).not.toBeNull();
  expect(A.cleanTicket('  "stitchspace1abc\n  def" ')).toBe("stitchspace1abcdef");
});

test("who waits is only listed: nobody is let in until asked for, and never to act", async () => {
  let waiting = [bea];
  answers.requests = () => waiting;
  answers.admit = () => { waiting = []; return null; };
  await A.readRequests();
  await A.readRequests();
  expect(A.requests.value).toEqual([bea]);
  expect(asked.every((o) => o.requests)).toBe(true);
  await A.admit("r1", false);
  expect(asked.find((o) => o.admit).admit).toEqual({ request: "r1", yes: false, can_act: false });
  expect(A.requests.value).toEqual([]);
});

test("a join is followed through a slow yes and a lost call, and kept for a reload", async () => {
  const waiting = { waiting: { inviter: "ada", words: "one two three" } };
  let n = 0;
  answers.join = () => ({ join: "j1", state: waiting });
  answers.joined = () => {
    if (++n === 1) return { join: "j1", state: waiting }; // the node's 12 s passed
    if (n === 2) throw new Error("connection closed");
    return { join: "j1", state: { joined: { id: "s1", name: "atlas" } } };
  };
  await A.startJoin(" tick et ", "bea", "");
  expect(asked[0].join).toEqual({ ticket: "ticket", name: null, as_name: "bea" });
  expect(A.join.value).toEqual({ id: "j1", state: waiting });
  expect(JSON.parse((globalThis as any).sessionStorage.getItem("stitch.join"))).toEqual(A.join.value); // for a reload
  await A.follow(); // the one going on already
  await Bun.sleep(2100);
  expect(n).toBe(3);
  expect(A.join.value!.state).toEqual({ joined: { id: "s1", name: "atlas" } });
  expect(A.going(A.join.value!.state)).toBe(false);
  expect(asked.some((o) => o === "list")).toBe(true);
});

test("a join the node forgot says so", async () => {
  answers.join = () => ({ join: "j2", state: { waiting: { inviter: "ada", words: "w" } } });
  answers.joined = () => { throw new Error("no join `j2` here"); };
  await A.startJoin("t", "bea", "mine");
  await Bun.sleep(10);
  expect((A.join.value!.state as { failed: string }).failed).toContain("restarted");
});

test("a change is made only as it was shown, and a refused one is looked at again", async () => {
  const preview = { change: { remove: { member: "mid-b" } }, destination: "atlas", who: bea.who, stays: 1, cut: 0, unasked: [], admins: [], carried: [], notice: ["bea is out"], confirm: "abc" };
  answers.change = () => preview;
  answers.make = () => { throw new Error("what was approved is not what would be done now: look at it again"); };
  answers.show = () => ({});
  await A.make(); // nothing shown: nothing made
  expect(asked).toEqual([]);
  await A.preview("s1", preview.change);
  expect(asked.some((o) => o.make)).toBe(false);
  await A.make();
  expect(asked.find((o) => o.make).make).toEqual({ space: "s1", change: preview.change, confirm: "abc" });
  expect(A.changing.value).toMatchObject({ preview: null, done: null });
  expect(A.changing.value!.error).toContain("look at it again");
  expect(A.outcome({ told: [], untold: [], gone: false, waits: true })).toContain("keeps trying");
  expect(A.outcome({ told: [], untold: [{ member: bea.who, why: "away" }], gone: false, waits: false })).toContain("bea (away)");
});

test("the node's words lose their terminal commands, not their sense", () => {
  const cases = [
    ['You are its only admin. Make a second one: stitch space admin add "v1 team" <member>', "You are its only admin. Make a second one: “Make admin”"],
    ['make another one first (`stitch space admin add "a b" <member>`)', "make another one first (“Make admin”)"],
    ['`stitch space admin add "a b" ada` settles it', "“Make admin” settles it"],
    ['First bea, an admin too, takes them over: `stitch space admin drop "a b" ada`, on their node. Then leave', "First bea, an admin too, takes them over: “Remove admin role” next to ada, on their computer. Then leave"],
    ['You are leaving it: it goes from here once another member is told (`stitch space leave "a b"` tries now; with `--forget`, it goes now and nobody is told).', "You are leaving it: it goes from here once another member is told."],
    ["Go on in a new space (`stitch space create`).", "Go on in a new space."],
    ["Only you. Nothing shared.", "Only you. Nothing shared."],
  ];
  for (const [node, web] of cases) expect(A.webText(node!)).toBe(web!);
});

const times = (what: string) => asked.filter((o) => (typeof o === "string" ? o : Object.keys(o)[0]) === what).length;

test("with no space the list is read once a period however many ask, and nobody is looked for", async () => {
  answers.list = () => [];
  await P.readSpaces(true);
  asked = [];
  const stop = [P.watchSpaces(200), P.watchSpaces(200)];
  const none = A.watchRequests(false);
  // What a thread's share chip reads: no list of spaces of its own.
  await P.readLists();
  await Bun.sleep(100);
  expect(times("list")).toBe(0); // just read: not again yet
  await Bun.sleep(400);
  expect(times("list")).toBeGreaterThanOrEqual(1);
  expect(times("list")).toBeLessThanOrEqual(2);
  expect(asked.every((o) => o === "list")).toBe(true);
  stop.forEach((f) => f());
  expect(none).toBeUndefined();
});

test("after a change the list is read anew, past one already on its way", async () => {
  let held: { id: string; name: string }[] = [];
  let release!: () => void;
  const gate = new Promise<void>((r) => (release = r));
  let n = 0;
  answers.list = async () => { const now = held; if (++n === 1) await gate; return now; };
  const before = P.readSpaces();
  const also = P.readSpaces();
  held = [{ id: "s2", name: "new" }]; // created, joined or left meanwhile
  const after = P.readAll(true);
  release();
  await Promise.all([before, also, after]);
  expect(times("list")).toBe(2);
  expect(P.spaces.value).toEqual(held);
});

test("with a space, who waits is looked for", async () => {
  answers.requests = () => [bea];
  const stop = A.watchRequests(true)!;
  await Bun.sleep(10);
  expect(times("requests")).toBe(1);
  expect(A.requests.value).toEqual([bea]);
  stop();
});
