//! The engine protocol (design §2.36): what the node and a chat engine
//! say to each other, whatever the engine (llama.cpp's server core today)
//! and wherever it runs (a worker process on desktops, a thread of the
//! app on iOS and visionOS).
//!
//! A frame is a 4-byte little-endian header length, a 4-byte count of
//! attachments, the header (JSON of [`In`] or [`Out`]), then each
//! attachment as a 4-byte length and its bytes (images, as they are: no
//! base64 on the way in). Every length is checked against [`Limits`]
//! before anything is allocated.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

/// The protocol's version: a node refuses a worker of another. 2: a chat
/// names its steering adapter (a worker of 1 would ignore it and answer
/// with the stock model).
pub const PROTOCOL: u32 = 2;

/// What a frame may hold.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
  pub header: usize,
  pub blobs: usize,
  pub blob: usize,
  pub total: usize,
}

impl Limits {
  /// A request's history fits in 32 MiB of JSON; images are at most 32 a
  /// request, 64 MiB each, 256 MiB together.
  pub const DEFAULT: Limits = Limits {
    header: 32 << 20,
    blobs: 32,
    blob: 64 << 20,
    total: 256 << 20,
  };
}

/// To the engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum In {
  /// Load a model (and free the one loaded). `key` names this load (the
  /// node's fingerprint of it); `params` are the engine's own.
  Load {
    key: String,
    engine: String,
    params: Value,
  },
  /// One chat request on the loaded model, `key`'s (refused when another
  /// is loaded); its images are the frame's attachments, by index.
  Chat {
    id: u64,
    key: String,
    request: ChatRequest,
  },
  /// Stop request `id` (nothing if it already ended).
  Cancel { id: u64 },
  /// Free the model.
  Unload,
  /// Free the model and end.
  Shutdown,
}

/// From the engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Out {
  /// The first frame: who answers.
  Hello {
    protocol: u32,
    engine: String,
    version: String,
  },
  /// Transient: what a request (or a load) is doing.
  Status {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress: Option<f32>,
  },
  Loaded {
    key: String,
    n_ctx: u32,
    n_ctx_train: u32,
    vision: bool,
    caps: Value,
  },
  Delta {
    id: u64,
    delta: Delta,
  },
  Done {
    id: u64,
    message: FinalMessage,
    usage: Usage,
  },
  Stopped {
    id: u64,
  },
  Error {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    kind: ErrorKind,
    message: String,
  },
  Unloaded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
  Loading,
  Prefill,
  Generating,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
  /// The model did not load.
  Load,
  /// This request failed; the engine goes on.
  Request,
  /// Nothing is loaded, or the engine cannot go on.
  Engine,
  /// A frame it could not read.
  Protocol,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Delta {
  Text {
    text: String,
  },
  Reasoning {
    text: String,
  },
  ToolStart {
    index: u32,
    id: String,
    name: String,
  },
  ToolArgs {
    index: u32,
    partial: String,
  },
}

/// A chat request, in the engines' own terms (no vendor's wire format).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
  pub messages: Vec<Message>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub tools: Vec<ToolDef>,
  /// `auto`, `none` or `required`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub tool_choice: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub max_tokens: Option<u32>,
  /// As the template's levels name it (`low`, `medium`, `high`; `none`
  /// turns thinking off).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reasoning_effort: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub thinking: Option<bool>,
  #[serde(default)]
  pub sampling: Sampling,
  /// A steering adapter loaded with the model, by name (`local/<model>+
  /// <adapter>`); none: the stock model.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub adapter: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Message {
  /// `system`, `user`, `assistant` or `tool`.
  pub role: String,
  #[serde(default)]
  pub content: Vec<Part>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub reasoning: Option<String>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub tool_calls: Vec<Call>,
  /// A tool result's call.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub tool_call_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
  Text {
    text: String,
  },
  Audio {
    blob: u32,
  },
  /// The frame's attachment `blob`.
  Image {
    blob: u32,
    media_type: String,
  },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDef {
  pub name: String,
  pub description: String,
  pub parameters: Value,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sampling {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub temperature: Option<f32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub top_p: Option<f32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub top_k: Option<i32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub min_p: Option<f32>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub seed: Option<u32>,
}

/// A tool call: its arguments as JSON text, as the model wrote them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Call {
  pub id: String,
  pub name: String,
  pub arguments: String,
}

