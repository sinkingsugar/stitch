//! On-device multilingual speech recognition and spoken language identification
//! powered by TinyASR (Apache-2.0, quantized INT4 Zipformer + Silero VAD + tinylid).
//!
//! All audio passed to sessions and transcription functions is mono `f32` in
//! `[-1.0, 1.0]` at [`SAMPLE_RATE`] (16 kHz).

pub mod catalog;
pub mod download;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use catalog::{
  DEFAULT_MODEL_BASE_URL, LID_FILE, ModelPack, PACKS, PARA_FILE, ResolvedLang, VAD_FILE,
  all_detectable_languages, is_allowed_model_file, pack_by_file, resolve_language,
};
pub use download::ProgressFn;

/// Expected sample rate (Hz) for all TinyASR audio input.
pub const SAMPLE_RATE: u32 = tinyasr::SAMPLE_RATE;

/// Errors from loading, downloading, or running TinyASR.
#[derive(Debug, Error)]
pub enum Error {
  #[error("unsupported language: {0}")]
  UnsupportedLanguage(String),
  #[error("model not installed: {0}")]
  NotInstalled(String),
  #[error("invalid model file: {0}")]
  InvalidModel(String),
  #[error("download failed: {0}")]
  Download(String),
  #[error("model error: {0}")]
  Model(String),
  #[error("io error: {0}")]
  Io(#[from] std::io::Error),
}

/// Status of a downloadable TinyASR language pack in the local cache.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PackStatus {
  pub file: String,
  pub name: String,
  pub langs: Vec<String>,
  pub download_mb: f32,
  pub installed: bool,
  pub installed_bytes: u64,
}

/// A timed word from TinyASR.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WordTiming {
  pub text: String,
  pub start: f32,
  pub end: f32,
  pub join: bool,
}

impl From<&tinyasr::Word> for WordTiming {
  fn from(w: &tinyasr::Word) -> Self {
    Self {
      text: w.text.clone(),
      start: w.start,
      end: w.end,
      join: w.join,
    }
  }
}

/// Events emitted while pushing live audio to an [`AsrSession`].
#[derive(Clone, Debug, PartialEq)]
pub enum AsrEvent {
  /// Whole utterance text recognized so far (committed + current partial).
  /// `is_final` is true when there is no volatile tail (at a sentence commit or finish).
  /// `unfinished` is true when TinyASR's end-of-turn head thinks the speaker paused mid-thought.
  /// `reset` is true when auto language detection switched language and replayed audio.
  Text {
    text: String,
    is_final: bool,
    unfinished: bool,
    reset: bool,
  },
  /// Voice activity transition from Silero VAD (`true`: speech started, `false`: speech ended).
  Speech { speaking: bool },
  /// Neural end-of-turn probability emitted by TinyASR at a pause (`p > 0.5`: speaker finished).
  EndOfTurn { at_secs: f32, prob: f32 },
  /// Language selected or switched by `tinylid` when running in `"auto"` mode.
  Language { code: String, prob: f32 },
}

/// Result of transcribing a recorded audio buffer (e.g. a voice note or file).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptResult {
  pub text: String,
  pub language: String,
  pub language_prob: Option<f32>,
  pub words: Vec<WordTiming>,
}

/// Configuration for a live streaming [`AsrSession`].
#[derive(Clone, Debug)]
pub struct SessionConfig {
  /// BCP 47 locale, TinyASR language code, or `"auto"` for spoken language detection.
  pub lang: String,
  /// Fallback language when `lang == "auto"` (defaults to `"en"`).
  pub fallback_lang: String,
  /// Optional high-priority context title (e.g. thread title) for beam biasing.
  pub context_title: Option<String>,
  /// Optional secondary context (e.g. room participant names, project name).
  pub context_description: Option<String>,
  /// Beam width for full-context re-decodes (`0` = default 4, `1` = greedy).
  pub beam: usize,
  /// Save CPU on constrained devices.
  pub low_cpu: bool,
}

impl Default for SessionConfig {
  fn default() -> Self {
    Self {
      lang: "en".to_owned(),
      fallback_lang: "en".to_owned(),
      context_title: None,
      context_description: None,
      beam: tinyasr::DEFAULT_BEAM,
      low_cpu: false,
    }
  }
}

/// Local cache and in-memory registry of loaded TinyASR models.
///
/// One `AsrStore` can be shared across live call sessions, file transcriptions,
/// and HTTP model serving.
pub struct AsrStore {
  dir: PathBuf,
  base_url: String,
  threads: usize,
  models: Mutex<HashMap<String, Arc<tinyasr::Models>>>,
  vad: Mutex<Option<Arc<tinyasr::Vad>>>,
  lid: Mutex<Option<Arc<tinyasr::lid::Model>>>,
}

impl AsrStore {
  /// Creates a store rooted at `dir` (typically `<data_dir>/asr`).
  pub fn new(dir: PathBuf) -> Self {
    Self {
      dir,
      base_url: DEFAULT_MODEL_BASE_URL.to_owned(),
      threads: default_threads(),
      models: Mutex::new(HashMap::new()),
      vad: Mutex::new(None),
      lid: Mutex::new(None),
    }
  }

