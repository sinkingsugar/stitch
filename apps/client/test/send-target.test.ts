// `bun test`: a message goes to the thread it was submitted in (issue 2026-12-16T083207Z-gamer-zrwz),
// not the one open when it is finally sent (held for an offline owner, then released).
import { expect, test } from "bun:test";
import type { Api } from "../src/conn";
import type { Request } from "../src/api/Request";
import type { ThreadItem } from "../src/model";
import * as O from "../src/transcript/outbox";

const kept = new Map<string, string>();
(globalThis as any).localStorage ??= {
  getItem: (k: string) => kept.get(k) ?? null,
  setItem: (k: string, v: string) => void kept.set(k, v),
  removeItem: (k: string) => void kept.delete(k),
};
const S = await import("../src/store");

// Unique IDs: the store module is shared by the whole suite, and a message left in a thread's outbox would show in another file's "a".
const A = "send-target-a";
const B = "send-target-b";
const row = (id: string): ThreadItem => ({
  id, title: "T " + id, goal: "", node: "n", started_on: "n", place: "p", parent: null, parent_title: null, detached: false,
  read_only: false, app: null, state: "idle", outcome: null, said: "idle", question: null, started: "2026-11-13T10:00:00Z",
  last_step: "2026-11-13T11:00:00Z", model_calls: 1, cost: 1, last_words: null, in_flight: null, unread: false,
} as unknown as ThreadItem);

test("a message held back and released after switching threads goes to its own thread", async () => {
  const sent: Request[] = [];
  const api = {
    call: async (r: Request) => { sent.push(r); return { Lines: ["sent"] }; },
    stream: async (r: Request) => { sent.push(r); },
    follow: () => () => {},
    listThreads: async () => ({ threads: [row(A), row(B)], places: [] }),
    thread: async () => null,
    transcript: async () => ({ entries: [], forked_from: null }),
    live: async () => ({ node: "n" }),
    looseEnds: async () => {},
    schedule: async () => [],
    runsOn: async () => null,
    runners: async () => [],
    runOn: async () => "",
    onState: () => {},
    onThreadsChanged: () => {},
  } as unknown as Api;
  try {
    S.selected.value = null;
    S.init(api);
    await S.refresh();
    await S.select(A);
    S.offlineOwner.value = { thread: A, node: "n", text: "for a", files: [], scopes: [] };
    await S.select(B);
    await S.resolveOffline(null);
    const sends = sent.filter((r) => typeof r === "object" && "Send" in r) as Extract<Request, { Send: unknown }>[];
    expect(sends.map((s) => s.Send.thread)).toEqual([A]);
    // Not shown in b's transcript.
    expect(O.locals(S.entries.value).map((e) => e.text)).toEqual([]);
  } finally {
    // Leave no state behind: drain A's outbox (opening it takes it), then close.
    S.offlineOwner.value = null;
    await S.select(A);
    S.selected.value = null;
    S.entries.value = [];
  }
});
