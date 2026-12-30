// `bun test`: threads in the open (src/spaces): the reference, the reader's
// window, what may be said of sharing, and the reads against a fake node.
import { expect, test } from "bun:test";
import { behind, byAuthor, keep, lookFrom, merge, prepend, reference, sharing, type Kept, type OpenMessage, type OpenRead, type OpenThread } from "../src/spaces/logic";
import type { Request } from "../src/api/Request";
import { formatRoute, parseRoute } from "../src/route";

const kept = new Map<string, string>();
(globalThis as any).localStorage = { getItem: (k: string) => kept.get(k) ?? null, setItem: (k: string, v: string) => void kept.set(k, v), removeItem: (k: string) => void kept.delete(k) };
const P = await import("../src/spaces/state");

const by = { id: "m1", name: "Ada", machine: false };
const m = (i: number): OpenMessage => ({ record: `r${i}`, by, model: null, at: i, text: `${i}` });
const ms = (...i: number[]) => i.map(m);
const thread = (messages: number, more: Partial<OpenThread> = {}): OpenThread => ({ record: "abcdef012345678", title: "T", by, mine: null, messages, last: null, ...more });
const read = (from: number, messages: OpenMessage[], total: number): OpenRead => ({ thread: thread(total), from, messages });
const range = (a: number, b: number) => Array.from({ length: b - a + 1 }, (_, i) => a + i);

test("the reference an agent reads", () => {
  expect(reference("atlas team", "abcdef0123456789")).toBe("space:atlas team/abcdef012345");
});

test("a shared conversation's route", () => {
  const r = { kind: "shared" as const, space: "ab12", record: "cd34" };
  expect(formatRoute(r)).toBe("#/s/ab12/cd34");
  expect(parseRoute(formatRoute(r))).toEqual(r);
  expect(parseRoute("#/s/x/y")).toEqual({ kind: "home" });
});

test("by author: others by name, then oneself", () => {
  const who = (id: string, name: string, mine: string | null = null) => thread(1, { by: { id, name, machine: false }, mine });
  expect(byAuthor([who("2", "Zed"), who("1", "Me", "t1"), who("3", "Ada"), who("2", "Zed")]).map((a) => [a.name, a.you, a.threads.length]))
    .toEqual([["Ada", false, 1], ["Zed", false, 2], ["Me", true, 1]]);
});

test("a look overlaps what is held, is 1-based, and adds only what is new", () => {
  const w = { from: 1, messages: ms(...range(1, 8)) };
  expect(lookFrom(w)).toBe(4);
  expect(merge(w, read(4, ms(4, 5, 6, 7, 8), 8))).toEqual(w);
  expect(merge(w, read(4, ms(4, 5, 6, 7, 8, 9), 9))).toEqual({ from: 1, messages: ms(...range(1, 9)) });
  // A window that is not the start.
  const late = { from: 101, messages: ms(101, 102) };
  expect(lookFrom(late)).toBe(101);
  expect(merge(late, read(101, ms(101, 102, 103), 103))).toEqual({ from: 101, messages: ms(101, 102, 103) });
  expect(lookFrom({ from: 1, messages: [] })).toBe(1);
  expect(merge({ from: 1, messages: [] }, read(1, ms(1), 1))).toEqual({ from: 1, messages: ms(1) });
  expect(behind(w, read(4, [], 9))).toBe(true);
  expect(behind(w, read(4, [], 8))).toBe(false);
});

test("numbers that moved ask for all of it again", () => {
  const w = { from: 1, messages: ms(...range(1, 8)) };
  // One before the overlap hidden: the numbers shift.
  expect(merge(w, read(4, ms(5, 6, 7, 8), 7))).toBe("reload");
  // Shorter than what was asked from: the node answers from its end.
  expect(merge(w, read(3, [], 2))).toBe("reload");
  expect(merge(w, read(4, [], 3))).toBe("reload");
  // One that arrived late, inside the overlap, takes its place.
  expect(merge(w, read(4, ms(4, 5, 99, 6, 7, 8), 9))).toEqual({ from: 1, messages: ms(1, 2, 3, 4, 5, 99, 6, 7, 8) });
  expect(prepend({ from: 4, messages: ms(4, 5) }, read(1, ms(1, 2, 3, 4), 5))).toEqual({ from: 1, messages: ms(1, 2, 3, 4, 5) });
});