  /// Overrides the remote model download base URL (for mirrors or local test servers).
  pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
    self.base_url = url.into();
    self
  }

  /// Sets the number of inference threads per model (`1..=8`).
  pub fn with_threads(mut self, threads: usize) -> Self {
    self.threads = threads.clamp(1, 8);
    self
  }

  /// Returns the cache directory on disk.
  pub fn dir(&self) -> &Path {
    &self.dir
  }

  /// Lists all 38 language packs with their local installation status.
  pub fn packs(&self) -> Vec<PackStatus> {
    PACKS
      .iter()
      .map(|p| {
        let path = self.dir.join(p.file);
        let bytes = fs::metadata(&path)
          .ok()
          .filter(|m| m.is_file())
          .map_or(0, |m| m.len());
        PackStatus {
          file: p.file.to_owned(),
          name: p.name.to_owned(),
          langs: p.langs.iter().map(|s| (*s).to_owned()).collect(),
          download_mb: p.download_mb,
          installed: bytes > 0,
          installed_bytes: bytes,
        }
      })
      .collect()
  }

  /// Whether the model files needed for `lang` (or `"auto"`) are installed on disk.
  pub fn is_installed(&self, lang: &str) -> bool {
    if !is_file_nonempty(&self.dir.join(VAD_FILE)) {
      return false;
    }
    if lang.eq_ignore_ascii_case("auto") {
      if !is_file_nonempty(&self.dir.join(LID_FILE)) {
        return false;
      }
      return PACKS
        .iter()
        .any(|p| is_file_nonempty(&self.dir.join(p.file)));
    }
    let Some(resolved) = resolve_language(lang) else {
      return false;
    };
    is_file_nonempty(&self.dir.join(resolved.pack.file))
  }

  /// Downloads (if missing) and loads into memory the models needed for `lang`
  /// (a BCP 47 / ISO code, or `"auto"` which prepares VAD, `tinylid`, and the
  /// English pack if no language packs are installed yet).
  pub async fn prepare(&self, lang: &str, progress: Option<ProgressFn<'_>>) -> Result<(), Error> {
    let is_auto = lang.eq_ignore_ascii_case("auto");
    let mut files: Vec<(&str, &str)> = vec![(VAD_FILE, "voice detector")];
    if is_auto {
      files.push((LID_FILE, "language detector"));
      if !PACKS
        .iter()
        .any(|p| is_file_nonempty(&self.dir.join(p.file)))
      {
        files.push((PACKS[0].file, PACKS[0].name));
      }
    } else {
      let resolved =
        resolve_language(lang).ok_or_else(|| Error::UnsupportedLanguage(lang.to_owned()))?;
      files.push((resolved.pack.file, resolved.pack.name));
    }

    let n = files.len() as f64;
    for (idx, (file, stage)) in files.iter().enumerate() {
      let base_frac = idx as f64 / n;
      let step_cb = |f: f64, s: &str| {
        if let Some(cb) = progress {
          cb((base_frac + f / n).clamp(0.0, 1.0), s);
        }
      };
      download::ensure_uncompressed(&self.dir, &self.base_url, file, stage, Some(&step_cb)).await?;
    }

    // Preload into RAM so `start_session` has zero latency.
    let _ = self.load_vad()?;
    if is_auto {
      let _ = self.load_lid()?;
      if let Some(first_pack) = PACKS
        .iter()
        .find(|p| is_file_nonempty(&self.dir.join(p.file)))
      {
        let _ = self.load_pack(first_pack.file)?;
      }
    } else if let Some(resolved) = resolve_language(lang) {
      let _ = self.load_pack(resolved.pack.file)?;
    }

    if let Some(cb) = progress {
      cb(1.0, "ready");
    }
    Ok(())
  }

  /// Ensures a `.gz` copy of an allowlisted model file is cached on disk (used by
  /// `stitch-node` to serve models directly to the web client over `'self'`).
  pub async fn ensure_compressed_file(&self, file: &str) -> Result<PathBuf, Error> {
    download::ensure_compressed(&self.dir, &self.base_url, file).await
  }

  /// Ensures a specific language pack (and Silero VAD) is downloaded on disk and loaded into RAM.
  pub async fn ensure_pack(&self, pack_file: &str) -> Result<Arc<tinyasr::Models>, Error> {
    if let Ok(models) = self.load_pack(pack_file) {
      return Ok(models);
    }
    let stage = pack_by_file(pack_file).map_or(pack_file, |p| p.name);
    download::ensure_uncompressed(&self.dir, &self.base_url, VAD_FILE, "voice detector", None)
      .await?;
    download::ensure_uncompressed(&self.dir, &self.base_url, pack_file, stage, None).await?;
    self.load_pack(pack_file)
  }

  /// Removes a language pack from disk and evicts it from memory.
  pub fn remove_pack(&self, file: &str) -> Result<bool, Error> {
    let bare = file.strip_suffix(".gz").unwrap_or(file);
    if pack_by_file(bare).is_none() {
      return Err(Error::InvalidModel(file.to_owned()));
    }
    self.models.lock().expect("asr models lock").remove(bare);
    let mut removed = false;
    for path in [self.dir.join(bare), self.dir.join(format!("{bare}.gz"))] {
      if path.exists() {
        fs::remove_file(&path)?;
        removed = true;
      }
    }
    Ok(removed)
  }

  /// Releases all cached models from RAM (e.g. under memory pressure).
  pub fn release_memory(&self) {
    let _ = self.release_cached();
  }

  /// Releases all cached models from RAM and reports whether any were loaded.
  /// Active [`AsrSession`]s hold their own `Arc` handles and keep running.
  pub fn release_cached(&self) -> bool {
    let mut models = self.models.lock().expect("asr models lock");
    let had_models = !models.is_empty();
    models.clear();
    models.shrink_to_fit();
    drop(models);
    let had_vad = self.vad.lock().expect("asr vad lock").take().is_some();
    let had_lid = self.lid.lock().expect("asr lid lock").take().is_some();
    had_models || had_vad || had_lid
  }

  fn load_vad(&self) -> Result<Arc<tinyasr::Vad>, Error> {
    let mut guard = self.vad.lock().expect("asr vad lock");
    if let Some(v) = guard.as_ref() {
      return Ok(Arc::clone(v));
    }
    let path = self.dir.join(VAD_FILE);
    if !is_file_nonempty(&path) {
      return Err(Error::NotInstalled(VAD_FILE.to_owned()));
    }
    let bytes = fs::read(&path)?;
    let vad = Arc::new(
      tinyasr::Vad::from_onnx(&bytes).map_err(|e| Error::Model(format!("silero vad: {e}")))?,
    );
    *guard = Some(Arc::clone(&vad));
    Ok(vad)
  }

  fn load_lid(&self) -> Result<Arc<tinyasr::lid::Model>, Error> {
    let mut guard = self.lid.lock().expect("asr lid lock");
    if let Some(l) = guard.as_ref() {
      return Ok(Arc::clone(l));
    }
    let path = self.dir.join(LID_FILE);
    if !is_file_nonempty(&path) {
      return Err(Error::NotInstalled(LID_FILE.to_owned()));
    }
    let bytes = fs::read(&path)?;
    let mut lid =
      tinyasr::lid::Model::from_bytes(&bytes).map_err(|e| Error::Model(format!("tinylid: {e}")))?;
    let vad_path = self.dir.join(VAD_FILE);
    if is_file_nonempty(&vad_path) {
      let vad_bytes = fs::read(&vad_path)?;
      let _ = lid.set_vad(&vad_bytes);
    }
    lid.set_threads(self.threads.min(2));
    let arc = Arc::new(lid);
    *guard = Some(Arc::clone(&arc));
    Ok(arc)
  }

  fn load_pack(&self, pack_file: &str) -> Result<Arc<tinyasr::Models>, Error> {
    let mut guard = self.models.lock().expect("asr models lock");
    if let Some(m) = guard.get(pack_file) {
      return Ok(Arc::clone(m));
    }
    let asr_path = self.dir.join(pack_file);
    let vad_path = self.dir.join(VAD_FILE);
    if !is_file_nonempty(&asr_path) {
      return Err(Error::NotInstalled(pack_file.to_owned()));
    }
    if !is_file_nonempty(&vad_path) {
      return Err(Error::NotInstalled(VAD_FILE.to_owned()));
    }
    let mut models = tinyasr::Models::load_file(&asr_path, &vad_path)
      .map_err(|e| Error::Model(format!("{pack_file}: {e}")))?;
    models.set_threads(self.threads);
    let para_path = self.dir.join(PARA_FILE);
    if is_file_nonempty(&para_path) {
      let _ = models.set_para_file(Some(&para_path));
    }
    let arc = Arc::new(models);
    guard.insert(pack_file.to_owned(), Arc::clone(&arc));
    Ok(arc)
  }

  /// Languages available across currently installed packs on disk.
  pub fn installed_languages(&self) -> Vec<&'static str> {
    let mut out = Vec::new();
    for p in PACKS {
      if is_file_nonempty(&self.dir.join(p.file)) {
        out.extend_from_slice(p.langs);
      }
    }
    out
  }

  /// Starts a live streaming recognition session.
  ///
  /// The models needed for `config.lang` must already be installed (`prepare`).
  pub fn start_session(self: &Arc<Self>, config: SessionConfig) -> Result<AsrSession, Error> {
    let vad = self.load_vad()?;
    let auto = config.lang.eq_ignore_ascii_case("auto");
    let lid = if auto { Some(self.load_lid()?) } else { None };

    let (initial_resolved, initial_models) = if auto {
      let fallback = resolve_language(&config.fallback_lang)
        .filter(|r| is_file_nonempty(&self.dir.join(r.pack.file)))
        .or_else(|| {
          PACKS
            .iter()
            .find(|p| is_file_nonempty(&self.dir.join(p.file)))
            .map(|pack| ResolvedLang {
              pack,
              code: pack.langs[0],
            })
        })
        .ok_or_else(|| Error::NotInstalled("no language pack installed".to_owned()))?;
      let m = self.load_pack(fallback.pack.file)?;
      (fallback, m)
    } else {
      let resolved = resolve_language(&config.lang)
        .ok_or_else(|| Error::UnsupportedLanguage(config.lang.clone()))?;
      let m = self.load_pack(resolved.pack.file)?;
      (resolved, m)
    };

    AsrSession::spawn(
      Arc::clone(self),
      initial_models,
      initial_resolved,
      vad,
      lid,
      config,
    )
  }

  /// Resolves the language for `pcm_16k` and downloads any missing pack on demand.
  ///
  /// When `lang` is `None` or `"auto"`, runs `tinylid` across all 75 detectable TinyASR
  /// languages and downloads the detected pack on demand; if downloading fails (e.g. offline),
  /// falls back gracefully to installed packs.
  pub async fn prepare_for_pcm(
    &self,
    pcm_16k: &[f32],
    lang: Option<&str>,
  ) -> Result<(ResolvedLang, Option<f32>), Error> {
    match lang.map(str::trim).filter(|s| !s.is_empty()) {
      Some(l) if !l.eq_ignore_ascii_case("auto") => {
        let r = resolve_language(l).ok_or_else(|| Error::UnsupportedLanguage(l.to_owned()))?;
        let _ = self.ensure_pack(r.pack.file).await?;
        Ok((r, None))
      }
      _ => {
        if !is_file_nonempty(&self.dir.join(VAD_FILE)) {
          let _ = download::ensure_uncompressed(
            &self.dir,
            &self.base_url,
            VAD_FILE,
            "voice detector",
            None,
          )
          .await;
        }
        if !is_file_nonempty(&self.dir.join(LID_FILE)) {
          let _ = download::ensure_uncompressed(
            &self.dir,
            &self.base_url,
            LID_FILE,
            "language detector",
            None,
          )
          .await;
        }
        if let Ok(lid) = self.load_lid() {
          let all = all_detectable_languages();
          if let Some((code, p)) = lid.detect(pcm_16k, &all)
            && p >= 0.4
            && let Some(r) = resolve_language(&code)
          {
            if self.ensure_pack(r.pack.file).await.is_ok() {
              return Ok((r, Some(p)));
            }
            // Offline or download failed: retry LID restricted to already-installed packs.
            let installed = self.installed_languages();
            if !installed.is_empty()
              && let Some((ic, ip)) = lid.detect(pcm_16k, &installed)
              && ip >= 0.4
              && let Some(ir) = resolve_language(&ic)
              && is_file_nonempty(&self.dir.join(ir.pack.file))
            {
              return Ok((ir, Some(ip)));
            }
          }
        }
        // Ambiguous speech or no LID: use English (downloading default pack if nothing is installed).
        if !PACKS
          .iter()
          .any(|p| is_file_nonempty(&self.dir.join(p.file)))
        {
          let _ = self.ensure_pack(PACKS[0].file).await?;
        }
        let installed = self.installed_languages();
        let fallback = resolve_language("en")
          .filter(|r| is_file_nonempty(&self.dir.join(r.pack.file)))
          .or_else(|| installed.first().and_then(|c| resolve_language(c)))
          .ok_or_else(|| Error::NotInstalled("no language pack installed".to_owned()))?;
        Ok((fallback, None))
      }
    }
  }

  /// Transcribes `pcm_16k` using a language already resolved and installed on disk (`beam = 4`).
  pub fn transcribe_resolved(
    &self,
    pcm_16k: &[f32],
    resolved: ResolvedLang,
    detected_prob: Option<f32>,
    context_title: Option<&str>,
    context_description: Option<&str>,
  ) -> Result<TranscriptResult, Error> {
    let models = self.load_pack(resolved.pack.file)?;
    let mut tx = tinyasr::Transcription::new(&models, resolved.code, tinyasr::DEFAULT_BEAM)
      .map_err(Error::Model)?;
    let sources = build_context_sources(context_title, context_description);
    if !sources.is_empty() {
      tx.set_context(&sources, tinyasr::DEFAULT_CONTEXT_SCORE);
    }

    // Feed in 5-second chunks to keep peak audio RAM minimal.
    for chunk in pcm_16k.chunks(80_000) {
      tx.push(chunk);
    }
    tx.finish();

    let mut all_words: Vec<tinyasr::Word> = Vec::new();
    for piece in tx {
      all_words.extend(piece);
    }
    let text = format_words(&all_words);
    let words = all_words.iter().map(WordTiming::from).collect();
    Ok(TranscriptResult {
      text,
      language: resolved.code.to_owned(),
      language_prob: detected_prob,
      words,
    })
  }

  /// Transcribes a finished 16 kHz mono `f32` audio buffer with full context (`beam = 4`),
  /// downloading the detected language pack on demand when `lang` is `None` or `"auto"`.
  pub async fn transcribe_pcm_async(
    &self,
    pcm_16k: &[f32],
    lang: Option<&str>,
    context_title: Option<&str>,
    context_description: Option<&str>,
  ) -> Result<TranscriptResult, Error> {
    let (resolved, detected_prob) = self.prepare_for_pcm(pcm_16k, lang).await?;
    self.transcribe_resolved(
      pcm_16k,
      resolved,
      detected_prob,
      context_title,
      context_description,
    )
  }

  /// Transcribes a finished 16 kHz mono `f32` audio buffer with full context (`beam = 4`)
  /// using already-installed packs on disk (offline-only).
  ///
  /// When `lang` is `None` or `"auto"`, runs `tinylid` over all installed language packs
  /// (falling back to `"en"` or the first installed language when ambiguous). Use
  /// [`Self::transcribe_pcm_async`] to download detected packs on demand.
  pub fn transcribe_pcm(
    &self,
    pcm_16k: &[f32],
    lang: Option<&str>,
    context_title: Option<&str>,
    context_description: Option<&str>,
  ) -> Result<TranscriptResult, Error> {
    let (resolved, detected_prob) = match lang.map(str::trim).filter(|s| !s.is_empty()) {
      Some(l) if !l.eq_ignore_ascii_case("auto") => {
        let r = resolve_language(l).ok_or_else(|| Error::UnsupportedLanguage(l.to_owned()))?;
        (r, None)
      }
      _ => {
        let candidates = self.installed_languages();
        if candidates.is_empty() {
          return Err(Error::NotInstalled("no language pack installed".to_owned()));
        }
        if let Ok(lid) = self.load_lid() {
          if let Some((code, p)) = lid.detect(pcm_16k, &candidates)
            && p >= 0.4
            && let Some(r) = resolve_language(&code)
            && is_file_nonempty(&self.dir.join(r.pack.file))
          {
            (r, Some(p))
          } else {
            let fallback = resolve_language("en")
              .filter(|r| is_file_nonempty(&self.dir.join(r.pack.file)))
              .or_else(|| resolve_language(candidates[0]))
              .ok_or_else(|| Error::NotInstalled("no language pack installed".to_owned()))?;
            (fallback, None)
          }
        } else {
          let fallback = resolve_language("en")
            .filter(|r| is_file_nonempty(&self.dir.join(r.pack.file)))
            .or_else(|| resolve_language(candidates[0]))
            .ok_or_else(|| Error::NotInstalled("no language pack installed".to_owned()))?;
          (fallback, None)
        }
      }
    };

    self.transcribe_resolved(
      pcm_16k,
      resolved,
      detected_prob,
      context_title,
      context_description,
    )
  }
}

