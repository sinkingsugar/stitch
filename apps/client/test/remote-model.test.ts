// `bun test` (in apps/client): per-node model listing and effective model
// resolution, clearing concrete picks on node switch, and carrying/clearing
// picks across remote turns.
import { afterEach, describe, expect, test } from "bun:test";
import type { Api } from "../src/conn";
import type { ThreadItem } from "../src/model";
import type { Request } from "../src/api/Request";

const kept = new Map<string, string>();
(globalThis as any).localStorage ??= {
  getItem: (k: string) => kept.get(k) ?? null,
  setItem: (k: string, v: string) => void kept.set(k, v),
  removeItem: (k: string) => void kept.delete(k),
};
const S = await import("../src/store");
const A = await import("../src/actions/state");
const H = await import("../src/home/state");

const row = (id: string, node: string, state = "idle"): ThreadItem => ({
  id, title: id, goal: id, node, started_on: node, place: "global", parent: null, parent_title: null,
  detached: false, read_only: false, pinned: false, app: null, state, outcome: null, said: state,
  question: null, started: null, last_step: null, model_calls: 0, cost: null, last_words: null, in_flight: null,
} as unknown as ThreadItem);

describe("remote node model resolution and picks", () => {
  afterEach(() => {
    H.attention.value = null;
    S.picks.value = {};
    S.newNode.value = null;
    S.selected.value = null;
    A.clearModelsCache();
  });

  test("models(node) caches per node and effectiveModel passes node", async () => {
    const calls: Request[] = [];
    const api = {
      call: async (req: Request) => {
        calls.push(req);
        if (typeof req === "object" && "Models" in req) {
          if (req.Models.node === "remote") {
            return { Models: { models: ["openai/gpt-6-astra"], problems: [], default: "openai/gpt-6-astra" } };
          }
          return { Models: { models: ["antigravity/gemini-4-neon"], problems: [], default: "antigravity/gemini-4-neon" } };
        }
        if (typeof req === "object" && "EffectiveModel" in req) {
          const n = req.EffectiveModel.node;
          return { Lines: [n === "remote" ? "openai/gpt-6-astra" : "antigravity/gemini-4-neon"] };
        }
        return "Ok";
      },
      stream: async () => {},
      follow: () => () => {},
      listThreads: async () => ({ threads: [], places: [] }),
      thread: async () => null,
      transcript: async () => ({ entries: [], forked_from: null }),
      live: async () => ({}),
      looseEnds: async () => {},
      schedule: async () => [],
      runsOn: async () => null,
      runners: async () => [],
      runOn: async () => "",
      onState: () => {},
      onThreadsChanged: () => {},
    } as unknown as Api;
    S.init(api);
    A.clearModelsCache();

    const local = await A.models(null);
    const remote = await A.models("remote");
    expect(local.default).toBe("antigravity/gemini-4-neon");
    expect(remote.default).toBe("openai/gpt-6-astra");
    // Second calls hit the per-node cache without extra RPCs.
    expect((await A.models(null)).default).toBe("antigravity/gemini-4-neon");
    expect((await A.models("remote")).default).toBe("openai/gpt-6-astra");
    expect(calls.filter((c) => typeof c === "object" && "Models" in c).length).toBe(2);

    expect(await A.effectiveModel(null, null, null, null)).toBe("antigravity/gemini-4-neon");
    expect(await A.effectiveModel(null, null, null, "remote")).toBe("openai/gpt-6-astra");
    expect(calls.at(-1)).toEqual({
      EffectiveModel: { thread: null, place: null, cwd: null, model: null, node: "remote" },
    });
  });

  test("clearConcretePick drops concrete models on node switch but keeps default/quick aliases", () => {
    A.pickModel("new", "antigravity/gemini-4-neon");
    A.clearConcretePick("new");
    expect(S.picks.value["new"]).toBeUndefined();

    A.pickModel("new", "default");
    A.clearConcretePick("new");
    expect(S.picks.value["new"]).toBe("default");

    A.pickModel("new", "quick");
    A.clearConcretePick("new");
    expect(S.picks.value["new"]).toBe("quick");
    A.pickModel("new", null);
  });

  test("newThread carries a picked model while the first turn runs, then clears it once persisted", async () => {
    let finish: () => void = () => {};
    const stepDone = new Promise<void>((r) => (finish = r));
    const streamed: Request[] = [];
    const api = {
      call: async () => "Ok",
      stream: async (req: Request, onReply: (r: unknown) => void) => {
        streamed.push(req);
        onReply({ Thread: "t-remote-new" });
        await stepDone;
        onReply({ ChatDone: { thread: "t-remote-new", stop: "end_turn" } });
      },
      follow: () => () => {},
      listThreads: async () => ({ threads: [row("t-remote-new", "remote")], places: [] }),
      thread: async () => row("t-remote-new", "remote"),
      transcript: async () => ({ entries: [], forked_from: null }),
      live: async () => ({}),
      looseEnds: async () => {},
      schedule: async () => [],
      runsOn: async () => "remote",
      runners: async () => [{ name: "remote", runs: true }],
      runOn: async () => "",
      onState: () => {},
      onThreadsChanged: () => {},
    } as unknown as Api;
    S.init(api);
    S.newNode.value = "remote";
    A.pickModel("new", "openai/gpt-6-astra");

    const sending = S.newThread("hello remote");
    for (let i = 0; i < 20 && S.selected.value !== "t-remote-new"; i++) await Bun.sleep(1);
    // Carried onto the named thread while the first turn runs.
    expect(S.picks.value["t-remote-new"]).toBe("openai/gpt-6-astra");
    expect(streamed[0]).toMatchObject({ Chat: { node: "remote", model: "openai/gpt-6-astra" } });

    finish();
    await sending;
    // Cleared once the remote turn completed and persisted it.
    expect(S.picks.value["new"]).toBeUndefined();
    expect(S.picks.value["t-remote-new"]).toBeUndefined();
  });

  test("send on a remote thread clears the pick after a completed turn but keeps it when queued", async () => {
    let stopReason = "end_turn";
    const api = {
      call: async () => "Ok",
      stream: async (_req: Request, onReply: (r: unknown) => void) => {
        onReply({ ChatDone: { thread: "t-r", stop: stopReason } });
      },
      follow: () => () => {},
      listThreads: async () => ({ threads: [row("t-r", "remote")], places: [] }),
      thread: async () => row("t-r", "remote"),
      transcript: async () => ({ entries: [], forked_from: null }),
      live: async () => ({ node: "local" }),
      looseEnds: async () => {},
      schedule: async () => [],
      runsOn: async () => "remote",
      runners: async () => [{ name: "remote", runs: true }],
      runOn: async () => "",
      onState: () => {},
      onThreadsChanged: () => {},
    } as unknown as Api;
    S.init(api);
    H.attention.value = { node: "local", at: "", questions: [], failed: [], reported: [] } as any;
    await S.refresh();
    await S.select("t-r");

    // Queued (peer offline): pick stays visible until the turn runs.
    stopReason = "queued";
    A.pickModel("t-r", "openai/gpt-6-astra");
    await S.send("queued message", [], true);
    expect(S.picks.value["t-r"]).toBe("openai/gpt-6-astra");

    // Completed turn: pick clears so EffectiveModel reflects the persisted choice.
    stopReason = "end_turn";
    await S.send("live message", [], true);
    expect(S.picks.value["t-r"]).toBeUndefined();
  });
});

