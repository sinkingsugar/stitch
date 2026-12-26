//! The engines behind the protocol: llama.cpp's server core
//! (`stitch_llama::engine`), and a scripted one for tests.

use serde_json::Value;

use crate::protocol::{Call, ChatRequest, Delta, FinalMessage, Usage};

/// What an engine streams while it answers.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineEvent {
  Delta(Delta),
  /// The prompt being read, 0 to 1.
  Prefill(f32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChatOutcome {
  Done(FinalMessage, Usage),
  Stopped,
}

/// What a load gave.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedInfo {
  pub n_ctx: u32,
  pub n_ctx_train: u32,
  pub vision: bool,
  pub caps: Value,
}

/// A loaded model.
pub trait ChatEngine: Send {
  fn info(&self) -> LoadedInfo;
  fn chat(
    &mut self,
    request: &ChatRequest,
    blobs: &[Vec<u8>],
    on_event: &mut dyn FnMut(EngineEvent),
    stop: &dyn Fn() -> bool,
  ) -> Result<ChatOutcome, String>;
}

/// The engines this build has, with their versions.
pub const LLAMA: &str = "llama.cpp";
pub const FAKE: &str = "fake";

/// The llama.cpp version linked: the submodule's release tag, or `git
/// describe`'s form (the last tag, commits since, the commit) when its commit
/// has none yet.
pub const LLAMA_VERSION: &str = "b13537-9-g80d05b1e6";

/// Loads `params` (the engine's own) with `engine`.
pub fn load(
  engine: &str,
  params: &Value,
  progress: &mut dyn FnMut(f32),
) -> Result<Box<dyn ChatEngine>, String> {
  match engine {
    LLAMA => {
      let mut p: stitch_llama::engine::Params = serde_json::from_value(params.clone())
        .map_err(|e| format!("the model's parameters: {e}"))?;
      if let Some(requested) = p.mobile_context {
        let fit = crate::memory::estimate(&p.model, p.mmproj.as_deref(), requested)?;
        if !fit.fits {
          return Err(format!(
            "Not enough app memory for {} tokens (need {} MiB, {} MiB available); try Auto or a smaller model",
            fit.context,
            fit.required_bytes >> 20,
            fit.available_bytes >> 20
          ));
        }
        p.context = fit.context;
        p.unified_budget_mib = Some(fit.available_bytes >> 20);
      }
      let mut stages: Vec<String> = Vec::new();
      let e = stitch_llama::engine::Engine::load(&p, |stage, v| {
        if !stages.iter().any(|s| s == stage) {
          stages.push(stage.to_owned());
        }
        progress(v);
      })?;
      let info = e.info()?;
      if info.drafter.starts_with("left out") {
        // The worker's log (its standard error) says so too.
        eprintln!("the drafter of {}: {}", p.model.display(), info.drafter);
      }
      Ok(Box::new(Llama { engine: e, info }))
    }
    FAKE if std::env::var_os("STITCH_LOCAL_FAKE_ENGINE").is_some() => {
      Ok(Box::new(Fake::new(params)?))
    }
    other => Err(format!(
      "no engine `{other}` in this build (it has `{LLAMA}`)"
    )),
  }
}

struct Llama {
  engine: stitch_llama::engine::Engine,
  info: stitch_llama::engine::Info,
}

impl ChatEngine for Llama {
  fn info(&self) -> LoadedInfo {
    LoadedInfo {
      n_ctx: self.info.n_ctx,
      n_ctx_train: self.info.n_ctx_train,
      vision: self.info.vision,
      caps: {
        // The template's own capabilities, with how a request turns
        // thinking off with it (some templates cannot: the model then
        // thinks at its least) and the adapters loaded.
        let mut caps = self.info.template_caps.clone();
        if let Value::Object(m) = &mut caps {
          m.insert(
            "thinking_off".into(),
            serde_json::to_value(&self.info.thinking_off).unwrap_or_default(),
          );
          m.insert(
            "thinking_off_effort".into(),
            Value::String(self.info.thinking_off_effort.clone()),
          );
          m.insert(
            "adapters".into(),
            Value::Array(
              self
                .info
                .adapters
                .iter()
                .map(|a| Value::String(a.name.clone()))
                .collect(),
            ),
          );
          // The drafter: "" none, "on", or why it was left out.
          m.insert("drafter".into(), Value::String(self.info.drafter.clone()));
        }
        caps
      },
    }
  }

