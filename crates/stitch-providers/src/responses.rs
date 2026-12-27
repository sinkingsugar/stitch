//! Responses API, with the Codex subscription request profile.
//!
//! Prompts are cached by the provider unasked; a thread's requests carry
//! its ID as `prompt_cache_key` (and Codex's `session-id`, which the
//! ChatGPT backend routes by), so they reach the machine that cached it.
use crate::{
  Content, Error, Event, Message, Native, Request, Response, Result, Role, StopReason, Usage,
  native_for,
};
use crate::{http::post_sse, sse::SseEvent};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub(crate) const KIND: &str = "responses";
#[derive(Clone)]
pub struct Responses {
  pub base_url: String,
  pub api_key: String,
  pub account_id: Option<String>,
  pub effort: Option<String>,
  pub grok: bool,
  /// Send `Content::Developer` items with `role: "developer"` in `input`.
  /// On for OpenAI's Responses API and Codex (`new`, `codex`); off for Grok
  /// and arbitrary third-party endpoints unless explicitly enabled.
  pub developer_role: bool,
  /// `prompt_cache_options.ttl` (`30m`, GPT-5.6 and later on the API);
  /// `None` leaves the provider's.
  pub cache_ttl: Option<String>,
  /// A managed subscription's token source, asked for `api_key` before
  /// each request (`Provider::stream`).
  pub tokens: Option<crate::oauth::Tokens>,
  /// Audio up to this size goes inline, larger through the Files API
  /// (`AUDIO_INLINE_MAX`; smaller in tests).
  pub audio_inline_max: u64,
}
impl std::fmt::Debug for Responses {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Responses")
      .field("base_url", &self.base_url)
      .finish_non_exhaustive()
  }
}

/// The client version a Codex model list is asked as.
const CODEX_LIST_VERSION: &str = "0.999.0";

impl Responses {
  pub fn new(base_url: impl Into<String>, api_key: String) -> Self {
    let base_url = base_url.into();
    let developer_role = reqwest::Url::parse(&base_url).ok().is_some_and(|u| {
      matches!(
        (u.scheme(), u.host_str()),
        ("https", Some("api.openai.com" | "chatgpt.com"))
      )
    });
    Self {
      base_url,
      api_key,
      account_id: None,
      effort: None,
      grok: false,
      developer_role,
      cache_ttl: None,
      tokens: None,
      audio_inline_max: AUDIO_INLINE_MAX,
    }
  }
  pub fn codex(token: String, account_id: String) -> Self {
    Self {
      account_id: Some(account_id),
      ..Self::new("https://chatgpt.com/backend-api/codex", token)
    }
  }
  #[cfg(test)]
  fn body(&self, r: &Request) -> Value {
    self.body_with(r, &crate::lift_images(&r.messages), &Heard::new())
  }

  /// The request's body for `messages` (the request's, images lifted),
  /// each audio file `hearing` planned for sent as its parts say.
  fn body_with(&self, r: &Request, messages: &[Message], audio: &Heard) -> Value {
    let mut input = Vec::new();
    // A host's client-side video tool offered: a video's note points to it.
    let watches = r.tools.iter().any(|t| t.name == READ_VIDEO);
    // OpenAI and Codex honor `role: "developer"` items in `input` at the same
    // hierarchy tier as `instructions`; Grok and unknown endpoints fall back to `"user"`.
    let developer_role = self.developer_role && !self.grok;
    for (mi, m) in messages.iter().enumerate() {
      if m.role == Role::Assistant
        && let Some(items) = native_for(m, KIND, &r.model).and_then(Value::as_array)
      {
        input.extend(items.iter().cloned());
        continue;
      }
      let mut parts = Vec::new();
      let flush = |parts: &mut Vec<Value>, input: &mut Vec<Value>| {
        if !parts.is_empty() {
          input.push(json!({"role": if m.role == Role::User {"user"} else {"assistant"}, "content": std::mem::take(parts)}));
        }
      };
      for (ci, original) in m.content.iter().enumerate() {
        if let Some(heard) = audio.get(&(mi, ci)) {
          parts.extend(heard.iter().cloned());
          continue;
        }
        if let Content::File {
          media_type,
          name,
          bytes,
          ..
        } = original
          && watches
          && media_type.starts_with("video/")
        {
          let text = format!(
            "[Attached video `{}` ({media_type}, {bytes} bytes): not sent as video, which this \
             model does not take; watch it with {READ_VIDEO} by its `vid:` ID, for frames and \
             sound of the span you choose.]",
            name.as_deref().unwrap_or("attachment")
          );
          parts.push(json!({"type": "input_text", "text": text}));
          continue;
        }
        for c in &crate::portable(std::slice::from_ref(original)) {
          match c {
            Content::Text(text) => parts.push(json!({"type": if m.role == Role::User {"input_text"} else {"output_text"}, "text":text})),
            Content::Developer(text) if m.role == Role::User && developer_role => {
              flush(&mut parts, &mut input);
              input.push(json!({"role": "developer", "content": [{"type": "input_text", "text": text}]}));
            }
            Content::Developer(text) => parts.push(json!({"type": if m.role == Role::User {"input_text"} else {"output_text"}, "text":text})),
            Content::File {..} => parts.push(json!({"type":"input_text", "text":crate::unreadable(c)})),
            Content::Image {media_type, data} => parts.push(json!({"type":"input_image", "image_url":format!("data:{media_type};base64,{}",B64.encode(data))})),
            Content::Document {media_type, name, data} => parts.push(json!({"type":"input_file", "filename":name.as_deref().unwrap_or("document.pdf"), "file_data":format!("data:{media_type};base64,{}",B64.encode(data))})),
            Content::ToolCall {id, name, input: args} => {
              flush(&mut parts, &mut input);
              input.push(json!({"type":"function_call", "call_id":id, "name":name, "arguments":crate::replay_tool_input(args).to_string()}));
            }
            Content::ToolResult {id, output, ..} => {
              flush(&mut parts, &mut input);
              input.push(json!({"type":"function_call_output", "call_id":id, "output":output}));
            }
          }
        }
      }
      flush(&mut parts, &mut input);
    }
    let mut body = json!({"model":r.model,"input":input,"stream":true,"store":false,
      "instructions":r.system.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or("You are a helpful assistant."),
      "include":["reasoning.encrypted_content"]});
    if self.grok {
      body
        .as_object_mut()
        .expect("request object")
        .remove("include");
    }
    if self.account_id.is_none() {
      body["max_output_tokens"] = json!(r.max_tokens);
    }
    if let Some(e) = &self.effort {
      body["reasoning"] = json!({"effort":e,"summary":"auto"});
    }
    if let Some(k) = &r.cache_key {
      body["prompt_cache_key"] = json!(k);
    }
    if let Some(ttl) = &self.cache_ttl
      && self.account_id.is_none()
      && self.base_url.starts_with("https://api.openai.com/")
    {
      body["prompt_cache_options"] = json!({"ttl": ttl});
    }
    if !r.tools.is_empty() {
      body["tools"] = json!(r.tools.iter().map(|t| json!({"type":"function", "name":t.name,"description":t.description,"parameters":t.input_schema,"strict":false})).collect::<Vec<_>>());
    }
    body
  }
  /// The models the endpoint offers (`GET {base}/models`).
  pub async fn models(&self) -> Result<Vec<String>> {
    Ok(crate::model_ids(&self.model_list().await?))
  }

