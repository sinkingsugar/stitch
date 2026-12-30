// Thread actions (design §2.24, batch 3b): the requests behind the header
// menu, the per-message actions and the search box. Each uses an existing
// `Request`: Rename, Pin, Fork (also compact and summarize), ReadOnly, Models
// and EffectiveModel, Toolset, DeleteThreads, Rewind, Search.
import { asked, teammate } from "../spaces/logic";
import { signal } from "@preact/signals";
import * as S from "../store";
import type { SearchHit } from "../api/SearchHit";
import type { Request } from "../api/Request";
import type { Reply } from "../api/Reply";
import type { SetItem } from "../api/SetItem";
import type { Entry } from "../model";
import type { StagedScope } from "../scopes";
import { parse as parseDoomed, type Doomed } from "./doomed";

export type Dialog =
  | { k: "rename" }
  | { k: "fork"; upto: string | null; preset: "fork" | "compact" | "summarize" | "to_chat" }
  | { k: "delete" }
  | { k: "rewind"; id: string; text: string }
  | { k: "tools" }
  | { k: "node" }
  | { k: "share"; thread: string };

/** Text for the composer to take in place of what it holds (edit & resend). */
export const edit = signal<{ text: string; files: import("../transcript/blob").Staged[]; scopes?: StagedScope[] } | null>(null);
export const dialog = signal<Dialog | null>(null);
export const menuOpen = signal(false);
/** Text for the composer to take (a quote); the composer clears it. */
export const draft = signal<string | null>(null);
/** A message to scroll to and mark (a search hit). */
export const focusMsg = signal<{ mid: string; route: number } | null>(null);
export const focusedMid = () => {
  const focus = focusMsg.value;
  return focus && focus.route === S.nav.value ? focus.mid : null;
};
export const busy = signal<string | null>(null);

/** The "new thread" form is shown (the sidebar's ＋, "Ask about this"); any navigation closes it (app.tsx). */
export const showNew = signal(false);
/** Scopes for a composer to stage (design §2.27): the map's "Ask about this",
 * its tray, the thread menu. `to`: the thread whose composer takes them, null
 * for the new thread's. The composer clears it. */
export const pendingScopes = signal<{ to: string | null; scopes: StagedScope[] } | null>(null);

/** A new thread with these scopes staged, in `place` (a thread row's place label) when given. */
export async function askInNew(scopes: StagedScope[], place?: string | null) {
  if (!scopes.length) return;
  pendingScopes.value = { to: null, scopes };
  showNew.value = true;
  if (place == null) return;
  await S.loadPlaces();
  const p = S.places.value.find((x) => x.label === place || x.key === place);
  if (p) S.newPlace.value = p.key;
  else if (place === "global") S.newPlace.value = null;
}

/** Stages these scopes in an existing conversation's composer, opening it. */
export async function attachTo(thread: string, scopes: StagedScope[]) {
  if (!scopes.length) return;
  pendingScopes.value = { to: thread, scopes };
  if (S.selected.value !== thread || S.homeView.value) await S.select(thread);
}

const fail = (e: unknown) => {
  S.error.value = e instanceof Error ? e.message : String(e);
};

/** Runs an action: `busy` says what is happening, an error shows in the thread. */
export async function run<T>(what: string, f: () => Promise<T>): Promise<T | undefined> {
  busy.value = what;
  S.error.value = null;
  try {
    return await f();
  } catch (e) {
    fail(e);
  } finally {
    busy.value = null;
  }
}

export const rename = (thread: string, title: string) =>
  run("renaming", async () => {
    await S.rpc({ Rename: { thread, title } });
    await S.refresh();
  });

export const pin = (thread: string, on: boolean) =>
  run("pinning", async () => {
    await S.rpc({ Pin: { thread, on } });
    await S.refresh();
  });

export const readOnly = (thread: string, on: boolean) =>
  run("switching mode", async () => {
    await S.rpc({ ReadOnly: { thread, on } });
    await S.refresh();
  });

