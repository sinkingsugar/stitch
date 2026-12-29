//! Watching a video for a model that hears and sees but takes no video
//! (design §2.3, "Video by a tool"): `read_video` returns a span of it as
//! frames, each told its time, and that span's sound. A video attachment is
//! told to the model with its `vid:` ID, length and size (`describe`), so
//! the model knows what it can ask for.
//!
//! The reading is a backend's, behind one interface (`backend::open`, then
//! the source's `frames` and `sound`): AVFoundation on Apple platforms
//! (`apple.rs`: the app and a Mac need nothing installed), ffmpeg elsewhere
//! (`ffmpeg.rs`). The span, the frames' times, their labels and the tool's
//! answer are shared.

use std::path::Path;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{Value, json};
use stitch_providers::ToolDef;
use stitch_store::BlobStore;

use crate::tools::{ToolImage, ToolOutcome};

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_vendor = "apple")]
use apple as backend;
#[cfg(not(target_vendor = "apple"))]
mod ffmpeg;
#[cfg(not(target_vendor = "apple"))]
use ffmpeg as backend;

pub(crate) const TOOL: &str = stitch_providers::READ_VIDEO;
/// Most frames one call returns.
const MAX_FRAMES: usize = 24;
/// An overview's rate (GPT-6.3 Astra's own in ChatGPT), lowered so a long
/// span keeps `OVERVIEW_FRAMES`.
const OVERVIEW_FPS: f64 = 1.5;
const OVERVIEW_FRAMES: f64 = 16.0;
/// A close-up's usual rate, for the description.
const CLOSE_FPS: f64 = 8.0;
const MAX_FPS: f64 = 30.0;
/// A frame's short side by default, in pixels: an overview's, and a
/// close-up's (a rate of `CLOSE_FROM_FPS` or more, or a span given by its
/// start or end of `CLOSE_SPAN` or less), as Astra asks them in ChatGPT.
const OVERVIEW_SIDE: u32 = 225;
const CLOSE_SIDE: u32 = 140;
const CLOSE_FROM_FPS: f64 = 4.0;
const CLOSE_SPAN: f64 = 60.0;
/// The short side one may ask for.
const MIN_SIDE: u32 = 64;
const MAX_SIDE: u32 = 720;
/// The longest span one call reads: its sound, 16 kHz mono 16-bit WAV, is
/// then 19 MB, under what a request carries inline.
const MAX_SPAN: f64 = 600.0;
/// The sound's sample rate (mono, 16-bit).
const SOUND_RATE: u32 = 16_000;

/// Whether a model is offered `read_video`: those that hear (whose sound
/// track it can return), which take no video themselves.
pub(crate) fn offered(model: &str) -> bool {
  stitch_providers::reads_audio(model)
}

pub(crate) fn definition() -> ToolDef {
  ToolDef {
    name: TOOL.into(),
    description: format!(
      "Watch part of a video: frames of the span you ask (each labelled `[frame at Ns]`, \
       at most {MAX_FRAMES} a call), and that span's sound as audio you hear. Name an \
       attached video by its ID (`vid:…`, shown with it, with its length and size), or give \
       a video file's path on this machine. Start with an overview (no start, end or fps: \
       {OVERVIEW_FPS} frames a second, {OVERVIEW_FRAMES} at most, at {OVERVIEW_SIDE} px, \
       with the whole span's sound); it is often enough. Then, only for a moment it leaves \
       unclear (fast motion, a detail), a close-up: a span of a second or two at a higher \
       fps (about {CLOSE_FPS}), small frames ({CLOSE_SIDE} px), no sound. Do not sweep the \
       whole video with close-ups, and do not read its sound again: you heard it with the \
       overview. Ask a larger `resolution` only to read small detail (text). Each call \
       costs a step: a few in all are usually enough. A span is {} minutes at most.",
      MAX_SPAN as u64 / 60
    ),
    input_schema: json!({
      "type": "object", "additionalProperties": false,
      "properties": {
        "attachment": {"type": "string", "description": "The video's ID (`vid:…`), or a path on this machine (absolute, `~/…`, or relative)."},
        "start": {"type": "number", "minimum": 0, "description": "Where the span starts, in seconds (default 0)."},
        "end": {"type": "number", "minimum": 0, "description": "Where it ends, in seconds (default: the video's end, within the longest span)."},
        "fps": {"type": "number", "exclusiveMinimum": 0, "maximum": MAX_FPS, "description": format!("Frames a second (default {OVERVIEW_FPS}, {OVERVIEW_FRAMES} frames at most); lowered when the span would pass {MAX_FRAMES} frames.")},
        "resolution": {"type": "integer", "minimum": MIN_SIDE, "maximum": MAX_SIDE, "description": format!("The frames' short side at most, in pixels (default {OVERVIEW_SIDE}; {CLOSE_SIDE} for a close-up: fps {CLOSE_FROM_FPS} or more, or a start or end given and a span of {CLOSE_SPAN} s or less).")},
        "modalities": {"type": "array", "items": {"enum": ["frames", "audio"]}, "maxItems": 2, "description": "What to return: frames, audio or both (default: both for an overview, frames for a close-up); [] for the video's length and size alone."}
      },
      "required": ["attachment"]
    }),
  }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
  attachment: String,
  #[serde(default)]
  start: Option<f64>,
  #[serde(default)]
  end: Option<f64>,
  #[serde(default)]
  fps: Option<f64>,
  #[serde(default)]
  resolution: Option<u32>,
  #[serde(default)]
  modalities: Option<Vec<String>>,
}

