//! `read_video`'s backend off Apple platforms: ffmpeg and ffprobe on this
//! node, a runtime dependency (Linux; on Apple platforms AVFoundation does
//! it, `apple.rs`).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::Probe;

/// An ffmpeg program (`ffmpeg`, `ffprobe`) on this node: on the PATH, or
/// where a package manager puts it (a service's PATH may lack those).
pub(super) fn program(name: &str) -> Option<PathBuf> {
  let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
    .map(|p| std::env::split_paths(&p).collect())
    .unwrap_or_default();
  for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
    dirs.push(d.into());
  }
  dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

pub(super) const NO_FFMPEG: &str = "read_video needs ffmpeg (ffmpeg and ffprobe) on this node, \
  and it is not installed (nor on the PATH): install it (apt install ffmpeg, brew install \
  ffmpeg, …) to watch videos here.";

/// What keeps a video from being described, said short for its line.
pub(super) fn unavailable(e: String) -> String {
  match e == NO_FFMPEG {
    true => "ffmpeg is not installed on this node to watch it".into(),
    false => e,
  }
}

/// ffprobe's account of the video at `path`.
fn probe(path: &Path) -> Result<Probe, String> {
  let ffprobe = program("ffprobe").ok_or(NO_FFMPEG)?;
  let out = Command::new(ffprobe)
    .args([
      "-v",
      "error",
      "-print_format",
      "json",
      "-show_format",
      "-show_streams",
    ])
    .arg(path)
    .output()
    .map_err(|e| format!("ffprobe: {e}"))?;
  if !out.status.success() {
    return Err(format!(
      "not a video ffmpeg reads: {}",
      String::from_utf8_lossy(&out.stderr).trim()
    ));
  }
  let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe: {e}"))?;
  let streams = v["streams"].as_array().cloned().unwrap_or_default();
  let video = streams
    .iter()
    .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
    .ok_or("no video stream in it")?;
  let num = |v: &Value| {
    v.as_f64()
      .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
  };
  let seconds = num(&v["format"]["duration"])
    .or_else(|| num(&video["duration"]))
    .unwrap_or(0.0);
  Ok(Probe {
    seconds,
    width: video["width"].as_u64().unwrap_or(0) as u32,
    height: video["height"].as_u64().unwrap_or(0) as u32,
    sound: streams.iter().any(|s| s["codec_type"] == "audio"),
  })
}

fn run(args: &[String]) -> Result<(), String> {
  let ffmpeg = program("ffmpeg").ok_or(NO_FFMPEG)?;
  let out = Command::new(&ffmpeg)
    .args(["-v", "error", "-nostdin", "-y"])
    .args(args)
    .output()
    .map_err(|e| format!("ffmpeg: {e}"))?;
  match out.status.success() {
    true => Ok(()),
    false => Err(format!(
      "ffmpeg failed: {}",
      String::from_utf8_lossy(&out.stderr).trim()
    )),
  }
}

/// A video ffprobe described, for ffmpeg to cut.
pub(super) struct Source {
  path: PathBuf,
  pub probe: Probe,
}

/// The video at `path`, described.
pub(super) fn open(path: &Path) -> Result<Source, String> {
  Ok(Source {
    probe: probe(path)?,
    path: path.to_owned(),
  })
}

impl Source {
  /// The frames at `times` (`fps` apart from `start`), JPEG of `size`
  /// (width, height), each with its time; fewer when ffmpeg makes fewer
  /// (the last ones).
  pub(super) fn frames(
    &self,
    start: f64,
    span: f64,
    fps: f64,
    times: &[f64],
    size: (u32, u32),
    dir: &Path,
  ) -> Result<Vec<(f64, Vec<u8>)>, String> {
    frames(&self.path, start, span, fps, times, size, dir)
  }

  /// The span's sound, 16 kHz mono 16-bit, as a WAV file at `wav`.
  pub(super) fn sound(&self, start: f64, span: f64, wav: &Path) -> Result<(), String> {
    sound(&self.path, start, span, wav)
  }
}

fn frames(
  path: &Path,
  start: f64,
  span: f64,
  fps: f64,
  times: &[f64],
  (width, height): (u32, u32),
  dir: &Path,
) -> Result<Vec<(f64, Vec<u8>)>, String> {
  run(&[
    "-ss".into(),
    format!("{start:.3}"),
    "-t".into(),
    format!("{span:.3}"),
    "-i".into(),
    path.to_string_lossy().into_owned(),
    "-an".into(),
    "-vf".into(),
    format!("fps={fps:.6},scale={width}:{height}"),
    "-frames:v".into(),
    times.len().to_string(),
    "-q:v".into(),
    "4".into(),
    dir.join("f%04d.jpg").to_string_lossy().into_owned(),
  ])?;
  let mut out = Vec::new();
  for (i, at) in times.iter().enumerate() {
    let Ok(bytes) = std::fs::read(dir.join(format!("f{:04}.jpg", i + 1))) else {
      break;
    };
    out.push((*at, bytes));
  }
  Ok(out)
}

fn sound(path: &Path, start: f64, span: f64, wav: &Path) -> Result<(), String> {
  run(&[
    "-ss".into(),
    format!("{start:.3}"),
    "-t".into(),
    format!("{span:.3}"),
    "-i".into(),
    path.to_string_lossy().into_owned(),
    "-vn".into(),
    "-ac".into(),
    "1".into(),
    "-ar".into(),
    super::SOUND_RATE.to_string(),
    "-c:a".into(),
    "pcm_s16le".into(),
    wav.to_string_lossy().into_owned(),
  ])
}
