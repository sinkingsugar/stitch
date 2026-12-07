//! Desktop surface capture, remote streaming and human handoff (`stitch/screen/1`).
//!
//! One thin `SurfaceBackend` abstraction powers both:
//! - Agent desktop tools (`desktop_list`, `desktop_capture`, `desktop_act`, `desktop_handoff`)
//! - Live interactive remote viewing & takeover over `stitch/screen/1` (iroh) and
//!   the local client API (`Request::ScreenAttach`).
//!
//! Privacy & ownership invariants:
//! - All native desktop targets (`display:*`, `window:*`, etc.) share ONE
//!   `PrivacyDomain::NativeDesktop` boundary because displays contain windows
//!   and native targets share a keyboard and pointer. External isolated
//!   surfaces (`ext:<provider>:<id>`) each get their own `PrivacyDomain::Isolated`.
//! - Starting a handoff rejects overlapping holds on the same domain, blocks new
//!   agent ops immediately, and drains all in-flight agent ops on that domain
//!   before returning control to the user.
//! - Each handoff has one RAII owner (`StartedHandoff`); dropping/cancelling it
//!   releases the hold and flips its shared `watch<HandoffPhase>` to `Ended`,
//!   immediately closing every attached viewer.
//! - Outbound frames use a single-slot latest-frame `watch` channel separate
//!   from guaranteed control/termination delivery, preventing unbounded frame
//!   buildup for slow viewers.
//! - Held pointer buttons and keys are tracked per viewer and automatically
//!   released if the viewer disconnects unexpectedly.

pub(crate) mod change;
pub(crate) mod expose;
#[cfg(not(mobile))]
pub mod external;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod tools;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use stitch_net::{
  SCREEN_VERSION, ScreenButton, ScreenClientMsg, ScreenCodec, ScreenInput, ScreenKeyAction,
  ScreenServerMsg, ScreenStream, ScreenTarget,
};
use tokio::sync::{Notify, mpsc, watch};

/// Decodes standard base64 frame bytes (used by FFI clients without adding a direct base64 dep).
pub fn decode_b64(s: &str) -> Option<Vec<u8>> {
  use base64::Engine as _;
  base64::engine::general_purpose::STANDARD.decode(s).ok()
}

/// Runs `cmd` with stdin closed and stdout/stderr piped, waiting up to `timeout`
/// for its output and its exit (stdout at most [`MAX_COMMAND_STDOUT`], more
/// is an error; stderr's first [`MAX_COMMAND_STDERR`] kept). On timeout, a
/// read error or wait failure, kills and reaps the child process before
/// returning so no subprocess can keep executing after its caller releases an
/// `AgentOpGuard`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn run_command_output(
  cmd: &mut tokio::process::Command,
  timeout: Duration,
  label: &str,
) -> Result<std::process::Output, String> {
  use std::process::Stdio;

  let mut child = cmd
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .map_err(|e| format!("{label}: {e}"))?;

  let stdout = child.stdout.take();
  let stderr = child.stderr.take();
  // The deadline covers the whole run: the output drained (a helper's
  // child holding a pipe open cannot outlast it) and the exit.
  let run = async {
    let (stdout, stderr) = tokio::try_join!(
      read_capped(stdout, MAX_COMMAND_STDOUT, false),
      read_capped(stderr, MAX_COMMAND_STDERR, true),
    )?;
    let status = child.wait().await?;
    Ok::<_, std::io::Error>(std::process::Output {
      status,
      stdout,
      stderr,
    })
  };
  let res = tokio::time::timeout(timeout, run).await;
  match res {
    Ok(Ok(out)) => Ok(out),
    Ok(Err(e)) => {
      let _ = child.start_kill();
      let _ = child.wait().await;
      Err(format!("{label}: {e}"))
    }
    Err(_) => {
      let _ = child.start_kill();
      let _ = child.wait().await;
      Err(format!("{label} timed out"))
    }
  }
}

/// The most a desktop helper may print on stdout (a raw 8K capture is
/// ~100 MB) …
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_COMMAND_STDOUT: usize = 256 << 20;
/// … and the most of its stderr kept (the rest is read and dropped).
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_COMMAND_STDERR: usize = 64 << 10;

/// A pipe read to its end, at most `cap` bytes: past it, an error, or with
/// `drop_excess` the rest read and dropped (so the writer never blocks).
#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn read_capped(
  pipe: Option<impl tokio::io::AsyncRead + Unpin>,
  cap: usize,
  drop_excess: bool,
) -> std::io::Result<Vec<u8>> {
  use tokio::io::AsyncReadExt;
  let mut buf = Vec::new();
  let Some(mut pipe) = pipe else {
    return Ok(buf);
  };
  let mut chunk = vec![0u8; 64 << 10];
  loop {
    let n = pipe.read(&mut chunk).await?;
    if n == 0 {
      return Ok(buf);
    }
    let room = cap - buf.len();
    if n > room {
      if !drop_excess {
        return Err(std::io::Error::other(format!(
          "printed more than {} MiB",
          cap >> 20
        )));
      }
      buf.extend_from_slice(&chunk[..room]);
    } else {
      buf.extend_from_slice(&chunk[..n]);
    }
  }
}

/// `[desktop]`: desktop screen streaming, agent desktop tools and pluggable
/// external surface providers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSettings {
  /// `false` turns desktop tools and remote screen serving off on this node.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub enabled: Option<bool>,
  /// Default stream frame rate (1..=20, default 8).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub default_fps: Option<u8>,
  /// Default maximum frame width in pixels (default 1440).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub max_width: Option<u32>,
  /// Default JPEG/WebP quality (10..=95, default 72).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub quality: Option<u8>,
  /// Seconds of user idle on a watched surface before the agent may act again (default 4).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub resume_after_secs: Option<u64>,
  /// External surface providers speaking newline-delimited JSON on stdio.
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub providers: BTreeMap<String, DesktopProviderConfig>,
}

/// `[desktop.providers.<name>]`: a local subprocess exposing extra surfaces.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopProviderConfig {
  pub command: Vec<String>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub env: BTreeMap<String, String>,
}

/// One captured frame from a `SurfaceBackend`.
#[derive(Clone, Debug)]
pub struct CapturedFrame {
  pub width: u32,
  pub height: u32,
  pub encoded_width: u32,
  pub encoded_height: u32,
  pub codec: ScreenCodec,
  pub data: Vec<u8>,
}

/// One captured frame as pixels (for what composites frames in-process,
/// such as an exposure): the target's logical size, and the image.
#[derive(Clone, Debug)]
pub struct PixelFrame {
  pub width: u32,
  pub height: u32,
  pub img: image::RgbImage,
}

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An encoded capture decoded to pixels (off the async workers).
async fn decode_frame(frame: CapturedFrame) -> Result<PixelFrame, String> {
  tokio::task::spawn_blocking(move || {
    let img = image::load_from_memory(&frame.data)
      .map_err(|e| format!("desktop capture could not be decoded: {e}"))?
      .to_rgb8();
    Ok(PixelFrame {
      width: frame.width,
      height: frame.height,
      img,
    })
  })
  .await
  .map_err(|e| format!("desktop capture decode failed: {e}"))?
}

/// `img` as a JPEG of `quality`.
pub(crate) fn encode_jpeg(img: &image::RgbImage, quality: u8) -> Result<Vec<u8>, String> {
  let mut out = Vec::with_capacity(img.as_raw().len() / 8);
  image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(10, 95))
    .encode_image(img)
    .map_err(|e| format!("jpeg encode: {e}"))?;
  Ok(out)
}

/// Pluggable surface capture and input backend.
pub trait SurfaceBackend: Send + Sync {
  fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>>;
  fn capture(
    &self,
    target_id: &str,
    max_width: u32,
    quality: u8,
  ) -> BackendFuture<'_, Result<CapturedFrame, String>>;
  fn send_input(
    &self,
    target_id: &str,
    input: &ScreenInput,
  ) -> BackendFuture<'_, Result<(), String>>;
  /// A capture as pixels, at most `max_width` wide. By default the encoded
  /// capture, decoded; a backend that has the pixels first (Linux's raw
  /// grim capture) skips the encoding.
  fn capture_pixels(
    &self,
    target_id: &str,
    max_width: u32,
  ) -> BackendFuture<'_, Result<PixelFrame, String>> {
    let frame = self.capture(target_id, max_width, 90);
    Box::pin(async move { decode_frame(frame.await?).await })
  }
}

/// Stub backend used on mobile targets or when desktop serving is disabled.
struct UnsupportedBackend;

impl SurfaceBackend for UnsupportedBackend {
  fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
    Box::pin(async { Ok(Vec::new()) })
  }
  fn capture(
    &self,
    _target_id: &str,
    _max_width: u32,
    _quality: u8,
  ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
    Box::pin(async { Err("desktop screen capture is not available on this node".into()) })
  }
  fn send_input(
    &self,
    _target_id: &str,
    _input: &ScreenInput,
  ) -> BackendFuture<'_, Result<(), String>> {
    Box::pin(async { Err("desktop input is not available on this node".into()) })
  }
}

/// Combines the native OS backend with any configured `[desktop.providers.*]`.
#[cfg(not(mobile))]
struct CompositeBackend {
  native: Arc<dyn SurfaceBackend>,
  providers: Vec<Arc<external::ExternalProvider>>,
}

#[cfg(not(mobile))]
impl SurfaceBackend for CompositeBackend {
  fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
    Box::pin(async move {
      let mut out = self.native.list_targets().await.unwrap_or_default();
      for p in &self.providers {
        if let Ok(extra) = p.list_targets().await {
          out.extend(extra);
        }
      }
      Ok(out)
    })
  }

  fn capture(
    &self,
    target_id: &str,
    max_width: u32,
    quality: u8,
  ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
    let target_id = target_id.to_owned();
    Box::pin(async move {
      for p in &self.providers {
        if let Some(local_id) = target_id.strip_prefix(&p.prefix()) {
          return p.capture(local_id, max_width, quality).await;
        }
      }
      self.native.capture(&target_id, max_width, quality).await
    })
  }

  fn capture_pixels(
    &self,
    target_id: &str,
    max_width: u32,
  ) -> BackendFuture<'_, Result<PixelFrame, String>> {
    let target_id = target_id.to_owned();
    Box::pin(async move {
      for p in &self.providers {
        if let Some(local_id) = target_id.strip_prefix(&p.prefix()) {
          return decode_frame(p.capture(local_id, max_width, 90).await?).await;
        }
      }
      self.native.capture_pixels(&target_id, max_width).await
    })
  }

  fn send_input(
    &self,
    target_id: &str,
    input: &ScreenInput,
  ) -> BackendFuture<'_, Result<(), String>> {
    let target_id = target_id.to_owned();
    let input = input.clone();
    Box::pin(async move {
      for p in &self.providers {
        if let Some(local_id) = target_id.strip_prefix(&p.prefix()) {
          return p.send_input(local_id, &input).await;
        }
      }
      self.native.send_input(&target_id, &input).await
    })
  }
}

/// Privacy boundary for desktop handoffs and user takeover.
///
/// All native displays and windows share `NativeDesktop` because displays
/// capture windows and native targets share the host pointer and keyboard.
/// Configured external surfaces (`ext:<provider>:<id>`) are isolated per
/// surface ID.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PrivacyDomain {
  NativeDesktop,
  Isolated(String),
}

