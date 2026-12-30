// `bun test`: mirrored remote turns keep their streamed text across tool
// results, never drop `TurnStatus` while a passed-on `Chat` runs, and ignore
// trailing duplicate frames after a passed-on `Chat` finishes.
import { expect, test } from "bun:test";
import type { Api } from "../src/conn";
import type { Reply } from "../src/api/Reply";
import type { Entry, Followed, ThreadItem } from "../src/model";

const kept = new Map<string, string>();
(globalThis as any).localStorage ??= {
  getItem: (k: string) => kept.get(k) ?? null,
  setItem: (k: string, v: string) => void kept.set(k, v),
  removeItem: (k: string) => void kept.delete(k),
};
const S = await import("../src/store");
const { attention } = await import("../src/home/state");
const { keepStore } = await import("./keep-store");

const row = (id: string, node: string): ThreadItem => ({
  id, title: id, goal: "", node, started_on: node, place: "p", parent: null, parent_title: null, detached: false,
  read_only: false, app: null, state: "working", outcome: null, said: "working", question: null, started: "2026-12-30T10:00:00Z",
  last_step: "2026-12-30T11:00:00Z", model_calls: 1, cost: 1, last_words: null, in_flight: null, unread: false,
} as unknown as ThreadItem);

const user = (text: string): Entry => ({ n: 0, kind: "user", from: null, at: "2026-12-30T10:00:00Z", text, images: [] });
const asst = (text: string): Entry => ({ n: 1, kind: "assistant", from: null, at: "2026-12-30T10:01:00Z", text, images: [] });

const shown = () => S.entries.value
  .filter((e) => !(e.kind === "live-assistant" && !e.text))
  .map((e) => ("call" in e ? e.call : "text" in e ? e.text : e.kind));

async function opened(id: string, node = "peer-a") {
  let push: (f: Followed) => void = () => {};
  let transcriptReads = 0;
  const chats: ((r: Reply) => void)[] = [];
  const ends: (() => void)[] = [];
  const n = {
    stored: [user("hello")] as Entry[],
    reads: () => transcriptReads,
    chats,
    ends,
    push: (f: Followed) => push(f),
  };
  const api = {
    call: async () => ({ Lines: [] }),
    stream: (_: unknown, on: (r: Reply) => void) => {
      chats.push(on);
      return new Promise<void>((r) => ends.push(r));
    },
    follow: (_: string, f: (e: Followed) => void) => { push = f; return () => {}; },
    listThreads: async () => ({ threads: [row(id, node)], places: [] }),
    thread: async () => null,
    transcript: async () => {
      transcriptReads++;
      return { entries: n.stored.slice(), forked_from: null, start: 0, earlier: false };
    },
    live: async () => ({ node: "here" }),
    looseEnds: async () => {},
    schedule: async () => [],
    onState: () => {},
    onThreadsChanged: () => {},
    listApps: async () => [],
    runsOn: async () => null,
    runners: async () => [{ name: node, runs: true }],
  } as unknown as Api;
  S.init(api);
  attention.value = { node: "here", items: [] } as any;
  S.threads.value = [row(id, node)];
  await S.select(id);
  return n;
}

test("mirrored remote ToolResult keeps streamed text instead of erasing it via unsynced reload", async () => {
  const restore = keepStore();
  try {
    const n = await opened("t-remote-tool");
    const readsBefore = n.reads();

    n.push({ event: "Started", remote: true });
    n.push({ event: { Text: "checking files" }, remote: true });
    n.push({ event: { ToolCall: "$ cargo test" }, remote: true });
    n.push({ event: { ToolResult: { ok: true, output: "ok" } }, remote: true });

    // Wait past reloadSoon's 300 ms debounce: no unsynced transcript reload may run.
    await new Promise((r) => setTimeout(r, 420));
    expect(n.reads()).toBe(readsBefore);
    expect(shown()).toEqual(["hello", "checking files", "$ cargo test"]);
    expect(S.turn.value).not.toBeNull();

    // Once the remote turn ends (synced on the node), Ended clears turn and reloads.
    n.stored = [user("hello"), asst("all green")];
    n.push({ event: "Ended", remote: true });
    await new Promise((r) => setTimeout(r, 420));
    expect(S.turn.value).toBeNull();
    expect(n.reads()).toBeGreaterThan(readsBefore);
    expect(shown()).toEqual(["hello", "all green"]);
  } finally {
    await restore();
  }
});

test("TurnStatus updates are not dropped while a passed-on Chat streams, and trailing remote frames are ignored", async () => {
  const restore = keepStore();
  try {
    const n = await opened("t-remote-pass");
    // Remote turn already running when user sends a passed-on message.
    n.push({ turn: { running: true, queued: 0 } });
    expect(S.turnStatus.value).toEqual({ running: true, queued: 0 });

    const sending = S.send("follow up", [], true);
    await new Promise((r) => setTimeout(r, 10));
    expect(n.chats.length).toBe(1);

    // Mirrored event during passing is suppressed, but TurnStatus still updates.
    n.push({ event: { Text: "duplicate mirrored" }, remote: true });
    n.chats[0]!({ Chat: { Text: "streamed answer" } });
    n.push({ turn: { running: false, queued: 0 } });
    expect(S.turnStatus.value).toEqual({ running: false, queued: 0 });

    // Finish the passed-on request.
    n.stored = [user("hello"), asst("streamed answer")];
    n.ends[0]!();
    await sending;
    expect(S.turn.value).toBeNull();

    // A delayed mirrored frame from the same finished turn does not reopen `turn`.
    n.push({ turn: { running: true, queued: 0 } });
    // Reset back to test the post-pass guard before idle status clears it:
    const sending2 = S.send("second", [], true);
    await new Promise((r) => setTimeout(r, 10));
    n.ends[1]!();
    await sending2;
    expect(S.turn.value).toBeNull();
    n.push({ event: { Text: "late duplicate" }, remote: true });
    expect(S.turn.value).toBeNull();

    // A fresh remote Started clears the guard and streams normally.
    n.push({ event: "Started", remote: true });
    n.push({ event: { Text: "new remote turn" }, remote: true });
    expect(S.turn.value?.phase).toBe("writing");
    expect(shown()).toContain("new remote turn");
  } finally {
    await restore();
  }
});
