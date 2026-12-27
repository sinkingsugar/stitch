//! Small-window inference on this device. No network adapter.
use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::{Arc, Mutex, OnceLock},
};
use stitch_providers::{
  BoxFuture, Content, Event, External, Provider, Request, Response, Role, StopReason,
};
use tokio::sync::mpsc;

pub const KIND: &str = "apple";
pub mod files;
#[cfg(test)]
mod tests;
const MODEL: &str = "on-device";
pub trait Host: Send + Sync {
  fn context_window(&self) -> u32 {
    4096
  }
  fn count_tokens(&self, _instructions: &str, _prompt: &str) -> Option<u32> {
    None
  }
  fn vision(&self) -> bool {
    false
  }
  fn unavailable(&self) -> Option<String>;
  fn generate(&self, request: Request, stream: mpsc::Sender<String>) -> Result<(), String>;
}
type Hosts = HashMap<PathBuf, Arc<dyn Host>>;
fn hosts() -> &'static Mutex<Hosts> {
  static H: OnceLock<Mutex<Hosts>> = OnceLock::new();
  H.get_or_init(Default::default)
}
pub fn install(data: &Path, host: Arc<dyn Host>) {
  let old = hosts().lock().unwrap().insert(data.into(), host);
  drop(old);
}
fn host(data: &Path) -> Option<Arc<dyn Host>> {
  hosts().lock().unwrap().get(data).cloned()
}
pub fn available(data: &Path) -> bool {
  host(data).is_some_and(|h| h.unavailable().is_none())
}
pub fn provider(data: &Path) -> Provider {
  Provider::External(Arc::new(Device(data.into())))
}
#[derive(Debug)]
struct Device(PathBuf);
fn err(message: impl Into<String>) -> stitch_providers::Error {
  stitch_providers::Error::Protocol {
    provider: KIND,
    message: message.into(),
  }
}
impl External for Device {
  fn kind(&self) -> &'static str {
    KIND
  }
  fn label(&self) -> String {
    "Apple Intelligence (on device)".into()
  }
  fn is_subscription(&self) -> bool {
    false
  }
  fn has_key(&self) -> bool {
    available(&self.0)
  }
  fn models(&self) -> BoxFuture<'_, stitch_providers::Result<Vec<String>>> {
    Box::pin(async move {
      Ok(
        self
          .has_key()
          .then(|| MODEL.to_owned())
          .into_iter()
          .collect(),
      )
    })
  }
  fn context_window<'a>(
    &'a self,
    _: &'a str,
  ) -> BoxFuture<'a, stitch_providers::Result<Option<u64>>> {
    Box::pin(async move { Ok(host(&self.0).map(|h| u64::from(h.context_window()))) })
  }
  fn stream<'a>(
    &'a self,
    r: &'a Request,
    event: &'a mut (dyn FnMut(Event) + Send),
  ) -> BoxFuture<'a, stitch_providers::Result<Response>> {
    Box::pin(async move {
      if r.model != MODEL {
        return Err(err("unknown Apple model"));
      }
      let h = host(&self.0).ok_or_else(|| err("Apple Intelligence unavailable on this node"))?;
      if let Some(reason) = h.unavailable() {
        return Err(err(reason));
      }
      let mut request = r.clone();

      // Dropping the receiver on interrupt signals stop even before the first delta.
      let (tx, mut rx) = mpsc::channel(16);
      let mut task = tokio::task::spawn_blocking(move || {
        fit_host(&mut request, h.as_ref())?;
        crate::images::clamp(&mut request.messages, 1024);
        if tx.is_closed() {
          return Err("cancelled".into());
        }
        h.generate(request, tx)
      });
      let mut text = String::new();
      // A foreign runtime may retain the stream past generate's return.
      // Finish on return, flushing the deltas already sent, not on GC.
      let result = loop {
        tokio::select! {
          result = &mut task => break result,
          Some(t) = rx.recv() => { text.push_str(&t); event(Event::Text(t)); }
        }
      };
      rx.close();
      while let Some(t) = rx.recv().await {
        text.push_str(&t);
        event(Event::Text(t));
      }
      result.map_err(|e| err(e.to_string()))?.map_err(err)?;
      if text.trim().is_empty() {
        return Err(err("Apple Intelligence returned no text"));
      }
      Ok(Response {
        model: r.model.clone(),
        content: vec![Content::Text(text)],
        native: None,
        stop: StopReason::EndTurn,
        usage: Default::default(),
        cost: None,
      })
    })
  }
}

