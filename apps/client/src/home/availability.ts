// Per-node availability, read and written through the home source: the
// dashboard's `/_stitch/live/availability`, the client's `Live` and
// `SetAvailability`.
import { signal } from "@preact/signals";
import { Refused, src } from "./source";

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

async function request(ask: () => Promise<NodeAvailability[]>): Promise<void> {
  const seq = ++sent;
  const data = await ask();
  if (seq < applied) return;
  applied = seq;
  nodes.value = [...data].sort((a, b) => Number(b.local) - Number(a.local) || a.node.localeCompare(b.node));
}

let reading = false;
export async function readAvailability(): Promise<void> {
  if (reading) return;
  reading = true;
  try {
    await request(() => src.live<NodeAvailability[]>("availability"));
  } catch (e) {
    // Refused or gone: nothing stale stays on the screen. Any other failed
    // poll says nothing, and the next one tries again.
    if (e instanceof Refused) nodes.value = [];
  } finally {
    reading = false;
  }
}

export async function setMode(node: string, mode: Mode): Promise<void> {
  const write = src.setAvailability;
  if (!write) return;
  failed.value = null;
  saving.value = { ...saving.value, [node]: mode };
  try {
    await request(() => write(node, mode));
  } catch (e) {
    failed.value = `${node}: availability not changed: ${(e as Error).message}`;
  } finally {
    const { [node]: _, ...rest } = saving.value;
    saving.value = rest;
  }
}
