// Pure helpers for Web Voice Call mode: stripping Markdown for browser TTS,
// sentence boundary splitting, language guessing, and TinyASR turn-taking.

export interface SpokenPiece {
  kind: "sentence" | "code" | "table";
  text?: string;
}

/** Strips Markdown syntax into natural spoken text. */
export function stripMarkdown(s: string): string {
  return s
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/!\[([^\]]*)\]\([^)]+\)/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
    .replace(/https?:\/\/\S+/g, "")
    .replace(/^[ \t]*#{1,6}\s+/gm, "")
    .replace(/^[ \t]*[-*+]\s+/gm, "")
    .replace(/^[ \t]*\d+\.\s+/gm, "")
    .replace(/^[ \t]*>\s+/gm, "")
    .replace(/(\*\*|__|\*|_|~~)/g, "")
    .replace(/\s+/g, " ")
    .trim();
}

/** Incrementally splits a streaming Markdown reply into speakable sentences. */
export class SpokenSplitter {
  private buf = "";
  private inCode = false;
  private codeNoted = false;
  private tableNoted = false;

  feed(delta: string): SpokenPiece[] {
    this.buf += delta;
    return this.drain(false);
  }

  flush(): SpokenPiece[] {
    return this.drain(true);
  }

  private drain(final: boolean): SpokenPiece[] {
    const out: SpokenPiece[] = [];
    for (;;) {
      const fence = this.buf.indexOf("```");
      if (this.inCode) {
        if (fence < 0) {
          if (final) this.buf = "";
          break;
        }
        this.buf = this.buf.slice(fence + 3);
        this.inCode = false;
        this.codeNoted = false;
        continue;
      }
      if (fence >= 0) {
        const before = this.buf.slice(0, fence);
        this.emitText(before, true, out);
        this.buf = this.buf.slice(fence + 3);
        this.inCode = true;
        if (!this.codeNoted) {
          this.codeNoted = true;
          out.push({ kind: "code" });
        }
        continue;
      }
      // Split on paragraph breaks or sentence-ending punctuation followed by whitespace (or CJK end).
      const nl = this.buf.indexOf("\n\n");
      const m = /([.!?]\s+|[。！？])/.exec(this.buf);
      let cut = -1;
      if (nl >= 0 && (!m || nl < m.index)) {
        cut = nl + 2;
      } else if (m) {
        cut = m.index + m[0].length;
      }
      if (cut >= 0) {
        const chunk = this.buf.slice(0, cut);
        this.buf = this.buf.slice(cut);
        this.emitText(chunk, true, out);
        continue;
      }
      if (final && this.buf.trim()) {
        const rest = this.buf;
        this.buf = "";
        this.emitText(rest, true, out);
      }
      break;
    }
    return out;
  }

  private emitText(raw: string, _complete: boolean, out: SpokenPiece[]) {
    const lines = raw.split("\n");
    const kept: string[] = [];
    for (const line of lines) {
      const t = line.trim();
      if (t.startsWith("|") && t.endsWith("|")) {
        if (!this.tableNoted) {
          this.tableNoted = true;
          out.push({ kind: "table" });
        }
        continue;
      }
      this.tableNoted = false;
      kept.push(line);
    }
    const clean = stripMarkdown(kept.join(" "));
    if (clean) out.push({ kind: "sentence", text: clean });
  }
}

/** Guesses a BCP-47 language tag for browser speechSynthesis from a sentence's script or fallback. */
export function guessSpeechLang(text: string, fallback: string): string {
  if (/[\u3040-\u30ff]/.test(text)) return "ja-JP";
  if (/[\uac00-\ud7af]/.test(text)) return "ko-KR";
  if (/[\u4e00-\u9fff]/.test(text)) return fallback.startsWith("ja") ? "ja-JP" : "zh-CN";
  if (/[\u0400-\u04ff]/.test(text)) return fallback.startsWith("uk") ? "uk-UA" : "ru-RU";
  if (/[\u0600-\u06ff]/.test(text)) return fallback.startsWith("fa") ? "fa-IR" : "ar-SA";
  if (/[\u0590-\u05ff]/.test(text)) return "he-IL";
  if (/[\u0370-\u03ff]/.test(text)) return "el-GR";
  if (!fallback || fallback === "auto") return "en-US";
  return fallback;
}

export type CallPatience = "short" | "normal" | "long";

export const PATIENCE_SCALE: Record<CallPatience, number> = {
  short: 0.65,
  normal: 1.0,
  long: 1.5,
};

/** Computes how long (ms) to wait in quiet before sending the user's utterance,
 * combining TinyASR's neural end-of-turn probability (`eouProb`) with punctuation
 * and `unfinished` signals. */
export function turnWaitMs(opts: {
  text: string;
  unfinished: boolean;
  eouProb: number | null;
  patience: CallPatience;
}): number {
  const scale = PATIENCE_SCALE[opts.patience] ?? 1.0;
  const trimmed = opts.text.trim();
  const words = trimmed ? trimmed.split(/\s+/).length : 0;
  const endsSentence = /[.!?。？！]$/.test(trimmed);
  const endsOpen = /[,;:、—–-]$/.test(trimmed) || opts.unfinished;

  // TinyASR's end-of-turn neural head strongly predicts whether the speaker finished.
  if (opts.eouProb !== null) {
    if (opts.eouProb >= 0.75 && !endsOpen && words >= 2) {
      return Math.round(1150 * scale);
    }
    if (opts.eouProb >= 0.5 && endsSentence && !endsOpen) {
      return Math.round(1450 * scale);
    }
    if (opts.eouProb < 0.5) {
      return Math.round(3400 * scale);
    }
  }
  if (endsOpen || words < 3) return Math.round(3200 * scale);
  if (endsSentence) return Math.round(1800 * scale);
  return Math.round(2400 * scale);
}
