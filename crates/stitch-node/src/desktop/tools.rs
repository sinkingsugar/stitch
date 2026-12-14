//! Agent tools for desktop viewing, action and human handoff (`desktop` group).

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use stitch_net::{ScreenButton, ScreenInput, ScreenKeyAction};
use stitch_providers::ToolDef;
use stitch_records::RecordId;

use super::{DesktopEngine, HandoffPhase};
use crate::tools::{ApprovalRequest, Asker, DesktopHandoffAsk, ToolImage, ToolOutcome};

/// The tools of the `desktop` group.
pub const TOOLS: &[&str] = &[
  "desktop_list",
  "desktop_capture",
  "desktop_act",
  "desktop_handoff",
];

/// The shortest and longest exposure (`expose_ms`).
pub const MIN_EXPOSE_MS: u64 = 250;
pub const MAX_EXPOSE_MS: u64 = 10_000;

const EXPOSE_DESC: &str = "Keep the shutter open this long (250..=10000 ms): capture the target as fast as it can for that time and return one image, the screen at the end with numbered boxes where something showed for a while and went (a toast, a tooltip, an error line, a combat number), and below it a strip of crops of each, labelled with when it appeared ([1] +0.4s). For what flashes by between two captures. Coordinates are the screen's at the top of the image, never the strip. With wait_change_ms, the shutter opens once the pixels changed. Not with settle_ms.";
const ACT_EXPOSE_DESC: &str = "After the action, keep the shutter open this long (250..=10000 ms) with no gap, and return the exposure as desktop_capture's expose_ms does: for what the action makes flash by (an error toast, a damage number). With wait_change_ms, the shutter opens once the pixels changed. Not with settle_ms.";

pub fn definitions() -> Vec<ToolDef> {
  vec![
    ToolDef {
      name: "desktop_list".into(),
      description: "List capturable displays, windows and configured external surfaces on this machine, with their IDs and pixel dimensions.".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {}
      }),
    },
    ToolDef {
      name: "desktop_capture".into(),
      description: "Capture a screenshot of a desktop target (display, window or surface ID from desktop_list; omit target for the default display). Returns the image and its logical pixel dimensions for desktop_act. Refused while the user holds the desktop/surface in a handoff or takeover.".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "target": { "type": "string", "description": "Target ID from desktop_list; defaults to the first target." },
          "max_width": { "type": "integer", "description": "Optional max image width in pixels (default 1440)." },
          "wait_change_ms": { "type": "integer", "description": "Wait up to this long (at most 60000 ms) for the target's pixels to change from this thread's previous capture of it (else from the screen when the call starts), then capture: instead of sleeping a guessed time on a slow UI. Says whether it changed." },
          "settle_ms": { "type": "integer", "description": "With wait_change_ms: once changed, also wait until the pixels held still this long (at most 10000 ms), within the same timeout. Not with expose_ms." },
          "expose_ms": { "type": "integer", "description": EXPOSE_DESC }
        }
      }),
    },
    ToolDef {
      name: "desktop_act".into(),
      description: "Send pointer or keyboard input to a desktop target in its logical pixel coordinates (from desktop_capture). Never type passwords, 2FA codes or payment details: use desktop_handoff so the user takes over directly.".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "target": { "type": "string", "description": "Target ID from desktop_list." },
          "action": {
            "type": "string",
            "enum": ["move", "click", "double_click", "right_click", "down", "up", "scroll", "key", "text"]
          },
          "x": { "type": "number", "description": "X coordinate in target logical pixels (for pointer actions)." },
          "y": { "type": "number", "description": "Y coordinate in target logical pixels (for pointer actions)." },
          "dx": { "type": "number", "description": "Horizontal scroll delta (for scroll)." },
          "dy": { "type": "number", "description": "Vertical scroll delta (for scroll; positive scrolls down)." },
          "key": { "type": "string", "description": "Key name (for key, e.g. enter, tab, escape, a, f5)." },
          "modifiers": { "type": "array", "items": { "type": "string" }, "description": "Optional modifiers (ctrl, alt, shift, meta/cmd)." },
          "text": { "type": "string", "description": "UTF-8 text to type (for text)." },
          "wait_change_ms": { "type": "integer", "description": "Capture the target before the action, then wait up to this long (at most 60000 ms) for its pixels to change, and return that capture (as desktop_capture does): one call for an action and the screen it leads to." },
          "settle_ms": { "type": "integer", "description": "With wait_change_ms: once changed, also wait until the pixels held still this long (at most 10000 ms), within the same timeout. Not with expose_ms." },
          "expose_ms": { "type": "integer", "description": ACT_EXPOSE_DESC },
          "max_width": { "type": "integer", "description": "With wait_change_ms or expose_ms: the capture's max image width (default 1440)." }
        },
        "required": ["action"]
      }),
    },
    ToolDef {
      name: "desktop_handoff".into(),
      description: "Hand a desktop display, window or surface to the user so they can perform a step only they can do (login, 2FA, CAPTCHA, or stubborn UI) via Stitch's live remote screen viewer. No screenshots or actions are allowed on that desktop/surface until the user hands back. Waits until the user finishes or timeout_minutes passes (default 30).".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "target": { "type": "string", "description": "Target ID from desktop_list; omit for the default target." },
          "reason": { "type": "string", "description": "Short explanation of what the user needs to do." },
          "timeout_minutes": { "type": "integer", "description": "Minutes to wait before timing out (1..=30, default 30)." }
        },
        "required": ["reason"]
      }),
    },
  ]
}

pub(crate) struct CallCtx<'a> {
  pub node: &'a str,
  pub thread: &'a RecordId,
  pub asker: &'a Asker,
  pub read_only: bool,
  pub scratch: &'a Path,
}