export const setExpiry = (thread: string, ttl_secs: number | null) =>
  run(ttl_secs ? "setting expiry" : "making permanent", async () => {
    await S.rpc({ SetExpiry: { thread, ttl_secs, from_thread: null } });
    await S.refresh();
  });

/** Compact remaining time until an RFC 3339 expiry timestamp (`23h`, `45m`, `<1m`, `soon`). */
export function expiresIn(iso: string): string {
  const secs = Math.floor((Date.parse(iso) - Date.now()) / 1000);
  if (!Number.isFinite(secs) || secs <= 0) return "soon";
  if (secs < 60) return "<1m";
  if (secs < 3600) return `${Math.floor(secs / 60)}m`;
  if (secs < 86400 * 2) return `${Math.round(secs / 3600)}h`;
  return `${Math.round(secs / 86400)}d`;
}

/** Threads' Linux sandbox (design §2.32): the user's switch, read when a
 * thread's header shows (`Request::Guest`). */
export const sandbox = signal<Record<string, boolean>>({});
const linesOf = (r: Reply): string[] => {
  if (typeof r !== "object" || !("Lines" in r)) throw new Error("unexpected reply");
  return r.Lines;
};
export async function readSandbox(thread: string) {
  try {
    const on = linesOf(await S.rpc({ Guest: { thread, on: null } }))[0] === "on";
    sandbox.value = { ...sandbox.value, [thread]: on };
  } catch { /* an older node: nothing shown */ }
}
export const setSandbox = (thread: string, on: boolean) =>
  run(on ? "turning the Linux sandbox on" : "turning the Linux sandbox off", async () => {
    const now = linesOf(await S.rpc({ Guest: { thread, on } }))[0] === "on";
    sandbox.value = { ...sandbox.value, [thread]: now };
  });

/** The node's Linux guest, as `Request::GuestInfo` says it. */
export interface GuestSource { name: string; about: string; url: string; license: string }
export interface GuestInfo {
  supported: boolean; installed: boolean; enabled: boolean; available: boolean; running: number;
  status: string[]; name: string; version: string; summary: string;
  download_bytes: number; installed_bytes: number; sources: GuestSource[];
}
export const guest = signal<GuestInfo | null>(null);
export async function readGuest(quiet = false) {
  try {
    guest.value = JSON.parse(linesOf(await S.rpc("GuestInfo"))[0] ?? "null") as GuestInfo;
  } catch (e) {
    guest.value = null;
    if (!quiet) fail(e);
  }
}
/** Whether a thread's sandbox switch means anything here: the node has the
 * guest installed, on, and a host for it. */
export const guestUsable = () => {
  const g = guest.value;
  return !!g && g.supported && g.installed && g.enabled;
};
const guestDo = (what: string, r: Request) =>
  run(what, async () => {
    await S.rpc(r);
    await readGuest();
  });
export const guestInstall = () => guestDo("downloading the Linux guest (about 85 MB)", "GuestInstall");
export const guestOn = (on: boolean) => guestDo(on ? "turning the Linux guest on" : "turning the Linux guest off", { GuestSet: { on } });
export const guestReset = () => guestDo("resetting the Linux guest's disks", { GuestReset: { thread: null } });
export const guestRemove = () => guestDo("removing the Linux guest", "GuestRemove");

export interface ForkOpts {
  upto: string | null;
  last: number | null;
  no_attachments: boolean;
  no_tools: boolean;
  summarize: boolean;
  as_chat?: boolean;
}

/** Forks (compact and summarize are forks with a summary) and opens the new thread. */
export const fork = (thread: string, o: ForkOpts) =>
  run(o.summarize ? "summarizing (a model call)" : "forking", async () => {
    const r = await S.rpc({ Fork: { thread, ...o, as_chat: o.as_chat ?? false } });
    if (typeof r === "object" && "Forked" in r) {
      await S.refresh();
      await S.select(r.Forked);
      return true;
    }
    throw new Error("unexpected reply to fork");
  });

export const rewind = (thread: string, upto: string | null) =>
  run("rewinding", async () => {
    await S.rpc({ Rewind: { thread, upto } });
    await S.refresh();
    await S.select(thread);
    return true;
  });

