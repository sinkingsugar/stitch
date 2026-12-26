//! A chat engine: llama.cpp's server core (`server-context`) in process,
//! with no HTTP, through `adapter/engine.cpp` (design §2.36). On desktops
//! it runs in a worker process (`stitch-local`); on iOS and visionOS in
//! the app's.
//!
//! The request crosses as JSON of the adapter's own schema (built by the
//! caller: messages with text and image parts, tools, options; images as
//! bytes beside it), and comes back as typed events and a final message.
//! One chat at a time on an engine; its load and its free hold the
//! process's llama lock ([`crate::serial`]), so a fit never races the
//! embedder.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{init, sys};

/// Where a model's layers go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Layers {
  /// Fitted to the free device memory.
  #[default]
  Auto,
  /// All of them on the GPU.
  All,
  /// This many.
  Count(i32),
}

impl<'de> Deserialize<'de> for Layers {
  fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Layers, D::Error> {
    match serde_json::Value::deserialize(d)? {
      serde_json::Value::String(s) if s == "auto" => Ok(Layers::Auto),
      serde_json::Value::String(s) if s == "all" => Ok(Layers::All),
      serde_json::Value::Number(n) if n.as_i64().is_some_and(|n| (0..=100_000).contains(&n)) => {
        Ok(Layers::Count(n.as_i64().unwrap_or(0) as i32))
      }
      other => Err(serde::de::Error::custom(format!(
        "gpu_layers is `auto`, `all` or a count, not {other}"
      ))),
    }
  }
}

impl Serialize for Layers {
  fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
    match self {
      Layers::Auto => s.serialize_str("auto"),
      Layers::All => s.serialize_str("all"),
      Layers::Count(n) => s.serialize_i32(*n),
    }
  }
}

/// What to load and how (the adapter's `params_from`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Params {
  pub model: PathBuf,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub mmproj: Option<PathBuf>,
  /// The context, in tokens: also the least the fit may give.
  pub context: u32,
  pub gpu_layers: Layers,
  pub mmproj_gpu: bool,
  /// `auto`, `on` or `off`.
  pub flash_attention: String,
  pub cache_type_k: String,
  pub cache_type_v: String,
  /// Tensor placement, `<pattern>=<buffer type>` (llama.cpp's `-ot`).
  pub overrides: Vec<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub image_max_tokens: Option<i32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub template: Option<String>,
  pub batch: u32,
  pub ubatch: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub threads: Option<i32>,
  /// Fit placement and context to free device memory (when nothing is
  /// pinned).
  pub fit: bool,
  /// Device memory the fit leaves free, per device.
  pub margin_mib: u64,
  /// The server's host prompt cache (0: none).
  pub cache_ram_mib: i64,
  /// Context checkpoints kept per slot (sliding-window and recurrent
  /// models).
  pub checkpoints: i32,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub checkpoint_min_step: Option<i32>,
  pub swa_full: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub thinking: Option<bool>,
  /// Where memory is unified (Apple): what the OS says is free, in MiB;
  /// a GPU's budget is then the smaller of its own and this.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub unified_budget_mib: Option<u64>,
  /// Mobile chat: budget the rendered conversation with the loaded vocabulary.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub mobile_context: Option<u32>,
  /// Steering adapters loaded with the model, none applied until a
  /// request names one (`chat`'s `adapter`).
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub adapters: Vec<Adapter>,
  /// A draft model for speculative decoding (a DFlash GGUF): the target
  /// verifies what it drafts, so the output stays the target's.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub drafter: Option<Drafter>,
}

/// How a drafter drafts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drafter {
  pub path: PathBuf,
  /// The most tokens drafted a step (llama.cpp clamps it to the drafter's
  /// trained block).
  pub n_max: u32,
  /// Drafting stops at a token the drafter gives less than this (none:
  /// llama.cpp's 0).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub p_min: Option<f32>,
  /// `all`, or a count (0: the CPU).
  pub gpu_layers: Layers,
  /// `greedy` (the drafter's argmax, kept while the target samples the
  /// same) or `probabilistic` (sampled, verified by rejection).
  pub sampling: String,
}

