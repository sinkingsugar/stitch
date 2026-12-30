// A turn cut by a stop of the node (its note has `suspended`): whether the
// client offers to continue it. Pure, so tested without a node
// (suspended.test.ts).
import type { Entry } from "../model";

/** Whether a Continue button goes under the transcript's last entry: the
 * note of a cut turn, with nothing after it (a message sent from here
 * included, so it is not sent twice), no turn running, in a thread the
 * composer can send to. Not for a room or a turn it relayed to a
 * participant's thread: those resume by themselves. */
export function offersContinue(items: Entry[], s: { running: boolean; canSend: boolean; room: boolean }): boolean {
  const last = items[items.length - 1];
  if (last?.kind !== "note" || !("suspended" in last) || !last.suspended) return false;
  if (s.running || !s.canSend || s.room) return false;
  for (let i = items.length - 2; i >= 0; i--) {
    const e = items[i]!;
    // What Stitch or another thread wove into the turn did not begin it.
    if (e.kind !== "user" || e.from === "stitch" || e.from?.startsWith("thread ")) continue;
    return !e.room_turn;
  }
  return true;
}