  fn chat(
    &mut self,
    request: &ChatRequest,
    blobs: &[Vec<u8>],
    on_event: &mut dyn FnMut(EngineEvent),
    stop: &dyn Fn() -> bool,
  ) -> Result<ChatOutcome, String> {
    use stitch_llama::engine::{Event, Outcome};
    // The protocol's request is the adapter's schema (by design).
    let json = serde_json::to_string(request).map_err(|e| e.to_string())?;
    let refs: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
    let out = self.engine.chat(
      &json,
      &refs,
      |ev| {
        on_event(match ev {
          Event::Text(text) => EngineEvent::Delta(Delta::Text { text }),
          Event::Reasoning(text) => EngineEvent::Delta(Delta::Reasoning { text }),
          Event::ToolStart { index, id, name } => {
            EngineEvent::Delta(Delta::ToolStart { index, id, name })
          }
          Event::ToolArgs { index, partial } => {
            EngineEvent::Delta(Delta::ToolArgs { index, partial })
          }
          Event::Progress {
            total,
            cache,
            processed,
          } => {
            let todo = total.saturating_sub(cache).max(1);
            EngineEvent::Prefill(
              (processed.saturating_sub(cache) as f32 / todo as f32).clamp(0.0, 1.0),
            )
          }
        })
      },
      stop,
    )?;
    Ok(match out {
      Outcome::Stopped => ChatOutcome::Stopped,
      Outcome::Done { message, usage } => ChatOutcome::Done(
        FinalMessage {
          content: message.content,
          reasoning: message.reasoning,
          tool_calls: message
            .tool_calls
            .into_iter()
            .map(|c| Call {
              id: c.id,
              name: c.name,
              arguments: c.arguments,
            })
            .collect(),
          finish: message.finish,
        },
        Usage {
          prompt: usage.prompt,
          cached: usage.cached,
          completion: usage.completion,
          timings: usage.timings,
        },
      ),
    })
  }
}

/// A scripted engine, for tests of the worker, its manager and the
/// provider (enabled by `STITCH_LOCAL_FAKE_ENGINE`). It answers `reply`,
/// calls `tool` when the last message says "tool", aborts the process
/// when it says "crash", streams slowly when it says "slow", and reads
/// its prompt for 3 s without heeding a cancel when it says "stubborn"
/// (a long prefill). Its params: `pid_file` (its process's ID written
/// there at load), `abort_at_exit` (the process aborts at `exit()` while
/// an engine is alive, as ggml's Metal device does from its static
/// destructor).
struct Fake {
  reply: String,
  n_ctx: u32,
  tag: Option<String>,
}

/// Fake engines alive and the most alive at once, by their `tag` param
/// (tests of the in-process engine: one model in memory at a time).
fn fake_counts() -> &'static std::sync::Mutex<std::collections::HashMap<String, (usize, usize)>> {
  static C: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, (usize, usize)>>,
  > = std::sync::OnceLock::new();
  C.get_or_init(Default::default)
}

/// The most fake engines of `tag` that were alive at once in this process.
pub fn fake_most_alive(tag: &str) -> usize {
  fake_counts()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .get(tag)
    .map_or(0, |c| c.1)
}

/// Fake engines alive in this process.
static FAKE_ALIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Registered by `abort_at_exit`: what ggml's Metal device does when the
/// process exits with its buffers still in use.
extern "C" fn fake_abort_if_alive() {
  if FAKE_ALIVE.load(std::sync::atomic::Ordering::SeqCst) > 0 {
    eprintln!("fake engine: alive at exit, aborting");
    std::process::abort();
  }
}

/// Before the scripted crash, which is on purpose: no core dump of it (on
/// Linux; systemd-coredump would keep one of each test's, listed as if the
/// node had crashed). It still dies of SIGABRT. Never for a real crash, nor
/// for `fake_abort_if_alive`, which only a fault in the worker's exit runs.
fn no_core_dump() {
  // SAFETY: sets a flag of this process, which is about to end.
  #[cfg(target_os = "linux")]
  #[allow(unsafe_code)]
  unsafe {
    libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong, 0, 0, 0);
  }
}

