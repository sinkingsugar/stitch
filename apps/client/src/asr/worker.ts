// TinyASR Web Worker (built as dist/asr-worker.js, served from 'self' so it works under
// strict `worker-src 'self'` CSP with no blob: URLs).
// Runs tinyasr.wasm (SIMD128) + Silero VAD + optional tinylid for auto language detection.

import { HF_MODEL_BASE, LID_FILE, LOCAL_MODEL_BASE, PACKS, VAD_FILE, allDetectableCodes, resolveLanguage } from "./catalog";

interface WasmExports {
  memory: WebAssembly.Memory;
  tinyasr_alloc(n: number): number;
  tinyasr_dealloc(p: number, n: number): void;
  tinyasr_clock(): number;
  tinyasr_load(asr: number, asrLen: number, vad: number, vadLen: number, err: number, errLen: number): number;
  tinyasr_free(m: number): void;
  tinyasr_session_new(m: number, lang: number, clock: number, beam: number, lowCpu: number, err: number, errLen: number): number;
  tinyasr_session_set_context(s: number, title: number, desc: number, caption: number, score: number): void;
  tinyasr_session_push(s: number, pcm: number, n: number): number;
  tinyasr_session_finish(s: number): number;
  tinyasr_session_free(s: number): void;
  tinylid_alloc(n: number): number;
  tinylid_dealloc(p: number, n: number): void;
  tinylid_load(buf: number, len: number): number;
  tinylid_set_vad(m: number, vad: number, len: number): number;
  tinylid_detect(m: number, audio: number, n: number, candidates: number, langOut: number, langLen: number, pOut: number): number;
}

interface Word {
  text: string;
  start: number;
  end: number;
  join?: boolean;
}

type RawEvent =
  | { type: "commit"; words: Word[] }
  | { type: "replace"; words: Word[] }
  | { type: "partial"; open: Word[]; tail: Word[] }
  | { type: "eou"; at: number; p: number };

const CACHE_NAME = "stitch-tinyasr-v1";
const BEAM = 1; // greedy full-context pass is ~65x realtime in single-threaded WASM SIMD128
const LID_CHECKS: readonly [number, number][] = [
  [1.2, 0.85],
  [2.5, 0.72],
  [5.0, 0.6],
];
const MAX_LID_SAMPLES = 16000 * 16;

let x: WasmExports | null = null;
let vadBytes: Uint8Array | null = null;
let lidPtr = 0;
const loadedModels = new Map<string, number>();

let sessionPtr = 0;
let currentPack = "";
let currentLang = "";
let autoMode = false;
let contextTitle = "";
let contextDesc = "";

let committed: Word[] = [];
let openWords: Word[] = [];
let tailWords: Word[] = [];

let audioHistory: Float32Array[] = [];
let audioHistorySamples = 0;
let speechSamples = 0;
let lidStep = 0;
let switching = false;
let pendingAudio: Float32Array[] = [];

const te = new TextEncoder();
const td = new TextDecoder();

function mem(): Uint8Array {
  return new Uint8Array(x!.memory.buffer);
}

function readCString(p: number): string {
  if (!p) return "";
  const m = mem();
  let end = p;
  while (m[end]) end++;
  return td.decode(m.subarray(p, end));
}

function putBytes(b: Uint8Array): [number, number] {
  const p = x!.tinyasr_alloc(b.length);
  mem().set(b, p);
  return [p, b.length];
}

function putCString(s: string): [number, number] {
  return putBytes(te.encode(s + "\0"));
}

function freeBuf([p, n]: [number, number]) {
  x!.tinyasr_dealloc(p, n);
}

function withPcm<T>(a: Float32Array, fn: (ptr: number) => T): T {
  const bytes = a.length * 4;
  const p = x!.tinyasr_alloc(bytes);
  new Float32Array(x!.memory.buffer, p, a.length).set(a);
  try {
    return fn(p);
  } finally {
    x!.tinyasr_dealloc(p, bytes);
  }
}

async function gunzip(buf: ArrayBuffer): Promise<Uint8Array> {
  const b = new Uint8Array(buf);
  if (b.length >= 2 && b[0] === 0x1f && b[1] === 0x8b) {
    const stream = new Blob([buf]).stream().pipeThrough(new DecompressionStream("gzip"));
    return new Uint8Array(await new Response(stream).arrayBuffer());
  }
  return b;
}

