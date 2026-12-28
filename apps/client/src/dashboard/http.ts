// The dashboard's per-node availability over HTTP (`/_stitch/live/availability`),
// fetched from the page itself: the apps bridge has no method for it.
import type { Mode, NodeAvailability } from "../home/availability";
import { Refused } from "../home/source";

const AVAILABILITY = "/_stitch/live/availability";
/** The bridge's conventions: same origin, never cached, a 403 refusal in JSON, other errors as text. */
export async function availability(set?: { node: string; mode: Mode }): Promise<NodeAvailability[]> {
  const post = set && { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(set) };
  const r = await fetch(AVAILABILITY, { cache: "no-store", credentials: "same-origin", ...post });
  if (r.ok) return (await r.json()) as NodeAvailability[];
  const text = await r.text();
  let said = text;
  try { said = (JSON.parse(text) as { error?: string }).error ?? text; } catch { /* plain text */ }
  const E = !set && (r.status === 403 || r.status === 404) ? Refused : Error;
  throw new E(said || `HTTP ${r.status}`);
}
