// Sharing a thread of one's own into a space (design §2.38): the header's chip
// that says it is, and the dialog that starts and stops it.
import "./spaces.css";
import { useEffect, useState } from "preact/hooks";
import * as A from "../actions/state";
import { Modal } from "../actions/ThreadMenu";
import type { ThreadItem } from "../model";
import { reference, status, type Status } from "./logic";
import * as P from "./state";
import { openSpaces } from "../store";
import { CopyRef } from "./Spaces";

const idsOf = (t: ThreadItem) => [t.id, ...(t.earlier ?? [])];
const statusOf = (t: ThreadItem): Status => status(idsOf(t), P.lists.value);
const spaceName = (id: string) => P.spaces.value?.find((s) => s.id === id)?.name ?? "a space";

export function ShareChip({ t }: { t: ThreadItem }) {
  // The spaces themselves are watched for the whole client (`useSpacesWatch`).
  const ids = P.spaces.value?.map((x) => x.id).join() ?? "";
  useEffect(() => {
    void P.readLists();
    return P.every(30_000, P.readLists);
  }, [t.id, ids]);
  const s = statusOf(t);
  if (s.state === "none") return null;
  const said = s.state === "off" ? "Sharing stopped" : `Shared · ${spaceName(s.space)}${s.held ? " · messages waiting" : s.unshared ? " · a turn not shared" : s.answers ? " · answers" : ""}`;
  const why = s.state === "on" ? s.held ?? s.unshared : undefined;
  return (
    <button class={"sharechip " + (why ? "held" : s.state)} title={why ?? "Sharing with a space"} onClick={() => (A.dialog.value = { k: "share", thread: t.id })}>
      {said}
    </button>
  );
}

/** What letting the agent answer means, said wherever it is switched on. */
function AnswerNote() {
  return (
    <p class="meta">
      On: a message a teammate types starts a turn of your agent, at your cost, with this thread’s usual tools and approval mode (approvals come to you, and with approvals off it acts without asking); 12 turns an hour in one thread at most. What their agents write never starts one. Off: what teammates write waits for your next message.
    </p>
  );
}

export function ShareDialog({ t }: { t: ThreadItem }) {
  useEffect(() => { void P.readAll(true); }, []);
  const spaces = P.spaces.value;
  const s = statusOf(t);
  const [picked, setPicked] = useState("");
  // History stays out, and the agent answers nobody, unless asked for, each time.
  const [history, setHistory] = useState(false);
  const [answer, setAnswer] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const space = picked || (s.state !== "none" ? s.space : spaces?.[0]?.id ?? "");
  const unread = (spaces ?? []).filter((x) => P.listErrors.value[x.id]);
  // Offered only once every space has said how this thread stands there.
  const known = !!spaces && spaces.every((x) => P.lists.value[x.id]);
  const run = async (f: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      // Changed elsewhere, or done though no answer came.
      void P.readAll(true);
    }
    setBusy(false);
  };
  const close = () => (A.dialog.value = null);
  return (
    <Modal title="Share with a space" onClose={close}>
      {s.state === "on" && (
        <>
          <p class="sstate on">Shared with <b>{spaceName(s.space)}</b>. What you and your agent say goes there, and its members can write here.</p>
          <CopyRef text={reference(spaceName(s.space), s.record)} />
          <label class="scheck">
            <input type="checkbox" role="switch" checked={s.answers} disabled={busy} onChange={(e) => {
              const on = e.currentTarget.checked;
              // The node's word moves it, not the click.
              e.currentTarget.checked = s.answers;
              void run(() => P.setAnswers(s.space, t.id, on));
            }} /> Let my agent answer teammates
          </label>
          <AnswerNote />
          {s.held && <p class="sstate held">Teammates’ messages wait: {s.held}</p>}
          {s.unshared && <p class="sstate held">{s.unshared[0]!.toUpperCase() + s.unshared.slice(1)}.</p>}
          {s.recalled && <p class="sstate held">Your memory was recalled in this chat before you shared it. Your agent still has it in view and may repeat it. For a clean start, share a new chat instead.</p>}
          <div class="btns"><button class="danger" disabled={busy} onClick={() => void run(() => P.stopSharing(idsOf(t)))}>Stop sharing</button></div>
        </>
      )}
      {s.state === "off" && <p class="sstate">Sharing with <b>{spaceName(s.space)}</b> is stopped. What was already given stays there.</p>}
      {s.state !== "on" && (known && spaces.length ? (
        <>
          <label class="sfield">Space
            <select value={space} onChange={(e) => setPicked(e.currentTarget.value)}>
              {spaces.map((x) => <option key={x.id} value={x.id}>{x.name}</option>)}
            </select>
          </label>
          <label class="scheck"><input type="checkbox" checked={history} onChange={(e) => setHistory(e.currentTarget.checked)} /> Also share what was already said</label>
          <p class="meta">Its members read your messages and your agent’s replies, and can write in the thread; never what tools printed or what memory recalled. Secret values and your home folder’s path are taken out; nothing else is, and nothing is asked before each message.</p>
          <p class="meta">All members, current and future, can read it: the space keeps what it was given, also after you stop. While shared, the thread does not recall your private memory.</p>
          <label class="scheck"><input type="checkbox" role="switch" checked={answer} onChange={(e) => setAnswer(e.currentTarget.checked)} /> Let my agent answer teammates</label>
          <AnswerNote />
        </>
      ) : !unread.length && (
        <p class="meta">{P.spacesError.value ?? (spaces && !spaces.length ? <>You are in no space yet. <button class="link" onClick={() => { close(); openSpaces(); }}>Create or join one</button></> : "Reading how it is shared…")}</p>
      ))}
      {unread.map((x) => <p key={x.id} class="sperr" role="alert">Could not read {x.name}, so what is shown of sharing may be out of date: {P.listErrors.value[x.id]} <button class="link" onClick={() => void P.readList(x.id)}>Retry</button></p>)}
      {error && <p class="sperr" role="alert">{error}</p>}
      <div class="btns end">
        <button onClick={close}>Close</button>
        {s.state !== "on" && known && !!spaces.length && (
          <button class="primary" disabled={busy || !space} onClick={() => void run(() => P.share(space, t.id, history, answer))}>
            {history ? "Share with its history" : "Share from now on"}
          </button>
        )}
      </div>
    </Modal>
  );
}
