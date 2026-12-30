// Threads in the open (design §2.38) on screen: the sidebar's "Spaces" (each
// space's conversations, by who shared them) and the reader of one, followed
// as it goes. Sharing one's own is Share.tsx.
import "./spaces.css";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "preact/hooks";
import * as S from "../store";
import * as Nav from "../nav";
import { short } from "../home/util";
import { renderForeign } from "../markdown";
import { byAuthor, reference, type OpenMessage, type OpenThread } from "./logic";
import * as P from "./state";
import * as A from "./admin";

const iso = (at: number | null) => (at ? new Date(at * 1000).toISOString() : "");

export function CopyRef({ text }: { text: string }) {
  const [said, setSaid] = useState<"" | "Copied" | "Not copied: select it">("");
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(text);
      setSaid("Copied");
    } catch {
      setSaid("Not copied: select it");
    }
    setTimeout(() => setSaid(""), 2000);
  };
  return (
    <span class="sref">
      <code>{text}</code>
      <button title="Copy the reference your own agent reads this conversation by" onClick={() => void copy()}>{said || "Copy"}</button>
    </span>
  );
}

function Line({ space, t }: { space: string; t: OpenThread }) {
  const r = Nav.route.value;
  const sel = r.kind === "shared" && r.space === space && r.record === t.record;
  return (
    <div class={"row" + (sel ? " sel" : "")}>
      <button class="rbtn sline" aria-current={sel ? "page" : undefined} onClick={() => S.openShared(space, t.record)}>
        <span class="rt">
          <span class="title">{t.title}</span>
          <span class="meta">{t.messages === 1 ? "1 message" : `${t.messages} messages`}{t.last ? ` · ${short(iso(t.last))}` : ""}</span>
        </span>
      </button>
    </div>
  );
}

const folded = new Set<string>();

function Space({ id, name }: { id: string; name: string }) {
  const [open, setOpen] = useState(!folded.has(id));
  const list = P.lists.value[id];
  const error = P.listErrors.value[id];
  useEffect(() => {
    if (!open) return;
    void P.readList(id);
    return P.every(10_000, () => P.readList(id));
  }, [open, id]);
  return (
    <div class="space">
      <button class="spname" aria-expanded={open} onClick={() => { open ? folded.add(id) : folded.delete(id); setOpen(!open); }}>
        <span class="fold">{open ? "▾" : "▸"}</span>{name}
      </button>
      {open && error && <div class="sperr" role="alert">{error} <button class="link" onClick={() => void P.readList(id)}>Retry</button></div>}
      {open && !list && !error && <div class="meta spnote">Loading…</div>}
      {open && list && !list.length && <div class="meta spnote">No conversation is shared here yet.</div>}
      {open && list && byAuthor(list).map((a) => (
        <div key={a.id}>
          <div class="spby">{a.you ? `${a.name} (you)` : a.name}</div>
          {a.threads.map((t) => <Line key={t.record} space={id} t={t} />)}
        </div>
      ))}
    </div>
  );
}

/** The sidebar's section: always there for the user's own browser, spaces or none. */
export function SpacesSection() {
  const list = P.spaces.value;
  const open = P.sectionOpen.value ?? list?.length === 0;
  // A space made or joined elsewhere shows without a reload.
  useEffect(() => {
    if (!P.available.value) return;
    void P.readSpaces();
    return P.every(30_000, P.readSpaces);
  }, [P.available.value]);
  if (!P.available.value) return null;
  const waiting = A.requests.value;
  const join = A.join.value;
  return (
    <div class="section spaces">
      <div class="sec">
        <button class="sectoggle" aria-expanded={open} title={open ? "Collapse" : "Expand"} onClick={() => P.setSectionOpen(!open)}>
          <span class="fold">{open ? "▾" : "▸"}</span>
          <span class="sname">Spaces</span>
          {waiting.length > 0 && <span class="dot waiting" title="Someone waits to be let in" />}
        </button>
        <button class="spmanage" title="Create, join or manage spaces" onClick={() => S.openSpaces()}>Manage</button>
        <span class="scount">{list?.length ?? ""}</span>
      </div>
      {waiting.map((r) => (
        <button key={r.request} class="sppending" onClick={() => S.openSpaces()}>{r.who.name} wants to join {r.space.name}: review</button>
      ))}
      {join && A.going(join.state) && <button class="sppending" onClick={() => S.openSpaces()}>Joining a space: see the comparison code</button>}
      {open && P.spacesError.value && <div class="sperr" role="alert">{P.spacesError.value}</div>}
      {open && list && !list.length && (
        <div class="spempty">
          <div class="meta">Work in the open with your team.</div>
          <button onClick={() => S.openSpaces()}>Create or join a space</button>
        </div>
      )}
      {open && list?.map((s) => <Space key={s.id} id={s.id} name={s.name} />)}
    </div>
  );
}

/** Another person's words: nothing in them loads by itself or restyles the page. */
function Words({ text }: { text: string }) {
  const html = useMemo(() => renderForeign(text), [text]);
  // A link leaves in a tab of its own, never moving this page.
  const follow = (e: MouseEvent) => {
    const a = (e.target as HTMLElement).closest("a");
    if (!a) return;
    e.preventDefault();
    const href = a.getAttribute("href") ?? "";
    if (/^(https?|mailto):/i.test(href)) window.open(href, "_blank", "noopener,noreferrer");
  };
  return <div class="md" onClick={follow} onAuxClick={follow} dangerouslySetInnerHTML={{ __html: html }} />;
}

