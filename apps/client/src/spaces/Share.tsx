// Sharing a thread of one's own into a space (design §2.38): the header's chip
// that says it is, and the dialog that starts and stops it.
import "./spaces.css";
import { useEffect, useState } from "preact/hooks";
import * as A from "../actions/state";
import { Modal } from "../actions/ThreadMenu";
import type { ThreadItem } from "../model";
import { reference, sharing, type Sharing } from "./logic";
import * as P from "./state";
import { CopyRef } from "./Spaces";

const idsOf = (t: ThreadItem) => [t.id, ...(t.earlier ?? [])];
const stateOf = (t: ThreadItem): Sharing => sharing(idsOf(t), P.kept.value, P.lists.value);
const spaceName = (id: string) => P.spaces.value?.find((s) => s.id === id)?.name ?? "a space";

export function ShareChip({ t }: { t: ThreadItem }) {
  useEffect(() => {
    void P.readAll();
    return P.every(30_000, P.readAll);
  }, [t.id]);
  const s = stateOf(t);
  if (s.state === "none") return null;
  const name = spaceName(s.space);
  const said = s.state === "on" ? `Shared · ${name}` : s.state === "off" ? "Sharing stopped" : `Shared copy · ${name}`;
  return (
    <button class={"sharechip " + s.state} title="Sharing with a space" onClick={() => (A.dialog.value = { k: "share" })}>
      {said}
    </button>
  );
}

export function ShareDialog({ t }: { t: ThreadItem }) {
  useEffect(() => { void P.readAll(); }, []);
  const spaces = P.spaces.value;
  const s = stateOf(t);
  const [picked, setPicked] = useState("");
  // History stays out unless asked for, each time.
  const [history, setHistory] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const space = picked || (s.state !== "none" ? s.space : spaces?.[0]?.id ?? "");
  const run = async (f: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try { await f(); } catch (e) { setError(e instanceof Error ? e.message : String(e)); }
    setBusy(false);
  };
  const close = () => (A.dialog.value = null);
  // Elsewhere opened: the node says so, and stopping is what is left to do.
  const open = !!error?.includes("open to a space already");
  return (
    <Modal title="Share with a space" onClose={close}>
      {s.state === "on" && (
        <>
          <p class="sstate on">Shared with <b>{spaceName(s.space)}</b>. What you and your agent say from now on goes there.</p>
          <CopyRef text={reference(spaceName(s.space), s.record)} />
        </>
      )}
      {s.state === "off" && <p class="sstate">Sharing with <b>{spaceName(s.space)}</b> is stopped. What was already given stays there.</p>}
      {s.state === "unknown" && (
        <>
          <p class="sstate unknown">This thread has a shared copy in <b>{spaceName(s.space)}</b>. The node does not say whether it is still being shared (it may have been started or stopped in a terminal).</p>
          <CopyRef text={reference(spaceName(s.space), s.record)} />
        </>
      )}
      {(s.state === "on" || s.state === "unknown" || open) && (
        <div class="btns"><button class="danger" disabled={busy} onClick={() => void run(() => P.stopSharing(idsOf(t)))}>Stop sharing</button></div>
      )}
      {s.state !== "on" && (spaces?.length ? (
        <>
          <label class="sfield">Space
            <select value={space} onChange={(e) => setPicked(e.currentTarget.value)}>
              {spaces.map((x) => <option key={x.id} value={x.id}>{x.name}</option>)}
            </select>
          </label>
          <label class="scheck"><input type="checkbox" checked={history} onChange={(e) => setHistory(e.currentTarget.checked)} /> Also share what was already said</label>
          <p class="meta">Its members read your messages and your agent’s replies; never what tools printed or what memory recalled. Secret values and your home folder’s path are taken out; nothing else is, and nothing is asked before each message.</p>
          <p class="meta">All members, current and future, can read it: the space keeps what it was given, also after you stop. While shared, the thread does not recall your private memory.</p>
        </>
      ) : (
        <p class="meta">{P.spacesError.value ?? (spaces ? "You are in no space yet: create or join one with `stitch space` in a terminal." : "Loading…")}</p>
      ))}
      {error && <p class="sperr" role="alert">{error}</p>}
      <div class="btns end">
        <button onClick={close}>Close</button>
        {s.state !== "on" && !!spaces?.length && (
          <button class="primary" disabled={busy || !space} onClick={() => void run(() => P.share(space, t.id, history))}>
            {history ? "Share with its history" : "Share from now on"}
          </button>
        )}
      </div>
    </Modal>
  );
}
