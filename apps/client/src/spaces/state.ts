// Threads in the open (design §2.38), what the client keeps of them and how it
// reads them: `Request::Space`'s `list`, `threads`, `thread`, `open`, `answer`,
// `say`, `close`.
// The node refuses all of it to a remote browser, so only the local client
// asks. Nothing is pushed for a space: what is on screen is looked at again.
import { computed, signal } from "@preact/signals";
import type { SpaceOp } from "../api/SpaceOp";
import type { Reply } from "../api/Reply";
import type { Request } from "../api/Request";
import { where } from "../remote";
import {
  MAX_SAY, behind, lookFrom, merge, prepend,
  type OpenMessage, type OpenRead, type OpenThread, type SpaceLine, type Window,
} from "./logic";

/** How a request reaches the node (`Api.call`); set by the store. */
export type Call = (req: Request, timeoutMs?: number) => Promise<Reply>;
let call: Call = () => Promise.reject(new Error("not connected"));

const TIMEOUT = 20_000;
const PAGE = 100;
const MOST = 500;

/** Only the local client may ask. */
export const available = computed(() => where.value === "local");

export async function ask<T>(op: SpaceOp, timeout = TIMEOUT): Promise<T> {
  const r = await call({ Space: { op } }, timeout);
  if (typeof r !== "object" || !("Lines" in r) || !r.Lines.length) throw new Error("unexpected reply");
  return JSON.parse(r.Lines[0]!) as T;
}
export const why = (e: unknown) => (e instanceof Error ? e.message : String(e));

export const stored = <T>(key: string, or: T): T => {
  try { return (JSON.parse(localStorage.getItem(key) ?? "null") as T) ?? or; } catch { return or; }
};
export const store = (key: string, v: unknown) => { try { localStorage.setItem(key, JSON.stringify(v)); } catch { /* private mode */ } };

/** The spaces here; null: not read. */
export const spaces = signal<SpaceLine[] | null>(null);
export const spacesError = signal<string | null>(null);
/** Each space's conversations, by space ID. */
export const lists = signal<Record<string, OpenThread[]>>({});
export const listErrors = signal<Record<string, string>>({});
/** The sidebar's section, open or not as the user left it; never touched: open while there is no space. */
export const sectionOpen = signal<boolean | null>(stored<boolean | null>("stitch.spaces", null));
export const setSectionOpen = (v: boolean) => { sectionOpen.value = v; store("stitch.spaces", v); };

let listingSpaces: Promise<void> | null = null;
let listedAt = 0;
/** The list of spaces, one read of it at a time (`fresh` as `readList`'s). */
export async function readSpaces(fresh = false): Promise<void> {
  if (!available.peek()) return;
  if (fresh) await listingSpaces;
  listingSpaces ??= (async () => {
    listedAt = Date.now();
    try {
      spaces.value = await ask<SpaceLine[]>("list");
      spacesError.value = null;
    } catch (e) {
      spacesError.value = why(e);
    } finally {
      listingSpaces = null;
    }
  })();
  return listingSpaces;
}

/** The one timer that looks for spaces made or joined elsewhere: `ms` after the
 * last read, whoever asked for it, while the page is seen. */
export function watchSpaces(ms = 30_000): () => void {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const tick = () => {
    clearTimeout(timer);
    const seen = typeof document === "undefined" || !document.hidden;
    if (seen && Date.now() - listedAt >= ms) void readSpaces();
    const left = listedAt + ms - Date.now();
    timer = setTimeout(tick, left > 0 ? left : ms);
  };
  tick();
  if (typeof document !== "undefined") document.addEventListener("visibilitychange", tick);
  return () => {
    clearTimeout(timer);
    if (typeof document !== "undefined") document.removeEventListener("visibilitychange", tick);
  };
}

const listing = new Map<string, Promise<void>>();
/** A space's conversations, one read of it at a time. `fresh`: something was
 * just changed, so a read already on its way will not do. */
export async function readList(space: string, fresh = false): Promise<void> {
  if (fresh) await listing.get(space);
  let p = listing.get(space);
  if (!p) {
    p = (async () => {
      try {
        const list = await ask<OpenThread[]>({ threads: { space } });
        lists.value = { ...lists.value, [space]: list };
        const { [space]: _, ...rest } = listErrors.value;
        listErrors.value = rest;
      } catch (e) {
        listErrors.value = { ...listErrors.value, [space]: why(e) };
      } finally {
        listing.delete(space);
      }
    })();
    listing.set(space, p);
  }
  return p;
}