impl PrivacyDomain {
  pub fn of(target_id: &str) -> Self {
    if target_id.starts_with("ext:") {
      Self::Isolated(target_id.to_owned())
    } else {
      Self::NativeDesktop
    }
  }

  fn label(&self) -> &str {
    match self {
      Self::NativeDesktop => "the native desktop",
      Self::Isolated(id) => id.as_str(),
    }
  }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffResult {
  pub done: bool,
  pub note: Option<String>,
  pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandoffPhase {
  /// Reserved on the domain while draining in-flight backend operations.
  /// Never listed by `active_handoffs()` and never attachable by viewers.
  Draining,
  Active,
  Ended(HandoffResult),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffSummary {
  pub id: String,
  pub thread: String,
  pub target_id: String,
  pub target_title: String,
  pub reason: String,
}

/// Single owner of an active desktop handoff. Dropping this guard without
/// calling `finish()` automatically cancels the handoff, releases the domain
/// hold, and closes every attached viewer.
pub struct StartedHandoff {
  pub id: String,
  pub target: ScreenTarget,
  pub phase: watch::Receiver<HandoffPhase>,
  engine: Arc<DesktopEngine>,
  finished: bool,
}

impl StartedHandoff {
  pub fn finish(&mut self, done: bool, note: Option<String>, reason: String) {
    if !self.finished {
      self.finished = true;
      self.engine.end_handoff(&self.id, done, note, reason);
    }
  }
}

impl Drop for StartedHandoff {
  fn drop(&mut self) {
    if !self.finished {
      self.finished = true;
      self
        .engine
        .end_handoff(&self.id, false, None, "handoff cancelled".into());
    }
  }
}

struct ActiveHandoff {
  id: String,
  thread: String,
  domain: PrivacyDomain,
  target_id: String,
  target_title: String,
  reason: String,
  phase_tx: watch::Sender<HandoffPhase>,
}

struct DomainHold {
  handoff_id: Option<String>,
  viewers: usize,
  last_user_input: Option<Instant>,
  in_flight: usize,
  drained: Arc<Notify>,
}

impl Default for DomainHold {
  fn default() -> Self {
    Self {
      handoff_id: None,
      viewers: 0,
      last_user_input: None,
      in_flight: 0,
      drained: Arc::new(Notify::new()),
    }
  }
}

#[derive(Default)]
struct State {
  handoffs: HashMap<String, ActiveHandoff>,
  holds: HashMap<PrivacyDomain, DomainHold>,
}

/// RAII guard for an in-flight agent capture or input operation on a domain.
struct AgentOpGuard {
  engine: Arc<DesktopEngine>,
  domain: PrivacyDomain,
}

impl Drop for AgentOpGuard {
  fn drop(&mut self) {
    let mut st = self.engine.state.lock().expect("desktop state lock");
    if let Some(hold) = st.holds.get_mut(&self.domain) {
      hold.in_flight = hold.in_flight.saturating_sub(1);
      if hold.in_flight == 0 {
        hold.drained.notify_waiters();
      }
    }
  }
}

/// Outbound channels for a live screen session: guaranteed ordered delivery for
/// control/lifecycle messages (`Welcome`, `Targets`, `Notice`, `Error`, `Ended`),
/// and a single-slot latest-frame `watch` channel for video frames so slow
/// viewers never accumulate unbounded frame buffers.
#[derive(Clone)]
pub struct ScreenSink {
  pub control: mpsc::Sender<ScreenServerMsg>,
  pub frame: watch::Sender<Option<ScreenServerMsg>>,
}

/// Parameters for opening a local or remote screen stream.
#[derive(Clone, Debug)]
pub struct AttachParams {
  pub handoff: Option<String>,
  pub target: Option<String>,
  pub fps: u8,
  pub max_width: u32,
  pub quality: u8,
}

pub struct DesktopEngine {
  enabled: bool,
  settings: DesktopSettings,
  backend: Arc<dyn SurfaceBackend>,
  state: Mutex<State>,
  next_id: AtomicU64,
  /// The latest agent capture's fingerprint per caller and target (`key`
  /// of `capture_keyed`), what `wait_change_ms` compares with when it has
  /// no fresher baseline.
  seen: Mutex<HashMap<String, change::Fingerprint>>,
}

/// How a capture waiting for a change ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeOutcome {
  /// The pixels changed (and, with a settle time, then held still).
  Changed { after: Duration },
  /// They changed but kept moving until the timeout: the latest frame.
  StillMoving { after: Duration },
  /// Nothing changed within the timeout: the screen as it is.
  Unchanged,
}

/// What an exposure keeps of its frames, at most (bytes of pixels).
pub(crate) const EXPOSE_BUDGET: usize = 384 << 20;

/// How long an exposure keeps trying past its end when its captures fail
/// (for a final frame).
const EXPOSE_GRACE: Duration = Duration::from_millis(1000);

/// An exposure's result (see [`DesktopEngine::expose`]).
pub(crate) struct Exposure {
  pub target: ScreenTarget,
  /// The composite: its `width` and `height` the logical size of the
  /// screen (the main frame at its top), its encoded size the whole image's.
  pub frame: CapturedFrame,
  /// The main frame's size in the image (the screen; the strip is below).
  pub main_size: (u32, u32),
  pub analysis: expose::Analysis,
  /// Frames captured, those of the burst analysed (after thinning), and
  /// how long the exposure took.
  pub captured: usize,
  pub analyzed: usize,
  pub span: Duration,
  /// The target's frames changed size: the burst restarted from then.
  pub restarted: bool,
  /// Captures still failed at the end: the error, and how old the final
  /// frame is (ms).
  pub failing: Option<(String, u64)>,
}

/// A frame's image size and the target's logical size when it was taken:
/// either changing (a resized window can give the same image size) makes
/// it another geometry.
type Geometry = ((u32, u32), (u32, u32));

/// An exposure's frames as they come, within [`EXPOSE_BUDGET`]: every
/// `stride`-th capture kept (the stride doubling when they no longer fit),
/// and the latest capture, kept apart when the stride skips it, so the
/// burst ends on the final screen.
struct Burst {
  /// Frames from before the shutter (always kept, counted in the budget).
  lead: Vec<expose::Frame>,
  kept: Vec<(usize, expose::Frame)>,
  latest: Option<(usize, expose::Frame)>,
  /// The geometry of the frames held.
  geometry: Option<Geometry>,
  next: usize,
  stride: usize,
  budget: usize,
}

impl Burst {
  fn new(budget: usize) -> Self {
    Self {
      lead: Vec::new(),
      kept: Vec::new(),
      latest: None,
      geometry: None,
      next: 0,
      stride: 1,
      budget,
    }
  }

  /// Frames from before the shutter, of `geometry`, oldest first.
  fn lead(&mut self, frames: Vec<expose::Frame>, geometry: Geometry) {
    if !frames.is_empty() {
      self.lead = frames;
      self.geometry = Some(geometry);
    }
  }

  /// Adds a capture taken at the target's `logical` size; true when it
  /// restarted the burst (another geometry: the frames before it, the
  /// lead's included, go).
  fn push(&mut self, frame: expose::Frame, logical: (u32, u32)) -> bool {
    let geometry = (frame.img.dimensions(), logical);
    let restarted = self.geometry.is_some_and(|g| g != geometry);
    if restarted {
      *self = Burst::new(self.budget);
    }
    self.geometry = Some(geometry);
    let bytes = frame.img.as_raw().len();
    // The previous latest stays when the stride keeps it.
    if let Some((j, f)) = self.latest.take()
      && j.is_multiple_of(self.stride)
    {
      self.kept.push((j, f));
    }
    self.latest = Some((self.next, frame));
    self.next += 1;
    while (self.lead.len() + self.kept.len() + 1) * bytes > self.budget && self.kept.len() > 1 {
      self.stride *= 2;
      let stride = self.stride;
      self.kept.retain(|(i, _)| i.is_multiple_of(stride));
    }
    restarted
  }

  /// The frames, in order: the lead's, those kept, the latest; and how many
  /// are the lead's.
  fn finish(self) -> (Vec<expose::Frame>, usize) {
    let n = self.lead.len();
    let mut out = self.lead;
    out.extend(self.kept.into_iter().map(|(_, f)| f));
    out.extend(self.latest.map(|(_, f)| f));
    (out, n)
  }
}

/// Lead frames (encoded captures) decoded at the burst's geometry: its
/// image `size` and `logical` size, at 0, 1, … ms. Checked from their
/// headers before anything is decoded: all go when one was taken at
/// another logical size, is of another shape (not the target as it is
/// now), cannot be read, or when decoding them with the burst's first
/// frames would pass `budget`; one of the same shape (the same picture
/// encoded at another scale) is scaled to the burst's size.
fn conform_lead(
  lead: Vec<CapturedFrame>,
  (w, h): (u32, u32),
  logical: (u32, u32),
  budget: usize,
) -> Vec<expose::Frame> {
  use image::ImageDecoder as _;
  // Per lead: its size, and the most it holds while decoded (the decoder's
  // own buffer, as many bytes a pixel as its colour type has, and an RGB8
  // copy beside it when it is not RGB8 already).
  let mut peaks = Vec::with_capacity(lead.len());
  for f in &lead {
    if (f.width, f.height) != logical {
      return Vec::new();
    }
    let Some(decoder) = image::ImageReader::new(std::io::Cursor::new(&f.data))
      .with_guessed_format()
      .ok()
      .and_then(|r| r.into_decoder().ok())
    else {
      return Vec::new();
    };
    let (lw, lh) = decoder.dimensions();
    if lw == 0
      || lh == 0
      || (lw as u64 * h as u64).abs_diff(lh as u64 * w as u64) > (w.max(lw) as u64) * 2
    {
      return Vec::new();
    }
    let rgb8 = if decoder.color_type() == image::ColorType::Rgb8 {
      0
    } else {
      lw as u64 * lh as u64 * 3
    };
    let Some(peak) = decoder.total_bytes().checked_add(rgb8) else {
      return Vec::new();
    };
    peaks.push((peak, decoder.total_bytes()));
  }
  // Decoded one at a time, beside the burst's frames: the leads' own at
  // the burst's size (scaled ones included), and two more.
  let frame_bytes = w as u64 * h as u64 * 3;
  let worst = peaks.iter().map(|p| p.0).max().unwrap_or(0);
  let held = frame_bytes.checked_mul(lead.len() as u64 + 2);
  if held
    .and_then(|h| h.checked_add(worst))
    .is_none_or(|n| n > budget as u64)
  {
    return Vec::new();
  }
  let mut out = Vec::with_capacity(lead.len());
  for (i, (f, (_, native))) in lead.into_iter().zip(peaks).enumerate() {
    let Ok(mut reader) =
      image::ImageReader::new(std::io::Cursor::new(&f.data)).with_guessed_format()
    else {
      return Vec::new();
    };
    // The decoder held to what was checked.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(native.max(1));
    reader.limits(limits);
    let Ok(img) = reader.decode() else {
      return Vec::new();
    };
    let img = img.into_rgb8();
    out.push(expose::Frame {
      t_ms: i as u64,
      img: if img.dimensions() == (w, h) {
        img
      } else {
        image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle)
      },
    });
  }
  out
}

/// Frames an exposure starts from (see [`DesktopEngine::expose`]): a wait's
/// last frame before a change and the frame that showed it, oldest first.
#[derive(Default)]
pub(crate) struct Lead {
  pub frames: Vec<CapturedFrame>,
  /// With only the frame that showed the change: the fingerprint it was
  /// compared with, which tells where it changed.
  pub trigger_baseline: Option<change::Fingerprint>,
}

/// A wait for a change's end (see [`DesktopEngine::wait_for_change`]).
pub(crate) struct Waited {
  pub target: ScreenTarget,
  /// The latest frame (the one that changed, when it did).
  pub frame: CapturedFrame,
  pub outcome: ChangeOutcome,
  /// The latest frame before the change, when one was captured.
  pub unchanged: Option<CapturedFrame>,
}

/// The poll interval of a capture waiting for a change.
const CHANGE_POLL: Duration = Duration::from_millis(250);
/// The longest an agent's capture waits for a change.
pub const MAX_WAIT_CHANGE: Duration = Duration::from_secs(60);

impl DesktopEngine {
  pub fn new(settings: DesktopSettings) -> Arc<Self> {
    let desktop_os = cfg!(not(mobile));
    let enabled = desktop_os && settings.enabled.unwrap_or(true);
    #[cfg(not(mobile))]
    let backend: Arc<dyn SurfaceBackend> = if !enabled {
      Arc::new(UnsupportedBackend)
    } else {
      #[cfg(target_os = "linux")]
      let native: Arc<dyn SurfaceBackend> = Arc::new(linux::LinuxBackend::new());
      #[cfg(target_os = "macos")]
      let native: Arc<dyn SurfaceBackend> = Arc::new(macos::MacosBackend::new());
      #[cfg(not(any(target_os = "linux", target_os = "macos")))]
      let native: Arc<dyn SurfaceBackend> = Arc::new(UnsupportedBackend);

      let providers = external::build_providers(&settings.providers);
      if providers.is_empty() {
        native
      } else {
        Arc::new(CompositeBackend { native, providers })
      }
    };
    #[cfg(mobile)]
    let backend: Arc<dyn SurfaceBackend> = Arc::new(UnsupportedBackend);

    Arc::new(Self {
      enabled,
      settings,
      backend,
      state: Mutex::new(State::default()),
      next_id: AtomicU64::new(1),
      seen: Mutex::new(HashMap::new()),
    })
  }

