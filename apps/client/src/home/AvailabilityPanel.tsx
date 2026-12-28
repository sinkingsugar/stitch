import { useEffect } from "preact/hooks";
import { Section } from "./Home";
import { src } from "./source";
import { effectiveOf, failed, MODES, nodes, powerOf, readAvailability, saving, setMode, type Mode } from "./availability";

const EVERY = 10000;

export function Availability() {
  useEffect(() => {
    const read = () => { if (!document.hidden) void readAvailability(); };
    read();
    const timer = setInterval(read, EVERY);
    document.addEventListener("visibilitychange", read);
    return () => { clearInterval(timer); document.removeEventListener("visibilitychange", read); };
  }, []);
  if (!nodes.value.length) return null;
  const writable = !!src.setAvailability;
  return (
    <Section title="Availability" sub="advisory: work already running is unaffected">
      {failed.value && <div class="err" role="alert" onClick={() => (failed.value = null)}>{failed.value}</div>}
      <div class="avail">
        {nodes.value.map((n) => {
          const pending = saving.value[n.node];
          return (
            <div class="avail-node" key={n.node}>
              <div class="avail-head">
                <b>{n.node}</b>{n.local && <span class="meta">this node</span>}
                <span class="chip">{pending ? "Saving…" : `Now: ${effectiveOf(n)}`}</span>
              </div>
              {writable ? (
                <label>
                  <span class="meta">Availability</span>
                  <select aria-label={`Availability of ${n.node}`} value={pending ?? n.mode} disabled={!!pending}
                    onChange={(e) => void setMode(n.node, (e.currentTarget as HTMLSelectElement).value as Mode)}>
                    {MODES.map(([value, label]) => <option key={value} value={value}>{label}</option>)}
                  </select>
                </label>
              ) : (
                <div><span class="meta">Availability</span> {MODES.find(([value]) => value === n.mode)?.[1] ?? n.mode}</div>
              )}
              <div class="meta">{powerOf(n)}</div>
            </div>
          );
        })}
      </div>
    </Section>
  );
}