/** The conversations of every space already listed. */
export async function readLists(fresh = false): Promise<void> {
  await Promise.all((spaces.peek() ?? []).map((s) => readList(s.id, fresh)));
}

export async function readAll(fresh = false): Promise<void> {
  await readSpaces(fresh);
  await readLists(fresh);
}

/** Calls `f` every `ms` while the page is seen, and when it is seen again. */
export function every(ms: number, f: () => unknown): () => void {
  const seen = () => typeof document === "undefined" || !document.hidden;
  const tick = () => { if (seen()) void f(); };
  const timer = setInterval(tick, ms);
  if (typeof document !== "undefined") document.addEventListener("visibilitychange", tick);
  return () => {
    clearInterval(timer);
    if (typeof document !== "undefined") document.removeEventListener("visibilitychange", tick);
  };
}

// ---- sharing the user's own ------------------------------------------------

/** The node's answer about one conversation, shown before the next read. */
function put(space: string, t: OpenThread) {
  const list = lists.peek()[space] ?? [];
  lists.value = { ...lists.value, [space]: [t, ...list.filter((x) => x.record !== t.record)] };
}

/** Opens `thread` to `space`; what was said before stays out unless `history`,
 * and teammates' messages start no turn unless `answer`. */
export async function share(space: string, thread: string, history: boolean, answer: boolean): Promise<void> {
  put(space, await ask<OpenThread>({ open: { space, thread, history, answer } }));
  await readList(space, true);
}

/** Whether teammates' messages start a turn in an open thread. */
export async function setAnswers(space: string, thread: string, on: boolean): Promise<void> {
  put(space, await ask<OpenThread>({ answer: { thread, on } }));
  await readList(space, true);
}

/** Stops sharing a thread (`ids`: it and its compaction chain's), wherever it is open. */
export async function stopSharing(ids: string[]): Promise<void> {
  try {
    await ask<null>({ close: { thread: ids[0]! } });
  } catch (e) {
    // Stopped already, elsewhere: as good.
    if (!why(e).includes("is not open to a space")) throw e;
  }
  lists.value = Object.fromEntries(Object.entries(lists.peek()).map(([space, list]) => [space, list.map((t) =>
    t.mine && ids.includes(t.mine) && t.sharing ? { ...t, sharing: { ...t.sharing, open: false, held: null } } : t)]));
  await readAll(true);
}

// ---- writing in a teammate's -----------------------------------------------

export type Saying = { text: string; sending: boolean; error: string | null };
const EMPTY: Saying = { text: "", sending: false, error: null };
/** What is being written in each conversation: kept while another is on
 * screen, and never carried to it. */
export const sayings = signal<Record<string, Saying>>({});
const sayKey = (space: string, record: string) => `${space}/${record}`;
export const saying = (space: string, record: string): Saying => sayings.value[sayKey(space, record)] ?? EMPTY;
function setSaying(key: string, s: Saying | null) {
  const { [key]: _, ...rest } = sayings.peek();
  sayings.value = s ? { ...rest, [key]: s } : rest;
}
export function setDraft(space: string, record: string, text: string) {
  setSaying(sayKey(space, record), text ? { text, sending: false, error: null } : null);
}
export const tooLong = (text: string) => new TextEncoder().encode(text).length > MAX_SAY;

/** Posts the draft of one conversation, once: a failure keeps it, and nothing
 * is sent again by itself (the node would post it twice). */
export async function say(space: string, record: string): Promise<boolean> {
  const key = sayKey(space, record);
  const now = sayings.peek()[key];
  if (!now || now.sending || !now.text.trim() || tooLong(now.text)) return false;
  setSaying(key, { text: now.text, sending: true, error: null });
  try {
    await ask<OpenMessage>({ say: { space, thread: record, text: now.text } });
  } catch (e) {
    const said = why(e);
    const unsure = said.startsWith("no answer from the node") || said === "connection closed";
    setSaying(key, { text: now.text, sending: false, error: unsure ? `It may or may not have been posted (${said}). Look at the conversation before sending it again.` : said });
    return false;
  }
  setSaying(key, null);
  const r = reading.peek();
  if (r?.space === space && r.record === record) void current?.look();
  return true;
}