const stub = {
  stream: async () => {}, follow: () => () => {}, listThreads: async () => ({ threads: [], places: [] }),
  thread: async () => null, transcript: async () => ({ entries: [], forked_from: null }), live: async () => ({}),
  looseEnds: async () => {}, schedule: async () => [], runsOn: async () => null, runners: async () => [],
  runOn: async () => "", onState: () => {}, onThreadsChanged: () => {},
};
describe("default model pool reroll", () => {
  test("modelPool is asked once per place; rerollModel returns the shown model", async () => {
    const calls: string[] = [];
    let at = 0;
    const pool = ["a/one", "b/two"];
    S.init({
      ...stub,
      call: async (req: Request) => {
        if (typeof req === "object" && "ModelSettings" in req) {
          calls.push(req.ModelSettings.input);
          const i = JSON.parse(req.ModelSettings.input);
          if (i.action === "reroll") at = (at + 1) % pool.length;
          return { Lines: i.action === "pool" ? pool : [pool[at]] };
        }
        return "Ok";
      },
    } as unknown as Api);
    A.clearModelPools();
    expect(await A.modelPool(null)).toEqual(pool);
    expect(await A.modelPool(null)).toEqual(pool);
    expect(await A.modelPool("home")).toEqual(pool);
    expect(calls).toEqual([
      '{"action":"pool","role":"default","place":null,"node":null}',
      '{"action":"pool","role":"default","place":"home","node":null}',
    ]);
    expect(await A.rerollModel("home")).toBe("b/two");
    expect(await A.rerollModel("home")).toBe("a/one");
    expect(calls.at(-1)).toBe('{"action":"reroll","role":"default","place":"home","node":null}');
  });

  test("a failed pool request is not cached", async () => {
    let n = 0;
    S.init({ ...stub, call: async () => { if (n++ === 0) throw new Error("no"); return { Lines: ["x/y"] }; } } as unknown as Api);
    A.clearModelPools();
    await expect(A.modelPool(null)).rejects.toThrow();
    await Promise.resolve();
    expect(await A.modelPool(null)).toEqual(["x/y"]);
  });
});
