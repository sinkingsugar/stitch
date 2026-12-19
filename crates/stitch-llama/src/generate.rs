//! Text generation with a causal GGUF model (a small chat model run in
//! process): a prompt in, the model's continuation out, until an
//! end-of-generation token, a stop string or a token limit. No chat
//! template is applied here: the caller writes the prompt whole, in the
//! model's own format.

use std::path::Path;
use std::ptr;

use crate::{Error, Result, cstring, init, sys, threads};

/// What to load.
#[derive(Clone, Debug)]
pub struct GenerateOptions {
  /// The context, in tokens: the prompt and what is generated together.
  pub context: u32,
  /// Offload the model to the GPU where there is one (CUDA, Metal).
  pub gpu: bool,
  /// 0 samples greedily (the same answer each time); above, with `seed`.
  pub temperature: f32,
  pub seed: u32,
}

impl Default for GenerateOptions {
  fn default() -> GenerateOptions {
    GenerateOptions {
      context: 8192,
      gpu: true,
      temperature: 0.0,
      seed: 0,
    }
  }
}

/// Why a generation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
  /// The model ended it (an end-of-generation token).
  Done,
  /// A stop string came (left out of the text).
  Stop,
  /// The token limit, or the context, was reached.
  Length,
}

/// A generation: its text and how many tokens it took.
#[derive(Clone, Debug)]
pub struct Generated {
  pub text: String,
  pub prompt_tokens: u64,
  pub completion_tokens: u64,
  pub ended: Ended,
}

/// A causal model and its context. `Send`, not `Sync`: one generation at
/// a time.
pub struct Generator {
  model: *mut sys::llama_model,
  ctx: *mut sys::llama_context,
  sampler: *mut sys::llama_sampler,
  n_ctx: usize,
  n_batch: usize,
}

// SAFETY: the pointers are owned by this value and used through `&mut self`
// only.
unsafe impl Send for Generator {}

impl std::fmt::Debug for Generator {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Generator")
      .field("context", &self.n_ctx)
      .finish()
  }
}

impl Drop for Generator {
  fn drop(&mut self) {
    let _serial = crate::serial();
    unsafe {
      if !self.sampler.is_null() {
        sys::llama_sampler_free(self.sampler);
      }
      if !self.ctx.is_null() {
        sys::llama_free(self.ctx);
      }
      if !self.model.is_null() {
        sys::llama_model_free(self.model);
      }
    }
  }
}