  /// The tokens `model` takes in at most, where the model list says
  /// (Codex, xAI; OpenAI's API does not). Signed in with ChatGPT, the
  /// ceiling Codex allows (`max_context_window`), not its default.
  pub async fn context_window(&self, model: &str) -> Result<Option<u64>> {
    let list = self.model_list().await?;
    Ok(if self.account_id.is_some() {
      crate::max_window_in_list(&list, model)
    } else {
      crate::window_in_list(&list, model)
    })
  }

  /// `GET {base}/models`. The Codex backend leaves out the models whose
  /// `minimal_client_version` is above the version asking, so it is asked
  /// as a recent client.
  async fn model_list(&self) -> Result<Value> {
    if self.api_key.is_empty() {
      return Err(Error::NoKey(KIND));
    }
    let base = self.base_url.trim_end_matches('/');
    let url = if self.account_id.is_some() {
      format!("{base}/models?client_version={CODEX_LIST_VERSION}")
    } else {
      format!("{base}/models")
    };
    crate::http::get_json(KIND, &url, self.headers(None)?).await
  }

  pub(crate) fn headers(&self, cache_key: Option<&str>) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let mut insert = |k: &'static str, v: &str| -> Result<()> {
      headers.insert(
        k,
        HeaderValue::from_str(v)
          .map_err(|_| Error::protocol(KIND, "invalid authentication header"))?,
      );
      Ok(())
    };
    insert("authorization", &format!("Bearer {}", self.api_key))?;
    if let Some(id) = &self.account_id {
      insert("chatgpt-account-id", id)?;
      insert("originator", "codex_cli")?;
      insert("openai-beta", "responses=experimental")?;
      insert("user-agent", "codex_cli_rs/0.50.0")?;
      if let Some(k) = cache_key {
        insert("session-id", k)?;
      }
    }
    if self.grok {
      insert("x-grok-client-surface", crate::oauth::GROK_SURFACE)?;
      insert("x-grok-client-version", crate::oauth::GROK_VERSION)?;
    }
    Ok(headers)
  }
  pub async fn stream(
    &self,
    r: &Request,
    emit: &mut (dyn FnMut(Event) + Send),
  ) -> Result<Response> {
    if self.api_key.is_empty() {
      return Err(Error::NoKey(KIND));
    }
    let messages = crate::lift_images(&r.messages);
    let audio = self.heard(self.hearing(&r.model, &messages)).await?;
    let mut state = State::default();
    post_sse(
      KIND,
      &format!("{}/responses", self.base_url.trim_end_matches('/')),
      self.headers(r.cache_key.as_deref())?,
      &self.body_with(r, &messages, &audio),
      |e| state.event(e, emit),
    )
    .await?;
    state.finish(&r.model)
  }

  /// How this endpoint takes a file: OpenAI's Files API (the public API
  /// with a key), ChatGPT's own uploads (the Codex backend, a
  /// subscription), or not at all (xAI).
  fn uploads(&self) -> Uploads {
    if self.grok || self.base_url.contains("x.ai") {
      Uploads::None
    } else if self.account_id.is_some() {
      Uploads::ChatGpt
    } else {
      Uploads::Files
    }
  }

  /// The audio types this endpoint takes uploaded but not inline: FLAC and
  /// AAC on the Codex backend (its uploads list them; checked live
  /// 2026-12-12), none elsewhere (the public API refuses them inline and
  /// was not checked by file).
  fn upload_only_types(&self) -> &'static [&'static str] {
    match self.uploads() {
      Uploads::ChatGpt => &["audio/flac", "audio/aac"],
      _ => &[],
    }
  }

  /// What each audio file of `messages` becomes, for a model that hears
  /// (`reads_audio`; none planned for another, which sends notes): the
  /// recordings of the latest message holding one it takes, inline or
  /// uploaded, up to `AUDIO_REQUEST_MAX` together; every other audio file a
  /// note saying why it is not heard. Only the latest message's, because a
  /// request takes 64 MiB of decoded audio at most, the history's included:
  /// an older recording is attached again to be heard again.
  fn hearing(&self, model: &str, messages: &[Message]) -> Hearing {
    let mut plan = Hearing::new();
    if !reads_audio(model) || self.grok {
      return plan;
    }
    let mut files = Vec::new();
    for (mi, m) in messages.iter().enumerate() {
      for (ci, c) in m.content.iter().enumerate() {
        if let Content::File {
          media_type,
          name,
          path,
          bytes,
        } = c
          && media_type.to_ascii_lowercase().starts_with("audio/")
        {
          let t = crate::media::audio_type(media_type, &head(path));
          files.push((
            mi,
            ci,
            t,
            name.as_deref().unwrap_or("attachment"),
            path,
            *bytes,
          ));
        }
      }
    }
    let upload_only = self.upload_only_types();
    let takes = |t: &str| AUDIO_TYPES.contains(&t) || upload_only.contains(&t);
    let uploads = !matches!(self.uploads(), Uploads::None);
    let latest = files.iter().filter(|f| takes(&f.2)).map(|f| f.0).max();
    let mut total = 0u64;
    for (mi, ci, t, name, path, bytes) in files {
      let what = format!("[Attached `{name}` ({t}, {bytes} bytes)");
      let upload = bytes > self.audio_inline_max || upload_only.contains(&t.as_str());
      let hear = if !takes(&t) {
        let also = match upload_only.is_empty() {
          true => "",
          false => ", FLAC and AAC",
        };
        Hear::Note(format!(
          "{what}: this model hears WAV, MP3, M4A, WebM{also} and OGG audio, not {t}; \
           convert it to one of those to have it heard.]"
        ))
      } else if Some(mi) != latest {
        Hear::Note(format!(
          "{what}, earlier: not sent again, since a request carries only the latest \
           message's recordings (64 MiB of audio at most); attach it again (or read it \
           again with the tool that gave it) to hear it again.]"
        ))
      } else if bytes > AUDIO_REQUEST_MAX || (upload && !uploads) {
        let most = match uploads {
          true => "64 MiB of audio a request",
          false => "36 MiB on this endpoint, which takes no uploads",
        };
        Hear::Note(format!(
          "{what}: too large to send to this model ({most} at most); \
           send a shorter or more compressed recording (MP3, M4A).]"
        ))
      } else if total + bytes > AUDIO_REQUEST_MAX {
        Hear::Note(format!(
          "{what}: not sent, as this message's other recordings fill the request's \
           64 MiB of audio; attach it in a message of its own.]"
        ))
      } else {
        total += bytes;
        let named = format!("[Audio `{name}` ({t}):]");
        match upload {
          true => Hear::Upload {
            media_type: t,
            name: name.to_owned(),
            path: path.clone(),
            bytes,
            named,
          },
          false => Hear::Inline {
            media_type: t,
            path: path.clone(),
            named,
          },
        }
      };
      plan.insert((mi, ci), hear);
    }
    plan
  }

  /// The parts each planned audio file goes as: read for inline ones,
  /// uploaded (once per process) for large ones.
  async fn heard(&self, plan: Hearing) -> Result<Heard> {
    let mut heard = Heard::new();
    for (at, hear) in plan {
      let parts = match hear {
        Hear::Note(text) => vec![json!({"type": "input_text", "text": text})],
        Hear::Inline {
          media_type,
          path,
          named,
        } => {
          let data = std::fs::read(&path)
            .map_err(|e| Error::protocol(KIND, format!("{}: {e}", path.display())))?;
          vec![
            json!({"type": "input_text", "text": named}),
            json!({"type": "input_audio",
              "audio_url": format!("data:{media_type};base64,{}", B64.encode(data))}),
          ]
        }
        Hear::Upload {
          media_type,
          name,
          path,
          bytes,
          named,
        } => {
          let id = self.upload(&media_type, &name, &path, bytes).await?;
          vec![
            json!({"type": "input_text", "text": named}),
            json!({"type": "input_audio", "file_id": id}),
          ]
        }
      };
      heard.insert(at, parts);
    }
    Ok(heard)
  }

  /// The file ID of the blob at `path` uploaded to this endpoint: the one
  /// this process uploaded before (a blob's path names its content), else
  /// uploaded now, through the Files API or ChatGPT's uploads.
  pub(crate) async fn upload(
    &self,
    media_type: &str,
    name: &str,
    path: &Path,
    bytes: u64,
  ) -> Result<String> {
    let key = {
      let mut h = Sha256::new();
      // The account's, not its token's: a subscription's token rotates.
      let who = self.account_id.as_deref().unwrap_or(&self.api_key);
      for part in [self.base_url.as_bytes(), who.as_bytes()] {
        h.update(part);
        h.update([0]);
      }
      h.update(path.to_string_lossy().as_bytes());
      h.update(bytes.to_le_bytes());
      B64.encode(h.finalize())
    };
    if let Some((id, at)) = uploaded().lock().expect("uploads").get(&key)
      && at.elapsed() < UPLOAD_KEPT
    {
      return Ok(id.clone());
    }
    let data =
      std::fs::read(path).map_err(|e| Error::protocol(KIND, format!("{}: {e}", path.display())))?;
    let id = match self.uploads() {
      Uploads::ChatGpt => self.chatgpt_upload(name, data).await?,
      _ => self.files_upload(media_type, name, data, &key).await?,
    };
    uploaded()
      .lock()
      .expect("uploads")
      .insert(key, (id.clone(), Instant::now()));
    Ok(id)
  }

  /// Where ChatGPT's uploads are: beside the Codex backend
  /// (`…/backend-api/codex` → `…/backend-api/files`).
  fn chatgpt_files(&self) -> String {
    let base = self.base_url.trim_end_matches('/');
    format!("{}/files", base.strip_suffix("/codex").unwrap_or(base))
  }

  /// A file uploaded the way the Codex client does on a subscription
  /// (openai/codex `codex-api/src/files.rs`): created (`use_case: codex`),
  /// its bytes PUT to the storage URL the reply gives, then marked
  /// uploaded, which may answer `retry` while the file is processed.
  async fn chatgpt_upload(&self, name: &str, data: Vec<u8>) -> Result<String> {
    if data.len() as u64 > CHATGPT_UPLOAD_MAX {
      return Err(Error::protocol(KIND, "a file over 512 MiB to upload"));
    }
    let files = self.chatgpt_files();
    let created = crate::http::post_json_within(
      KIND,
      &files,
      self.headers(None)?,
      &json!({"file_name": name, "file_size": data.len(), "use_case": "codex"}),
      Duration::from_secs(60),
    )
    .await?;
    let (Some(id), Some(url)) = (created["file_id"].as_str(), created["upload_url"].as_str())
    else {
      return Err(Error::protocol(KIND, "an upload reply without a file ID"));
    };
    let mut put = HeaderMap::new();
    put.insert("x-ms-blob-type", HeaderValue::from_static("BlockBlob"));
    for (k, v) in created["upload_headers"].as_object().into_iter().flatten() {
      if let (Ok(k), Some(Ok(v))) = (
        reqwest::header::HeaderName::from_bytes(k.as_bytes()),
        v.as_str().map(HeaderValue::from_str),
      ) {
        put.insert(k, v);
      }
    }
    crate::http::put_bytes(KIND, url, put, data, Duration::from_secs(600)).await?;
    let done = format!("{files}/{id}/uploaded");
    let started = Instant::now();
    loop {
      let reply = crate::http::post_json_within(
        KIND,
        &done,
        self.headers(None)?,
        &json!({}),
        Duration::from_secs(60),
      )
      .await?;
      match reply["status"].as_str() {
        Some("success") => return Ok(id.to_owned()),
        Some("retry") if started.elapsed() < Duration::from_secs(60) => {
          tokio::time::sleep(Duration::from_millis(500)).await
        }
        _ => {
          let why = reply["error_message"]
            .as_str()
            .unwrap_or("the upload was not accepted");
          return Err(Error::protocol(KIND, format!("upload of `{name}`: {why}")));
        }
      }
    }
  }

  /// A file in OpenAI's Files API (`purpose: user_data`), to expire after
  /// `UPLOAD_EXPIRES`.
  async fn files_upload(
    &self,
    media_type: &str,
    name: &str,
    data: Vec<u8>,
    key: &str,
  ) -> Result<String> {
    let boundary = format!("stitch-{}", &key.replace(['/', '+', '='], "")[..16]);
    let mut body = Vec::with_capacity(data.len() + 1024);
    let field = |body: &mut Vec<u8>, name: &str, value: &str| {
      body.extend_from_slice(
        format!(
          "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .as_bytes(),
      );
    };
    field(&mut body, "purpose", "user_data");
    field(&mut body, "expires_after[anchor]", "created_at");
    field(
      &mut body,
      "expires_after[seconds]",
      &UPLOAD_EXPIRES.as_secs().to_string(),
    );
    let filename: String = name
      .chars()
      .map(|c| if c == '"' || c.is_control() { '_' } else { c })
      .collect();
    body.extend_from_slice(
      format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"{filename}\"\r\nContent-Type: {media_type}\r\n\r\n"
      )
      .as_bytes(),
    );
    body.extend_from_slice(&data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let reply = crate::http::post_bytes_json(
      KIND,
      &format!("{}/files", self.base_url.trim_end_matches('/')),
      self.headers(None)?,
      &format!("multipart/form-data; boundary={boundary}"),
      body,
      Duration::from_secs(600),
    )
    .await?;
    Ok(
      reply["id"]
        .as_str()
        .ok_or_else(|| Error::protocol(KIND, "an upload reply without a file ID"))?
        .to_owned(),
    )
  }
}

