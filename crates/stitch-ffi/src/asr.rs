//! On-device TinyASR speech recognition & spoken language ID bindings for Apple clients.

use std::sync::Arc;

use stitch_asr::{AsrEvent, AsrSession, PackStatus, SessionConfig, TranscriptResult};

use super::{Result, Stitch, StitchError};

/// A downloadable TinyASR language pack and its local cache status.
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct AsrPackInfo {
  /// Uncompressed filename in `<data_dir>/asr/` (e.g. `"en-ru-uk.tzf"`).
  pub file: String,
  /// Human-readable pack title (e.g. `"English, Russian, Ukrainian"`).
  pub name: String,
  /// TinyASR language codes recognized by this pack.
  pub langs: Vec<String>,
  /// Approximate compressed download size in MiB.
  pub download_mb: f32,
  /// Whether the pack is installed locally.
  pub installed: bool,
  /// Size on disk in bytes when installed, else 0.
  pub installed_bytes: u64,
}

impl From<PackStatus> for AsrPackInfo {
  fn from(p: PackStatus) -> Self {
    Self {
      file: p.file,
      name: p.name,
      langs: p.langs,
      download_mb: p.download_mb,
      installed: p.installed,
      installed_bytes: p.installed_bytes,
    }
  }
}

/// Live events emitted while pushing 16 kHz mono f32 PCM to an [`AsrSessionFfi`].
#[derive(uniffi::Enum, Clone, Debug, PartialEq)]
pub enum AsrEventFfi {
  /// Whole utterance text recognized so far (committed + current partial).
  /// `unfinished` is true when TinyASR's end-of-turn head thinks the speaker paused mid-thought.
  /// `reset` is true when auto language detection switched language and replayed audio.
  Text {
    text: String,
    is_final: bool,
    unfinished: bool,
    reset: bool,
  },
  /// Voice activity transition from Silero VAD.
  Speech { speaking: bool },
  /// Neural end-of-turn probability emitted at a pause (`prob > 0.5`: speaker finished).
  EndOfTurn { at_secs: f32, prob: f32 },
  /// Spoken language detected or switched by `tinylid` in `"auto"` mode.
  Language { code: String, prob: f32 },
}

impl From<AsrEvent> for AsrEventFfi {
  fn from(e: AsrEvent) -> Self {
    match e {
      AsrEvent::Text {
        text,
        is_final,
        unfinished,
        reset,
      } => Self::Text {
        text,
        is_final,
        unfinished,
        reset,
      },
      AsrEvent::Speech { speaking } => Self::Speech { speaking },
      AsrEvent::EndOfTurn { at_secs, prob } => Self::EndOfTurn { at_secs, prob },
      AsrEvent::Language { code, prob } => Self::Language { code, prob },
    }
  }
}

/// Result of transcribing a recorded audio clip (e.g. a voice note or file).
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct AsrTranscriptFfi {
  pub text: String,
  pub language: String,
  pub language_prob: Option<f32>,
}

impl From<TranscriptResult> for AsrTranscriptFfi {
  fn from(r: TranscriptResult) -> Self {
    Self {
      text: r.text,
      language: r.language,
      language_prob: r.language_prob,
    }
  }
}

/// Progress callback for downloading TinyASR models (`fraction` in `0.0..=1.0`).
#[uniffi::export(with_foreign)]
pub trait AsrProgress: Send + Sync {
  fn on_progress(&self, fraction: f64, stage: String);
}

/// A live streaming TinyASR recognition session.
#[derive(uniffi::Object)]
pub struct AsrSessionFfi {
  inner: AsrSession,
}

#[uniffi::export]
impl AsrSessionFfi {
  /// Feeds 16 kHz mono `f32` samples in `[-1, 1]` and returns any emitted events.
  pub fn push(&self, pcm_16k: Vec<f32>) -> Vec<AsrEventFfi> {
    self
      .inner
      .push(pcm_16k)
      .into_iter()
      .map(AsrEventFfi::from)
      .collect()
  }

