import { useEffect, useRef, useState } from "preact/hooks";
import type { ScreenButtonApi } from "../api/ScreenButtonApi";
import type { ScreenInputApi } from "../api/ScreenInputApi";
import type { ScreenTargetInfo } from "../api/ScreenTargetInfo";
import type { ScreenConn } from "../conn";
import * as S from "../store";
import { activeScreen, closeScreen } from "./state";
import "./screen.css";

function mapButton(btn: number): ScreenButtonApi {
  if (btn === 2) return "right";
  if (btn === 1) return "middle";
  return "left";
}

function mapKeyName(e: KeyboardEvent): string | null {
  const k = e.key;
  if (k === " ") return "space";
  if (k === "Escape") return "escape";
  if (k === "Enter") return "enter";
  if (k === "Tab") return "tab";
  if (k === "Backspace") return "backspace";
  if (k === "Delete") return "delete";
  if (k === "ArrowUp") return "up";
  if (k === "ArrowDown") return "down";
  if (k === "ArrowLeft") return "left";
  if (k === "ArrowRight") return "right";
  if (k === "Home") return "home";
  if (k === "End") return "end";
  if (k === "PageUp") return "pageup";
  if (k === "PageDown") return "pagedown";
  if (/^F\d{1,2}$/.test(k)) return k.toLowerCase();
  if (k.length === 1) return k.toLowerCase();
  return null;
}

function modifiersOf(e: KeyboardEvent): string[] {
  const m: string[] = [];
  if (e.ctrlKey) m.push("ctrl");
  if (e.altKey) m.push("alt");
  if (e.shiftKey) m.push("shift");
  if (e.metaKey) m.push("meta");
  return m;
}

export function ScreenModal() {
  const opts = activeScreen.value;
  if (!opts) return null;
  return <ScreenDialog opts={opts} />;
}

