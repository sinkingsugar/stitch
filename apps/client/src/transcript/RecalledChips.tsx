import type { RecalledMemory } from "../payload";
import "./recalled.css";

/** Compact disclosure showing memories automatically injected into a turn. */
export function RecalledChips({ items }: { items: RecalledMemory[] | undefined }) {
  if (!items?.length) return null;
  const label = items.length === 1 ? "Recalled 1 memory" : `Recalled ${items.length} memories`;
  return (
    <details class="recalled-mem">
      <summary>{label}</summary>
      <ul>
        {items.map((m, i) => (
          <li key={m.handle || i}>
            <div class="rm-head">
              {m.handle && <code title={m.handle}>{m.handle.slice(0, 8)}</code>}
              {m.meta && <span class="rm-meta">{m.meta}</span>}
            </div>
            {m.text && <div class="rm-text">{m.text}</div>}
          </li>
        ))}
      </ul>
    </details>
  );
}