enum SessionCmd {
  Push {
    pcm: Vec<f32>,
    reply: mpsc::SyncSender<Vec<AsrEvent>>,
  },
  Finish {
    reply: mpsc::SyncSender<Vec<AsrEvent>>,
  },
}

/// A live streaming TinyASR session backed by a dedicated safe worker thread.
pub struct AsrSession {
  tx: Mutex<Option<mpsc::Sender<SessionCmd>>>,
  join: Mutex<Option<JoinHandle<()>>>,
}

impl AsrSession {
  fn spawn(
    store: Arc<AsrStore>,
    initial_models: Arc<tinyasr::Models>,
    initial_lang: ResolvedLang,
    vad: Arc<tinyasr::Vad>,
    lid: Option<Arc<tinyasr::lid::Model>>,
    config: SessionConfig,
  ) -> Result<Self, Error> {
    let (cmd_tx, cmd_rx) = mpsc::channel::<SessionCmd>();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), Error>>(1);

    let handle = thread::Builder::new()
      .name("stitch-asr".to_owned())
      .spawn(move || {
        run_session_loop(
          store,
          initial_models,
          initial_lang,
          vad,
          lid,
          config,
          cmd_rx,
          ready_tx,
        );
      })
      .map_err(|e| Error::Model(format!("spawn asr thread: {e}")))?;

