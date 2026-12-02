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
          "max_width": { "type": "integer", "description": "Optional max image width in pixels (default 1440)." }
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
          "text": { "type": "string", "description": "UTF-8 text to type (for text)." }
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
      let max_width = input
        .get("max_width")
        .and_then(Value::as_u64)
        .map(|n| n.clamp(320, 3840) as u32);
      match engine.capture_for_agent(target, max_width).await {
        Ok((t, frame)) => {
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
            "Captured `{}` ({}) on {}: logical {}x{} px (image {}x{} px, {}). Use logical coordinates (0..{}, 0..{}) for desktop_act.",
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
          );
          let mut out = ToolOutcome::ok(note);
          out.images.push(ToolImage {
            path,
            media_type: frame.codec.mime().into(),
          });
          out
        }
        Err(e) => ToolOutcome::err(e),
      }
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
      match engine.act_for_agent(target, &event).await {
        Ok(t) => ToolOutcome::ok(format!(
          "Sent {} to `{}` ({}).",
          describe_input(&event),
          t.id,
          t.title
        )),
        Err(e) => ToolOutcome::err(e),
      }
    }
    "desktop_handoff" => handoff(engine, ctx, input).await,
    _ => ToolOutcome::err(format!("no desktop tool {name}")),
  }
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
