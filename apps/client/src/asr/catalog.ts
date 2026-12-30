// TinyASR language pack catalog for the web client (mirrors crates/stitch-asr/src/catalog.rs).
// All models are Apache-2.0 licensed (~30-38 MiB gzipped); Silero VAD is MIT (~1.9 MiB).

export interface AsrPack {
  readonly file: string;
  readonly name: string;
  readonly langs: readonly string[];
  readonly mb: number;
}

export const VAD_FILE = "silero_vad.onnx";
export const LID_FILE = "tinylid.bin";
export const HF_MODEL_BASE = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models";
export const LOCAL_MODEL_BASE = "/_stitch/asr/models";

export const PACKS: readonly AsrPack[] = [
  { file: "en-ru-uk.tzf", name: "English, Russian, Ukrainian", langs: ["en", "ru", "uk"], mb: 33.4 },
  { file: "en-es-it-pt.tzf", name: "Spanish, Italian, Portuguese", langs: ["es", "it", "pt"], mb: 32.2 },
  { file: "ja.tzf", name: "Japanese", langs: ["ja", "ja-Hira", "ja-Kana"], mb: 37.0 },
  { file: "fr-de.tzf", name: "French, German", langs: ["fr", "de"], mb: 32.3 },
  { file: "zh.tzf", name: "Chinese (Simplified, Traditional)", langs: ["zh-Hans", "zh-Hant"], mb: 37.2 },
  { file: "yue.tzf", name: "Cantonese", langs: ["yue"], mb: 37.9 },
  { file: "ko.tzf", name: "Korean", langs: ["ko"], mb: 36.0 },
  { file: "ar.tzf", name: "Arabic", langs: ["ar", "ar-EG", "ar-Levantine", "ar-Gulf", "ar-IQ", "ar-MA", "ar-DZ", "ar-TN", "ar-LY", "ar-SD", "ar-YE", "ar-MR"], mb: 31.3 },
  { file: "hi-mr-ur.tzf", name: "Hindi, Marathi, Urdu", langs: ["hi", "hi-Deva", "mr", "mr-Deva", "ur"], mb: 31.8 },
  { file: "id-ms.tzf", name: "Indonesian, Malay", langs: ["id", "ms"], mb: 31.3 },
  { file: "tr-az.tzf", name: "Turkish, Azerbaijani", langs: ["tr", "az"], mb: 31.3 },
  { file: "pl-cs-sk.tzf", name: "Polish, Czech, Slovak", langs: ["pl", "cs", "sk"], mb: 31.8 },
  { file: "nl-sv-no-da-is-af.tzf", name: "Dutch, Swedish, Norwegian, Danish, Icelandic, Afrikaans", langs: ["nl", "sv", "no-Bokmål", "no-Nynorsk", "da", "is", "af"], mb: 36.5 },
  { file: "bg-sr-hr-bs-sl-mk.tzf", name: "Bulgarian, Serbian, Croatian, Bosnian, Slovenian, Macedonian", langs: ["bg", "sr", "sr_latn", "hr", "bs", "sl", "mk"], mb: 35.8 },
  { file: "vi.tzf", name: "Vietnamese", langs: ["vi"], mb: 35.1 },
  { file: "th-lo.tzf", name: "Thai, Lao", langs: ["th", "lo"], mb: 35.1 },
  { file: "fa.tzf", name: "Persian", langs: ["fa"], mb: 35.8 },
  { file: "he.tzf", name: "Hebrew", langs: ["he"], mb: 36.1 },
  { file: "hu-fi-et.tzf", name: "Hungarian, Finnish, Estonian", langs: ["hu", "fi", "et"], mb: 36.2 },
  { file: "ro-sq.tzf", name: "Romanian, Albanian", langs: ["ro", "sq"], mb: 35.1 },
  { file: "el.tzf", name: "Greek", langs: ["el"], mb: 34.2 },
  { file: "uz.tzf", name: "Uzbek", langs: ["uz-Latn", "uz-Latin-Russian", "uz-Cyrl"], mb: 34.2 },
  { file: "kk-ky.tzf", name: "Kazakh, Kyrgyz", langs: ["kk", "ky"], mb: 36.0 },
  { file: "bn.tzf", name: "Bengali", langs: ["bn"], mb: 34.2 },
  { file: "gu-bn-pa-si-or-as.tzf", name: "Gujarati, Bengali, Punjabi, Sinhala, Odia, Assamese", langs: ["gu", "bn", "pa", "si", "or", "as"], mb: 36.5 },
  { file: "ta-te-kn-ml.tzf", name: "Tamil, Telugu, Kannada, Malayalam", langs: ["ta", "te", "kn", "ml"], mb: 37.0 },
  { file: "my.tzf", name: "Burmese", langs: ["my"], mb: 34.2 },
  { file: "en-km.tzf", name: "Khmer", langs: ["km"], mb: 30.1 },
  { file: "ka-hy.tzf", name: "Georgian, Armenian", langs: ["ka", "hy"], mb: 35.1 },
  { file: "lt-lv.tzf", name: "Lithuanian, Latvian", langs: ["lt", "lv"], mb: 35.1 },
  { file: "ku.tzf", name: "Kurdish (Kurmanji, Sorani)", langs: ["ku-Kurmanji", "ku-Sorani"], mb: 35.1 },
  { file: "tt-ba.tzf", name: "Tatar, Bashkir", langs: ["tt", "ba"], mb: 36.0 },
  { file: "mn.tzf", name: "Mongolian", langs: ["mn"], mb: 35.0 },
  { file: "tg.tzf", name: "Tajik", langs: ["tg"], mb: 35.0 },
  { file: "tk.tzf", name: "Turkmen", langs: ["tk"], mb: 35.0 },
  { file: "am.tzf", name: "Amharic", langs: ["am"], mb: 35.0 },
  { file: "be.tzf", name: "Belarusian", langs: ["be"], mb: 35.1 },
];

