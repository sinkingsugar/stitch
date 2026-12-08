// Smart message timestamp banners (design §2.3, "The time"): a subtle centered
// banner before a message when the conversation starts, the local calendar day
// changes, or an hour or more has passed since the previous message. No fine
// per-message timing or seconds — just rough context on when things happened.
import type { Entry } from "../model";

/** A pause after which a banner shows (1 hour, matching `chat::time_note`). */
export const TIME_GAP_MS = 60 * 60 * 1000;

export interface TimeBanner {
  /** Short human-readable label without seconds (e.g. "Today · 09:15", "Fri, Dec 4 · 14:30"). */
  label: string;
  /** Full local date and time for a hover tooltip. */
  full: string;
  /** Epoch milliseconds of the message. */
  ms: number;
}

const isMessage = (e: Entry): e is Extract<Entry, { kind: "user" | "assistant" }> =>
  e.kind === "user" || e.kind === "assistant";

function startOfLocalDay(d: Date): number {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
}

function sameLocalDay(a: Date, b: Date): boolean {
  return a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
}

/** Formats a timestamp banner relative to `now` in the user's local timezone,
 * without seconds. Self-contained (always includes the day), so scrolling deep
 * into a long thread stays unambiguous. */
export function formatTimeBanner(at: Date, now: Date = new Date(), locale?: string): TimeBanner {
  const time = at.toLocaleTimeString(locale, { hour: "2-digit", minute: "2-digit" });
  const days = Math.round((startOfLocalDay(now) - startOfLocalDay(at)) / 86_400_000);
  let day: string;
  if (days === 0) {
    day = "Today";
  } else if (days === 1) {
    day = "Yesterday";
  } else if (at.getFullYear() === now.getFullYear()) {
    day = at.toLocaleDateString(locale, { weekday: "short", month: "short", day: "numeric" });
  } else {
    day = at.toLocaleDateString(locale, { month: "short", day: "numeric", year: "numeric" });
  }
  const full = at.toLocaleString(locale, {
    weekday: "short",
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
  return { label: `${day} · ${time}`, full, ms: at.getTime() };
}

/** Which transcript entries get a timestamp banner above them, keyed by entry
 * index. Only message entries (`user` and `assistant`) participate; tool calls,
 * dividers and notes are ignored so banners never interrupt a turn's steps. */
export function timeBanners(entries: Entry[], now: Date = new Date(), locale?: string): Map<number, TimeBanner> {
  const out = new Map<number, TimeBanner>();
  let prev: Date | null = null;
  for (let i = 0; i < entries.length; i++) {
    const e = entries[i]!;
    if (!isMessage(e) || !e.at) continue;
    const ms = Date.parse(e.at);
    if (!Number.isFinite(ms)) continue;
    const cur = new Date(ms);
    if (!prev) {
      out.set(i, formatTimeBanner(cur, now, locale));
      prev = cur;
      continue;
    }
    const diff = ms - prev.getTime();
    const dayChanged = !sameLocalDay(prev, cur);
    if (dayChanged || Math.abs(diff) >= TIME_GAP_MS) {
      out.set(i, formatTimeBanner(cur, now, locale));
      prev = cur;
    } else if (diff > 0) {
      // Ignore small backward clock skew (< 1h same day) so it doesn't mask a later gap.
      prev = cur;
    }
  }
  return out;
}
