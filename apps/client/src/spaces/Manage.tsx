// The user's spaces (design §2.38): make one, join by a ticket, invite, let
// in, see who is in it, and change that. The sidebar leads here, as do the
// home view and the badge shown while someone waits.
import "./spaces.css";
import { useEffect, useState } from "preact/hooks";
import * as S from "../store";
import * as A from "./admin";
import * as P from "./state";
import type { SpaceLine } from "./logic";

/** Seen wherever the sidebar's top is: someone waits. */
export function PendingBadge() {
  const n = A.requests.value.length;
  if (!n) return null;
  return <button class="spbadge" title="Someone waits to be let into a space" onClick={() => S.openSpaces()}>{n} to admit</button>;
}

/** The home view's way here. */
export function SpacesLink() {
  if (!P.available.value) return null;
  return <button class="splink" onClick={() => S.openSpaces()}>Spaces</button>;
}

function Code({ words }: { words: string }) {
  return <div class="spcode" aria-label="Comparison code">{words}</div>;
}

/** Runs one action of a form at a time and keeps why it failed. */
function useAction() {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const run = async (f: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try { await f(); } catch (e) { setError(P.why(e)); }
    setBusy(false);
  };
  return { busy, error, run };
}

function Waiting({ r }: { r: A.JoinRequest }) {
  const a = useAction();
  return (
    <section class="spcard sprequest" aria-label={`${r.who.name} wants to join`}>
      <h2>{r.who.name} wants to join {r.space.name}</h2>
      <p>Ask them for their comparison code, by a call or face to face. Let them in only if it is exactly this one:</p>
      <Code words={r.words} />
      <p class="meta">{r.reads_history ? "They will read everything in the space, what was shared before now too." : "They will read what is shared in the space."} The name is what they typed.</p>
      {a.error && <p class="sperr" role="alert">{a.error}</p>}
      <div class="btns">
        <button class="primary" disabled={a.busy} onClick={() => void a.run(() => A.admit(r.request, true))}>The codes match: let them in</button>
        <button class="danger" disabled={a.busy} onClick={() => void a.run(() => A.admit(r.request, false))}>Decline</button>
      </div>
    </section>
  );
}

function JoinStatus({ j }: { j: A.Join }) {
  const s = j.state;
  if (typeof s === "object" && "waiting" in s) {
    return (
      <section class="spcard sprequest" aria-live="polite">
        <h2>Waiting for {s.waiting.inviter} to let you in</h2>
        <p>Read them this comparison code, by a call or face to face. Theirs has to be exactly the same:</p>
        <Code words={s.waiting.words} />
        <p class="meta">You may leave this page: the join goes on while Stitch runs.</p>
      </section>
    );
  }
  if (s === "dialing") return <section class="spcard" aria-live="polite">Reaching the inviter…</section>;
  const joined = "joined" in s;
  return (
    <section class="spcard" aria-live="polite">
      {"joined" in s ? <p class="sstate on">You are in <b>{s.joined.name}</b>.</p> : <p class="sperr" role="alert">Not joined: {s.failed}</p>}
      <div class="btns"><button onClick={A.dismissJoin}>{joined ? "OK" : "Dismiss"}</button></div>
    </section>
  );
}

function CreateForm() {
  const [name, setName] = useState("");
  const [me, setMe] = useState("");
  const [tried, setTried] = useState(false);
  const a = useAction();
  const bad = A.nameError(name.trim()) ?? A.nameError(me.trim());
  return (
    <form class="spcard spcreate" onSubmit={(e) => {
      e.preventDefault();
      setTried(true);
      if (!bad) void a.run(async () => { await A.create(name.trim(), me.trim()); setName(""); setTried(false); });
    }}>
      <h2>Create a space</h2>
      <label>Space name<input name="space" value={name} onInput={(e) => setName(e.currentTarget.value)} placeholder="Our team" /></label>
      <label>Your name in it<input name="me" value={me} onInput={(e) => setMe(e.currentTarget.value)} placeholder="What the others see" /></label>
      <p class="meta">Your name in a space cannot be changed. Only you are in it until you invite someone.</p>
      {tried && bad && <p class="sperr" role="alert">{bad}</p>}
      {a.error && <p class="sperr" role="alert">{a.error}</p>}
      <div class="btns"><button class="primary" disabled={a.busy}>{a.busy ? "Creating…" : "Create"}</button></div>
    </form>
  );
}