/// The name of the host's tool that watches a video for a model that takes
/// none (frames and sound; Stitch's node offers it to a model that hears).
pub const READ_VIDEO: &str = "read_video";

/// How an endpoint takes files (`Responses::uploads`).
enum Uploads {
  None,
  /// OpenAI's Files API (`POST {base}/files`, multipart).
  Files,
  /// ChatGPT's uploads, for the Codex backend (`Responses::chatgpt_upload`).
  ChatGpt,
}

/// The models that hear audio (`input_audio`, on the Responses API only),
/// by the start of their name, so dated snapshots and variants count:
/// GPT-6.3 Astra, the first (2026-12-11). A later model that hears is a
/// line here.
const HEARS_AUDIO: &[&str] = &["gpt-6.3-astra"];

/// Whether `model` hears audio sent to it (a provider's prefix, as in
/// `openai/gpt-6.3-astra`, aside).
pub fn reads_audio(model: &str) -> bool {
  let m = model
    .rsplit('/')
    .next()
    .unwrap_or(model)
    .to_ascii_lowercase();
  HEARS_AUDIO.iter().any(|p| m.starts_with(p))
}

/// The audio types the Responses API takes as files (checked live
/// 2026-12-11; FLAC and AIFF are refused). Raw PCM is left out: it needs
/// its sample rate, which nothing records.
const AUDIO_TYPES: &[&str] = &[
  "audio/wav",
  "audio/mpeg",
  "audio/mp4",
  "audio/webm",
  "audio/ogg",
];