// ---- reading one -----------------------------------------------------------

export type Reading = {
  space: string;
  record: string;
  thread: OpenThread | null;
  window: Window | null;
  /** The last look failed: what is shown may be old. */
  error: string | null;
};
export const reading = signal<Reading | null>(null);

const LOOK = 2000;
const SLOWEST = 30_000;
/** Every so many looks, all that is held is read again. */
const RECONCILE = 30;

export type Reader = { stop(): void; look(): Promise<void>; earlier(): Promise<void>; reconcile(): Promise<void> };

/** Reads a shared conversation as it goes. One request at a time; a failure
 * keeps what is shown and waits longer before the next. `auto: false`: no timer (tests). */
export function follow(space: string, record: string, auto = true): Reader {
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let wait = LOOK;
  let looks = 0;
  let full = true;
  let queue: Promise<void> = Promise.resolve();
  reading.value = { space, record, thread: null, window: null, error: null };
  const set = (patch: Partial<Reading>) => {
    if (!stopped && reading.peek()) reading.value = { ...reading.peek()!, ...patch };
  };
  const read = (from: number | null, limit: number) => ask<OpenRead>({ thread: { space, thread: record, from, limit } });

  /** From `from` to the end, or the last page. */
  const whole = async (from: number | null): Promise<{ thread: OpenThread; window: Window }> => {
    let r = await read(from, from === null ? PAGE : MOST);
    let window: Window = { from: r.from, messages: r.messages };
    while (behind(window, r) && r.messages.length) {
      r = await read(window.from + window.messages.length, MOST);
      window = { from: window.from, messages: [...window.messages, ...r.messages] };
    }
    return { thread: r.thread, window };
  };

  const step = async () => {
    const held = reading.peek()?.window;
    if (!held || full || ++looks >= RECONCILE) {
      set(await whole(held?.messages.length ? held.from : null));
      looks = 0;
      full = false;
      return;
    }
    const r = await read(lookFrom(held), MOST);
    const next = merge(held, r);
    if (next === "reload") set(await whole(held.messages.length ? held.from : null));
    else set({ thread: r.thread, window: next });
    if (next !== "reload" && behind(next, r) && r.messages.length) wait = 0;
  };

  const run = (f: () => Promise<void>) => {
    queue = queue.then(async () => {
      if (stopped) return;
      wait = LOOK;
      try {
        await f();
        set({ error: null });
      } catch (e) {
        set({ error: why(e) });
        wait = Math.min(SLOWEST, Math.max(LOOK, lastWait * 2));
      }
      lastWait = wait;
    });
    return queue;
  };
  let lastWait = LOOK;

  const seen = () => typeof document === "undefined" || !document.hidden;
  const schedule = () => {
    clearTimeout(timer);
    if (stopped || !auto) return;
    timer = setTimeout(() => void (seen() ? run(step) : Promise.resolve()).then(schedule), wait);
  };
  const now = () => run(step).then(schedule);
  const back = () => { if (seen()) void now(); };
  if (typeof document !== "undefined") document.addEventListener("visibilitychange", back);

  const reader: Reader = {
    look: () => run(step),
    reconcile: () => { full = true; return run(step); },
    earlier: () => run(async () => {
      const held = reading.peek()?.window;
      if (!held || held.from <= 1) return;
      const from = Math.max(1, held.from - PAGE);
      const r = await read(from, held.from - from);
      set({ thread: r.thread, window: prepend(reading.peek()!.window!, r) });
    }),
    stop: () => {
      stopped = true;
      clearTimeout(timer);
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", back);
      if (current === reader) { current = null; reading.value = null; }
    },
  };
  current = reader;
  if (auto) void now();
  return reader;
}
let current: Reader | null = null;

/** The store's: how to ask, and each time the node is reached (again). */
export function init(c: Call) { call = c; }
export function onConnected() {
  void readSpaces().then(() => {
    if (sectionOpen.peek()) for (const s of spaces.peek() ?? []) void readList(s.id);
  });
  void current?.reconcile();
}
