// `bun test`: a message woven into a running turn shows live where the node
// writes it, after the step it was read after and before the next one's text
// (issue …-nk5j; src/store.ts `apply`, `reload`, `send`).
import { afterEach, expect, test } from "bun:test";
import type { Api } from "../src/conn";
import type { LiveEvent } from "../src/api/LiveEvent";
import type { Reply } from "../src/api/Reply";
import type { Entry, ThreadItem } from "../src/model";

const kept = new Map<string, string>();
(globalThis as any).localStorage ??= {
  getItem: (k: string) => kept.get(k) ?? null,
  setItem: (k: string, v: string) => void kept.set(k, v),
  removeItem: (k: string) => void kept.delete(k),
};
const S = await import("../src/store");
const { attention } = await import("../src/home/state");

const row = (id: string, node: string): ThreadItem => ({
  id, title: id, goal: "", node, started_on: node, place: "p", parent: null, parent_title: null, detached: false,
  read_only: false, app: null, state: "working", outcome: null, said: "working", question: null, started: "2026-12-22T10:00:00Z",
  last_step: "2026-12-22T11:00:00Z", model_calls: 1, cost: 1, last_words: null, in_flight: null, unread: false,
} as unknown as ThreadItem);

const now = () => new Date().toISOString();
const user = (text: string, at = now()): Entry => ({ n: 0, kind: "user", from: null, at, text, images: [] });
const asst = (text: string): Entry => ({ n: 0, kind: "assistant", from: null, at: now(), text, images: [] });
const tool = (call: string, output: string): Entry => ({ n: 0, kind: "tool", at: now(), name: "", call, result: { ok: true, output } });

/** What the transcript shows, a line an entry. */
const shown = () => S.entries.value
  .filter((e) => !(e.kind === "live-assistant" && !e.text))
  .map((e) => ("call" in e ? e.call : "text" in e ? e.text : e.kind));

/** The thread `id`, run by `node`, open in a client of node "here". */
async function opened(id: string, node = "here") {
  let live: (e: LiveEvent) => void = () => {};
  const chats: ((r: Reply) => void)[] = [];
  const n = {
    stored: [user("first", "2026-12-22T10:00:00Z")] as Entry[],
    /** Held until released, when set: a read of the transcript. */
    gate: null as Promise<void> | null,
    /** The replies a `Chat` streams: the first one's, the second's. */
    chats,
    ends: [] as (() => void)[],
    live: (...es: LiveEvent[]) => es.forEach((e) => live(e)),
  };
  const api = {
    call: async () => ({ Lines: [`sent to thread ${id}, on ${node}: woven into its running turn`] }),
    stream: (_: unknown, on: (r: Reply) => void) => { chats.push(on); return new Promise<void>((r) => n.ends.push(r)); },
    follow: (_: string, f: (e: unknown) => void) => { live = (event) => f({ event }); return () => {}; },
    listThreads: async () => ({ threads: [row(id, node)], places: [] }),
    thread: async () => null,
    transcript: async () => { const entries = n.stored.slice(); await n.gate; return { entries, forked_from: null, start: 0, earlier: false }; },
    live: async () => ({ node: "here" }),
    looseEnds: async () => {},
    schedule: async () => [],
    runsOn: async () => null,
    runners: async () => [{ name: node, runs: true }],
    runOn: async () => "",
    onState: () => {},
    onThreadsChanged: () => {},
  } as unknown as Api;
  S.selected.value = null;
  S.init(api);
  await S.refresh();
  attention.value = { ...(attention.value ?? {}), node: "here" } as typeof attention.value;
  await S.select(id);
  return n;
}

afterEach(() => {
  S.selected.value = null;
  S.entries.value = [];
  S.turn.value = null;
  attention.value = null;
});

