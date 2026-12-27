//! Local chat models (design §2.36): the built-in provider `local`,
//! models `local/<name>` by their manifests (`<data>/local/<name>.toml`),
//! served by one engine the node's manager starts when a turn needs it (a
//! worker process, `stitch internal local-worker`, on desktops; a thread
//! of the app on iOS and visionOS) and ends when idle.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use stitch_local::protocol::{self as lp, ChatRequest, Delta};
use stitch_local::{LocalError, Manager, Manifest, Platform, Priority, Update};
use stitch_providers::{
  BoxFuture, Content, Event, External, Native, Provider, Request, Response, Role, StopReason,
};

/// The provider's kind and built-in name.
pub const KIND: &str = "local";

/// The longest side an image is sent at, and how many a request sends.
const MAX_IMAGE_SIDE: u32 = 2048;
const MAX_IMAGES: usize = 8;

/// How long an idle engine stays (`[local] idle_secs`).
pub const DEFAULT_IDLE: Duration = Duration::from_secs(300);

tokio::task_local! {
  /// Set for a turn's model calls: only a turn may load a model, a
  /// conversation's before a detached thread's.
  static TURN: Priority;
}

/// Runs `f` as a turn's work.
pub async fn in_turn<F: std::future::Future>(p: Priority, f: F) -> F::Output {
  TURN.scope(p, f).await
}

fn turn() -> Option<Priority> {
  TURN.try_with(|p| *p).ok()
}

/// The managers, one per data directory (one in a node's process; tests
/// run several nodes).
fn managers() -> &'static Mutex<HashMap<PathBuf, Arc<Manager>>> {
  static M: OnceLock<Mutex<HashMap<PathBuf, Arc<Manager>>>> = OnceLock::new();
  M.get_or_init(Default::default)
}

/// The engine's connection: a worker process on desktops (this binary,
/// or `STITCH_LOCAL_WORKER`'s program for tests), a thread on iOS and
/// visionOS.
fn spawner(data: &Path) -> stitch_local::manager::Spawner {
  let log = stitch_local::manifest::dir(data).join("worker.log");
  Arc::new(move || {
    if !stitch_shell::CAN_SPAWN {
      return stitch_local::Conn::in_process();
    }
    let (program, args): (PathBuf, Vec<std::ffi::OsString>) =
      match std::env::var_os("STITCH_LOCAL_WORKER") {
        Some(p) => (PathBuf::from(p), Vec::new()),
        None => (
          std::env::current_exe()?,
          vec!["internal".into(), "local-worker".into()],
        ),
      };
    stitch_local::Conn::process(&program, &args, &log)
  })
}

/// Whether the app is in the foreground (always, off iOS and visionOS):
/// kept here so a manager made later (its first request) starts refusing
/// when the app already left.
static FOREGROUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// The node of `data` stops: its engine ends cleanly (so a load under
/// way is not counted as a crash at the next start). Nothing is made
/// when it never had one.
pub async fn shutdown(data: &Path) {
  let m = managers()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .get(data)
    .cloned();
  if let Some(m) = m {
    m.unload().await;
  }
}

/// This data directory's manager (made on first use: nothing starts).
pub fn manager(data: &Path) -> Arc<Manager> {
  let mut m = managers()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  m.entry(data.to_owned())
    .or_insert_with(|| {
      let made = Manager::new(
        spawner(data),
        &stitch_local::manifest::dir(data),
        idle(data),
      );
      made.set_admitted(FOREGROUND.load(std::sync::atomic::Ordering::SeqCst));
      made
    })
    .clone()
}

fn idle(data: &Path) -> Duration {
  crate::config::Config::load(data)
    .ok()
    .and_then(|c| c.local)
    .and_then(|l| l.idle_secs)
    .map_or(DEFAULT_IDLE, Duration::from_secs)
}

/// A turn on a local model ended: with `idle_secs = 0`, its engine ends
/// now.
pub async fn turn_ended() {
  let all: Vec<Arc<Manager>> = managers()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .values()
    .cloned()
    .collect();
  for m in all {
    m.release_if_idle_zero().await;
  }
}