    match ready_rx.recv() {
      Ok(Ok(())) => Ok(Self {
        tx: Mutex::new(Some(cmd_tx)),
        join: Mutex::new(Some(handle)),
      }),
      Ok(Err(e)) => {
        let _ = handle.join();
        Err(e)
      }
      Err(_) => {
        let _ = handle.join();
        Err(Error::Model("asr worker exited before ready".to_owned()))
      }
    }
  }

  /// Feeds 16 kHz mono `f32` audio samples and returns any emitted events.
  pub fn push(&self, pcm_16k: Vec<f32>) -> Vec<AsrEvent> {
    if pcm_16k.is_empty() {
      return Vec::new();
    }
    let tx = self.tx.lock().expect("asr session tx").clone();
    let Some(tx) = tx else {
      return Vec::new();
    };
    let (reply, rx) = mpsc::sync_channel(1);
    if tx
      .send(SessionCmd::Push {
        pcm: pcm_16k,
        reply,
      })
      .is_err()
    {
      return Vec::new();
    }
    rx.recv().unwrap_or_default()
  }

  /// Finishes the session, flushing the final full-context re-decode.
  pub fn finish(&self) -> Vec<AsrEvent> {
    let tx = self.tx.lock().expect("asr session tx").take();
    let events = if let Some(tx) = tx {
      let (reply, rx) = mpsc::sync_channel(1);
      if tx.send(SessionCmd::Finish { reply }).is_ok() {
        rx.recv().unwrap_or_default()
      } else {
        Vec::new()
      }
    } else {
      Vec::new()
    };
    if let Some(h) = self.join.lock().expect("asr session join").take() {
      let _ = h.join();
    }
    events
  }
}

