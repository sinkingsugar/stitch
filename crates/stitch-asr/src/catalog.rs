//! Catalog of TinyASR quantized INT4 language packs and auxiliary models.
//!
//! All models are Apache-2.0 licensed and published at
//! `https://huggingface.co/TelegramMessenger/TinyASR` (Silero VAD is MIT).

use serde::Serialize;

/// Default base URL for TinyASR quantized models (`.gz` compressed).
pub const DEFAULT_MODEL_BASE_URL: &str =
  "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models";

/// Silero VAD ONNX model filename (uncompressed cache name).
pub const VAD_FILE: &str = "silero_vad.onnx";
/// Spoken language identification model filename (78 languages, ~4.4 MiB gz).
pub const LID_FILE: &str = "tinylid.bin";
/// Optional paragraph segmentation model filename (~0.7 MiB gz).
pub const PARA_FILE: &str = "tinypar.tpar";

/// A downloadable TinyASR language pack (`.tzf`, ~30–38 MiB gzipped).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelPack {
  /// Uncompressed filename in the local cache (download fetches `<file>.gz`).
  pub file: &'static str,
  /// Human-readable pack title.
  pub name: &'static str,
  /// TinyASR language codes recognized by this pack, in model order.
  pub langs: &'static [&'static str],
  /// Approximate compressed download size in MiB.
  pub download_mb: f32,
}