/// Audio up to this size goes inline: the API takes a data URL of 50 MiB,
/// base64 and prefix included.
pub const AUDIO_INLINE_MAX: u64 = 36 << 20;
/// ChatGPT's limit for an upload (the Files API's is 100 MiB); a request's
/// audio stops below both (`AUDIO_REQUEST_MAX`).
const CHATGPT_UPLOAD_MAX: u64 = 512 << 20;
/// The audio one request carries, by the files' sizes. The API's limit is
/// 64 MiB of *decoded* audio, which a compressed file may pass under this;
/// the API then refuses it (`audio_too_large`).
const AUDIO_REQUEST_MAX: u64 = 64 << 20;
/// How long an uploaded file lives, and how long this process uses it
/// again (a day less).
const UPLOAD_EXPIRES: Duration = Duration::from_secs(7 * 24 * 3600);
const UPLOAD_KEPT: Duration = Duration::from_secs(6 * 24 * 3600);

fn uploaded() -> &'static Mutex<HashMap<String, (String, Instant)>> {
  static UPLOADS: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
  UPLOADS.get_or_init(Default::default)
}

/// A file's first bytes, for its signature.
fn head(path: &Path) -> Vec<u8> {
  use std::io::Read;
  let mut head = Vec::with_capacity(16);
  if let Ok(f) = std::fs::File::open(path) {
    let _ = f.take(16).read_to_end(&mut head);
  }
  head
}

