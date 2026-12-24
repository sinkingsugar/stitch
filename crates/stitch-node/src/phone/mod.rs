//! The `phone` tools (design §2.37): the user's own iPhone, on USB, seen and
//! driven by the node it is plugged into (`stitch-phone`). None is ever in a
//! thread's tool list before it read the `phone` skill.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stitch_providers::ToolDef;

#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
mod tools;

/// The skill its tools are behind.
pub const SKILL: &str = "phone";

/// The tools of the `phone` group.
pub const TOOLS: &[&str] = &["phone_list", "phone_capture", "phone_act", "phone_handoff"];

/// `[phone]`: whether threads here may use an iPhone on USB.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneSettings {
  /// Unset: where phones can be reached (usbmuxd is there).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub enabled: Option<bool>,
}

/// The node's phones.
pub struct Phones {
  #[cfg_attr(any(target_os = "ios", target_os = "visionos"), allow(dead_code))]
  enabled: Option<bool>,
  #[cfg(not(any(target_os = "ios", target_os = "visionos")))]
  engine: std::sync::Arc<stitch_phone::Engine>,
}

#[cfg(not(any(target_os = "ios", target_os = "visionos")))]
impl Phones {
  pub fn new(settings: PhoneSettings, data: &Path) -> Self {
    let file = data.join("phone").join("state.json");
    let usb = std::sync::Arc::new(stitch_phone::usb::Usb);
    let phones = Phones {
      enabled: settings.enabled,
      engine: stitch_phone::Engine::new(usb, Some(file)),
    };
    // Off, it reaches for no phone.
    if phones.offered() {
      phones.engine.tidy();
    }
    phones
  }

  /// Whether the skill and its tools are here.
  pub fn offered(&self) -> bool {
    self.enabled.unwrap_or_else(stitch_phone::usb::available)
  }

  pub(crate) async fn call(
    &self,
    ctx: &crate::desktop::tools::CallCtx<'_>,
    id: &str,
    name: &str,
    input: &Value,
  ) -> crate::tools::ToolOutcome {
    if !self.offered() {
      return crate::tools::ToolOutcome::err("the phone tools are off on this node");
    }
    tools::call(&self.engine, ctx, id, name, input).await
  }
}

/// A phone drives no phone.
#[cfg(any(target_os = "ios", target_os = "visionos"))]
impl Phones {
  pub fn new(settings: PhoneSettings, _: &Path) -> Self {
    Phones {
      enabled: settings.enabled,
    }
  }

  pub fn offered(&self) -> bool {
    false
  }

  pub(crate) async fn call(
    &self,
    _: &crate::desktop::tools::CallCtx<'_>,
    _: &str,
    _: &str,
    _: &Value,
  ) -> crate::tools::ToolOutcome {
    crate::tools::ToolOutcome::err("the phone tools are not on this node")
  }
}

pub fn definitions() -> Vec<ToolDef> {
  let target = json!({ "type": "string", "description": "The phone's ID from phone_list; not needed with one phone." });
  vec![
    ToolDef {
      name: "phone_list".into(),
      description: "The iPhones plugged into this machine, with their IDs and what each still needs before it can be used. With `apps`, also the installed apps whose name has that text in it, with the bundle IDs phone_act launches.".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "target": target,
          "apps": { "type": "string", "description": "At least 3 letters of an app's name." }
        }
      }),
    },
    ToolDef {
      name: "phone_capture".into(),
      description: "A screenshot of the phone, with the capture's ID. phone_act takes that ID and points in this image's pixels. Refused while the phone is locked or in its user's hands.".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": { "target": target }
      }),
    },
    ToolDef {
      name: "phone_act".into(),
      description: "One action on the phone, and the screen after it. It is sent only while the screen is still the one in `capture`, which you must have looked at (not one made in the same script). Sent does not mean done: confirm on the screen (only tap and launch have been tried on a real phone so far). Never type passwords, codes or payment details: phone_handoff.".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "target": target,
          "action": { "type": "string", "enum": ["tap", "long_press", "swipe", "text", "key", "button", "launch"] },
          "capture": { "type": "string", "description": "The ID of the capture you decided on (needed but for button and launch)." },
          "x": { "type": "number", "description": "tap, long_press, swipe: the point, in the capture's pixels." },
          "y": { "type": "number" },
          "to_x": { "type": "number", "description": "swipe: where it ends." },
          "to_y": { "type": "number" },
          "ms": { "type": "integer", "description": "long_press (default 800), swipe (default 300): how long, 50 to 5000." },
          "text": { "type": "string", "description": "text: printable ASCII, at most 500 characters, typed where the cursor is." },
          "key": { "type": "string", "enum": ["return", "backspace", "tab", "escape"] },
          "button": { "type": "string", "enum": ["home", "volume_up", "volume_down"] },
          "app": { "type": "string", "description": "launch: a bundle ID, e.g. com.apple.calculator." },
          "near_top": { "type": "boolean", "description": "Touch the top fifth of the screen all the same, where a notification may appear and take the touch." },
          "settle_ms": { "type": "integer", "description": "How long after the action the screen is captured (default 800, at most 10000)." }
        },
        "required": ["action"]
      }),
    },
    ToolDef {
      name: "phone_handoff".into(),
      description: "Give the phone to the user for a step only they can do (unlock, log in, a code, a payment): they do it on the phone itself. Nothing is sent to the phone or seen of it, by any thread, until they say they are done. Waits up to timeout_minutes; past it the phone stays theirs: call it again to ask for it back.".into(),
      input_schema: json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
          "target": target,
          "reason": { "type": "string", "description": "What the user has to do." },
          "timeout_minutes": { "type": "integer", "description": "1 to 30, default 30." }
        },
        "required": ["reason"]
      }),
    },
  ]
}
