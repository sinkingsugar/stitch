// Global thread and message search in the sidebar.
import { signal } from "@preact/signals";
import type { SearchHit } from "../api/SearchHit";
import { select, threads } from "../store";
import { progressive } from "./progressive";
import * as A from "./state";

const result = signal<{ hits: SearchHit[]; pending: boolean; failed: boolean }>({ hits: [], pending: false, failed: false });
const q = signal("");
const search = progressive(A.search, (hits, pending, failed) => { result.value = { hits, pending, failed }; });
function input(value: string) {
  q.value = value;
  search.input(value);
}

export function SearchBox() {
  const terms = q.value.trim().toLowerCase().split(/\s+/);
  const titles = q.value.trim() ? threads.value.filter(t => {
    const hay = `${t.title} ${t.place ?? ""}`.toLowerCase();
    return terms.every(w => hay.includes(w));
  }).slice(0, 6) : [];
  const { hits, pending, failed } = result.value;
  return (
    <div class="gsearch">
      <input
        placeholder="Search threads and messages" value={q.value}
        onInput={(e) => input(e.currentTarget.value)}
        onKeyDown={(e) => e.key === "Enter" && search.submit()}
      />
      {q.value.trim() && (
        <div class="hits">
          <div class="meta hhead">{pending ? "Searching…" : failed ? "Full search unavailable" : `${hits.length} messages`} <button class="link" onClick={() => input("")}>clear</button></div>
          {titles.map(t => (
            <button key={t.id} class="hit" onClick={() => void select(t.id)}>
              <b>{t.title}</b><span class="meta">Thread · {t.place}</span>
            </button>
          ))}
          {hits.map(h => (
            <button key={`${h.thread}#${h.msg}`} class="hit" onClick={() => void A.openHit(h)}>
              <b>{h.title}</b>
              <span class="meta">{h.msg} · {h.sender} · {h.found_by}</span>
              <span class="snip">{h.snippet}</span>
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