/// What an audio file becomes in a request, by its place (message, content).
enum Hear {
  Inline {
    media_type: String,
    path: PathBuf,
    named: String,
  },
  Upload {
    media_type: String,
    name: String,
    path: PathBuf,
    bytes: u64,
    named: String,
  },
  Note(String),
}
type Hearing = HashMap<(usize, usize), Hear>;
/// The parts each audio file goes as, by its place.
type Heard = HashMap<(usize, usize), Vec<Value>>;
#[derive(Default)]
struct State {
  response: Option<Value>,
  calls: std::collections::BTreeMap<String, String>,
  completed: std::collections::BTreeMap<u64, Value>,
  streamed_output: bool,
}
impl State {
  fn event(&mut self, e: SseEvent, emit: &mut (dyn FnMut(Event) + Send)) -> Result<()> {
    if e.data.trim() == "[DONE]" {
      return Ok(());
    }
    let v: Value =
      serde_json::from_str(&e.data).map_err(|_| Error::protocol(KIND, "invalid stream JSON"))?;
    let text = |key: &str| v[key].as_str().unwrap_or_default().to_owned();
    match v["type"]
      .as_str()
      .unwrap_or(e.event.as_deref().unwrap_or_default())
    {
      "response.output_text.delta" => {
        self.streamed_output = true;
        emit(Event::Text(text("delta")));
      }
      "response.output_item.done" => {
        let index = v["output_index"]
          .as_u64()
          .ok_or_else(|| Error::protocol(KIND, "completed item without output index"))?;
        if !v["item"].is_object() {
          return Err(Error::protocol(KIND, "invalid completed output item"));
        }
        self.completed.insert(index, v["item"].clone());
      }
      "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
        emit(Event::Thinking(text("delta")))
      }
      "response.output_item.added" if v["item"]["type"] == "function_call" => {
        self.streamed_output = true;
        let item = &v["item"];
        let id = item["call_id"].as_str().unwrap_or_default().to_owned();
        self.calls.insert(
          item["id"].as_str().unwrap_or_default().to_owned(),
          id.clone(),
        );
        emit(Event::ToolCallStart {
          id,
          name: item["name"].as_str().unwrap_or_default().to_owned(),
        });
      }
      "response.function_call_arguments.delta" => {
        let id = self
          .calls
          .get(&text("item_id"))
          .ok_or_else(|| Error::protocol(KIND, "tool delta without call"))?;
        emit(Event::ToolCallInput {
          id: id.clone(),
          partial: text("delta"),
        });
      }
      "response.completed" | "response.incomplete" => {
        self.response = Some(v["response"].clone());
      }
      "response.failed" | "error" => {
        // Its error, when it says one: `response.error` or the event's
        // own `code` and `message`.
        let e = v
          .get("response")
          .and_then(|r| r.get("error"))
          .filter(|e| e.is_object())
          .unwrap_or(&v);
        let code = e.get("code").and_then(Value::as_str).unwrap_or("");
        let message = e.get("message").and_then(Value::as_str).unwrap_or("");
        if code.is_empty() && message.is_empty() {
          return Err(Error::protocol(KIND, "response failed"));
        }
        let body = json!({"error": {"type": code, "code": code, "message": message}}).to_string();
        let usage = matches!(
          code,
          "insufficient_quota" | "usage_limit_reached" | "usage_not_included"
        );
        return Err(match usage {
          true => {
            crate::http::out_of_usage(KIND, 429, &HeaderMap::new(), &body, crate::http::now_secs())
              .unwrap_or_else(|| crate::http::api_error(KIND, 429, &body))
          }
          false => crate::http::api_error(KIND, 500, &body),
        });
      }
      _ => {}
    }
    Ok(())
  }
  fn finish(self, requested: &str) -> Result<Response> {
    let v = self
      .response
      .ok_or_else(|| Error::cut(KIND, "stream ended before response completed"))?;
    let output = v["output"]
      .as_array()
      .ok_or_else(|| Error::protocol(KIND, "missing response output"))?;
    // Some streams deliver completed items individually but leave the
    // terminal output empty. Keep their exact native form (reasoning and
    // tool calls included), ordered by output_index, never concatenated
    // with a terminal snapshot that already contains them.
    let completed: Vec<_> = self.completed.into_values().collect();
    let output = if output.is_empty() {
      &completed
    } else {
      output
    };
    if output.is_empty() && self.streamed_output {
      return Err(Error::protocol(
        KIND,
        "streamed output missing from completed response",
      ));
    }
    let model = v["model"].as_str().unwrap_or(requested).to_owned();
    let mut content = Vec::new();
    let mut stop = match v["status"].as_str() {
      Some("completed") => StopReason::EndTurn,
      Some("incomplete") => match v
        .pointer("/incomplete_details/reason")
        .and_then(Value::as_str)
      {
        Some("max_output_tokens") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::Refusal { category: None },
        reason => StopReason::Other(reason.unwrap_or("incomplete").into()),
      },
      _ => return Err(Error::protocol(KIND, "invalid terminal response status")),
    };
    for item in output {
      match item["type"].as_str() {
        Some("message") => {
          for part in item["content"].as_array().into_iter().flatten() {
            if part["type"] == "output_text" {
              content.push(Content::Text(
                part["text"].as_str().unwrap_or_default().into(),
              ));
            }
            if part["type"] == "refusal" {
              stop = StopReason::Refusal { category: None };
            }
          }
        }
        Some("function_call") => {
          let args = item["arguments"].as_str().unwrap_or("{}");
          content.push(Content::ToolCall {
            id: item["call_id"].as_str().unwrap_or_default().into(),
            name: item["name"].as_str().unwrap_or_default().into(),
            input: crate::decode_tool_input(
              serde_json::from_str(args)
                .map_err(|_| Error::protocol(KIND, "invalid tool arguments"))?,
            ),
          });
          if stop == StopReason::EndTurn {
            stop = StopReason::ToolUse;
          }
        }
        _ => {}
      }
    }
    let n = |p: &str| v.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    // `input_tokens` counts those read from and written to the cache too.
    let cached = n("/usage/input_tokens_details/cached_tokens");
    let written = n("/usage/input_tokens_details/cache_write_tokens");
    Ok(Response {
      model: model.clone(),
      content,
      stop,
      native: Some(Native {
        provider: KIND.into(),
        model,
        content: json!(output),
      }),
      usage: Usage {
        input_tokens: n("/usage/input_tokens").saturating_sub(cached + written),
        output_tokens: n("/usage/output_tokens"),
        cache_read_tokens: cached,
        cache_write_tokens: written,
        cache_write_1h_tokens: 0,
      },
      cost: None,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Message;
  #[test]
  fn an_image_goes_as_its_bytes_say() {
    let p = Responses::codex("token".into(), "account".into());
    let r = Request::new(
      "model",
      vec![Message::user(vec![crate::media::png_labelled_jpeg()])],
    );
    let b = p.body(&r);
    let url = b["input"][0]["content"][0]["image_url"].as_str().unwrap();
    assert!(url.starts_with("data:image/png;base64,"), "{url}");
  }

  /// An audio file in a temporary directory, as a blob is.
  fn audio_file(dir: &Path, name: &str, bytes: &[u8], media_type: &str) -> Content {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    Content::File {
      media_type: media_type.into(),
      name: Some(name.into()),
      path,
      bytes: bytes.len() as u64,
    }
  }

  fn texts(v: &Value) -> Vec<String> {
    v.as_array()
      .unwrap()
      .iter()
      .filter_map(|p| p["text"].as_str().map(str::to_owned))
      .collect()
  }

  #[tokio::test]
  async fn a_model_that_hears_gets_the_latest_recordings_and_notes_for_the_rest() {
    let dir = std::env::temp_dir().join(format!("stitch-hear-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mp3 = b"ID3\x04\0\0\0\0\0\0song";
    let old = audio_file(&dir, "old.mp3", mp3, "audio/mpeg");
    // Labelled MP3 by its name, AIFF by its bytes: a note.
    let aiff = audio_file(&dir, "track.mp3", b"FORM\0\0\0\0AIFF", "audio/mpeg");
    let new = audio_file(
      &dir,
      "new.m4a",
      b"\0\0\0\x18ftypM4A \0\0\0\0",
      "audio/x-m4a",
    );
    let messages = vec![
      Message::user(vec![old, Content::Text("first".into())]),
      Message::user(vec![Content::Text("listen".into()), new, aiff]),
    ];
    let p = Responses::codex("token".into(), "account".into());
    let mut r = Request::new("gpt-6.3-astra", messages.clone());
    let heard = p.heard(p.hearing(&r.model, &messages)).await.unwrap();
    let b = p.body_with(&r, &messages, &heard);
    let first = &b["input"][0]["content"];
    assert!(texts(first)[0].contains("`old.mp3`"), "{first}");
    assert!(texts(first)[0].contains("not sent again"), "{first}");
    let second = &b["input"][1]["content"];
    assert_eq!(second[1]["text"], "[Audio `new.m4a` (audio/mp4):]");
    let url = second[2]["audio_url"].as_str().unwrap();
    assert!(url.starts_with("data:audio/mp4;base64,"), "{url}");
    assert!(
      second[3]["text"]
        .as_str()
        .unwrap()
        .contains("not audio/aiff")
    );
    assert_eq!(second.as_array().unwrap().len(), 4);

    // FLAC: uploaded on the Codex backend, which takes it by file; a note
    // on the public API, which refuses it inline.
    let flac = vec![Message::user(vec![audio_file(
      &dir,
      "song.flac",
      b"fLaC\0\0\0\x22",
      "audio/flac",
    )])];
    assert!(matches!(
      p.hearing(&r.model, &flac).get(&(0, 0)),
      Some(Hear::Upload { media_type, .. }) if media_type == "audio/flac"
    ));
    let api = Responses::new("https://api.openai.com/v1", "key".into());
    assert!(matches!(
      api.hearing(&r.model, &flac).get(&(0, 0)),
      Some(Hear::Note(n)) if n.contains("not audio/flac")
    ));

    // Too large for inline where there are no uploads: a note.
    let mut small = Responses::new("https://api.x.ai/v1", "key".into());
    small.audio_inline_max = 4;
    let heard = small
      .heard(small.hearing(&r.model, &messages))
      .await
      .unwrap();
    let b = small.body_with(&r, &messages, &heard);
    assert!(texts(&b["input"][1]["content"])[1].contains("too large"));

    // A model that does not hear: every recording a note, none read.
    r.model = "gpt-6.2-astra".into();
    assert!(p.hearing(&r.model, &messages).is_empty());
    let b = p.body(&r);
    assert!(texts(&b["input"][1]["content"])[1].contains("cannot read it"));
    std::fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn a_video_points_to_read_video_where_it_is_offered() {
    let video = Content::File {
      media_type: "video/mp4".into(),
      name: Some("clip.mp4".into()),
      path: "/nonexistent/clip.mp4".into(),
      bytes: 10,
    };
    let p = Responses::codex("token".into(), "account".into());
    let mut r = Request::new("gpt-6.3-astra", vec![Message::user(vec![video])]);
    let b = p.body(&r);
    assert!(texts(&b["input"][0]["content"])[0].contains("cannot read it"));
    r.tools.push(crate::ToolDef {
      name: READ_VIDEO.into(),
      description: String::new(),
      input_schema: json!({"type": "object"}),
    });
    let b = p.body(&r);
    let note = &texts(&b["input"][0]["content"])[0];
    assert!(
      note.contains("`clip.mp4`") && note.contains("read_video"),
      "{note}"
    );
  }

  #[test]
  fn which_models_hear() {
    assert!(reads_audio("gpt-6.3-astra"));
    assert!(reads_audio("gpt-6.3-astra-2026-12-11"));
    assert!(reads_audio("openai/GPT-6.3-Astra"));
    assert!(!reads_audio("gpt-6.2-astra"));
    assert!(!reads_audio("gpt-audio-1.5"));
  }

  #[test]
  fn codex_profile_and_native_replay() {
    let p = Responses::codex("token".into(), "account".into());
    let native = json!([{"type":"reasoning","encrypted_content":"opaque","summary":[]}]);
    let r = Request::new(
      "model",
      vec![Message {
        role: Role::Assistant,
        content: vec![],
        native: Some(Native {
          provider: KIND.into(),
          model: "model".into(),
          content: native.clone(),
        }),
      }],
    );
    let b = p.body(&r);
    assert_eq!(b["input"], native);
    assert_eq!(b["store"], false);
    assert!(b["instructions"].as_str().is_some_and(|s| !s.is_empty()));
    for k in ["max_output_tokens", "temperature", "prompt_cache_retention"] {
      assert!(b.get(k).is_none());
    }
    assert_eq!(p.headers(None).unwrap()["chatgpt-account-id"], "account");
    let mut api = Responses::new("https://api.openai.com/v1", "key".into());
    assert_eq!(api.body(&r)["max_output_tokens"], r.max_tokens);
    assert!(
      api
        .headers(None)
        .unwrap()
        .get("chatgpt-account-id")
        .is_none()
    );
    // A thread's requests share a cache key; Codex routes by its session.
    let mut r = r;
    r.cache_key = Some("thread-1".into());
    assert_eq!(p.body(&r)["prompt_cache_key"], "thread-1");
    assert_eq!(
      p.headers(Some("thread-1")).unwrap()["session-id"],
      "thread-1"
    );
    assert!(
      api
        .headers(Some("thread-1"))
        .unwrap()
        .get("session-id")
        .is_none()
    );
    assert!(api.body(&r).get("prompt_cache_options").is_none());
    api.cache_ttl = Some("30m".into());
    assert_eq!(api.body(&r)["prompt_cache_options"], json!({"ttl": "30m"}));
    let mut codex = p.clone();
    codex.cache_ttl = Some("30m".into());
    assert!(codex.body(&r).get("prompt_cache_options").is_none());
  }
  #[test]
  fn completed_items_survive_empty_terminal_output_and_replay() {
    let items = json!([
      {"id":"r","type":"reasoning","encrypted_content":"opaque","summary":[]},
      {"id":"m","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]},
      {"id":"f","type":"function_call","call_id":"call","name":"tool","arguments":"{\"x\":1}"}
    ]);
    for terminal in [json!([]), items.clone()] {
      let mut s = State::default();
      let mut send = |v: Value| {
        s.event(
          SseEvent {
            event: None,
            data: v.to_string(),
          },
          &mut |_| {},
        )
      };
      send(json!({"type":"response.output_text.delta","delta":"hello"})).unwrap();
      // Completion order need not be output order; repeated completion
      // events must not duplicate either text or tool calls.
      for i in [2, 0, 1, 1] {
        send(json!({"type":"response.output_item.done","output_index":i,"item":items[i]})).unwrap();
      }
      send(
        json!({"type":"response.completed","response":{"status":"completed","output":terminal}}),
      )
      .unwrap();
      let r = s.finish("model").unwrap();
      assert_eq!(r.text(), "hello");
      assert_eq!(r.stop, StopReason::ToolUse);
      assert_eq!(r.content.len(), 2);
      assert_eq!(r.native.as_ref().unwrap().content, items);
      let p = Responses::codex("token".into(), "account".into());
      let request = Request::new(
        "model",
        vec![Message {
          role: Role::Assistant,
          content: r.content,
          native: r.native,
        }],
      );
      assert_eq!(p.body(&request)["input"], items);
    }
  }

  #[test]
  fn streamed_output_without_completed_items_is_not_silently_lost() {
    for event in [
      json!({"type":"response.output_text.delta","delta":"hello"}),
      json!({"type":"response.output_item.added","item":{"id":"f","type":"function_call","call_id":"call","name":"tool"}}),
    ] {
      let mut s = State::default();
      for v in [
        event,
        json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
      ] {
        s.event(
          SseEvent {
            event: None,
            data: v.to_string(),
          },
          &mut |_| {},
        )
        .unwrap();
      }
      assert!(s.finish("model").is_err());
    }
  }

  #[test]
  fn stream_terminal_usage_tools_and_errors() {
    let mut s = State::default();
    let mut events = Vec::new();
    let mut send = |v: Value| {
      s.event(
        SseEvent {
          event: None,
          data: v.to_string(),
        },
        &mut |e| events.push(e),
      )
    };
    send(json!({"type":"response.output_text.delta","delta":"hello"})).unwrap();
    send(json!({"type":"response.completed","response":{"status":"completed","model":"actual","output":[{"type":"message","content":[{"type":"output_text","text":"hello"}]},{"type":"function_call","call_id":"call","name":"tool","arguments":"{}"}],"usage":{"input_tokens":10,"output_tokens":3,"input_tokens_details":{"cached_tokens":4,"cache_write_tokens":1}}}})).unwrap();
    let r = s.finish("requested").unwrap();
    assert_eq!(r.model, "actual");
    assert_eq!(r.text(), "hello");
    assert_eq!(r.stop, StopReason::ToolUse);
    assert_eq!(
      (
        r.usage.input_tokens,
        r.usage.cache_read_tokens,
        r.usage.cache_write_tokens
      ),
      (5, 4, 1)
    );
    assert_eq!(events.len(), 1);
    assert!(State::default().finish("m").is_err());
    assert!(
      State::default()
        .event(
          SseEvent {
            event: None,
            data: json!({"type":"response.failed"}).to_string()
          },
          &mut |_| {}
        )
        .is_err()
    );
  }

  #[test]
  fn developer_content_goes_as_developer_role_on_openai_and_user_on_grok() {
    let r = Request::new(
      "gpt-5",
      vec![Message::user(vec![
        Content::Developer("Updated AGENTS.md".into()),
        Content::Text("go".into()),
      ])],
    );
    let openai = Responses::new("https://api.openai.com/v1", "k".into());
    let body = openai.body(&r);
    let items = body["input"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{items:?}");
    assert_eq!(items[0]["role"], "developer");
    assert_eq!(items[0]["content"][0]["type"], "input_text");
    assert_eq!(items[0]["content"][0]["text"], "Updated AGENTS.md");
    assert_eq!(items[1]["role"], "user");
    assert_eq!(items[1]["content"][0]["text"], "go");

    let codex = Responses::codex("t".into(), "acct".into());
    let codex_items = codex.body(&r)["input"].as_array().unwrap().clone();
    assert_eq!(codex_items.len(), 2, "{codex_items:?}");
    assert_eq!(codex_items[0]["role"], "developer");
    assert_eq!(codex_items[1]["role"], "user");

    let mut grok = Responses::new("https://api.x.ai/v1", "k".into());
    grok.grok = true;
    let grok_items = grok.body(&r)["input"].as_array().unwrap().clone();
    assert_eq!(grok_items.len(), 1, "{grok_items:?}");
    assert_eq!(grok_items[0]["role"], "user");
    assert_eq!(grok_items[0]["content"][0]["text"], "Updated AGENTS.md");
    assert_eq!(grok_items[0]["content"][1]["text"], "go");

    // Arbitrary third-party and local compatibility Responses endpoints default
    // to user role unless explicitly opted in.
    for url in [
      "https://proxy.example.com/v1",
      "http://localhost.example.com/v1",
      "http://127.0.0.1:8080/v1",
      "https://api.openai.com.example.com/v1",
    ] {
      let third = Responses::new(url, "k".into());
      assert!(!third.developer_role, "{url}");
      assert_eq!(third.body(&r)["input"][0]["role"], "user", "{url}");
    }
    let mut opted_in = Responses::new("https://proxy.example.com/v1", "k".into());
    opted_in.developer_role = true;
    assert_eq!(opted_in.body(&r)["input"][0]["role"], "developer");
  }
}