  /// Constructs an engine with a custom backend (used by tests).
  pub fn with_backend(settings: DesktopSettings, backend: Arc<dyn SurfaceBackend>) -> Arc<Self> {
    Arc::new(Self {
      enabled: settings.enabled.unwrap_or(true),
      settings,
      backend,
      state: Mutex::new(State::default()),
      next_id: AtomicU64::new(1),
      seen: Mutex::new(HashMap::new()),
    })
  }

  pub fn enabled(&self) -> bool {
    self.enabled
  }

  pub fn default_fps(&self) -> u8 {
    self.settings.default_fps.unwrap_or(8).clamp(1, 20)
  }

  pub fn default_max_width(&self) -> u32 {
    self.settings.max_width.unwrap_or(1440)
  }

  pub fn default_quality(&self) -> u8 {
    self.settings.quality.unwrap_or(72).clamp(10, 95)
  }

  fn resume_after(&self) -> Duration {
    Duration::from_secs(self.settings.resume_after_secs.unwrap_or(4).max(1))
  }

  pub async fn list_targets(&self) -> Result<Vec<ScreenTarget>, String> {
    if !self.enabled {
      return Err("desktop screen tools are disabled or unavailable on this node".into());
    }
    self.backend.list_targets().await
  }

  async fn resolve_target(&self, requested: Option<&str>) -> Result<ScreenTarget, String> {
    let targets = self.list_targets().await?;
    if targets.is_empty() {
      return Err("no desktop targets available on this node".into());
    }
    match requested.filter(|s| !s.trim().is_empty()) {
      Some(id) => targets
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| format!("desktop target `{id}` not found")),
      None => Ok(targets.into_iter().next().expect("non-empty")),
    }
  }

  /// Atomically checks the domain's privacy boundary and acquires an in-flight
  /// agent operation guard so a handoff cannot start until this op finishes.
  fn enter_agent_op(self: &Arc<Self>, target_id: &str) -> Result<AgentOpGuard, String> {
    let domain = PrivacyDomain::of(target_id);
    let mut st = self.state.lock().expect("desktop state lock");
    let hold = st.holds.entry(domain.clone()).or_default();
    if hold.handoff_id.is_some() {
      return Err(format!(
        "the user holds {} in an active desktop handoff: no screenshots or actions until they hand back",
        domain.label()
      ));
    }
    if let Some(at) = hold.last_user_input
      && at.elapsed() < self.resume_after()
    {
      return Err(format!(
        "the user is actively interacting with {} (input within the last {}s): wait briefly before acting",
        domain.label(),
        self.resume_after().as_secs()
      ));
    }
    hold.in_flight += 1;
    Ok(AgentOpGuard {
      engine: self.clone(),
      domain,
    })
  }

  pub async fn capture_for_agent(
    self: &Arc<Self>,
    target_id: Option<&str>,
    max_width: Option<u32>,
  ) -> Result<(ScreenTarget, CapturedFrame), String> {
    let target = self.resolve_target(target_id).await?;
    let guard = self.enter_agent_op(&target.id)?;
    let mw = max_width.unwrap_or_else(|| self.default_max_width());
    let q = self.default_quality();
    let backend = self.backend.clone();
    let tid = target.id.clone();
    // Own `guard` inside the spawned backend task so cancelling the caller's
    // future never releases `in_flight` before the backend work finishes.
    let frame = tokio::spawn(async move {
      let _guard = guard;
      backend.capture(&tid, mw, q).await
    })
    .await
    .map_err(|e| format!("desktop capture task failed: {e}"))??;
    Ok((target, frame))
  }

  /// An agent's capture whose fingerprint is kept under `key` (the caller
  /// and the target): what a later `wait_for_change` without a baseline
  /// compares with.
  pub(crate) async fn capture_keyed(
    self: &Arc<Self>,
    key: &str,
    target_id: Option<&str>,
    max_width: Option<u32>,
  ) -> Result<(ScreenTarget, CapturedFrame, change::Fingerprint), String> {
    let (t, frame) = self.capture_for_agent(target_id, max_width).await?;
    // (Decoding and thumbnailing: off the async workers.)
    let (frame, fp) = tokio::task::spawn_blocking(move || {
      let fp = change::Fingerprint::of(&frame.data);
      (frame, fp)
    })
    .await
    .map_err(|e| format!("desktop capture task failed: {e}"))?;
    self
      .seen
      .lock()
      .expect("desktop seen lock")
      .insert(key.to_owned(), fp.clone());
    Ok((t, frame, fp))
  }

  /// The fingerprint of the latest capture kept under `key`.
  pub(crate) fn last_seen(&self, key: &str) -> Option<change::Fingerprint> {
    self
      .seen
      .lock()
      .expect("desktop seen lock")
      .get(key)
      .cloned()
  }

  /// Captures `target` until its pixels differ from `baseline` (then, with
  /// `settle`, until they held still that long), or `timeout` passed: the
  /// frame, how it ended, and the latest frame that had not changed yet
  /// (none when the first one had). Each capture is an agent's (a handoff
  /// stops it with its error); the latest is kept under `key`.
  pub(crate) async fn wait_for_change(
    self: &Arc<Self>,
    key: &str,
    target_id: Option<&str>,
    max_width: Option<u32>,
    baseline: &change::Fingerprint,
    timeout: Duration,
    settle: Duration,
  ) -> Result<Waited, String> {
    let start = tokio::time::Instant::now();
    let deadline = start + timeout.min(MAX_WAIT_CHANGE);
    let mut changed: Option<Duration> = None;
    let mut prev = baseline.clone();
    let mut still_since = tokio::time::Instant::now();
    let mut unchanged: Option<CapturedFrame> = None;
    loop {
      let (target, frame, fp) = self.capture_keyed(key, target_id, max_width).await?;
      let now = tokio::time::Instant::now();
      let done = |frame, outcome, unchanged| Waited {
        target,
        frame,
        outcome,
        unchanged,
      };
      match changed {
        None if baseline.differs(&fp) => {
          changed = Some(now - start);
          if settle.is_zero() {
            return Ok(done(
              frame,
              ChangeOutcome::Changed { after: now - start },
              unchanged,
            ));
          }
          still_since = now;
        }
        None => {}
        Some(after) => {
          if prev.differs(&fp) {
            still_since = now;
          } else if now - still_since >= settle {
            return Ok(done(frame, ChangeOutcome::Changed { after }, unchanged));
          }
        }
      }
      prev = fp;
      if now >= deadline {
        let outcome = match changed {
          Some(after) => ChangeOutcome::StillMoving { after },
          None => ChangeOutcome::Unchanged,
        };
        return Ok(done(frame, outcome, unchanged));
      }
      if changed.is_none() {
        unchanged = Some(frame);
      }
      tokio::time::sleep(CHANGE_POLL.min(deadline - now)).await;
    }
  }

