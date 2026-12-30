// Browser microphone + TinyASR Web Worker coordinator.
// Runs entirely in the browser (WebAssembly SIMD128): no audio ever leaves the device.

import { resolveLanguage } from "./catalog";

const LANG_KEY = "stitch.asr.lang";
const TARGET_SR = 16000;

export function savedAsrLang(): string {
  try {
    const v = localStorage.getItem(LANG_KEY);
    if (v && (v === "auto" || resolveLanguage(v))) return v;
  } catch {
    // ignore storage errors
  }
  return "auto";
}

export function setSavedAsrLang(lang: string): void {
  try {
    localStorage.setItem(LANG_KEY, lang);
  } catch {
    // ignore storage errors
  }
}

export function defaultFallbackLang(): string {
  if (typeof navigator !== "undefined") {
    for (const l of [navigator.language, ...(navigator.languages ?? [])]) {
      const r = l ? resolveLanguage(l) : null;
      if (r) return r.code;
    }
  }
  return "en";
}

export function browserSupportsAsr(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof Worker !== "undefined" &&
    typeof WebAssembly !== "undefined" &&
    Boolean(navigator.mediaDevices?.getUserMedia)
  );
}

export interface AsrCallbacks {
  onProgress?: (fraction: number, stage: string) => void;
  onReady?: (lang: string) => void;
  onText?: (ev: { text: string; isFinal: boolean; unfinished: boolean; reset: boolean }) => void;
  onEou?: (ev: { at: number; prob: number }) => void;
  onLanguage?: (ev: { code: string; prob: number }) => void;
  onLevel?: (level: number) => void;
  onError?: (message: string) => void;
}

export interface StartOptions {
  lang: string;
  contextTitle?: string;
  contextDescription?: string;
}

function downsample(input: Float32Array, fromRate: number, toRate: number): Float32Array {
  if (fromRate === toRate) return input.slice();
  const ratio = fromRate / toRate;
  const outLen = Math.max(1, Math.round(input.length / ratio));
  const out = new Float32Array(outLen);
  const last = input.length - 1;
  for (let i = 0; i < outLen; i++) {
    const pos = i * ratio;
    const idx = Math.min(last, Math.floor(pos));
    const next = Math.min(last, idx + 1);
    const frac = pos - idx;
    out[i] = input[idx]! * (1 - frac) + input[next]! * frac;
  }
  return out;
}

type WorkerOut =
  | { type: "progress"; fraction: number; stage: string }
  | { type: "ready"; lang: string }
  | { type: "text"; text: string; isFinal: boolean; unfinished: boolean; reset: boolean }
  | { type: "eou"; at: number; prob: number }
  | { type: "language"; code: string; prob: number }
  | { type: "stopped"; text: string }
  | { type: "error"; message: string };

/** Singleton reusable worker so downloaded/loaded WASM models stay warm in RAM across dictations & calls. */
let sharedWorker: Worker | null = null;
function getWorker(): Worker {
  if (!sharedWorker) {
    sharedWorker = new Worker("./asr-worker.js");
  }
  return sharedWorker;
}

export class WebAsrEngine {
  private stream: MediaStream | null = null;
  private ctx: AudioContext | null = null;
  private source: MediaStreamAudioSourceNode | null = null;
  private proc: ScriptProcessorNode | null = null;
  private gain: GainNode | null = null;
  private worker: Worker | null = null;
  private muted = false;
  private active = false;
  private smoothLevel = 0;
  private readyResolve: (() => void) | null = null;
  private readyReject: ((e: Error) => void) | null = null;
  private stopResolve: ((text: string) => void) | null = null;

  setMuted(m: boolean) {
    this.muted = m;
    if (m) this.smoothLevel = 0;
  }

