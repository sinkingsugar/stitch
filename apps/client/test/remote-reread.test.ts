// `bun test`: a thread another node runs streams nothing here: what it wrote
// arrives by sync, so the open transcript is read again when its row moves
// (the note of a turn cut by that node's restart, issue 2k78).
import { expect, test } from "bun:test";
import type { Api } from "../src/conn";
import type { ThreadItem } from "../src/model";
import { attention } from "../src/home/state";

const kept = new Map<string, string>();
(globalThis as any).localStorage ??= {
  getItem: (k: string) => kept.get(k) ?? null,
  setItem: (k: string, v: string) => void kept.set(k, v),
  removeItem: (k: string) => void kept.delete(k),
};
const S = await import("../src/store");
const { keepStore } = await import("./keep-store");

const ID = "remote-reread";
const row = (state: string, last_step: string) => ({ id: ID, title: "T", node: "other", state, last_step, unread: false }) as unknown as ThreadItem;

test("the open transcript of another node's thread is read again when its row moves", async () => {
  let entries: unknown[] = [];
  const api = {
    call: async () => ({ Lines: [] }),
    follow: () => () => {},
    listThreads: async () => ({ threads: S.threads.value, places: [] }),
    thread: async () => null,
    transcript: async () => ({ entries, forked_from: null, start: 0, earlier: false }),
    live: async () => ({ node: "here" }),
    looseEnds: async () => {},
    schedule: async () => [],
    runsOn: async () => null,
    runners: async () => [],
    onState: () => {},
    onThreadsChanged: () => {},
  } as unknown as Api;
  const restore = keepStore();
  try {
    S.init(api);
    attention.value = { node: "here" } as typeof attention.value;
    S.threads.value = [row("working", "2026-01-01T00:00:00Z")];
    await S.select(ID);
    expect(S.entries.value).toEqual([]);
    entries = [{ n: 0, kind: "note", at: "2026-01-01T00:00:01Z", suspended: true, text: "cut" }];
    S.threads.value = [row("idle", "2026-01-01T00:00:01Z")];
    await Bun.sleep(600);
    expect(S.entries.value.map((e) => e.kind)).toEqual(["note"]);
  } finally {
    await restore();
  }
});