test("a transcript read before the node wrote the message keeps it above what follows it", async () => {
  const n = await opened("woven-reload");
  n.live("Started", { ToolCall: "$ make" });
  await S.send("look at the logs");
  n.live({ ToolResult: { ok: true, output: "ok" } }, { Note: "look at the logs" }, { Text: "Look" });
  // The step it follows is written; the message is with the next one.
  n.stored.push(tool("$ make", "ok"));
  let release = () => {};
  n.gate = new Promise((r) => (release = r));
  const read = S.reloadOpen();
  n.live({ Text: "ing" }, { ToolCall: "$ tail log" });
  release();
  await read;
  expect(shown()).toEqual(["first", "$ make", "look at the logs", "Looking", "$ tail log"]);
  // Then the node has the message with its step: the same.
  n.stored.push(user("look at the logs"), asst("Looking"), tool("$ tail log", "ok"));
  n.gate = null;
  await S.reloadOpen();
  expect(shown()).toEqual(["first", "$ make", "look at the logs", "Looking", "$ tail log"]);
});

test("a message with a file, woven in, goes where the turn read it", async () => {
  const n = await opened("woven-file");
  n.live("Started", { ToolCall: "$ make" });
  // A `Chat`, which the node relays to the running turn.
  void S.send("see this", [{ hash: "blake3:0", type: "text/plain", name: "a.txt", bytes: 1 }] as never);
  await Bun.sleep(0);
  // One sent after it, read before it (its file took longer).
  await S.send("and this");
  n.live({ ToolResult: { ok: true, output: "ok" } }, { Note: "and this" }, { Text: "One." }, { ToolCall: "$ ls" });
  expect(shown()).toEqual(["first", "$ make", "and this", "One.", "$ ls", "see this"]);
  n.live({ ToolResult: { ok: true, output: "" } }, { Note: "see this" }, { Text: "Two." });
  expect(shown()).toEqual(["first", "$ make", "and this", "One.", "$ ls", "see this", "Two."]);
});

test("a model call sent again leaves a waiting message last", async () => {
  const n = await opened("woven-retry");
  n.live("Started");
  await S.send("wait for it");
  n.live({ Retry: "connection reset" }, { Text: "Again." }, { ToolCall: "$ ls" });
  expect(shown()).toEqual(["first", "retrying: connection reset", "Again.", "$ ls", "wait for it"]);
});

test("messages woven into a turn another node runs go where it read them", async () => {
  const n = await opened("woven-away", "there");
  void S.send("one");
  await Bun.sleep(5);
  void S.send("two");
  await Bun.sleep(5);
  expect(n.chats).toHaveLength(2);
  // Each chat streams that node's turn, the same one.
  const both = (r: Reply) => n.chats.forEach((on) => on(r));
  both({ Text: "Making." });
  both({ ToolCall: "$ make" });
  both({ ToolResult: { ok: true, output: "ok" } });
  both({ Note: "one" });
  both({ Note: "two" });
  both({ Text: "Both read." });
  expect(shown()).toEqual(["first", "Making.", "$ make", "one", "two", "Both read."]);
  n.stored.push(asst("Making."), tool("$ make", "ok"), user("one\ntwo"), asst("Both read."));
  n.ends.forEach((end) => end());
  await Bun.sleep(400);
  expect(shown()).toEqual(["first", "Making.", "$ make", "one\ntwo", "Both read."]);
});

const head = 'Ada, a teammate, wrote this in the space "atlas", which this thread is open to. Ada is not your user.';
const note = `[Stitch: ${head}]\nhello`;

test("a teammate's message live is read from the transcript, which says who sent it", async () => {
  const n = await opened("woven-mate");
  n.stored.push({ ...user(note), from: "teammate:ab:Ada" } as Entry);
  n.live({ Note: note });
  expect(shown()).toEqual(["first"]); // no raw note meanwhile
  await Bun.sleep(400);
  expect(shown()).toEqual(["first", note]);
  expect(S.entries.value[1]).toMatchObject({ kind: "user", from: "teammate:ab:Ada" });
});

test("what only looks a little like it stays a note as it came", async () => {
  const n = await opened("woven-lookalike");
  const notes = [`see ${note}`, "[Stitch: Ada wrote this]\nhello", note.replace("Ada is not", "Bob is not")];
  for (const text of notes) n.live({ Note: text });
  expect(shown()).toEqual(["first", ...notes]);
});

test("the user's own words in that shape are theirs, woven in as typed", async () => {
  const n = await opened("woven-own");
  n.live("Started", { ToolCall: "$ make" });
  await S.send(note);
  n.live({ Note: note });
  await Bun.sleep(400);
  expect(S.entries.value.filter((e) => e.kind === "user" && e.text === note)).toHaveLength(1);
});