/// What a steering adapter does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
  /// A LoRA (llama.cpp's adapter GGUF), at `scale`.
  Lora,
  /// A directional ablation: a control-vector GGUF (`direction.<block>`,
  /// F32) whose unit directions are projected out of the residual stream
  /// after each selected block, `h ← h − scale·(h·v̂)·v̂`.
  Ablation,
}

/// A steering adapter of a load.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adapter {
  pub name: String,
  pub kind: AdapterKind,
  pub path: PathBuf,
  pub scale: f32,
  /// Ablation: the blocks it applies after, first and last (inclusive,
  /// zero-based, as `direction.<n>` names them); all of its directions
  /// when absent.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub layers: Option<[u32; 2]>,
}

impl Params {
  /// Defaults for `model`: fitted, a 16k context, f16 cache, batches of
  /// 512, four checkpoints, no host prompt cache.
  pub fn new(model: impl Into<PathBuf>) -> Params {
    Params {
      model: model.into(),
      mmproj: None,
      context: 16384,
      gpu_layers: Layers::Auto,
      mmproj_gpu: true,
      flash_attention: "auto".into(),
      cache_type_k: "f16".into(),
      cache_type_v: "f16".into(),
      overrides: Vec::new(),
      image_max_tokens: None,
      template: None,
      batch: 512,
      ubatch: 512,
      threads: None,
      fit: true,
      margin_mib: 1536,
      cache_ram_mib: 0,
      checkpoints: 4,
      checkpoint_min_step: None,
      swa_full: false,
      thinking: None,
      unified_budget_mib: None,
      mobile_context: None,
      adapters: Vec::new(),
      drafter: None,
    }
  }
}

/// How a request turns thinking off with a chat template.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingOff {
  /// The template honours `enable_thinking = false`.
  #[default]
  Template,
  /// It takes `reasoning_effort = "none"`.
  EffortNone,
  /// Neither: the model always thinks; its lowest effort level is the
  /// least (`Info::thinking_off_effort`).
  LowestEffort,
  /// It has no way to turn thinking down.
  Never,
}

/// How a chat template (its Jinja source) turns thinking off, without a
/// model: the mode, and the level `LowestEffort` uses.
pub fn template_thinking(template: &str) -> Result<(ThinkingOff, String), String> {
  #[derive(Deserialize)]
  struct T {
    thinking_off: ThinkingOff,
    thinking_off_effort: String,
  }
  init();
  let src = CString::new(template).map_err(|_| "a NUL in the template".to_string())?;
  let mut err: *mut c_char = std::ptr::null_mut();
  // SAFETY: a C string and an out-pointer, valid for the call.
  let p = unsafe { sys::se_template_thinking(src.as_ptr(), &mut err) };
  if p.is_null() {
    return Err(take_error(err));
  }
  let t: T = serde_json::from_str(&take_error(p)).map_err(|e| e.to_string())?;
  Ok((t.thinking_off, t.thinking_off_effort))
}

/// What was loaded.
#[derive(Clone, Debug, Deserialize)]
pub struct Info {
  /// The context a request has.
  pub n_ctx: u32,
  pub n_ctx_train: u32,
  /// Whether it takes images.
  pub vision: bool,
  pub audio: bool,
  pub model: String,
  /// The chat template's capabilities (tools, thinking, effort levels).
  pub template_caps: serde_json::Value,
  /// How a request turns thinking off with this template.
  #[serde(default)]
  pub thinking_off: ThinkingOff,
  /// The effort level `ThinkingOff::LowestEffort` uses.
  #[serde(default)]
  pub thinking_off_effort: String,
  /// The width of the residual stream.
  #[serde(default)]
  pub n_embd: u32,
  /// The steering adapters loaded with it, by name.
  #[serde(default)]
  pub adapters: Vec<LoadedAdapter>,
  /// The drafter: empty when none was asked for, `on`, or why it was left
  /// out (`left out: …`).
  #[serde(default)]
  pub drafter: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LoadedAdapter {
  pub name: String,
  pub kind: AdapterKind,
}

/// What a chat streams.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
  Text(String),
  Reasoning(String),
  ToolStart {
    index: u32,
    id: String,
    name: String,
  },
  ToolArgs {
    index: u32,
    partial: String,
  },
  /// The prompt being read: tokens in all, from the cache, read so far.
  Progress {
    total: u64,
    cache: u64,
    processed: u64,
  },
}