pub(crate) async fn call(
  engine: &std::sync::Arc<DesktopEngine>,
  ctx: &CallCtx<'_>,
  name: &str,
  input: &Value,
) -> ToolOutcome {
  match name {
    "desktop_list" => match engine.list_targets().await {
      Ok(targets) => {
        if targets.is_empty() {
          return ToolOutcome::ok("No desktop targets available on this node.");
        }
        let mut lines = Vec::with_capacity(targets.len() + 1);
        lines.push(format!("Desktop targets on {}:", ctx.node));
        for t in &targets {
          lines.push(format!(
            "- `{}` ({}, {}x{}, {}): {}",
            t.id,
            t.kind,
            t.width,
            t.height,
            if t.interactive {
              "interactive"
            } else {
              "view-only"
            },
            t.title
          ));
        }
        ToolOutcome::ok(lines.join("\n"))
      }
      Err(e) => ToolOutcome::err(e),
    },
    "desktop_capture" => {
      let max_width = max_width_of(input);
      let expose = match expose_of(input) {
        Ok(e) => e,
        Err(e) => return ToolOutcome::err(e),
      };
      // The target, pinned for the whole call (the default one included).
      let pinned = match engine
        .resolve_target(input.get("target").and_then(Value::as_str))
        .await
      {
        Ok(t) => t.id,
        Err(e) => return ToolOutcome::err(e),
      };
      let target = Some(pinned.as_str());
      let key = seen_key(ctx, target);
      let Some(wait) = wait_of(input) else {
        if let Some(duration) = expose {
          return exposed(
            engine,
            ctx,
            &key,
            target,
            max_width,
            duration,
            super::Lead::default(),
            "",
          )
          .await;
        }
        return match engine.capture_keyed(&key, target, max_width).await {
          Ok((t, frame, _)) => frame_outcome(ctx, &t, frame, String::new()).await,
          Err(e) => ToolOutcome::err(e),
        };
      };
      // Against this thread's latest capture of the target, else the screen
      // as it is when the call starts.
      let (baseline, before) = match engine.last_seen(&key) {
        Some(fp) => (fp, None),
        None => match engine.capture_keyed(&key, target, max_width).await {
          Ok((_, frame, fp)) => (fp, Some(frame)),
          Err(e) => return ToolOutcome::err(e),
        },
      };
      waited(
        engine,
        ctx,
        &key,
        target,
        max_width,
        (&baseline, before),
        wait,
        expose,
        "your previous capture",
      )
      .await
    }
    "desktop_act" => {
      if ctx.read_only {
        return ToolOutcome::err(
          "desktop_act is refused in a read-only thread; use desktop_handoff or ask the user to switch the thread to writable.",
        );
      }
      let event = match parse_action(input) {
        Ok(e) => e,
        Err(e) => return ToolOutcome::err(e),
      };
      let expose = match expose_of(input) {
        Ok(e) => e,
        Err(e) => return ToolOutcome::err(e),
      };
      // The target, pinned for the whole call (the default one included):
      // the baseline, the input, the wait and the exposure are all its.
      let pinned = match engine
        .resolve_target(input.get("target").and_then(Value::as_str))
        .await
      {
        Ok(t) => t.id,
        Err(e) => return ToolOutcome::err(e),
      };
      let target = Some(pinned.as_str());
      // Fail closed: when approval is required (`!yolo`), never fall through
      // to backend input if no approver is available.
      if !ctx.asker.yolo {
        let Some(approver) = &ctx.asker.approver else {
          return ToolOutcome::err(
            "desktop_act requires user approval, but no approver is available in this context",
          );
        };
        let summary = format!(
          "Desktop action on {} ({}): {}",
          ctx.node,
          pinned,
          describe_input(&event)
        );
        let d = approver(ApprovalRequest::new(
          ctx.thread.clone(),
          "desktop".into(),
          summary,
        ))
        .await;
        if !d.allow {
          return ToolOutcome::err("the user declined the desktop action");
        }
      }
      let wait = wait_of(input);
      let max_width = max_width_of(input);
      let key = seen_key(ctx, target);
      // With wait_change_ms or expose_ms: the screen before the action,
      // the baseline (and the exposure's first frame: what the action
      // brings counts as appeared, however soon it shows).
      let baseline = if wait.is_some() || expose.is_some() {
        match engine.capture_keyed(&key, target, max_width).await {
          Ok((_, frame, fp)) => Some((fp, frame)),
          Err(e) => return ToolOutcome::err(e),
        }
      } else {
        None
      };
      let sent = match engine.act_for_agent(target, &event).await {
        Ok(t) => format!(
          "Sent {} to `{}` ({}).",
          describe_input(&event),
          t.id,
          t.title
        ),
        Err(e) => return ToolOutcome::err(e),
      };
      let mut out = match (wait, expose, baseline) {
        (Some(wait), _, Some((fp, frame))) => {
          waited(
            engine,
            ctx,
            &key,
            target,
            max_width,
            (&fp, Some(frame)),
            wait,
            expose,
            "the screen before the action",
          )
          .await
        }
        // Right after the action, the shutter opens.
        (None, Some(duration), Some((_, before))) => {
          let lead = super::Lead {
            frames: vec![before],
            trigger_baseline: None,
          };
          exposed(engine, ctx, &key, target, max_width, duration, lead, "").await
        }
        _ => return ToolOutcome::ok(sent),
      };
      out.output = format!("{sent}\n{}", out.output);
      out
    }
    "desktop_handoff" => handoff(engine, ctx, input).await,
    _ => ToolOutcome::err(format!("no desktop tool {name}")),
  }
}

/// `max_width`, clamped as the tools document it.
fn max_width_of(input: &Value) -> Option<u32> {
  input
    .get("max_width")
    .and_then(Value::as_u64)
    .map(|n| n.clamp(320, 3840) as u32)
}

/// `wait_change_ms` and `settle_ms`, when a wait is asked for.
fn wait_of(input: &Value) -> Option<(Duration, Duration)> {
  let ms = input.get("wait_change_ms").and_then(Value::as_u64)?;
  if ms == 0 {
    return None;
  }
  let settle = input.get("settle_ms").and_then(Value::as_u64).unwrap_or(0);
  Some((
    Duration::from_millis(ms).min(super::MAX_WAIT_CHANGE),
    Duration::from_millis(settle.min(10_000)),
  ))
}