impl Generator {
  /// Loads a causal model from a GGUF file.
  pub fn load(model: &Path, opts: &GenerateOptions) -> Result<Generator> {
    init();
    let path = cstring(model)?;
    // Released before `out` can drop (its Drop takes it).
    let serial = crate::serial();
    unsafe {
      let mut mp = sys::llama_model_default_params();
      if !opts.gpu {
        mp.n_gpu_layers = 0;
      }
      let m = sys::llama_model_load_from_file(path.as_ptr(), mp);
      if m.is_null() {
        return Err(Error::Load(model.display().to_string()));
      }
      let mut out = Generator {
        model: m,
        ctx: ptr::null_mut(),
        sampler: ptr::null_mut(),
        n_ctx: opts.context as usize,
        n_batch: 512,
      };
      let mut cp = sys::llama_context_default_params();
      cp.n_ctx = opts.context;
      cp.n_batch = out.n_batch as u32;
      cp.n_seq_max = 1;
      let threads = threads();
      cp.n_threads = threads;
      cp.n_threads_batch = threads;
      out.ctx = sys::llama_init_from_model(m, cp);
      drop(serial);
      if out.ctx.is_null() {
        return Err(Error::Load(format!("a context for {}", model.display())));
      }
      let chain = sys::llama_sampler_chain_init(sys::llama_sampler_chain_default_params());
      if opts.temperature <= 0.0 {
        sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_greedy());
      } else {
        sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_top_k(40));
        sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_top_p(0.95, 1));
        sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_temp(opts.temperature));
        sys::llama_sampler_chain_add(chain, sys::llama_sampler_init_dist(opts.seed));
      }
      out.sampler = chain;
      Ok(out)
    }
  }

  /// The context, in tokens.
  pub fn context(&self) -> usize {
    self.n_ctx
  }

  /// The prompt's tokens; the model's special tokens (`<|im_start|>`) are
  /// read as such.
  pub fn tokenize(&self, text: &str) -> Result<Vec<sys::llama_token>> {
    unsafe {
      let vocab = sys::llama_model_get_vocab(self.model);
      let mut tokens = vec![0 as sys::llama_token; text.len() + 8];
      let mut n = sys::llama_tokenize(
        vocab,
        text.as_ptr().cast(),
        text.len() as i32,
        tokens.as_mut_ptr(),
        tokens.len() as i32,
        false,
        true,
      );
      if n < 0 {
        tokens.resize((-n) as usize, 0);
        n = sys::llama_tokenize(
          vocab,
          text.as_ptr().cast(),
          text.len() as i32,
          tokens.as_mut_ptr(),
          tokens.len() as i32,
          false,
          true,
        );
      }
      if n < 0 {
        return Err(Error::Tokenize);
      }
      tokens.truncate(n as usize);
      Ok(tokens)
    }
  }

  fn piece(&self, token: sys::llama_token) -> Vec<u8> {
    unsafe {
      let vocab = sys::llama_model_get_vocab(self.model);
      let mut buf = vec![0u8; 64];
      let mut n = sys::llama_token_to_piece(
        vocab,
        token,
        buf.as_mut_ptr().cast(),
        buf.len() as i32,
        0,
        true,
      );
      if n < 0 {
        buf.resize((-n) as usize, 0);
        n = sys::llama_token_to_piece(
          vocab,
          token,
          buf.as_mut_ptr().cast(),
          buf.len() as i32,
          0,
          true,
        );
      }
      buf.truncate(n.max(0) as usize);
      buf
    }
  }

  /// Generates from `prompt` (the whole conversation, in the model's
  /// format), at most `max_tokens`, stopping at the first of `stop`.
  pub fn generate(&mut self, prompt: &str, max_tokens: u32, stop: &[&str]) -> Result<Generated> {
    let mut tokens = self.tokenize(prompt)?;
    if tokens.is_empty() {
      return Err(Error::Empty);
    }
    if tokens.len() >= self.n_ctx {
      return Err(Error::Process("the prompt is longer than the context"));
    }
    let prompt_tokens = tokens.len() as u64;
    unsafe {
      let mem = sys::llama_get_memory(self.ctx);
      if !mem.is_null() {
        sys::llama_memory_clear(mem, true);
      }
      sys::llama_sampler_reset(self.sampler);
      for chunk in tokens.chunks_mut(self.n_batch) {
        let batch = sys::llama_batch_get_one(chunk.as_mut_ptr(), chunk.len() as i32);
        if sys::llama_decode(self.ctx, batch) != 0 {
          return Err(Error::Process("reading the prompt"));
        }
      }
      let vocab = sys::llama_model_get_vocab(self.model);
      let mut bytes: Vec<u8> = Vec::new();
      let mut completion = 0u64;
      let mut used = tokens.len();
      let ended = loop {
        if completion >= u64::from(max_tokens) || used >= self.n_ctx {
          break Ended::Length;
        }
        let mut tok = sys::llama_sampler_sample(self.sampler, self.ctx, -1);
        completion += 1;
        if sys::llama_vocab_is_eog(vocab, tok) {
          break Ended::Done;
        }
        bytes.extend(self.piece(tok));
        let text = String::from_utf8_lossy(&bytes);
        if let Some(at) = stop.iter().filter_map(|s| text.find(s)).min() {
          bytes.truncate(at);
          break Ended::Stop;
        }
        let batch = sys::llama_batch_get_one(&mut tok, 1);
        if sys::llama_decode(self.ctx, batch) != 0 {
          return Err(Error::Process("generating"));
        }
        used += 1;
      };
      Ok(Generated {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        prompt_tokens,
        completion_tokens: completion,
        ended,
      })
    }
  }
}