/// A tool call of the final message.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Call {
  pub id: String,
  pub name: String,
  /// Its arguments as the model wrote them (JSON text, unchecked).
  pub arguments: String,
}

/// The final message, as the engine parsed it once the answer ended.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Message {
  pub content: String,
  pub reasoning: String,
  pub tool_calls: Vec<Call>,
  /// `stop`, `length` or `tool_calls`.
  pub finish: String,
  /// Each generated token's log-probability and the most likely ones in
  /// its place, when the request asked (`logprobs`: how many).
  #[serde(default)]
  pub logprobs: Vec<TokenLogprob>,
}

/// A generated token: its id and log-probability, and the most likely
/// tokens in its place.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct TokenLogprob {
  pub id: i32,
  pub logprob: f64,
  #[serde(default)]
  pub top: Vec<TopLogprob>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct TopLogprob {
  pub id: i32,
  pub logprob: f64,
}

/// Tokens it took.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct Usage {
  /// The whole prompt.
  pub prompt: u64,
  /// Of the prompt, reused from the cache.
  pub cached: u64,
  pub completion: u64,
  /// The server's timings (prompt and generation speeds).
  #[serde(default)]
  pub timings: serde_json::Value,
}

/// How a chat ended.
// One per request, returned once: its size does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
  Done {
    message: Message,
    usage: Usage,
  },
  /// Stopped by the caller.
  Stopped,
}

/// A loaded chat model and the server loop serving it.
pub struct Engine {
  raw: *mut sys::se_engine,
}

// SAFETY: the adapter's engine may be used from any thread, one call at a
// time (`chat` takes `&mut self`); the server's loop is its own thread.
unsafe impl Send for Engine {}

impl Drop for Engine {
  fn drop(&mut self) {
    let _serial = crate::serial();
    // SAFETY: made by se_engine_load, freed once.
    unsafe { sys::se_engine_free(self.raw) }
  }
}

fn take_error(e: *mut c_char) -> String {
  if e.is_null() {
    return "unknown error".into();
  }
  // SAFETY: the adapter returns a malloc'd NUL-terminated string.
  let s = unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned();
  unsafe { sys::se_string_free(e) };
  s
}

struct LoadCtx<'a> {
  progress: &'a mut dyn FnMut(&str, f32),
}