pub(crate) fn small(kind: &str) -> bool {
  kind == KIND || (kind == crate::local::KIND && !stitch_shell::CAN_SPAWN)
}
pub(crate) fn small_model(full: &str) -> bool {
  full.split_once('/').is_some_and(|(k, _)| small(k))
}

/// Validate media before handing it to either tokenizer. Only the latest
/// message can carry attachments. Return the additional media reserve.
pub(crate) fn compact(
  r: &mut Request,
  window: u32,
  (vision, audio): (bool, bool),
) -> Result<u32, String> {
  if window < 512 {
    return Err("On-device context unavailable".into());
  }
  r.tools.clear();
  r.system=Some("Answer the latest user in their language. You are offline and have no tools or access to files.".into());
  r.max_tokens = r.max_tokens.min(window / 4).min(1024);
  let mut reserve = 0;
  let count = r.messages.len();
  let mut start = count;
  for (i, m) in r.messages.iter_mut().enumerate().rev() {
    let mut media = 0;
    let mut images = 0;
    let mut sound = 0u64;
    for c in &m.content {
      match c {
        Content::Text(_) | Content::Developer(_) => {}
        Content::Image { data, .. } if start == count && vision => {
          images += 1;
          if images > (if window >= 8192 { 6 } else { 3 })
            || data.len() > 8 << 20
            || !matches!(
              stitch_providers::media::sniff_image(data),
              Some("image/png" | "image/jpeg")
            )
          {
            return Err("Use fewer, smaller JPEG or PNG images on device".into());
          }
          media += 512;
        }
        Content::File {
          media_type,
          bytes: len,
          ..
        } if start == count && audio && media_type == "audio/wav" => {
          sound = sound.saturating_add(*len);
          if sound > 960_000 + 8 * 44 {
            return Err("Send at most 30 seconds of audio".into());
          }
          media += 32 + (*len as u32).div_ceil(1000);
        }
        _ if start == count => {
          return Err("Unsupported attachment for this on-device model; use a compatible projector and send video as frames and audio as WAV".into());
        }
        _ => {
          media = u32::MAX;
          break;
        }
      }
    }
    if media == u32::MAX {
      break;
    }
    reserve += media;
    m.native = None;
    start = i;
  }
  while start < r.messages.len() && r.messages[start].role == Role::Assistant {
    start += 1
  }
  if start == r.messages.len() {
    return Err("Message too long for this on-device model; send a shorter question".into());
  }
  r.messages.drain(..start);
  Ok(reserve)
}

fn fit_host(r: &mut Request, h: &dyn Host) -> Result<(), String> {
  let window = h.context_window();
  let media = compact(r, window, (h.vision(), false))?;
  let budget = window.saturating_sub(r.max_tokens + media + 128);
  let starts: Vec<_> = r
    .messages
    .iter()
    .enumerate()
    .filter_map(|(i, m)| (m.role == Role::User).then_some(i))
    .collect();
  let (mut lo, mut hi) = (0, starts.len());
  while lo < hi {
    let mid = lo + (hi - lo) / 2;
    let text = render(&r.messages[starts[mid]..]);
    match h.count_tokens(r.system.as_deref().unwrap_or_default(), &text) {
      // Older hosts have no token counter. Let the framework enforce its own limit.
      None => return Ok(()),
      Some(0) => return Err("On-device tokenizer unavailable".into()),
      Some(n) if n <= budget => hi = mid,
      _ => lo = mid + 1,
    }
  }
  let start = *starts
    .get(lo)
    .ok_or("Message too long for this on-device model; send a shorter question")?;
  r.messages.drain(..start);
  Ok(())
}

pub fn prompt(r: &Request) -> String {
  render(&r.messages)
}
fn render(messages: &[stitch_providers::Message]) -> String {
  let mut p = String::new();
  for m in messages {
    p.push_str(if m.role == Role::User {
      "User: "
    } else {
      "Assistant: "
    });
    for c in &m.content {
      if let Content::Text(t) | Content::Developer(t) = c {
        p.push_str(t);
        p.push('\n')
      }
    }
  }
  p
}