/// What the backend says of a video.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Probe {
  pub seconds: f64,
  pub width: u32,
  pub height: u32,
  pub sound: bool,
}

impl Probe {
  pub(crate) fn describe(&self) -> String {
    format!(
      "{:.1} s, {}×{}, {}",
      self.seconds,
      self.width,
      self.height,
      if self.sound { "with sound" } else { "silent" }
    )
  }
}

/// The backend's account of the video at `path`.
pub(crate) fn probe(path: &Path) -> Result<Probe, String> {
  backend::open(path).map(|s| s.probe)
}

/// A stored video's line for the model, by its blob (probed once per
/// process): `vid:…`, its length, size and sound, or what keeps it from
/// being probed.
pub(crate) fn describe(blobs: &BlobStore, hash: &stitch_records::BlobHash) -> String {
  static SEEN: Mutex<Vec<(stitch_records::BlobHash, String)>> = Mutex::new(Vec::new());
  if let Some((_, d)) = SEEN.lock().expect("probes").iter().find(|(h, _)| h == hash) {
    return d.clone();
  }
  let d = match probe(&blobs.path(hash)) {
    Ok(p) => p.describe(),
    Err(e) => backend::unavailable(e),
  };
  let mut seen = SEEN.lock().expect("probes");
  if seen.len() > 256 {
    seen.remove(0);
  }
  seen.push((*hash, d.clone()));
  d
}

/// A video's short ID, for `read_video`.
pub(crate) fn short_id(hash: &stitch_records::BlobHash) -> String {
  format!("vid:{}", &hash.hex()[..12])
}

/// ChatGPT's video connector, where the thread's model is on a ChatGPT
/// subscription whose account lists it
/// (`stitch_providers::Responses::video_connector`): the provider, and
/// the connector's view tool.
pub(crate) struct Connector {
  pub provider: stitch_providers::Responses,
  pub tool: String,
}

/// The connector for a loop on `model` (`provider/model`): its provider
/// resolved as a turn's is, when that is a ChatGPT subscription listing
/// the connector.
pub(crate) async fn connector(
  shared: Option<std::sync::Arc<crate::node::Shared>>,
  model: &str,
) -> Option<Connector> {
  let s = shared?;
  let (provider, _, _) = s
    .config
    .resolve_authenticated(&s.data, Some(model))
    .await
    .ok()?;
  let stitch_providers::Provider::Responses(provider) = provider else {
    return None;
  };
  let tool = provider.video_connector().await?;
  Some(Connector { provider, tool })
}

/// The frames and sound `read_video` asks for. `base` is where relative
/// paths start, `aliases` what other nodes' paths of the place name here.
/// Through `connector` when there is one and it answers; else (or when it
/// fails) read here, by this platform's backend.
pub(crate) async fn read(
  input: &Value,
  blobs: &BlobStore,
  scratch: &Path,
  base: &Path,
  aliases: &crate::place::Aliases,
  connector: Option<Connector>,
  kept: &crate::kept::Kept,
) -> ToolOutcome {
  let req: Read = match serde_json::from_value(input.clone()) {
    Ok(r) => r,
    Err(e) => return ToolOutcome::err(e.to_string()),
  };
  let wanted = req.attachment.trim();
  let (path, name, stored) = if wanted.starts_with("vid:") {
    match crate::images::resolve(blobs, wanted) {
      Some(h) => (blobs.path(&h), short_id(&h), true),
      None => {
        return ToolOutcome::err(format!(
          "no video {wanted} here: use the `vid:` ID shown with it"
        ));
      }
    }
  } else {
    let p = aliases
      .map(wanted)
      .unwrap_or_else(|| crate::viewer::resolve(wanted, base));
    // The path as it is read, an alias's included.
    if let Some(why) = kept.refuses(&p) {
      return ToolOutcome::err(why);
    }
    let name = p
      .file_name()
      .map(|n| n.to_string_lossy().into_owned())
      .unwrap_or_else(|| wanted.to_owned());
    // Read from a copy made through `kept` when anything is kept from the
    // thread: the path is handed on (a decoder, a connector's upload) and
    // opened later, and a link put there meanwhile would be followed.
    let p = if kept.is_empty() {
      p
    } else {
      let (from, kept, scratch) = (p.clone(), kept.clone(), scratch.to_owned());
      let copied = tokio::task::spawn_blocking(move || -> Result<std::path::PathBuf, String> {
        let err = |e: std::io::Error| format!("{}: {e}", from.display());
        let mut src = kept.open(&from).map_err(err)?;
        std::fs::create_dir_all(&scratch).map_err(err)?;
        let ext = from.extension().and_then(|e| e.to_str()).unwrap_or("bin");
        let tmp = tempfile::Builder::new()
          .prefix("video-")
          .suffix(&format!(".{ext}"))
          .tempfile_in(&scratch)
          .map_err(err)?;
        let (mut file, path) = tmp.keep().map_err(|e| err(e.error))?;
        std::io::copy(&mut src, &mut file).map_err(err)?;
        Ok(path)
      })
      .await;
      match copied {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return ToolOutcome::err(e),
        Err(e) => return ToolOutcome::err(e.to_string()),
      }
    };
    (p, format!("`{name}`"), false)
  };
  let mut failed = None;
  if let Some(c) = connector {
    match remote(&c, &path, &name, stored, &req, blobs, scratch).await {
      Ok(out) => return out,
      Err(e) => failed = Some(e),
    }
  }
  let (blobs, scratch) = (blobs.clone(), scratch.to_owned());
  let made = tokio::task::spawn_blocking(move || cut(&path, &name, &req, &blobs, &scratch)).await;
  match (made, failed) {
    (Ok(Ok(mut out)), Some(f)) => {
      out.output = format!(
        "{} (Read here: the video connector failed: {f}.)",
        out.output
      );
      out
    }
    (Ok(Ok(out)), None) => out,
    (Ok(Err(e)), None) => ToolOutcome::err(e),
    (Ok(Err(e)), Some(f)) => ToolOutcome::err(format!("{e} (and the video connector: {f})")),
    (Err(e), _) => ToolOutcome::err(e.to_string()),
  }
}