  /// An exposure of `target` (`expose_ms`): captures as pixels for
  /// `duration`, back to back, composited into the final frame with a strip
  /// of what showed for a while and went ([`expose::strip`]), JPEG-encoded.
  ///
  /// - `lead`: frames before the shutter, oldest first (a wait's last
  ///   unchanged frame and the frame that showed the change), kept within
  ///   the budget: what they show and the burst no longer does counts from
  ///   them. With only the frame that showed the change, what it shows
  ///   counts as appeared where it differs from the baseline's fingerprint.
  ///   A restart (the target changed size) drops them too.
  /// - Each capture is an agent op: a handoff or the user's input stops the
  ///   exposure with its error. A failed capture is retried until the
  ///   deadline (and a grace after it, for the final frame); still failing,
  ///   the exposure ends on the latest frame it has and says so.
  /// - At most [`EXPOSE_BUDGET`] bytes of frames are kept: past it the
  ///   sampling stride doubles (the frames kept stay evenly spaced, the
  ///   first and the latest kept). A target whose frames change size
  ///   restarts the burst; one frame too large for the budget is refused.
  /// - The final frame's fingerprint is kept under `key`, as a capture's.
  pub(crate) async fn expose(
    self: &Arc<Self>,
    key: &str,
    target_id: Option<&str>,
    max_width: Option<u32>,
    duration: Duration,
    lead: Lead,
  ) -> Result<Exposure, String> {
    let target = self.resolve_target(target_id).await?;
    let mw = max_width.unwrap_or_else(|| self.default_max_width());
    // Decoded with the first frame of the burst, once its geometry is known.
    let mut lead_frames = lead.frames;
    let n_lead = lead_frames.len() as u64;
    // (Tokio's clock: tests drive it.)
    let start = tokio::time::Instant::now();
    let deadline = start + duration;
    let mut burst = Burst::new(EXPOSE_BUDGET);
    let mut captured = 0usize;
    let mut restarted = false;
    let mut logical = (target.width, target.height);
    let mut failing: Option<String>;
    loop {
      let shot_at = start.elapsed();
      // Refused (a handoff, the user's input): the exposure stops.
      let guard = self.enter_agent_op(&target.id)?;
      let backend = self.backend.clone();
      let tid = target.id.clone();
      let got = tokio::spawn(async move {
        let _guard = guard;
        backend.capture_pixels(&tid, mw).await
      })
      .await
      .map_err(|e| format!("desktop capture task failed: {e}"))?;
      let done_at = start.elapsed();
      match got.and_then(|f| {
        if f.img.width() == 0 || f.img.height() == 0 {
          Err("the capture was empty".into())
        } else {
          Ok(f)
        }
      }) {
        Ok(f) => {
          failing = None;
          captured += 1;
          logical = (f.width, f.height);
          let bytes = f.img.as_raw().len();
          if bytes.saturating_mul(2 + lead_frames.len()) > EXPOSE_BUDGET {
            return Err(format!(
              "a {}x{} capture is too large to expose (at most {} MiB of frames): ask a smaller max_width",
              f.img.width(),
              f.img.height(),
              EXPOSE_BUDGET >> 20
            ));
          }
          // The lead frames join the burst with its first frame, at its
          // size: the same picture encoded at another scale is scaled to
          // it; another shape is not the same target's and goes.
          if !lead_frames.is_empty() {
            let geometry = (f.img.dimensions(), logical);
            let lead = std::mem::take(&mut lead_frames);
            let lead = tokio::task::spawn_blocking(move || {
              conform_lead(lead, geometry.0, geometry.1, EXPOSE_BUDGET)
            })
            .await
            .map_err(|e| format!("exposure task failed: {e}"))?;
            burst.lead(lead, geometry);
          }
          restarted |= burst.push(
            expose::Frame {
              t_ms: ((shot_at + done_at) / 2).as_millis() as u64 + n_lead,
              img: f.img,
            },
            logical,
          );
          if tokio::time::Instant::now() >= deadline {
            break;
          }
        }
        Err(e) => {
          failing = Some(e);
          if tokio::time::Instant::now() >= deadline + EXPOSE_GRACE {
            break;
          }
          tokio::time::sleep(Duration::from_millis(50)).await;
        }
      }
    }
    let span = start.elapsed();
    let (frames, kept_lead) = burst.finish();
    if frames.len() == kept_lead {
      return Err(failing.unwrap_or_else(|| "the exposure captured nothing".into()));
    }
    let analyzed = frames.len() - kept_lead;
    let stale_ms = span
      .as_millis()
      .saturating_sub(frames.last().map(|f| f.t_ms - n_lead).unwrap_or(0) as u128)
      as u64;
    // With only the frame that showed a change (no frame from before it),
    // what changed is told by the baseline's fingerprint.
    let trigger_baseline = (kept_lead == 1).then_some(lead.trigger_baseline).flatten();
    let quality = self.default_quality();
    // The analysis, the composite, its encoding and the final frame's
    // fingerprint: off the async workers, the pixels moved, not copied.
    let (analysis, data, image_size, main_size, fp) = tokio::task::spawn_blocking(move || {
      let params = expose::Params {
        first_changed: trigger_baseline.and_then(|fp| fp.changed_mask(&frames[0].img)),
        lead_frames: kept_lead,
        ..expose::Params::default()
      };
      let analysis = expose::analyze(&frames, &params);
      let image = expose::strip(&frames, &analysis);
      let last = &frames.last().expect("at least one frame").img;
      let fp = change::Fingerprint::of_image(last);
      let data = encode_jpeg(&image, quality);
      (analysis, data, image.dimensions(), last.dimensions(), fp)
    })
    .await
    .map_err(|e| format!("exposure task failed: {e}"))?;
    let data = data?;
    self
      .seen
      .lock()
      .expect("desktop seen lock")
      .insert(key.to_owned(), fp);
    Ok(Exposure {
      target,
      frame: CapturedFrame {
        width: logical.0,
        height: logical.1,
        encoded_width: image_size.0,
        encoded_height: image_size.1,
        codec: ScreenCodec::Jpeg,
        data,
      },
      main_size,
      analysis,
      captured,
      analyzed,
      span,
      restarted,
      failing: failing.map(|e| (e, stale_ms)),
    })
  }

  pub async fn act_for_agent(
    self: &Arc<Self>,
    target_id: Option<&str>,
    input: &ScreenInput,
  ) -> Result<ScreenTarget, String> {
    let target = self.resolve_target(target_id).await?;
    let guard = self.enter_agent_op(&target.id)?;
    if !target.interactive {
      return Err(format!("target `{}` is view-only", target.id));
    }
    check_in_bounds(&target, input)?;
    let backend = self.backend.clone();
    let tid = target.id.clone();
    let input = input.clone();
    // Own `guard` inside the spawned backend task so cancelling `desktop_act`
    // cannot allow a handoff to become Active while the backend is still typing.
    tokio::spawn(async move {
      let _guard = guard;
      backend.send_input(&tid, &input).await
    })
    .await
    .map_err(|e| format!("desktop input task failed: {e}"))??;
    Ok(target)
  }

  /// Starts a handoff with single-owner semantics on `target`'s privacy domain:
  /// - Rejects overlapping handoffs on the same domain.
  /// - Immediately reserves the domain in a non-attachable `Draining` state,
  ///   blocking new agent capture/input on the domain.
  /// - Drains all in-flight backend operations (even if their calling futures
  ///   were cancelled) before publishing `HandoffPhase::Active` and returning.
  pub async fn start_handoff(
    self: &Arc<Self>,
    thread: &str,
    target_id: Option<&str>,
    reason: &str,
  ) -> Result<StartedHandoff, String> {
    let target = self.resolve_target(target_id).await?;
    let domain = PrivacyDomain::of(&target.id);
    let n = self.next_id.fetch_add(1, Ordering::Relaxed);
    let id = format!("dh-{n}");
    let (phase_tx, phase_rx) = watch::channel(HandoffPhase::Draining);

    let drained = {
      let mut st = self.state.lock().expect("desktop state lock");
      let hold = st.holds.entry(domain.clone()).or_default();
      if let Some(existing) = &hold.handoff_id {
        return Err(format!(
          "a desktop handoff ({existing}) is already active on {}",
          domain.label()
        ));
      }
      hold.handoff_id = Some(id.clone());
      let drained = hold.drained.clone();
      st.handoffs.insert(
        id.clone(),
        ActiveHandoff {
          id: id.clone(),
          thread: thread.to_owned(),
          domain: domain.clone(),
          target_id: target.id.clone(),
          target_title: target.title.clone(),
          reason: reason.to_owned(),
          phase_tx,
        },
      );
      drained
    };

    // Build the RAII guard BEFORE awaiting drain so cancelling `start_handoff`
    // while waiting for in-flight ops still releases the hold cleanly.
    let started = StartedHandoff {
      id: id.clone(),
      target,
      phase: phase_rx,
      engine: self.clone(),
      finished: false,
    };

    // Drain any in-flight backend operations on this domain before publishing
    // `Active` and announcing that the user has exclusive private control.
    loop {
      let notified = drained.notified();
      let remaining = {
        let st = self.state.lock().expect("desktop state lock");
        st.holds.get(&domain).map(|h| h.in_flight).unwrap_or(0)
      };
      if remaining == 0 {
        break;
      }
      notified.await;
    }

    // Publish `Active` only once the backend drain has completed.
    {
      let st = self.state.lock().expect("desktop state lock");
      if let Some(h) = st.handoffs.get(&id) {
        let _ = h.phase_tx.send(HandoffPhase::Active);
      }
    }

    Ok(started)
  }

  /// Ends a handoff, releases its domain hold, and broadcasts `Ended` to every
  /// waiting owner and attached viewer.
  pub fn end_handoff(
    &self,
    handoff_id: &str,
    done: bool,
    note: Option<String>,
    reason: String,
  ) -> bool {
    let mut st = self.state.lock().expect("desktop state lock");
    let Some(h) = st.handoffs.remove(handoff_id) else {
      return false;
    };
    if let Some(hold) = st.holds.get_mut(&h.domain)
      && hold.handoff_id.as_deref() == Some(handoff_id)
    {
      hold.handoff_id = None;
    }
    let _ = h
      .phase_tx
      .send(HandoffPhase::Ended(HandoffResult { done, note, reason }));
    true
  }

  pub fn active_handoffs(&self) -> Vec<HandoffSummary> {
    let st = self.state.lock().expect("desktop state lock");
    st.handoffs
      .values()
      .filter(|h| matches!(*h.phase_tx.borrow(), HandoffPhase::Active))
      .map(|h| HandoffSummary {
        id: h.id.clone(),
        thread: h.thread.clone(),
        target_id: h.target_id.clone(),
        target_title: h.target_title.clone(),
        reason: h.reason.clone(),
      })
      .collect()
  }

  fn note_viewer(&self, target_id: &str, delta: isize) {
    let domain = PrivacyDomain::of(target_id);
    let mut st = self.state.lock().expect("desktop state lock");
    let hold = st.holds.entry(domain).or_default();
    if delta > 0 {
      hold.viewers = hold.viewers.saturating_add(delta as usize);
    } else {
      hold.viewers = hold.viewers.saturating_sub((-delta) as usize);
    }
  }

  fn note_user_input(&self, target_id: &str) {
    let domain = PrivacyDomain::of(target_id);
    let mut st = self.state.lock().expect("desktop state lock");
    st.holds.entry(domain).or_default().last_user_input = Some(Instant::now());
  }

  /// Serves an incoming `stitch/screen/1` stream from a trusted peer node.
  pub async fn serve_remote(self: Arc<Self>, node_name: String, mut stream: ScreenStream) {
    let first = match stream.recv_client().await {
      Ok(m) => m,
      Err(_) => return,
    };
    match first {
      ScreenClientMsg::ListTargets => {
        match self.list_targets().await {
          Ok(targets) => {
            let _ = stream.send_server(&ScreenServerMsg::Targets(targets)).await;
          }
          Err(message) => {
            let _ = stream
              .send_server(&ScreenServerMsg::Error {
                message,
                fatal: true,
              })
              .await;
          }
        }
        stream.finish().await;
      }
      ScreenClientMsg::Hello {
        version,
        handoff,
        target,
        fps,
        max_width,
        quality,
      } => {
        // 1 on `stitch/screen/1`, 2 on `stitch/screen/2`.
        let speaks = stream.version();
        if version != speaks {
          let _ = stream
            .send_server(&ScreenServerMsg::Error {
              message: format!("screen protocol version {version}, this node speaks {speaks}"),
              fatal: true,
            })
            .await;
          stream.finish().await;
          return;
        }
        let (mut sender, mut receiver) = stream.split();
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<ScreenServerMsg>(16);
        let (frame_tx, mut frame_rx) = watch::channel::<Option<ScreenServerMsg>>(None);
        let (in_tx, in_rx) = mpsc::channel::<ScreenClientMsg>(64);

        let reader = tokio::spawn(async move {
          while let Ok(msg) = receiver.recv_client().await {
            let bye = matches!(msg, ScreenClientMsg::Bye);
            if in_tx.send(msg).await.is_err() || bye {
              break;
            }
          }
        });

        let writer = tokio::spawn(async move {
          loop {
            tokio::select! {
              biased;
              ctrl = ctrl_rx.recv() => {
                let Some(mut msg) = ctrl else { break };
                // The session's Welcome says this connection's version.
                if let ScreenServerMsg::Welcome { version, .. } = &mut msg {
                  *version = speaks;
                }
                let ended = matches!(
                  msg,
                  ScreenServerMsg::Ended { .. } | ScreenServerMsg::Error { fatal: true, .. }
                );
                if sender.send_server(&msg).await.is_err() || ended {
                  break;
                }
              }
              res = frame_rx.changed() => {
                if res.is_err() {
                  continue;
                }
                let frame = frame_rx.borrow_and_update().clone();
                if let Some(msg) = frame && sender.send_server(&msg).await.is_err() {
                  break;
                }
              }
            }
          }
          sender.finish().await;
        });

        self
          .serve_session(
            node_name,
            AttachParams {
              handoff,
              target,
              fps,
              max_width,
              quality,
            },
            ScreenSink {
              control: ctrl_tx,
              frame: frame_tx,
            },
            in_rx,
          )
          .await;

        reader.abort();
        let _ = writer.await;
      }
      _ => {
        let _ = stream
          .send_server(&ScreenServerMsg::Error {
            message: "expected Hello or ListTargets".into(),
            fatal: true,
          })
          .await;
        stream.finish().await;
      }
    }
  }