/// The app's foreground (iOS, visionOS): leaving it stops and ends the
/// engine and refuses requests until it is back.
pub async fn set_foreground(on: bool) {
  FOREGROUND.store(on, std::sync::atomic::Ordering::SeqCst);
  let all: Vec<Arc<Manager>> = managers()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .values()
    .cloned()
    .collect();
  for m in all {
    m.set_foreground(on).await;
  }
}

/// Frees what local models hold (the system asks for memory).
pub async fn release() {
  let all: Vec<Arc<Manager>> = managers()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .values()
    .cloned()
    .collect();
  for m in all {
    m.unload().await;
  }
}

/// Where downloaded model files go.
pub fn files_dir(data: &Path) -> PathBuf {
  stitch_local::manifest::dir(data).join("files")
}

/// Where `url`'s file goes: `<data>/local/files/<hash of the URL>/<name>`,
/// so two models' files of one name (`mmproj-F16.gguf`) never meet, and a
/// partial download resumes only from its own URL.
pub fn download_path(data: &Path, url: &str, name: &str) -> PathBuf {
  use sha2::Digest;
  let h = sha2::Sha256::digest(url.as_bytes());
  let hex: String = h[..8].iter().map(|b| format!("{b:02x}")).collect();
  files_dir(data).join(hex).join(name)
}

/// Downloads `url` (`https` only) into `<data>/local/files/`, resuming a
/// partial file, checking its SHA-256 where the host gives it (Hugging
/// Face's `x-linked-etag` for large files), and renaming it whole only at
/// the end; the file. `progress(got, total)`.
pub async fn download(
  data: &Path,
  url: &str,
  mut progress: impl FnMut(u64, u64),
) -> crate::Result<PathBuf> {
  use sha2::Digest;
  use std::io::{Read, Write};
  let cfg = |m: String| crate::Error::Config(m);
  if !url.starts_with("https://") {
    return Err(cfg(format!("{url}: a model is downloaded over https only")));
  }
  let name = url
    .split(['?', '#'])
    .next()
    .and_then(|u| u.rsplit('/').next())
    .filter(|n| {
      n.ends_with(".gguf") && stitch_local::manifest::valid_name(n.trim_end_matches(".gguf"))
    })
    .ok_or_else(|| cfg(format!("{url}: its file name is not a `.gguf` name")))?
    .to_owned();
  let path = download_path(data, url, &name);
  let dir = path.parent().expect("a directory").to_owned();
  std::fs::create_dir_all(&dir).map_err(crate::Error::io(dir.display()))?;
  if path.is_file() {
    return Ok(path);
  }
  let partial = dir.join(format!("{name}.partial"));
  let have = std::fs::metadata(&partial).map_or(0, |m| m.len());
  let http = crate::web::http_client();
  let mut req = http.get(url);
  if have > 0 {
    req = req.header("Range", format!("bytes={have}-"));
  }
  let mut response = req
    .send()
    .await
    .and_then(reqwest::Response::error_for_status)
    .map_err(|e| cfg(format!("{url}: {e}")))?;
  let resumed = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
  let sha = response
    .headers()
    .get("x-linked-etag")
    .and_then(|v| v.to_str().ok())
    .map(|v| v.trim_matches('"').to_ascii_lowercase())
    .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()));
  let total = response.content_length().unwrap_or(0) + if resumed { have } else { 0 };
  let mut file = std::fs::OpenOptions::new()
    .create(true)
    .append(resumed)
    .write(true)
    .truncate(!resumed)
    .open(&partial)
    .map_err(crate::Error::io(partial.display()))?;
  let mut got = if resumed { have } else { 0 };
  while let Some(chunk) = response
    .chunk()
    .await
    .map_err(|e| cfg(format!("{url}: {e}")))?
  {
    file
      .write_all(&chunk)
      .map_err(crate::Error::io(partial.display()))?;
    got += chunk.len() as u64;
    progress(got, total);
  }
  drop(file);
  if total > 0 && got != total {
    return Err(cfg(format!(
      "{url}: {got} of {total} bytes came; run it again to resume"
    )));
  }
  if let Some(want) = sha {
    // Gigabytes hashed off the async runtime's threads.
    let file = partial.clone();
    let got = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
      let mut h = sha2::Sha256::new();
      let mut f = std::fs::File::open(&file)?;
      let mut buf = vec![0u8; 1 << 20];
      loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
          break;
        }
        h.update(&buf[..n]);
      }
      Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
    })
    .await
    .map_err(|e| cfg(e.to_string()))?
    .map_err(crate::Error::io(partial.display()))?;
    if got != want {
      let _ = std::fs::remove_file(&partial);
      return Err(cfg(format!(
        "{url}: its SHA-256 is {got}, the host said {want}"
      )));
    }
  }
  std::fs::rename(&partial, &path).map_err(crate::Error::io(path.display()))?;
  Ok(path)
}