/// All 38 TinyASR language packs covering 75 languages and script variants.
pub const PACKS: &[ModelPack] = &[
  ModelPack {
    file: "en-ru-uk.tzf",
    name: "English, Russian, Ukrainian",
    langs: &["en", "ru", "uk"],
    download_mb: 33.4,
  },
  ModelPack {
    file: "en-es-it-pt.tzf",
    name: "Spanish, Italian, Portuguese",
    langs: &["es", "it", "pt"],
    download_mb: 32.2,
  },
  ModelPack {
    file: "ja.tzf",
    name: "Japanese",
    langs: &["ja", "ja-Hira", "ja-Kana"],
    download_mb: 37.0,
  },
  ModelPack {
    file: "fr-de.tzf",
    name: "French, German",
    langs: &["fr", "de"],
    download_mb: 32.3,
  },
  ModelPack {
    file: "zh.tzf",
    name: "Chinese (Simplified, Traditional)",
    langs: &["zh-Hans", "zh-Hant"],
    download_mb: 37.2,
  },
  ModelPack {
    file: "yue.tzf",
    name: "Cantonese",
    langs: &["yue"],
    download_mb: 37.9,
  },
  ModelPack {
    file: "ko.tzf",
    name: "Korean",
    langs: &["ko"],
    download_mb: 36.0,
  },
  ModelPack {
    file: "ar.tzf",
    name: "Arabic (standard + dialects)",
    langs: &[
      "ar",
      "ar-EG",
      "ar-Levantine",
      "ar-Gulf",
      "ar-IQ",
      "ar-MA",
      "ar-DZ",
      "ar-TN",
      "ar-LY",
      "ar-SD",
      "ar-YE",
      "ar-MR",
    ],
    download_mb: 31.3,
  },
  ModelPack {
    file: "hi-mr-ur.tzf",
    name: "Hindi, Marathi, Urdu",
    langs: &["hi", "hi-Deva", "mr", "mr-Deva", "ur"],
    download_mb: 31.8,
  },
  ModelPack {
    file: "id-ms.tzf",
    name: "Indonesian, Malay",
    langs: &["id", "ms"],
    download_mb: 31.3,
  },
  ModelPack {
    file: "tr-az.tzf",
    name: "Turkish, Azerbaijani",
    langs: &["tr", "az"],
    download_mb: 31.3,
  },
  ModelPack {
    file: "pl-cs-sk.tzf",
    name: "Polish, Czech, Slovak",
    langs: &["pl", "cs", "sk"],
    download_mb: 31.8,
  },
  ModelPack {
    file: "nl-sv-no-da-is-af.tzf",
    name: "Dutch, Swedish, Norwegian, Danish, Icelandic, Afrikaans",
    langs: &["nl", "sv", "no-Bokmål", "no-Nynorsk", "da", "is", "af"],
    download_mb: 36.5,
  },
  ModelPack {
    file: "bg-sr-hr-bs-sl-mk.tzf",
    name: "Bulgarian, Serbian, Croatian, Bosnian, Slovenian, Macedonian",
    langs: &["bg", "sr", "sr_latn", "hr", "bs", "sl", "mk"],
    download_mb: 35.8,
  },
  ModelPack {
    file: "vi.tzf",
    name: "Vietnamese",
    langs: &["vi"],
    download_mb: 35.1,
  },
  ModelPack {
    file: "th-lo.tzf",
    name: "Thai, Lao",
    langs: &["th", "lo"],
    download_mb: 35.1,
  },
  ModelPack {
    file: "fa.tzf",
    name: "Persian",
    langs: &["fa"],
    download_mb: 35.8,
  },
  ModelPack {
    file: "he.tzf",
    name: "Hebrew",
    langs: &["he"],
    download_mb: 36.1,
  },
  ModelPack {
    file: "hu-fi-et.tzf",
    name: "Hungarian, Finnish, Estonian",
    langs: &["hu", "fi", "et"],
    download_mb: 36.2,
  },
  ModelPack {
    file: "ro-sq.tzf",
    name: "Romanian, Albanian",
    langs: &["ro", "sq"],
    download_mb: 35.1,
  },
  ModelPack {
    file: "el.tzf",
    name: "Greek",
    langs: &["el"],
    download_mb: 34.2,
  },
  ModelPack {
    file: "uz.tzf",
    name: "Uzbek",
    langs: &["uz-Latn", "uz-Latin-Russian", "uz-Cyrl"],
    download_mb: 34.2,
  },
  ModelPack {
    file: "kk-ky.tzf",
    name: "Kazakh, Kyrgyz",
    langs: &["kk", "ky"],
    download_mb: 36.0,
  },
  ModelPack {
    file: "bn.tzf",
    name: "Bengali",
    langs: &["bn"],
    download_mb: 34.2,
  },
  ModelPack {
    file: "gu-bn-pa-si-or-as.tzf",
    name: "Gujarati, Bengali, Punjabi, Sinhala, Odia, Assamese",
    langs: &["gu", "bn", "pa", "si", "or", "as"],
    download_mb: 36.5,
  },
  ModelPack {
    file: "ta-te-kn-ml.tzf",
    name: "Tamil, Telugu, Kannada, Malayalam",
    langs: &["ta", "te", "kn", "ml"],
    download_mb: 37.0,
  },
  ModelPack {
    file: "my.tzf",
    name: "Burmese",
    langs: &["my"],
    download_mb: 34.2,
  },
  ModelPack {
    file: "en-km.tzf",
    name: "Khmer",
    langs: &["km"],
    download_mb: 30.1,
  },
  ModelPack {
    file: "ka-hy.tzf",
    name: "Georgian, Armenian",
    langs: &["ka", "hy"],
    download_mb: 35.1,
  },
  ModelPack {
    file: "lt-lv.tzf",
    name: "Lithuanian, Latvian",
    langs: &["lt", "lv"],
    download_mb: 35.1,
  },
  ModelPack {
    file: "ku.tzf",
    name: "Kurdish (Kurmanji, Sorani)",
    langs: &["ku-Kurmanji", "ku-Sorani"],
    download_mb: 35.1,
  },
  ModelPack {
    file: "tt-ba.tzf",
    name: "Tatar, Bashkir",
    langs: &["tt", "ba"],
    download_mb: 36.0,
  },
  ModelPack {
    file: "mn.tzf",
    name: "Mongolian",
    langs: &["mn"],
    download_mb: 35.0,
  },
  ModelPack {
    file: "tg.tzf",
    name: "Tajik",
    langs: &["tg"],
    download_mb: 35.0,
  },
  ModelPack {
    file: "tk.tzf",
    name: "Turkmen",
    langs: &["tk"],
    download_mb: 35.0,
  },
  ModelPack {
    file: "am.tzf",
    name: "Amharic",
    langs: &["am"],
    download_mb: 35.0,
  },
  ModelPack {
    file: "be.tzf",
    name: "Belarusian",
    langs: &["be"],
    download_mb: 35.1,
  },
];

