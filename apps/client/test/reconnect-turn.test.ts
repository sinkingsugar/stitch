// `bun test`: a turn's `Ended` can be lost with the connection (a node
// restart). The turn this client still shows is over when the node, followed
// again, says none runs (issue 2k78: "Writing…" stayed, with no Continue).
import { expect, test } from "bun:test";
import type { Api, ConnState } from "../src/conn";
import type { Followed } from "../src/model";

const kept = new Map<string, string>();
(globalThis as any).localStorage ??= {
  getItem: (k: string) => kept.get(k) ?? null,
  setItem: (k: string, v: string) => void kept.set(k, v),
  removeItem: (k: string) => void kept.delete(k),
};
const S = await import("../src/store");
const { keepStore } = await import("./keep-store");

const ID = "reconnect-turn";

test("a turn whose end was lost with the connection is over once the node says none runs", async () => {
  let state: (s: ConnState) => void = () => {};
  let follow: (f: Followed) => void = () => {};
  const api = {
    call: async () => ({ Lines: [] }),
    follow: (_: string, f: (f: Followed) => void) => { follow = f; return () => {}; },
    listThreads: async () => ({ threads: [], places: [] }),
    thread: async () => null,
    transcript: async () => ({ entries: [], forked_from: null, start: 0, earlier: false }),
    live: async () => ({ node: "n" }),
    looseEnds: async () => {},
    schedule: async () => [],
    runsOn: async () => null,
    runners: async () => [],
    onState: (f: (s: ConnState) => void) => { state = f; },
    onThreadsChanged: () => {},
  } as unknown as Api;
  const idle = { turn: { running: false, queued: 0 } };
  const restore = keepStore();
  try {
    S.init(api);
    await S.select(ID);
    follow({ event: "Started" });
    // Said without a drop, the stream's own `Ended` is still to come.
    follow(idle);
    expect(S.turn.value).not.toBeNull();
    state("restarting");
    state("open");
    // Still running after a mere drop of the connection: kept.
    follow({ turn: { running: true, queued: 0 } });
    expect(S.turn.value).not.toBeNull();
    state("restarting");
    state("open");
    follow(idle);
    expect(S.turn.value).toBeNull();
  } finally {
    await restore();
  }
});
