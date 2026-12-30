// Browser Voice Call mode powered by on-device TinyASR (WebAssembly) + browser TTS.
// Sends spoken messages (`spoken: true`) so the model replies in short conversational
// sentences, which are read aloud as they stream with barge-in and EOU turn-taking.

import { signal } from "@preact/signals";
import { useEffect, useRef, useState } from "preact/hooks";
import * as S from "../store";
import { languageChoices, languageLabel } from "./catalog";
import { WebAsrEngine, browserSupportsAsr, savedAsrLang, setSavedAsrLang } from "./engine";
import { CallPatience, SpokenSplitter, guessSpeechLang, turnWaitMs } from "./spoken";

export const callOpen = signal<boolean>(false);

export function openCall() {
  callOpen.value = true;
}

export function closeCall() {
  callOpen.value = false;
}

type CallState = "loading" | "listening" | "processing" | "speaking";

const PATIENCE_KEY = "stitch.asr.patience";
function savedPatience(): CallPatience {
  try {
    const v = localStorage.getItem(PATIENCE_KEY);
    if (v === "short" || v === "normal" || v === "long") return v;
  } catch {
    // ignore
  }
  return "normal";
}

function speakSentence(text: string, lang: string, onEnd: () => void): SpeechSynthesisUtterance | null {
  if (typeof window === "undefined" || !("speechSynthesis" in window)) {
    onEnd();
    return null;
  }
  const u = new SpeechSynthesisUtterance(text);
  u.lang = lang;
  const voices = window.speechSynthesis.getVoices();
  const base = lang.split("-")[0]!.toLowerCase();
  const match =
    voices.find((v) => v.lang.toLowerCase() === lang.toLowerCase() && v.localService) ??
    voices.find((v) => v.lang.toLowerCase() === lang.toLowerCase()) ??
    voices.find((v) => v.lang.toLowerCase().startsWith(base + "-") && v.localService) ??
    voices.find((v) => v.lang.toLowerCase().startsWith(base));
  if (match) u.voice = match;
  u.onend = onEnd;
  u.onerror = onEnd;
  window.speechSynthesis.speak(u);
  return u;
}

export function CallOverlay() {
  const open = callOpen.value;
  if (!open) return null;
  return <CallOverlayBody />;
}

