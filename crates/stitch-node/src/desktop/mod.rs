//! Desktop surface capture, remote streaming and human handoff (`stitch/screen/1`).
//!
//! One thin `SurfaceBackend` abstraction powers both:
//! - Agent desktop tools (`desktop_list`, `desktop_capture`, `desktop_act`, `desktop_handoff`)
//! - Live interactive remote viewing & takeover over `stitch/screen/1` (iroh) and
//!   the local client API (`Request::ScreenAttach`).
//!
//! Privacy invariant: while a target is held by an active `desktop_handoff` or a
//! live user takeover, agent capture and input on that target are refused so
//! passwords, 2FA codes and CAPTCHAs never reach the model or transcript.

#[cfg(not(mobile))]
pub mod external;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod tools;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use stitch_net::{
  SCREEN_VERSION, ScreenClientMsg, ScreenCodec, ScreenInput, ScreenServerMsg, ScreenStream,
  ScreenTarget,
};
use tokio::sync::{Notify, mpsc};

/// Decodes standard base64 frame bytes (used by FFI clients without adding a direct base64 dep).
pub fn decode_b64(s: &str) -> Option<Vec<u8>> {
  use base64::Engine as _;
  base64::engine::general_purpose::STANDARD.decode(s).ok()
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

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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

#[derive(Clone, Debug)]
pub struct HandoffResult {
  pub done: bool,
  pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffSummary {
  pub id: String,
  pub thread: String,
  pub target_id: String,
  pub target_title: String,
  pub reason: String,
}

pub struct StartedHandoff {
  pub id: String,
  pub target: ScreenTarget,
  pub notify: Arc<Notify>,
}

struct ActiveHandoff {
  id: String,
  thread: String,
  target_id: String,
  target_title: String,
  reason: String,
  notify: Arc<Notify>,
  result: Option<HandoffResult>,
}

#[derive(Default)]
struct TargetHold {
  handoff_id: Option<String>,
  viewers: usize,
  last_user_input: Option<Instant>,
}

#[derive(Default)]
struct State {
  handoffs: HashMap<String, ActiveHandoff>,
  holds: HashMap<String, TargetHold>,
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
}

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

  /// Enforces the handoff/takeover privacy boundary: while the user holds a
  /// target in a handoff or just interacted with it over the live stream, the
  /// agent cannot capture or send input to it.
  fn check_agent_access(&self, target_id: &str) -> Result<(), String> {
    let st = self.state.lock().expect("desktop state lock");
    if let Some(hold) = st.holds.get(target_id) {
      if hold.handoff_id.is_some() {
        return Err(format!(
          "the user holds `{target_id}` in an active desktop handoff: no screenshots or actions until they hand back"
        ));
      }
      if let Some(at) = hold.last_user_input
        && at.elapsed() < self.resume_after()
      {
        return Err(format!(
          "the user is actively interacting with `{target_id}` (input within the last {}s): wait briefly before acting",
          self.resume_after().as_secs()
        ));
      }
    }
    Ok(())
  }

  pub async fn capture_for_agent(
    &self,
    target_id: Option<&str>,
    max_width: Option<u32>,
  ) -> Result<(ScreenTarget, CapturedFrame), String> {
    let target = self.resolve_target(target_id).await?;
    self.check_agent_access(&target.id)?;
    let mw = max_width.unwrap_or_else(|| self.default_max_width());
    let q = self.default_quality();
    let frame = self.backend.capture(&target.id, mw, q).await?;
    Ok((target, frame))
  }

  pub async fn act_for_agent(
    &self,
    target_id: Option<&str>,
    input: &ScreenInput,
  ) -> Result<ScreenTarget, String> {
    let target = self.resolve_target(target_id).await?;
    self.check_agent_access(&target.id)?;
    if !target.interactive {
      return Err(format!("target `{}` is view-only", target.id));
    }
    self.backend.send_input(&target.id, input).await?;
    Ok(target)
  }

  pub async fn start_handoff(
    &self,
    thread: &str,
    target_id: Option<&str>,
    reason: &str,
  ) -> Result<StartedHandoff, String> {
    let target = self.resolve_target(target_id).await?;
    let n = self.next_id.fetch_add(1, Ordering::Relaxed);
    let id = format!("dh-{n}");
    let notify = Arc::new(Notify::new());
    let mut st = self.state.lock().expect("desktop state lock");
    st.handoffs.insert(
      id.clone(),
      ActiveHandoff {
        id: id.clone(),
        thread: thread.to_owned(),
        target_id: target.id.clone(),
        target_title: target.title.clone(),
        reason: reason.to_owned(),
        notify: notify.clone(),
        result: None,
      },
    );
    st.holds.entry(target.id.clone()).or_default().handoff_id = Some(id.clone());
    Ok(StartedHandoff { id, target, notify })
  }

  pub fn complete_handoff(&self, handoff_id: &str, done: bool, note: Option<String>) -> bool {
    let mut st = self.state.lock().expect("desktop state lock");
    let Some(h) = st.handoffs.get_mut(handoff_id) else {
      return false;
    };
    let target_id = h.target_id.clone();
    let notify = h.notify.clone();
    h.result = Some(HandoffResult { done, note });
    if let Some(hold) = st.holds.get_mut(&target_id)
      && hold.handoff_id.as_deref() == Some(handoff_id)
    {
      hold.handoff_id = None;
    }
    notify.notify_waiters();
    true
  }

  pub fn handoff_result(&self, handoff_id: &str) -> Option<HandoffResult> {
    let st = self.state.lock().expect("desktop state lock");
    st.handoffs.get(handoff_id).and_then(|h| h.result.clone())
  }

  pub fn release_handoff(&self, handoff_id: &str) {
    let mut st = self.state.lock().expect("desktop state lock");
    if let Some(h) = st.handoffs.remove(handoff_id)
      && let Some(hold) = st.holds.get_mut(&h.target_id)
      && hold.handoff_id.as_deref() == Some(handoff_id)
    {
      hold.handoff_id = None;
    }
  }

  pub fn active_handoffs(&self) -> Vec<HandoffSummary> {
    let st = self.state.lock().expect("desktop state lock");
    st.handoffs
      .values()
      .filter(|h| h.result.is_none())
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
    let mut st = self.state.lock().expect("desktop state lock");
    let hold = st.holds.entry(target_id.to_owned()).or_default();
    if delta > 0 {
      hold.viewers = hold.viewers.saturating_add(delta as usize);
    } else {
      hold.viewers = hold.viewers.saturating_sub((-delta) as usize);
    }
  }

  fn note_user_input(&self, target_id: &str) {
    let mut st = self.state.lock().expect("desktop state lock");
    st.holds
      .entry(target_id.to_owned())
      .or_default()
      .last_user_input = Some(Instant::now());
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
        if version != SCREEN_VERSION {
          let _ = stream
            .send_server(&ScreenServerMsg::Error {
              message: format!(
                "screen protocol version {version}, this node speaks {SCREEN_VERSION}"
              ),
              fatal: true,
            })
            .await;
          stream.finish().await;
          return;
        }
        let (mut sender, mut receiver) = stream.split();
        let (out_tx, mut out_rx) = mpsc::channel::<ScreenServerMsg>(8);
        let (in_tx, in_rx) = mpsc::channel::<ScreenClientMsg>(32);

        let reader = tokio::spawn(async move {
          while let Ok(msg) = receiver.recv_client().await {
            let bye = matches!(msg, ScreenClientMsg::Bye);
            if in_tx.send(msg).await.is_err() || bye {
              break;
            }
          }
        });

        let writer = tokio::spawn(async move {
          while let Some(msg) = out_rx.recv().await {
            let ended = matches!(
              msg,
              ScreenServerMsg::Ended { .. } | ScreenServerMsg::Error { fatal: true, .. }
            );
            if sender.send_server(&msg).await.is_err() || ended {
              break;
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
            out_tx,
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
    out_tx: mpsc::Sender<ScreenServerMsg>,
    mut in_rx: mpsc::Receiver<ScreenClientMsg>,
  ) {
    if !self.enabled {
      let _ = out_tx
        .send(ScreenServerMsg::Error {
          message: "desktop screen streaming is disabled on this node".into(),
          fatal: true,
        })
        .await;
      return;
    }

    let (handoff_id, handoff_target, handoff_reason) = if let Some(hid) = params.handoff.as_deref()
    {
      let found = {
        let st = self.state.lock().expect("desktop state lock");
        st.handoffs
          .get(hid)
          .filter(|h| h.result.is_none())
          .map(|h| (h.id.clone(), h.target_id.clone(), h.reason.clone()))
      };
      match found {
        Some((id, tid, reason)) => (Some(id), Some(tid), Some(reason)),
        None => {
          let _ = out_tx
            .send(ScreenServerMsg::Error {
              message: format!("handoff `{hid}` is no longer active"),
              fatal: true,
            })
            .await;
          return;
        }
      }
    } else {
      (None, None, None)
    };

    let wanted = handoff_target.as_deref().or(params.target.as_deref());
    let mut current_target = match self.resolve_target(wanted).await {
      Ok(t) => t,
      Err(message) => {
        let _ = out_tx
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

    if out_tx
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

    let mut seq: u64 = 0;
    let mut last_hash: Option<[u8; 32]> = None;
    let mut force_next = true;
    let mut tick = tokio::time::interval(Duration::from_millis((1000 / fps as u64).max(50)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let end_reason = loop {
      // If attached to a handoff that got resolved elsewhere (e.g. phone), end cleanly.
      if let Some(hid) = &handoff_id
        && self.handoff_result(hid).is_some()
      {
        break "handoff completed".to_string();
      }

      tokio::select! {
        biased;
        msg = in_rx.recv() => {
          let Some(msg) = msg else {
            break "client disconnected".to_string();
          };
          match msg {
            ScreenClientMsg::Bye => break "closed by client".to_string(),
            ScreenClientMsg::ListTargets => {
              if let Ok(list) = self.list_targets().await
                && out_tx.send(ScreenServerMsg::Targets(list)).await.is_err()
              {
                break "client disconnected".to_string();
              }
            }
            ScreenClientMsg::SelectTarget { target } => {
              match self.resolve_target(Some(&target)).await {
                Ok(next) => {
                  self.note_viewer(&current_target.id, -1);
                  current_target = next;
                  self.note_viewer(&current_target.id, 1);
                  last_hash = None;
                  force_next = true;
                  let _ = out_tx.send(ScreenServerMsg::Notice {
                    message: format!("switched to {} ({})", current_target.id, current_target.title),
                  }).await;
                }
                Err(message) => {
                  let _ = out_tx.send(ScreenServerMsg::Error { message, fatal: false }).await;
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
              if let Err(message) = self.backend.send_input(&current_target.id, &ev).await {
                let _ = out_tx.send(ScreenServerMsg::Error { message, fatal: false }).await;
              } else {
                force_next = true;
              }
            }
            ScreenClientMsg::HandBack { done, note } => {
              if let Some(hid) = &handoff_id {
                self.complete_handoff(hid, done, note);
              }
              break if done { "handed back".to_string() } else { "handoff cancelled".to_string() };
            }
            ScreenClientMsg::Hello { .. } => {}
          }
        }
        _ = tick.tick() => {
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
                if out_tx.send(msg).await.is_err() {
                  break "client disconnected".to_string();
                }
              }
            }
            Err(message) => {
              if out_tx.send(ScreenServerMsg::Error { message, fatal: false }).await.is_err() {
                break "client disconnected".to_string();
              }
            }
          }
        }
      }
    };

    self.note_viewer(&current_target.id, -1);
    let _ = out_tx
      .send(ScreenServerMsg::Ended { reason: end_reason })
      .await;
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use stitch_net::ScreenButton;

  struct FakeBackend {
    frames: Mutex<Vec<Vec<u8>>>,
    inputs: Mutex<Vec<(String, ScreenInput)>>,
  }

  impl FakeBackend {
    fn new(frame: Vec<u8>) -> Arc<Self> {
      Arc::new(Self {
        frames: Mutex::new(vec![frame]),
        inputs: Mutex::new(Vec::new()),
      })
    }
  }

  impl SurfaceBackend for FakeBackend {
    fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
      Box::pin(async {
        Ok(vec![ScreenTarget {
          id: "display:0".into(),
          title: "Fake Display".into(),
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
      let data = self.frames.lock().unwrap()[0].clone();
      Box::pin(async move {
        Ok(CapturedFrame {
          width: 1280,
          height: 720,
          encoded_width: 1280,
          encoded_height: 720,
          codec: ScreenCodec::Jpeg,
          data,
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
      Box::pin(async { Ok(()) })
    }
  }

  #[tokio::test]
  async fn handoff_blocks_agent_capture_and_input_until_hand_back() {
    let backend = FakeBackend::new(vec![0xff, 0xd8, 0x01, 0xff, 0xd9]);
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());

    // Before handoff, agent can capture and act.
    assert!(engine.capture_for_agent(None, None).await.is_ok());
    assert!(
      engine
        .act_for_agent(
          None,
          &ScreenInput::Click {
            x: 10.0,
            y: 20.0,
            button: ScreenButton::Left,
            count: 1,
          }
        )
        .await
        .is_ok()
    );

    // During handoff, agent capture and input are strictly refused.
    let started = engine.start_handoff("t1", None, "log in").await.unwrap();
    let cap_err = engine.capture_for_agent(None, None).await.unwrap_err();
    assert!(cap_err.contains("handoff"), "unexpected err: {cap_err}");
    let act_err = engine
      .act_for_agent(None, &ScreenInput::Text { text: "hi".into() })
      .await
      .unwrap_err();
    assert!(act_err.contains("handoff"), "unexpected err: {act_err}");

    // Streaming session receives Welcome + Frame, accepts user input, and HandBack releases hold.
    let (out_tx, mut out_rx) = mpsc::channel(16);
    let (in_tx, in_rx) = mpsc::channel(16);
    let e = engine.clone();
    let hid = started.id.clone();
    let srv = tokio::spawn(async move {
      e.serve_session(
        "desktop".into(),
        AttachParams {
          handoff: Some(hid),
          target: None,
          fps: 20,
          max_width: 1280,
          quality: 70,
        },
        out_tx,
        in_rx,
      )
      .await;
    });

    assert!(matches!(
      out_rx.recv().await,
      Some(ScreenServerMsg::Welcome { .. })
    ));
    assert!(matches!(
      out_rx.recv().await,
      Some(ScreenServerMsg::Frame { seq: 1, .. })
    ));

    in_tx
      .send(ScreenClientMsg::Input(ScreenInput::Text {
        text: "secret".into(),
      }))
      .await
      .unwrap();
    in_tx
      .send(ScreenClientMsg::HandBack {
        done: true,
        note: Some("logged in".into()),
      })
      .await
      .unwrap();

    loop {
      match out_rx.recv().await {
        Some(ScreenServerMsg::Ended { reason }) => {
          assert_eq!(reason, "handed back");
          break;
        }
        Some(_) => continue,
        None => panic!("stream ended without Ended"),
      }
    }
    srv.await.unwrap();

    let res = engine.handoff_result(&started.id).unwrap();
    assert!(res.done);
    assert_eq!(res.note.as_deref(), Some("logged in"));
    engine.release_handoff(&started.id);
    assert_eq!(backend.inputs.lock().unwrap().len(), 2);
  }

  #[tokio::test]
  async fn desktop_tools_enforce_read_only_and_capture_to_scratch() {
    use crate::tools::Asker;

    let backend = FakeBackend::new(vec![0xff, 0xd8, 0x01, 0xff, 0xd9]);
    let engine = DesktopEngine::with_backend(DesktopSettings::default(), backend.clone());
    let dir = tempfile::tempdir().unwrap();
    let thread: stitch_records::RecordId = "2026-12-02T140000Z-desktop-test".parse().unwrap();
    let asker = Asker {
      approver: None,
      read_only: false,
      yolo: true,
    };

    // desktop_list
    let ctx = tools::CallCtx {
      node: "desktop",
      thread: &thread,
      asker: &asker,
      read_only: false,
      scratch: dir.path(),
    };
    let listed = tools::call(&engine, &ctx, "desktop_list", &serde_json::json!({})).await;
    assert!(listed.ok);
    assert!(listed.output.contains("display:0"));

    // desktop_capture writes image file into scratch
    let cap = tools::call(&engine, &ctx, "desktop_capture", &serde_json::json!({})).await;
    assert!(cap.ok);
    assert_eq!(cap.images.len(), 1);
    assert!(cap.images[0].path.exists());

    // desktop_act refused in read-only thread
    let ro_ctx = tools::CallCtx {
      node: "desktop",
      thread: &thread,
      asker: &asker,
      read_only: true,
      scratch: dir.path(),
    };
    let denied = tools::call(
      &engine,
      &ro_ctx,
      "desktop_act",
      &serde_json::json!({"action": "click", "x": 10, "y": 20}),
    )
    .await;
    assert!(!denied.ok);
    assert!(denied.output.contains("read-only"));

    // desktop_act succeeds when writable
    let acted = tools::call(
      &engine,
      &ctx,
      "desktop_act",
      &serde_json::json!({"action": "click", "x": 10, "y": 20}),
    )
    .await;
    assert!(acted.ok);
    assert_eq!(backend.inputs.lock().unwrap().len(), 1);
  }

  #[cfg(all(unix, not(mobile)))]
  #[tokio::test]
  async fn external_provider_lists_captures_and_takes_input() {
    let script = r#"
import base64, json, sys
for line in sys.stdin:
  req = json.loads(line)
  op = req["op"]
  if op == "list":
    print(json.dumps({"targets":[{"id":"s1","title":"Iso Surface","kind":"surface","width":800,"height":600,"interactive":True}]}), flush=True)
  elif op == "capture":
    print(json.dumps({"width":800,"height":600,"encoded_width":800,"encoded_height":600,"codec":"jpeg","data_b64":base64.b64encode(b"\xff\xd8\xff\xd9").decode()}), flush=True)
  elif op == "input":
    print(json.dumps({"ok": True}), flush=True)
"#;
    let mut providers = BTreeMap::new();
    providers.insert(
      "demo".into(),
      DesktopProviderConfig {
        command: vec!["python3".into(), "-u".into(), "-c".into(), script.into()],
        env: BTreeMap::new(),
      },
    );
    let list = external::build_providers(&providers);
    let p = &list[0];
    let targets = p.list_targets().await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].id, "ext:demo:s1");
    let frame = p.capture("s1", 800, 70).await.unwrap();
    assert_eq!(frame.width, 800);
    assert_eq!(frame.data, vec![0xff, 0xd8, 0xff, 0xd9]);
    p.send_input("s1", &ScreenInput::Text { text: "ok".into() })
      .await
      .unwrap();
  }
}