/// `expose_ms`, when an exposure is asked for (0 or absent: none);
/// refused out of bounds or with `settle_ms`.
fn expose_of(input: &Value) -> Result<Option<Duration>, String> {
  let Some(v) = input.get("expose_ms").filter(|v| !v.is_null()) else {
    return Ok(None);
  };
  let ms = v
    .as_u64()
    .ok_or("expose_ms must be a whole number of milliseconds")?;
  if ms == 0 {
    return Ok(None);
  }
  if !(MIN_EXPOSE_MS..=MAX_EXPOSE_MS).contains(&ms) {
    return Err(format!(
      "expose_ms must be between {MIN_EXPOSE_MS} and {MAX_EXPOSE_MS} ms (got {ms})"
    ));
  }
  if input
    .get("settle_ms")
    .and_then(Value::as_u64)
    .is_some_and(|s| s > 0)
  {
    return Err(
      "settle_ms and expose_ms do not combine: settle_ms waits until the screen holds still, expose_ms records what moves. Use expose_ms alone (with wait_change_ms to open the shutter on a change).".into(),
    );
  }
  Ok(Some(Duration::from_millis(ms)))
}

/// Where this thread's latest capture of a target is kept.
fn seen_key(ctx: &CallCtx<'_>, target: Option<&str>) -> String {
  format!("{}|{}", ctx.thread, target.unwrap_or(""))
}

/// Waits for a change (see [`DesktopEngine::wait_for_change`]) from
/// `baseline` (its fingerprint, and its frame when this call captured it),
/// and returns the frame it ends on; with `expose`, once it changed, an
/// exposure from that frame instead (none when it did not change: that
/// frame, said so).
#[allow(clippy::too_many_arguments)]
async fn waited(
  engine: &std::sync::Arc<DesktopEngine>,
  ctx: &CallCtx<'_>,
  key: &str,
  target: Option<&str>,
  max_width: Option<u32>,
  (baseline, baseline_frame): (&super::change::Fingerprint, Option<super::CapturedFrame>),
  (timeout, settle): (Duration, Duration),
  expose: Option<Duration>,
  against: &str,
) -> ToolOutcome {
  let w = match engine
    .wait_for_change(key, target, max_width, baseline, timeout, settle)
    .await
  {
    Ok(w) => w,
    Err(e) => return ToolOutcome::err(e),
  };
  let secs = |d: Duration| format!("{:.1}", d.as_secs_f64());
  let said = match w.outcome {
    super::ChangeOutcome::Changed { after } if settle.is_zero() => {
      format!("The screen changed {} s after {against}. ", secs(after))
    }
    super::ChangeOutcome::Changed { after } => format!(
      "The screen changed {} s after {against}, then held still {} s. ",
      secs(after),
      secs(settle)
    ),
    super::ChangeOutcome::StillMoving { after } => format!(
      "The screen changed {} s after {against} and was still moving at the {} s timeout: this is its latest frame. ",
      secs(after),
      secs(timeout)
    ),
    super::ChangeOutcome::Unchanged => format!(
      "No change from {against} within {} s: this is the screen as it is now{}. ",
      secs(timeout),
      if expose.is_some() {
        " (the shutter did not open)"
      } else {
        ""
      }
    ),
  };
  match (expose, w.outcome) {
    (Some(duration), super::ChangeOutcome::Changed { .. }) => {
      // The shutter opens on the change, from the frame that showed it and
      // the screen before it: what the change brought counts as appeared.
      let lead = match w.unchanged.or(baseline_frame) {
        Some(before) => super::Lead {
          frames: vec![before, w.frame],
          trigger_baseline: None,
        },
        // Changed at the first look against a fingerprint: where it changed
        // is told by it.
        None => super::Lead {
          frames: vec![w.frame],
          trigger_baseline: Some(baseline.clone()),
        },
      };
      exposed(
        engine,
        ctx,
        key,
        Some(&w.target.id),
        max_width,
        duration,
        lead,
        &said,
      )
      .await
    }
    _ => frame_outcome(ctx, &w.target, w.frame, said).await,
  }
}

/// An exposure (see [`DesktopEngine::expose`]) as a tool's result.
#[allow(clippy::too_many_arguments)]
async fn exposed(
  engine: &std::sync::Arc<DesktopEngine>,
  ctx: &CallCtx<'_>,
  key: &str,
  target: Option<&str>,
  max_width: Option<u32>,
  duration: Duration,
  lead: super::Lead,
  before: &str,
) -> ToolOutcome {
  match engine.expose(key, target, max_width, duration, lead).await {
    Ok(x) => exposure_outcome(ctx, x, before).await,
    Err(e) => ToolOutcome::err(e),
  }
}

