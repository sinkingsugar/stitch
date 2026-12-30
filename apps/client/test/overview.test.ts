// The client's home and the built-in dashboard are one view
// (src/home/Overview.tsx): one section list, and the same threads told of
// though the client's list holds more than the dashboard reads.
import { expect, test } from "bun:test";
import { DAYS, recentThreads } from "../src/home/source";
import type { ThreadItem } from "../src/model";

import { diskBytes } from "../src/home/util";

test("disk capacity uses compact decimal units, including a full disk", () => {
  expect(diskBytes(0)).toBe("0 B");
  expect(diskBytes(512_000_000)).toBe("512 MB");
  expect(diskBytes(27_500_000_000)).toBe("27.5 GB");
  expect(diskBytes(2_000_000_000_000)).toBe("2 TB");
});

const SECTIONS = ["Stats", "NodeCpu", "Availability", "Needs", "Loose", "Working", "Scheduled", "Threads", "Timeline"];
const read = (p: string) => Bun.file(new URL("../src/" + p, import.meta.url)).text();

test("both hosts render the one overview, and neither lists sections of its own", async () => {
  const overview = await read("home/Overview.tsx");
  const [body, home] = overview.split("export function Home(") as [string, string];
  const dashboard = await read("dashboard/Dashboard.tsx");
  expect([...body.matchAll(/<([A-Z]\w+) \/>/g)].map((m) => m[1])).toEqual(SECTIONS);
  for (const host of [home, dashboard]) {
    expect(host).toContain("<Overview />");
    for (const s of SECTIONS) expect(host).not.toContain(`<${s} />`);
  }
});

test("threads told of: spawned ones of the last days, and whatever works or waits", () => {
  const now = Date.now();
  const at = (days: number) => new Date(now - days * 86400e3).toISOString();
  const t = (id: string, over: Partial<ThreadItem>) =>
    ({ id, detached: true, state: "idle", question: null, started: at(30), last_step: at(1), ...over }) as ThreadItem;
  const list = [
    t("fresh", {}),
    t("old", { last_step: at(DAYS + 1) }),
    t("chat", { detached: false }),
    t("chat-working", { detached: false, state: "working", last_step: at(DAYS + 1) }),
    t("old-blocked", { state: "blocked", last_step: at(DAYS + 1) }),
  ];
  expect(recentThreads(list, now).map((x) => x.id)).toEqual(["fresh", "chat-working", "old-blocked"]);
});
