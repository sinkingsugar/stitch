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
const MAX_FRAMES: usize = 30;
/// Frames a call takes by default, spread over its span (at most 2 a second).
const DEFAULT_FRAMES: f64 = 16.0;
const MAX_FPS: f64 = 10.0;
/// A frame's longest side, in pixels.
const FRAME_SIDE: u32 = 640;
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
       at most {MAX_FRAMES}, scaled to {FRAME_SIDE} px), then that span's sound as audio you \
       hear. Name an attached video by its ID (`vid:…`, shown with it, with its length and \
       size), or give a video file's path on this machine. Start with the whole of a short \
       video (no start or end: {DEFAULT_FRAMES} frames spread over it), then look closer at \
       what matters with a shorter span and a higher fps. A span is {} minutes at most.",
      MAX_SPAN as u64 / 60
    ),
    input_schema: json!({
      "type": "object", "additionalProperties": false,
      "properties": {
        "attachment": {"type": "string", "description": "The video's ID (`vid:…`), or a path on this machine (absolute, `~/…`, or relative)."},
        "start": {"type": "number", "minimum": 0, "description": "Where the span starts, in seconds (default 0)."},
        "end": {"type": "number", "minimum": 0, "description": "Where it ends, in seconds (default: the video's end, within the longest span)."},
        "fps": {"type": "number", "exclusiveMinimum": 0, "maximum": MAX_FPS, "description": "Frames a second (default: 16 frames over the span, at most 2 a second); fewer are taken when the span would pass the most frames."}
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

/// The frames and sound `read_video` asks for. `base` is where relative
/// paths start, `aliases` what other nodes' paths of the place name here.
pub(crate) async fn read(
  input: &Value,
  blobs: &BlobStore,
  scratch: &Path,
  base: &Path,
  aliases: &crate::place::Aliases,
) -> ToolOutcome {
  let req: Read = match serde_json::from_value(input.clone()) {
    Ok(r) => r,
    Err(e) => return ToolOutcome::err(e.to_string()),
  };
  let wanted = req.attachment.trim();
  let (path, name) = if wanted.starts_with("vid:") {
    match crate::images::resolve(blobs, wanted) {
      Some(h) => (blobs.path(&h), short_id(&h)),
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
    let name = p
      .file_name()
      .map(|n| n.to_string_lossy().into_owned())
      .unwrap_or_else(|| wanted.to_owned());
    (p, format!("`{name}`"))
  };
  let (blobs, scratch) = (blobs.clone(), scratch.to_owned());
  let made = tokio::task::spawn_blocking(move || cut(&path, &name, &req, &blobs, &scratch)).await;
  match made {
    Ok(Ok(out)) => out,
    Ok(Err(e)) => ToolOutcome::err(e),
    Err(e) => ToolOutcome::err(e.to_string()),
  }
}

/// The span, the frames' times and their rate: `start` and `end` within
/// the video and `MAX_SPAN`, the rate asked (else `DEFAULT_FRAMES` over
/// the span, at most 2 a second) lowered to keep `MAX_FRAMES`.
fn plan(seconds: f64, req: &Read) -> Result<(f64, f64, f64, Vec<f64>), String> {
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
  let fps = req
    .fps
    .unwrap_or((DEFAULT_FRAMES / span).min(2.0))
    .clamp(0.001, MAX_FPS)
    .min(MAX_FRAMES as f64 / span);
  let n = ((span * fps).floor() as usize).clamp(1, MAX_FRAMES);
  let times = (0..n).map(|i| start + i as f64 / fps).collect();
  Ok((start, end, fps, times))
}

/// PCM samples (16-bit little-endian, interleaved) as a WAV file.
#[cfg(any(target_vendor = "apple", test))]
fn wav(pcm: &[u8], rate: u32, channels: u16) -> Vec<u8> {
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

fn cut(
  path: &Path,
  name: &str,
  req: &Read,
  blobs: &BlobStore,
  scratch: &Path,
) -> Result<ToolOutcome, String> {
  let source = backend::open(path)?;
  let probe = source.probe.clone();
  let (start, end, fps, times) = plan(probe.seconds, req)?;
  let span = end - start;
  let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
  let frames = source.frames(start, span, fps, &times, dir.path())?;
  let mut images = Vec::new();
  for (i, (at, bytes)) in frames.iter().enumerate() {
    let saved = crate::web::files::save(scratch, bytes, "jpg")?;
    let label = match i {
      0 => format!("From read_video, {name} {start:.1}–{end:.1} s:\n[frame at {at:.1} s]"),
      _ => format!("[frame at {at:.1} s]"),
    };
    images.push(ToolImage {
      path: saved,
      media_type: "image/jpeg".into(),
      label: Some(label),
    });
  }
  if images.is_empty() {
    return Err(format!("no frames made of {name} {start:.1}–{end:.1} s"));
  }
  let mut attachments = Vec::new();
  let sound = if probe.sound {
    let wav = dir.path().join("sound.wav");
    source.sound(start, span, &wav)?;
    let (hash, bytes) = blobs.put_file(&wav).map_err(|e| e.to_string())?;
    let clip = name.trim_matches('`').replace(':', "-");
    attachments.push(stitch_records::Attachment {
      hash,
      bytes,
      media_type: "audio/wav".into(),
      name: Some(format!("{clip} {start:.1}-{end:.1}s.wav")),
    });
    "then its sound (16 kHz mono WAV), which you hear"
  } else {
    "no sound: the video has none"
  };
  let clipped = match req.end {
    Some(e) if e > end + 0.05 && e <= probe.seconds => {
      format!(" (a span is {} minutes at most)", MAX_SPAN as u64 / 60)
    }
    _ => String::new(),
  };
  Ok(ToolOutcome {
    ok: true,
    output: format!(
      "{name} ({}): {start:.1}–{end:.1} s{clipped}, {} frames at {fps:.2} fps; {sound}. They follow.",
      probe.describe(),
      images.len()
    ),
    images,
    attachments,
    ..ToolOutcome::default()
  })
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
    }
  }

  #[test]
  fn the_span_and_its_frames() {
    // A short clip, whole: 2 a second.
    let (s, e, fps, t) = plan(6.0, &req(None, None, None)).unwrap();
    assert_eq!((s, e, fps, t.len()), (0.0, 6.0, 2.0, 12));
    assert_eq!(t[1], 0.5);
    // A long one: 16 frames spread over it, within the longest span.
    let (_, e, _, t) = plan(3600.0, &req(None, None, None)).unwrap();
    assert_eq!((e, t.len()), (MAX_SPAN, 16));
    // A rate that would pass the most frames is lowered.
    let (_, _, fps, t) = plan(60.0, &req(Some(10.0), Some(20.0), Some(10.0))).unwrap();
    assert_eq!((fps, t.len()), (3.0, MAX_FRAMES));
    assert!(plan(6.0, &req(Some(7.0), None, None)).is_err());
    assert!(plan(6.0, &req(Some(3.0), Some(2.0), None)).is_err());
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
    let p = probe(&clip).unwrap();
    assert_eq!((p.width, p.height, p.sound), (1280, 720, true));
    assert!((p.seconds - 4.0).abs() < 0.2, "{p:?}");
    let blobs = BlobStore::open(&dir.path().join("blobs")).unwrap();
    let (hash, _) = blobs.put_file(&clip).unwrap();
    let line = describe(&blobs, &hash);
    assert!(line.starts_with("4.0 s, 1280×720, with sound"), "{line}");
    let out = read(
      &json!({"attachment": short_id(&hash), "start": 1, "end": 3, "fps": 2}),
      &blobs,
      &dir.path().join("scratch"),
      dir.path(),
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
    )
    .await;
    assert!(out.ok, "{}", out.output);
    assert_eq!(out.images.len(), 8);
    assert!(out.output.contains("`clip.mp4`"), "{}", out.output);
    // What is no video is said so.
    std::fs::write(dir.path().join("notes.webm"), b"not a video at all").unwrap();
    let out = read(
      &json!({"attachment": "notes.webm"}),
      &blobs,
      &dir.path().join("scratch"),
      dir.path(),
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
    )
    .await;
    assert!(!out.ok);
  }
}