function ScreenDialog({ opts }: { opts: NonNullable<typeof activeScreen.value> }) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const connRef = useRef<ScreenConn | null>(null);
  const dimsRef = useRef<{ w: number; h: number }>({ w: 1280, h: 720 });
  const lastMoveRef = useRef<number>(0);

  const [nodeName, setNodeName] = useState<string>(opts.node ?? "local");
  const [target, setTarget] = useState<ScreenTargetInfo | null>(null);
  const [targets, setTargets] = useState<ScreenTargetInfo[]>([]);
  const [handoffId, setHandoffId] = useState<string | null>(opts.handoff ?? null);
  const [reason, setReason] = useState<string | null>(opts.reason ?? null);
  const [fps, setFps] = useState<number>(8);
  const [status, setStatus] = useState<string>("Connecting…");
  const [error, setError] = useState<string | null>(null);
  const [textInput, setTextInput] = useState<string>("");
  const [noteInput, setNoteInput] = useState<string>("");
  const [pointMode, setPointMode] = useState<boolean>(false);
  const [pickedPoint, setPickedPoint] = useState<{ x: number; y: number } | null>(null);

  useEffect(() => {
    let alive = true;
    // Fetch available targets on the node for the switcher dropdown.
    void S.rpc({ ScreenTargets: { node: opts.node ?? null } })
      .then((rep) => {
        if (!alive) return;
        if (typeof rep === "object" && "ScreenTargets" in rep) {
          setTargets(rep.ScreenTargets);
        }
      })
      .catch(() => {});

    const conn = S.openScreenStream(
      {
        ScreenAttach: {
          node: opts.node ?? null,
          handoff: opts.handoff ?? null,
          target: opts.target ?? null,
          fps,
          max_width: 1440,
          quality: 72,
        },
      },
      (reply) => {
        if (!alive || typeof reply !== "object") return;
        if ("ScreenWelcome" in reply) {
          const w = reply.ScreenWelcome;
          setNodeName(w.node);
          setTarget(w.target);
          if (w.target.width > 0 && w.target.height > 0) {
            dimsRef.current = { w: w.target.width, h: w.target.height };
          }
          setHandoffId(w.handoff);
          setReason(w.reason);
          setStatus(`Live · ${w.target.width}×${w.target.height}`);
          setError(null);
        } else if ("ScreenFrame" in reply) {
          const f = reply.ScreenFrame;
          dimsRef.current = { w: f.width || f.encoded_width, h: f.height || f.encoded_height };
          setStatus(`Live · ${f.width}×${f.height} · frame #${f.seq}`);
          void drawFrame(canvasRef.current, f.mime, f.data_b64);
        } else if ("ScreenNotice" in reply) {
          setStatus(reply.ScreenNotice);
        } else if ("ScreenEnded" in reply) {
          setStatus(`Ended: ${reply.ScreenEnded}`);
        }
      },
      (err) => {
        if (!alive) return;
        setError(err);
      },
      () => {
        if (!alive) return;
        connRef.current = null;
      },
    );

    if (!conn) {
      setError("Live screen streaming is not available on this connection.");
      return;
    }
    connRef.current = conn;
    return () => {
      alive = false;
      conn.close();
      connRef.current = null;
    };
  }, [opts.node, opts.handoff, opts.target]);

  const sendInput = (ev: ScreenInputApi) => {
    connRef.current?.send({ ScreenInput: ev });
  };

  const toLogical = (e: MouseEvent | WheelEvent): { x: number; y: number } | null => {
    const c = canvasRef.current;
    if (!c) return null;
    const rect = c.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;
    const { w, h } = dimsRef.current;
    const nx = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    const ny = Math.max(0, Math.min(1, (e.clientY - rect.top) / rect.height));
    return { x: Math.round(nx * w), y: Math.round(ny * h) };
  };

  const onPointerDown = (e: PointerEvent) => {
    e.preventDefault();
    canvasRef.current?.focus();
    const pt = toLogical(e);
    if (!pt) return;
    if (pointMode) {
      setPickedPoint(pt);
      const label = target ? `\`${target.id}\`` : "screen";
      const snippet = `(${pt.x}, ${pt.y}) on ${label}`;
      void navigator.clipboard?.writeText(snippet).catch(() => {});
      setStatus(`Picked ${snippet} (copied)`);
      return;
    }
    sendInput({ Button: { x: pt.x, y: pt.y, button: mapButton(e.button), down: true } });
  };

  const onPointerUp = (e: PointerEvent) => {
    e.preventDefault();
    if (pointMode) return;
    const pt = toLogical(e);
    if (!pt) return;
    sendInput({ Button: { x: pt.x, y: pt.y, button: mapButton(e.button), down: false } });
  };

  const onPointerMove = (e: PointerEvent) => {
    if (pointMode) return;
    const now = performance.now();
    if (now - lastMoveRef.current < 40) return;
    lastMoveRef.current = now;
    const pt = toLogical(e);
    if (!pt) return;
    sendInput({ Move: { x: pt.x, y: pt.y } });
  };

  const onWheel = (e: WheelEvent) => {
    e.preventDefault();
    if (pointMode) return;
    const pt = toLogical(e);
    if (!pt) return;
    const dy = Math.sign(e.deltaY) * Math.max(1, Math.min(5, Math.round(Math.abs(e.deltaY) / 40)));
    const dx = Math.sign(e.deltaX) * Math.min(5, Math.round(Math.abs(e.deltaX) / 40));
    sendInput({ Scroll: { x: pt.x, y: pt.y, dx, dy } });
  };

  const onKeyDown = (e: KeyboardEvent) => {
    if (pointMode) return;
    const key = mapKeyName(e);
    if (!key) return;
    e.preventDefault();
    sendInput({ Key: { key, action: "press", modifiers: modifiersOf(e) } });
  };

  const submitText = (e: Event) => {
    e.preventDefault();
    if (!textInput) return;
    sendInput({ Text: { text: textInput } });
    setTextInput("");
    canvasRef.current?.focus();
  };

  const changeTarget = (id: string) => {
    const found = targets.find((t) => t.id === id) ?? null;
    if (found) setTarget(found);
    connRef.current?.send({ ScreenSelect: { target: id } });
  };

  const changeFps = (next: number) => {
    setFps(next);
    connRef.current?.send({ ScreenTune: { fps: next, max_width: 1440, quality: 72 } });
  };

  const handBack = (done: boolean) => {
    connRef.current?.send({
      ScreenHandBack: { done, note: noteInput.trim() || null },
    });
    closeScreen();
  };

  const sendPointToAgent = () => {
    if (!pickedPoint) return;
    const tid = target?.id ?? "default";
    const msg = `Look at (${pickedPoint.x}, ${pickedPoint.y}) on \`${tid}\` (${nodeName}) and take action there.`;
    closeScreen();
    if (S.selected.peek()) {
      void S.send(msg);
    } else {
      void navigator.clipboard?.writeText(msg).catch(() => {});
    }
  };

  return (
    <div class="screen-backdrop" onClick={(e) => { if (e.target === e.currentTarget) closeScreen(); }}>
      <div class="screen-bar">
        <span class="title">Remote screen · {nodeName}</span>
        {targets.length > 0 && (
          <select
            value={target?.id ?? ""}
            onChange={(e) => changeTarget((e.target as HTMLSelectElement).value)}
            title="Switch display or window"
          >
            {targets.map((t) => (
              <option key={t.id} value={t.id}>
                [{t.kind}] {t.title} ({t.width}×{t.height})
              </option>
            ))}
          </select>
        )}
        <select
          value={String(fps)}
          onChange={(e) => changeFps(Number((e.target as HTMLSelectElement).value))}
          title="Frame rate"
        >
          <option value="5">5 fps</option>
          <option value="8">8 fps</option>
          <option value="15">15 fps</option>
        </select>
        <span class="sp" />
        <button
          class={pointMode ? "primary" : ""}
          title="Click on the screen to pick logical coordinates for the agent instead of clicking remotely"
          onClick={() => setPointMode((v) => !v)}
        >
          {pointMode ? "Point & tell: ON" : "Point & tell"}
        </button>
        {pickedPoint && S.selected.value && (
          <button class="primary" onClick={sendPointToAgent}>
            Tell agent ({pickedPoint.x}, {pickedPoint.y})
          </button>
        )}
        <button onClick={closeScreen}>Close</button>
      </div>

      {handoffId && (
        <div class="screen-handoff">
          <div class="reason">
            <b>Handoff:</b> {reason || "Your turn on this screen"}
            <span class="meta"> · screenshots are paused for the model until you hand back</span>
          </div>
          <input
            type="text"
            placeholder="Optional note for agent…"
            value={noteInput}
            onInput={(e) => setNoteInput((e.target as HTMLInputElement).value)}
          />
          <button class="primary" onClick={() => handBack(true)}>Hand back (Done)</button>
          <button class="danger" onClick={() => handBack(false)}>Decline</button>
        </div>
      )}

      {error && <div class="err" onClick={() => setError(null)}>{error}</div>}

      <div class="screen-stage">
        <canvas
          ref={canvasRef}
          tabIndex={0}
          class={pointMode ? "point-mode" : ""}
          onPointerDown={onPointerDown}
          onPointerUp={onPointerUp}
          onPointerMove={onPointerMove}
          onWheel={onWheel}
          onKeyDown={onKeyDown}
          onContextMenu={(e) => e.preventDefault()}
        />
        <div class="screen-status">{status}</div>
      </div>

      <form class="screen-foot" onSubmit={submitText}>
        <input
          type="text"
          placeholder="Type or paste text to send (great for passwords / 2FA codes)…"
          value={textInput}
          onInput={(e) => setTextInput((e.target as HTMLInputElement).value)}
        />
        <button type="submit" class="primary">Send text</button>
        <button type="button" onClick={() => sendInput({ Key: { key: "enter", action: "press", modifiers: [] } })}>Enter</button>
        <button type="button" onClick={() => sendInput({ Key: { key: "tab", action: "press", modifiers: [] } })}>Tab</button>
        <button type="button" onClick={() => sendInput({ Key: { key: "escape", action: "press", modifiers: [] } })}>Esc</button>
      </form>
    </div>
  );
}

async function drawFrame(canvas: HTMLCanvasElement | null, mime: string, b64: string) {
  if (!canvas) return;
  try {
    const bin = atob(b64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    const blob = new Blob([bytes], { type: mime || "image/jpeg" });
    const bmp = await createImageBitmap(blob);
    if (canvas.width !== bmp.width || canvas.height !== bmp.height) {
      canvas.width = bmp.width;
      canvas.height = bmp.height;
    }
    const ctx = canvas.getContext("2d");
    ctx?.drawImage(bmp, 0, 0);
    bmp.close();
  } catch {
    // Ignore malformed or aborted frames during teardown.
  }
}
