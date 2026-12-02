//! macOS desktop capture and input backend.
//!
//! Uses only built-in macOS tools (`screencapture` and `osascript -l JavaScript`
//! with `CoreGraphics` ObjC bridging) so it needs zero third-party installs and
//! zero `unsafe` Rust code.

use std::io::Cursor;
use std::process::Stdio;
use std::time::Duration;

use image::ImageReader;
use image::codecs::jpeg::JpegEncoder;
use serde::Deserialize;
use stitch_net::{ScreenButton, ScreenCodec, ScreenInput, ScreenKeyAction, ScreenTarget};
use tokio::process::Command;

use super::{BackendFuture, CapturedFrame, SurfaceBackend};

const CMD_TIMEOUT: Duration = Duration::from_secs(10);

const LIST_JXA: &str = r#"
ObjC.import('CoreGraphics');
ObjC.import('Foundation');

var out = [];
var mainId = $.CGMainDisplayID();
var b = $.CGDisplayBounds(mainId);
out.push({
  id: 'display:1',
  title: 'Main Display (' + Math.round(b.size.width) + 'x' + Math.round(b.size.height) + ')',
  kind: 'display',
  x: Math.round(b.origin.x),
  y: Math.round(b.origin.y),
  width: Math.round(b.size.width),
  height: Math.round(b.size.height),
  window_id: 0
});

var opts = $.kCGWindowListOptionOnScreenOnly | $.kCGWindowListExcludeDesktopElements;
var list = $.CGWindowListCopyWindowInfo(opts, $.kCGNullWindowID);
var arr = ObjC.deepUnwrap(list) || [];
for (var i = 0; i < arr.length; i++) {
  var w = arr[i];
  var layer = w.kCGWindowLayer || 0;
  if (layer !== 0) continue;
  var bounds = w.kCGWindowBounds;
  if (!bounds || bounds.Width < 40 || bounds.Height < 40) continue;
  var owner = w.kCGWindowOwnerName || '';
  var name = w.kCGWindowName || '';
  var wid = w.kCGWindowNumber || 0;
  if (!wid) continue;
  var label = name ? (owner + ' — ' + name) : owner;
  if (!label) continue;
  out.push({
    id: 'window:' + wid,
    title: label,
    kind: 'window',
    x: Math.round(bounds.X),
    y: Math.round(bounds.Y),
    width: Math.round(bounds.Width),
    height: Math.round(bounds.Height),
    window_id: wid
  });
}
JSON.stringify(out);
"#;

const INPUT_JXA: &str = r#"
ObjC.import('CoreGraphics');
ObjC.import('Foundation');

var env = $.NSProcessInfo.processInfo.environment;
var raw = ObjC.unwrap(env.objectForKey('STITCH_INPUT_JSON'));
var msg = JSON.parse(raw);

var KEYCODES = {
  a:0,s:1,d:2,f:3,h:4,g:5,z:6,x:7,c:8,v:9,b:11,q:12,w:13,e:14,r:15,y:16,t:17,
  '1':18,'2':19,'3':20,'4':21,'6':22,'5':23,'=':24,'9':25,'7':26,'-':27,'8':28,'0':29,
  ']':30,o:31,u:32,'[':33,i:34,p:35,enter:36,return:36,l:37,j:38,"'":39,k:40,';':41,
  '\\':42,',':43,'/':44,n:45,m:46,'.':47,tab:48,' ':49,space:49,'`':50,backspace:51,
  escape:53,esc:53,cmd:55,meta:55,super:55,shift:56,alt:58,option:58,ctrl:59,control:59,
  f1:122,f2:120,f3:99,f4:118,f5:96,f6:97,f7:98,f8:100,f9:101,f10:109,f11:103,f12:111,
  home:115,pageup:116,delete:117,del:117,end:119,pagedown:121,
  left:123,arrowleft:123,right:124,arrowright:124,down:125,arrowdown:125,up:126,arrowup:126
};

function modFlags(mods) {
  var f = 0;
  for (var i = 0; i < (mods || []).length; i++) {
    var m = mods[i].toLowerCase();
    if (m === 'shift') f |= $.kCGEventFlagMaskShift;
    else if (m === 'ctrl' || m === 'control') f |= $.kCGEventFlagMaskControl;
    else if (m === 'alt' || m === 'option') f |= $.kCGEventFlagMaskAlternate;
    else if (m === 'cmd' || m === 'meta' || m === 'super') f |= $.kCGEventFlagMaskCommand;
  }
  return f;
}

function mouseEv(type, x, y, btn) {
  var pt = $.CGPointMake(x, y);
  var ev = $.CGEventCreateMouseEvent(null, type, pt, btn);
  $.CGEventPost($.kCGHIDEventTap, ev);
}