  /// Serves a live screen session over channels (shared by local API and remote iroh).
  pub async fn serve_session(
    self: Arc<Self>,
    node_name: String,
    params: AttachParams,
    sink: ScreenSink,
    mut in_rx: mpsc::Receiver<ScreenClientMsg>,
  ) {
    if !self.enabled {
      let _ = sink
        .control
        .send(ScreenServerMsg::Error {
          message: "desktop screen streaming is disabled on this node".into(),
          fatal: true,
        })
        .await;
      return;
    }

    let (handoff_id, handoff_target, handoff_reason, mut handoff_phase) =
      if let Some(hid) = params.handoff.as_deref() {
        let found = {
          let st = self.state.lock().expect("desktop state lock");
          st.handoffs
            .get(hid)
            .filter(|h| matches!(*h.phase_tx.borrow(), HandoffPhase::Active))
            .map(|h| {
              (
                h.id.clone(),
                h.target_id.clone(),
                h.reason.clone(),
                h.phase_tx.subscribe(),
              )
            })
        };
        match found {
          Some((id, tid, reason, rx)) => (Some(id), Some(tid), Some(reason), Some(rx)),
          None => {
            let _ = sink
              .control
              .send(ScreenServerMsg::Error {
                message: format!("handoff `{hid}` is no longer active"),
                fatal: true,
              })
              .await;
            return;
          }
        }
      } else {
        (None, None, None, None)
      };

    let wanted = handoff_target.as_deref().or(params.target.as_deref());
    let mut current_target = match self.resolve_target(wanted).await {
      Ok(t) => t,
      Err(message) => {
        let _ = sink
          .control
          .send(ScreenServerMsg::Error {
            message,
            fatal: true,
          })
          .await;
        return;
      }
    };

    let mut fps = if params.fps == 0 {
      self.default_fps()
    } else {
      params.fps.clamp(1, 20)
    };
    let mut max_width = if params.max_width == 0 {
      self.default_max_width()
    } else {
      params.max_width.clamp(320, 3840)
    };
    let mut quality = if params.quality == 0 {
      self.default_quality()
    } else {
      params.quality.clamp(10, 95)
    };

    if sink
      .control
      .send(ScreenServerMsg::Welcome {
        version: SCREEN_VERSION,
        node: node_name,
        target: current_target.clone(),
        handoff: handoff_id.clone(),
        reason: handoff_reason,
      })
      .await
      .is_err()
    {
      return;
    }

    self.note_viewer(&current_target.id, 1);

    // Track held pointer buttons and keys so they are released cleanly if the
    // viewer disconnects or switches targets mid-drag/mid-chord.
    let mut held_buttons: HashMap<ScreenButton, (f64, f64)> = HashMap::new();
    let mut held_keys: HashSet<String> = HashSet::new();

    let mut seq: u64 = 0;
    let mut last_hash: Option<[u8; 32]> = None;
    let mut force_next = true;
    let mut tick = tokio::time::interval(Duration::from_millis((1000 / fps as u64).max(50)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let end_reason = loop {
      if let Some(rx) = &handoff_phase
        && let HandoffPhase::Ended(res) = rx.borrow().clone()
      {
        break res.reason;
      }

      tokio::select! {
        biased;
        ended = wait_handoff_ended(&mut handoff_phase) => {
          break ended;
        }
        _ = sink.control.closed() => {
          break "client disconnected".to_string();
        }
        msg = in_rx.recv() => {
          let Some(msg) = msg else {
            break "client disconnected".to_string();
          };
          match msg {
            ScreenClientMsg::Bye => break "closed by client".to_string(),
            ScreenClientMsg::ListTargets => {
              if let Ok(list) = self.list_targets().await
                && sink.control.send(ScreenServerMsg::Targets(list)).await.is_err()
              {
                break "client disconnected".to_string();
              }
            }
            ScreenClientMsg::SelectTarget { target } => {
              if handoff_id.is_some()
                && PrivacyDomain::of(&target) != PrivacyDomain::of(&current_target.id)
              {
                let _ = sink.control.send(ScreenServerMsg::Error {
                  message: "cannot switch outside the active handoff's privacy boundary".into(),
                  fatal: false,
                }).await;
                continue;
              }
              match self.resolve_target(Some(&target)).await {
                Ok(next) => {
                  release_held(&*self.backend, &current_target.id, &mut held_buttons, &mut held_keys).await;
                  self.note_viewer(&current_target.id, -1);
                  current_target = next;
                  self.note_viewer(&current_target.id, 1);
                  last_hash = None;
                  force_next = true;
                  let _ = sink.control.send(ScreenServerMsg::Notice {
                    message: format!("switched to {} ({})", current_target.id, current_target.title),
                  }).await;
                }
                Err(message) => {
                  let _ = sink.control.send(ScreenServerMsg::Error { message, fatal: false }).await;
                }
              }
            }
            ScreenClientMsg::Tune { fps: f, max_width: mw, quality: q } => {
              if f > 0 {
                fps = f.clamp(1, 20);
                tick = tokio::time::interval(Duration::from_millis((1000 / fps as u64).max(50)));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
              }
              if mw > 0 {
                max_width = mw.clamp(320, 3840);
              }
              if q > 0 {
                quality = q.clamp(10, 95);
              }
              force_next = true;
            }
            ScreenClientMsg::RequestFrame => {
              force_next = true;
            }
            ScreenClientMsg::Input(ev) => {
              self.note_user_input(&current_target.id);
              match &ev {
                ScreenInput::Button { x, y, button, down: true } => {
                  held_buttons.insert(*button, (*x, *y));
                }
                ScreenInput::Button { button, down: false, .. } => {
                  held_buttons.remove(button);
                }
                ScreenInput::Key { key, action: ScreenKeyAction::Down, .. } => {
                  held_keys.insert(key.clone());
                }
                ScreenInput::Key { key, action: ScreenKeyAction::Up, .. } => {
                  held_keys.remove(key);
                }
                _ => {}
              }
              if let Err(message) = self.backend.send_input(&current_target.id, &ev).await {
                let _ = sink.control.send(ScreenServerMsg::Error { message, fatal: false }).await;
              } else {
                force_next = true;
              }
            }
            ScreenClientMsg::HandBack { done, note } => {
              let reason = if done {
                "handed back".to_string()
              } else {
                "handoff cancelled".to_string()
              };
              if let Some(hid) = &handoff_id {
                self.end_handoff(hid, done, note, reason.clone());
              }
              break reason;
            }
            ScreenClientMsg::Hello { .. } => {}
          }
        }
        _ = tick.tick() => {
          if sink.control.is_closed() {
            break "client disconnected".to_string();
          }
          match self.backend.capture(&current_target.id, max_width, quality).await {
            Ok(frame) => {
              let h = *blake3::hash(&frame.data).as_bytes();
              if force_next || last_hash != Some(h) {
                force_next = false;
                last_hash = Some(h);
                seq += 1;
                let msg = ScreenServerMsg::Frame {
                  seq,
                  width: frame.width,
                  height: frame.height,
                  encoded_width: frame.encoded_width,
                  encoded_height: frame.encoded_height,
                  codec: frame.codec,
                  data: frame.data,
                };
                // Overwrite the single latest-frame slot: never piles up
                // frames if the viewer is slow.
                sink.frame.send_replace(Some(msg));
              }
            }
            Err(message) => {
              if sink.control.send(ScreenServerMsg::Error { message, fatal: false }).await.is_err() {
                break "client disconnected".to_string();
              }
            }
          }
        }
      }
    };

    release_held(
      &*self.backend,
      &current_target.id,
      &mut held_buttons,
      &mut held_keys,
    )
    .await;
    self.note_viewer(&current_target.id, -1);
    let _ = sink
      .control
      .send(ScreenServerMsg::Ended { reason: end_reason })
      .await;
  }
}

/// A pointer action's point must be inside the target's logical size (what
/// `desktop_list` and `desktop_capture` report): outside it, the input would
/// land on whatever is beside the target (another window, another display).
fn check_in_bounds(target: &ScreenTarget, input: &ScreenInput) -> Result<(), String> {
  let (x, y) = match input {
    ScreenInput::Move { x, y }
    | ScreenInput::Button { x, y, .. }
    | ScreenInput::Click { x, y, .. }
    | ScreenInput::Scroll { x, y, .. } => (*x, *y),
    ScreenInput::Key { .. } | ScreenInput::Text { .. } => return Ok(()),
  };
  if target.width == 0 || target.height == 0 {
    return Ok(());
  }
  let (w, h) = (target.width as f64, target.height as f64);
  if !(x.is_finite() && y.is_finite() && (0.0..=w).contains(&x) && (0.0..=h).contains(&y)) {
    return Err(format!(
      "({x}, {y}) is outside `{}`, whose logical size is {}x{}: x and y are its logical pixels (0..{}, 0..{}), as desktop_capture reports them; a point read off a scaled-down image is multiplied by logical width / image width first",
      target.id, target.width, target.height, target.width, target.height
    ));
  }
  Ok(())
}

async fn wait_handoff_ended(phase: &mut Option<watch::Receiver<HandoffPhase>>) -> String {
  let Some(rx) = phase.as_mut() else {
    return std::future::pending().await;
  };
  loop {
    if let HandoffPhase::Ended(res) = rx.borrow().clone() {
      return res.reason;
    }
    if rx.changed().await.is_err() {
      return "handoff ended".into();
    }
  }
}

async fn release_held(
  backend: &dyn SurfaceBackend,
  target_id: &str,
  held_buttons: &mut HashMap<ScreenButton, (f64, f64)>,
  held_keys: &mut HashSet<String>,
) {
  for (button, (x, y)) in held_buttons.drain() {
    let _ = backend
      .send_input(
        target_id,
        &ScreenInput::Button {
          x,
          y,
          button,
          down: false,
        },
      )
      .await;
  }
  for key in held_keys.drain() {
    let _ = backend
      .send_input(
        target_id,
        &ScreenInput::Key {
          key,
          action: ScreenKeyAction::Up,
          modifiers: Vec::new(),
        },
      )
      .await;
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::AtomicUsize;

  struct FakeBackend {
    targets: Vec<ScreenTarget>,
    frame_counter: AtomicUsize,
    inputs: Mutex<Vec<(String, ScreenInput)>>,
    /// Optional gate to pause a capture in flight (for drain testing).
    capture_started: Option<Arc<Notify>>,
    capture_release: Option<Arc<Notify>>,
    /// Optional gate to pause input in flight after accepting a command.
    input_started: Option<Arc<Notify>>,
    input_release: Option<Arc<Notify>>,
  }

  impl FakeBackend {
    fn new() -> Arc<Self> {
      Arc::new(Self {
        targets: vec![
          ScreenTarget {
            id: "display:0".into(),
            title: "Main Display".into(),
            kind: "display".into(),
            width: 1920,
            height: 1080,
            interactive: true,
          },
          ScreenTarget {
            id: "window:0x1".into(),
            title: "Launcher".into(),
            kind: "window".into(),
            width: 800,
            height: 600,
            interactive: true,
          },
          ScreenTarget {
            id: "ext:iso:1".into(),
            title: "Isolated Surface".into(),
            kind: "surface".into(),
            width: 1280,
            height: 720,
            interactive: true,
          },
        ],
        frame_counter: AtomicUsize::new(0),
        inputs: Mutex::new(Vec::new()),
        capture_started: None,
        capture_release: None,
        input_started: None,
        input_release: None,
      })
    }

    fn gated(started: Arc<Notify>, release: Arc<Notify>) -> Arc<Self> {
      let mut base = Arc::try_unwrap(Self::new()).ok().unwrap();
      base.capture_started = Some(started);
      base.capture_release = Some(release);
      Arc::new(base)
    }

    fn gated_input(started: Arc<Notify>, release: Arc<Notify>) -> Arc<Self> {
      let mut base = Arc::try_unwrap(Self::new()).ok().unwrap();
      base.input_started = Some(started);
      base.input_release = Some(release);
      Arc::new(base)
    }
  }

  impl SurfaceBackend for FakeBackend {
    fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
      let targets = self.targets.clone();
      Box::pin(async move { Ok(targets) })
    }

    fn capture(
      &self,
      _target_id: &str,
      _max_width: u32,
      _quality: u8,
    ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
      let n = self.frame_counter.fetch_add(1, Ordering::SeqCst) as u8;
      let started = self.capture_started.clone();
      let release = self.capture_release.clone();
      Box::pin(async move {
        if let Some(s) = started {
          s.notify_waiters();
        }
        if let Some(r) = release {
          r.notified().await;
        }
        Ok(CapturedFrame {
          width: 1280,
          height: 720,
          encoded_width: 1280,
          encoded_height: 720,
          codec: ScreenCodec::Jpeg,
          data: vec![0xff, 0xd8, n, 0xff, 0xd9],
        })
      })
    }

    fn send_input(
      &self,
      target_id: &str,
      input: &ScreenInput,
    ) -> BackendFuture<'_, Result<(), String>> {
      self
        .inputs
        .lock()
        .unwrap()
        .push((target_id.to_owned(), input.clone()));
      let started = self.input_started.clone();
      let release = self.input_release.clone();
      Box::pin(async move {
        if let Some(s) = started {
          s.notify_waiters();
        }
        if let Some(r) = release {
          r.notified().await;
        }
        Ok(())
      })
    }
  }

  #[tokio::test]
  async fn window_handoff_protects_entire_native_desktop_while_isolated_surface_stays_separate() {
    let backend = FakeBackend::new();
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());

    // Start a handoff on a native window.
    let mut started = engine
      .start_handoff("t1", Some("window:0x1"), "log in")
      .await
      .unwrap();

    // Capturing the containing display or acting on any native target is refused.
    let disp_err = engine
      .capture_for_agent(Some("display:0"), None)
      .await
      .unwrap_err();
    assert!(disp_err.contains("handoff"), "unexpected: {disp_err}");
    let act_err = engine
      .act_for_agent(Some("display:0"), &ScreenInput::Text { text: "no".into() })
      .await
      .unwrap_err();
    assert!(act_err.contains("handoff"), "unexpected: {act_err}");

    // Starting a second handoff on the native desktop is rejected (single owner).
    let overlap = engine
      .start_handoff("t2", Some("display:0"), "second")
      .await
      .err()
      .expect("overlapping native handoff must fail");
    assert!(overlap.contains("already active"), "unexpected: {overlap}");

    // An isolated external surface has its own privacy boundary and remains accessible.
    assert!(
      engine
        .capture_for_agent(Some("ext:iso:1"), None)
        .await
        .is_ok()
    );

    started.finish(true, None, "done".into());
    // After finishing, native desktop is accessible again.
    assert!(
      engine
        .capture_for_agent(Some("display:0"), None)
        .await
        .is_ok()
    );
  }