/// An exposure's result: the composite saved in the thread's scratch
/// directory; what showed, when and where, in logical pixels; where the
/// screen ends in the image and the strip starts.
async fn exposure_outcome(ctx: &CallCtx<'_>, x: super::Exposure, before: &str) -> ToolOutcome {
  let f = &x.frame;
  let (mw, mh) = x.main_size;
  // Image to logical pixels, each axis its own factor.
  let (kx, ky) = (
    f.width as f64 / mw.max(1) as f64,
    f.height as f64 / mh.max(1) as f64,
  );
  let lx = |v: u32| ((v as f64 * kx).round() as u32).min(f.width);
  let ly = |v: u32| ((v as f64 * ky).round() as u32).min(f.height);
  let a = &x.analysis;
  let interval = a.duration_ms as f64 / 1000.0 / a.frames.saturating_sub(1).max(1) as f64;
  let shown: Vec<String> = a
    .shown()
    .map(|e| {
      let [bx, by, bw, bh] = e.bbox;
      let (x0, y0) = (lx(bx), ly(by));
      format!(
        "[{}] +{:.1}s for {:.1} s at ({x0}, {y0}) {}x{}{}",
        e.id,
        e.start_ms as f64 / 1000.0,
        (e.end_ms - e.start_ms) as f64 / 1000.0 + interval,
        lx(bx + bw).saturating_sub(x0),
        ly(by + bh).saturating_sub(y0),
        if e.seen_at_start {
          ", also there at the start"
        } else {
          ""
        }
      )
    })
    .collect();
  let secs = x.span.as_secs_f64();
  let strip = f.encoded_height > mh;
  let what = if shown.is_empty() {
    "Nothing showed for a while and went: the image is the screen at the end.".to_owned()
  } else {
    format!(
      "{} thing(s) showed for a while and went, {} (logical coordinates): {}.{}",
      shown.len(),
      if strip {
        "boxed and numbered on the screen and cropped in the strip below it"
      } else {
        "listed here only (the target is too narrow for a strip)"
      },
      shown.join("; "),
      if a.strip_overflow > 0 {
        format!(" {} less salient one(s) are not shown.", a.strip_overflow)
      } else {
        String::new()
      }
    )
  };
  let factor = if (kx - ky).abs() < 0.001 {
    scale_note(f.width, mw)
  } else {
    format!(": an image pixel times {kx:.4} across and {ky:.4} down is a logical one")
  };
  let layout = if strip {
    format!(
      "The image is {}x{} px: its top {mw}x{mh} px are the screen at the end, logical {}x{}{factor}; below y = {mh} is the strip, not on the screen: never act there.",
      f.encoded_width, f.encoded_height, f.width, f.height,
    )
  } else {
    format!(
      "The image is the screen at the end, {mw}x{mh} px, logical {}x{}{factor}.",
      f.width, f.height,
    )
  };
  let mut caveats = String::new();
  if x.restarted {
    caveats
      .push_str(" The target changed size during the exposure: only the frames since are in it.");
  }
  if let Some((e, stale_ms)) = &x.failing {
    caveats.push_str(&format!(
      " The last captures failed ({e}): the screen shown is from {:.1} s before the end.",
      *stale_ms as f64 / 1000.0
    ));
  }
  let frames = if x.analyzed < x.captured {
    format!("{} frames ({} kept, evenly spaced)", x.captured, x.analyzed)
  } else {
    format!("{} frames", x.captured)
  };
  let note = format!(
    "{before}Exposed `{}` ({}) on {} for {secs:.1} s: {frames}, {:.1} fps.{caveats} {what} {layout} Use logical coordinates (0..{}, 0..{}) for desktop_act.",
    x.target.id,
    x.target.title,
    ctx.node,
    x.captured as f64 / secs.max(0.001),
    f.width,
    f.height,
  );
  save_image(ctx, x.frame, note).await
}

/// ": an image pixel times k is a logical one", when the image is scaled.
fn scale_note(logical_w: u32, image_w: u32) -> String {
  if image_w != logical_w && image_w > 0 {
    format!(
      ": an image pixel times {:.4} is a logical one",
      logical_w as f64 / image_w as f64
    )
  } else {
    String::new()
  }
}

/// A capture's result: the image saved in the thread's scratch directory,
/// the logical size to act in, `before` said first.
async fn frame_outcome(
  ctx: &CallCtx<'_>,
  t: &stitch_net::ScreenTarget,
  frame: super::CapturedFrame,
  before: String,
) -> ToolOutcome {
  let note = format!(
    "{before}Captured `{}` ({}) on {}: logical {}x{} px (image {}x{} px, {}). Use logical coordinates (0..{}, 0..{}) for desktop_act{}.",
    t.id,
    t.title,
    ctx.node,
    frame.width,
    frame.height,
    frame.encoded_width,
    frame.encoded_height,
    frame.codec.mime(),
    frame.width,
    frame.height,
    scale_note(frame.width, frame.encoded_width),
  );
  save_image(ctx, frame, note).await
}

/// `frame`'s image saved in the thread's scratch directory (hashed and
/// written off the async workers), with `note`.
async fn save_image(ctx: &CallCtx<'_>, frame: super::CapturedFrame, note: String) -> ToolOutcome {
  let ext = match frame.codec {
    stitch_net::ScreenCodec::Png => "png",
    stitch_net::ScreenCodec::Webp => "webp",
    _ => "jpg",
  };
  let media_type = frame.codec.mime().to_owned();
  let dir = ctx.scratch.to_path_buf();
  let saved = tokio::task::spawn_blocking(move || {
    let hash = blake3::hash(&frame.data).to_hex();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!("desktop-{}.{ext}", &hash[..12]));
    std::fs::write(&path, &frame.data).map(|_| path)
  })
  .await;
  let path = match saved {
    Ok(Ok(path)) => path,
    Ok(Err(e)) => return ToolOutcome::err(format!("failed to save desktop capture: {e}")),
    Err(e) => return ToolOutcome::err(format!("failed to save desktop capture: {e}")),
  };
  let mut out = ToolOutcome::ok(note);
  out.images.push(ToolImage {
    path,
    media_type,
    label: None,
  });
  out
}