/** What deleting a thread takes with it (its compaction chain), each with
 *  its role (`doomed.ts`). */
export async function doomed(thread: string): Promise<Doomed[]> {
  const r = await S.rpc({ DeleteThreads: { threads: [thread], spawned_by: null, dry_run: true, from_thread: null } });
  if (typeof r !== "object" || !("Lines" in r)) throw new Error("unexpected reply");
  return r.Lines.map(parseDoomed);
}

export const remove = (thread: string) =>
  run("deleting", async () => {
    await S.rpc({ DeleteThreads: { threads: [thread], spawned_by: null, dry_run: false, from_thread: null } });
    S.goHome();
    await S.refresh();
  });

export interface ModelList {
  models: string[];
  problems: string[];
  default: string;
}
const MODELS_TTL = 5 * 60_000;
const modelsCache = new Map<string, { at: number; list: ModelList }>();
const nodeKey = (node: string | null | undefined) => node ?? "";
export function cachedModels(node: string | null = null): ModelList | null {
  const hit = modelsCache.get(nodeKey(node));
  return hit && Date.now() - hit.at < MODELS_TTL ? hit.list : null;
}
export function clearModelsCache() {
  modelsCache.clear();
  reservedCache.clear();
}
/** A model the user's settings reserve (the node's `modelset::Reserved`). */
export interface ReservedModel {
  model: string;
  /** The same model on another provider, unreserved. */
  instead: string | null;
  note: string | null;
}
const reservedCache = new Map<string, { at: number; list: ReservedModel[] }>();
/** The reserved models of `node`, for a picker to mark. None when they
 * cannot be read (a remote browser may not): the node still refuses one
 * the user has not confirmed. */
export async function reservedModels(node: string | null = null): Promise<ReservedModel[]> {
  const hit = reservedCache.get(nodeKey(node));
  if (hit && Date.now() - hit.at < MODELS_TTL) return hit.list;
  try {
    const r = await S.rpc({ ModelSettings: { input: JSON.stringify({ action: "reserved", node }) } });
    if (typeof r !== "object" || !("Lines" in r)) return [];
    const list = r.Lines.map((l) => JSON.parse(l) as ReservedModel);
    reservedCache.set(nodeKey(node), { at: Date.now(), list });
    return list;
  } catch {
    return [];
  }
}
/** A reserved model's title in a picker: where else it runs, the user's note. */
export const reservedTitle = (r: ReservedModel) =>
  ["Reserved in your model settings", r.instead && `the same model runs unreserved as ${r.instead}`, r.note].filter(Boolean).join(" · ");
export async function models(node: string | null = null): Promise<ModelList> {
  const hit = cachedModels(node);
  if (hit) return hit;
  const r = await S.rpc({ Models: { node } });
  if (typeof r !== "object" || !("Models" in r)) throw new Error("unexpected reply");
  modelsCache.set(nodeKey(node), { at: Date.now(), list: r.Models });
  return r.Models;
}
/** The model the next turn would use (the node's resolver), given the pick. */
export async function effectiveModel(
  thread: string | null,
  pick: string | null,
  place: string | null = null,
  node: string | null = null,
): Promise<string> {
  const r = await S.rpc({ EffectiveModel: { thread, place, cwd: null, model: pick, node } });
  if (typeof r !== "object" || !("Lines" in r)) throw new Error("unexpected reply");
  return r.Lines[0] ?? "";
}
const poolKey = (place: string | null, node: string | null) => `${node ?? ""}\n${place ?? ""}`;
const pools = new Map<string, Promise<string[]>>();
const modelSettings = async (action: "pool" | "reroll", place: string | null, node: string | null): Promise<string[]> => {
  const r = await S.rpc({ ModelSettings: { input: JSON.stringify({ action, role: "default", place, node }) } });
  if (typeof r !== "object" || !("Lines" in r)) throw new Error("unexpected reply");
  return r.Lines;
};
/** The models of the `default` pool of `node` (null: this one) for a new chat in `place` (one: no pool). Asked once per place and node. */
export function modelPool(place: string | null = null, node: string | null = null): Promise<string[]> {
  const key = poolKey(place, node);
  let p = pools.get(key);
  if (!p) {
    p = modelSettings("pool", place, node);
    pools.set(key, p);
    p.catch(() => pools.delete(key));
  }
  return p;
}
export const clearModelPools = () => pools.clear();
/** Moves the bag of `node` (null: this one) on to another model without running it; the model shown now. */
export async function rerollModel(place: string | null = null, node: string | null = null): Promise<string> {
  return (await modelSettings("reroll", place, node))[0] ?? "";
}
/** `default` and `quick` resolve on whichever node runs the turn. */
export const isModelAlias = (model: string | null | undefined) => model === "default" || model === "quick";
/** `thread`: a thread's ID, or "new" for the next new thread. */
export const pickModel = (thread: string, model: string | null) => {
  const m = { ...S.picks.value };
  if (model) m[thread] = model;
  else delete m[thread];
  S.picks.value = m;
};
/** Drops a concrete model pick when switching the target node; keeps aliases (`default`, `quick`). */
export const clearConcretePick = (thread: string) => {
  const cur = S.picks.value[thread];
  if (cur && !isModelAlias(cur)) pickModel(thread, null);
};