impl Drop for Fake {
  fn drop(&mut self) {
    FAKE_ALIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    if let Some(t) = &self.tag {
      let mut c = fake_counts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      if let Some(e) = c.get_mut(t) {
        e.0 -= 1;
      }
    }
  }
}

impl Fake {
  fn new(params: &Value) -> Result<Fake, String> {
    if params.get("fail").is_some() {
      return Err("the fake engine was told to fail its load".into());
    }
    // Counted from the start of its load (a model takes its memory while
    // it loads).
    let tag = params.get("tag").and_then(Value::as_str).map(str::to_owned);
    if let Some(t) = &tag {
      let mut c = fake_counts()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      let e = c.entry(t.clone()).or_default();
      e.0 += 1;
      e.1 = e.1.max(e.0);
    }
    if let Some(ms) = params.get("load_ms").and_then(Value::as_u64) {
      std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    if let Some(p) = params.get("pid_file").and_then(Value::as_str) {
      let _ = std::fs::write(p, std::process::id().to_string());
    }
    if params.get("abort_at_exit").is_some() {
      static ONCE: std::sync::Once = std::sync::Once::new();
      // SAFETY: registers a plain function with no preconditions.
      #[allow(unsafe_code)]
      ONCE.call_once(|| unsafe {
        libc::atexit(fake_abort_if_alive);
      });
    }
    FAKE_ALIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(Fake {
      tag,
      reply: params
        .get("reply")
        .and_then(Value::as_str)
        .unwrap_or("hello")
        .to_owned(),
      n_ctx: params.get("n_ctx").and_then(Value::as_u64).unwrap_or(4096) as u32,
    })
  }
}

impl ChatEngine for Fake {
  fn info(&self) -> LoadedInfo {
    LoadedInfo {
      n_ctx: self.n_ctx,
      n_ctx_train: self.n_ctx,
      vision: false,
      caps: Value::Null,
    }
  }

  fn chat(
    &mut self,
    request: &ChatRequest,
    blobs: &[Vec<u8>],
    on_event: &mut dyn FnMut(EngineEvent),
    stop: &dyn Fn() -> bool,
  ) -> Result<ChatOutcome, String> {
    let last: String = request
      .messages
      .last()
      .map(|m| {
        m.content
          .iter()
          .filter_map(|p| match p {
            crate::protocol::Part::Text { text } => Some(text.as_str()),
            _ => None,
          })
          .collect()
      })
      .unwrap_or_default();
    if last.contains("crash") {
      no_core_dump();
      std::process::abort();
    }
    if last.contains("stubborn") {
      for i in 0..30 {
        on_event(EngineEvent::Prefill(i as f32 / 30.0));
        std::thread::sleep(std::time::Duration::from_millis(100));
      }
    }
    on_event(EngineEvent::Prefill(1.0));
    if last.contains("tool") {
      on_event(EngineEvent::Delta(Delta::ToolStart {
        index: 0,
        id: "call_0".into(),
        name: "echo".into(),
      }));
      on_event(EngineEvent::Delta(Delta::ToolArgs {
        index: 0,
        partial: "{\"text\":\"hi\"}".into(),
      }));
      return Ok(ChatOutcome::Done(
        FinalMessage {
          tool_calls: vec![Call {
            id: "call_0".into(),
            name: "echo".into(),
            arguments: "{\"text\":\"hi\"}".into(),
          }],
          finish: "tool_calls".into(),
          ..FinalMessage::default()
        },
        Usage {
          prompt: 10,
          completion: 5,
          ..Usage::default()
        },
      ));
    }
    let slow = last.contains("slow");
    let reply = format!("{} ({} images)", self.reply, blobs.len());
    for word in reply.split_inclusive(' ') {
      if stop() {
        return Ok(ChatOutcome::Stopped);
      }
      if slow {
        std::thread::sleep(std::time::Duration::from_millis(200));
      }
      on_event(EngineEvent::Delta(Delta::Text {
        text: word.to_owned(),
      }));
    }
    Ok(ChatOutcome::Done(
      FinalMessage {
        content: reply,
        finish: "stop".into(),
        ..FinalMessage::default()
      },
      Usage {
        prompt: 10,
        completion: 3,
        ..Usage::default()
      },
    ))
  }
}
