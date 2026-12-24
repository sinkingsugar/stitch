//! Watching a video through ChatGPT's "Video Understanding" connector, on
//! a ChatGPT subscription (design §2.3, "Video by a tool"): the video is
//! uploaded once the way the Codex client uploads (`Responses::upload`),
//! and the connector's `video_view`, on the subscription's apps MCP server
//! (`…/backend-api/wham/apps`, the Codex client's `codex_apps`), returns a
//! span of it as timestamped frames and its sound, as it does for GPT-6.3
//! Astra in ChatGPT itself. `read_video` (the node's) uses it where the
//! account lists the connector, and reads the video locally otherwise or
//! when this fails.
//!
//! A ChatGPT upload's pointer is `sediment://<file id>`: the connector's
//! `get_metadata` answers an uploaded file with that very ref, and
//! `video_view` takes it directly (checked live 2026-12-14). Its pages hold
//! 12 frames; the sound comes with the first page of a span, the rest of a
//! long one with later pages (`next_cursor`).

use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use reqwest::header::HeaderValue;
use serde_json::{Value, json};

use crate::responses::KIND;
use crate::{Error, Responses, Result};

/// The connector, as its tools' `_meta.connector_id` names it.
const CONNECTOR: &str = "connector_openai_video_tool";
/// Its tool, by the end of its name (the server prefixes the connector's
/// display name: `video understanding_video_view`).
const VIEW: &str = "_video_view";
/// How long a listing of the account's connectors is trusted.
const LISTED_FOR: Duration = Duration::from_secs(3600);
/// The most pages one view follows (12 frames each).
const MAX_PAGES: usize = 8;

/// What to watch of a video: a span, the frames' rate and size, and
/// whether its frames and its sound are wanted.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoAsk {
  pub start: f64,
  /// The span's end; none: the connector's default (ten minutes on).
  pub end: Option<f64>,
  pub fps: f64,
  /// The frames' short side at most, in pixels.
  pub resolution: u32,
  pub frames: bool,
  pub audio: bool,
}

/// What the connector returned of a span.
#[derive(Debug, Default)]
pub struct VideoSeen {
  /// Each frame's time (seconds), media type and bytes.
  pub frames: Vec<(f64, String, Vec<u8>)>,
  /// The span's sound, as WAV files in order (one a page that had some).
  pub audio: Vec<Vec<u8>>,
  /// The video as the connector describes it (its first page's account:
  /// `duration_seconds`, `width`, `height`, `has_audio`, …).
  pub about: Value,
  /// Whether pages were left unread (`MAX_PAGES`).
  pub cut_short: bool,
}

impl Responses {
  /// The apps MCP server beside the Codex backend
  /// (`…/backend-api/codex` → `…/backend-api/wham/apps`).
  fn apps_url(&self) -> String {
    let base = self.base_url.trim_end_matches('/');
    format!("{}/wham/apps", base.strip_suffix("/codex").unwrap_or(base))
  }

  /// Its token: the source's current one when it has a source.
  async fn current_key(&self) -> Result<String> {
    match &self.tokens {
      Some(t) => t.0.token().await,
      None => Ok(self.api_key.clone()),
    }
  }

