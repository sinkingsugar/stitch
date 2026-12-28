// The numbers first, each a link to its panel.
import * as H from "./state";
import { recentThreads, threads } from "./source";
import { dotOf, lastOf, now, until } from "./util";
import type { ThreadItem } from "../model";

export function Stats() {
  const ts = recentThreads(threads.value, now.value);
  const today = (t: ThreadItem) => now.value - Date.parse(lastOf(t)) < 86400e3;
  const working = ts.filter((t) => t.state === "working").length;
  const failed = ts.filter((t) => dotOf(t) === "failed" && today(t)).length;
  const done = ts.filter((t) => dotOf(t) === "done" && today(t)).length;
  const jobs = H.jobs.value;
  const running = (jobs?.jobs ?? []).filter((j) => j.running).length;
  const active = (H.schedules.value?.schedules ?? []).filter((x) => x.state === "active");
  const soonest = active.find((x) => x.next.length);
  const loose = H.looseItems.value.length;
  const auto = H.loose.value?.auto?.mode;
  // A scroll, not a navigation: the client's hash is its route.
  const go = (id: string) => (e: Event) => { e.preventDefault(); document.getElementById(id)?.scrollIntoView(); };
  const stat = (n: number, label: string, cls: string, to: string) => (
    <a class={"stat " + (n ? "s-" + cls : "quiet")} href={"#" + to} onClick={go(to)}><b>{n}</b><span>{label}</span></a>
  );
  return (
    <div class="stats">
      {stat(H.needsCount.value, "need you", "waiting", "needs")}
      {stat(working, "working now", "working", "working")}
      {H.loose.value && stat(loose, `loose end${loose === 1 ? "" : "s"}${auto && auto !== "off" ? ` · auto ${auto === "on" ? "on" : "dry run"}` : ""}`, "waiting", "loose")}
      {stat(failed, "failed today", "failed", "threads")}
      {stat(done, "done today", "done", "threads")}
      {stat(running, `job${running === 1 ? "" : "s"}${jobs ? " on " + jobs.node : ""}`, "working", "working")}
      {H.schedules.value && stat(active.length, `scheduled${soonest ? " · next " + until(soonest.next[0]!) : ""}`, "sched", "scheduled")}
    </div>
  );
}
