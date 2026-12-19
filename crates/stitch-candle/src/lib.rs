//! Spike: EmbeddingGemma 2 in pure Rust with candle, from the same Q8_0
//! GGUF files `stitch-llama` loads through llama.cpp (the text model
//! `embeddinggemma-2-Q8_0.gguf`, the projector
//! `mmproj-embeddinggemma-2-Q8_0.gguf`).
//!
//! A port of llama.cpp's `gemma-embedding2` graph (src/models/
//! gemma-embedding2.cpp), the `gemma4v` vision tower and the `gemma4a` audio
//! Conformer (tools/mtmd/models), with their preprocessing.

pub mod audio;
mod gguf;
mod nn;
pub mod text;
pub mod tokenizer;
pub mod vision;

use std::path::Path;

use candle_core::{Device, Tensor};

pub use gguf::Weights;
pub use text::TextModel;
pub use tokenizer::Tokenizer;
pub use vision::{IMAGE_MAX_TOKENS, IMAGE_SIDE, VisionModel};

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("could not load {0}")]
  Load(String),
  #[error("the text is empty")]
  Empty,
  #[error("this embedder has no vision projector")]
  NoVision,
  #[error("this embedder has no audio encoder")]
  NoAudio,
  #[error("the image could not be read")]
  Image,
  #[error("the audio could not be read: {0}")]
  Audio(String),
  #[error("the input takes more than the context")]
  TooLong,
  #[error("candle: {0}")]
  Candle(#[from] candle_core::Error),
  #[error("io: {0}")]
  Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// What to load.
#[derive(Clone, Debug)]
pub struct Options {
  /// Longest input, in tokens (EmbeddingGemma 2 takes 8192).
  pub context: usize,
  pub device: Device,
  pub weights: Weights,
}

impl Default for Options {
  fn default() -> Options {
    Options {
      context: 8192,
      device: Device::Cpu,
      weights: Weights::F32,
    }
  }
}

/// What a sequence is made of: text tokens, or rows of embeddings a
/// projector made (an image's or a clip's), in the text model's input space.
pub enum Input<'a> {
  Tokens(&'a [u32]),
  Embeddings(&'a Tensor),
}

pub struct Embedder {
  pub text: TextModel,
  pub tokenizer: Tokenizer,
  vision: Option<VisionModel>,
  audio: Option<audio::AudioModel>,
  context: usize,
  device: Device,
  weights: Weights,
}

impl Embedder {
  pub fn load(model: &Path, projector: Option<&Path>, opts: &Options) -> Result<Embedder> {
    let (content, mut file) = gguf::open(model)?;
    let tokenizer = Tokenizer::from_gguf(&content)?;
    let text = TextModel::load(&content, &mut file, &opts.device, opts.weights)?;
    let mut out = Embedder {
      text,
      tokenizer,
      vision: None,
      audio: None,
      context: opts.context,
      device: opts.device.clone(),
      weights: opts.weights,
    };
    if let Some(p) = projector {
      out.load_vision(p)?;
    }
    Ok(out)
  }

  /// Loads the vision tower (no-op when loaded).
  pub fn load_vision(&mut self, projector: &Path) -> Result<()> {
    if self.vision.is_none() {
      let (content, mut file) = gguf::open(projector)?;
      self.vision = Some(VisionModel::load(
        &content,
        &mut file,
        &self.device,
        self.weights,
      )?);
    }
    Ok(())
  }

  /// Loads the audio encoder (no-op when loaded).
  pub fn load_audio(&mut self, projector: &Path) -> Result<()> {
    if self.audio.is_none() {
      let (content, mut file) = gguf::open(projector)?;
      self.audio = Some(audio::AudioModel::load(
        &content,
        &mut file,
        &self.device,
        self.weights,
      )?);
    }
    Ok(())
  }

  pub fn has_vision(&self) -> bool {
    self.vision.is_some()
  }

  pub fn dimensions(&self) -> usize {
    self.text.n_embd_out
  }

  pub fn device(&self) -> &Device {
    &self.device
  }

  pub fn tokenize(&self, text: &str) -> Vec<u32> {
    self.tokenizer.encode(text, true)
  }

  /// One text's embedding, unit length. Text past the context is cut.
  pub fn embed(&self, text: &str) -> Result<Vec<f32>> {
    if text.trim().is_empty() {
      return Err(Error::Empty);
    }
    let mut tokens = self.tokenize(text);
    tokens.truncate(self.context);
    self.text.embed(&[Input::Tokens(&tokens)])
  }

  /// An image's embedding (PNG, JPEG, BMP, GIF bytes), with optional
  /// caption, as `stitch-llama` builds it: `<bos><|image>` image rows
  /// `<image|>` (` caption`) `<eos>`.
  pub fn embed_image(&self, image: &[u8], caption: Option<&str>) -> Result<Vec<f32>> {
    let vision = self.vision.as_ref().ok_or(Error::NoVision)?;
    let rgb = vision::fit_image(image).ok_or(Error::Image)?;
    let rows = vision.encode(&rgb)?;
    self.embed_media(&rows, "<|image>", "<image|>", caption)
  }

  /// A clip's embedding (mono samples at 16 kHz), with optional caption:
  /// `<bos><|audio>` audio rows `<audio|>` (` caption`) `<eos>`.
  pub fn embed_audio(&self, samples: &[f32], caption: Option<&str>) -> Result<Vec<f32>> {
    let audio = self.audio.as_ref().ok_or(Error::NoAudio)?;
    let rows = audio.encode(samples)?;
    self.embed_media(&rows, "<|audio>", "<audio|>", caption)
  }

  /// The projector's rows for an image, before the text model.
  pub fn image_rows(&self, image: &[u8]) -> Result<Tensor> {
    let vision = self.vision.as_ref().ok_or(Error::NoVision)?;
    let rgb = vision::fit_image(image).ok_or(Error::Image)?;
    vision.encode(&rgb)
  }

  fn embed_media(
    &self,
    rows: &Tensor,
    beg: &str,
    end: &str,
    caption: Option<&str>,
  ) -> Result<Vec<f32>> {
    let tok = |s: &str| {
      self
        .tokenizer
        .token_id(s)
        .ok_or_else(|| Error::Load(format!("no {s} token")))
    };
    let head = vec![self.tokenizer.bos(), tok(beg)?];
    let mut tail = vec![tok(end)?];
    if let Some(c) = caption {
      self.tokenizer.encode_into(&format!(" {c}"), &mut tail);
    }
    tail.push(self.tokenizer.eos());
    if head.len() + rows.dim(0)? + tail.len() > self.context {
      return Err(Error::TooLong);
    }
    self.text.embed(&[
      Input::Tokens(&head),
      Input::Embeddings(rows),
      Input::Tokens(&tail),
    ])
  }
}

/// Scales `v` to unit length.
pub fn normalize(v: &mut [f32]) {
  let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
  if norm > 0.0 {
    v.iter_mut().for_each(|x| *x /= norm);
  }
}

/// Cosine similarity of unit vectors.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
  a.iter().zip(b).map(|(x, y)| x * y).sum()
}