var op = msg.op;
if (op === 'move') {
  mouseEv($.kCGEventMouseMoved, msg.x, msg.y, $.kCGMouseButtonLeft);
} else if (op === 'button') {
  var b = msg.button === 'right' ? $.kCGMouseButtonRight : (msg.button === 'middle' ? $.kCGMouseButtonCenter : $.kCGMouseButtonLeft);
  var t = msg.button === 'right'
    ? (msg.down ? $.kCGEventRightMouseDown : $.kCGEventRightMouseUp)
    : (msg.button === 'middle'
      ? (msg.down ? $.kCGEventOtherMouseDown : $.kCGEventOtherMouseUp)
      : (msg.down ? $.kCGEventLeftMouseDown : $.kCGEventLeftMouseUp));
  mouseEv(t, msg.x, msg.y, b);
} else if (op === 'click') {
  var b = msg.button === 'right' ? $.kCGMouseButtonRight : (msg.button === 'middle' ? $.kCGMouseButtonCenter : $.kCGMouseButtonLeft);
  var td = msg.button === 'right' ? $.kCGEventRightMouseDown : (msg.button === 'middle' ? $.kCGEventOtherMouseDown : $.kCGEventLeftMouseDown);
  var tu = msg.button === 'right' ? $.kCGEventRightMouseUp : (msg.button === 'middle' ? $.kCGEventOtherMouseUp : $.kCGEventLeftMouseUp);
  var n = Math.max(1, msg.count || 1);
  for (var c = 1; c <= n; c++) {
    var pt = $.CGPointMake(msg.x, msg.y);
    var d = $.CGEventCreateMouseEvent(null, td, pt, b);
    $.CGEventSetIntegerValueField(d, $.kCGMouseEventClickState, c);
    $.CGEventPost($.kCGHIDEventTap, d);
    var u = $.CGEventCreateMouseEvent(null, tu, pt, b);
    $.CGEventSetIntegerValueField(u, $.kCGMouseEventClickState, c);
    $.CGEventPost($.kCGHIDEventTap, u);
  }
} else if (op === 'scroll') {
  mouseEv($.kCGEventMouseMoved, msg.x, msg.y, $.kCGMouseButtonLeft);
  var ev = $.CGEventCreateScrollWheelEvent(null, $.kCGScrollEventUnitLine, 2, Math.round(-msg.dy), Math.round(-msg.dx));
  $.CGEventPost($.kCGHIDEventTap, ev);
} else if (op === 'key') {
  var code = KEYCODES[(msg.key || '').toLowerCase()];
  if (code === undefined) throw new Error('unknown key: ' + msg.key);
  var flags = modFlags(msg.modifiers);
  if (msg.action === 'down' || msg.action === 'press') {
    var d = $.CGEventCreateKeyboardEvent(null, code, true);
    if (flags) $.CGEventSetFlags(d, flags);
    $.CGEventPost($.kCGHIDEventTap, d);
  }
  if (msg.action === 'up' || msg.action === 'press') {
    var u = $.CGEventCreateKeyboardEvent(null, code, false);
    if (flags) $.CGEventSetFlags(u, flags);
    $.CGEventPost($.kCGHIDEventTap, u);
  }
} else if (op === 'text') {
  var app = Application('System Events');
  app.keystroke(msg.text || '');
}
'ok';
"#;

#[derive(Debug, Deserialize)]
struct MacTarget {
  id: String,
  title: String,
  kind: String,
  x: i32,
  y: i32,
  width: u32,
  height: u32,
  window_id: u32,
}

pub(crate) struct MacosBackend;

impl MacosBackend {
  pub fn new() -> Self {
    Self
  }

  async fn list_raw() -> Result<Vec<MacTarget>, String> {
    let out = tokio::time::timeout(
      CMD_TIMEOUT,
      Command::new("osascript")
        .args(["-l", "JavaScript", "-e", LIST_JXA])
        .stdin(Stdio::null())
        .output(),
    )
    .await
    .map_err(|_| "macOS target listing timed out".to_string())?
    .map_err(|e| format!("osascript: {e}"))?;
    if !out.status.success() {
      return Err(format!(
        "osascript list failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
      ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("macOS target parse: {e}"))
  }
}

fn button_name(b: ScreenButton) -> &'static str {
  match b {
    ScreenButton::Left => "left",
    ScreenButton::Right => "right",
    ScreenButton::Middle => "middle",
  }
}

fn key_action_name(a: ScreenKeyAction) -> &'static str {
  match a {
    ScreenKeyAction::Down => "down",
    ScreenKeyAction::Up => "up",
    ScreenKeyAction::Press => "press",
  }
}