/// What a call reads: its span, the frames' times, rate and short side,
/// and whether it wants frames and sound.
#[derive(Debug, PartialEq)]
struct Plan {
  start: f64,
  end: f64,
  fps: f64,
  times: Vec<f64>,
  side: u32,
  frames: bool,
  sound: bool,
}

/// The call's plan: `start` and `end` within the video and `MAX_SPAN`;
/// the rate asked (else `OVERVIEW_FPS`) lowered to keep `MAX_FRAMES`; an
/// overview's defaults (`OVERVIEW_SIDE`, frames and sound), or a
/// close-up's (`CLOSE_SIDE`, frames) for a high rate or a span given
/// (by its start or end) of a minute or less.
fn plan(seconds: f64, req: &Read) -> Result<Plan, String> {
  let start = req.start.unwrap_or(0.0).max(0.0);
  if seconds > 0.0 && start >= seconds {
    return Err(format!(
      "start {start} s is past the video's end ({seconds:.1} s)"
    ));
  }
  let mut end = req.end.unwrap_or(f64::INFINITY);
  if seconds > 0.0 {
    end = end.min(seconds);
  }
  end = end.min(start + MAX_SPAN);
  if !end.is_finite() || end <= start {
    return Err(format!("the span {start}–{end} s is empty"));
  }
  let span = end - start;
  let spanned = req.start.is_some() || req.end.is_some();
  let close = req.fps.is_some_and(|f| f >= CLOSE_FROM_FPS) || (spanned && span <= CLOSE_SPAN);
  let fps = req
    .fps
    .unwrap_or(OVERVIEW_FPS.min(OVERVIEW_FRAMES / span))
    .clamp(0.001, MAX_FPS)
    .min(MAX_FRAMES as f64 / span);
  let (mut frames, mut sound) = (true, !close);
  if let Some(m) = &req.modalities {
    if let Some(bad) = m.iter().find(|m| *m != "frames" && *m != "audio") {
      return Err(format!(
        "modalities takes \"frames\" and \"audio\", not {bad:?}"
      ));
    }
    frames = m.iter().any(|m| m == "frames");
    sound = m.iter().any(|m| m == "audio");
  }
  let n = ((span * fps).floor() as usize).clamp(1, MAX_FRAMES);
  let times = match frames {
    true => (0..n).map(|i| start + i as f64 / fps).collect(),
    false => Vec::new(),
  };
  let side = req
    .resolution
    .unwrap_or(if close { CLOSE_SIDE } else { OVERVIEW_SIDE })
    .clamp(MIN_SIDE, MAX_SIDE);
  Ok(Plan {
    start,
    end,
    fps,
    times,
    side,
    frames,
    sound,
  })
}

/// A frame's size for a video of `width`×`height` with its short side at
/// most `side` (never larger than the video; even, as encoders want).
fn frame_size(width: u32, height: u32, side: u32) -> (u32, u32) {
  if width == 0 || height == 0 {
    return ((side * 16 / 9) & !1, side & !1);
  }
  let short = width.min(height);
  if short <= side {
    return (width, height);
  }
  // The short side even, the long one as the video's shape gives it,
  // rounded up to even: a box AVFoundation fits the frame in by its short
  // side (it keeps the shape: a pixel or two narrower), and ffmpeg's size.
  let to = (side & !1).max(2);
  let long = ((width.max(height) as f64 * to as f64 / short as f64 / 2.0).ceil() as u32 * 2).max(2);
  match width >= height {
    true => (long, to),
    false => (to, long),
  }
}

/// PCM samples (16-bit little-endian, interleaved) as a WAV file.
pub(crate) fn wav(pcm: &[u8], rate: u32, channels: u16) -> Vec<u8> {
  let len = pcm.len() as u32;
  let block = channels * 2;
  let mut out = Vec::with_capacity(44 + pcm.len());
  out.extend_from_slice(b"RIFF");
  out.extend_from_slice(&(36 + len).to_le_bytes());
  out.extend_from_slice(b"WAVEfmt ");
  out.extend_from_slice(&16u32.to_le_bytes());
  out.extend_from_slice(&1u16.to_le_bytes()); // PCM
  out.extend_from_slice(&channels.to_le_bytes());
  out.extend_from_slice(&rate.to_le_bytes());
  out.extend_from_slice(&(rate * block as u32).to_le_bytes());
  out.extend_from_slice(&block.to_le_bytes());
  out.extend_from_slice(&16u16.to_le_bytes());
  out.extend_from_slice(b"data");
  out.extend_from_slice(&len.to_le_bytes());
  out.extend_from_slice(pcm);
  out
}