  async start(opts: StartOptions, cb: AsrCallbacks): Promise<void> {
    if (this.active) await this.stop();
    if (!browserSupportsAsr()) {
      throw new Error("This browser does not support microphone capture or WebAssembly.");
    }
    this.active = true;
    const worker = getWorker();
    this.worker = worker;

    const ready = new Promise<void>((resolve, reject) => {
      this.readyResolve = resolve;
      this.readyReject = reject;
    });

    worker.onmessage = (ev: MessageEvent<WorkerOut>) => {
      const m = ev.data;
      if (m.type === "progress") cb.onProgress?.(m.fraction, m.stage);
      else if (m.type === "ready") {
        cb.onReady?.(m.lang);
        this.readyResolve?.();
        this.readyResolve = null;
        this.readyReject = null;
      } else if (m.type === "text") cb.onText?.(m);
      else if (m.type === "eou") cb.onEou?.({ at: m.at, prob: m.prob });
      else if (m.type === "language") cb.onLanguage?.({ code: m.code, prob: m.prob });
      else if (m.type === "stopped") {
        this.stopResolve?.(m.text);
        this.stopResolve = null;
      } else if (m.type === "error") {
        cb.onError?.(m.message);
        this.readyReject?.(new Error(m.message));
        this.readyResolve = null;
        this.readyReject = null;
        this.stopResolve?.("");
        this.stopResolve = null;
      }
    };
    worker.onerror = (e) => {
      const msg = e.message || "TinyASR worker failed";
      cb.onError?.(msg);
      this.readyReject?.(new Error(msg));
      this.readyResolve = null;
      this.readyReject = null;
    };

    try {
      // Request mic permission while still inside the user gesture before async downloads.
      const stream = await navigator.mediaDevices.getUserMedia({
        audio: {
          channelCount: 1,
          echoCancellation: true,
          noiseSuppression: true,
          autoGainControl: true,
        },
      });
      if (!this.active) {
        stream.getTracks().forEach((t) => t.stop());
        return;
      }
      this.stream = stream;

      worker.postMessage({
        type: "start",
        lang: opts.lang,
        fallbackLang: defaultFallbackLang(),
        contextTitle: opts.contextTitle,
        contextDescription: opts.contextDescription,
      });

      await ready;
      if (!this.active) return;

      const AC = window.AudioContext || (window as unknown as { webkitAudioContext: typeof AudioContext }).webkitAudioContext;
      const ctx = new AC();
      if (ctx.state === "suspended") await ctx.resume();
      this.ctx = ctx;

      const source = ctx.createMediaStreamSource(stream);
      const proc = ctx.createScriptProcessor(4096, 1, 1);
      // Mute output path to avoid feedback while keeping ScriptProcessor ticking.
      const gain = ctx.createGain();
      gain.gain.value = 0;

      const sr = ctx.sampleRate;
      proc.onaudioprocess = (e) => {
        if (!this.active || !this.worker) return;
        const ch = e.inputBuffer.getChannelData(0);
        if (this.muted) {
          this.smoothLevel = 0;
          cb.onLevel?.(0);
          return;
        }
        let sum = 0;
        for (let i = 0; i < ch.length; i++) sum += ch[i]! * ch[i]!;
        const rms = Math.sqrt(sum / Math.max(1, ch.length));
        const db = 20 * Math.log10(Math.max(rms, 1e-5));
        const shown = Math.max(0, Math.min(1, (db + 55) / 45));
        this.smoothLevel = this.smoothLevel * 0.6 + shown * 0.4;
        cb.onLevel?.(this.smoothLevel);

        const pcm = downsample(ch, sr, TARGET_SR);
        this.worker.postMessage({ type: "audio", pcm }, [pcm.buffer]);
      };

      source.connect(proc);
      proc.connect(gain);
      gain.connect(ctx.destination);
      this.source = source;
      this.proc = proc;
      this.gain = gain;
    } catch (err) {
      this.teardownAudio();
      this.active = false;
      throw err;
    }
  }

  /** Resets the current utterance inside the running worker without reopening the mic. */
  resetUtterance() {
    if (this.active && this.worker) {
      this.worker.postMessage({ type: "reset" });
    }
  }

  async stop(): Promise<string> {
    this.active = false;
    this.teardownAudio();
    const w = this.worker;
    if (!w) return "";
    return new Promise<string>((resolve) => {
      const timer = setTimeout(() => {
        this.stopResolve = null;
        resolve("");
      }, 3000);
      this.stopResolve = (text) => {
        clearTimeout(timer);
        resolve(text);
      };
      w.postMessage({ type: "stop" });
    });
  }

  private teardownAudio() {
    try {
      this.proc?.disconnect();
      this.source?.disconnect();
      this.gain?.disconnect();
    } catch {
      // ignore
    }
    this.proc = null;
    this.source = null;
    this.gain = null;
    if (this.ctx) {
      void this.ctx.close().catch(() => {});
      this.ctx = null;
    }
    if (this.stream) {
      this.stream.getTracks().forEach((t) => t.stop());
      this.stream = null;
    }
  }
}