  /// One JSON-RPC call to the apps MCP server (it answers without a
  /// session: no `initialize` first), its `result`.
  async fn apps_call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
    let mut me = self.clone();
    me.api_key = self.current_key().await?;
    let mut headers = me.headers(None)?;
    headers.insert(
      "accept",
      HeaderValue::from_static("application/json, text/event-stream"),
    );
    let reply = crate::http::post_json_within(
      KIND,
      &self.apps_url(),
      headers,
      &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
      timeout,
    )
    .await?;
    if let Some(e) = reply.get("error") {
      return Err(Error::protocol(
        KIND,
        format!(
          "ChatGPT apps: {}",
          e["message"].as_str().unwrap_or("an error")
        ),
      ));
    }
    Ok(reply["result"].clone())
  }

  /// The connector's `video_view` tool when this account lists it: only
  /// on a ChatGPT subscription, asked once an hour per account.
  pub async fn video_connector(&self) -> Option<String> {
    self.connectors().await?.video
  }

  /// Sound and video share the same account listing.
  pub async fn sound_available(&self) -> bool {
    self.connectors().await.is_some_and(|c| c.sound)
  }

  /// Only the two Sound operations discovered on this subscription.
  pub async fn sound_call(&self, name: &str, arguments: Value) -> Result<Value> {
    if !matches!(name, "generate_audio" | "get_audio_result") || !self.sound_available().await {
      return Err(Error::protocol(KIND, "Sound unavailable"));
    }
    self
      .apps_call(
        "tools/call",
        json!({"name":format!("sound_{name}"),"arguments":arguments}),
        Duration::from_secs(300),
      )
      .await
  }

  async fn connectors(&self) -> Option<Connectors> {
    let account = (self.apps_url(), self.account_id.clone()?);
    if self.grok {
      return None;
    }
    if let Some((name, at)) = listed().lock().expect("listed").get(&account)
      && at.elapsed() < LISTED_FOR
    {
      return name.clone();
    }
    // A failed listing counts as none, for the hour: local reading then.
    let name = self
      .apps_call("tools/list", json!({}), Duration::from_secs(5))
      .await
      .ok()
      .map(|r| connectors(&r));
    listed()
      .lock()
      .expect("listed")
      .insert(account, (name.clone(), Instant::now()));
    name
  }

  /// A span of the video at `path` (`bytes` long; a blob's path, which
  /// names its content), through the connector's `tool`: uploaded first,
  /// once per content (`Responses::upload`).
  pub async fn view_video(
    &self,
    tool: &str,
    path: &Path,
    name: &str,
    media_type: &str,
    bytes: u64,
    ask: &VideoAsk,
  ) -> Result<VideoSeen> {
    let mut me = self.clone();
    me.api_key = self.current_key().await?;
    let id = me.upload(media_type, name, path, bytes).await?;
    let mut modalities = Vec::new();
    if ask.frames {
      modalities.push("frames");
    }
    if ask.audio {
      modalities.push("audio");
    }
    let mut args = json!({
      "source_ref": format!("sediment://{id}"),
      "start": ask.start,
      "fps": ask.fps,
      "resolution": ask.resolution,
      "modalities": modalities,
    });
    if let Some(end) = ask.end {
      args["end"] = end.into();
    }
    let mut seen = VideoSeen::default();
    for page in 0..MAX_PAGES {
      let result = me
        .apps_call(
          "tools/call",
          json!({"name": tool, "arguments": args}),
          Duration::from_secs(300),
        )
        .await?;
      let cursor = read_page(&result, &mut seen, page == 0)?;
      match cursor {
        Some(c) => args["cursor"] = c.into(),
        None => return Ok(seen),
      }
    }
    seen.cut_short = true;
    Ok(seen)
  }
}

/// The connectors listed per account: the view tool's name, or none, and
/// when it was asked.
#[derive(Clone)]
struct Connectors {
  video: Option<String>,
  sound: bool,
}

fn connectors(result: &Value) -> Connectors {
  let sound = ["sound_generate_audio", "sound_get_audio_result"]
    .iter()
    .all(|name| {
      result["tools"].as_array().is_some_and(|tools| {
        let mut matches = tools.iter().filter(|t| t["name"] == *name);
        matches
          .next()
          .is_some_and(|t| t["_meta"]["connector_id"] == "connector_openai_audiogen")
          && matches.next().is_none()
      })
    });
  Connectors {
    video: view_tool(result),
    sound,
  }
}

type Listed = std::collections::HashMap<(String, String), (Option<Connectors>, Instant)>;

fn listed() -> &'static Mutex<Listed> {
  static LISTED: OnceLock<Mutex<Listed>> = OnceLock::new();
  LISTED.get_or_init(Default::default)
}

/// The connector's `video_view` in a `tools/list` result.
fn view_tool(result: &Value) -> Option<String> {
  result["tools"]
    .as_array()?
    .iter()
    .find(|t| {
      t["_meta"]["connector_id"] == CONNECTOR
        && t["name"].as_str().is_some_and(|n| n.ends_with(VIEW))
    })
    .and_then(|t| t["name"].as_str())
    .map(str::to_owned)
}

