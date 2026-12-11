// `bun test`: a thread's context size as rows say it (src/context.ts),
// the same words as the node's `window::context_said`.
import { describe, expect, test } from "bun:test";
import { contextSaid, overWindow, shortTokens } from "../src/context";

describe("context size", () => {
  test("short counts", () => {
    expect(shortTokens(950)).toBe("950");
    expect(shortTokens(1_500)).toBe("1.5k");
    expect(shortTokens(2_000)).toBe("2k");
    expect(shortTokens(312_400)).toBe("312k");
    expect(shortTokens(1_000_000)).toBe("1M");
    expect(shortTokens(1_048_576)).toBe("1M");
    expect(shortTokens(1_114_196)).toBe("1.1M");
  });

  test("beside the window, over it marked, none without a size", () => {
    expect(contextSaid({ context_tokens: 1_114_196, context_window: 1_000_000 })).toBe("~1.1M / 1M tokens (over)");
    expect(contextSaid({ context_tokens: 84_000, context_window: 200_000 })).toBe("~84k / 200k tokens");
    expect(contextSaid({ context_tokens: 312_000, context_window: null })).toBe("~312k tokens");
    expect(contextSaid({})).toBe("");
    expect(overWindow({ context_tokens: 1_114_196, context_window: 1_000_000 })).toBe(true);
    expect(overWindow({ context_tokens: 10, context_window: null })).toBe(false);
  });
});
