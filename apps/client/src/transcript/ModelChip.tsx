// The model of the next turn, in the composer: a chip with the effective model
// (`Models` + `EffectiveModel`), a menu to pick another for this chat. The pick
// goes with `Chat.model`, as the TUI's does. When a thread (or a new thread's
// `NodePicker`) targets another node, both the effective model and the menu's
// model list are asked of that node.
import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import * as S from "../store";
import * as A from "../actions/state";
import { attention } from "../home/state";
import { modelGroups, modelName } from "./modelGroups";

/** `thread`: the open thread, or null for a new one. */
export function ModelChip({ thread }: { thread: string | null }) {
  const key = thread ?? "new";
  const pick = S.picks.value[key] ?? null;
  const place = thread ? null : S.newPlace.value;
  const rowNow = thread ? S.current.value : null;
  const here = attention.value?.node ?? null;
  const targetNode = thread ? (rowNow?.node || null) : S.newNode.value;
  const remote = targetNode && here && targetNode !== here ? targetNode : null;
  const [eff, setEff] = useState("");
  const [m, setM] = useState<A.ModelList | null>(() => A.cachedModels(targetNode));
  const [reserved, setReserved] = useState<A.ReservedModel[]>([]);
  const [open, setOpen] = useState(false);
  const [provider, setProvider] = useState<string | null>(null);
  const [err, setErr] = useState("");
  const [pool, setPool] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  // Only a new chat with no pick draws from the pool (that of the node it will run on).
  const rerollable = thread === null && pick === null;
  const trigger = useRef<HTMLButtonElement>(null);
  const panel = useRef<HTMLDivElement>(null);
  const lastGroup = useRef<string | null>(null);
  const groups = modelGroups(m?.models ?? []);
  useEffect(() => {
    setEff("");
    setProvider(null);
    setErr("");
    setM(A.cachedModels(targetNode));
  }, [thread, targetNode]);
  useEffect(() => {
    let live = true;
    A.effectiveModel(thread, pick, place, targetNode).then((s) => { if (live) setEff(s); }, () => { if (live) setEff(""); });
    return () => { live = false; };
  }, [thread, pick, place, targetNode, rowNow?.last_step, rowNow?.state]);
  useEffect(() => {
    setPool([]);
    if (!rerollable) return;
    let live = true;
    A.modelPool(place, remote).then((x) => { if (live) setPool(x); }, () => {});
    return () => { live = false; };
  }, [rerollable, place, remote]);
  const poolN = rerollable ? pool.length : 0;
  const reroll = () => {
    setBusy(true);
    const asked = `${remote ?? ""}\n${place ?? ""}`;
    A.rerollModel(place, remote).then((s) => { if (s && stillHere.current && nowPlace.current === asked) setEff(s); }, () => {}).finally(() => setBusy(false));
  };
  const stillHere = useRef(true);
  const nowPlace = useRef(`${remote ?? ""}\n${place ?? ""}`);
  useEffect(() => { stillHere.current = rerollable; nowPlace.current = `${remote ?? ""}\n${place ?? ""}`; }, [rerollable, place, remote]);
  useEffect(() => {
    if (!open) return;
    let live = true;
    setReserved([]);
    void A.reservedModels(targetNode).then((x) => { if (live) setReserved(x); });
    return () => { live = false; };
  }, [open, targetNode]);
  useEffect(() => {
    if (!open) return;
    const hit = A.cachedModels(targetNode);
    if (hit) { setM(hit); setErr(""); return; }
    let live = true;
    setM(null);
    setErr("");
    A.models(targetNode).then((x) => { if (live) setM(x); }, (e) => { if (live) setErr(String(e)); });
    return () => { live = false; };
  }, [open, targetNode]);
  useLayoutEffect(() => {
    if (!open || !panel.current) return;
    panel.current.scrollTop = 0;
    const buttons = Array.from(panel.current.querySelectorAll("button"));
    const previous = provider === null && lastGroup.current !== null
      ? buttons.find((b) => b.dataset.provider === lastGroup.current) : null;
    (previous ?? buttons[0])?.focus();
  }, [open, provider]);
  const close = () => {
    setOpen(false);
    setProvider(null);
    lastGroup.current = null;
    trigger.current?.focus();
  };
  const row = (v: string | null, label: string, note = "", title?: string) => (
    <button key={v ?? "auto"} title={title} class={"mi" + (pick === v ? " on" : "")} aria-pressed={pick === v} onClick={() => { A.pickModel(key, v); close(); }}>
      <span aria-hidden="true">{pick === v ? "● " : "○ "}</span>{label}{note && <span class="meta">{note}</span>}
    </button>
  );
  const short = modelName(eff);
  const onNode = remote ? ` on ${remote}` : "";
  return (
    <div class="menu modelchip" onKeyDown={(e) => {
      if (open && e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        if (provider === null) close();
        else setProvider(null);
      }
    }}>
      <button ref={trigger} class={"chipbtn" + (pick ? " picked" : "")} aria-expanded={open} aria-label={`Model: ${short || "node choice"}`} title={`Model for the next turn${onNode}: ${eff || "…"}${pick ? " (picked for this chat)" : ""}`} onClick={() => open ? close() : setOpen(true)}>
        <span class="mdot" /><span class="chiplabel">{short || "model"}</span> ▾
      </button>
      {poolN >= 2 && (
        <button class="chipbtn rerollbtn" aria-label="Another model" title={`Draw another model from the default pool (${poolN} models)`} disabled={busy} onClick={reroll}>↻</button>
      )}
      {open && (
        <>
          <div class="scrim" onClick={close} />
          <div ref={panel} class="mlist up" role="group" aria-label={provider === null ? `Choose a model${onNode}` : `${provider} models`}>
            {provider === null ? <>
              {row(null, thread ? "Thread's own / node's choice" : (remote ? `${remote}'s choice` : "Node's choice"))}
              {row("default", "default", remote ? `${remote}'s default` : (pool.length >= 2 ? `next of ${pool.length} models` : "the node's default"))}
              {row("quick", "quick", remote ? `${remote}'s quick model` : "the quick model")}
              {groups.size > 0 && <hr />}
              {[...groups].map(([name, models]) => (
                <button key={name} data-provider={name} class={"mi modelprovider" + (pick && models.includes(pick) ? " on" : "")} onClick={() => { lastGroup.current = name; setProvider(name); }}>
                  {name}<span aria-hidden="true">›</span>
                </button>
              ))}
              {!m && !err && <div class="meta" style="padding:6px">Loading{remote ? ` models on ${remote}` : ""}…</div>}
              {m?.problems.length ? <div class="meta" style="padding:6px">{m.problems.join(" · ")}</div> : null}
              {err && <div class="warn" style="padding:6px">{err}</div>}
            </> : <>
              <button class="mi modelback" onClick={() => setProvider(null)} aria-label="Back to providers">‹ {provider}</button>
              <hr />
              {groups.get(provider)?.map((x) => {
                const held = reserved.find((r) => r.model === x);
                return row(x, modelName(x), [x === m?.default && "default", held && "reserved"].filter(Boolean).join(" · "), held && A.reservedTitle(held));
              })}
            </>}
          </div>
        </>
      )}
    </div>
  );
}