/// A resolved language request: which pack to load and which exact code to pass to TinyASR.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedLang {
  pub pack: &'static ModelPack,
  pub code: &'static str,
}

/// Whether `file` is a valid, allowlisted model filename (uncompressed or `.gz`),
/// safe to serve or fetch without path traversal.
pub fn is_allowed_model_file(file: &str) -> bool {
  let bare = file.strip_suffix(".gz").unwrap_or(file);
  if bare == VAD_FILE || bare == LID_FILE || bare == PARA_FILE {
    return true;
  }
  PACKS.iter().any(|p| p.file == bare)
}

/// Finds a pack by its uncompressed filename (e.g. `"en-ru-uk.tzf"`).
pub fn pack_by_file(file: &str) -> Option<&'static ModelPack> {
  let bare = file.strip_suffix(".gz").unwrap_or(file);
  PACKS.iter().find(|p| p.file == bare)
}

/// Resolves a BCP 47 locale or ISO 639 code (e.g. `"en-US"`, `"it-IT"`, `"ja"`,
/// `"zh-TW"`, `"nb-NO"`, `"uz-Cyrl"`) to the TinyASR pack and exact model language code.
pub fn resolve_language(input: &str) -> Option<ResolvedLang> {
  let trimmed = input.trim();
  if trimmed.is_empty() {
    return None;
  }
  let normalized = trimmed.replace('_', "-");
  let lower = normalized.to_ascii_lowercase();

  // Explicit aliases for regional / script variants.
  let mapped: &str = match lower.as_str() {
    "zh-tw" | "zh-hk" | "zh-mo" | "zh-hant" => "zh-Hant",
    "zh" | "zh-cn" | "zh-sg" | "zh-hans" | "cmn" => "zh-Hans",
    "nb" | "nb-no" | "no" | "no-no" => "no-Bokmål",
    "nn" | "nn-no" => "no-Nynorsk",
    "kmr" | "ku-kmr" | "ku-tr" => "ku-Kurmanji",
    "ckb" | "ku-iq" | "ku-ir" => "ku-Sorani",
    "sr-latn" | "sr-latn-rs" => "sr_latn",
    "iw" | "iw-il" => "he",
    "in" | "in-id" => "id",
    _ => &normalized,
  };

  // 1. Exact case-insensitive match (normalizing `_` and `-`).
  for pack in PACKS {
    for &code in pack.langs {
      if eq_code(code, mapped) {
        return Some(ResolvedLang { pack, code });
      }
    }
  }

  // 2. Match by base language tag (e.g. "en-US" -> "en", "it-IT" -> "it", "uz" -> "uz-Latn").
  let base = mapped.split('-').next().unwrap_or(mapped);
  let base_mapped = match base.to_ascii_lowercase().as_str() {
    "zh" => "zh-Hans",
    "nb" | "no" => "no-Bokmål",
    "nn" => "no-Nynorsk",
    "kmr" => "ku-Kurmanji",
    "ckb" => "ku-Sorani",
    "iw" => "he",
    "in" => "id",
    _ => base,
  };
  for pack in PACKS {
    for &code in pack.langs {
      if eq_code(code, base_mapped) {
        return Some(ResolvedLang { pack, code });
      }
    }
  }
  for pack in PACKS {
    for &code in pack.langs {
      let cbase = code.split(['-', '_']).next().unwrap_or(code);
      if cbase.eq_ignore_ascii_case(base) {
        return Some(ResolvedLang { pack, code });
      }
    }
  }

  None
}

