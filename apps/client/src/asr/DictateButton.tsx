// Composer dictation button powered by on-device TinyASR (WebAssembly).
import { useEffect, useRef, useState } from "preact/hooks";
import { languageChoices, languageLabel } from "./catalog";
import { WebAsrEngine, browserSupportsAsr, savedAsrLang, setSavedAsrLang } from "./engine";

export interface DictateProps {
  /** Base text currently in the composer before dictation started. */
  getText: () => string;
  /** Updates the composer textarea with base + dictated speech. */
  setText: (next: string) => void;
  contextTitle?: string;
  contextDescription?: string;
  disabled?: boolean;
}

export function DictateButton({ getText, setText, contextTitle, contextDescription, disabled }: DictateProps) {
  const [supported] = useState(() => browserSupportsAsr());
  const [state, setState] = useState<"idle" | "loading" | "listening">("idle");
  const [lang, setLang] = useState<string>(() => savedAsrLang());
  const [detected, setDetected] = useState<string | null>(null);
  const [progress, setProgress] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [level, setLevel] = useState(0);
  const engineRef = useRef<WebAsrEngine | null>(null);
  const prefixRef = useRef("");

  useEffect(() => {
    return () => {
      void engineRef.current?.stop();
    };
  }, []);

  if (!supported) return null;

  const combine = (spoken: string) => {
    const base = prefixRef.current;
    if (!spoken) return base;
    if (!base) return spoken;
    const sep = /\s$/.test(base) ? "" : " ";
    return base + sep + spoken;
  };

  const start = async (useLang: string) => {
    setErr(null);
    setDetected(null);
    setState("loading");
    setProgress("Preparing TinyASR…");
    prefixRef.current = getText();
    const eng = engineRef.current ?? new WebAsrEngine();
    engineRef.current = eng;
    try {
      await eng.start(
        { lang: useLang, contextTitle, contextDescription },
        {
          onProgress: (frac, stage) => {
            const pct = Math.round(frac * 100);
            setProgress(pct > 0 && pct < 100 ? `Downloading ${stage}… ${pct}%` : `Loading ${stage}…`);
          },
          onReady: () => {
            setProgress(null);
            setState("listening");
          },
          onLanguage: ({ code }) => setDetected(code),
          onLevel: (lv) => setLevel(lv),
          onText: ({ text }) => {
            setText(combine(text));
          },
          onError: (msg) => {
            setErr(msg);
            setState("idle");
            setProgress(null);
          },
        },
      );
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
      setState("idle");
      setProgress(null);
    }
  };

  const stop = async () => {
    const eng = engineRef.current;
    setState("idle");
    setProgress(null);
    setLevel(0);
    if (!eng) return;
    const finalText = await eng.stop();
    if (finalText) setText(combine(finalText));
  };

  const toggle = () => {
    if (state === "idle") void start(lang);
    else void stop();
  };

  const changeLang = (next: string) => {
    setLang(next);
    setSavedAsrLang(next);
    if (state !== "idle") {
      void stop().then(() => start(next));
    }
  };

  const choices = languageChoices();

  return (
    <span class="asr-dictate">
      <button
        type="button"
        class={"asr-mic" + (state === "listening" ? " on" : state === "loading" ? " wait" : "")}
        disabled={disabled}
        title={state === "idle" ? `Voice dictation (TinyASR · ${languageLabel(lang)})` : "Stop dictation"}
        aria-pressed={state !== "idle"}
        style={state === "listening" ? `--lv:${level.toFixed(2)}` : undefined}
        onClick={toggle}
      >
        {state === "listening" ? "⏹" : "🎙"}
      </button>
      {(state !== "idle" || err) && (
        <span class="asr-bar">
          {progress ? (
            <span class="asr-status">{progress}</span>
          ) : state === "listening" ? (
            <span class="asr-status live">
              <i class="asr-dot" />
              Listening{detected ? ` (${languageLabel(detected)})` : ""}
            </span>
          ) : null}
          {state !== "idle" && (
            <select
              class="asr-lang"
              aria-label="Dictation language"
              value={lang}
              onChange={(e) => changeLang(e.currentTarget.value)}
            >
              {choices.map((c) => (
                <option key={c.code} value={c.code}>
                  {c.label}
                </option>
              ))}
            </select>
          )}
          {err && (
            <span class="asr-err" title={err} onClick={() => setErr(null)}>
              {err}
            </span>
          )}
        </span>
      )}
    </span>
  );
}