/// The provider for a data directory; `effort` the thread's.
pub fn provider(data: &Path, effort: Option<String>) -> Provider {
  Provider::External(Arc::new(Local {
    data: data.to_owned(),
    effort: effort.filter(|e| !e.is_empty()),
  }))
}

#[derive(Debug)]
struct Local {
  data: PathBuf,
  effort: Option<String>,
}

fn err(message: impl Into<String>) -> stitch_providers::Error {
  stitch_providers::Error::Protocol {
    provider: KIND,
    message: message.into(),
  }
}

impl External for Local {
  fn kind(&self) -> &'static str {
    KIND
  }

  fn label(&self) -> String {
    "Local model (on this node)".into()
  }

  fn is_subscription(&self) -> bool {
    false
  }

  fn has_key(&self) -> bool {
    !Manifest::names(&self.data).is_empty()
  }

  fn models(&self) -> BoxFuture<'_, stitch_providers::Result<Vec<String>>> {
    // Manifests only: listing never loads a model. Each model, then its
    // variants with a steering adapter (`<name>+<adapter>`).
    let names = Manifest::names(&self.data)
      .into_iter()
      .filter_map(|n| Manifest::read(&self.data, &n).ok().map(|m| m.variants(&n)))
      .flatten()
      .collect();
    Box::pin(async move { Ok(names) })
  }

  fn context_window<'a>(
    &'a self,
    model: &'a str,
  ) -> BoxFuture<'a, stitch_providers::Result<Option<u64>>> {
    // The window guaranteed: the manifest's within the model's, from its
    // header, without loading it.
    let (model, _) = stitch_local::manifest::split_variant(model);
    let w = Manifest::read(&self.data, model).ok().map(|m| {
      if Platform::HERE == Platform::Mobile
        && let Ok(fit) =
          stitch_local::memory::estimate(&m.model, m.mmproj.as_deref(), m.context.unwrap_or(0))
      {
        return fit.context.into();
      }
      let header = m.header().ok();
      u64::from(m.context_window(header.as_ref()))
    });
    Box::pin(async move { Ok(w) })
  }

  fn stream<'a>(
    &'a self,
    request: &'a Request,
    on_event: &'a mut (dyn FnMut(Event) + Send),
  ) -> BoxFuture<'a, stitch_providers::Result<Response>> {
    Box::pin(async move {
      // `<name>+<adapter>`: the model's engine, with that steering
      // adapter for this request (the same load as `<name>`'s).
      let (name, adapter) = stitch_local::manifest::split_variant(&request.model);
      let manifest = Manifest::read(&self.data, name).map_err(err)?;
      if let Some(a) = adapter
        && !manifest.has_adapter(a)
      {
        return Err(err(format!("local/{name} has no adapter `{a}`")));
      }
      let spec = manifest.spec(name, Platform::HERE).map_err(err)?;
      // Images bounded before the engine decodes them: scaled to 2048 px
      // on the long side at most (the projector's `image_max_tokens`
      // sizes them from there), the latest 8 sent.
      let media = manifest.modalities(Platform::HERE).map_err(err)?;
      let mut bounded = request.clone();
      if crate::mobile::small(KIND) {
        crate::mobile::compact(
          &mut bounded,
          manifest.context_window(Some(&manifest.header().map_err(err)?)),
          media,
        )
        .map_err(err)?;
      }
      crate::images::clamp(&mut bounded.messages, MAX_IMAGE_SIDE);
      let (mut chat, blobs) = tokio::task::spawn_blocking(move || chat_request(&bounded, media))
        .await
        .map_err(|e| err(e.to_string()))?
        .map_err(err)?;
      chat.reasoning_effort = self.effort.clone();
      if crate::mobile::small(KIND) || self.effort.as_deref() == Some("none") {
        chat.thinking = Some(false);
      }
      if let Some(s) = &manifest.sampling {
        chat.sampling = s.clone();
      }
      chat.adapter = adapter.map(str::to_owned);
      let turn = turn();
      if turn.is_none() {
        bound_background(&mut chat);
      }
      let manager = manager(&self.data);
      let answer = manager
        .chat(
          &spec,
          chat,
          blobs,
          turn.unwrap_or(Priority::Background),
          turn.is_some(),
          &mut |u| match u {
            Update::Status(s) => on_event(Event::Status(s)),
            Update::Delta(Delta::Text { text }) => on_event(Event::Text(text)),
            Update::Delta(Delta::Reasoning { text }) => on_event(Event::Thinking(text)),
            Update::Delta(Delta::ToolStart { id, name, .. }) => {
              on_event(Event::ToolCallStart { id, name })
            }
            // The final message's calls are what runs; the pieces are
            // shown only.
            Update::Delta(Delta::ToolArgs { .. }) => {}
          },
        )
        .await
        .map_err(|e| match e {
          LocalError::Request(m) => err(format!("local model `{}`: {m}", request.model)),
          other => err(other.to_string()),
        })?;
      Ok(response(request, answer))
    })
  }
}