  /// Finishes the session, running the final full-context re-decode.
  pub fn finish(&self) -> Vec<AsrEventFfi> {
    self
      .inner
      .finish()
      .into_iter()
      .map(AsrEventFfi::from)
      .collect()
  }
}

#[uniffi::export]
impl Stitch {
  /// Lists all 38 TinyASR language packs (75 languages) and their local cache status.
  pub fn asr_packs(&self) -> Vec<AsrPackInfo> {
    self
      .asr
      .packs()
      .into_iter()
      .map(AsrPackInfo::from)
      .collect()
  }

  /// Whether the model files needed for `lang` (BCP 47 / ISO code, or `"auto"`) are installed.
  pub fn asr_is_installed(&self, lang: String) -> bool {
    self.asr.is_installed(&lang)
  }

  /// Downloads (if missing) and preloads into memory the TinyASR models for `lang`
  /// (or `"auto"` for `tinylid` spoken language detection).
  pub async fn asr_prepare(
    self: Arc<Self>,
    lang: String,
    progress: Option<Arc<dyn AsrProgress>>,
  ) -> Result<()> {
    let this = Arc::clone(&self);
    self
      .rt
      .spawn(async move {
        let cb = |f: f64, stage: &str| {
          if let Some(p) = &progress {
            p.on_progress(f, stage.to_owned());
          }
        };
        this
          .asr
          .prepare(&lang, Some(&cb))
          .await
          .map_err(StitchError::of)
      })
      .await
      .map_err(StitchError::of)?
  }

  /// Removes a downloaded language pack (e.g. `"en-ru-uk.tzf"`) from disk and RAM.
  pub fn asr_remove_pack(&self, file: String) -> Result<bool> {
    self.asr.remove_pack(&file).map_err(StitchError::of)
  }

  /// Evicts cached TinyASR models from RAM without deleting them from disk.
  pub fn asr_release_memory(&self) {
    self.asr.release_memory();
  }

  /// Starts a live streaming TinyASR session. Models for `lang` must already be prepared.
  pub fn asr_start_session(
    &self,
    lang: String,
    fallback_lang: Option<String>,
    context_title: Option<String>,
    context_description: Option<String>,
    low_cpu: bool,
  ) -> Result<Arc<AsrSessionFfi>> {
    let cfg = SessionConfig {
      lang,
      fallback_lang: fallback_lang.unwrap_or_else(|| "en".to_owned()),
      context_title,
      context_description,
      low_cpu,
      ..Default::default()
    };
    let inner = self.asr.start_session(cfg).map_err(StitchError::of)?;
    Ok(Arc::new(AsrSessionFfi { inner }))
  }

  /// Transcribes a finished 16 kHz mono `f32` audio buffer with full context (`beam = 4`).
  ///
  /// Pass `lang: None` (or `"auto"`) to detect the spoken language automatically via `tinylid`
  /// across all 75 TinyASR languages and download the detected pack on demand (falling back to
  /// installed packs if offline). Designed for recorded clips and companion voice notes.
  pub async fn asr_transcribe_pcm(
    self: Arc<Self>,
    pcm_16k: Vec<f32>,
    lang: Option<String>,
    context_title: Option<String>,
    context_description: Option<String>,
  ) -> Result<AsrTranscriptFfi> {
    let this = Arc::clone(&self);
    let (resolved, detected_prob, pcm_16k) = self
      .rt
      .spawn(async move {
        let (resolved, prob) = this
          .asr
          .prepare_for_pcm(&pcm_16k, lang.as_deref())
          .await
          .map_err(StitchError::of)?;
        Ok::<_, StitchError>((resolved, prob, pcm_16k))
      })
      .await
      .map_err(StitchError::of)??;

    self
      .blocking(move |s| {
        s.asr
          .transcribe_resolved(
            &pcm_16k,
            resolved,
            detected_prob,
            context_title.as_deref(),
            context_description.as_deref(),
          )
          .map(AsrTranscriptFfi::from)
          .map_err(StitchError::of)
      })
      .await?
  }
}