test("what is said of sharing one's own never claims more than is known", () => {
  const lists = { s1: [thread(3, { mine: "t1" })] };
  const k = (on: boolean, messages = 3): Kept => ({ thread: "t1", space: "s1", record: "abcdef012345678", on, messages });
  expect(sharing(["t2"], [], lists)).toEqual({ state: "none" });
  // The node does not say whether it is open: a copy this browser did not make is unknown.
  expect(sharing(["t1"], [], lists).state).toBe("unknown");
  expect(sharing(["t3", "t1"], [], lists).state).toBe("unknown"); // compacted since
  expect(sharing(["t1"], [k(true)], lists).state).toBe("on");
  expect(sharing(["t1"], [k(false)], lists).state).toBe("off");
  expect(sharing(["t1"], [k(false, 2)], lists).state).toBe("unknown"); // grew: opened again elsewhere
  expect(keep([k(true)], k(false))).toEqual([k(false)]);
});

// A node with one conversation, whose messages the test moves.
let held: number[] = [];
let down = false;
const asked: any[] = [];
P.init(async (req: Request) => {
  const op = (req as any).Space.op;
  asked.push(op);
  if (down) throw new Error("connection closed");
  const out = (v: unknown) => ({ Lines: [JSON.stringify(v)] });
  if (op.thread) {
    const { from, limit } = op.thread;
    const first = from == null ? Math.max(0, held.length - limit) : Math.min(from - 1, held.length);
    return out(read(first + 1, held.slice(first, first + limit).map(m), held.length));
  }
  if (op.threads) return out([thread(held.length, { mine: "t1" })]);
  if (op === "list") return out([{ id: "s1", name: "atlas" }]);
  if (op.open) return out(thread(0, { mine: op.open.thread }));
  if (op.close) throw new Error("that thread is not open to a space");
  throw new Error("?");
});
const seen = () => P.reading.value!.window!.messages.map((x) => x.at);

test("following: the last page, then only what is new, through a lost node", async () => {
  held = range(1, 130);
  const r = P.follow("s1", "abc", false);
  await r.look();
  expect(seen()).toEqual(range(31, 130));
  held.push(131);
  await r.look();
  expect(asked.at(-1).thread).toEqual({ space: "s1", thread: "abc", from: 126, limit: 500 });
  expect(seen()).toEqual(range(31, 131));
  down = true;
  await r.look();
  expect(P.reading.value!.error).toBe("connection closed");
  expect(seen()).toEqual(range(31, 131)); // what was shown stays
  down = false;
  held.push(132);
  await r.reconcile(); // on reconnect: all that is held, again
  expect(P.reading.value!.error).toBeNull();
  expect(seen()).toEqual(range(31, 132));
  await r.earlier();
  expect(seen()).toEqual(range(1, 132));
  // One hidden before the overlap: read again, none twice.
  held = held.filter((i) => i !== 2);
  await r.look();
  expect(seen()).toEqual(held);
  r.stop();
  expect(P.reading.value).toBeNull();
});

test("sharing keeps history out unless asked, and a stop already done is a stop", async () => {
  held = [1];
  await P.readSpaces();
  await P.share("s1", "t1", false);
  expect(asked.find((o) => o.open).open).toEqual({ space: "s1", thread: "t1", history: false, answer: false });
  expect(sharing(["t1"], P.kept.value, P.lists.value).state).toBe("on");
  await P.stopSharing(["t1"]);
  expect(sharing(["t1"], P.kept.value, P.lists.value).state).toBe("off");
});