const NATIVE_NAMES: Record<string, string> = {
  en: "English", it: "Italiano", ja: "日本語", es: "Español", fr: "Français", de: "Deutsch",
  pt: "Português", ru: "Русский", uk: "Українська", zh: "中文", "zh-Hans": "中文 (简体)",
  "zh-Hant": "中文 (繁體)", yue: "廣東話", ko: "한국어", ar: "العربية", hi: "हिन्दी",
  mr: "मराठी", ur: "اردو", id: "Bahasa Indonesia", ms: "Bahasa Melayu", tr: "Türkçe",
  az: "Azərbaycan dili", pl: "Polski", cs: "Čeština", sk: "Slovenčina", nl: "Nederlands",
  sv: "Svenska", "no-Bokmål": "Norsk (Bokmål)", "no-Nynorsk": "Norsk (Nynorsk)", da: "Dansk",
  is: "Íslenska", af: "Afrikaans", bg: "Български", sr: "Српски", sr_latn: "Srpski (Latinica)",
  hr: "Hrvatski", bs: "Bosanski", sl: "Slovenščina", mk: "Македонски", vi: "Tiếng Việt",
  th: "ไทย", lo: "ລາວ", fa: "فارسی", he: "עברית", hu: "Magyar", fi: "Suomi", et: "Eesti",
  ro: "Română", sq: "Shqip", el: "Ελληνικά", uz: "Oʻzbekcha", kk: "Қазақша", ky: "Кыргызча",
  bn: "বাংলা", gu: "ગુજરાતી", pa: "ਪੰਜਾਬੀ", si: "සිංහල", or: "ଓଡ଼ିଆ", as: "অসমীয়া",
  ta: "தமிழ்", te: "తెలుగు", kn: "ಕನ್ನಡ", ml: "മലയാളം", my: "မြန်မာ", km: "ខ្មែរ",
  ka: "ქართული", hy: "Հայերեն", lt: "Lietuvių", lv: "Latviešu", "ku-Kurmanji": "Kurmancî",
  "ku-Sorani": "کوردیی ناوەندی", tt: "Татарча", ba: "Башҡортса", mn: "Монгол", tg: "Тоҷикӣ",
  tk: "Türkmençe", am: "አማርኛ", be: "Беларуская",
};