impl Drop for AsrSession {
  fn drop(&mut self) {
    let _ = self.tx.get_mut().map(Option::take);
    if let Ok(Some(h)) = self.join.get_mut().map(Option::take) {
      let _ = h.join();
    }
  }
}

struct VadTracker {
  vad: Arc<tinyasr::Vad>,
  state: tinyasr::VadState,
  buf: Vec<f32>,
  speaking: bool,
  quiet_chunks: usize,
  voiced_samples: usize,
}

impl VadTracker {
  fn new(vad: Arc<tinyasr::Vad>) -> Self {
    Self {
      vad,
      state: tinyasr::VadState::new(),
      buf: Vec::new(),
      speaking: false,
      quiet_chunks: 0,
      voiced_samples: 0,
    }
  }

  /// Feeds samples and returns any speech transition (`Some(true)` / `Some(false)`).
  fn push(&mut self, pcm: &[f32]) -> Vec<bool> {
    const CHUNK: usize = 512;
    const ON: f32 = 0.5;
    const OFF: f32 = 0.35;
    const QUIET_HOLD_CHUNKS: usize = 5; // ~160 ms of quiet before reporting speech ended

    self.buf.extend_from_slice(pcm);
    let mut transitions = Vec::new();
    let n = (self.buf.len() / CHUNK) * CHUNK;
    for chunk in self.buf[..n].as_chunks::<CHUNK>().0 {
      let p = self.vad.chunk(&mut self.state, chunk);
      if p >= ON {
        self.voiced_samples += CHUNK;
        self.quiet_chunks = 0;
        if !self.speaking {
          self.speaking = true;
          transitions.push(true);
        }
      } else if self.speaking {
        if p <= OFF {
          self.quiet_chunks += 1;
          if self.quiet_chunks >= QUIET_HOLD_CHUNKS {
            self.speaking = false;
            self.quiet_chunks = 0;
            transitions.push(false);
          }
        } else {
          self.quiet_chunks = 0;
        }
      }
    }
    self.buf.drain(..n);
    transitions
  }
}

/// Language-ID check schedule in seconds of detected speech and confidence threshold,
/// matching TinyASR's own web demo tuning.
const LID_SCHEDULE: &[(f32, f32)] = &[(1.2, 0.85), (2.5, 0.72), (5.0, 0.60), (10.0, 0.60)];
const MAX_LID_BUFFER_SAMPLES: usize = 20 * SAMPLE_RATE as usize;

struct PendingSwitch {
  replay: Vec<f32>,
  prob: f32,
  reply: mpsc::SyncSender<Vec<AsrEvent>>,
  out: Vec<AsrEvent>,
}

struct PendingDownload {
  target: ResolvedLang,
  prob: f32,
  rx: mpsc::Receiver<Result<Arc<tinyasr::Models>, Error>>,
}

fn spawn_pack_download(
  store: Arc<AsrStore>,
  pack_file: &'static str,
) -> mpsc::Receiver<Result<Arc<tinyasr::Models>, Error>> {
  let (tx, rx) = mpsc::sync_channel(1);
  let _ = thread::Builder::new()
    .name("stitch-asr-dl".to_owned())
    .spawn(move || {
      let res = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
      {
        Ok(rt) => rt.block_on(store.ensure_pack(pack_file)),
        Err(e) => Err(Error::Download(format!("asr download runtime: {e}"))),
      };
      let _ = tx.send(res);
    });
  rx
}