/// A 16-bit PCM WAV's rate, channels and samples.
pub(crate) fn pcm_of(w: &[u8]) -> Option<(u32, u16, &[u8])> {
  if w.len() < 12 || &w[..4] != b"RIFF" || &w[8..12] != b"WAVE" {
    return None;
  }
  let (mut at, mut fmt) = (12, None);
  while at + 8 <= w.len() {
    let id = &w[at..at + 4];
    let len = u32::from_le_bytes(w[at + 4..at + 8].try_into().ok()?) as usize;
    let body = w.get(at + 8..(at + 8 + len).min(w.len()))?;
    match id {
      b"fmt " if body.len() >= 16 => {
        let format = u16::from_le_bytes([body[0], body[1]]);
        let bits = u16::from_le_bytes([body[14], body[15]]);
        if format != 1 || bits != 16 {
          return None;
        }
        let channels = u16::from_le_bytes([body[2], body[3]]);
        fmt = Some((u32::from_le_bytes(body[4..8].try_into().ok()?), channels));
      }
      b"data" => return fmt.map(|(r, c)| (r, c, body)),
      _ => {}
    }
    at += 8 + len + (len & 1);
  }
  None
}

/// A span's sound in pieces (the connector's pages) as one WAV: joined
/// when they are 16-bit PCM of one rate and channels, else the first.
fn join_wavs(pieces: &[Vec<u8>]) -> Option<Vec<u8>> {
  match pieces {
    [] => None,
    [one] => Some(one.clone()),
    _ => {
      let parts: Option<Vec<_>> = pieces.iter().map(|p| pcm_of(p)).collect();
      match parts {
        Some(parts) if parts.iter().all(|p| (p.0, p.1) == (parts[0].0, parts[0].1)) => {
          let pcm: Vec<u8> = parts.iter().flat_map(|p| p.2.iter().copied()).collect();
          Some(wav(&pcm, parts[0].0, parts[0].1))
        }
        _ => Some(pieces[0].clone()),
      }
    }
  }
}

/// The media type the connector reads a file as: MP4 (and QuickTime, the
/// same container) or WebM, by its signature; none for others.
fn container(path: &Path) -> Option<&'static str> {
  use std::io::Read as _;
  let mut head = [0u8; 12];
  std::fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
  match head {
    [_, _, _, _, b'f', b't', b'y', b'p', ..] => Some("video/mp4"),
    [0x1A, 0x45, 0xDF, 0xA3, ..] => Some("video/webm"),
    _ => None,
  }
}

/// Small desktop GGUF overview. Local backend only, never the remote connector.
pub(crate) struct Overview {
  pub frames: Vec<(f64, Vec<u8>)>,
  pub audio: Option<Vec<u8>>,
}
pub(crate) fn overview(path: &Path, hear: bool) -> Result<Overview, String> {
  if container(path).is_none() {
    return Err("Expected an MP4 or WebM video".into());
  }
  let source = backend::open(path)?;
  let p = &source.probe;
  if !(p.seconds > 0. && p.seconds <= 30.) {
    return Err("Send a video of at most 30 seconds".into());
  }
  let n = (p.seconds.ceil() as usize).min(6);
  let fps = n as f64 / p.seconds;
  let times: Vec<_> = (0..n).map(|i| i as f64 / fps).collect();
  let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
  let size = frame_size(p.width, p.height, 225);
  let frames = source.frames(0., p.seconds, fps, &times, size, dir.path())?;
  if frames.is_empty() {
    return Err("Video produced no frames".into());
  }
  let audio = if hear && p.sound {
    let file = dir.path().join("sound.wav");
    source.sound(0., p.seconds, &file)?;
    Some(std::fs::read(file).map_err(|e| e.to_string())?)
  } else {
    None
  };
  Ok(Overview { frames, audio })
}

/// What a call returns, from frames (each its time, bytes and type) and
/// sound (a WAV), by whichever reader made them.
struct Made<'a> {
  name: &'a str,
  about: String,
  plan: &'a Plan,
  frames: Vec<(f64, Vec<u8>, &'static str)>,
  wav: Option<Vec<u8>>,
  has_sound: bool,
  note: String,
}

/// Decimals for frame labels: enough that consecutive labels differ (0.1 s
/// up to ~5 fps, 0.01 s up to ~50, else 0.001 s), and more when the
/// connector's own frame times are closer than the step suggests.
fn label_decimals(fps: f64, times: impl Iterator<Item = f64>) -> usize {
  let times: Vec<f64> = times.collect();
  let gap = times
    .windows(2)
    .map(|w| (w[1] - w[0]).abs())
    .filter(|g| *g > 1e-9)
    .fold(f64::INFINITY, f64::min);
  let step = if fps > 0.0 { (1.0 / fps).min(gap) } else { gap };
  match step {
    s if s >= 0.19 => 1,
    s if s >= 0.019 => 2,
    _ => 3,
  }
}