async fn handoff(
  engine: &std::sync::Arc<DesktopEngine>,
  ctx: &CallCtx<'_>,
  input: &Value,
) -> ToolOutcome {
  let target = input.get("target").and_then(Value::as_str);
  let reason = input
    .get("reason")
    .and_then(Value::as_str)
    .unwrap_or("please take over this screen")
    .trim();
  let minutes = input
    .get("timeout_minutes")
    .and_then(Value::as_u64)
    .unwrap_or(30)
    .clamp(1, 30);

  // `started` owns an RAII `HandoffGuard`: if this future is cancelled before
  // completing, dropping `started` releases the domain hold and wakes every
  // attached viewer with `Ended("cancelled")`.
  let mut started = match engine
    .start_handoff(&ctx.thread.to_string(), target, reason)
    .await
  {
    Ok(s) => s,
    Err(e) => return ToolOutcome::err(e),
  };

  let question_text = format!(
    "Your turn on {} (`{}` — {}): {reason}. Open the remote screen to take control; press Hand back (or Done) when finished, or Decline to cancel.",
    ctx.node, started.target.id, started.target.title
  );

  let mut req = ApprovalRequest::new(ctx.thread.clone(), "desktop".into(), question_text);
  req.user_only = true;
  req.desktop_handoff = Some(DesktopHandoffAsk {
    node: ctx.node.to_owned(),
    handoff: started.id.clone(),
    target: started.target.id.clone(),
  });

  let ask = async {
    if let Some(approver) = &ctx.asker.approver {
      Some(approver(req).await)
    } else {
      std::future::pending::<Option<crate::tools::Decision>>().await
    }
  };

  let wait_viewer = async {
    loop {
      if let HandoffPhase::Ended(res) = started.phase.borrow().clone() {
        return res;
      }
      if started.phase.changed().await.is_err() {
        return super::HandoffResult {
          done: false,
          note: None,
          reason: "handoff ended".into(),
        };
      }
    }
  };

  let timeout = tokio::time::sleep(Duration::from_secs(minutes * 60));

  tokio::select! {
    res = wait_viewer => {
      if res.done {
        let note = res.note.as_deref().filter(|s| !s.is_empty()).map(|s| format!(" Note: {s}")).unwrap_or_default();
        ToolOutcome::ok(format!(
          "The user completed the handoff on `{}` ({}) and handed control back.{note} Capture a fresh screenshot with desktop_capture before acting.",
          started.target.id, started.target.title
        ))
      } else {
        ToolOutcome::err(format!(
          "The user cancelled the desktop handoff on `{}`.",
          started.target.id
        ))
      }
    }
    ans = ask => {
      if ans.as_ref().is_some_and(|d| d.allow) {
        started.finish(true, None, "handed back".into());
        ToolOutcome::ok(format!(
          "The user marked the desktop handoff on `{}` ({}) as done. Capture a fresh screenshot with desktop_capture before acting.",
          started.target.id, started.target.title
        ))
      } else {
        started.finish(false, None, "handoff declined".into());
        // The system declines too (a question that could not be recorded,
        // one withdrawn): its reason, not the user's name.
        let why = ans.and_then(|d| d.reason).filter(|r| !r.is_empty());
        ToolOutcome::err(match why {
          Some(r) if r.starts_with("the approval could not be recorded") || r.starts_with("withdrawn") => format!(
            "The desktop handoff on `{}` was not shown to the user: {r}.",
            started.target.id
          ),
          Some(r) => format!(
            "The user declined the desktop handoff on `{}`: {r}",
            started.target.id
          ),
          None => format!(
            "The user declined the desktop handoff on `{}`.",
            started.target.id
          ),
        })
      }
    }
    _ = timeout => {
      started.finish(false, None, format!("timed out after {minutes} minute(s)"));
      ToolOutcome::err(format!(
        "Desktop handoff on `{}` timed out after {minutes} minute(s); control is released back to Stitch.",
        started.target.id
      ))
    }
  }
}

fn parse_action(input: &Value) -> Result<ScreenInput, String> {
  let action = input
    .get("action")
    .and_then(Value::as_str)
    .ok_or("desktop_act requires `action`")?;
  let xy = || -> Result<(f64, f64), String> {
    let x = input
      .get("x")
      .and_then(Value::as_f64)
      .ok_or("pointer action requires numeric `x`")?;
    let y = input
      .get("y")
      .and_then(Value::as_f64)
      .ok_or("pointer action requires numeric `y`")?;
    Ok((x, y))
  };
  match action {
    "move" => {
      let (x, y) = xy()?;
      Ok(ScreenInput::Move { x, y })
    }
    "click" => {
      let (x, y) = xy()?;
      Ok(ScreenInput::Click {
        x,
        y,
        button: ScreenButton::Left,
        count: 1,
      })
    }
    "double_click" => {
      let (x, y) = xy()?;
      Ok(ScreenInput::Click {
        x,
        y,
        button: ScreenButton::Left,
        count: 2,
      })
    }
    "right_click" => {
      let (x, y) = xy()?;
      Ok(ScreenInput::Click {
        x,
        y,
        button: ScreenButton::Right,
        count: 1,
      })
    }
    "down" => {
      let (x, y) = xy()?;
      Ok(ScreenInput::Button {
        x,
        y,
        button: ScreenButton::Left,
        down: true,
      })
    }
    "up" => {
      let (x, y) = xy()?;
      Ok(ScreenInput::Button {
        x,
        y,
        button: ScreenButton::Left,
        down: false,
      })
    }
    "scroll" => {
      let (x, y) = xy()?;
      let dx = input.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
      let dy = input.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
      Ok(ScreenInput::Scroll { x, y, dx, dy })
    }
    "key" => {
      let key = input
        .get("key")
        .and_then(Value::as_str)
        .ok_or("key action requires `key`")?
        .to_owned();
      let modifiers = input
        .get("modifiers")
        .and_then(Value::as_array)
        .map(|a| {
          a.iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
        })
        .unwrap_or_default();
      Ok(ScreenInput::Key {
        key,
        action: ScreenKeyAction::Press,
        modifiers,
      })
    }
    "text" => {
      let text = input
        .get("text")
        .and_then(Value::as_str)
        .ok_or("text action requires `text`")?
        .to_owned();
      Ok(ScreenInput::Text { text })
    }
    other => Err(format!("unknown desktop_act action `{other}`")),
  }
}