function CallOverlayBody() {
  const thread = S.current.value;
  const [state, setState] = useState<CallState>("loading");
  const [lang, setLang] = useState<string>(() => savedAsrLang());
  const [activeLang, setActiveLang] = useState<string>(() => (savedAsrLang() === "auto" ? "en" : savedAsrLang()));
  const [patience, setPatience] = useState<CallPatience>(() => savedPatience());
  const [muted, setMuted] = useState(false);
  const [ttsMuted, setTtsMuted] = useState(false);
  const [preparing, setPreparing] = useState<string | null>("Preparing TinyASR…");
  const [failure, setFailure] = useState<string | null>(null);
  const [level, setLevel] = useState(0);
  const [heard, setHeard] = useState("");
  const [said, setSaid] = useState("");
  const [reply, setReply] = useState("");
  const [ringProgress, setRingProgress] = useState<number | null>(null);
  const [elapsed, setElapsed] = useState(0);

  const engineRef = useRef<WebAsrEngine | null>(null);
  const heardRef = useRef("");
  const heardAtRef = useRef(0);
  const unfinishedRef = useRef(false);
  const eouProbRef = useRef<number | null>(null);
  const stateRef = useRef<CallState>("loading");
  const patienceRef = useRef<CallPatience>(patience);
  const ttsMutedRef = useRef(ttsMuted);
  const activeLangRef = useRef(activeLang);
  const turnActiveRef = useRef(false);
  const hushedRef = useRef(false);
  const splitterRef = useRef(new SpokenSplitter());
  const lastReplyLenRef = useRef(0);
  const speakingCountRef = useRef(0);
  const startedAtRef = useRef(Date.now());

  stateRef.current = state;
  patienceRef.current = patience;
  ttsMutedRef.current = ttsMuted;
  activeLangRef.current = activeLang;

  const cancelSpeech = () => {
    speakingCountRef.current = 0;
    if (typeof window !== "undefined" && "speechSynthesis" in window) {
      window.speechSynthesis.cancel();
    }
  };

  const enqueueSpeech = (text: string) => {
    if (ttsMutedRef.current || hushedRef.current || !text.trim()) return;
    speakingCountRef.current += 1;
    setState("speaking");
    const langTag = guessSpeechLang(text, activeLangRef.current);
    speakSentence(text, langTag, () => {
      speakingCountRef.current = Math.max(0, speakingCountRef.current - 1);
      if (speakingCountRef.current === 0 && stateRef.current === "speaking") {
        setState(turnActiveRef.current && !hushedRef.current ? "processing" : "listening");
      }
    });
  };

  const sendUtterance = (raw: string) => {
    const text = raw.trim();
    if (!text) return;
    heardRef.current = "";
    unfinishedRef.current = false;
    eouProbRef.current = null;
    setHeard("");
    setRingProgress(null);
    setSaid(text);
    setReply("");
    hushedRef.current = false;
    turnActiveRef.current = true;
    splitterRef.current = new SpokenSplitter();
    lastReplyLenRef.current = 0;
    setState("processing");
    engineRef.current?.resetUtterance();

    const cur = S.current.peek();
    if (cur) {
      void S.send(text, [], false, [], cur.id, true);
    } else {
      void S.newThread(text, [], [], true);
    }
  };

  const startEngine = async (useLang: string) => {
    if (!browserSupportsAsr()) {
      setFailure("This browser does not support WebAssembly or microphone capture.");
      setPreparing(null);
      return;
    }
    setFailure(null);
    setPreparing("Preparing TinyASR…");
    setState("loading");
    const eng = engineRef.current ?? new WebAsrEngine();
    engineRef.current = eng;
    const cur = S.current.peek();
    const roomNames = cur?.participants?.map((p) => p.name).join(", ");
    try {
      await eng.start(
        {
          lang: useLang,
          contextTitle: cur?.title ?? undefined,
          contextDescription: roomNames ? `Stitch, ${roomNames}` : "Stitch",
        },
        {
          onProgress: (f, stage) => {
            const pct = Math.round(f * 100);
            setPreparing(pct > 0 && pct < 100 ? `Downloading ${stage}… ${pct}%` : `Loading ${stage}…`);
          },
          onReady: (resolvedLang) => {
            setActiveLang(resolvedLang);
            setPreparing(null);
            setState(turnActiveRef.current ? "processing" : "listening");
          },
          onLanguage: ({ code }) => setActiveLang(code),
          onLevel: (lv) => setLevel(lv),
          onEou: ({ prob }) => {
            eouProbRef.current = prob;
          },
          onText: ({ text, unfinished }) => {
            if (!text.trim()) return;
            // Barge-in: if user speaks while Stitch is reading aloud, hush TTS immediately.
            if (stateRef.current === "speaking") {
              hushedRef.current = true;
              cancelSpeech();
              setState("listening");
            }
            heardRef.current = text;
            heardAtRef.current = performance.now();
            unfinishedRef.current = unfinished;
            eouProbRef.current = null;
            setHeard(text);
          },
          onError: (msg) => {
            setFailure(msg);
            setPreparing(null);
          },
        },
      );
    } catch (e) {
      setFailure(e instanceof Error ? e.message : String(e));
      setPreparing(null);
    }
  };

  // Start TinyASR when overlay mounts; clean up audio + TTS on unmount.
  useEffect(() => {
    startedAtRef.current = Date.now();
    void startEngine(lang);
    const clock = setInterval(() => {
      setElapsed(Math.floor((Date.now() - startedAtRef.current) / 1000));
    }, 1000);
    return () => {
      clearInterval(clock);
      cancelSpeech();
      void engineRef.current?.stop();
    };
  }, []);

  // Watch assistant streaming replies in S.entries and read sentences aloud as they arrive.
  const entries = S.entries.value;
  const working = Boolean(S.turn.value || S.turnStatus.value?.running || thread?.state === "working");
  useEffect(() => {
    if (!turnActiveRef.current) return;
    // Find latest live-assistant or assistant entry after our spoken message.
    for (let i = entries.length - 1; i >= 0; i--) {
      const e = entries[i]!;
      if (e.kind === "user") break;
      if (e.kind === "live-assistant" || e.kind === "assistant") {
        const text = e.text || "";
        setReply(text);
        if (text.length > lastReplyLenRef.current) {
          const delta = text.slice(lastReplyLenRef.current);
          lastReplyLenRef.current = text.length;
          for (const piece of splitterRef.current.feed(delta)) {
            if (piece.kind === "sentence" && piece.text) enqueueSpeech(piece.text);
          }
        }
        break;
      }
    }
    if (!working && lastReplyLenRef.current > 0) {
      turnActiveRef.current = false;
      for (const piece of splitterRef.current.flush()) {
        if (piece.kind === "sentence" && piece.text) enqueueSpeech(piece.text);
      }
      if (speakingCountRef.current === 0) setState("listening");
    }
  }, [entries, working]);

  // Turn-end ticker: drives the calm sending ring and auto-sends after TinyASR EOU + pause.
  useEffect(() => {
    const id = setInterval(() => {
      const text = heardRef.current.trim();
      if (!text || muted || stateRef.current === "loading") {
        setRingProgress(null);
        return;
      }
      const wait = turnWaitMs({
        text,
        unfinished: unfinishedRef.current,
        eouProb: eouProbRef.current,
        patience: patienceRef.current,
      });
      const quiet = performance.now() - heardAtRef.current;
      const ringWindow = Math.min(1200, wait * 0.75);
      if (quiet >= wait) {
        sendUtterance(text);
      } else if (quiet >= wait - ringWindow) {
        setRingProgress(Math.max(0, Math.min(1, (quiet - (wait - ringWindow)) / ringWindow)));
      } else {
        setRingProgress(null);
      }
    }, 100);
    return () => clearInterval(id);
  }, [muted]);

  const toggleMute = () => {
    const next = !muted;
    setMuted(next);
    engineRef.current?.setMuted(next);
    if (next) {
      heardRef.current = "";
      setHeard("");
      setRingProgress(null);
    }
  };

  const changeLang = (next: string) => {
    setLang(next);
    setSavedAsrLang(next);
    void engineRef.current?.stop().then(() => startEngine(next));
  };

  const changePatience = (next: CallPatience) => {
    setPatience(next);
    try {
      localStorage.setItem(PATIENCE_KEY, next);
    } catch {
      // ignore
    }
  };

  const stopTurn = () => {
    hushedRef.current = true;
    cancelSpeech();
    if (working) void S.cancel();
    turnActiveRef.current = false;
    setState("listening");
  };

  const endCall = () => {
    cancelSpeech();
    void engineRef.current?.stop();
    closeCall();
  };

  const mm = String(Math.floor(elapsed / 60)).padStart(2, "0");
  const ss = String(elapsed % 60).padStart(2, "0");
  const choices = languageChoices();
  const stateLabel =
    muted
      ? "Muted"
      : state === "loading"
        ? "Getting ready…"
        : state === "processing"
          ? "Thinking…"
          : state === "speaking"
            ? "Speaking…"
            : heard
              ? ringProgress !== null
                ? "Sending… (tap orb to send now)"
                : "Listening…"
              : "Listening…";

  const orbScale = 0.8 + 0.25 * (state === "listening" && !muted ? level : 0.15);
  const circumference = 2 * Math.PI * 66;
  const ringOffset = ringProgress !== null ? circumference * (1 - ringProgress) : circumference;

  const q = thread?.question ?? null;

  return (
    <div class="call-backdrop" role="dialog" aria-modal="true" aria-label="Voice call">
      <div class="call-modal">
        <div class="call-head">
          <div class="call-title">{thread?.title ?? "New voice call"}</div>
          <div class="call-meta">
            <span>{mm}:{ss}</span>
            <span>·</span>
            <span>TinyASR ({languageLabel(lang === "auto" ? activeLang : lang)}{lang === "auto" ? " · Auto" : ""})</span>
          </div>
        </div>

        <div class="call-center">
          <button
            type="button"
            class={"call-orb " + (muted ? "muted" : state)}
            style={`--scale:${orbScale.toFixed(3)}`}
            title={heard ? "Tap to send now" : stateLabel}
            onClick={() => {
              if (heardRef.current.trim()) sendUtterance(heardRef.current);
            }}
          >
            {ringProgress !== null && (
              <svg class="call-ring" viewBox="0 0 144 144" aria-hidden="true">
                <circle
                  cx="72"
                  cy="72"
                  r="66"
                  fill="none"
                  stroke="currentColor"
                  stroke-width="5"
                  stroke-linecap="round"
                  stroke-dasharray={circumference}
                  stroke-dashoffset={ringOffset}
                />
              </svg>
            )}
            <span class="call-orb-icon">
              {muted ? "🔇" : state === "speaking" ? "🔊" : state === "processing" ? "…" : "🎙"}
            </span>
          </button>
          <div class="call-state">{stateLabel}</div>
          {preparing && <div class="call-prep">{preparing}</div>}
          {failure && <div class="call-err">{failure}</div>}
        </div>

        <div class="call-transcript">
          {(heard || said) && (
            <div class={"call-you" + (heard ? " live" : "")}>{heard || said}</div>
          )}
          {reply && <div class="call-reply">{reply}</div>}
        </div>

        {q && (
          <div class="call-approval">
            <div class="call-approval-title">Approve on {thread?.node ?? "node"}?</div>
            <pre class="call-approval-text">{q.command}</pre>
            <div class="call-approval-btns">
              <button type="button" class="primary" onClick={() => void S.answer(q.id, true)}>Allow</button>
              <button type="button" class="danger" onClick={() => void S.answer(q.id, false)}>Decline</button>
            </div>
          </div>
        )}

        <div class="call-controls">
          <button type="button" class={muted ? "on" : ""} onClick={toggleMute}>
            {muted ? "Unmute" : "Mute"}
          </button>
          <button
            type="button"
            class={ttsMuted ? "on" : ""}
            onClick={() => {
              const next = !ttsMuted;
              setTtsMuted(next);
              if (next) cancelSpeech();
            }}
          >
            {ttsMuted ? "Voice off" : "Voice on"}
          </button>
          {(working || state === "speaking") && (
            <button type="button" onClick={stopTurn}>Stop</button>
          )}
          <select aria-label="Call language" value={lang} onChange={(e) => changeLang(e.currentTarget.value)}>
            {choices.map((c) => (
              <option key={c.code} value={c.code}>
                {c.label}
              </option>
            ))}
          </select>
          <select
            aria-label="Pause before sending"
            title="Pause before sending"
            value={patience}
            onChange={(e) => changePatience(e.currentTarget.value as CallPatience)}
          >
            <option value="short">Short pause</option>
            <option value="normal">Normal pause</option>
            <option value="long">Long pause</option>
          </select>
          <button type="button" class="danger" onClick={endCall}>End</button>
        </div>
      </div>
    </div>
  );
}