/// The most a background call (a title, a digest, a gist: outside a
/// turn) generates on a local model, which reads at tens of tokens a
/// second where a hosted one reads at hundreds.
pub const BACKGROUND_MAX_TOKENS: u32 = 1024;

/// A background call on a local model: no thinking, and a tight
/// `max_tokens`. (It also gives way to an interactive request, and never
/// loads a model: the manager's.)
fn bound_background(chat: &mut ChatRequest) {
  chat.thinking = Some(false);
  chat.reasoning_effort = Some("none".into());
  chat.max_tokens = Some(
    chat
      .max_tokens
      .map_or(BACKGROUND_MAX_TOKENS, |m| m.min(BACKGROUND_MAX_TOKENS)),
  );
}

/// A variant's model (`glimmer+abl` → `glimmer`): its reasoning is the
/// model's, replayed to it with or without an adapter.
fn base_model(model: &str) -> &str {
  stitch_local::manifest::split_variant(model).0
}

/// The history as the engine takes it: the same semantic conversion as
/// the OpenAI-compatible adapter (images lifted out of the model's turns,
/// files as notes, tool results as messages of their own, a tool call's
/// input as an object), images as their bytes beside it.
fn chat_request(
  r: &Request,
  (sees, hears): (bool, bool),
) -> Result<(ChatRequest, Vec<Vec<u8>>), String> {
  let mut audio_left = 960_000usize;
  let mut clips = 0;
  let mut video = false;
  let mut blobs: Vec<Vec<u8>> = Vec::new();
  let lifted = stitch_providers::lift_images(&r.messages);
  let total = lifted
    .iter()
    .flat_map(|m| &m.content)
    .filter(|c| matches!(c, Content::Image { .. }))
    .count();
  // The latest MAX_IMAGES go; earlier ones as notes.
  let mut skip = total.saturating_sub(MAX_IMAGES);
  let mut messages = Vec::new();
  if let Some(s) = &r.system {
    messages.push(lp::Message {
      role: "system".into(),
      content: vec![lp::Part::Text { text: s.clone() }],
      ..lp::Message::default()
    });
  }
  // Replay files for this question across tool rounds, not the entire thread.
  let current = lifted
    .iter()
    .rposition(|m| {
      m.role == Role::User
        && !m
          .content
          .iter()
          .any(|c| matches!(c, Content::ToolResult { .. }))
    })
    .unwrap_or(0);
  for (i, m) in lifted.iter().enumerate() {
    let mut parts = Vec::new();
    let mut calls = Vec::new();
    for original in &m.content {
      if let Content::File {
        path, media_type, ..
      } = original
        && i >= current
        && m.role == Role::User
      {
        let wav = if hears && media_type.starts_with("audio/") {
          use std::io::Read;
          let mut buf = Vec::new();
          std::fs::File::open(path)
            .and_then(|f| f.take(1_000_001).read_to_end(&mut buf))
            .map_err(|e| e.to_string())?;
          Some(buf)
        } else if sees && media_type.starts_with("video/") {
          if video {
            return Err("Send one short video at a time".into());
          }
          video = true;
          let overview = crate::video::overview(path, hears)?;
          for (at, data) in overview.frames {
            parts.push(lp::Part::Text {
              text: format!("[frame at {at:.2}s]"),
            });
            parts.push(lp::Part::Image {
              blob: blobs.len() as u32,
              media_type: "image/jpeg".into(),
            });
            blobs.push(data);
          }
          overview.audio
        } else {
          parts.push(lp::Part::Text {
            text: stitch_providers::unreadable(original),
          });
          continue;
        };
        if let Some(data) = wav {
          clips += 1;
          let Some((rate, channels, pcm)) = crate::video::pcm_of(&data) else {
            return Err("Local audio requires PCM16 WAV".into());
          };
          if clips > 8
            || data.len() > 1_000_000
            || pcm.is_empty()
            || pcm.len() % 2 != 0
            || channels != 1
            || rate != 16_000
            || pcm.len() > audio_left
          {
            return Err("Send up to 30 seconds of mono 16 kHz PCM16 WAV".into());
          }
          audio_left -= pcm.len();
          parts.push(lp::Part::Audio {
            blob: blobs.len() as u32,
          });
          blobs.push(crate::video::wav(pcm, rate, channels));
        }
        continue;
      }
      let c = &stitch_providers::portable(std::slice::from_ref(original))[0];
      match c {
        Content::Text(t) | Content::Developer(t) => parts.push(lp::Part::Text { text: t.clone() }),
        Content::Image { media_type, data } if sees && skip > 0 => {
          skip -= 1;
          parts.push(lp::Part::Text {
            text: format!(
              "[An earlier image ({media_type}, {} bytes): left out, only the latest {MAX_IMAGES} are sent.]",
              data.len()
            ),
          });
        }
        Content::Image { media_type, data } if sees => {
          parts.push(lp::Part::Image {
            blob: blobs.len() as u32,
            media_type: media_type.clone(),
          });
          blobs.push(data.clone());
        }
        Content::Image { media_type, data } => parts.push(lp::Part::Text {
          text: format!(
            "[An image ({media_type}, {} bytes): this model cannot see images.]",
            data.len()
          ),
        }),
        Content::Document { .. } | Content::File { .. } => parts.push(lp::Part::Text {
          text: stitch_providers::unreadable(c),
        }),
        Content::ToolCall { id, name, input } => calls.push(lp::Call {
          id: id.clone(),
          name: name.clone(),
          arguments: stitch_providers::replay_tool_input(input).to_string(),
        }),
        Content::ToolResult {
          id,
          output,
          is_error,
        } => messages.push(lp::Message {
          role: "tool".into(),
          content: vec![lp::Part::Text {
            text: if *is_error {
              format!("[error] {output}")
            } else {
              output.clone()
            },
          }],
          tool_call_id: Some(id.clone()),
          ..lp::Message::default()
        }),
      }
    }
    match m.role {
      Role::User if !parts.is_empty() => messages.push(lp::Message {
        role: "user".into(),
        content: parts,
        ..lp::Message::default()
      }),
      Role::User => {}
      Role::Assistant => {
        // Only text in the model's own turns (images were lifted out).
        let text: String = parts
          .iter()
          .filter_map(|p| match p {
            lp::Part::Text { text } => Some(text.as_str()),
            lp::Part::Image { .. } | lp::Part::Audio { .. } => None,
          })
          .collect();
        // Its own reasoning back, where the template wants it: the
        // model's, whichever of its adapters wrote it.
        let reasoning = stitch_providers::native_for(m, KIND, base_model(&r.model))
          .and_then(|n| n.get("reasoning"))
          .and_then(Value::as_str)
          .filter(|s| !s.is_empty())
          .map(str::to_owned);
        messages.push(lp::Message {
          role: "assistant".into(),
          content: if text.is_empty() {
            Vec::new()
          } else {
            vec![lp::Part::Text { text }]
          },
          reasoning,
          tool_calls: calls,
          ..lp::Message::default()
        });
      }
    }
  }
  let tools = r
    .tools
    .iter()
    .map(|t| lp::ToolDef {
      name: t.name.clone(),
      description: t.description.clone(),
      parameters: t.input_schema.clone(),
    })
    .collect();
  Ok((
    ChatRequest {
      messages,
      tools,
      max_tokens: Some(r.max_tokens.min(32_768)),
      ..ChatRequest::default()
    },
    blobs,
  ))
}

