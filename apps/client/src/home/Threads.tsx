// The threads by the conversation they came from, with their spawn trees,
// quiet ones folded into "Earlier".
import { preview } from "../spaces/logic";
import { signal } from "@preact/signals";
import { Dotc, TLink } from "./Home";
import { DAYS, recentThreads, threads } from "./source";
import { ago, dotOf, lastOf, now, outcomeOf, titleOf, type Dot } from "./util";
import { lanesOf, type Lane, type Stack } from "./lanes";

/** A conversation quiet longer than this folds into "Earlier". */
const RECENT = 86400e3;
/** Cards and folded lanes the user opened, kept across renders. */
const opened = signal<Set<string>>(new Set());
const toggle = (k: string) => {
  const s = new Set(opened.value);
  if (!s.delete(k)) s.add(k);
  opened.value = s;
};

function Card({ s, main }: { s: Stack; main: string | undefined }) {
  const t = s.t;
  const state: Dot = dotOf(t);
  const open = opened.value.has(t.id);
  const facts = [ago(lastOf(t)), t.model_calls ? `${t.model_calls} calls` : "", t.cost ? `$${t.cost.toFixed(2)}` : ""].filter(Boolean).join(" · ");
  return (
    <div class="stack">
      <div class={"tc s-" + state + (open ? " open" : "")} title={t.id}
        onClick={(e) => { if (!(e.target as HTMLElement).closest("pre, a")) toggle(t.id); }}>
        <div class="tl"><Dotc c={state} /><div class="name">{titleOf(t)}</div></div>
        <div class="out">{t.question ? <>waits for you to run <code>{t.question.command}</code></> : outcomeOf(t)}</div>
        <div class="cmeta">
          <span class="chip node">{t.node}</span>
          {t.place !== main && <span class="chip">{t.place}</span>}
          {t.read_only && <span class="chip ro">read-only</span>}
          <span>{facts}</span>
        </div>
        {open && (
          <div class="more">
            <div class="meta">Goal</div><pre>{t.goal}</pre>
            {t.last_words && <><div class="meta">Last words</div><pre>{preview(t.last_words)}</pre></>}
            <div class="meta">
              {t.id}{t.started_on && t.started_on !== t.node ? ` · started on ${t.started_on}` : ""} · started {ago(t.started)}
              {" "}<TLink id={t.id}>Open</TLink>
            </div>
          </div>
        )}
      </div>
      {s.kids.length > 0 && <div class="kids">{s.kids.map((k) => <Card key={k.t.id} s={k} main={main} />)}</div>}
    </div>
  );
}

function LaneHead({ l }: { l: Lane }) {
  const counts = (["working", "waiting", "failed", "done"] as Dot[]).filter((k) => l.counts[k]);
  return (
    <div class="lane-h">
      <b>{l.conversation ? <TLink id={l.conversation}>{l.title}</TLink> : l.title}</b>
      <span class="meta">{[l.places.join(", "), l.nodes.join(", "), ago(new Date(l.latest).toISOString())].filter(Boolean).join(" · ")}</span>
      <span class="counts">{counts.map((k) => <span key={k}><Dotc c={k} />{l.counts[k]}</span>)}</span>
    </div>
  );
}

function LaneView({ l, folded }: { l: Lane; folded: boolean }) {
  const body = <div class="cards">{l.roots.map((s) => <Card key={s.t.id} s={s} main={l.places[0]} />)}</div>;
  if (!folded) {
    // As wide as its cards in a row: small lanes share a line.
    const wide = Math.min(l.roots.length, 4) * 282 + 34;
    return <section class="lane" style={{ flexBasis: `min(100%, ${wide}px)` }}><LaneHead l={l} />{body}</section>;
  }
  const k = "lane:" + l.key;
  return (
    <details class="lane folded" open={opened.value.has(k)} onToggle={(e) => { if ((e.currentTarget as HTMLDetailsElement).open !== opened.value.has(k)) toggle(k); }}>
      <summary><LaneHead l={l} /></summary>
      {opened.value.has(k) && body}
    </details>
  );
}

export function Threads() {
  const lanes = lanesOf(recentThreads(threads.value, now.value));
  const recent = lanes.filter((l) => l.live || now.value - l.latest < RECENT);
  const older = lanes.filter((l) => !recent.includes(l));
  return (
    <>
      <div class="dhead" id="threads">
        <h2>Threads</h2><span class="meta">by the conversation that started them</span>
        <span class="legend"><span><Dotc c="working" />working</span><span><Dotc c="waiting" />waits on you</span><span><Dotc c="done" />done</span><span><Dotc c="failed" />failed</span></span>
      </div>
      <div class="lanes">{recent.length ? recent.map((l) => <LaneView key={l.key} l={l} folded={false} />) : <div class="meta quiet">Nothing moved in the last day.</div>}</div>
      {older.length > 0 && (
        <>
          <div class="dhead"><h2>Earlier</h2><span class="meta">{older.length} conversation{older.length > 1 ? "s" : ""} quiet for a day or more, of the last {DAYS} days</span></div>
          <div class="earlier">{older.map((l) => <LaneView key={l.key} l={l} folded />)}</div>
        </>
      )}
    </>
  );
}