async function fetchWithProgress(url: string, stage: string, baseFrac: number, weight: number): Promise<ArrayBuffer> {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`);
  const total = Number(res.headers.get("content-length") || 0);
  if (!res.body || !total) {
    const buf = await res.arrayBuffer();
    self.postMessage({ type: "progress", fraction: baseFrac + weight, stage });
    return buf;
  }
  const reader = res.body.getReader();
  const chunks: Uint8Array[] = [];
  let got = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    chunks.push(value);
    got += value.byteLength;
    self.postMessage({
      type: "progress",
      fraction: Math.min(0.99, baseFrac + weight * (got / total)),
      stage,
    });
  }
  const out = new Uint8Array(got);
  let off = 0;
  for (const c of chunks) {
    out.set(c, off);
    off += c.byteLength;
  }
  return out.buffer;
}

async function fetchModel(file: string, stage: string, baseFrac: number, weight: number): Promise<Uint8Array> {
  const gzName = file.endsWith(".gz") ? file : `${file}.gz`;
  const cacheKey = `${HF_MODEL_BASE}/${gzName}`;
  let cache: Cache | null = null;
  try {
    if (typeof caches !== "undefined") cache = await caches.open(CACHE_NAME);
  } catch {
    cache = null;
  }
  if (cache) {
    const hit = await cache.match(cacheKey);
    if (hit) {
      self.postMessage({ type: "progress", fraction: baseFrac + weight, stage });
      return gunzip(await hit.arrayBuffer());
    }
  }

  let buf: ArrayBuffer;
  try {
    // Prefer the local Stitch node's cache endpoint (`'self'`, zero CORS, shared with ~/.stitch/asr/).
    buf = await fetchWithProgress(`${LOCAL_MODEL_BASE}/${gzName}`, stage, baseFrac, weight);
  } catch {
    // Standalone web gateway or direct browser fallback: fetch straight from Hugging Face.
    buf = await fetchWithProgress(cacheKey, stage, baseFrac, weight);
  }

  if (cache) {
    try {
      await cache.put(cacheKey, new Response(buf.slice(0), { headers: { "Content-Type": "application/gzip" } }));
    } catch {
      // Ignore quota errors on private browsing windows.
    }
  }
  return gunzip(buf);
}

async function ensureWasm(): Promise<void> {
  if (x) return;
  const res = await fetch("./tinyasr.wasm");
  if (!res.ok) throw new Error(`tinyasr.wasm: HTTP ${res.status}`);
  const bytes = await res.arrayBuffer();
  const inst = await WebAssembly.instantiate(bytes, {
    env: { now: () => performance.now() / 1000 },
  });
  x = inst.instance.exports as unknown as WasmExports;
}

async function ensureVad(baseFrac: number, weight: number): Promise<void> {
  if (vadBytes) return;
  vadBytes = await fetchModel(VAD_FILE, "voice detector", baseFrac, weight);
}

async function ensureLid(baseFrac: number, weight: number): Promise<void> {
  if (lidPtr) return;
  const bytes = await fetchModel(LID_FILE, "language detector", baseFrac, weight);
  const b = putBytes(bytes);
  const p = x!.tinylid_load(b[0], b[1]);
  freeBuf(b);
  if (!p) throw new Error("failed to load tinylid model");
  if (vadBytes) {
    const v = putBytes(vadBytes);
    x!.tinylid_set_vad(p, v[0], v[1]);
    freeBuf(v);
  }
  lidPtr = p;
}

async function ensurePack(file: string, name: string, baseFrac: number, weight: number): Promise<number> {
  const existing = loadedModels.get(file);
  if (existing) return existing;
  const asrBytes = await fetchModel(file, name, baseFrac, weight);
  const a = putBytes(asrBytes);
  const v = putBytes(vadBytes!);
  const err = x!.tinyasr_alloc(256);
  mem()[err] = 0;
  const m = x!.tinyasr_load(a[0], a[1], v[0], v[1], err, 256);
  freeBuf(a);
  freeBuf(v);
  const e = readCString(err);
  x!.tinyasr_dealloc(err, 256);
  if (!m) throw new Error(e || `failed to load ${file}`);
  loadedModels.set(file, m);
  return m;
}

function createSession(modelPtr: number, lang: string): number {
  const l = putCString(lang);
  const err = x!.tinyasr_alloc(512);
  mem()[err] = 0;
  const s = x!.tinyasr_session_new(modelPtr, l[0], x!.tinyasr_clock(), BEAM, 0, err, 512);
  freeBuf(l);
  const e = readCString(err);
  x!.tinyasr_dealloc(err, 512);
  if (!s) throw new Error(e || `failed to start session for ${lang}`);
  if (contextTitle || contextDesc) {
    const t = contextTitle ? putCString(contextTitle) : null;
    const d = contextDesc ? putCString(contextDesc) : null;
    x!.tinyasr_session_set_context(s, t ? t[0] : 0, d ? d[0] : 0, 0, 0);
    if (t) freeBuf(t);
    if (d) freeBuf(d);
  }
  return s;
}

function formatWords(lists: Word[][]): string {
  let out = "";
  for (const ws of lists) {
    for (const w of ws) {
      if (!w.text) continue;
      if (out && !w.join && !out.endsWith("\n") && !w.text.startsWith("\n")) out += " ";
      out += w.text;
    }
  }
  return out.trim();
}

function applyRaw(raw: RawEvent[], reset: boolean) {
  let textChanged = false;
  let sawCommit = false;
  for (const ev of raw) {
    if (ev.type === "commit") {
      committed.push(...ev.words);
      openWords = [];
      tailWords = [];
      textChanged = true;
      sawCommit = true;
    } else if (ev.type === "replace") {
      committed = ev.words;
      openWords = [];
      tailWords = [];
      textChanged = true;
      sawCommit = true;
    } else if (ev.type === "partial") {
      openWords = ev.open;
      tailWords = ev.tail;
      textChanged = true;
    } else if (ev.type === "eou") {
      self.postMessage({ type: "eou", at: ev.at, prob: ev.p });
    }
  }
  if (textChanged || reset) {
    const isFinal = openWords.length === 0 && tailWords.length === 0 && sawCommit;
    const combined = formatWords([committed, openWords, tailWords]);
    const lastOpen = openWords[openWords.length - 1];
    const unfinished = !isFinal && tailWords.length === 0 && Boolean(lastOpen?.text.endsWith("..."));
    const text = unfinished ? combined.replace(/\.{3}$/, "").trim() : combined;
    self.postMessage({
      type: "text",
      text,
      isFinal,
      unfinished,
      reset,
    });
  }
}

function pushChunkToSession(pcm: Float32Array) {
  if (!sessionPtr) return;
  const jsonPtr = withPcm(pcm, (p) => x!.tinyasr_session_push(sessionPtr, p, pcm.length));
  if (!jsonPtr) return;
  const raw = JSON.parse(readCString(jsonPtr)) as RawEvent[];
  applyRaw(raw, false);
}

function concatHistory(): Float32Array {
  const out = new Float32Array(audioHistorySamples);
  let off = 0;
  for (const c of audioHistory) {
    out.set(c, off);
    off += c.length;
  }
  return out;
}

function detectLanguage(pcm: Float32Array): { code: string; prob: number } | null {
  if (!lidPtr) return null;
  const cands = putCString(allDetectableCodes().join(","));
  const langOut = x!.tinyasr_alloc(32);
  const pOut = x!.tinyasr_alloc(4);
  mem()[langOut] = 0;
  const rc = withPcm(pcm, (p) => x!.tinylid_detect(lidPtr, p, pcm.length, cands[0], langOut, 32, pOut));
  const code = rc === 1 ? readCString(langOut) : "";
  const prob = rc === 1 ? new Float32Array(x!.memory.buffer, pOut, 1)[0]! : 0;
  freeBuf(cands);
  x!.tinyasr_dealloc(langOut, 32);
  x!.tinyasr_dealloc(pOut, 4);
  return rc === 1 && code ? { code, prob } : null;
}

async function maybeSwitchLanguage() {
  if (!autoMode || !lidPtr || switching || lidStep >= LID_CHECKS.length) return;
  const [neededSec, minProb] = LID_CHECKS[lidStep]!;
  if (speechSamples / 16000 < neededSec) return;
  lidStep++;
  const joined = concatHistory();
  const hit = detectLanguage(joined);
  if (!hit || hit.prob < minProb) return;
  const resolved = resolveLanguage(hit.code);
  if (!resolved) return;
  if (resolved.code === currentLang && resolved.pack.file === currentPack) return;

  switching = true;
  try {
    const modelPtr = await ensurePack(resolved.pack.file, resolved.pack.name, 0, 1);
    if (!sessionPtr) return; // stopped while downloading
    x!.tinyasr_session_free(sessionPtr);
    currentPack = resolved.pack.file;
    currentLang = resolved.code;
    committed = [];
    openWords = [];
    tailWords = [];
    sessionPtr = createSession(modelPtr, currentLang);
    self.postMessage({ type: "language", code: currentLang, prob: hit.prob });
    // Replay buffered audio + any chunks that arrived during download.
    const replayAll = [...audioHistory, ...pendingAudio];
    pendingAudio = [];
    const merged = new Float32Array(replayAll.reduce((a, b) => a + b.length, 0));
    let off = 0;
    for (const c of replayAll) {
      merged.set(c, off);
      off += c.length;
    }
    const jsonPtr = withPcm(merged, (p) => x!.tinyasr_session_push(sessionPtr, p, merged.length));
    const raw = jsonPtr ? (JSON.parse(readCString(jsonPtr)) as RawEvent[]) : [];
    applyRaw(raw, true);
  } finally {
    switching = false;
  }
}

function stopSession(): string {
  if (!sessionPtr) return formatWords([committed, openWords, tailWords]);
  const jsonPtr = x!.tinyasr_session_finish(sessionPtr);
  if (jsonPtr) {
    const raw = JSON.parse(readCString(jsonPtr)) as RawEvent[];
    applyRaw(raw, false);
  }
  x!.tinyasr_session_free(sessionPtr);
  sessionPtr = 0;
  pendingAudio = [];
  return formatWords([committed, openWords, tailWords]);
}

type WorkerMsg =
  | { type: "start"; lang: string; fallbackLang?: string; contextTitle?: string; contextDescription?: string }
  | { type: "audio"; pcm: Float32Array }
  | { type: "stop" }
  | { type: "reset" };

self.onmessage = async (ev: MessageEvent<WorkerMsg>) => {
  const m = ev.data;
  try {
    if (m.type === "start") {
      if (sessionPtr) {
        x!.tinyasr_session_free(sessionPtr);
        sessionPtr = 0;
      }
      committed = [];
      openWords = [];
      tailWords = [];
      audioHistory = [];
      audioHistorySamples = 0;
      speechSamples = 0;
      lidStep = 0;
      pendingAudio = [];
      switching = false;
      contextTitle = m.contextTitle ?? "";
      contextDesc = m.contextDescription ?? "";

      self.postMessage({ type: "progress", fraction: 0.02, stage: "loading runtime" });
      await ensureWasm();
      autoMode = m.lang === "auto";
      const target = resolveLanguage(autoMode ? (m.fallbackLang || "en") : m.lang) ?? {
        pack: PACKS[0]!,
        code: "en",
      };

      const steps = autoMode ? 3 : 2;
      let idx = 0;
      await ensureVad(idx++ / steps, 1 / steps);
      if (autoMode) await ensureLid(idx++ / steps, 1 / steps);
      const modelPtr = await ensurePack(target.pack.file, target.pack.name, idx / steps, 1 / steps);

      currentPack = target.pack.file;
      currentLang = target.code;
      sessionPtr = createSession(modelPtr, currentLang);
      self.postMessage({ type: "ready", lang: currentLang });
    } else if (m.type === "audio") {
      if (!sessionPtr) return;
      if (switching) {
        pendingAudio.push(m.pcm);
        return;
      }
      if (autoMode && audioHistorySamples < MAX_LID_SAMPLES) {
        const take = Math.min(m.pcm.length, MAX_LID_SAMPLES - audioHistorySamples);
        const slice = take === m.pcm.length ? m.pcm : m.pcm.subarray(0, take);
        audioHistory.push(slice.slice());
        audioHistorySamples += slice.length;
        // Count rough energy frames to trigger tinylid only after speech starts.
        let sum = 0;
        for (let i = 0; i < m.pcm.length; i++) sum += m.pcm[i]! * m.pcm[i]!;
        if (Math.sqrt(sum / Math.max(1, m.pcm.length)) > 0.015) speechSamples += m.pcm.length;
      }
      pushChunkToSession(m.pcm);
      if (autoMode) void maybeSwitchLanguage();
    } else if (m.type === "reset") {
      // Fresh utterance in the same language (used between voice call turns).
      if (sessionPtr && currentPack) {
        x!.tinyasr_session_free(sessionPtr);
        const modelPtr = loadedModels.get(currentPack);
        committed = [];
        openWords = [];
        tailWords = [];
        audioHistory = [];
        audioHistorySamples = 0;
        speechSamples = 0;
        lidStep = 0;
        pendingAudio = [];
        sessionPtr = modelPtr ? createSession(modelPtr, currentLang) : 0;
      }
    } else if (m.type === "stop") {
      const text = stopSession();
      self.postMessage({ type: "stopped", text });
    }
  } catch (err) {
    self.postMessage({ type: "error", message: err instanceof Error ? err.message : String(err) });
  }
};