fn eq_code(a: &str, b: &str) -> bool {
  if a.len() != b.len() {
    return a.to_lowercase() == b.to_lowercase();
  }
  a.bytes().zip(b.bytes()).all(|(x, y)| {
    x.eq_ignore_ascii_case(&y) || (matches!(x, b'-' | b'_') && matches!(y, b'-' | b'_'))
  })
}

/// Canonical primary language codes across all 38 packs for `tinylid` auto-detection.
///
/// Omits identical-sounding script/spelling variants and regional Arabic sub-dialects so
/// `tinylid` selects the canonical code cleanly (matching its own recommendation).
pub fn all_detectable_languages() -> Vec<&'static str> {
  let mut out = Vec::new();
  for pack in PACKS {
    for &code in pack.langs {
      if code.starts_with("ar-")
        || code.ends_with("-Deva")
        || code.starts_with("ja-")
        || matches!(
          code,
          "zh-Hant" | "no-Nynorsk" | "sr_latn" | "uz-Latin-Russian" | "uz-Cyrl"
        )
      {
        continue;
      }
      if !out.contains(&code) {
        out.push(code);
      }
    }
  }
  out
}

/// Returns the remote `.gz` download URL for an allowlisted model filename.
pub fn remote_gz_url(base_url: &str, file: &str) -> Option<String> {
  if !is_allowed_model_file(file) {
    return None;
  }
  let bare = file.strip_suffix(".gz").unwrap_or(file);
  let base = base_url.trim_end_matches('/');
  Some(format!("{base}/{bare}.gz"))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn resolves_common_bcp47_and_variants() {
    assert_eq!(resolve_language("en-US").unwrap().pack.file, "en-ru-uk.tzf");
    assert_eq!(resolve_language("en-US").unwrap().code, "en");
    assert_eq!(
      resolve_language("it-IT").unwrap().pack.file,
      "en-es-it-pt.tzf"
    );
    assert_eq!(resolve_language("it-IT").unwrap().code, "it");
    assert_eq!(resolve_language("ja-JP").unwrap().pack.file, "ja.tzf");
    assert_eq!(resolve_language("ja-JP").unwrap().code, "ja");
    assert_eq!(resolve_language("zh-TW").unwrap().code, "zh-Hant");
    assert_eq!(resolve_language("zh-CN").unwrap().code, "zh-Hans");
    assert_eq!(resolve_language("nb-NO").unwrap().code, "no-Bokmål");
    assert_eq!(resolve_language("nn").unwrap().code, "no-Nynorsk");
    assert_eq!(resolve_language("sr-Latn").unwrap().code, "sr_latn");
    assert_eq!(resolve_language("fr-FR").unwrap().pack.file, "fr-de.tzf");
    assert!(resolve_language("xx-ZZ").is_none());
  }

  #[test]
  fn allowlist_blocks_traversal() {
    assert!(is_allowed_model_file("en-ru-uk.tzf"));
    assert!(is_allowed_model_file("en-ru-uk.tzf.gz"));
    assert!(is_allowed_model_file("silero_vad.onnx.gz"));
    assert!(is_allowed_model_file("tinylid.bin"));
    assert!(!is_allowed_model_file("../etc/passwd"));
    assert!(!is_allowed_model_file("unknown.tzf"));
  }

  #[test]
  fn detectable_languages_cover_catalog_without_duplicate_spellings() {
    let langs = all_detectable_languages();
    for expected in [
      "en",
      "it",
      "ja",
      "fr",
      "de",
      "es",
      "pt",
      "ru",
      "zh-Hans",
      "ko",
      "ar",
      "hi",
      "ku-Kurmanji",
      "ku-Sorani",
    ] {
      assert!(langs.contains(&expected), "missing {expected}");
    }
    assert!(!langs.contains(&"ja-Hira"));
    assert!(!langs.contains(&"ar-EG"));
    assert!(!langs.contains(&"zh-Hant"));
    for code in &langs {
      assert!(
        resolve_language(code).is_some(),
        "detectable code {code} failed to resolve"
      );
    }
  }
}