/** The node asking the user's agent to answer: a line, not the user's message. */
export function AskedEntry({ names, space, text }: { names: string; space: string; text: string }) {
  return (
    <details class="note sasked">
      <summary>Stitch asked your agent to answer {names} (from {space})</summary>
      <p>{text}</p>
    </details>
  );
}

/** In the user's own thread: what a teammate wrote there, never as the user's. */
export function TeammateEntry({ mate }: { mate: { name: string; space: string | null; text: string } }) {
  return (
    <div class="msg teammate">
      <div class="swho"><b>{mate.name}</b><span class="meta">teammate{mate.space ? ` · written in ${mate.space}` : ""}</span></div>
      <Words text={mate.text} />
    </div>
  );
}

function Message({ m }: { m: OpenMessage }) {
  return (
    <div class={"smsg " + (m.model ? "agent" : "person")}>
      <div class="swho">
        <b>{m.by.name}{m.model ? "’s agent" : ""}</b>
        {m.model && <span class="meta">{m.model}</span>}
        {m.at && <span class="meta" title={new Date(m.at * 1000).toLocaleString()}>{short(iso(m.at))}</span>}
      </div>
      <Words text={m.text} />
    </div>
  );
}

/** Writing in a teammate's conversation, under one's own name. */
function SayBox({ space, record, name, author, onSend }: { space: string; record: string; name: string; author: string; onSend: () => void }) {
  const s = P.saying(space, record);
  const long = P.tooLong(s.text);
  const send = () => {
    if (long) return;
    onSend();
    void P.say(space, record);
  };
  return (
    <div class="composer ssay">
      {s.error && <div class="sperr" role="alert">{s.error}</div>}
      {long && <div class="sperr" role="alert">Too long: 60 KB at most.</div>}
      <div class="sayrow">
        <textarea
          rows={2}
          aria-label={`Write in ${author}’s conversation`}
          placeholder={`Write to ${author}…`}
          value={s.text}
          readOnly={s.sending}
          onInput={(e) => P.setDraft(space, record, e.currentTarget.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
              e.preventDefault();
              send();
            }
          }}
        />
        <button class="primary" disabled={s.sending || long || !s.text.trim()} onClick={send}>{s.sending ? "Sending…" : "Send"}</button>
      </div>
      <div class="meta">Posted under your name for every member of {name}, and kept there. Whether {author}’s agent answers is {author}’s setting. Text only.</div>
    </div>
  );
}

export function SharedView({ space, record }: { space: string; record: string }) {
  const reader = useRef<P.Reader | null>(null);
  const box = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  useEffect(() => {
    if (!P.available.value) return;
    if (!P.spaces.peek()) void P.readSpaces();
    reader.current = P.follow(space, record);
    return () => reader.current?.stop();
  }, [space, record, P.available.value]);
  const r = P.reading.value;
  const mine = r?.space === space && r.record === record ? r : null;
  const name = P.spaces.value?.find((s) => s.id === space)?.name;
  const t = mine?.thread;
  const w = mine?.window;
  useLayoutEffect(() => {
    const el = box.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [w]);
  const earlier = async () => {
    const el = box.current;
    const from = el ? el.scrollHeight - el.scrollTop : 0;
    stick.current = false;
    await reader.current?.earlier();
    if (el) requestAnimationFrame(() => (el.scrollTop = el.scrollHeight - from));
  };
  return (
    <main class="shared">
      <header>
        <div class="htitle">
          <h1>{t?.title ?? "Shared conversation"}</h1>
          {t && <div class="meta">{t.mine ? "Yours" : `By ${t.by.name}`} · shared in {name ?? "a space"} </div>}
        </div>
        <div class="hctl">
          {name && <CopyRef text={reference(name, record)} />}
          {t?.mine && <button onClick={() => void S.select(t.mine!)}>Open my thread</button>}
        </div>
      </header>
      <div class="transcript" ref={box} onScroll={(e) => { const el = e.currentTarget; stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 80; }}>
        {w && w.from > 1 && <div class="earlier-more"><button class="link" onClick={() => void earlier()}>Show earlier</button></div>}
        {w?.messages.map((m) => <Message key={m.record} m={m} />)}
        {w && !w.messages.length && <div class="meta">Nothing has been said here since it was shared.</div>}
        {!P.available.value && <div class="meta">Spaces are read in the client on your own machine, not from a remote browser.</div>}
        {P.available.value && !w && !mine?.error && <div class="meta">Loading…</div>}
      </div>
      {mine?.error && (
        <div class="err" role="alert">
          {w ? "Not up to date: " : "Could not read it: "}{mine.error} <button class="link" onClick={() => void reader.current?.look()}>Retry</button>
        </div>
      )}
      {P.available.value && t && !t.mine && <SayBox space={space} record={record} name={name ?? "the space"} author={t.by.name} onSend={() => (stick.current = true)} />}
    </main>
  );
}