/// The answer as the engine parsed it once it ended: what the node runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FinalMessage {
  pub content: String,
  pub reasoning: String,
  pub tool_calls: Vec<Call>,
  /// `stop`, `length` or `tool_calls`.
  pub finish: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
  /// The whole prompt.
  pub prompt: u64,
  /// Of it, reused from the cache.
  pub cached: u64,
  pub completion: u64,
  #[serde(default)]
  pub timings: Value,
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
  #[error("{0}")]
  Io(#[from] std::io::Error),
  #[error("a frame over the limits: {0}")]
  TooLarge(&'static str),
  #[error("a frame that does not parse: {0}")]
  Parse(String),
}

/// Writes one frame.
pub fn write_frame<T: Serialize>(
  w: &mut impl Write,
  header: &T,
  blobs: &[&[u8]],
) -> Result<(), FrameError> {
  let json = serde_json::to_vec(header).map_err(|e| FrameError::Parse(e.to_string()))?;
  let mut buf = Vec::with_capacity(8 + json.len());
  buf.extend_from_slice(&(json.len() as u32).to_le_bytes());
  buf.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
  buf.extend_from_slice(&json);
  for b in blobs {
    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
  }
  w.write_all(&buf)?;
  // Blob lengths first, then their bytes, so a reader checks every
  // length before it allocates any.
  for b in blobs {
    w.write_all(b)?;
  }
  w.flush()?;
  Ok(())
}

fn read_u32(r: &mut impl Read) -> std::io::Result<Option<u32>> {
  let mut b = [0u8; 4];
  let mut got = 0;
  while got < 4 {
    let n = r.read(&mut b[got..])?;
    if n == 0 {
      return if got == 0 {
        Ok(None)
      } else {
        Err(std::io::ErrorKind::UnexpectedEof.into())
      };
    }
    got += n;
  }
  Ok(Some(u32::from_le_bytes(b)))
}

fn read_exact(r: &mut impl Read, n: usize) -> std::io::Result<Vec<u8>> {
  let mut v = vec![0u8; n];
  r.read_exact(&mut v)?;
  Ok(v)
}

/// A frame read: its header and its attachments.
pub type Frame<T> = (T, Vec<Vec<u8>>);

/// Reads one frame; `None` at a clean end of the stream.
pub fn read_frame<T: DeserializeOwned>(
  r: &mut impl Read,
  limits: &Limits,
) -> Result<Option<Frame<T>>, FrameError> {
  let Some(len) = read_u32(r)? else {
    return Ok(None);
  };
  let len = len as usize;
  let count = read_u32(r)?.ok_or(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))? as usize;
  if len > limits.header {
    return Err(FrameError::TooLarge("header"));
  }
  if count > limits.blobs {
    return Err(FrameError::TooLarge("attachment count"));
  }
  let header = read_exact(r, len)?;
  let mut lens = Vec::with_capacity(count);
  let mut total = 0usize;
  for _ in 0..count {
    let n = read_u32(r)?.ok_or(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))? as usize;
    if n > limits.blob {
      return Err(FrameError::TooLarge("attachment"));
    }
    total += n;
    if total > limits.total {
      return Err(FrameError::TooLarge("attachments together"));
    }
    lens.push(n);
  }
  let mut blobs = Vec::with_capacity(count);
  for n in lens {
    blobs.push(read_exact(r, n)?);
  }
  let value = serde_json::from_slice(&header).map_err(|e| FrameError::Parse(e.to_string()))?;
  Ok(Some((value, blobs)))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_frame_goes_and_comes_back_with_its_images() {
    let mut buf = Vec::new();
    let msg = In::Chat {
      id: 7,
      key: "m:1".into(),
      request: ChatRequest {
        messages: vec![Message {
          role: "user".into(),
          content: vec![
            Part::Text { text: "hi".into() },
            Part::Image {
              blob: 0,
              media_type: "image/png".into(),
            },
          ],
          ..Message::default()
        }],
        adapter: Some("style".into()),
        ..ChatRequest::default()
      },
    };
    write_frame(&mut buf, &msg, &[b"\x89PNG..."]).unwrap();
    write_frame(&mut buf, &In::Unload, &[]).unwrap();
    let mut r = &buf[..];
    let (back, blobs): (In, _) = read_frame(&mut r, &Limits::DEFAULT).unwrap().unwrap();
    assert_eq!(back, msg);
    assert_eq!(blobs, vec![b"\x89PNG...".to_vec()]);
    let (next, _): (In, _) = read_frame(&mut r, &Limits::DEFAULT).unwrap().unwrap();
    assert_eq!(next, In::Unload);
    assert!(
      read_frame::<In>(&mut r, &Limits::DEFAULT)
        .unwrap()
        .is_none()
    );
  }

  #[test]
  fn lengths_over_the_limits_are_refused_before_allocating() {
    let small = Limits {
      header: 64,
      blobs: 2,
      blob: 16,
      total: 24,
    };
    // A header claiming 4 GB.
    let mut r = &[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0][..];
    assert!(matches!(
      read_frame::<In>(&mut r, &small),
      Err(FrameError::TooLarge("header"))
    ));
    // Too many attachments.
    let mut r = &[2, 0, 0, 0, 9, 0, 0, 0, b'{', b'}'][..];
    assert!(matches!(
      read_frame::<In>(&mut r, &small),
      Err(FrameError::TooLarge("attachment count"))
    ));
    // One attachment too large, then two too large together.
    let mut buf = Vec::new();
    write_frame(&mut buf, &In::Unload, &[&[0u8; 17]]).unwrap();
    assert!(matches!(
      read_frame::<In>(&mut &buf[..], &small),
      Err(FrameError::TooLarge("attachment"))
    ));
    let mut buf = Vec::new();
    write_frame(&mut buf, &In::Unload, &[&[0u8; 16], &[0u8; 16]]).unwrap();
    assert!(matches!(
      read_frame::<In>(&mut &buf[..], &small),
      Err(FrameError::TooLarge("attachments together"))
    ));
    // Cut off in the middle.
    let mut buf = Vec::new();
    write_frame(&mut buf, &In::Unload, &[]).unwrap();
    buf.truncate(buf.len() - 2);
    assert!(read_frame::<In>(&mut &buf[..], &small).is_err());
    // Not JSON of a frame.
    let mut buf = Vec::new();
    write_frame(&mut buf, &serde_json::json!({"type": "nope"}), &[]).unwrap();
    assert!(matches!(
      read_frame::<In>(&mut &buf[..], &small),
      Err(FrameError::Parse(_))
    ));
  }
}
