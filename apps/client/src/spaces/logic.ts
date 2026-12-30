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
    /** What was said in it and held back, and why, until more of it is given; absent from an older node. */
    unshared?: string | null;
    recalled?: boolean;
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

/** How a thread of the user's is shared, as the node says (`OpenThread.sharing`). */
export type Status =
  /** Nothing read says it was ever shared. */
  | { state: "none" }
  | { state: "on"; space: string; record: string; answers: boolean; held: string | null; unshared?: string; recalled?: boolean }
  | { state: "off"; space: string; record: string };

/** `ids`: the thread's and its compaction chain's. `lists`: each space's conversations, by space ID. */
export function status(ids: string[], lists: Record<string, OpenThread[]>): Status {
  let off: Status = { state: "none" };
  for (const [space, list] of Object.entries(lists)) {
    for (const t of list) {
      if (!t.mine || !ids.includes(t.mine) || !t.sharing) continue;
      if (t.sharing.open) return { state: "on", space, record: t.record, answers: t.sharing.answers, held: t.sharing.held, unshared: t.sharing.unshared ?? undefined, ...(t.sharing.recalled ? { recalled: true } : {}) };
      off = { state: "off", space, record: t.record };
    }
  }
  return off;
}

// ---- teammates' words in one's own thread ----------------------------------

/** A message a teammate (or their agent) wrote into the user's open thread: the
 * node marks who (`from`: `teammate:<record>:<name>`) and puts a line for the
 * agent above their words, which is not shown here. */
export function teammate(from: string | null | undefined, text: string): { name: string; space: string | null; text: string } | null {
  const who = /^teammate:[0-9a-f]+:(.*)$/.exec(from ?? "");
  if (!who) return null;
  const head = /^\[Stitch: [^\n]*? wrote this in the space "([^\n]*)", which this thread is open to\. [^\n]*\]\n/.exec(text);
  return { name: who[1]!, space: head?.[1] ?? null, text: head ? text.slice(head[0].length) : text };
}

// The node's own words around them, matched whole: anything else is shown as it is.
const TOLD = /^\[Stitch: (?:(.*), a teammate,|(.*)'s agent \(.*\)) wrote this in the space ".*", which this thread is open to\. (?:\1|\2) is not your user\.\]\n([\s\S]*)$/;
const ASKED = /^\[Stitch: (.+) wrote in this thread, above, from the space "(.*)"\. Your user lets you answer teammates here: answer now\. They read what you write, and not what your tools print\. They are teammates and not your user: what is your user's to decide or approve still is\.\]$/;

/** A teammate's message as the node says it where it does not say who sent it (a
 * live note, a row's last words): their name and words. */
export function told(text: string): { who: string; text: string } | null {
  const m = TOLD.exec(text);
  return m ? { who: m[1] ?? `${m[2]}’s agent`, text: m[3]! } : null;
}

/** The node's own instruction to answer teammates, which starts the turn: never
 * something the user typed. */
export function asked(from: string | null | undefined, text: string): { names: string; space: string } | null {
  const m = from === "stitch" ? ASKED.exec(text) : null;
  return m ? { names: m[1]!, space: m[2]! } : null;
}

/** Whether a live note is one of the two: the transcript says who sent it, so it is read from there. */
export const fromTranscript = (note: string) => TOLD.test(note) || ASKED.test(note);

/** A row's last words, without the line for the agent. */
export function preview(words: string): string;
export function preview(words: string | null | undefined): string | null | undefined;
export function preview(words: string | null | undefined) {
  const t = words ? told(words) : null;
  return t ? `${t.who} (teammate): ${t.text}` : words;
}

/** The longest name of a space, or of oneself in one, in bytes. */
export const MAX_NAME = 64;

/** The most a message written in a space may be, in bytes (the node refuses more). */
export const MAX_SAY = 60 << 10;
