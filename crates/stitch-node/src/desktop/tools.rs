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
          "settle_ms": { "type": "integer", "description": "With wait_change_ms: once changed, also wait until the pixels held still this long (at most 10000 ms), within the same timeout." }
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
          "settle_ms": { "type": "integer", "description": "With wait_change_ms: once changed, also wait until the pixels held still this long (at most 10000 ms), within the same timeout." },
          "max_width": { "type": "integer", "description": "With wait_change_ms: the capture's max image width (default 1440)." }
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
      let target = input.get("target").and_then(Value::as_str);
      let max_width = max_width_of(input);
      let key = seen_key(ctx, target);
      let Some(wait) = wait_of(input) else {
        return match engine.capture_keyed(&key, target, max_width).await {
          Ok((t, frame, _)) => frame_outcome(ctx, &t, &frame, ""),
          Err(e) => ToolOutcome::err(e),
        };
      };
      // Against this thread's latest capture of the target, else the screen
      // as it is when the call starts.
      let baseline = match engine.last_seen(&key) {
        Some(fp) => fp,
        None => match engine.capture_keyed(&key, target, max_width).await {
          Ok((_, _, fp)) => fp,
          Err(e) => return ToolOutcome::err(e),
        },
      };
      waited(
        engine,
        ctx,
        &key,
        target,
        max_width,
        &baseline,
        wait,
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
      let target = input.get("target").and_then(Value::as_str);
      let event = match parse_action(input) {
        Ok(e) => e,
        Err(e) => return ToolOutcome::err(e),
      };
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
          target.unwrap_or("default"),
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
      // With wait_change_ms: the screen before the action, the baseline.
      let baseline = match wait {
        Some(_) => match engine.capture_keyed(&key, target, max_width).await {
          Ok((_, _, fp)) => Some(fp),
          Err(e) => return ToolOutcome::err(e),
        },
        None => None,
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
      match (wait, baseline) {
        (Some(wait), Some(baseline)) => {
          let mut out = waited(
            engine,
            ctx,
            &key,
            target,
            max_width,
            &baseline,
            wait,
            "the screen before the action",
          )
          .await;
          out.output = format!("{sent}\n{}", out.output);
          out
        }
        _ => ToolOutcome::ok(sent),
      }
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

/// Where this thread's latest capture of a target is kept.
fn seen_key(ctx: &CallCtx<'_>, target: Option<&str>) -> String {
  format!("{}|{}", ctx.thread, target.unwrap_or(""))
}

#[allow(clippy::too_many_arguments)]
async fn waited(
  engine: &std::sync::Arc<DesktopEngine>,
  ctx: &CallCtx<'_>,
  key: &str,
  target: Option<&str>,
  max_width: Option<u32>,
  baseline: &super::change::Fingerprint,
  (timeout, settle): (Duration, Duration),
  against: &str,
) -> ToolOutcome {
  match engine
    .wait_for_change(key, target, max_width, baseline, timeout, settle)
    .await
  {
    Ok((t, frame, outcome)) => {
      let secs = |d: Duration| format!("{:.1}", d.as_secs_f64());
      let said = match outcome {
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
          "No change from {against} within {} s: this is the screen as it is now. ",
          secs(timeout)
        ),
      };
      frame_outcome(ctx, &t, &frame, &said)
    }
    Err(e) => ToolOutcome::err(e),
  }
}

/// A capture's result: the image saved in the thread's scratch directory,
/// the logical size to act in, `before` said first.
fn frame_outcome(
  ctx: &CallCtx<'_>,
  t: &stitch_net::ScreenTarget,
  frame: &super::CapturedFrame,
  before: &str,
) -> ToolOutcome {
  let ext = match frame.codec {
    stitch_net::ScreenCodec::Png => "png",
    stitch_net::ScreenCodec::Webp => "webp",
    _ => "jpg",
  };
  let hash = blake3::hash(&frame.data).to_hex();
  let _ = std::fs::create_dir_all(ctx.scratch);
  let path = ctx.scratch.join(format!("desktop-{}.{ext}", &hash[..12]));
  if let Err(e) = std::fs::write(&path, &frame.data) {
    return ToolOutcome::err(format!("failed to save desktop capture: {e}"));
  }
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
    if frame.encoded_width != frame.width && frame.encoded_width > 0 {
      format!(
        ": an image pixel times {:.4} is a logical one",
        frame.width as f64 / frame.encoded_width as f64
      )
    } else {
      String::new()
    },
  );
  let mut out = ToolOutcome::ok(note);
  out.images.push(ToolImage {
    path,
    media_type: frame.codec.mime().into(),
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
      let d = approver(req).await;
      Some(d.allow)
    } else {
      std::future::pending::<Option<bool>>().await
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
      if ans == Some(true) {
        started.finish(true, None, "handed back".into());
        ToolOutcome::ok(format!(
          "The user marked the desktop handoff on `{}` ({}) as done. Capture a fresh screenshot with desktop_capture before acting.",
          started.target.id, started.target.title
        ))
      } else {
        started.finish(false, None, "handoff declined".into());
        ToolOutcome::err(format!(
          "The user declined the desktop handoff on `{}`.",
          started.target.id
        ))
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