#[allow(clippy::too_many_arguments)]
fn run_session_loop(
  store: Arc<AsrStore>,
  initial_models: Arc<tinyasr::Models>,
  initial_lang: ResolvedLang,
  vad: Arc<tinyasr::Vad>,
  lid: Option<Arc<tinyasr::lid::Model>>,
  config: SessionConfig,
  cmd_rx: mpsc::Receiver<SessionCmd>,
  ready_tx: mpsc::SyncSender<Result<(), Error>>,
) {
  let mut vad_tracker = VadTracker::new(vad);
  let mut audio_history: Vec<f32> = Vec::new();
  let mut lid_step: usize = 0;

  let mut cur_models = initial_models;
  let mut cur_lang = initial_lang;
  let mut pending_switch: Option<PendingSwitch> = None;
  let mut pending_download: Option<PendingDownload> = None;
  let mut failed_packs: HashSet<&'static str> = HashSet::new();
  let all_candidates = all_detectable_languages();
  let mut first_ready = Some(ready_tx);

  'outer: loop {
    let mut session = match make_tinyasr_session(&cur_models, cur_lang.code, &config) {
      Ok(s) => {
        if let Some(tx) = first_ready.take() {
          let _ = tx.send(Ok(()));
        }
        s
      }
      Err(e) => {
        if let Some(tx) = first_ready.take() {
          let _ = tx.send(Err(e));
        } else if let Some(sw) = pending_switch.take() {
          let _ = sw.reply.send(sw.out);
        }
        return;
      }
    };

    let mut committed: Vec<tinyasr::Word> = Vec::new();
    let mut open: Vec<tinyasr::Word> = Vec::new();
    let mut tail: Vec<tinyasr::Word> = Vec::new();

    if let Some(mut sw) = pending_switch.take() {
      let raw = session.push(&sw.replay);
      sw.out.push(AsrEvent::Language {
        code: cur_lang.code.to_owned(),
        prob: sw.prob,
      });
      sw.out.extend(apply_events(
        raw,
        &mut committed,
        &mut open,
        &mut tail,
        true,
      ));
      let _ = sw.reply.send(sw.out);
    }

    while let Ok(cmd) = cmd_rx.recv() {
      match cmd {
        SessionCmd::Push { pcm, reply } => {
          let mut out = Vec::new();
          for speaking in vad_tracker.push(&pcm) {
            out.push(AsrEvent::Speech { speaking });
          }

          if lid.is_some() && audio_history.len() < MAX_LID_BUFFER_SAMPLES {
            let room = MAX_LID_BUFFER_SAMPLES - audio_history.len();
            let take = pcm.len().min(room);
            audio_history.extend_from_slice(&pcm[..take]);
          }

          // Poll any in-flight background pack download without blocking `push()`.
          if let Some(dl) = pending_download.take() {
            match dl.rx.try_recv() {
              Ok(Ok(next_models)) => {
                cur_lang = dl.target;
                cur_models = next_models;
                pending_switch = Some(PendingSwitch {
                  replay: audio_history.clone(),
                  prob: dl.prob,
                  reply,
                  out,
                });
                continue 'outer;
              }
              Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                failed_packs.insert(dl.target.pack.file);
                // Offline or download failed: fall back to installed packs if LID matches one.
                if let Some(ref lid_model) = lid {
                  let installed = store.installed_languages();
                  if !installed.is_empty()
                    && let Some((detected, prob)) = lid_model.detect(&audio_history, &installed)
                    && prob >= 0.60
                    && let Some(resolved) = resolve_language(&detected)
                    && (resolved.code != cur_lang.code || resolved.pack.file != cur_lang.pack.file)
                    && let Ok(next_models) = store.load_pack(resolved.pack.file)
                  {
                    cur_lang = resolved;
                    cur_models = next_models;
                    pending_switch = Some(PendingSwitch {
                      replay: audio_history.clone(),
                      prob,
                      reply,
                      out,
                    });
                    continue 'outer;
                  }
                }
              }
              Err(TryRecvError::Empty) => {
                pending_download = Some(dl);
              }
            }
          }

          // Check spoken language identification across all 75 languages at scheduled speech durations.
          if let Some(ref lid_model) = lid
            && lid_step < LID_SCHEDULE.len()
          {
            let speech_secs = vad_tracker.voiced_samples as f32 / SAMPLE_RATE as f32;
            let (needed_secs, min_prob) = LID_SCHEDULE[lid_step];
            if speech_secs >= needed_secs {
              lid_step += 1;
              if let Some((detected, prob)) = lid_model.detect(&audio_history, &all_candidates)
                && prob >= min_prob
                && let Some(resolved) = resolve_language(&detected)
                && (resolved.code != cur_lang.code || resolved.pack.file != cur_lang.pack.file)
              {
                if let Ok(next_models) = store.load_pack(resolved.pack.file) {
                  pending_download = None;
                  cur_lang = resolved;
                  cur_models = next_models;
                  pending_switch = Some(PendingSwitch {
                    replay: audio_history.clone(),
                    prob,
                    reply,
                    out,
                  });
                  continue 'outer;
                } else if !failed_packs.contains(resolved.pack.file) {
                  let already_fetching = pending_download
                    .as_ref()
                    .is_some_and(|d| d.target.pack.file == resolved.pack.file);
                  if !already_fetching {
                    let rx = spawn_pack_download(Arc::clone(&store), resolved.pack.file);
                    pending_download = Some(PendingDownload {
                      target: resolved,
                      prob,
                      rx,
                    });
                  }
                }
              }
            }
          }

          let raw = session.push(&pcm);
          out.extend(apply_events(
            raw,
            &mut committed,
            &mut open,
            &mut tail,
            false,
          ));
          let _ = reply.send(out);
        }
        SessionCmd::Finish { reply } => {
          // If a background pack download finished right as the utterance ended,
          // switch and replay the full audio before flushing so this utterance benefits too.
          if let Some(dl) = pending_download.take()
            && let Ok(Ok(next_models)) = dl.rx.try_recv()
          {
            let mut out = Vec::new();
            if let Ok(mut next_session) =
              make_tinyasr_session(&next_models, dl.target.code, &config)
            {
              out.push(AsrEvent::Language {
                code: dl.target.code.to_owned(),
                prob: dl.prob,
              });
              committed.clear();
              open.clear();
              tail.clear();
              let raw = next_session.push(&audio_history);
              out.extend(apply_events(
                raw,
                &mut committed,
                &mut open,
                &mut tail,
                true,
              ));
              let fin = next_session.finish();
              out.extend(apply_events(
                fin,
                &mut committed,
                &mut open,
                &mut tail,
                false,
              ));
              let _ = reply.send(out);
              return;
            }
          }
          let raw = session.finish();
          let out = apply_events(raw, &mut committed, &mut open, &mut tail, false);
          let _ = reply.send(out);
          return;
        }
      }
    }
    return;
  }
}

fn make_tinyasr_session<'m>(
  models: &'m tinyasr::Models,
  lang: &str,
  config: &SessionConfig,
) -> Result<tinyasr::Session<'m>, Error> {
  let opts = tinyasr::Options {
    beam: if config.beam == 0 {
      tinyasr::DEFAULT_BEAM
    } else {
      config.beam
    },
    low_cpu: config.low_cpu,
    ..Default::default()
  };
  let mut session = tinyasr::Session::new(models, lang, opts).map_err(Error::Model)?;
  let sources = build_context_sources(
    config.context_title.as_deref(),
    config.context_description.as_deref(),
  );
  if !sources.is_empty() {
    session.set_context(&sources, tinyasr::DEFAULT_CONTEXT_SCORE);
  }
  Ok(session)
}

fn build_context_sources<'a>(
  title: Option<&'a str>,
  description: Option<&'a str>,
) -> Vec<(&'a str, f32)> {
  let mut sources = Vec::new();
  if let Some(t) = title.map(str::trim).filter(|s| !s.is_empty()) {
    sources.push((t, 2.0));
  }
  if let Some(d) = description.map(str::trim).filter(|s| !s.is_empty()) {
    sources.push((d, 1.2));
  }
  sources
}