fn answer(
  m: Made,
  req: &Read,
  seconds: f64,
  blobs: &BlobStore,
  scratch: &Path,
) -> Result<ToolOutcome, String> {
  let Plan {
    start,
    end,
    fps,
    side,
    ..
  } = *m.plan;
  let name = m.name;
  let mut images = Vec::new();
  let d = label_decimals(fps, m.frames.iter().map(|f| f.0));
  for (i, (at, bytes, media_type)) in m.frames.iter().enumerate() {
    let ext = media_type.rsplit('/').next().unwrap_or("jpg");
    let saved = crate::web::files::save(scratch, bytes, if ext == "jpeg" { "jpg" } else { ext })?;
    let label = match i {
      0 => format!("From read_video, {name} {start:.d$}–{end:.d$} s:\n[frame at {at:.d$} s]"),
      _ => format!("[frame at {at:.d$} s]"),
    };
    images.push(ToolImage {
      path: saved,
      media_type: (*media_type).into(),
      label: Some(label),
    });
  }
  if m.plan.frames && images.is_empty() {
    return Err(format!("no frames made of {name} {start:.1}–{end:.1} s"));
  }
  let mut attachments = Vec::new();
  let sound = match (&m.wav, m.plan.sound, m.has_sound) {
    (Some(w), _, _) => {
      let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
      let file = dir.path().join("sound.wav");
      std::fs::write(&file, w).map_err(|e| e.to_string())?;
      let (hash, bytes) = blobs.put_file(&file).map_err(|e| e.to_string())?;
      let clip = name.trim_matches('`').replace(':', "-");
      attachments.push(stitch_records::Attachment {
        hash,
        bytes,
        media_type: "audio/wav".into(),
        name: Some(format!("{clip} {start:.1}-{end:.1}s.wav")),
      });
      let rate = pcm_of(w).map(|p| p.0 / 1000).unwrap_or(16);
      format!("its sound ({rate} kHz WAV), which you hear")
    }
    (None, true, false) => "no sound: the video has none".into(),
    (None, true, true) => "no sound made of the span".into(),
    (None, false, _) => "no sound (not asked)".into(),
  };
  let clipped = match req.end {
    Some(e) if e > end + 0.05 && e <= seconds => {
      format!(" (a span is {} minutes at most)", MAX_SPAN as u64 / 60)
    }
    _ => String::new(),
  };
  let what = match (images.len(), m.plan.frames) {
    (_, false) => "no frames (not asked)".to_owned(),
    (n, true) => format!("{n} frames at {fps:.2} fps, {side} px short side"),
  };
  let follow = if images.is_empty() && attachments.is_empty() {
    ""
  } else {
    " They follow."
  };
  Ok(ToolOutcome {
    ok: true,
    output: format!(
      "{name} ({}): {start:.1}–{end:.1} s{clipped}, {what}; {sound}.{follow}{}",
      m.about, m.note
    ),
    images,
    attachments,
    ..ToolOutcome::default()
  })
}

/// Read here, by this platform's backend.
fn cut(
  path: &Path,
  name: &str,
  req: &Read,
  blobs: &BlobStore,
  scratch: &Path,
) -> Result<ToolOutcome, String> {
  let source = backend::open(path)?;
  let probe = source.probe.clone();
  let plan = plan(probe.seconds, req)?;
  let span = plan.end - plan.start;
  let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
  let frames = match plan.frames {
    true => {
      let size = frame_size(probe.width, probe.height, plan.side);
      source
        .frames(plan.start, span, plan.fps, &plan.times, size, dir.path())?
        .into_iter()
        .map(|(at, b)| (at, b, "image/jpeg"))
        .collect()
    }
    false => Vec::new(),
  };
  let wav = match plan.sound && probe.sound {
    true => {
      let file = dir.path().join("sound.wav");
      source.sound(plan.start, span, &file)?;
      Some(std::fs::read(&file).map_err(|e| e.to_string())?)
    }
    false => None,
  };
  answer(
    Made {
      name,
      about: probe.describe(),
      plan: &plan,
      frames,
      wav,
      has_sound: probe.sound,
      note: String::new(),
    },
    req,
    probe.seconds,
    blobs,
    scratch,
  )
}