  #[tokio::test]
  async fn start_handoff_drains_in_flight_agent_capture_before_returning() {
    let cap_started = Arc::new(Notify::new());
    let cap_release = Arc::new(Notify::new());
    let backend = FakeBackend::gated(cap_started.clone(), cap_release.clone());
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend);

    let e1 = engine.clone();
    let cap_task = tokio::spawn(async move { e1.capture_for_agent(Some("display:0"), None).await });
    cap_started.notified().await;

    let e2 = engine.clone();
    let handoff_task =
      tokio::spawn(async move { e2.start_handoff("t1", Some("window:0x1"), "log in").await });

    // Give start_handoff time to set the hold and block on drain.
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
      !handoff_task.is_finished(),
      "start_handoff must wait for in-flight capture to drain"
    );
    // New agent captures are already blocked while draining.
    assert!(
      engine
        .capture_for_agent(Some("display:0"), None)
        .await
        .is_err()
    );

    // Release the in-flight capture: both tasks now complete.
    cap_release.notify_waiters();
    assert!(cap_task.await.unwrap().is_ok());
    let mut started = handoff_task.await.unwrap().unwrap();
    started.finish(true, None, "done".into());
  }

  #[tokio::test]
  async fn cancelling_handoff_releases_hold_and_closes_all_attached_viewers() {
    let backend = FakeBackend::new();
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend);

    let started = engine
      .start_handoff("t1", Some("window:0x1"), "log in")
      .await
      .unwrap();
    let hid = started.id.clone();

    // Attach two viewers to the same handoff.
    let spawn_viewer = |e: Arc<DesktopEngine>, hid: String| {
      let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
      let (frame_tx, _frame_rx) = watch::channel(None);
      let (_in_tx, in_rx) = mpsc::channel(16);
      let h = tokio::spawn(async move {
        e.serve_session(
          "desktop".into(),
          AttachParams {
            handoff: Some(hid),
            target: None,
            fps: 10,
            max_width: 1280,
            quality: 70,
          },
          ScreenSink {
            control: ctrl_tx,
            frame: frame_tx,
          },
          in_rx,
        )
        .await;
      });
      (h, ctrl_rx, _in_tx)
    };

    let (v1, mut rx1, _tx1) = spawn_viewer(engine.clone(), hid.clone());
    let (v2, mut rx2, _tx2) = spawn_viewer(engine.clone(), hid);
    assert!(matches!(
      rx1.recv().await,
      Some(ScreenServerMsg::Welcome { .. })
    ));
    assert!(matches!(
      rx2.recv().await,
      Some(ScreenServerMsg::Welcome { .. })
    ));

    // Drop `started` (simulating tool future cancellation).
    drop(started);

    // Both viewers immediately receive Ended, and the hold is released.
    assert!(matches!(
      tokio::time::timeout(Duration::from_secs(2), rx1.recv()).await,
      Ok(Some(ScreenServerMsg::Ended { .. }))
    ));
    assert!(matches!(
      tokio::time::timeout(Duration::from_secs(2), rx2.recv()).await,
      Ok(Some(ScreenServerMsg::Ended { .. }))
    ));
    v1.await.unwrap();
    v2.await.unwrap();
    assert!(
      engine
        .capture_for_agent(Some("display:0"), None)
        .await
        .is_ok()
    );
  }

  /// An exposure's frames past its budget: the stride doubles, the frames
  /// kept stay evenly spaced from the first, and the latest is kept; a
  /// frame of another size restarts the burst.
  #[test]
  fn a_burst_thins_evenly_within_its_budget_and_restarts_on_a_new_size() {
    const L: (u32, u32) = (1920, 1080);
    let frame = |t: u64, w: u32| expose::Frame {
      t_ms: t,
      img: image::RgbImage::new(w, 10),
    };
    // 300 bytes a frame, 3000 bytes: at most 10 held.
    let mut b = Burst::new(3000);
    for t in 0..50 {
      assert!(!b.push(frame(t, 10), L));
    }
    let ts: Vec<u64> = b.finish().0.iter().map(|f| f.t_ms).collect();
    assert!(ts.len() <= 10, "{ts:?}");
    assert_eq!(ts.first(), Some(&0));
    assert_eq!(ts.last(), Some(&49));
    let gaps: HashSet<u64> = ts[..ts.len() - 1].windows(2).map(|w| w[1] - w[0]).collect();
    assert_eq!(gaps.len(), 1, "evenly spaced: {ts:?}");
    // Another size: the burst starts again from it.
    let mut b = Burst::new(3000);
    for t in 0..5 {
      b.push(frame(t, 10), L);
    }
    assert!(b.push(frame(5, 20), L));
    b.push(frame(6, 20), L);
    let ts: Vec<u64> = b.finish().0.iter().map(|f| f.t_ms).collect();
    assert_eq!(ts, [5, 6]);
    // Another logical size with the same image size (a window resized
    // from 1920x1080 to 1280x720, both shrunk to one width): another
    // geometry too.
    let mut b = Burst::new(3000);
    b.lead(vec![frame(0, 10)], ((10, 10), L));
    b.push(frame(1, 10), L);
    assert!(b.push(frame(2, 10), (1280, 720)));
    b.push(frame(3, 10), (1280, 720));
    let (frames, lead) = b.finish();
    assert_eq!(lead, 0);
    assert_eq!(frames.iter().map(|f| f.t_ms).collect::<Vec<_>>(), [2, 3]);
  }

  /// A triggered exposure's lead frames count in the budget and stay while
  /// the burst thins; a size change drops them with the rest.
  #[test]
  fn a_bursts_lead_frames_share_its_budget_and_go_with_a_restart() {
    const L: (u32, u32) = (1920, 1080);
    let frame = |t: u64, w: u32| expose::Frame {
      t_ms: t,
      img: image::RgbImage::new(w, 10),
    };
    let mut b = Burst::new(3000);
    b.lead(vec![frame(0, 10), frame(1, 10)], ((10, 10), L));
    for t in 2..60 {
      assert!(!b.push(frame(t, 10), L));
    }
    let (frames, lead) = b.finish();
    assert_eq!(lead, 2);
    let ts: Vec<u64> = frames.iter().map(|f| f.t_ms).collect();
    assert!(
      ts.len() <= 10,
      "within the budget, the lead's included: {ts:?}"
    );
    assert_eq!(&ts[..3], [0, 1, 2]);
    assert_eq!(ts.last(), Some(&59));
    // Thinned, then resized: the lead goes with the rest, nothing is
    // stretched, the burst goes on from the new size.
    let mut b = Burst::new(3000);
    b.lead(vec![frame(0, 10), frame(1, 10)], ((10, 10), L));
    for t in 2..60 {
      b.push(frame(t, 10), L);
    }
    assert!(b.push(frame(60, 12), L));
    for t in 61..64 {
      assert!(!b.push(frame(t, 12), L));
    }
    let (frames, lead) = b.finish();
    assert_eq!(lead, 0);
    assert_eq!(
      frames.iter().map(|f| f.t_ms).collect::<Vec<_>>(),
      [60, 61, 62, 63]
    );
    assert!(frames.iter().all(|f| f.img.dimensions() == (12, 10)));
    // A capture of another size than the lead's: the lead goes.
    let mut b = Burst::new(3000);
    b.lead(vec![frame(0, 10), frame(1, 10)], ((10, 10), L));
    assert!(b.push(frame(2, 20), L));
    b.push(frame(3, 20), L);
    let (frames, lead) = b.finish();
    assert_eq!(lead, 0);
    assert_eq!(frames.iter().map(|f| f.t_ms).collect::<Vec<_>>(), [2, 3]);
  }

  /// Lead frames are checked from their headers before they are decoded:
  /// another logical size, another shape, unreadable, or too large for the
  /// budget, all go; the same shape at another scale is scaled.
  #[test]
  fn lead_frames_are_checked_before_they_are_decoded() {
    const L: (u32, u32) = (1920, 1080);
    let jpeg = |w: u32, h: u32, logical: (u32, u32)| CapturedFrame {
      width: logical.0,
      height: logical.1,
      encoded_width: w,
      encoded_height: h,
      codec: ScreenCodec::Jpeg,
      data: encode_jpeg(&image::RgbImage::new(w, h), 72).unwrap(),
    };
    let big = 1 << 30;
    let scaled = conform_lead(vec![jpeg(96, 54, L), jpeg(96, 54, L)], (48, 27), L, big);
    assert_eq!(scaled.len(), 2);
    assert_eq!(scaled[1].img.dimensions(), (48, 27));
    assert_eq!(scaled[1].t_ms, 1);
    // Another logical size, though the image size is the burst's.
    assert!(conform_lead(vec![jpeg(48, 27, (1280, 720))], (48, 27), L, big).is_empty());
    // Another shape.
    assert!(conform_lead(vec![jpeg(96, 96, L)], (48, 27), L, big).is_empty());
    // Not an image.
    let mut junk = jpeg(48, 27, L);
    junk.data = b"not an image".to_vec();
    assert!(conform_lead(vec![junk], (48, 27), L, big).is_empty());
    // An RGBA16 PNG (an external provider's) decodes at 8 bytes a pixel,
    // and to RGB8 beside that: counted so, not as 3 bytes a pixel.
    let mut png = Vec::new();
    image::DynamicImage::ImageRgba16(image::ImageBuffer::new(16, 9))
      .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
      .unwrap();
    let rgba16 = CapturedFrame {
      width: L.0,
      height: L.1,
      encoded_width: 16,
      encoded_height: 9,
      codec: ScreenCodec::Png,
      data: png,
    };
    let need = 16 * 9 * 8 + 16 * 9 * 3 + 16 * 9 * 3 * 3;
    assert!(conform_lead(vec![rgba16.clone()], (16, 9), L, need - 1).is_empty());
    let ok = conform_lead(vec![rgba16], (16, 9), L, need);
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].img.dimensions(), (16, 9));
    // Decoded at 96x54 beside two burst frames and the lead's: past a
    // budget smaller than that, none is decoded.
    let need = 96 * 54 * 3 + 48 * 27 * 3 * 3;
    assert!(conform_lead(vec![jpeg(96, 54, L)], (48, 27), L, need - 1).is_empty());
    assert_eq!(
      conform_lead(vec![jpeg(96, 54, L)], (48, 27), L, need).len(),
      1
    );
  }

  /// A screen that changes only when input reaches it, after `lag` more
  /// captures (a slow UI): its frames are the count of inputs it showed.
  struct SlowScreen {
    inputs: AtomicUsize,
    shown: AtomicUsize,
    lag: usize,
    captures_since: AtomicUsize,
  }

  impl SurfaceBackend for SlowScreen {
    fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
      Box::pin(async move {
        Ok(vec![ScreenTarget {
          id: "window:0x2".into(),
          title: "Launcher".into(),
          kind: "window".into(),
          width: 1906,
          height: 2084,
          interactive: true,
        }])
      })
    }

    fn capture(
      &self,
      _target_id: &str,
      _max_width: u32,
      _quality: u8,
    ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
      let inputs = self.inputs.load(Ordering::SeqCst);
      if self.shown.load(Ordering::SeqCst) < inputs
        && self.captures_since.fetch_add(1, Ordering::SeqCst) >= self.lag
      {
        self.shown.store(inputs, Ordering::SeqCst);
      }
      let n = self.shown.load(Ordering::SeqCst) as u8;
      Box::pin(async move {
        Ok(CapturedFrame {
          width: 1906,
          height: 2084,
          encoded_width: 1317,
          encoded_height: 1440,
          codec: ScreenCodec::Jpeg,
          data: vec![0xff, 0xd8, n, 0xff, 0xd9],
        })
      })
    }

    fn send_input(
      &self,
      _target_id: &str,
      _input: &ScreenInput,
    ) -> BackendFuture<'_, Result<(), String>> {
      self.inputs.fetch_add(1, Ordering::SeqCst);
      self.captures_since.store(0, Ordering::SeqCst);
      Box::pin(async move { Ok(()) })
    }
  }

  fn yolo_ctx<'a>(
    thread: &'a stitch_records::RecordId,
    asker: &'a crate::tools::Asker,
    dir: &'a std::path::Path,
  ) -> tools::CallCtx<'a> {
    tools::CallCtx {
      node: "desktop",
      thread,
      asker,
      read_only: false,
      scratch: dir,
    }
  }

  /// desktop_act with wait_change_ms: the screen before, the action, then
  /// the capture once the pixels changed (three captures later here), with
  /// the logical size to act in; desktop_capture with wait_change_ms on a
  /// screen that does not move says so at its timeout.
  #[tokio::test]
  async fn an_action_returns_the_screen_once_it_changed() {
    use crate::tools::Asker;
    let backend = Arc::new(SlowScreen {
      inputs: AtomicUsize::new(0),
      shown: AtomicUsize::new(0),
      lag: 3,
      captures_since: AtomicUsize::new(0),
    });
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let thread: stitch_records::RecordId = "2026-12-04T120000Z-desktop-test".parse().unwrap();
    let asker = Asker {
      approver: None,
      read_only: false,
      yolo: true,
    };
    let ctx = yolo_ctx(&thread, &asker, dir.path());
    let res = tools::call(
      &engine,
      &ctx,
      "desktop_act",
      &serde_json::json!({"target": "window:0x2", "action": "click", "x": 1092, "y": 2046, "wait_change_ms": 5000}),
    )
    .await;
    assert!(res.ok, "{}", res.output);
    assert!(res.output.contains("Sent click"), "{}", res.output);
    assert!(res.output.contains("The screen changed"), "{}", res.output);
    assert!(res.output.contains("logical 1906x2084"), "{}", res.output);
    assert_eq!(res.images.len(), 1);
    assert_eq!(backend.shown.load(Ordering::SeqCst), 1);

    // Nothing moves: the capture after its timeout, said unchanged.
    let started = Instant::now();
    let res = tools::call(
      &engine,
      &ctx,
      "desktop_capture",
      &serde_json::json!({"target": "window:0x2", "wait_change_ms": 600}),
    )
    .await;
    assert!(res.ok, "{}", res.output);
    assert!(
      res
        .output
        .contains("No change from your previous capture within 0.6 s"),
      "{}",
      res.output
    );
    assert!(started.elapsed() >= Duration::from_millis(600));
    assert_eq!(res.images.len(), 1);
  }

  /// A pointer action outside the target's logical size (a point read off a
  /// scaled image, not scaled back) is refused before any input is sent, so
  /// it cannot land beside the window.
  #[tokio::test]
  async fn a_point_outside_the_targets_logical_size_is_refused() {
    use crate::tools::Asker;
    let backend = FakeBackend::new();
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let thread: stitch_records::RecordId = "2026-12-04T120000Z-desktop-test".parse().unwrap();
    let asker = Asker {
      approver: None,
      read_only: false,
      yolo: true,
    };
    let ctx = yolo_ctx(&thread, &asker, dir.path());
    let res = tools::call(
      &engine,
      &ctx,
      "desktop_act",
      &serde_json::json!({"target": "window:0x1", "action": "click", "x": 900, "y": 20}),
    )
    .await;
    assert!(!res.ok);
    assert!(
      res.output.contains("logical size is 800x600"),
      "{}",
      res.output
    );
    assert_eq!(backend.inputs.lock().unwrap().len(), 0);
    let res = tools::call(
      &engine,
      &ctx,
      "desktop_act",
      &serde_json::json!({"target": "window:0x1", "action": "click", "x": 799.5, "y": 600}),
    )
    .await;
    assert!(res.ok, "{}", res.output);
    // Keys and text have no point.
    let res = tools::call(
      &engine,
      &ctx,
      "desktop_act",
      &serde_json::json!({"target": "window:0x1", "action": "key", "key": "enter"}),
    )
    .await;
    assert!(res.ok, "{}", res.output);
    assert_eq!(backend.inputs.lock().unwrap().len(), 2);
  }

  #[tokio::test]
  async fn desktop_act_fails_closed_with_zero_backend_calls_when_approver_absent() {
    use crate::tools::Asker;

    let backend = FakeBackend::new();
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let thread: stitch_records::RecordId = "2026-12-02T140000Z-desktop-test".parse().unwrap();
    let asker = Asker {
      approver: None,
      read_only: false,
      yolo: false,
    };
    let ctx = tools::CallCtx {
      node: "desktop",
      thread: &thread,
      asker: &asker,
      read_only: false,
      scratch: dir.path(),
    };
    let res = tools::call(
      &engine,
      &ctx,
      "desktop_act",
      &serde_json::json!({"action": "click", "x": 10, "y": 20}),
    )
    .await;
    assert!(!res.ok);
    assert!(res.output.contains("approval"));
    assert_eq!(
      backend.inputs.lock().unwrap().len(),
      0,
      "backend must receive zero calls when approver is absent"
    );
  }

  #[tokio::test]
  async fn viewer_disconnect_releases_held_buttons_and_keys_and_bounds_frames() {
    let backend = FakeBackend::new();
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(16);
    let (frame_tx, mut frame_rx) = watch::channel(None);
    let (in_tx, in_rx) = mpsc::channel(16);

    let e = engine.clone();
    let srv = tokio::spawn(async move {
      e.serve_session(
        "desktop".into(),
        AttachParams {
          handoff: None,
          target: Some("display:0".into()),
          fps: 20,
          max_width: 1280,
          quality: 70,
        },
        ScreenSink {
          control: ctrl_tx,
          frame: frame_tx,
        },
        in_rx,
      )
      .await;
    });

    assert!(matches!(
      ctrl_rx.recv().await,
      Some(ScreenServerMsg::Welcome { .. })
    ));

    // Hold down left mouse button and Shift key, then disconnect abruptly.
    in_tx
      .send(ScreenClientMsg::Input(ScreenInput::Button {
        x: 50.0,
        y: 60.0,
        button: ScreenButton::Left,
        down: true,
      }))
      .await
      .unwrap();
    in_tx
      .send(ScreenClientMsg::Input(ScreenInput::Key {
        key: "shift".into(),
        action: ScreenKeyAction::Down,
        modifiers: vec![],
      }))
      .await
      .unwrap();

    // Pause reading frames while several capture ticks run: only the single
    // latest frame is retained (never an unbounded backlog).
    tokio::time::sleep(Duration::from_millis(160)).await;
    let latest = frame_rx.borrow_and_update().clone();
    assert!(matches!(
      latest,
      Some(ScreenServerMsg::Frame { seq, .. }) if seq >= 2
    ));

    // Disconnect abruptly without sending Button up or Key up.
    drop(in_tx);
    assert!(matches!(
      ctrl_rx.recv().await,
      Some(ScreenServerMsg::Ended { .. })
    ));
    srv.await.unwrap();

    let inputs = backend.inputs.lock().unwrap();
    assert!(
      inputs.iter().any(|(_, ev)| matches!(
        ev,
        ScreenInput::Button {
          button: ScreenButton::Left,
          down: false,
          ..
        }
      )),
      "disconnect must release held mouse button; got {inputs:?}"
    );
    assert!(
      inputs.iter().any(|(_, ev)| matches!(
        ev,
        ScreenInput::Key {
          key,
          action: ScreenKeyAction::Up,
          ..
        } if key == "shift"
      )),
      "disconnect must release held key; got {inputs:?}"
    );
  }

  #[cfg(all(unix, not(mobile)))]
  #[tokio::test]
  async fn external_provider_never_replays_failed_input() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls.log");
    let script = format!(
      r#"
import json, sys
for line in sys.stdin:
  req = json.loads(line)
  if req["op"] == "input":
    with open({:?}, "a") as f:
      f.write("input\n")
    sys.exit(1)
"#,
      log.to_string_lossy()
    );
    let mut providers = BTreeMap::new();
    providers.insert(
      "once".into(),
      DesktopProviderConfig {
        command: vec!["python3".into(), "-u".into(), "-c".into(), script],
        env: BTreeMap::new(),
      },
    );
    let p = &external::build_providers(&providers)[0];
    let err = p
      .send_input("s1", &ScreenInput::Text { text: "abc".into() })
      .await
      .unwrap_err();
    assert!(!err.is_empty());
    let logged = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
      logged.lines().count(),
      1,
      "failed input must never be replayed"
    );
  }

  /// Regression test: stall a fake input backend AFTER it accepts a command,
  /// cancel the agent call, start a handoff, and verify that BOTH
  /// `active_handoffs()` and `serve_session()` refuse to list or attach to it
  /// while the cancelled backend work is still in flight.
  #[tokio::test]
  async fn handoff_stays_unlisted_and_unattachable_until_cancelled_agent_backend_op_finishes() {
    let in_started = Arc::new(Notify::new());
    let in_release = Arc::new(Notify::new());
    let backend = FakeBackend::gated_input(in_started.clone(), in_release.clone());
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend);

    let e1 = engine.clone();
    let act_task = tokio::spawn(async move {
      e1.act_for_agent(
        Some("display:0"),
        &ScreenInput::Text {
          text: "still-typing".into(),
        },
      )
      .await
    });
    in_started.notified().await;

    // Cancel the caller's future while the backend task is still stalled.
    act_task.abort();
    let _ = act_task.await;

    // Begin handoff: it must reserve `dh-1` in `Draining` and wait for the
    // backend task to finish.
    let e2 = engine.clone();
    let handoff_task =
      tokio::spawn(async move { e2.start_handoff("t1", Some("window:0x1"), "log in").await });
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(
      !handoff_task.is_finished(),
      "start_handoff must still be draining after caller cancellation"
    );
    assert!(
      engine.active_handoffs().is_empty(),
      "draining handoff must NOT be listed by active_handoffs()"
    );

    // Attempting to attach a viewer to `dh-1` while Draining must fail.
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
    let (frame_tx, _frame_rx) = watch::channel(None);
    let (_in_tx, in_rx) = mpsc::channel(8);
    engine
      .clone()
      .serve_session(
        "desktop".into(),
        AttachParams {
          handoff: Some("dh-1".into()),
          target: None,
          fps: 5,
          max_width: 1280,
          quality: 70,
        },
        ScreenSink {
          control: ctrl_tx,
          frame: frame_tx,
        },
        in_rx,
      )
      .await;
    assert!(
      matches!(
        ctrl_rx.recv().await,
        Some(ScreenServerMsg::Error { fatal: true, .. })
      ),
      "draining handoff must reject viewer attachment"
    );

    // Now release the stalled backend op: handoff transitions to Active.
    in_release.notify_waiters();
    let mut started = tokio::time::timeout(Duration::from_secs(2), handoff_task)
      .await
      .expect("handoff should complete once backend drains")
      .unwrap()
      .unwrap();
    assert_eq!(engine.active_handoffs().len(), 1);
    assert_eq!(engine.active_handoffs()[0].id, started.id);

    // Now a viewer can attach cleanly.
    let (ctrl_tx2, mut ctrl_rx2) = mpsc::channel(8);
    let (frame_tx2, _frame_rx2) = watch::channel(None);
    let (in_tx2, in_rx2) = mpsc::channel(8);
    let e3 = engine.clone();
    let hid = started.id.clone();
    let viewer = tokio::spawn(async move {
      e3.serve_session(
        "desktop".into(),
        AttachParams {
          handoff: Some(hid),
          target: None,
          fps: 5,
          max_width: 1280,
          quality: 70,
        },
        ScreenSink {
          control: ctrl_tx2,
          frame: frame_tx2,
        },
        in_rx2,
      )
      .await;
    });
    assert!(matches!(
      ctrl_rx2.recv().await,
      Some(ScreenServerMsg::Welcome { .. })
    ));
    drop(in_tx2);
    let _ = viewer.await;
    started.finish(true, None, "done".into());
  }

  /// Regression test: closing the outbound control sink (socket disconnect
  /// while `in_tx` is still alive) must exit `serve_session` gracefully and
  /// release held pointer buttons and keys without aborting cleanup.
  #[tokio::test]
  async fn dropping_outbound_sink_runs_release_held_gracefully() {
    let backend = FakeBackend::new();
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(16);
    let (frame_tx, frame_rx) = watch::channel(None);
    let (in_tx, in_rx) = mpsc::channel(16);

    let e = engine.clone();
    let srv = tokio::spawn(async move {
      e.serve_session(
        "desktop".into(),
        AttachParams {
          handoff: None,
          target: Some("display:0".into()),
          fps: 10,
          max_width: 1280,
          quality: 70,
        },
        ScreenSink {
          control: ctrl_tx,
          frame: frame_tx,
        },
        in_rx,
      )
      .await;
    });

    assert!(matches!(
      ctrl_rx.recv().await,
      Some(ScreenServerMsg::Welcome { .. })
    ));

    in_tx
      .send(ScreenClientMsg::Input(ScreenInput::Button {
        x: 12.0,
        y: 34.0,
        button: ScreenButton::Right,
        down: true,
      }))
      .await
      .unwrap();
    in_tx
      .send(ScreenClientMsg::Input(ScreenInput::Key {
        key: "ctrl".into(),
        action: ScreenKeyAction::Down,
        modifiers: vec![],
      }))
      .await
      .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Simulate client socket dying: drop outbound receivers while keeping `in_tx` alive.
    drop(ctrl_rx);
    drop(frame_rx);

    tokio::time::timeout(Duration::from_secs(2), srv)
      .await
      .expect("serve_session must exit promptly when outbound sink closes")
      .unwrap();
    drop(in_tx);

    let inputs = backend.inputs.lock().unwrap();
    assert!(inputs.iter().any(|(_, ev)| matches!(
      ev,
      ScreenInput::Button {
        button: ScreenButton::Right,
        down: false,
        ..
      }
    )));
    assert!(inputs.iter().any(|(_, ev)| matches!(
      ev,
      ScreenInput::Key {
        key,
        action: ScreenKeyAction::Up,
        ..
      } if key == "ctrl"
    )));
  }

  /// Regression test for timed-out desktop subprocesses (macOS `osascript`,
  /// `screencapture`, Linux helpers): on timeout, `run_command_output` must
  /// kill and reap the child process BEFORE returning (and therefore before
  /// `act_for_agent` releases `AgentOpGuard` to a waiting `start_handoff`).
  #[cfg(any(target_os = "linux", target_os = "macos"))]
  #[tokio::test]
  async fn timed_out_subprocess_is_killed_and_reaped_before_handoff_guard_releases() {
    struct SlowSubprocessBackend {
      pid_file: std::path::PathBuf,
      late_file: std::path::PathBuf,
      started: Arc<Notify>,
    }

    impl SurfaceBackend for SlowSubprocessBackend {
      fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
        Box::pin(async {
          Ok(vec![ScreenTarget {
            id: "display:0".into(),
            title: "Main".into(),
            kind: "display".into(),
            width: 1280,
            height: 720,
            interactive: true,
          }])
        })
      }

      fn capture(
        &self,
        _target_id: &str,
        _max_width: u32,
        _quality: u8,
      ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
        Box::pin(async {
          Ok(CapturedFrame {
            width: 1280,
            height: 720,
            encoded_width: 1280,
            encoded_height: 720,
            codec: ScreenCodec::Jpeg,
            data: vec![0xff, 0xd8, 0xff, 0xd9],
          })
        })
      }

      fn send_input(
        &self,
        _target_id: &str,
        _input: &ScreenInput,
      ) -> BackendFuture<'_, Result<(), String>> {
        let pid_file = self.pid_file.clone();
        let late_file = self.late_file.clone();
        let started = self.started.clone();
        Box::pin(async move {
          let script = r#"echo $$ > "$1"; sleep 0.5; echo late > "$2""#;
          let mut cmd = tokio::process::Command::new("/bin/sh");
          cmd
            .args(["-c", script, "sh"])
            .arg(&pid_file)
            .arg(&late_file);
          started.notify_waiters();
          run_command_output(&mut cmd, Duration::from_millis(120), "test input")
            .await
            .map(|_| ())
        })
      }
    }

    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("child.pid");
    let late_file = dir.path().join("late.txt");
    let started = Arc::new(Notify::new());
    let backend = Arc::new(SlowSubprocessBackend {
      pid_file: pid_file.clone(),
      late_file: late_file.clone(),
      started: started.clone(),
    });
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend);

    let e_act = engine.clone();
    let act_task = tokio::spawn(async move {
      e_act
        .act_for_agent(
          Some("display:0"),
          &ScreenInput::Text {
            text: "slow".into(),
          },
        )
        .await
    });

    started.notified().await;
    // Wait until the shell has written its PID before starting the handoff drain.
    let mut pid: Option<i32> = None;
    for _ in 0..40 {
      if let Ok(s) = std::fs::read_to_string(&pid_file)
        && let Ok(p) = s.trim().parse::<i32>()
      {
        pid = Some(p);
        break;
      }
      tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let pid = pid.expect("subprocess should record its PID before timeout");

    // Start handoff while the subprocess is running: it must stay Draining until
    // the subprocess times out, is killed, AND is reaped.
    let mut handoff = engine
      .start_handoff("t1", Some("display:0"), "log in")
      .await
      .expect("handoff should succeed once timed-out subprocess finishes");

    // Immediately upon handoff activation, the child PID must already be gone
    // (killed AND reaped; an unreaped zombie still responds 0 to `kill -0`).
    let alive = std::process::Command::new("kill")
      .args(["-0", &pid.to_string()])
      .stdout(std::process::Stdio::null())
      .stderr(std::process::Stdio::null())
      .status()
      .expect("run kill -0")
      .success();
    assert!(
      !alive,
      "timed-out subprocess (pid {pid}) must be killed and reaped before handoff releases guard"
    );

    let act_err = act_task.await.unwrap().unwrap_err();
    assert!(
      act_err.contains("timed out"),
      "expected timeout error, got {act_err}"
    );

    // Wait past the subprocess's 500ms sleep to verify it never wrote the late file.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
      !late_file.exists(),
      "killed subprocess must not perform work after timeout"
    );
    handoff.finish(true, None, "done".into());
  }
}