fn apply_events(
  raw: Vec<tinyasr::Event>,
  committed: &mut Vec<tinyasr::Word>,
  open: &mut Vec<tinyasr::Word>,
  tail: &mut Vec<tinyasr::Word>,
  reset: bool,
) -> Vec<AsrEvent> {
  let mut out = Vec::new();
  let mut text_changed = false;
  let mut saw_commit = false;

  for ev in raw {
    match ev {
      tinyasr::Event::Commit(words) => {
        committed.extend(words);
        open.clear();
        tail.clear();
        text_changed = true;
        saw_commit = true;
      }
      tinyasr::Event::Replace(words) => {
        *committed = words;
        open.clear();
        tail.clear();
        text_changed = true;
        saw_commit = true;
      }
      tinyasr::Event::Partial { open: o, tail: t } => {
        *open = o;
        *tail = t;
        text_changed = true;
      }
      tinyasr::Event::Eou { at, p } => {
        out.push(AsrEvent::EndOfTurn {
          at_secs: at,
          prob: p,
        });
      }
    }
  }

  if text_changed || reset {
    let is_final = open.is_empty() && tail.is_empty() && saw_commit;
    let combined = format_three(committed, open, tail);
    // TinyASR appends "..." to the last open word when the end-of-turn head thinks
    // the speaker paused mid-thought. Preserve the signal in `unfinished` and strip
    // the synthetic trailing ellipsis for cleaner display/turn-taking.
    let unfinished = !is_final
      && open
        .last()
        .is_some_and(|w| w.text.ends_with("...") && tail.is_empty());
    let text = if unfinished {
      combined.trim_end_matches("...").trim().to_owned()
    } else {
      combined
    };
    if !text.is_empty() || reset {
      out.push(AsrEvent::Text {
        text,
        is_final,
        unfinished,
        reset,
      });
    }
  }

  out
}

/// Formats a sequence of TinyASR words respecting `Word.join` spacing rules.
pub fn format_words(words: &[tinyasr::Word]) -> String {
  let mut out = String::new();
  append_words(&mut out, words);
  out.trim().to_owned()
}

fn format_three(
  committed: &[tinyasr::Word],
  open: &[tinyasr::Word],
  tail: &[tinyasr::Word],
) -> String {
  let mut out = String::new();
  append_words(&mut out, committed);
  append_words(&mut out, open);
  append_words(&mut out, tail);
  out.trim().to_owned()
}

fn append_words(out: &mut String, words: &[tinyasr::Word]) {
  for w in words {
    if w.text.is_empty() {
      continue;
    }
    if !out.is_empty() && !w.join && !out.ends_with('\n') && !w.text.starts_with('\n') {
      out.push(' ');
    }
    out.push_str(&w.text);
  }
}

/// Simple linear resampler for mono `f32` audio (e.g. 48 kHz -> 16 kHz).
pub fn resample_linear(pcm: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
  if pcm.is_empty() || from_rate == 0 || to_rate == 0 || from_rate == to_rate {
    return pcm.to_vec();
  }
  let ratio = from_rate as f64 / to_rate as f64;
  let out_len = ((pcm.len() as f64) / ratio).round().max(1.0) as usize;
  let mut out = Vec::with_capacity(out_len);
  let last = pcm.len() - 1;
  for i in 0..out_len {
    let pos = i as f64 * ratio;
    let idx = (pos.floor() as usize).min(last);
    let next = (idx + 1).min(last);
    let frac = (pos - idx as f64) as f32;
    out.push(pcm[idx] * (1.0 - frac) + pcm[next] * frac);
  }
  out
}

/// Decodes a standard uncompressed PCM16 WAV buffer into mono `f32` samples and its sample rate.
pub fn decode_wav_pcm16(bytes: &[u8]) -> Result<(Vec<f32>, u32), Error> {
  if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
    return Err(Error::InvalidModel("not a RIFF WAVE file".to_owned()));
  }
  let mut pos = 12usize;
  let mut sample_rate = 0u32;
  let mut channels = 0u16;
  let mut bits_per_sample = 0u16;
  let mut audio_format = 0u16;
  let mut data: Option<&[u8]> = None;

  while pos + 8 <= bytes.len() {
    let id = &bytes[pos..pos + 4];
    let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
    pos += 8;
    let end = pos.saturating_add(size).min(bytes.len());
    let chunk = &bytes[pos..end];
    if id == b"fmt " && chunk.len() >= 16 {
      audio_format = u16::from_le_bytes([chunk[0], chunk[1]]);
      channels = u16::from_le_bytes([chunk[2], chunk[3]]);
      sample_rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
      bits_per_sample = u16::from_le_bytes([chunk[14], chunk[15]]);
    } else if id == b"data" {
      data = Some(chunk);
    }
    pos = end + (size & 1);
  }

  let Some(pcm_bytes) = data else {
    return Err(Error::InvalidModel("WAV missing data chunk".to_owned()));
  };
  if audio_format != 1 || bits_per_sample != 16 || channels == 0 || sample_rate == 0 {
    return Err(Error::InvalidModel(format!(
      "unsupported WAV format (fmt={audio_format}, bits={bits_per_sample}, ch={channels}, sr={sample_rate})"
    )));
  }

  let ch = channels as usize;
  let frame_bytes = ch * 2;
  let frames = pcm_bytes.len() / frame_bytes;
  let mut out = Vec::with_capacity(frames);
  for f in 0..frames {
    let mut sum = 0.0f32;
    for c in 0..ch {
      let off = f * frame_bytes + c * 2;
      let s = i16::from_le_bytes([pcm_bytes[off], pcm_bytes[off + 1]]);
      sum += f32::from(s) / 32768.0;
    }
    out.push(sum / ch as f32);
  }
  Ok((out, sample_rate))
}

fn default_threads() -> usize {
  thread::available_parallelism()
    .map(|n| n.get().clamp(1, 4))
    .unwrap_or(2)
}

