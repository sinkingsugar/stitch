// `?mock`'s spaces: two, with teammates' conversations, one of them going on
// (a message every few seconds), and what sharing answers.
import type { SpaceOp } from "../api/SpaceOp";
import type { MemberLine, OpenMessage, OpenThread } from "./logic";

const hex = (c: string) => c.repeat(64);
const you: MemberLine = { id: "0001", name: "Sam", machine: false };
const ada: MemberLine = { id: "0002", name: "Ada", machine: false };
const lin: MemberLine = { id: "0003", name: "Lin", machine: false };
const spaces = [{ id: hex("a"), name: "atlas team" }, { id: hex("b"), name: "side project" }];

type Held = { thread: OpenThread; messages: OpenMessage[] };
const now = () => Math.floor(Date.now() / 1000);
let n = 0;
const msg = (by: MemberLine, text: string, model: string | null = null, at = now()): OpenMessage => ({ record: (++n).toString(16).padStart(64, "c"), by, model, at, text });
const held = (record: string, title: string, by: MemberLine, messages: OpenMessage[], mine: string | null = null): Held => ({ thread: { record, title, by, mine, messages: 0, last: null }, messages });

const model = "anthropic/claude-opus-5-5";
const importer = held(hex("1"), "Fix the importer's date parsing", ada, [
  msg(ada, "The importer drops rows whose date has no zone. Find out why.", null, now() - 600),
  msg(ada, "It parses with `parse_rfc3339`, which needs an offset:\n\n```rust\nlet at = OffsetDateTime::parse(s, &Rfc3339)?;\n```\n\nI will fall back to the file's zone. <img src=\"https://example.invalid/pixel\"><style>body{display:none}</style>[the spec](https://example.invalid/spec)", model, now() - 540),
]);
const inSpace: Record<string, Held[]> = {
  [hex("a")]: [importer, held(hex("2"), "Benchmark the sync protocol", lin, [msg(lin, "Measure a cold sync of 10k records.", null, now() - 4000)])],
  [hex("b")]: [],
};
const more = ["Added the fallback and a test with a zone-less row.", "`cargo test importer`: 14 passed.", "Should the file's zone come from its header or a flag?"];

export function mockSpace(op: SpaceOp): string[] {
  const line = (v: unknown) => [JSON.stringify(v)];
  const out = (h: Held): OpenThread => ({ ...h.thread, messages: h.messages.length, last: h.messages.at(-1)?.at ?? null });
  if (op === "list") return line(spaces);
  if (typeof op !== "object") throw new Error("not in the mock");
  if ("threads" in op) return line((inSpace[op.threads.space] ?? []).map(out));
  if ("thread" in op) {
    const h = inSpace[op.thread.space]?.find((x) => x.thread.record === op.thread.thread);
    if (!h) throw new Error(`\`${op.thread.thread}\` is not a conversation of this space`);
    if (h === importer && more.length && now() - (h.messages.at(-1)!.at ?? 0) >= 4) h.messages.push(msg(ada, more.shift()!, model));
    const { from, limit } = op.thread;
    const first = from == null ? Math.max(0, h.messages.length - limit) : Math.min(from - 1, h.messages.length);
    return line({ thread: out(h), from: first + 1, messages: h.messages.slice(first, first + limit) });
  }
  if ("open" in op) {
    const all = Object.values(inSpace).flat();
    if (all.some((h) => h.thread.mine === op.open.thread && open.has(op.open.thread))) throw new Error("that thread is open to a space already");
    const list = (inSpace[op.open.space] ??= []);
    let h = list.find((x) => x.thread.mine === op.open.thread);
    if (!h) list.push((h = held((++n).toString(16).padStart(64, "d"), "My shared thread", you, op.open.history ? [msg(you, "What was said before.")] : [], op.open.thread)));
    open.add(op.open.thread);
    return line(out(h));
  }
  if ("close" in op) {
    if (!open.delete(op.close.thread)) throw new Error("that thread is not open to a space");
    return line(null);
  }
  throw new Error("not in the mock");
}
const open = new Set<string>();