function JoinForm() {
  const [ticket, setTicket] = useState("");
  const [me, setMe] = useState("");
  const [name, setName] = useState("");
  const a = useAction();
  const ready = !!A.cleanTicket(ticket) && !A.nameError(me.trim());
  return (
    <form class="spcard spjoin" onSubmit={(e) => {
      e.preventDefault();
      if (ready) void a.run(async () => { await A.startJoin(ticket, me.trim(), name.trim()); setTicket(""); });
    }}>
      <h2>Join a space</h2>
      <label>Ticket<textarea name="ticket" rows={3} value={ticket} onInput={(e) => setTicket(e.currentTarget.value)} placeholder="Paste the ticket you were sent" /></label>
      <label>Your name in it<input name="me" value={me} onInput={(e) => setMe(e.currentTarget.value)} placeholder="What the others see" /></label>
      <details><summary class="meta">Call the space something else here</summary><label>Name on this computer<input name="space" value={name} onInput={(e) => setName(e.currentTarget.value)} /></label></details>
      {a.error && <p class="sperr" role="alert">{a.error}</p>}
      <div class="btns"><button class="primary" disabled={a.busy || !ready}>{a.busy ? "Reaching the inviter…" : "Join"}</button></div>
    </form>
  );
}

function Ticket({ t }: { t: A.Invited & { until: number } }) {
  const [said, setSaid] = useState("Copy ticket");
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(t.ticket);
      setSaid("Copied");
    } catch {
      setSaid("Not copied: select it");
    }
    setTimeout(() => setSaid("Copy ticket"), 2000);
  };
  return (
    <div class="spticket">
      <textarea readOnly rows={3} aria-label="Invitation ticket" value={t.ticket} onFocus={(e) => e.currentTarget.select()} />
      <div class="btns"><button class="primary" onClick={() => void copy()}>{said}</button></div>
      <p class="spnotice">
        Send it privately to one person. It is valid for {Math.round(t.lasts / 3600)} hours (until {new Date(t.until).toLocaleString()}), and only while Stitch keeps running on this computer: a restart voids it. When they use it, their request appears here and in the sidebar, and you decide.
      </p>
    </div>
  );
}

function ChangeBox({ c }: { c: A.Change }) {
  const p = c.preview;
  const verb = c.change === "leave" ? "Leave" : c.change === "forget" ? "Delete from this computer" : "remove" in c.change ? "Remove" : "admin_add" in c.change ? "Make admin" : "Take admin away";
  return (
    <div class="spchange" aria-live="polite">
      {c.busy && <p>{p ? "Working… the others are being told." : "Looking… the other members are asked first."}</p>}
      {p && (
        <>
          <b>{verb}{p.who && c.change !== "leave" && c.change !== "forget" ? `: ${p.who.name}` : ` ${p.destination}`}</b>
          {p.notice.map((n) => <p key={n}>{A.webText(n)}</p>)}
          {p.cut > 0 && <p>{p.cut} of their entries are cut off; {p.stays} stay.</p>}
          {p.unasked.length > 0 && <p class="sstate held">Could not be asked: {p.unasked.map((m) => m.name).join(", ")}. What only they have of it is lost.</p>}
        </>
      )}
      {c.error && <p class="sperr" role="alert">{A.webText(c.error)}</p>}
      {c.done && <p class="sstate on">{c.done}</p>}
      {!c.busy && (
        <div class="btns">
          {p && <button class="danger" onClick={() => void A.make()}>Confirm: {verb.toLowerCase()}</button>}
          <button onClick={A.dropChange}>{p ? "Cancel" : "Close"}</button>
        </div>
      )}
    </div>
  );
}