const ALIASES: Record<string, string> = {
  "zh-tw": "zh-Hant", "zh-hk": "zh-Hant", "zh-mo": "zh-Hant", "zh-hant": "zh-Hant",
  zh: "zh-Hans", "zh-cn": "zh-Hans", "zh-sg": "zh-Hans", "zh-hans": "zh-Hans", cmn: "zh-Hans",
  nb: "no-Bokmål", "nb-no": "no-Bokmål", no: "no-Bokmål", "no-no": "no-Bokmål",
  nn: "no-Nynorsk", "nn-no": "no-Nynorsk",
  kmr: "ku-Kurmanji", ckb: "ku-Sorani",
  "sr-latn": "sr_latn", iw: "he", in: "id",
};

function eqCode(a: string, b: string): boolean {
  return a.replace(/_/g, "-").toLowerCase() === b.replace(/_/g, "-").toLowerCase();
}

export interface ResolvedAsr {
  pack: AsrPack;
  code: string;
}

export function resolveLanguage(input: string): ResolvedAsr | null {
  const trimmed = input.trim();
  if (!trimmed) return null;
  const norm = trimmed.replace(/_/g, "-");
  const mapped = ALIASES[norm.toLowerCase()] ?? norm;

  for (const pack of PACKS) {
    for (const code of pack.langs) {
      if (eqCode(code, mapped)) return { pack, code };
    }
  }
  const base = mapped.split("-")[0]!.toLowerCase();
  const baseMapped = ALIASES[base] ?? base;
  for (const pack of PACKS) {
    for (const code of pack.langs) {
      if (eqCode(code, baseMapped)) return { pack, code };
    }
  }
  for (const pack of PACKS) {
    for (const code of pack.langs) {
      const cbase = code.split(/[-_]/)[0]!.toLowerCase();
      if (cbase === base) return { pack, code };
    }
  }
  return null;
}

export function languageLabel(code: string): string {
  if (code === "auto") return "Auto";
  if (NATIVE_NAMES[code]) return NATIVE_NAMES[code]!;
  const base = code.split(/[-_]/)[0]!;
  if (NATIVE_NAMES[base]) return `${NATIVE_NAMES[base]} (${code.slice(base.length + 1)})`;
  try {
    return new Intl.DisplayNames([navigator.language || "en"], { type: "language" }).of(base) ?? code;
  } catch {
    return code;
  }
}

export interface LangChoice {
  code: string;
  label: string;
  pack: string | null;
  mb: number;
}

/** Primary language choices for selectors: Auto, browser languages, then all 75 TinyASR languages. */
export function languageChoices(): LangChoice[] {
  const seen = new Set<string>();
  const out: LangChoice[] = [{ code: "auto", label: "Auto-detect", pack: null, mb: 0 }];
  const add = (raw: string) => {
    const r = resolveLanguage(raw);
    if (!r || seen.has(r.code)) return;
    seen.add(r.code);
    out.push({ code: r.code, label: languageLabel(r.code), pack: r.pack.file, mb: r.pack.mb });
  };
  const nav = typeof navigator !== "undefined" ? [navigator.language, ...(navigator.languages ?? [])] : [];
  for (const l of nav) if (l) add(l);
  for (const common of ["en", "it", "ja", "es", "fr", "de", "pt", "zh-Hans", "ko", "ru"]) add(common);
  for (const pack of PACKS) {
    // Include the primary code of every language in the pack (skip regional sub-dialects for compactness,
    // except explicit script variants).
    for (const code of pack.langs) {
      if (code.startsWith("ar-") || code.endsWith("-Deva") || code.startsWith("ja-")) continue;
      add(code);
    }
  }
  return out;
}

export function allDetectableCodes(): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const pack of PACKS) {
    for (const code of pack.langs) {
      if (code.startsWith("ar-") || code.endsWith("-Deva") || code.startsWith("ja-")) continue;
      if (!seen.has(code)) {
        seen.add(code);
        out.push(code);
      }
    }
  }
  return out;
}