fn describe_input(input: &ScreenInput) -> String {
  match input {
    ScreenInput::Move { x, y } => format!("move({x:.0}, {y:.0})"),
    ScreenInput::Button { x, y, button, down } => format!(
      "{} {:?} at ({x:.0}, {y:.0})",
      if *down { "press" } else { "release" },
      button
    ),
    ScreenInput::Click {
      x,
      y,
      button,
      count,
    } => format!("click({button:?} x{count}) at ({x:.0}, {y:.0})"),
    ScreenInput::Scroll { x, y, dx, dy } => format!("scroll({dx:.0}, {dy:.0}) at ({x:.0}, {y:.0})"),
    ScreenInput::Key { key, modifiers, .. } => {
      if modifiers.is_empty() {
        format!("key({key})")
      } else {
        format!("key({}+{key})", modifiers.join("+"))
      }
    }
    ScreenInput::Text { text } => format!("text({} chars)", text.chars().count()),
  }
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
  use std::sync::{Arc, Mutex};

  use image::{Rgb, RgbImage};
  use stitch_net::{ScreenCodec, ScreenTarget};

  use super::*;
  use crate::desktop::{BackendFuture, CapturedFrame, DesktopSettings, PixelFrame, SurfaceBackend};
  use crate::tools::Asker;

  const IW: u32 = 480;
  const IH: u32 = 270;

  /// A game screen, its image a quarter of its logical 1920x1080: a
  /// gradient, and in the first [`TOAST_FRAMES`] frames after each input
  /// (or `poke`) a toast of "text" at image (100, 60), 120x40 (with
  /// `toasts`). `moved` shifts the gradient. Each capture takes 25 ms of
  /// Tokio's clock, which the tests pause: frames and times are
  /// deterministic, however loaded the machine. With `pixels` it gives
  /// pixels itself; without, only JPEG captures (decoded by the trait's
  /// default path).
  struct Game {
    pixels: bool,
    toasts: bool,
    moved: AtomicBool,
    /// A banner at image (300, 180), 120x40: there until the 16th frame
    /// after an input.
    banner: AtomicBool,
    /// Frames since the latest input, when there was one.
    since: Mutex<Option<usize>>,
    inputs: AtomicUsize,
    captures: AtomicUsize,
  }

  /// Frames a toast shows (20 frames, 500 ms).
  const TOAST_FRAMES: usize = 20;

  impl Game {
    fn new(pixels: bool, toasts: bool) -> Arc<Self> {
      Arc::new(Self {
        pixels,
        toasts,
        moved: AtomicBool::new(false),
        banner: AtomicBool::new(false),
        since: Mutex::new(None),
        inputs: AtomicUsize::new(0),
        captures: AtomicUsize::new(0),
      })
    }

    fn poke(&self) {
      *self.since.lock().unwrap() = Some(0);
    }

    fn screen(&self) -> RgbImage {
      let (toast, banner) = {
        let mut since = self.since.lock().unwrap();
        let shown = since.is_some_and(|n| n < TOAST_FRAMES);
        let banner = self.banner.load(Ordering::SeqCst) && since.is_none_or(|n| n < 16);
        if let Some(n) = since.as_mut() {
          *n += 1;
        }
        (self.toasts && shown, banner)
      };
      let shift = if self.moved.load(Ordering::SeqCst) {
        60
      } else {
        0
      };
      RgbImage::from_fn(IW, IH, |x, y| {
        if toast && (100..220).contains(&x) && (60..100).contains(&y) {
          let text = (y - 60) % 10 >= 3 && (y - 60) % 10 <= 6 && !(x / 5).is_multiple_of(3);
          return Rgb(if text { [250, 240, 120] } else { [20, 20, 60] });
        }
        if banner && (300..420).contains(&x) && (180..220).contains(&y) {
          let text = (y - 180) % 10 >= 3 && (y - 180) % 10 <= 6 && !(x / 4).is_multiple_of(3);
          return Rgb(if text { [240, 240, 240] } else { [90, 10, 10] });
        }
        Rgb([((x + shift) / 2) as u8, y as u8, 128])
      })
    }
  }

  impl SurfaceBackend for Game {
    fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
      Box::pin(async move {
        Ok(vec![ScreenTarget {
          id: "window:0x9".into(),
          title: "Game".into(),
          kind: "window".into(),
          width: 1920,
          height: 1080,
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
      self.captures.fetch_add(1, Ordering::SeqCst);
      let img = self.screen();
      Box::pin(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        Ok(CapturedFrame {
          width: 1920,
          height: 1080,
          encoded_width: IW,
          encoded_height: IH,
          codec: ScreenCodec::Jpeg,
          data: crate::desktop::encode_jpeg(&img, 90)?,
        })
      })
    }

    fn capture_pixels(
      &self,
      target_id: &str,
      max_width: u32,
    ) -> BackendFuture<'_, Result<PixelFrame, String>> {
      if !self.pixels {
        let frame = self.capture(target_id, max_width, 90);
        return Box::pin(async move { crate::desktop::decode_frame(frame.await?).await });
      }
      self.captures.fetch_add(1, Ordering::SeqCst);
      let img = self.screen();
      Box::pin(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        Ok(PixelFrame {
          width: 1920,
          height: 1080,
          img,
        })
      })
    }

    fn send_input(
      &self,
      _target_id: &str,
      _input: &ScreenInput,
    ) -> BackendFuture<'_, Result<(), String>> {
      self.inputs.fetch_add(1, Ordering::SeqCst);
      self.poke();
      Box::pin(async move { Ok(()) })
    }
  }

  /// A backend with no pixel path of its own: the trait's default decodes.
  struct JpegOnly(Arc<Game>);

  impl SurfaceBackend for JpegOnly {
    fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
      self.0.list_targets()
    }
    fn capture(
      &self,
      target_id: &str,
      max_width: u32,
      quality: u8,
    ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
      self.0.capture(target_id, max_width, quality)
    }
    fn send_input(
      &self,
      target_id: &str,
      input: &ScreenInput,
    ) -> BackendFuture<'_, Result<(), String>> {
      self.0.send_input(target_id, input)
    }
  }

  struct Rig {
    engine: Arc<DesktopEngine>,
    dir: tempfile::TempDir,
    thread: RecordId,
    asker: Asker,
  }

  impl Rig {
    fn new(backend: Arc<dyn SurfaceBackend>) -> Self {
      Self {
        engine: DesktopEngine::with_backend(DesktopSettings::default(), backend),
        dir: tempfile::tempdir().unwrap(),
        thread: "2026-12-05T120000Z-desktop-test".parse().unwrap(),
        asker: Asker {
          approver: None,
          read_only: false,
          yolo: true,
        },
      }
    }

    fn ctx(&self) -> CallCtx<'_> {
      CallCtx {
        node: "desktop",
        thread: &self.thread,
        asker: &self.asker,
        read_only: false,
        scratch: self.dir.path(),
      }
    }

    async fn call(&self, name: &str, input: Value) -> ToolOutcome {
      call(&self.engine, &self.ctx(), name, &input).await
    }

    /// A wait from the latest capture: whether the screen changed.
    async fn changed_since(&self) -> bool {
      let out = self
        .call(
          "desktop_capture",
          json!({"target": "window:0x9", "wait_change_ms": 600}),
        )
        .await;
      assert!(out.ok, "{}", out.output);
      out.output.starts_with("The screen changed")
    }
  }

  fn image_of(out: &ToolOutcome) -> RgbImage {
    assert_eq!(out.images.len(), 1, "{}", out.output);
    image::open(&out.images[0].path).unwrap().to_rgb8()
  }

  /// Nothing transient: the image is the screen alone, sized as a capture,
  /// with its logical size and scale; the decoding fallback path works.
  #[tokio::test(start_paused = true)]
  async fn an_exposure_of_a_still_screen_is_the_screen_alone() {
    let game = Game::new(false, true);
    let rig = Rig::new(Arc::new(JpegOnly(game.clone())));
    let started = tokio::time::Instant::now();
    let out = rig
      .call(
        "desktop_capture",
        json!({"target": "window:0x9", "expose_ms": 400}),
      )
      .await;
    assert!(out.ok, "{}", out.output);
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert!(game.captures.load(Ordering::SeqCst) >= 1);
    assert!(out.output.contains("Nothing showed"), "{}", out.output);
    assert!(
      out
        .output
        .contains("logical 1920x1080: an image pixel times 4.0000 is a logical one"),
      "{}",
      out.output
    );
    assert!(!out.output.contains("strip"), "{}", out.output);
    assert_eq!(image_of(&out).dimensions(), (IW, IH));
  }

  /// An action, then the shutter: the toast that showed after the click is
  /// boxed, cropped in the strip and told in logical pixels; the screen
  /// keeps its place and scale at the top of the image. The final frame,
  /// not the composite, is what a later wait compares with.
  #[tokio::test(start_paused = true)]
  async fn an_action_with_an_exposure_returns_what_flashed_by() {
    let game = Game::new(true, true);
    let rig = Rig::new(game.clone());
    let out = rig
      .call(
        "desktop_act",
        json!({"target": "window:0x9", "action": "click", "x": 960, "y": 540, "expose_ms": 2000}),
      )
      .await;
    assert!(out.ok, "{}", out.output);
    assert!(out.output.starts_with("Sent click"), "{}", out.output);
    assert_eq!(game.inputs.load(Ordering::SeqCst), 1);
    assert!(out.output.contains("1 thing(s) showed"), "{}", out.output);
    assert!(out.output.contains("[1] +"), "{}", out.output);
    assert!(
      out.output.contains("at (400, 240) 480x160"),
      "{}",
      out.output
    );
    assert!(
      out.output.contains(&format!(
        "its top {IW}x{IH} px are the screen at the end, logical 1920x1080: an image pixel times 4.0000"
      )),
      "{}",
      out.output
    );
    assert!(
      out.output.contains(&format!("below y = {IH} is the strip")),
      "{}",
      out.output
    );
    let img = image_of(&out);
    assert_eq!(img.width(), IW);
    assert!(img.height() > IH + 40, "{:?}", img.dimensions());
    // The toast is gone from the screen at the end.
    let px = img.get_pixel(160, 66).0;
    assert!(px[2].abs_diff(128) < 24, "{px:?}");
    // The kept fingerprint is the screen's, not the taller composite's: an
    // unchanged screen is no change, a moved one is.
    assert!(!rig.changed_since().await);
    game.moved.store(true, Ordering::SeqCst);
    assert!(rig.changed_since().await);
  }

  /// wait_change_ms with expose_ms: no change within the wait, the screen
  /// as it is and no exposure; a change, the exposure from the frame that
  /// showed it, which counts what the change brought as appeared.
  #[tokio::test(start_paused = true)]
  async fn a_wait_opens_the_shutter_only_on_a_change() {
    // desktop_capture, nothing moves.
    let game = Game::new(true, false);
    let rig = Rig::new(game.clone());
    let out = rig
      .call(
        "desktop_capture",
        json!({"target": "window:0x9", "wait_change_ms": 600, "expose_ms": 3000}),
      )
      .await;
    assert!(out.ok, "{}", out.output);
    assert!(
      out
        .output
        .contains("No change from your previous capture within 0.6 s"),
      "{}",
      out.output
    );
    assert!(
      out.output.contains("the shutter did not open"),
      "{}",
      out.output
    );
    assert!(!out.output.contains("Exposed"), "{}", out.output);
    // desktop_act, the click changes nothing.
    let out = rig
      .call(
        "desktop_act",
        json!({"target": "window:0x9", "action": "click", "x": 1, "y": 1, "wait_change_ms": 600, "expose_ms": 3000}),
      )
      .await;
    assert!(out.ok, "{}", out.output);
    assert!(out.output.starts_with("Sent click"), "{}", out.output);
    assert!(
      out.output.contains("the shutter did not open"),
      "{}",
      out.output
    );

    // desktop_act, the click brings a toast: the wait sees it, the shutter
    // opens on it, and the toast is the event (not the old state).
    let game = Game::new(true, true);
    let rig = Rig::new(game.clone());
    let out = rig
      .call(
        "desktop_act",
        json!({"target": "window:0x9", "action": "click", "x": 1, "y": 1, "wait_change_ms": 5000, "expose_ms": 2000}),
      )
      .await;
    assert!(out.ok, "{}", out.output);
    assert!(
      out.output.contains("The screen changed") && out.output.contains("Exposed"),
      "{}",
      out.output
    );
    assert!(out.output.contains("1 thing(s) showed"), "{}", out.output);
    assert!(
      out.output.contains("at (400, 240) 480x160"),
      "{}",
      out.output
    );

    // desktop_capture against a cached fingerprint, changed at the first
    // look (no frame from before the change): the toast the change brought
    // is listed; a banner that was already there and went is not.
    let game = Game::new(true, true);
    game.banner.store(true, Ordering::SeqCst);
    let rig = Rig::new(game.clone());
    let out = rig
      .call("desktop_capture", json!({"target": "window:0x9"}))
      .await;
    assert!(out.ok, "{}", out.output);
    game.poke();
    let out = rig
      .call(
        "desktop_capture",
        json!({"target": "window:0x9", "wait_change_ms": 5000, "expose_ms": 2000}),
      )
      .await;
    assert!(out.ok, "{}", out.output);
    assert!(
      out.output.starts_with("The screen changed 0.0 s"),
      "{}",
      out.output
    );
    assert!(out.output.contains("1 thing(s) showed"), "{}", out.output);
    assert!(
      out.output.contains("at (400, 240) 480x160"),
      "{}",
      out.output
    );
  }

  /// Bad `expose_ms` is refused before anything is captured or sent.
  #[tokio::test(start_paused = true)]
  async fn expose_ms_is_validated_before_acting() {
    let game = Game::new(true, true);
    let rig = Rig::new(game.clone());
    for (input, says) in [
      (
        json!({"expose_ms": 100}),
        "between 250 and 10000 ms (got 100)",
      ),
      (
        json!({"expose_ms": 20000}),
        "between 250 and 10000 ms (got 20000)",
      ),
      (json!({"expose_ms": "1s"}), "whole number of milliseconds"),
      (
        json!({"expose_ms": 1000, "wait_change_ms": 1000, "settle_ms": 500}),
        "do not combine",
      ),
    ] {
      for tool in ["desktop_capture", "desktop_act"] {
        let mut input = input.clone();
        input["target"] = json!("window:0x9");
        input["action"] = json!("click");
        input["x"] = json!(1);
        input["y"] = json!(1);
        let out = rig.call(tool, input).await;
        assert!(
          !out.ok && out.output.contains(says),
          "{tool}: {}",
          out.output
        );
      }
    }
    assert_eq!(game.inputs.load(Ordering::SeqCst), 0);
    assert_eq!(game.captures.load(Ordering::SeqCst), 0);
    // 0 is no exposure: a plain capture.
    let out = rig
      .call(
        "desktop_capture",
        json!({"target": "window:0x9", "expose_ms": 0}),
      )
      .await;
    assert!(
      out.ok && out.output.starts_with("Captured"),
      "{}",
      out.output
    );
  }

  /// A handoff that starts during an exposure stops it: no more frames of
  /// what the user holds.
  #[tokio::test(start_paused = true)]
  async fn a_handoff_stops_an_exposure() {
    let game = Game::new(true, true);
    let rig = Rig::new(game.clone());
    let exposing = rig.call(
      "desktop_capture",
      json!({"target": "window:0x9", "expose_ms": 10000}),
    );
    let handing = async {
      tokio::time::sleep(Duration::from_millis(300)).await;
      rig
        .engine
        .start_handoff("someone", Some("window:0x9"), "login")
        .await
        .unwrap()
    };
    let (out, _handoff) = tokio::join!(exposing, handing);
    assert!(!out.ok, "{}", out.output);
    assert!(out.output.contains("handoff"), "{}", out.output);
  }

  /// A backend failing mid-burst: retried, and when it never recovers the
  /// exposure ends on its latest frame and says how old it is.
  #[tokio::test(start_paused = true)]
  async fn an_exposure_survives_failing_captures_and_says_so() {
    struct Flaky {
      game: Arc<Game>,
      calls: AtomicUsize,
    }
    impl SurfaceBackend for Flaky {
      fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
        self.game.list_targets()
      }
      fn capture(
        &self,
        t: &str,
        m: u32,
        q: u8,
      ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
        self.game.capture(t, m, q)
      }
      fn capture_pixels(&self, t: &str, m: u32) -> BackendFuture<'_, Result<PixelFrame, String>> {
        // A few good frames, then failures only.
        if self.calls.fetch_add(1, Ordering::SeqCst) < 3 {
          return self.game.capture_pixels(t, m);
        }
        Box::pin(async { Err("compositor went away".into()) })
      }
      fn send_input(&self, t: &str, i: &ScreenInput) -> BackendFuture<'_, Result<(), String>> {
        self.game.send_input(t, i)
      }
    }
    let rig = Rig::new(Arc::new(Flaky {
      game: Game::new(true, false),
      calls: AtomicUsize::new(0),
    }));
    let out = rig
      .call(
        "desktop_capture",
        json!({"target": "window:0x9", "expose_ms": 400}),
      )
      .await;
    assert!(out.ok, "{}", out.output);
    assert!(
      out
        .output
        .contains("The last captures failed (compositor went away)"),
      "{}",
      out.output
    );
  }

  /// An omitted target is resolved once, and every capture, the input and
  /// the exposure of the call are that target's, even when the desktop
  /// lists its targets in another order mid-call.
  #[tokio::test(start_paused = true)]
  async fn an_omitted_target_is_pinned_for_the_call() {
    struct Two {
      game: Arc<Game>,
      lists: AtomicUsize,
      seen: Mutex<Vec<String>>,
    }
    impl SurfaceBackend for Two {
      fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
        let flip = self.lists.fetch_add(1, Ordering::SeqCst) % 2 == 1;
        Box::pin(async move {
          let t = |id: &str| ScreenTarget {
            id: id.into(),
            title: id.into(),
            kind: "window".into(),
            width: 1920,
            height: 1080,
            interactive: true,
          };
          let mut v = vec![t("window:0xa"), t("window:0xb")];
          if flip {
            v.reverse();
          }
          Ok(v)
        })
      }
      fn capture(
        &self,
        t: &str,
        m: u32,
        q: u8,
      ) -> BackendFuture<'_, Result<CapturedFrame, String>> {
        self.seen.lock().unwrap().push(t.to_owned());
        self.game.capture(t, m, q)
      }
      fn capture_pixels(&self, t: &str, m: u32) -> BackendFuture<'_, Result<PixelFrame, String>> {
        self.seen.lock().unwrap().push(t.to_owned());
        self.game.capture_pixels(t, m)
      }
      fn send_input(&self, t: &str, i: &ScreenInput) -> BackendFuture<'_, Result<(), String>> {
        self.seen.lock().unwrap().push(t.to_owned());
        self.game.send_input(t, i)
      }
    }
    let two = Arc::new(Two {
      game: Game::new(true, true),
      lists: AtomicUsize::new(0),
      seen: Mutex::new(Vec::new()),
    });
    let rig = Rig::new(two.clone());
    for (tool, input) in [
      (
        "desktop_act",
        json!({"action": "click", "x": 1, "y": 1, "wait_change_ms": 2000, "expose_ms": 600}),
      ),
      ("desktop_capture", json!({"expose_ms": 400})),
      ("desktop_capture", json!({"wait_change_ms": 300})),
    ] {
      two.seen.lock().unwrap().clear();
      let out = rig.call(tool, input).await;
      assert!(out.ok, "{}", out.output);
      let seen = two.seen.lock().unwrap().clone();
      assert!(seen.len() >= 2, "{seen:?}");
      assert!(seen.iter().all(|t| *t == seen[0]), "{tool}: {seen:?}");
      assert!(two.lists.load(Ordering::SeqCst) >= 2);
    }
  }
}