fn is_file_nonempty(p: &Path) -> bool {
  fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn format_words_respects_join_and_newlines() {
    let w = |text: &str, join: bool| tinyasr::Word {
      text: text.to_owned(),
      start: 0.0,
      end: 0.1,
      join,
    };
    let s = format_words(&[
      w("Hello,", false),
      w("world!", false),
      w("\n\n", true),
      w("你", false),
      w("好", true),
    ]);
    assert_eq!(s, "Hello, world!\n\n你好");
  }

  #[test]
  fn resample_48k_to_16k() {
    let input: Vec<f32> = (0..480).map(|i| (i as f32) / 480.0).collect();
    let out = resample_linear(&input, 48_000, 16_000);
    assert_eq!(out.len(), 160);
    assert!((out[0] - 0.0).abs() < 1e-5);
    assert!((out[80] - 0.5).abs() < 1e-2);
  }

  #[test]
  fn wav_decode_roundtrip() {
    let mut wav = Vec::new();
    let samples: [i16; 4] = [0, 16384, -16384, 32767];
    let data_len = (samples.len() * 2) as u32;
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&16000u32.to_le_bytes());
    wav.extend_from_slice(&32000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
      wav.extend_from_slice(&s.to_le_bytes());
    }
    let (pcm, sr) = decode_wav_pcm16(&wav).unwrap();
    assert_eq!(sr, 16000);
    assert_eq!(pcm.len(), 4);
    assert!((pcm[1] - 0.5).abs() < 1e-4);
    assert!((pcm[2] + 0.5).abs() < 1e-4);
  }

  #[test]
  fn store_packs_list_and_installed_status() {
    let dir = tempfile::tempdir().unwrap();
    let store = AsrStore::new(dir.path().to_path_buf());
    assert!(!store.is_installed("en-US"));
    let packs = store.packs();
    assert_eq!(packs.len(), PACKS.len());
    assert!(packs.iter().all(|p| !p.installed));
  }

  #[tokio::test]
  async fn ensure_pack_rejects_unallowlisted_and_fails_cleanly_offline() {
    let dir = tempfile::tempdir().unwrap();
    let store = AsrStore::new(dir.path().to_path_buf()).with_base_url("http://127.0.0.1:1");
    assert!(matches!(
      store.ensure_pack("../evil.tzf").await,
      Err(Error::Download(_)) | Err(Error::InvalidModel(_))
    ));
    assert!(matches!(
      store.ensure_pack("en-es-it-pt.tzf").await,
      Err(Error::Download(_))
    ));
    assert!(!store.is_installed("it-IT"));
  }

  /// End-to-end smoke test against real Hugging Face models (`--ignored`):
  /// set `STITCH_ASR_TEST_WAV` to a 16 kHz PCM16 WAV file (else synthesizes silence).
  #[tokio::test]
  #[ignore]
  async fn live_download_and_transcribe_smoke() {
    let cache = std::env::var("STITCH_ASR_TEST_CACHE")
      .map(PathBuf::from)
      .unwrap_or_else(|_| std::env::temp_dir().join("stitch-asr-smoke"));
    let store = Arc::new(AsrStore::new(cache));
    store.prepare("en-US", None).await.unwrap();
    assert!(store.is_installed("en-US"));

    let pcm = if let Ok(wav_path) = std::env::var("STITCH_ASR_TEST_WAV") {
      let bytes = fs::read(&wav_path).unwrap();
      let (samples, sr) = decode_wav_pcm16(&bytes).unwrap();
      resample_linear(&samples, sr, SAMPLE_RATE)
    } else {
      vec![0.0f32; SAMPLE_RATE as usize * 2]
    };

    // Full-context transcription
    let res = store
      .transcribe_pcm(&pcm, Some("en-US"), Some("Stitch"), None)
      .unwrap();
    println!("transcribe_pcm({}): {:?}", res.language, res.text);

    // Live streaming session
    let session = store
      .start_session(SessionConfig {
        lang: "en-US".to_owned(),
        context_title: Some("Stitch".to_owned()),
        ..Default::default()
      })
      .unwrap();
    let mut events = Vec::new();
    for chunk in pcm.chunks(2048) {
      events.extend(session.push(chunk.to_vec()));
    }
    events.extend(session.finish());
    println!("stream events: {}", events.len());
    for e in &events {
      println!("  {e:?}");
    }
    if std::env::var("STITCH_ASR_TEST_WAV").is_ok() {
      assert!(!res.text.is_empty(), "expected non-empty transcript");
    }
  }

  /// End-to-end smoke test verifying `"auto"` detects a non-installed language (e.g. Italian)
  /// and downloads its pack on demand for both `transcribe_pcm_async` and live `AsrSession`.
  #[tokio::test]
  #[ignore]
  async fn live_auto_detect_downloads_pack_on_demand() {
    let wav_path =
      std::env::var("STITCH_ASR_AUTO_WAV").expect("set STITCH_ASR_AUTO_WAV to a non-English WAV");
    let expected_lang = std::env::var("STITCH_ASR_AUTO_LANG").unwrap_or_else(|_| "it".to_owned());
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(AsrStore::new(dir.path().to_path_buf()));

    // Start with ONLY default "auto" setup (VAD + tinylid + en-ru-uk).
    store.prepare("auto", None).await.unwrap();
    assert!(!store.is_installed(&expected_lang));

    let bytes = fs::read(&wav_path).unwrap();
    let (samples, sr) = decode_wav_pcm16(&bytes).unwrap();
    let pcm = resample_linear(&samples, sr, SAMPLE_RATE);

    // 1. Offline/voice-note async path must auto-detect and download the pack on demand.
    let res = store
      .transcribe_pcm_async(&pcm, Some("auto"), Some("Stitch"), None)
      .await
      .unwrap();
    println!(
      "auto transcribe_pcm_async({}, p={:?}): {:?}",
      res.language, res.language_prob, res.text
    );
    assert_eq!(res.language, expected_lang);
    assert!(store.is_installed(&expected_lang));
    assert!(!res.text.is_empty());

    // 2. Remove the pack and verify live streaming AsrSession also downloads it in background.
    let pack = resolve_language(&expected_lang).unwrap().pack.file;
    assert!(store.remove_pack(pack).unwrap());
    assert!(!store.is_installed(&expected_lang));

    let session = store
      .start_session(SessionConfig {
        lang: "auto".to_owned(),
        fallback_lang: "en".to_owned(),
        context_title: Some("Stitch".to_owned()),
        ..Default::default()
      })
      .unwrap();
    let mut events = Vec::new();
    for chunk in pcm.chunks(2048) {
      events.extend(session.push(chunk.to_vec()));
      // Give the background download thread realistic wall-clock time as live audio arrives.
      tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    }
    // Feed brief trailing silence so background download from Hugging Face can complete and replay.
    let silence = vec![0.0f32; 2048];
    for _ in 0..180 {
      let evs = session.push(silence.clone());
      let switched = evs
        .iter()
        .any(|e| matches!(e, AsrEvent::Language { code, .. } if code == &expected_lang));
      events.extend(evs);
      if switched {
        break;
      }
      tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    events.extend(session.finish());
    println!("live auto stream events: {}", events.len());
    for e in &events {
      println!("  {e:?}");
    }
    assert!(
      events
        .iter()
        .any(|e| matches!(e, AsrEvent::Language { code, .. } if code == &expected_lang)),
      "expected AsrEvent::Language({expected_lang}) during live auto session"
    );
    assert!(store.is_installed(&expected_lang));
  }
}