/// The engine's final message as the loop's response. Only the final
/// message's tool calls are run, and only those that pass: a tool the
/// request offered, arguments that are a JSON object, an ID of their own,
/// an answer not cut off. One that fails is renamed so that the loop
/// answers it as no tool, with why, and never runs it.
fn response(r: &Request, a: stitch_local::Answer) -> Response {
  let m = a.message;
  let mut content = Vec::new();
  if !m.content.is_empty() {
    content.push(Content::Text(m.content.clone()));
  }
  let cut = m.finish == "length";
  let mut ids = std::collections::HashSet::new();
  for (i, c) in m.tool_calls.iter().enumerate() {
    let mut id = if c.id.is_empty() {
      format!("call_{i}")
    } else {
      c.id.clone()
    };
    if !ids.insert(id.clone()) {
      id = format!("{id}_{i}");
      ids.insert(id.clone());
    }
    let offered = r.tools.iter().any(|t| t.name == c.name);
    let input = serde_json::from_str::<Value>(&c.arguments)
      .ok()
      .filter(Value::is_object);
    let why = if cut {
      Some("cut off at the token limit")
    } else if !offered {
      None // the loop says it has no such tool
    } else if input.is_none() {
      Some("its arguments are not a JSON object")
    } else {
      None
    };
    let (name, input) = match why {
      Some(why) => (
        format!("{} (not run: {why})", c.name),
        json!({"_raw": c.arguments}),
      ),
      None => (
        c.name.clone(),
        input.unwrap_or_else(|| json!({"_raw": c.arguments})),
      ),
    };
    content.push(Content::ToolCall { id, name, input });
  }
  let has_calls = content
    .iter()
    .any(|c| matches!(c, Content::ToolCall { .. }));
  let stop = if has_calls {
    StopReason::ToolUse
  } else if cut {
    StopReason::MaxTokens
  } else {
    StopReason::EndTurn
  };
  let usage = stitch_providers::Usage {
    input_tokens: a.usage.prompt.saturating_sub(a.usage.cached),
    output_tokens: a.usage.completion,
    cache_read_tokens: a.usage.cached.min(a.usage.prompt),
    ..stitch_providers::Usage::default()
  };
  Response {
    model: r.model.clone(),
    content,
    native: (!m.reasoning.is_empty()).then(|| Native {
      provider: KIND.into(),
      model: base_model(&r.model).to_owned(),
      content: json!({"reasoning": m.reasoning}),
    }),
    stop,
    usage,
    cost: None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn downloads_of_one_name_from_two_urls_never_meet() {
    let data = Path::new("/d");
    let a = download_path(
      data,
      "https://hf.co/a/resolve/main/mmproj-F16.gguf",
      "mmproj-F16.gguf",
    );
    let b = download_path(
      data,
      "https://hf.co/b/resolve/main/mmproj-F16.gguf",
      "mmproj-F16.gguf",
    );
    assert_ne!(a, b);
    assert!(a.starts_with(files_dir(data)) && b.starts_with(files_dir(data)));
    assert_eq!(a.file_name(), b.file_name());
    assert_eq!(
      a,
      download_path(
        data,
        "https://hf.co/a/resolve/main/mmproj-F16.gguf",
        "mmproj-F16.gguf"
      )
    );
  }
  use stitch_providers::{Message, ToolDef};

  fn req() -> Request {
    let mut r = Request::new(
      "glimmer",
      vec![
        Message::user(vec![
          Content::Text("look".into()),
          Content::Image {
            media_type: "image/png".into(),
            data: b"\x89PNG\r\n\x1a\nxxxx".to_vec(),
          },
        ]),
        Message {
          role: Role::Assistant,
          content: vec![
            Content::Text("calling".into()),
            Content::ToolCall {
              id: "c1".into(),
              name: "shell_run".into(),
              input: json!({"command": "ls"}),
            },
          ],
          native: Some(Native {
            provider: KIND.into(),
            model: "glimmer".into(),
            content: json!({"reasoning": "think"}),
          }),
        },
        Message::user(vec![
          Content::ToolResult {
            id: "c1".into(),
            output: "a b".into(),
            is_error: false,
          },
          Content::Text("go on".into()),
        ]),
      ],
    );
    r.system = Some("be brief".into());
    r.tools = vec![ToolDef {
      name: "shell_run".into(),
      description: "run".into(),
      input_schema: json!({"type": "object"}),
    }];
    r
  }

  #[test]
  fn mobile_and_desktop_send_audio_as_samples_not_a_note() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let wav = crate::video::wav(&[1, 2, 3, 4], 16000, 1);
    std::fs::write(file.path(), &wav).unwrap();
    let mut r = Request::new(
      "test",
      vec![stitch_providers::Message::user(vec![
        Content::Text("listen".into()),
        Content::File {
          media_type: "audio/wav".into(),
          name: None,
          path: file.path().into(),
          bytes: wav.len() as u64,
        },
      ])],
    );
    assert!(crate::mobile::compact(&mut r.clone(), 4096, (true, false)).is_err());
    for mobile in [false, true] {
      if mobile {
        crate::mobile::compact(&mut r, 4096, (false, true)).unwrap();
      }
      let (chat, blobs) = chat_request(&r, (false, true)).unwrap();
      assert_eq!(blobs.as_slice(), std::slice::from_ref(&wav));
      assert_eq!(
        chat.messages.last().unwrap().content[1],
        lp::Part::Audio { blob: 0 }
      );
    }
    std::fs::write(file.path(), b"not audio").unwrap();
    assert!(chat_request(&r, (false, true)).is_err());
  }

  #[test]
  fn a_history_goes_as_the_engine_takes_it() {
    let (c, blobs) = chat_request(&req(), (true, false)).unwrap();
    let roles: Vec<&str> = c.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "user"]);
    assert_eq!(blobs.len(), 1);
    assert!(matches!(
      c.messages[1].content[1],
      lp::Part::Image { blob: 0, .. }
    ));
    assert_eq!(c.messages[2].reasoning.as_deref(), Some("think"));
    assert_eq!(c.messages[2].tool_calls[0].arguments, r#"{"command":"ls"}"#);
    assert_eq!(c.messages[3].tool_call_id.as_deref(), Some("c1"));
    assert_eq!(c.tools[0].name, "shell_run");
    // A model without a projector gets a note instead.
    let (c, blobs) = chat_request(&req(), (false, false)).unwrap();
    assert!(blobs.is_empty());
    assert!(
      matches!(&c.messages[1].content[1], lp::Part::Text { text } if text.contains("cannot see"))
    );
  }

  #[test]
  fn a_models_adapters_are_variants_listed_without_loading() {
    let data = std::env::temp_dir().join(format!("stitch-local-variants-{}", std::process::id()));
    let m = Manifest::parse(
      "model = \"/nowhere/m.gguf\"\ncontext = 8192\n[[adapters]]\nname = \"abl\"\nkind = \"ablation\"\npath = \"/nowhere/d.gguf\"",
    )
    .unwrap();
    m.write(&data, "glimmer").unwrap();
    let Provider::External(p) = provider(&data, None) else {
      panic!("not external")
    };
    let rt = tokio::runtime::Builder::new_current_thread()
      .build()
      .unwrap();
    // Listed from the manifest: the files do not even exist.
    let models = rt.block_on(p.models()).unwrap();
    assert_eq!(models, ["glimmer", "glimmer+abl"]);
    // A variant's window is its model's.
    assert_eq!(
      rt.block_on(p.context_window("glimmer+abl")).unwrap(),
      Some(8192)
    );
    let _ = std::fs::remove_dir_all(&data);
  }

  #[test]
  fn reasoning_is_the_models_whichever_variant_wrote_it() {
    // The history's reasoning was written by `glimmer`; the thread now
    // runs `glimmer+abl`: it is replayed all the same.
    let mut r = req();
    r.model = "glimmer+abl".into();
    let (c, _) = chat_request(&r, (true, false)).unwrap();
    assert_eq!(c.messages[2].reasoning.as_deref(), Some("think"));
    // And an answer under a variant is stored as the model's.
    let resp = response(&r, answer(vec![], "stop"));
    assert_eq!(resp.native.unwrap().model, "glimmer");
  }

  #[test]
  fn background_calls_are_bounded_and_do_not_think() {
    // A digest asks 2,500 tokens; on a local model it gets the bound.
    let mut r = req();
    r.max_tokens = 2_500;
    let (mut c, _) = chat_request(&r, (true, false)).unwrap();
    c.reasoning_effort = Some("high".into());
    bound_background(&mut c);
    assert_eq!(c.max_tokens, Some(BACKGROUND_MAX_TOKENS));
    assert_eq!(c.thinking, Some(false));
    assert_eq!(c.reasoning_effort.as_deref(), Some("none"));
    // A title's 64 stay 64.
    r.max_tokens = 64;
    let (mut c, _) = chat_request(&r, (true, false)).unwrap();
    bound_background(&mut c);
    assert_eq!(c.max_tokens, Some(64));
  }

  fn answer(calls: Vec<lp::Call>, finish: &str) -> stitch_local::Answer {
    stitch_local::Answer {
      message: lp::FinalMessage {
        content: String::new(),
        reasoning: "hmm".into(),
        tool_calls: calls,
        finish: finish.into(),
      },
      usage: lp::Usage {
        prompt: 100,
        cached: 80,
        completion: 7,
        timings: Value::Null,
      },
      n_ctx: 8192,
    }
  }

  fn call(id: &str, name: &str, args: &str) -> lp::Call {
    lp::Call {
      id: id.into(),
      name: name.into(),
      arguments: args.into(),
    }
  }

  #[test]
  fn only_valid_calls_of_the_final_message_run() {
    let r = response(
      &req(),
      answer(
        vec![
          call("a", "shell_run", r#"{"command":"ls"}"#),
          call("a", "shell_run", r#"{"command":"pwd"}"#),
          call("", "shell_run", "not json"),
          call("d", "shell_run", "[1,2]"),
        ],
        "tool_calls",
      ),
    );
    let calls: Vec<(String, String)> = r
      .content
      .iter()
      .filter_map(|c| match c {
        Content::ToolCall { id, name, .. } => Some((id.clone(), name.clone())),
        _ => None,
      })
      .collect();
    assert_eq!(calls[0], ("a".into(), "shell_run".into()));
    assert_eq!(calls[1], ("a_1".into(), "shell_run".into()), "unique IDs");
    assert_eq!(calls[2].0, "call_2");
    assert!(calls[2].1.contains("not run"), "{calls:?}");
    assert!(calls[3].1.contains("not run"), "{calls:?}");
    assert_eq!(r.stop, StopReason::ToolUse);
    assert_eq!(r.usage.input_tokens, 20);
    assert_eq!(r.usage.cache_read_tokens, 80);
    assert_eq!(r.native.unwrap().content["reasoning"], "hmm");
    // Cut off by the token limit: nothing runs.
    let r = response(
      &req(),
      answer(
        vec![call("a", "shell_run", r#"{"command":"ls"}"#)],
        "length",
      ),
    );
    assert!(matches!(&r.content[0], Content::ToolCall { name, .. } if name.contains("not run")));
  }
}
