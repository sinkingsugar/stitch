// Spaces made, joined and looked after from the web client (design §2.38):
// `Request::Space`'s `create`, `invite`, `requests`, `admit`, `join`,
// `joined`, `show`, `change` and `make`. Who waits to be let in, and a join of
// one's own, are followed whatever is on screen; nobody is ever let in but by
// the user's click.
import { useEffect } from "preact/hooks";
import { signal } from "@preact/signals";
import type { SpaceChange } from "../api/SpaceChange";
import { MAX_NAME, type MemberLine, type SpaceLine } from "./logic";
import * as P from "./state";

export type JoinRequest = { request: string; space: SpaceLine; who: MemberLine; words: string; reads_history: boolean; second: boolean };
export type Invited = { space: SpaceLine; ticket: string; lasts: number; machine: boolean };
export type Joining = "dialing" | { waiting: { inviter: string; words: string } } | { joined: SpaceLine } | { failed: string };
export type JoinState = { join: string; state: Joining };
export type SpaceInfo = {
  id: string;
  name: string;
  you: MemberLine;
  members: MemberLine[];
  admins: string[];
  gone: { member: MemberLine; removed: boolean }[];
  leaving: boolean;
  notes: string[];
};
export type ChangePreview = {
  change: SpaceChange;
  destination: string;
  who: MemberLine;
  stays: number;
  cut: number;
  unasked: MemberLine[];
  admins: MemberLine[];
  carried: MemberLine[];
  notice: string[];
  confirm: string;
};
export type Changed = { told: MemberLine[]; untold: { member: MemberLine; why: string }[]; gone: boolean; waits: boolean };

/** A name as the node takes it, or why not. */
export function nameError(name: string): string | null {
  if (!name) return "Give a name.";
  if (new TextEncoder().encode(name).length > MAX_NAME || /[\u0000-\u001f\u007f-\u009f]/.test(name)) return `Up to ${MAX_NAME} bytes, without control characters.`;
  return null;
}
/** A ticket as pasted: what wrapping or a quote put in it taken out. */
export const cleanTicket = (s: string) => s.replace(/[\s"'`<>]+/g, "");

/** The node's words name terminal commands: here the buttons are said instead. */
export function webText(s: string): string {
  return s
    .replace(/ \(`stitch space leave "[^\n]*?` tries now; with `--forget`, it goes now and nobody is told\)/, "")
    .replace(/`?stitch space admin add "[^"\n]*" (?:<member>|[^`\n)]+?)(?:`|(?= settles it)|$)/g, "“Make admin”")
    .replace(/`stitch space admin drop "[^"\n]*" ([^`\n]+)`, on their node/g, "“Remove admin role” next to $1, on their computer")
    .replace(/ \(`stitch space create`\)/g, "");
}

// ---- who waits to be let in ------------------------------------------------

export const requests = signal<JoinRequest[]>([]);
export const requestsError = signal<string | null>(null);
let asking: Promise<void> | null = null;
export function readRequests(): Promise<void> {
  asking ??= (async () => {
    try {
      requests.value = await P.ask<JoinRequest[]>({ requests: { space: null } });
      requestsError.value = null;
    } catch (e) {
      requestsError.value = P.why(e);
    } finally {
      asking = null;
    }
  })();
  return asking;
}

/** The user's answer to one request. */
export async function admit(request: string, yes: boolean): Promise<void> {
  try {
    // `can_act` is for a part of spaces that has no use here: never given.
    await P.ask<null>({ admit: { request, yes, can_act: false } });
    requests.value = requests.peek().filter((r) => r.request !== request);
  } finally {
    await asking;
    await readRequests();
  }
}

/** Looks for who waits to be let in: nobody can without a space. */
export function watchRequests(any: boolean): (() => void) | undefined {
  if (!any) { requests.value = []; return; }
  void readRequests();
  return P.every(3000, readRequests);
}

/** For the whole client, whatever is on screen: the spaces there are, who
 * waits, and a join going on. */
export function useSpacesWatch() {
  const any = !!P.spaces.value?.length;
  const on = P.available.value;
  useEffect(() => {
    if (!on) return;
    void follow();
    return P.watchSpaces();
  }, [on]);
  useEffect(() => (on ? watchRequests(any) : undefined), [on, any]);
}

// ---- inviting and making ---------------------------------------------------

/** The tickets made here, by space: gone with the page. */
export const tickets = signal<Record<string, Invited & { until: number }>>({});
export async function invite(space: string): Promise<void> {
  const t = await P.ask<Invited>({ invite: { space, machine: false } }, 60_000);
  tickets.value = { ...tickets.peek(), [space]: { ...t, until: Date.now() + t.lasts * 1000 } };
}