/// One page of `video_view`'s result into `seen`; its next cursor, if
/// any. Its blocks: the window's account (JSON text), then `Frame at N
/// seconds.` texts each before its image, then `Audio samples …` before a
/// WAV.
fn read_page(result: &Value, seen: &mut VideoSeen, first: bool) -> Result<Option<String>> {
  let blocks = result["content"].as_array().cloned().unwrap_or_default();
  if result["isError"] == true {
    let why: Vec<&str> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
    return Err(Error::protocol(
      KIND,
      format!("video connector: {}", why.join(" ")),
    ));
  }
  let mut about = Value::Null;
  let mut at = None;
  for b in &blocks {
    match b["type"].as_str() {
      Some("text") => {
        let text = b["text"].as_str().unwrap_or_default();
        if about.is_null()
          && let Ok(v) = serde_json::from_str::<Value>(text)
          && v.is_object()
        {
          about = v;
        } else if let Some(rest) = text.strip_prefix("Frame at ") {
          at = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        }
      }
      Some("image") => {
        let data = B64
          .decode(b["data"].as_str().unwrap_or_default())
          .map_err(|_| Error::protocol(KIND, "video connector: a frame not in base64"))?;
        let media = b["mimeType"].as_str().unwrap_or("image/png").to_owned();
        let t = at
          .take()
          .unwrap_or_else(|| seen.frames.last().map(|f| f.0).unwrap_or(0.0));
        seen.frames.push((t, media, data));
      }
      Some("audio") => {
        let data = B64
          .decode(b["data"].as_str().unwrap_or_default())
          .map_err(|_| Error::protocol(KIND, "video connector: sound not in base64"))?;
        seen.audio.push(data);
      }
      _ => {}
    }
  }
  if first {
    seen.about = about.clone();
  }
  Ok(about["next_cursor"].as_str().map(str::to_owned))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn sound_requires_both_tools_from_the_right_connector() {
    let mut listing = json!({"tools":[
      {"name":"sound_generate_audio","_meta":{"connector_id":"connector_openai_audiogen"}},
      {"name":"sound_get_audio_result","_meta":{"connector_id":"connector_openai_audiogen"}}
    ]});
    assert!(connectors(&listing).sound);
    listing["tools"][1]["_meta"]["connector_id"] = "other".into();
    assert!(!connectors(&listing).sound);
    listing["tools"].as_array_mut().unwrap().pop();
    assert!(!connectors(&listing).sound);
  }

  #[test]
  fn finds_the_view_tool_by_its_connector() {
    let list = json!({"tools": [
      {"name": "sites_list_sites", "_meta": {"connector_id": "connector_sites"}},
      {"name": "video understanding_get_metadata", "_meta": {"connector_id": CONNECTOR}},
      {"name": "video understanding_video_view", "_meta": {"connector_id": CONNECTOR}},
    ]});
    assert_eq!(
      view_tool(&list).as_deref(),
      Some("video understanding_video_view")
    );
    assert_eq!(view_tool(&json!({"tools": []})), None);
  }

  #[test]
  fn a_page_of_frames_and_sound() {
    let img = B64.encode(b"png-bytes");
    let wav = B64.encode(b"RIFF....WAVE");
    let page = json!({"content": [
      {"type": "text", "text": "{\"duration_seconds\":8.0,\"width\":640,\"height\":360,\"has_audio\":true,\"next_cursor\":\"abc.12.0\"}"},
      {"type": "text", "text": "Frame at 0.000000000 seconds."},
      {"type": "image", "mimeType": "image/png", "data": img},
      {"type": "text", "text": "Frame at 0.666666667 seconds."},
      {"type": "image", "mimeType": "image/png", "data": img},
      {"type": "text", "text": "Audio samples [0, 192000) at 24000 Hz."},
      {"type": "audio", "mimeType": "audio/wav", "data": wav},
    ], "isError": false});
    let mut seen = VideoSeen::default();
    let next = read_page(&page, &mut seen, true).unwrap();
    assert_eq!(next.as_deref(), Some("abc.12.0"));
    assert_eq!(seen.frames.len(), 2);
    assert!((seen.frames[1].0 - 0.6667).abs() < 1e-3);
    assert_eq!(seen.frames[0].1, "image/png");
    assert_eq!(seen.frames[0].2, b"png-bytes");
    assert_eq!(seen.audio, vec![b"RIFF....WAVE".to_vec()]);
    assert_eq!(seen.about["width"], 640);
    // An error page is an error.
    let err = json!({"content": [{"type": "text", "text": "Use the selected upload's sediment:// pointer"}], "isError": true});
    let e = read_page(&err, &mut VideoSeen::default(), true).unwrap_err();
    assert!(e.to_string().contains("sediment"), "{e}");
  }
}
