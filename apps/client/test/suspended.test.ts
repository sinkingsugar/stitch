import { expect, test } from "bun:test";
import type { Entry } from "../src/model";
import { offersContinue } from "../src/transcript/suspended";
import { optimistic } from "../src/store";

const at = "2026-01-01T00:00:00Z";
const user = (from = "user@a", more: object = {}): Entry => ({ n: 0, kind: "user", from, at, text: "go", images: [], ...more });
const cut: Entry = { n: 1, kind: "note", at, suspended: true, text: "Stitch restarted or was stopped before this turn finished." };
const idle = { running: false, canSend: true, room: false };

test("a cut turn at the transcript's end offers to continue", () => {
  expect(offersContinue([user(), cut], idle)).toBe(true);
  expect(offersContinue([cut], idle)).toBe(true);
});

test("not once anything follows, the optimistic message included", () => {
  expect(offersContinue([user(), cut, optimistic("Continue", [])], idle)).toBe(false);
  expect(offersContinue([user(), cut, user()], idle)).toBe(false);
});

test("not for another note, a running turn, a reader, or a room", () => {
  expect(offersContinue([user(), { n: 1, kind: "note", at, text: "x" }], idle)).toBe(false);
  expect(offersContinue([], idle)).toBe(false);
  expect(offersContinue([user(), cut], { ...idle, running: true })).toBe(false);
  expect(offersContinue([user(), cut], { ...idle, canSend: false })).toBe(false);
  expect(offersContinue([user(), cut], { ...idle, room: true })).toBe(false);
});

test("not on a participant's turn the room relayed, which resumes by itself", () => {
  const relayed = user("user@a", { room_turn: { room: "r", upto: "m1", slug: "p" } });
  expect(offersContinue([relayed, cut], idle)).toBe(false);
  expect(offersContinue([relayed, user("thread x"), cut], idle)).toBe(false);
  // Typed to the participant alone, after the room's turn: the user's.
  expect(offersContinue([relayed, user(), cut], idle)).toBe(true);
});