export async function create(name: string, asName: string): Promise<void> {
  await P.ask<SpaceInfo>({ create: { name, as_name: asName } }, 60_000);
  await P.readAll(true);
}

// ---- joining ---------------------------------------------------------------

export type Join = { id: string; state: Joining };
// The tab's session storage: on the node's own client, local storage does not
// outlive the page (the apps bridge takes its place), this does.
const kept = (): Join | null => {
  try { return JSON.parse(sessionStorage.getItem("stitch.join") ?? "null") as Join | null; } catch { return null; }
};
/** This tab's join, kept over a reload: the node goes on with it. */
export const join = signal<Join | null>(kept());
function setJoin(j: Join | null) {
  join.value = j;
  try { sessionStorage.setItem("stitch.join", JSON.stringify(j)); } catch { /* private mode */ }
}
export const going = (s: Joining) => s === "dialing" || (typeof s === "object" && "waiting" in s);
export const dismissJoin = () => setJoin(null);

export async function startJoin(ticket: string, asName: string, name: string): Promise<void> {
  // Answered once the inviter's node proved itself: reaching it can take long.
  const j = await P.ask<JoinState>({ join: { ticket: cleanTicket(ticket), name: name || null, as_name: asName } }, 150_000);
  setJoin({ id: j.join, state: j.state });
  void follow();
}

let followed: string | null = null;
/** Asks how the join stands until it ends; the node holds each question a while. */
export async function follow(retry = 2000): Promise<void> {
  const id = join.peek()?.id;
  if (!id || followed === id) return;
  followed = id;
  try {
    let now = join.peek();
    while (now?.id === id && going(now.state)) {
      try {
        const j = await P.ask<JoinState>({ joined: { join: id } }, 30_000);
        if (join.peek()?.id !== id) return;
        setJoin({ id, state: j.state });
      } catch (e) {
        if (P.why(e).includes("no join")) {
          setJoin({ id, state: { failed: "Stitch no longer knows this join (it was restarted). If the space is not listed, ask for a new ticket." } });
        } else await new Promise((r) => setTimeout(r, retry));
      }
      now = join.peek();
    }
    if (now?.id === id && typeof now.state === "object" && "joined" in now.state) await P.readAll(true);
  } finally {
    if (followed === id) followed = null;
  }
}

// ---- members ---------------------------------------------------------------

export const infos = signal<Record<string, SpaceInfo>>({});
export const infoErrors = signal<Record<string, string>>({});
export async function readInfo(space: string): Promise<void> {
  try {
    const i = await P.ask<SpaceInfo>({ show: { space } });
    infos.value = { ...infos.peek(), [space]: i };
    const { [space]: _, ...rest } = infoErrors.peek();
    infoErrors.value = rest;
  } catch (e) {
    infoErrors.value = { ...infoErrors.peek(), [space]: P.why(e) };
  }
}

/** A change of who is in a space, as far as it got: looked at, then made as shown. */
export type Change = { space: string; change: SpaceChange; preview: ChangePreview | null; busy: boolean; error: string | null; done: string | null };
export const changing = signal<Change | null>(null);
export const dropChange = () => { if (!changing.peek()?.busy) changing.value = null; };

/** Looks at what `change` would do. A removal first asks every member for what
 * they have of theirs, which takes a while when one is away. */
export async function preview(space: string, change: SpaceChange): Promise<void> {
  if (changing.peek()?.busy) return;
  const c: Change = { space, change, preview: null, busy: true, error: null, done: null };
  changing.value = c;
  try {
    const p = await P.ask<ChangePreview>({ change: { space, change } }, 180_000);
    changing.value = { ...c, busy: false, preview: p };
  } catch (e) {
    changing.value = { ...c, busy: false, error: P.why(e) };
  }
}

export function outcome(c: Changed): string {
  if (c.gone) return "Done. The space is gone from this computer.";
  if (c.waits) return "Not left yet: no other member could be reached. Stitch keeps trying while it runs.";
  const untold = c.untold.map((u) => `${u.member.name} (${u.why})`).join(", ");
  return untold ? `Done. Not told yet: ${untold}. They hear of it when they are reached.` : "Done.";
}

export async function make(): Promise<void> {
  const c = changing.peek();
  if (!c?.preview || c.busy) return;
  changing.value = { ...c, busy: true, error: null };
  try {
    const done = await P.ask<Changed>({ make: { space: c.space, change: c.change, confirm: c.preview.confirm } }, 300_000);
    changing.value = { ...c, busy: false, preview: null, done: outcome(done) };
  } catch (e) {
    // What was shown is not to be approved again: it has to be looked at anew.
    changing.value = { ...c, busy: false, preview: null, error: P.why(e) };
  }
  await P.readAll(true);
  if (P.spaces.peek()?.some((s) => s.id === c.space)) await readInfo(c.space);
}