export interface Sets {
  tools: SetItem[];
  skills: SetItem[];
}
/** A thread's tool and skill sets; `+name` / `-name` entries are written first. */
export async function toolset(thread: string, tools: string[] = [], skills: string[] = []): Promise<Sets> {
  const r = await S.rpc({ Toolset: { thread, cwd: null, global: false, tools, skills } });
  if (typeof r !== "object" || !("Toolset" in r)) throw new Error("unexpected reply");
  return r.Toolset;
}

export async function search(query: string, words = false): Promise<SearchHit[]> {
  const r = await S.rpc(words ? { SearchWords: { query, limit: 40 } } : { Search: { query, here: false, cwd: null, limit: 40 } });
  if (typeof r !== "object" || !("Hits" in r)) throw new Error("unexpected reply");
  return r.Hits;
}

/** Opens a hit's thread and scrolls to its message when it is shown. */
export async function openHit(h: SearchHit) {
  focusMsg.value = null;
  const route = await S.select(h.thread);
  if (route === undefined || route !== S.nav.peek()) return;
  const mid = `${h.thread}#${h.msg}`;
  // Earlier than the transcript's window: read back to the exact source.
  if (!(await S.reveal((e) => "mid" in e && e.mid === mid, route))) {
    if (route === S.nav.peek()) S.error.value = "This search result’s message could not be found in the transcript.";
    return;
  }
  if (route === S.nav.peek()) focusMsg.value = { mid, route };
}

export function quote(text: string) {
  draft.value = text.split("\n").map((l) => "> " + l).join("\n") + "\n\n";
}

export async function copy(text: string) {
  try {
    await navigator.clipboard.writeText(text);
    S.error.value = null;
  } catch (e) {
    fail(e);
  }
}

/** The transcript as Markdown. */
export function markdown(title: string, items: Entry[]): string {
  const out = [`# ${title}`, ""];
  for (const e of items) {
    const mate = e.kind === "user" ? teammate(e.from, e.text) : null;
    if (mate) out.push(`## ${mate.name} (teammate)`, "", mate.text, "");
    else if (e.kind === "user" && asked(e.from, e.text)) out.push("## Stitch", "", e.text, "");
    else if (e.kind === "user") out.push("## You", "", e.text, "");
    else if (e.kind === "assistant") out.push("## Assistant", "", e.text, "");
    else if (e.kind === "tool") {
      out.push(`- \`${e.call.replace(/`/g, "'")}\`${e.result && !e.result.ok ? " (failed)" : ""}`);
    } else if (e.kind === "failed") out.push(`> ${e.text}`, "");
  }
  return out.join("\n").replace(/\n{3,}/g, "\n\n") + "\n";
}