impl SurfaceBackend for MacosBackend {
  fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
    Box::pin(async move {
      let raw = Self::list_raw().await?;
      Ok(
        raw
          .into_iter()
          .map(|t| ScreenTarget {
            id: t.id,
            title: t.title,
            kind: t.kind,
            width: t.width,
            height: t.height,
            interactive: true,
          })
          .collect(),
      )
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
      let raw = Self::list_raw().await?;
      let target = raw
        .into_iter()
        .find(|t| t.id == target_id)
        .ok_or_else(|| format!("target {target_id} not found"))?;
      let tmp = tempfile::Builder::new()
        .prefix("stitch-screen-")
        .suffix(".jpg")
        .tempfile()
        .map_err(|e| format!("tempfile: {e}"))?;
      let path = tmp.path().to_path_buf();
      let mut args: Vec<String> = vec!["-x".into(), "-t".into(), "jpg".into()];
      if target.window_id > 0 {
        args.push("-l".into());
        args.push(target.window_id.to_string());
      } else if let Some(d) = target_id.strip_prefix("display:") {
        args.push("-D".into());
        args.push(d.to_owned());
      }
      args.push(path.to_string_lossy().into_owned());
      let out = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("/usr/sbin/screencapture")
          .args(&args)
          .stdin(Stdio::null())
          .output(),
      )
      .await
      .map_err(|_| "screencapture timed out".to_string())?
      .map_err(|e| format!("screencapture: {e}"))?;
      if !out.status.success() {
        return Err(format!(
          "screencapture failed (grant Screen Recording permission to Stitch): {}",
          String::from_utf8_lossy(&out.stderr).trim()
        ));
      }
      let mut bytes = tokio::fs::read(&path)
        .await
        .map_err(|e| format!("read screenshot: {e}"))?;
      let (mut ew, mut eh) = ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .into_dimensions()
        .unwrap_or((target.width, target.height));
      if max_width > 0 && ew > max_width {
        let q = quality.clamp(10, 95);
        let resized =
          tokio::task::spawn_blocking(move || -> Result<(u32, u32, Vec<u8>), String> {
            let img = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
            let new_h = ((eh as f64) * (max_width as f64 / ew as f64))
              .round()
              .max(1.0) as u32;
            let scaled = img.resize(max_width, new_h, image::imageops::FilterType::Triangle);
            let mut buf = Vec::new();
            let mut enc = JpegEncoder::new_with_quality(&mut buf, q);
            enc
              .encode_image(&scaled)
              .map_err(|e| format!("jpeg encode: {e}"))?;
            Ok((scaled.width(), scaled.height(), buf))
          })
          .await
          .map_err(|e| e.to_string())??;
        ew = resized.0;
        eh = resized.1;
        bytes = resized.2;
      }
      Ok(CapturedFrame {
        width: target.width,
        height: target.height,
        encoded_width: ew,
        encoded_height: eh,
        codec: ScreenCodec::Jpeg,
        data: bytes,
      })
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
      let raw = Self::list_raw().await?;
      let target = raw
        .into_iter()
        .find(|t| t.id == target_id)
        .ok_or_else(|| format!("target {target_id} not found"))?;
      let payload = match input {
        ScreenInput::Move { x, y } => serde_json::json!({
          "op": "move", "x": target.x as f64 + x, "y": target.y as f64 + y
        }),
        ScreenInput::Button { x, y, button, down } => serde_json::json!({
          "op": "button", "x": target.x as f64 + x, "y": target.y as f64 + y,
          "button": button_name(button), "down": down
        }),
        ScreenInput::Click {
          x,
          y,
          button,
          count,
        } => serde_json::json!({
          "op": "click", "x": target.x as f64 + x, "y": target.y as f64 + y,
          "button": button_name(button), "count": count.max(1)
        }),
        ScreenInput::Scroll { x, y, dx, dy } => serde_json::json!({
          "op": "scroll", "x": target.x as f64 + x, "y": target.y as f64 + y,
          "dx": dx, "dy": dy
        }),
        ScreenInput::Key {
          key,
          action,
          modifiers,
        } => serde_json::json!({
          "op": "key", "key": key, "action": key_action_name(action), "modifiers": modifiers
        }),
        ScreenInput::Text { text } => serde_json::json!({
          "op": "text", "text": text
        }),
      };
      let out = tokio::time::timeout(
        CMD_TIMEOUT,
        Command::new("osascript")
          .args(["-l", "JavaScript", "-e", INPUT_JXA])
          .env("STITCH_INPUT_JSON", payload.to_string())
          .stdin(Stdio::null())
          .output(),
      )
      .await
      .map_err(|_| "macOS input timed out".to_string())?
      .map_err(|e| format!("osascript input: {e}"))?;
      if !out.status.success() {
        return Err(format!(
          "macOS input failed (grant Accessibility permission to Stitch): {}",
          String::from_utf8_lossy(&out.stderr).trim()
        ));
      }
      Ok(())
    })
  }
}
