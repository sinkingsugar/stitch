import { describe, expect, test } from "bun:test";
import { alwaysTitle, grantOf } from "../src/approval";

describe("grantOf", () => {
  test("returns empty when a question grants nothing (e.g. edit_file outside place)", () => {
    expect(grantOf({ id: "q1", grant: [] })).toEqual([]);
    expect(grantOf({ id: "q1", grant: null })).toEqual([]);
    expect(grantOf({ id: "q1" })).toEqual([]);
    expect(grantOf(null)).toEqual([]);
  });

  test("returns the question's non-empty grant entries", () => {
    expect(grantOf({ id: "q1", grant: ["git push"] })).toEqual(["git push"]);
    expect(grantOf({ id: "q1", grant: ["cargo test", "git log"] })).toEqual(["cargo test", "git log"]);
    expect(alwaysTitle(["cargo test", "git log"])).toBe("Allow, and from then on: cargo test, git log");
  });

  test("hides Always for desktop handoffs even if grant is present", () => {
    expect(
      grantOf({
        id: "q2",
        grant: ["something"],
        desktop_handoff: { node: "desktop", handoff: "dh-1", target: "display:0" },
      }),
    ).toEqual([]);
  });

  test("falls back to attention questions only when row.question omits grant (older node)", () => {
    const attention = [
      { id: "q-push", grant: ["git push"] },
      { id: "q-edit", grant: [] },
    ];
    expect(grantOf({ id: "q-push" }, attention)).toEqual(["git push"]);
    expect(grantOf({ id: "q-edit" }, attention)).toEqual([]);
    expect(grantOf({ id: "q-unknown" }, attention)).toEqual([]);
    // An explicit empty grant from a newer node is authoritative and does not fall back.
    expect(grantOf({ id: "q-push", grant: [] }, attention)).toEqual([]);
  });
});
