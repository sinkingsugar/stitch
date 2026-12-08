// `bun test`: smart timestamp banners in transcripts (design §2.3;
// src/transcript/timestamps.ts).
import { describe, expect, test } from "bun:test";
import { formatTimeBanner, timeBanners } from "../src/transcript/timestamps";
import type { Entry } from "../src/model";

const localIso = (y: number, m: number, d: number, h: number, min: number, s = 0): string =>
  new Date(y, m - 1, d, h, min, s).toISOString();

const user = (at: string, text = "hi"): Entry => ({ n: 1, kind: "user", from: null, at, text, images: [] });
const asst = (at: string, text = "hello"): Entry => ({ n: 2, kind: "assistant", from: null, at, text, images: [] });
const tool = (at: string): Entry => ({ n: 3, kind: "tool", at, name: "shell_run", call: "$ ls", result: { ok: true, output: "" } });
const note = (at: string): Entry => ({ n: 4, kind: "note", at, text: "settled" });

describe("smart timestamp banners", () => {
  const now = new Date(2026, 11, 8, 15, 0); // Tue 2026-12-08 15:00 local

  test("first message always gets a banner; messages within an hour on the same day do not", () => {
    const es = [
      user(localIso(2026, 12, 8, 10, 0)),
      asst(localIso(2026, 12, 8, 10, 2)),
      user(localIso(2026, 12, 8, 10, 45)),
      asst(localIso(2026, 12, 8, 11, 30)),
    ];
    const b = timeBanners(es, now, "en-US");
    expect([...b.keys()]).toEqual([0]);
    expect(b.get(0)?.label).toStartWith("Today · ");
  });

  test("a gap of an hour or more adds a banner", () => {
    const es = [
      user(localIso(2026, 12, 8, 10, 0)),
      asst(localIso(2026, 12, 8, 10, 5)),
      user(localIso(2026, 12, 8, 11, 5)), // exactly 60 min after prev
      asst(localIso(2026, 12, 8, 11, 10)),
      user(localIso(2026, 12, 8, 13, 30)), // 2h20m after prev
    ];
    const b = timeBanners(es, now, "en-US");
    expect([...b.keys()]).toEqual([0, 2, 4]);
  });

  test("crossing local midnight adds a banner even under an hour", () => {
    const es = [
      user(localIso(2026, 12, 7, 23, 50)),
      asst(localIso(2026, 12, 8, 0, 10)), // 20 min later, new day
    ];
    const b = timeBanners(es, now, "en-US");
    expect([...b.keys()]).toEqual([0, 1]);
    expect(b.get(0)?.label).toStartWith("Yesterday · ");
    expect(b.get(1)?.label).toStartWith("Today · ");
  });

  test("tool calls, notes and live entries are skipped and do not reset or trigger banners", () => {
    const es: Entry[] = [
      tool(localIso(2026, 12, 8, 9, 0)),
      user(localIso(2026, 12, 8, 10, 0)),
      tool(localIso(2026, 12, 8, 12, 0)),
      note(localIso(2026, 12, 8, 12, 30)),
      asst(localIso(2026, 12, 8, 10, 30)), // 30m after user: no banner despite tool/note
      { kind: "live-assistant", text: "streaming" },
      user(localIso(2026, 12, 8, 12, 0)), // 90m after asst: banner
    ];
    const b = timeBanners(es, now, "en-US");
    expect([...b.keys()]).toEqual([1, 6]);
  });

  test("small backward clock skew does not emit a banner or mask a later gap", () => {
    const es = [
      user(localIso(2026, 12, 8, 10, 0)),
      asst(localIso(2026, 12, 8, 9, 55)), // 5m skew back
      user(localIso(2026, 12, 8, 10, 58)), // 58m after 10:00 (would be 63m after 9:55)
      user(localIso(2026, 12, 8, 12, 0)), // 62m after 10:58
    ];
    const b = timeBanners(es, now, "en-US");
    expect([...b.keys()]).toEqual([0, 3]);
  });

  test("formats Today, Yesterday, same-year date and previous-year date without seconds", () => {
    const today = formatTimeBanner(new Date(2026, 11, 8, 9, 15, 42), now, "en-US");
    const yesterday = formatTimeBanner(new Date(2026, 11, 7, 18, 40, 59), now, "en-US");
    const earlier = formatTimeBanner(new Date(2026, 11, 4, 14, 5, 33), now, "en-US");
    const lastYear = formatTimeBanner(new Date(2025, 11, 4, 14, 5, 33), now, "en-US");
    expect(today.label).toStartWith("Today · ");
    expect(yesterday.label).toStartWith("Yesterday · ");
    expect(earlier.label).toContain("Dec 4");
    expect(earlier.label).not.toContain("2026");
    expect(lastYear.label).toContain("2025");
    for (const x of [today, yesterday, earlier, lastYear]) {
      expect(x.label).not.toContain(":42");
      expect(x.label).not.toContain(":59");
      expect(x.label).not.toContain(":33");
    }
  });
});
