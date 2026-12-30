//! The encoder: EmbeddingGemma 2 in-process, loaded on first use. Every
//! vector it hands out is int8 round-tripped, so the values a node gates on
//! are the ones it stores and every other node folds.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use stitch_llama::{Embedder, Options};

use crate::{DOC_PREFIX, QUERY_PREFIX, pack, unpack};

/// The model files, in a node's `models/` directory.
#[derive(Clone, Debug)]
pub struct ModelFiles {
  pub model: PathBuf,
  /// The vision projector, for images.
  pub projector: Option<PathBuf>,
}

impl ModelFiles {
  pub const MODEL: &'static str = "embeddinggemma-2-Q8_0.gguf";
  pub const PROJECTOR: &'static str = "mmproj-embeddinggemma-2-Q8_0.gguf";
  /// Where they are published (ggml-org's official conversion).
  pub const SOURCE: &'static str =
    "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/main";

  /// The files in `dir`, when the model is there.
  pub fn in_dir(dir: &Path) -> Option<ModelFiles> {
    let model = dir.join(Self::MODEL);
    let projector = dir.join(Self::PROJECTOR);
    model.is_file().then(|| ModelFiles {
      model,
      projector: projector.is_file().then_some(projector),
    })
  }
}

pub struct Encoder {
  files: ModelFiles,
  images: bool,
  gpu: bool,
  context: u32,
  inner: Mutex<Option<Embedder>>,
  /// Suspended (bit 0: an app in the background, where the GPU is not
  /// allowed) and the epoch (the rest: one more at each `suspend`), in one
  /// word so a `release` meant for one suspension never frees after a
  /// resume. Read and written without `inner`'s lock.
  state: AtomicU64,
}

/// What a suspended encoder answers.
const SUSPENDED: stitch_llama::Error = stitch_llama::Error::Process("the encoder is suspended");

impl Encoder {
  /// `images`: embed images too, the vision projector (about 550 MB more
  /// memory) loaded on the first image only. `context`: the longest input,
  /// in tokens (longer is cut); the compute buffers grow with it (about
  /// 1.5 GB at 8192, 280 MB at 2048).
  pub fn new(files: ModelFiles, images: bool, gpu: bool, context: u32) -> Encoder {
    Encoder {
      files,
      images,
      gpu,
      context,
      inner: Mutex::new(None),
      state: AtomicU64::new(0),
    }
  }

  /// Suspends the encoder (every call refused until resumed) or resumes
  /// it, at once and without waiting for a call under way: an iOS app in
  /// the background may not use the GPU, and llama.cpp's Metal backend
  /// fails for good once refused. The model stays loaded: `release` with
  /// the epoch returned frees it, unless resumed since, so an app back in
  /// front within moments does not load it again.
  pub fn suspend(&self, on: bool) -> u64 {
    let mut s = self.state.load(Ordering::SeqCst);
    loop {
      let epoch = (s >> 1) + 1;
      match self.state.compare_exchange_weak(
        s,
        (epoch << 1) | u64::from(on),
        Ordering::SeqCst,
        Ordering::SeqCst,
      ) {
        Ok(_) => return epoch,
        Err(now) => s = now,
      }
    }
  }

  pub fn suspended(&self) -> bool {
    self.state.load(Ordering::SeqCst) & 1 == 1
  }

  /// Frees the loaded model: unconditionally when `epoch` is `None` (an
  /// explicit memory-pressure release), or while still suspended at `epoch`
  /// when `Some(epoch)` (a delayed background release that does nothing if
  /// the app resumed or suspended again since). Returns whether a model was
  /// loaded and freed. Waits for a call under way.
  pub fn release(&self, epoch: Option<u64>) -> bool {
    let mut guard = self.inner.lock().expect("encoder lock");
    if let Some(e) = epoch {
      let s = self.state.load(Ordering::SeqCst);
      if s & 1 == 0 || s >> 1 != e {
        return false;
      }
    }
    guard.take().is_some()
  }

  /// Whether the model is loaded, and its vision projector.
  pub fn loaded(&self) -> (bool, bool) {
    let guard = self.inner.lock().expect("encoder lock");
    (
      guard.is_some(),
      guard.as_ref().is_some_and(Embedder::has_vision),
    )
  }

  /// Whether images can be embedded.
  pub fn sees(&self) -> bool {
    self.images && self.files.projector.is_some()
  }

  /// Runs `f` on the embedder, loaded first when it is not (with the
  /// vision projector when `vision`; text needs the model alone).
  fn with<T>(
    &self,
    vision: bool,
    f: impl FnOnce(&mut Embedder) -> stitch_llama::Result<T>,
  ) -> stitch_llama::Result<T> {
    let mut guard = self.inner.lock().expect("encoder lock");
    if self.suspended() {
      return Err(SUSPENDED);
    }
    if guard.is_none() {
      *guard = Some(Embedder::load(
        &self.files.model,
        None,
        &Options {
          gpu: self.gpu,
          context: self.context,
        },
      )?);
    }
    let embedder = guard.as_mut().expect("loaded");
    if vision {
      let projector = self
        .files
        .projector
        .as_deref()
        .filter(|_| self.images)
        .ok_or(stitch_llama::Error::NoVision)?;
      embedder.load_vision(projector, self.gpu)?;
    }
    let out = f(embedder);
    // A failed computation can leave the backend failing for good (Metal's,
    // after a command buffer the OS refused): loaded again on the next use.
    if matches!(
      out,
      Err(stitch_llama::Error::Process(
        "running the model" | "encoding the image"
      ))
    ) {
      *guard = None;
    }
    out
  }

  fn round_trip(v: Vec<f32>) -> Vec<f32> {
    unpack(&pack(&v))
  }

  /// Stored content (a message), int8 round-tripped.
  pub fn document(&self, text: &str) -> stitch_llama::Result<Vec<f32>> {
    self
      .with(false, |e| e.embed(&format!("{DOC_PREFIX}{text}")))
      .map(Self::round_trip)
  }

  /// A recall cue, int8 round-tripped.
  pub fn query(&self, text: &str) -> stitch_llama::Result<Vec<f32>> {
    self
      .with(false, |e| e.embed(&format!("{QUERY_PREFIX}{text}")))
      .map(Self::round_trip)
  }

  /// An image (PNG, JPEG, GIF, BMP bytes), int8 round-tripped.
  pub fn image(&self, bytes: &[u8]) -> stitch_llama::Result<Vec<f32>> {
    if !self.sees() {
      return Err(stitch_llama::Error::NoVision);
    }
    self
      .with(true, |e| e.embed_image(bytes, None))
      .map(Self::round_trip)
  }

  /// Frees the model's memory; it loads again on the next use.
  pub fn unload(&self) {
    *self.inner.lock().expect("encoder lock") = None;
  }
}