function SpaceCard({ space }: { space: SpaceLine }) {
  const a = useAction();
  useEffect(() => {
    void A.readInfo(space.id);
    return P.every(5000, () => A.readInfo(space.id));
  }, [space.id]);
  const i = A.infos.value[space.id];
  const error = A.infoErrors.value[space.id];
  const c = A.changing.value?.space === space.id ? A.changing.value : null;
  const t = A.tickets.value[space.id];
  const admin = !!i && i.admins.includes(i.you.id);
  const busy = !!A.changing.value?.busy;
  const change = (x: Parameters<typeof A.preview>[1]) => void A.preview(space.id, x);
  return (
    <section class="spcard spaceinfo" data-space={space.name}>
      <h2>{space.name}</h2>
      {error && <p class="sperr" role="alert">{error}</p>}
      {!i && !error && <p class="meta">Loading…</p>}
      {i && (
        <>
          <ul class="spmembers">
            {i.members.map((m) => {
              const you = m.id === i.you.id;
              const is = i.admins.includes(m.id);
              return (
                <li key={m.id}>
                  <span class="spwho"><b>{m.name}</b>{you && " (you)"}{is && <span class="chip">admin</span>}{m.machine && <span class="chip">machine</span>}</span>
                  {admin && !you && !i.leaving && (
                    <span class="btns">
                      {!m.machine && (is
                        ? <button disabled={busy} onClick={() => change({ admin_drop: { member: m.id } })}>Remove admin role</button>
                        : <button disabled={busy} onClick={() => change({ admin_add: { member: m.id } })}>Make admin</button>)}
                      <button class="danger" disabled={busy} onClick={() => change({ remove: { member: m.id } })}>Remove…</button>
                    </span>
                  )}
                </li>
              );
            })}
          </ul>
          {i.gone.length > 0 && <p class="meta">{i.gone.map((g) => `${g.member.name} ${g.removed ? "was removed" : "left"}`).join(", ")}.</p>}
          {i.notes.map((n) => <p key={n} class="meta">{A.webText(n)}</p>)}
          <div class="btns">
            {admin && !i.leaving && <button class="spinvite" disabled={a.busy} onClick={() => void a.run(() => A.invite(space.id))}>{a.busy ? "Making a ticket…" : t ? "New ticket" : "Invite someone"}</button>}
            {!i.leaving && <button disabled={busy} onClick={() => change("leave")}>Leave…</button>}
            {i.leaving && <button disabled={busy} onClick={() => change("forget")}>Delete here without telling…</button>}
          </div>
          {!admin && <p class="meta">An admin of the space invites and removes people.</p>}
          {a.error && <p class="sperr" role="alert">{a.error}</p>}
          {t && <Ticket t={t} />}
        </>
      )}
      {c && <ChangeBox c={c} />}
    </section>
  );
}

export function SpacesView() {
  useEffect(() => {
    if (!P.available.value) return;
    void P.readSpaces();
    void A.follow();
    return () => A.dropChange();
  }, [P.available.value]);
  const list = P.spaces.value;
  const join = A.join.value;
  // One that was left is no longer listed: its outcome is still said.
  const c = A.changing.value;
  const orphan = c && !list?.some((s) => s.id === c.space) ? c : null;
  return (
    <main class="shared spaces-view">
      <header>
        <div class="htitle"><h1>Spaces</h1><div class="meta">Work in the open with your team: share threads, read each other’s, write in them.</div></div>
      </header>
      <div class="transcript">
        {!P.available.value ? (
          <p class="meta">Spaces are managed in the client on your own machine, not from a remote browser.</p>
        ) : (
          <>
            {A.requests.value.map((r) => <Waiting key={r.request} r={r} />)}
            {A.requestsError.value && <p class="sperr" role="alert">Could not look for people waiting: {A.requestsError.value}</p>}
            {join && <JoinStatus j={join} />}
            {P.spacesError.value && <p class="sperr" role="alert">{P.spacesError.value}</p>}
            {!list && !P.spacesError.value && <p class="meta">Loading…</p>}
            {orphan && <ChangeBox c={orphan} />}
            {list?.map((s) => <SpaceCard key={s.id} space={s} />)}
            {list && !list.length && <p>You are in no space yet. Create one and invite your team, or join with a ticket someone sent you.</p>}
            {list && <CreateForm />}
            {list && !(join && A.going(join.state)) && <JoinForm />}
          </>
        )}
      </div>
    </main>
  );
}