unsafe extern "C" fn on_progress(user: *mut c_void, stage: *const c_char, value: f32) {
  let _ = catch_unwind(AssertUnwindSafe(|| {
    // SAFETY: `user` is the LoadCtx of the se_engine_load call under way.
    let ctx = unsafe { &mut *(user as *mut LoadCtx<'_>) };
    let stage = if stage.is_null() {
      String::new()
    } else {
      unsafe { CStr::from_ptr(stage) }
        .to_string_lossy()
        .into_owned()
    };
    (ctx.progress)(&stage, value);
  }));
}

struct ChatCtx<'a> {
  on_event: &'a mut dyn FnMut(Event),
  stop: &'a dyn Fn() -> bool,
  done: Option<std::result::Result<(Message, Usage), String>>,
}

fn bytes(p: *const c_char, len: usize) -> String {
  if p.is_null() || len == 0 {
    return String::new();
  }
  // SAFETY: the adapter passes a pointer to `len` bytes, valid for the call.
  let b = unsafe { std::slice::from_raw_parts(p as *const u8, len) };
  String::from_utf8_lossy(b).into_owned()
}

unsafe extern "C" fn on_chat_event(
  user: *mut c_void,
  kind: c_int,
  index: c_int,
  a: *const c_char,
  a_len: usize,
  b: *const c_char,
  b_len: usize,
) {
  let _ = catch_unwind(AssertUnwindSafe(|| {
    // SAFETY: `user` is the ChatCtx of the se_engine_chat call under way.
    let ctx = unsafe { &mut *(user as *mut ChatCtx<'_>) };
    let index = index.max(0) as u32;
    let event = match kind as u32 {
      sys::SE_TEXT => Event::Text(bytes(a, a_len)),
      sys::SE_REASONING => Event::Reasoning(bytes(a, a_len)),
      sys::SE_TOOL_START => Event::ToolStart {
        index,
        id: bytes(a, a_len),
        name: bytes(b, b_len),
      },
      sys::SE_TOOL_ARGS => Event::ToolArgs {
        index,
        partial: bytes(a, a_len),
      },
      sys::SE_PROGRESS => {
        let v: serde_json::Value = serde_json::from_str(&bytes(a, a_len)).unwrap_or_default();
        let n = |k: &str| v.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
        Event::Progress {
          total: n("total"),
          cache: n("cache"),
          processed: n("processed"),
        }
      }
      sys::SE_DONE => {
        let message = serde_json::from_str::<Message>(&bytes(a, a_len));
        let usage = serde_json::from_str::<Usage>(&bytes(b, b_len));
        ctx.done = Some(match (message, usage) {
          (Ok(m), Ok(u)) => Ok((m, u)),
          (Err(e), _) | (_, Err(e)) => {
            Err(format!("the engine's final message did not parse: {e}"))
          }
        });
        return;
      }
      _ => return,
    };
    (ctx.on_event)(event);
  }));
}

unsafe extern "C" fn should_stop(user: *mut c_void) -> bool {
  catch_unwind(AssertUnwindSafe(|| {
    // SAFETY: as above.
    let ctx = unsafe { &*(user as *const ChatCtx<'_>) };
    (ctx.stop)()
  }))
  .unwrap_or(true)
}

impl Engine {
  /// Loads a model (seconds to minutes: run it off an async runtime's
  /// threads). `progress` hears each stage's progress.
  pub fn load(params: &Params, mut progress: impl FnMut(&str, f32)) -> Result<Engine, String> {
    init();
    let json = serde_json::to_string(params).map_err(|e| e.to_string())?;
    let json = CString::new(json).map_err(|_| "a NUL in the parameters".to_string())?;
    let mut ctx = LoadCtx {
      progress: &mut progress,
    };
    let mut err: *mut c_char = std::ptr::null_mut();
    let raw = {
      let _serial = crate::serial();
      // SAFETY: the strings and the context outlive the call.
      unsafe {
        sys::se_engine_load(
          json.as_ptr(),
          Some(on_progress),
          &mut ctx as *mut LoadCtx<'_> as *mut c_void,
          &mut err,
        )
      }
    };
    if raw.is_null() {
      return Err(take_error(err));
    }
    Ok(Engine { raw })
  }

  /// What was loaded.
  pub fn info(&self) -> Result<Info, String> {
    // SAFETY: a live engine.
    let p = unsafe { sys::se_engine_info(self.raw) };
    if p.is_null() {
      return Err("the engine said nothing of its model".into());
    }
    let s = take_error(p);
    serde_json::from_str(&s).map_err(|e| e.to_string())
  }

  /// Runs one request (`request_json` in the adapter's schema, `blobs` the
  /// images it names by index), streaming into `on_event`, until it ends
  /// or `stop` says so (polled at least once a second). An error ends this
  /// request only; the engine goes on.
  pub fn chat(
    &mut self,
    request_json: &str,
    blobs: &[&[u8]],
    mut on_event: impl FnMut(Event),
    stop: impl Fn() -> bool,
  ) -> Result<Outcome, String> {
    let json = CString::new(request_json).map_err(|_| "a NUL in the request".to_string())?;
    let ptrs: Vec<*const u8> = blobs.iter().map(|b| b.as_ptr()).collect();
    let lens: Vec<usize> = blobs.iter().map(|b| b.len()).collect();
    let mut ctx = ChatCtx {
      on_event: &mut on_event,
      stop: &stop,
      done: None,
    };
    let mut err: *mut c_char = std::ptr::null_mut();
    // SAFETY: everything passed outlives the call.
    let rc = unsafe {
      sys::se_engine_chat(
        self.raw,
        json.as_ptr(),
        ptrs.as_ptr(),
        lens.as_ptr(),
        blobs.len(),
        Some(on_chat_event),
        Some(should_stop),
        &mut ctx as *mut ChatCtx<'_> as *mut c_void,
        &mut err,
      )
    };
    match rc {
      0 => match ctx.done.take() {
        Some(Ok((message, usage))) => Ok(Outcome::Done { message, usage }),
        Some(Err(e)) => Err(e),
        None => Err("the engine ended without its final message".into()),
      },
      1 => Ok(Outcome::Stopped),
      _ => Err(take_error(err)),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The adapter's SSE reading, on its own: Ok, or why the answer is not
  /// whole.
  fn parse(text: &str, throw_at: i32) -> Result<(), String> {
    let mut err: *mut c_char = std::ptr::null_mut();
    // SAFETY: a byte slice and an out-pointer, valid for the call.
    let rc = unsafe {
      sys::se_test_parse_sse(
        text.as_ptr() as *const c_char,
        text.len(),
        throw_at,
        &mut err,
      )
    };
    if rc == 0 {
      Ok(())
    } else {
      Err(take_error(err))
    }
  }

  const WHOLE: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi \"}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c\",",
    "\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"finish_reason\":\"tool_calls\",\"delta\":{}}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\n",
    "data: [DONE]\n\n",
  );

  #[test]
  fn unified_margins_are_indexed_by_gpu_not_by_backend() {
    // The backends as ggml lists them on a Mac: the CPU, then Metal.
    let types = [
      sys::GGML_BACKEND_DEVICE_TYPE_CPU as i32,
      sys::GGML_BACKEND_DEVICE_TYPE_GPU as i32,
    ];
    let frees = [64usize << 30, 40 << 30];
    let mut out = [1usize << 30; 4];
    // SAFETY: arrays of the lengths given.
    unsafe {
      sys::se_test_unified_margins(
        1 << 30,
        30 << 30,
        types.as_ptr(),
        frees.as_ptr(),
        2,
        out.as_mut_ptr(),
        4,
      )
    };
    // The GPU is the fit's device 0: its margin grows by 10 GiB; the
    // CPU's free memory moves nothing.
    assert_eq!(out[0], 11 << 30);
    assert_eq!(&out[1..], &[1 << 30; 3]);
  }

  #[test]
  fn only_a_whole_stream_is_an_answer() {
    assert_eq!(parse(WHOLE, -1), Ok(()));
    // Cut before its end marker.
    let cut = WHOLE.replace("data: [DONE]\n\n", "");
    assert!(parse(&cut, -1).unwrap_err().contains("end marker"));
    // Cut in the middle of a chunk.
    let mid = &WHOLE[..WHOLE.len() - 20];
    assert!(parse(mid, -1).is_err());
    let half = format!("{WHOLE}data: {{\"choices\"");
    assert!(parse(&half, -1).unwrap_err().contains("middle of a chunk"));
    // No finish reason.
    let nofinish = WHOLE.replace("\"finish_reason\":\"tool_calls\",", "");
    assert!(parse(&nofinish, -1).unwrap_err().contains("finish reason"));
    // An error from the server.
    let error = format!("data: {{\"error\":{{\"message\":\"out of memory\"}}}}\n\n{WHOLE}");
    assert_eq!(parse(&error, -1), Err("out of memory".into()));
    // Not JSON.
    assert!(
      parse("data: {nope\n\ndata: [DONE]\n\n", -1)
        .unwrap_err()
        .contains("malformed")
    );
    // A tool call out of order.
    let order =
      "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":5}]}}]}\n\n";
    assert!(parse(order, -1).unwrap_err().contains("out of order"));
    // A reading that throws is an error, not a crash.
    assert_eq!(parse(WHOLE, 3), Err("a feed that throws".into()));
  }
}
