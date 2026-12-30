// The home view's body (design §2.10): the one section list and layout the web
// client's home and the built-in dashboard both render, on whatever `Source`
// the host set; and the client's home around it.
import * as H from "./state";
import { Loose, Needs, NodeCpu, Scheduled, Timeline, Working, useClock } from "./Home";
import { Availability } from "./AvailabilityPanel";
import { Stats } from "./Stats";
import { Threads } from "./Threads";
import { threads } from "./source";

export function Overview() {
  return (
    <div class="overview">
      {H.liveError.value && <div class="err" onClick={() => (H.liveError.value = null)}>{H.liveError.value}</div>}
      <Stats />
      <NodeCpu />
      <Availability />
      <div class="front">
        <div class="col">
          <div class="o1" id="needs"><Needs /></div>
          <div class="o3" id="loose"><Loose /></div>
        </div>
        <div class="col">
          <div class="o2" id="working"><Working /></div>
          <div class="o4" id="scheduled"><Scheduled /></div>
        </div>
      </div>
      <Threads />
      <div class="tlwrap"><Timeline /></div>
    </div>
  );
}

/** The web client's home: its header (the title, `lead`: the Map | List switch) over the overview. */
export function Home({ lead, spaces }: { lead?: preact.ComponentChildren; /** The client's way to its spaces: the dashboard has none. */ spaces?: preact.ComponentChildren } = {}) {
  useClock();
  const ts = threads.value;
  return (
    <main class="home">
      <header class={lead ? "withswitch" : undefined}><h1>Stitch</h1>{lead}{spaces}<span class="meta">{ts.filter((t) => t.state === "working").length} working · {H.needsCount.value} need you</span></header>
      <div class="homebody"><Overview /></div>
    </main>
  );
}