/// Read by ChatGPT's video connector: the file (a blob, stored first when
/// it is a path) uploaded once, the span asked of its `video_view`.
async fn remote(
  c: &Connector,
  path: &Path,
  name: &str,
  stored: bool,
  req: &Read,
  blobs: &BlobStore,
  scratch: &Path,
) -> Result<ToolOutcome, String> {
  let (file, store) = (path.to_owned(), blobs.clone());
  // Its blob's path names its content: the upload is made once for it.
  let (blob, bytes, media_type, local) = tokio::task::spawn_blocking(move || {
    let media_type = container(&file).ok_or("not an MP4 or WebM file")?;
    let (blob, bytes) = match stored {
      true => (
        file.clone(),
        std::fs::metadata(&file).map_err(|e| e.to_string())?.len(),
      ),
      false => {
        let (h, n) = store.put_file(&file).map_err(|e| e.to_string())?;
        (store.path(&h), n)
      }
    };
    Ok::<_, String>((blob, bytes, media_type, probe(&file).ok()))
  })
  .await
  .map_err(|e| e.to_string())??;
  let upload_name = path
    .file_name()
    .map(|n| n.to_string_lossy().into_owned())
    .filter(|_| !stored)
    .unwrap_or_else(|| {
      let ext = if media_type == "video/webm" {
        "webm"
      } else {
        "mp4"
      };
      format!("{}.{ext}", name.replace(':', "-"))
    });
  let view = |ask: stitch_providers::VideoAsk| {
    let (blob, upload_name) = (blob.clone(), upload_name.clone());
    // Asked twice before reading here: a file just uploaded may not be
    // ready for the connector yet.
    async move {
      let mut tries = 0;
      loop {
        match c
          .provider
          .view_video(&c.tool, &blob, &upload_name, media_type, bytes, &ask)
          .await
        {
          Ok(seen) => return Ok(seen),
          Err(_) if tries == 0 => {
            tries += 1;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
          }
          Err(e) => return Err(e.to_string()),
        }
      }
    }
  };
  // Its length and size: this node's backend's, else the connector's.
  let probe = match local {
    Some(p) => p,
    None => {
      let seen = view(stitch_providers::VideoAsk {
        start: 0.0,
        end: None,
        fps: 1.0,
        resolution: CLOSE_SIDE,
        frames: false,
        audio: false,
      })
      .await?;
      let a = &seen.about;
      Probe {
        seconds: a["duration_seconds"].as_f64().unwrap_or(0.0),
        width: a["width"].as_u64().unwrap_or(0) as u32,
        height: a["height"].as_u64().unwrap_or(0) as u32,
        sound: a["has_audio"].as_bool().unwrap_or(false),
      }
    }
  };
  let plan = plan(probe.seconds, req)?;
  let seen = if plan.frames || (plan.sound && probe.sound) {
    view(stitch_providers::VideoAsk {
      start: plan.start,
      end: Some(plan.end),
      fps: plan.fps,
      resolution: plan.side,
      frames: plan.frames,
      audio: plan.sound && probe.sound,
    })
    .await?
  } else {
    stitch_providers::VideoSeen::default()
  };
  let note = match seen.cut_short {
    true => " (the connector had more pages than one call reads: ask a shorter span)".into(),
    false => String::new(),
  };
  let frames = seen
    .frames
    .into_iter()
    .take(MAX_FRAMES)
    .map(|(at, media, b)| {
      let media: &'static str = match media.as_str() {
        "image/jpeg" => "image/jpeg",
        "image/webp" => "image/webp",
        _ => "image/png",
      };
      (at, b, media)
    })
    .collect();
  let (name, scratch, store, req_end) =
    (name.to_owned(), scratch.to_owned(), blobs.clone(), req.end);
  let wav = join_wavs(&seen.audio);
  tokio::task::spawn_blocking(move || {
    let req = Read {
      attachment: String::new(),
      start: None,
      end: req_end,
      fps: None,
      resolution: None,
      modalities: None,
    };
    answer(
      Made {
        name: &name,
        about: format!("{}; read by ChatGPT's video connector", probe.describe()),
        plan: &plan,
        frames,
        wav,
        has_sound: probe.sound,
        note,
      },
      &req,
      probe.seconds,
      &store,
      &scratch,
    )
  })
  .await
  .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
  use super::*;

  fn req(start: Option<f64>, end: Option<f64>, fps: Option<f64>) -> Read {
    Read {
      attachment: "vid:0".into(),
      start,
      end,
      fps,
      resolution: None,
      modalities: None,
    }
  }

  #[test]
  fn the_span_and_its_frames() {
    // A short clip, whole: an overview, 1.5 a second, small, with sound.
    let p = plan(6.0, &req(None, None, None)).unwrap();
    assert_eq!((p.start, p.end, p.fps, p.times.len()), (0.0, 6.0, 1.5, 9));
    assert_eq!((p.side, p.frames, p.sound), (OVERVIEW_SIDE, true, true));
    assert!((p.times[1] - 2.0 / 3.0).abs() < 1e-9);
    // A long one: an overview's frames spread over it, within the longest
    // span.
    let p = plan(3600.0, &req(None, None, None)).unwrap();
    assert_eq!((p.end, p.times.len()), (MAX_SPAN, 16));
    // A rate that would pass the most frames is lowered; a high rate is
    // a close-up: smaller frames, no sound.
    let p = plan(60.0, &req(Some(10.0), Some(20.0), Some(10.0))).unwrap();
    assert_eq!((p.fps, p.times.len()), (2.4, MAX_FRAMES));
    assert_eq!((p.side, p.sound), (CLOSE_SIDE, false));
    // A second at 8 fps, Astra's close-up.
    let p = plan(60.0, &req(Some(3.0), Some(4.0), Some(8.0))).unwrap();
    assert_eq!((p.times.len(), p.side, p.sound), (8, CLOSE_SIDE, false));
    // A span given, a minute or less, is a close-up whatever its rate; a
    // longer one an overview of it.
    let p = plan(60.0, &req(Some(0.5), Some(7.5), Some(3.0))).unwrap();
    assert_eq!((p.times.len(), p.side, p.sound), (21, CLOSE_SIDE, false));
    let p = plan(600.0, &req(Some(100.0), Some(300.0), None)).unwrap();
    assert_eq!((p.times.len(), p.side, p.sound), (16, OVERVIEW_SIDE, true));
    // What is asked wins over the defaults, within bounds.
    let mut r = req(Some(3.0), Some(4.0), Some(8.0));
    r.resolution = Some(5000);
    r.modalities = Some(vec!["audio".into(), "frames".into()]);
    let p = plan(60.0, &r).unwrap();
    assert_eq!((p.side, p.frames, p.sound), (MAX_SIDE, true, true));
    // Metadata alone: no frames, no sound.
    r.modalities = Some(vec![]);
    let p = plan(60.0, &r).unwrap();
    assert_eq!((p.times.len(), p.frames, p.sound), (0, false, false));
    r.modalities = Some(vec!["video".into()]);
    assert!(plan(60.0, &r).is_err());
    assert!(plan(6.0, &req(Some(7.0), None, None)).is_err());
    assert!(plan(6.0, &req(Some(3.0), Some(2.0), None)).is_err());
  }

  #[test]
  fn frames_keep_their_shape_by_the_short_side() {
    assert_eq!(frame_size(1280, 720, 225), (400, 224));
    assert_eq!(frame_size(854, 480, 140), (250, 140));
    // Portrait, and never larger than the video.
    assert_eq!(frame_size(720, 1280, 140), (140, 250));
    assert_eq!(frame_size(320, 180, 225), (320, 180));
  }

  #[test]
  fn the_connectors_pages_of_sound_joined() {
    let a = wav(&[1, 0, 2, 0], 24_000, 1);
    let b = wav(&[3, 0], 24_000, 1);
    let joined = join_wavs(&[a.clone(), b]).unwrap();
    assert_eq!(
      pcm_of(&joined),
      Some((24_000, 1, &[1u8, 0, 2, 0, 3, 0][..]))
    );
    assert_eq!(join_wavs(std::slice::from_ref(&a)), Some(a.clone()));
    assert_eq!(join_wavs(&[]), None);
    // Of different rates: the first alone.
    let c = wav(&[9, 0], 16_000, 1);
    assert_eq!(join_wavs(&[a.clone(), c]), Some(a));
  }

  #[test]
  fn pcm_wrapped_as_wav() {
    let pcm: Vec<u8> = (0..32_000u32).map(|i| i as u8).collect();
    let w = wav(&pcm, SOUND_RATE, 1);
    assert_eq!(w.len(), 44 + pcm.len());
    assert_eq!(&w[..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(w[4..8].try_into().unwrap()), 36 + 32_000);
    assert_eq!(&w[8..16], b"WAVEfmt ");
    // PCM, mono, 16 kHz, 32000 bytes a second, 2-byte frames, 16 bits.
    assert_eq!(u16::from_le_bytes([w[20], w[21]]), 1);
    assert_eq!(u16::from_le_bytes([w[22], w[23]]), 1);
    assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 16_000);
    assert_eq!(u32::from_le_bytes(w[28..32].try_into().unwrap()), 32_000);
    assert_eq!(u16::from_le_bytes([w[32], w[33]]), 2);
    assert_eq!(u16::from_le_bytes([w[34], w[35]]), 16);
    assert_eq!(&w[36..40], b"data");
    assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 32_000);
    assert_eq!(&w[44..], &pcm[..]);
  }

  #[test]
  fn labels_are_unique_at_high_fps() {
    let at = |fps: f64, n: usize| (0..n).map(move |i| 0.3 + i as f64 / fps);
    assert_eq!(label_decimals(2.0, at(2.0, 4)), 1);
    assert_eq!(label_decimals(5.0, at(5.0, 4)), 1);
    assert_eq!(label_decimals(24.0, at(24.0, 6)), 2);
    assert_eq!(label_decimals(30.0, at(30.0, 4)), 2);
    assert_eq!(label_decimals(120.0, at(120.0, 4)), 3);
    // The connector's own times, closer than the fps says.
    assert_eq!(label_decimals(10.0, [0.30, 0.305, 0.31].into_iter()), 3);
    for fps in [24.0, 30.0, 60.0, 120.0] {
      let d = label_decimals(fps, at(fps, 8));
      let l: std::collections::HashSet<String> = at(fps, 8).map(|t| format!("{t:.d$}")).collect();
      assert_eq!(l.len(), 8, "{fps}");
    }
  }

  /// A real clip (checked in: 4 s, 1280×720 H.264, a 440 Hz tone as
  /// 44.1 kHz stereo AAC) through this platform's backend: AVFoundation on
  /// Apple platforms, ffmpeg elsewhere where it is installed.
  #[tokio::test]
  async fn frames_and_sound_of_a_clip() {
    #[cfg(not(target_vendor = "apple"))]
    if ffmpeg::program("ffmpeg").is_none() || ffmpeg::program("ffprobe").is_none() {
      return;
    }
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("clip.mp4");
    std::fs::copy(
      Path::new(env!("CARGO_MANIFEST_DIR")).join("src/video/clip.mp4"),
      &clip,
    )
    .unwrap();
    let seen = overview(&clip, true).unwrap();
    assert!(!seen.frames.is_empty() && seen.frames.len() <= 6);
    assert!(matches!(pcm_of(&seen.audio.unwrap()), Some((16000, 1, _))));
    let p = probe(&clip).unwrap();
    assert_eq!((p.width, p.height, p.sound), (1280, 720, true));
    assert!((p.seconds - 4.0).abs() < 0.2, "{p:?}");
    let blobs = BlobStore::open(&dir.path().join("blobs")).unwrap();
    let (hash, _) = blobs.put_file(&clip).unwrap();
    let line = describe(&blobs, &hash);
    assert!(line.starts_with("4.0 s, 1280×720, with sound"), "{line}");
    let out = read(
      &json!({"attachment": short_id(&hash), "start": 1, "end": 3, "fps": 2,
        "resolution": 360, "modalities": ["frames", "audio"]}),
      &blobs,
      &dir.path().join("scratch"),
      dir.path(),
      &Default::default(),
      None,
      &Default::default(),
    )
    .await;
    assert!(out.ok, "{}", out.output);
    assert_eq!(out.images.len(), 4);
    assert!(
      out.images[0]
        .label
        .as_deref()
        .unwrap()
        .ends_with("[frame at 1.0 s]")
    );
    assert_eq!(out.images[3].label.as_deref(), Some("[frame at 2.5 s]"));
    let frame = std::fs::read(&out.images[0].path).unwrap();
    assert_eq!(&frame[..2], [0xFF, 0xD8], "a JPEG");
    assert_eq!(crate::images::dimensions(&frame), Some((640, 360)));
    // Frames of different times differ (the test pattern's counter moves).
    assert_ne!(frame, std::fs::read(&out.images[3].path).unwrap());
    let wav = &out.attachments[0];
    assert_eq!(wav.media_type, "audio/wav");
    // 2 s of 16 kHz mono 16-bit, and its header.
    assert!((64_000..66_000).contains(&wav.bytes), "{}", wav.bytes);
    let bytes = std::fs::read(blobs.path(&wav.hash)).unwrap();
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(
      u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
      16_000
    );
    assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 1);
    // The tone is there: loud, and crossing zero about 880 times a second.
    let samples: Vec<i16> = bytes[44..]
      .as_chunks::<2>()
      .0
      .iter()
      .map(|c| i16::from_le_bytes(*c))
      .collect();
    let peak = samples.iter().map(|s| s.unsigned_abs()).max().unwrap();
    assert!(peak > 3000, "peak {peak}");
    let crossings = samples
      .windows(2)
      .filter(|w| (w[0] < 0) != (w[1] < 0))
      .count();
    assert!((1600..1920).contains(&crossings), "{crossings} in 2 s");
    // By its path too.
    let out = read(
      &json!({"attachment": "clip.mp4"}),
      &blobs,
      &dir.path().join("scratch"),
      dir.path(),
      &Default::default(),
      None,
      &Default::default(),
    )
    .await;
    assert!(out.ok, "{}", out.output);
    // An overview by default: 1.5 a second, 225 px short side, sound.
    assert_eq!(out.images.len(), 6);
    let frame = std::fs::read(&out.images[0].path).unwrap();
    // 400×224 by ffmpeg; AVFoundation keeps the shape exactly: 398×224.
    let (w, h) = crate::images::dimensions(&frame).unwrap();
    assert!(
      (223..=224).contains(&h) && (396..=400).contains(&w),
      "{w}×{h}"
    );
    assert_eq!(out.attachments.len(), 1);
    assert!(out.output.contains("`clip.mp4`"), "{}", out.output);
    // What is no video is said so.
    std::fs::write(dir.path().join("notes.webm"), b"not a video at all").unwrap();
    let out = read(
      &json!({"attachment": "notes.webm"}),
      &blobs,
      &dir.path().join("scratch"),
      dir.path(),
      &Default::default(),
      None,
      &Default::default(),
    )
    .await;
    assert!(!out.ok);
    assert!(out.output.contains("not a video"), "{}", out.output);
    let out = read(
      &json!({"attachment": "missing.mp4"}),
      &blobs,
      &dir.path().join("scratch"),
      dir.path(),
      &Default::default(),
      None,
      &Default::default(),
    )
    .await;
    assert!(!out.ok);
  }

  /// A path kept from the thread is no video to read, an alias's too.
  #[tokio::test]
  async fn what_is_kept_from_the_thread_is_no_video() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().canonicalize().unwrap();
    std::fs::create_dir_all(d.join("data")).unwrap();
    std::fs::write(d.join("data/node.key"), "KEY-SECRET").unwrap();
    std::os::unix::fs::symlink(d.join("data/node.key"), d.join("clip.mp4")).unwrap();
    let blobs = BlobStore::open(&d.join("blobs")).unwrap();
    let kept = crate::kept::Kept::paths([d.join("data/node.key")]);
    let aliases = crate::place::Aliases::new(vec!["~/elsewhere".into()], &d.join("data"));
    for path in ["clip.mp4", "data/node.key", "~/elsewhere/node.key"] {
      let out = read(
        &json!({ "attachment": path }),
        &blobs,
        &d.join("scratch"),
        &d,
        &aliases,
        None,
        &kept,
      )
      .await;
      assert!(
        !out.ok && out.output.contains("not read"),
        "{path}: {}",
        out.output
      );
    }
  }
}
