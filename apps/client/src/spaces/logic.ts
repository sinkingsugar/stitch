// Threads in the open (design §2.38), the parts that only compute: the replies
// of `Request::Space` (`list`, `threads`, `thread`: one JSON line each, written
// by hand here as payload.ts does), the reference an agent reads, a reader's
// window kept up to date, and what this browser may say of sharing its own.

export type SpaceLine = { id: string; name: string };
export type MemberLine = { id: string; name: string; machine: boolean };
/** A conversation shared in a space. `mine`: the thread it is here, when it is
 * the user's own (closed ones too: `sharing` tells). */
export type OpenThread = {
  record: string;
  title: string;
  by: MemberLine;
  mine: string | null;
  messages: number;
  last: number | null;
  /** How the user's own stands now, whoever changed it (another client, a
   * terminal); null or absent for the others', and from an older node. */
  sharing?: {
    open: boolean;
    /** What teammates write in it starts a turn of the user's agent. */
    answers: boolean;
    /** Why something teammates wrote waits, when it does. */
    held: string | null;
  } | null;
};
export type OpenMessage = { record: string; by: MemberLine; model: string | null; at: number | null; text: string };
export type OpenRead = { thread: OpenThread; from: number; messages: OpenMessage[] };

/** What `read_thread` takes, as its `thread`. */
export const reference = (space: string, record: string) => `space:${space}/${record.slice(0, 12)}`;

export type Author = { id: string; name: string; you: boolean; threads: OpenThread[] };
/** A space's conversations by who shared them: others first, by name; the user's own last. */
export function byAuthor(threads: OpenThread[]): Author[] {
  const by = new Map<string, Author>();
  for (const t of threads) {
    let a = by.get(t.by.id);
    if (!a) by.set(t.by.id, (a = { id: t.by.id, name: t.by.name, you: false, threads: [] }));
    if (t.mine) a.you = true;
    a.threads.push(t);
  }
  return [...by.values()].sort((a, b) => Number(a.you) - Number(b.you) || a.name.localeCompare(b.name) || a.id.localeCompare(b.id));
}

// ---- the reader's window ---------------------------------------------------

/** The messages held: `from` is the first one's number (1 is the thread's first). */
export type Window = { from: number; messages: OpenMessage[] };

/** How many messages held already each look asks again, to see that the numbers still mean the same. */
export const OVERLAP = 5;

/** The `from` of the next look. */
export const lookFrom = (w: Window) => Math.max(w.from, w.from + w.messages.length - OVERLAP);

/** A look's answer laid over what is held: the node's word from `read.from` on.
 * Numbers move when a message is hidden or erased, or one written earlier
 * arrives late: "reload" when the answer does not join what is held. */
export function merge(held: Window, read: OpenRead): Window | "reload" {
  const at = read.from - held.from;
  if (read.from !== lookFrom(held) || at < 0) return "reload";
  if (at < held.messages.length && held.messages[at]!.record !== read.messages[0]?.record) return "reload";
  return { from: held.from, messages: dedup([...held.messages.slice(0, at), ...read.messages]) };
}

/** Earlier messages before the window: what overlaps it is left to the window. */
export function prepend(held: Window, read: OpenRead): Window {
  const have = new Set(held.messages.map((m) => m.record));
  return { from: read.from, messages: dedup([...read.messages.filter((m) => !have.has(m.record)), ...held.messages]) };
}

/** Each record once, at its last place. */
export function dedup(messages: OpenMessage[]): OpenMessage[] {
  const last = new Map(messages.map((m, i) => [m.record, i]));
  return messages.filter((m, i) => last.get(m.record) === i);
}

/** Whether the thread has more than the window holds past its end. */
export const behind = (w: Window, read: OpenRead) => w.from + w.messages.length - 1 < read.thread.messages;

// ---- the user's own threads ------------------------------------------------

/** What this browser did: the node has no request that says whether a thread is open. */
export type Kept = { thread: string; space: string; record: string; on: boolean; messages: number };

export type Sharing =
  /** Never shared, as far as anything says. */
  | { state: "none" }
  /** Shared from this browser and not stopped here (a terminal may have). */
  | { state: "on"; space: string; record: string }
  /** Stopped from this browser, and nothing was added since. */
  | { state: "off"; space: string; record: string }
  /** A shared copy exists; whether it still goes on is not known. */
  | { state: "unknown"; space: string; record: string };

/** `ids`: the thread's and its compaction chain's. `lists`: each space's conversations, by space ID. */
export function sharing(ids: string[], kept: Kept[], lists: Record<string, OpenThread[]>): Sharing {
  const ours = kept.filter((k) => ids.includes(k.thread));
  const on = ours.find((k) => k.on);
  if (on) return { state: "on", space: on.space, record: on.record };
  for (const [space, list] of Object.entries(lists)) {
    for (const t of list) {
      if (!t.mine || !ids.includes(t.mine)) continue;
      const off = ours.find((k) => k.space === space && k.record === t.record);
      // Grown since it was stopped here: opened again elsewhere.
      if (!off || t.messages > off.messages) return { state: "unknown", space, record: t.record };
    }
  }
  const off = ours[ours.length - 1];
  return off ? { state: "off", space: off.space, record: off.record } : { state: "none" };
}

/** `Kept`, with this entry in place of an earlier one for the same record. */
export function keep(kept: Kept[], k: Kept): Kept[] {
  return [...kept.filter((x) => !(x.space === k.space && x.record === k.record)), k].slice(-200);
}
