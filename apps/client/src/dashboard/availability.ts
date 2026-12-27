// Per-node availability (`/_stitch/live/availability`): the built-in
// dashboard's own read and write, fetched from the page itself since the apps
// bridge has no method for it, with the bridge's conventions (same origin,
// never cached, a 403 refusal in JSON, other errors as text).
import { signal } from "@preact/signals";

export type Mode = "always" | "portable" | "auto";
export interface NodeAvailability {
  node: string;
  mode: Mode;
  /** What the node is now, whatever chose it. */
  portable: boolean;
  power: "ac" | "battery" | "unknown";
  percent: number | null;
  local: boolean;
}

export const MODES: [Mode, string][] = [["always", "Always on"], ["portable", "Portable"], ["auto", "Automatic"]];

export const effectiveOf = (n: NodeAvailability) => (n.portable ? "Portable" : "Always on");

export function powerOf(n: NodeAvailability): string {
  const source = n.power === "ac" ? "AC power" : n.power === "battery" ? "On battery" : "Power unknown";
  return n.percent === null ? source : `${source} · ${Math.round(n.percent)}%`;
}

const PATH = "/_stitch/live/availability";

/** The nodes, this one first; empty until read, and on a node that has no such state. */
export const nodes = signal<NodeAvailability[]>([]);
/** The choices being saved, by node. */
export const saving = signal<Record<string, Mode>>({});
/** Why the last change failed. */
export const failed = signal<string | null>(null);

// An answer to an older request than the latest applied is dropped, so a read
// that started before a change never puts the old mode back.
let sent = 0;
let applied = 0;

async function request(init?: RequestInit): Promise<void> {
  const seq = ++sent;
  const r = await fetch(PATH, { cache: "no-store", credentials: "same-origin", ...init });
  if (!r.ok) {
    const text = await r.text();
    // Refused or gone: nothing stale stays on the screen.
    if (!init && (r.status === 403 || r.status === 404)) nodes.value = [];
    let said = text;
    try { said = (JSON.parse(text) as { error?: string }).error ?? text; } catch { /* plain text */ }
    throw new Error(said || `HTTP ${r.status}`);
  }
  const data = (await r.json()) as NodeAvailability[];
  if (seq < applied) return;
  applied = seq;
  nodes.value = [...data].sort((a, b) => Number(b.local) - Number(a.local) || a.node.localeCompare(b.node));
}

let reading = false;
export async function readAvailability(): Promise<void> {
  if (reading) return;
  reading = true;
  // A failed poll says nothing: the page's live pill and problem panel do.
  try { await request(); } catch { /* the next poll tries again */ } finally { reading = false; }
}

export async function setMode(node: string, mode: Mode): Promise<void> {
  failed.value = null;
  saving.value = { ...saving.value, [node]: mode };
  try {
    await request({ method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ node, mode }) });
  } catch (e) {
    failed.value = `${node}: availability not changed: ${(e as Error).message}`;
  } finally {
    const { [node]: _, ...rest } = saving.value;
    saving.value = rest;
  }
}
