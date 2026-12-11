//! Linux desktop capture and input backend.
//!
//! - **Discovery:** queries Hyprland (`hyprctl monitors -j`, `hyprctl clients -j`)
//!   when present for per-display and per-window targets; otherwise exposes
//!   `display:default`.
//! - **Capture:** uses `grim` on Wayland with `-o`/`-g` region selection: its
//!   JPEG at native size; shrunk, a raw (PPM) capture averaged down and
//!   encoded here (grim's own `-s` scaling is ~5x slower), and the same raw
//!   capture as pixels for exposures (`capture_pixels`). Falls back to
//!   grim's `-s` JPEG, then to ImageMagick `import` on X11.
//! - **Input:** uses a lightweight persistent Python 3 `/dev/uinput` helper when
//!   `/dev/uinput` is writable (injecting real kernel pointer + keyboard events
//!   without `unsafe` Rust or external daemons), combined with
//!   `hyprctl dispatch movecursor` on Hyprland for pixel-exact multi-monitor
//!   positioning.

use std::io::Cursor;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use image::ImageReader;
use serde::Deserialize;
use serde_json::json;
use stitch_net::{ScreenButton, ScreenCodec, ScreenInput, ScreenKeyAction, ScreenTarget};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

use super::{BackendFuture, CapturedFrame, PixelFrame, SurfaceBackend};

const CMD_TIMEOUT: Duration = Duration::from_secs(8);

/// Embedded Python 3 `/dev/uinput` input helper: creates one virtual mouse and
/// keyboard via Linux `uinput` ioctls and reads JSON commands from stdin.
const UINPUT_HELPER: &str = r##"
import fcntl, json, os, struct, sys, time

UI_SET_EVBIT   = 0x40045564
UI_SET_KEYBIT  = 0x40045565
UI_SET_RELBIT  = 0x40045566
UI_SET_ABSBIT  = 0x40045567
UI_DEV_SETUP   = 0x405c5503
UI_ABS_SETUP   = 0x401c5504
UI_DEV_CREATE  = 0x5501
UI_DEV_DESTROY = 0x5502

EV_SYN, EV_KEY, EV_REL, EV_ABS = 0, 1, 2, 3
SYN_REPORT = 0
REL_WHEEL, REL_HWHEEL = 8, 6
ABS_X, ABS_Y = 0, 1
BTN_LEFT, BTN_RIGHT, BTN_MIDDLE = 0x110, 0x111, 0x112

KEYMAP = {
  "escape": 1, "esc": 1,
  "1": 2, "2": 3, "3": 4, "4": 5, "5": 6, "6": 7, "7": 8, "8": 9, "9": 10, "0": 11,
  "-": 12, "minus": 12, "=": 13, "equal": 13, "backspace": 14, "tab": 15,
  "q": 16, "w": 17, "e": 18, "r": 19, "t": 20, "y": 21, "u": 22, "i": 23, "o": 24, "p": 25,
  "[": 26, "]": 27, "enter": 28, "return": 28, "ctrl": 29, "control": 29, "lctrl": 29,
  "a": 30, "s": 31, "d": 32, "f": 33, "g": 34, "h": 35, "j": 36, "k": 37, "l": 38,
  ";": 39, "'": 40, "`": 41, "shift": 42, "lshift": 42, "\\": 43,
  "z": 44, "x": 45, "c": 46, "v": 47, "b": 48, "n": 49, "m": 50,
  ",": 51, ".": 52, "/": 53, "rshift": 54, "alt": 56, "lalt": 56, " ": 57, "space": 57,
  "capslock": 58,
  "f1": 59, "f2": 60, "f3": 61, "f4": 62, "f5": 63, "f6": 64,
  "f7": 65, "f8": 66, "f9": 67, "f10": 68, "f11": 87, "f12": 88,
  "rctrl": 97, "ralt": 100, "home": 102, "up": 103, "arrowup": 103,
  "pageup": 104, "left": 105, "arrowleft": 105, "right": 106, "arrowright": 106,
  "end": 107, "down": 108, "arrowdown": 108, "pagedown": 109,
  "insert": 110, "delete": 111, "del": 111, "meta": 125, "super": 125, "cmd": 125,
}
SHIFTED = {
  "!": "1", "@": "2", "#": "3", "$": "4", "%": "5", "^": "6", "&": "7", "*": "8", "(": "9", ")": "0",
  "_": "-", "+": "=", "{": "[", "}": "]", "|": "\\", ":": ";", "\"": "'", "~": "`",
  "<": ",", ">": ".", "?": "/",
}

fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
for ev in (EV_SYN, EV_KEY, EV_REL, EV_ABS):
  fcntl.ioctl(fd, UI_SET_EVBIT, ev)
for k in set(KEYMAP.values()) | {BTN_LEFT, BTN_RIGHT, BTN_MIDDLE}:
  fcntl.ioctl(fd, UI_SET_KEYBIT, k)
for r in (REL_WHEEL, REL_HWHEEL):
  fcntl.ioctl(fd, UI_SET_RELBIT, r)
for a in (ABS_X, ABS_Y):
  fcntl.ioctl(fd, UI_SET_ABSBIT, a)
  # struct uinput_abs_setup { __u16 code; struct input_absinfo { value, min, max, fuzz, flat, res } }
  abs_setup = struct.pack("=H2xiiiiii", a, 0, 0, 65535, 0, 0, 0)
  fcntl.ioctl(fd, UI_ABS_SETUP, abs_setup)

# struct uinput_setup { struct input_id (4x u16); char name[80]; __u32 ff_effects_max; }
dev_setup = struct.pack("=HHHH80sI", 0x03, 0x1234, 0x5678, 1, b"stitch-virtual-input", 0)
fcntl.ioctl(fd, UI_DEV_SETUP, dev_setup)
fcntl.ioctl(fd, UI_DEV_CREATE)
time.sleep(0.05)

def emit(etype, code, val):
  now = time.time()
  sec = int(now)
  usec = int((now - sec) * 1_000_000)
  os.write(fd, struct.pack("=qqHHi", sec, usec, etype, code, val))

def syn():
  emit(EV_SYN, SYN_REPORT, 0)

def move_abs(nx, ny):
  ax = max(0, min(65535, int(nx * 65535)))
  ay = max(0, min(65535, int(ny * 65535)))
  emit(EV_ABS, ABS_X, ax)
  emit(EV_ABS, ABS_Y, ay)
  syn()

def btn_code(name):
  return {"left": BTN_LEFT, "right": BTN_RIGHT, "middle": BTN_MIDDLE}.get(name, BTN_LEFT)

def key_code(name):
  return KEYMAP.get(name.lower())

def tap_key(code, mods=()):
  m_codes = [key_code(m) for m in mods if key_code(m) is not None]
  for m in m_codes:
    emit(EV_KEY, m, 1)
  if m_codes:
    syn()
  emit(EV_KEY, code, 1)
  syn()
  time.sleep(0.008)
  emit(EV_KEY, code, 0)
  syn()
  for m in reversed(m_codes):
    emit(EV_KEY, m, 0)
  if m_codes:
    syn()

print(json.dumps({"ready": True}), flush=True)

for line in sys.stdin:
  line = line.strip()
  if not line:
    continue
  try:
    msg = json.loads(line)
    op = msg.get("op")
    if op == "move_abs":
      move_abs(msg["nx"], msg["ny"])
    elif op == "button":
      if "nx" in msg and "ny" in msg:
        move_abs(msg["nx"], msg["ny"])
      emit(EV_KEY, btn_code(msg["button"]), 1 if msg["down"] else 0)
      syn()
    elif op == "click":
      if "nx" in msg and "ny" in msg:
        move_abs(msg["nx"], msg["ny"])
      c = btn_code(msg["button"])
      for _ in range(max(1, int(msg.get("count", 1)))):
        emit(EV_KEY, c, 1); syn(); time.sleep(0.015)
        emit(EV_KEY, c, 0); syn(); time.sleep(0.02)
    elif op == "scroll":
      if "nx" in msg and "ny" in msg:
        move_abs(msg["nx"], msg["ny"])
      dy = int(round(msg.get("dy", 0)))
      dx = int(round(msg.get("dx", 0)))
      if dy != 0:
        emit(EV_REL, REL_WHEEL, -dy); syn()
      if dx != 0:
        emit(EV_REL, REL_HWHEEL, dx); syn()
    elif op == "key":
      c = key_code(msg["key"])
      if c is None:
        raise ValueError(f"unknown key: {msg['key']}")
      action = msg.get("action", "press")
      mods = msg.get("modifiers", [])
      if action == "press":
        tap_key(c, mods)
      elif action == "down":
        emit(EV_KEY, c, 1); syn()
      elif action == "up":
        emit(EV_KEY, c, 0); syn()
    elif op == "text":
      for ch in msg.get("text", ""):
        if ch == "\n":
          tap_key(KEYMAP["enter"])
        elif ch == "\t":
          tap_key(KEYMAP["tab"])
        elif ch in SHIFTED:
          tap_key(KEYMAP[SHIFTED[ch]], ("shift",))
        elif "A" <= ch <= "Z":
          tap_key(KEYMAP[ch.lower()], ("shift",))
        elif ch in KEYMAP:
          tap_key(KEYMAP[ch])
        else:
          raise ValueError(f"non-ascii char {ch!r}")
        time.sleep(0.005)
    print(json.dumps({"ok": True}), flush=True)
  except Exception as e:
    print(json.dumps({"error": str(e)}), flush=True)

try:
  fcntl.ioctl(fd, UI_DEV_DESTROY)
except Exception:
  pass
os.close(fd)
"##;

#[derive(Debug, Deserialize)]
struct HyprMonitor {
  name: String,
  description: Option<String>,
  x: i32,
  y: i32,
  width: u32,
  height: u32,
  #[serde(default = "one_f64")]
  scale: f64,
  #[serde(default, rename = "activeWorkspace")]
  active_workspace: HyprWorkspace,
  #[serde(default, rename = "specialWorkspace")]
  special_workspace: HyprWorkspace,
}

fn one_f64() -> f64 {
  1.0
}

#[derive(Debug, Deserialize)]
struct HyprClient {
  address: String,
  title: String,
  class: String,
  mapped: bool,
  hidden: bool,
  at: [i32; 2],
  size: [i32; 2],
  workspace: HyprWorkspace,
}

#[derive(Debug, Default, Deserialize)]
struct HyprWorkspace {
  #[serde(default)]
  id: i64,
  #[serde(default)]
  name: String,
}

/// Whether a window's pixels are on a display: a capture is a screen region,
/// so a window on a workspace no monitor shows (or a hidden one) would give
/// whatever else is at its coordinates. A special workspace's id is 0 when
/// none is shown.
fn window_shown(c: &HyprClient, monitors: &[HyprMonitor]) -> Result<(), String> {
  let shown = !c.hidden
    && monitors.iter().any(|m| {
      m.active_workspace.id == c.workspace.id
        || (m.special_workspace.id != 0 && m.special_workspace.id == c.workspace.id)
    });
  if shown {
    return Ok(());
  }
  Err(format!(
    "window {} is on workspace {}, which no display shows: it cannot be captured until it is shown (a desktop_act on it without wait_change_ms or expose_ms focuses it first)",
    c.address, c.workspace.name
  ))
}

struct Geometry {
  x: i32,
  y: i32,
  w: u32,
  h: u32,
  output: Option<String>,
  window_addr: Option<String>,
}

struct UinputProc {
  child: Child,
  stdin: ChildStdin,
  stdout: BufReader<ChildStdout>,
}

impl UinputProc {
  async fn terminate(mut self) {
    let _ = self.child.start_kill();
    let _ = self.child.wait().await;
  }
}

pub(crate) struct LinuxBackend {
  uinput: Arc<Mutex<Option<UinputProc>>>,
  /// Without Hyprland: the screen's size as the last capture of
  /// `display:default` measured it (unknown before: 1920x1080), so input is
  /// normalised over the same size the capture reported.
  native: std::sync::Mutex<Option<(u32, u32)>>,
}

/// Where a point in a target's logical pixels lands: the global layout's
/// pixel (Hyprland's `movecursor`), and the same point normalised over the
/// whole desktop `(min_x, min_y, width, height)` (uinput's absolute axes).
/// The target's logical size is what `desktop_capture` reports, so a point
/// read off its capture (scaled back by logical / image width) is the point
/// clicked, whatever a nested compositor in the window (gamescope, a VM
/// viewer) does with it inside.
fn map_point(
  geom: &Geometry,
  bounds: (i32, i32, u32, u32),
  lx: f64,
  ly: f64,
) -> (i32, i32, f64, f64) {
  let (min_x, min_y, total_w, total_h) = bounds;
  let gx = geom.x + lx.round() as i32;
  let gy = geom.y + ly.round() as i32;
  let nx = ((gx - min_x) as f64 / total_w.max(1) as f64).clamp(0.0, 1.0);
  let ny = ((gy - min_y) as f64 / total_h.max(1) as f64).clamp(0.0, 1.0);
  (gx, gy, nx, ny)
}

/// grim's arguments for a capture of `geom` at most `max_width` wide, and
/// the scale it asks for (1 when none).
fn grim_args(geom: &Geometry, max_width: u32, quality: u8) -> (Vec<String>, f64) {
  let q = quality.clamp(10, 95).to_string();
  let mut args: Vec<String> = vec!["-t".into(), "jpeg".into(), "-q".into(), q];
  let mut scale = 1.0;
  if max_width > 0 && geom.w > max_width {
    scale = (max_width as f64 / geom.w as f64).clamp(0.1, 1.0);
    // (the scale as grim reads it, so the size measured back agrees)
    scale = format!("{scale:.3}").parse().unwrap_or(scale);
    args.push("-s".into());
    args.push(format!("{scale:.3}"));
  }
  if let Some(out_name) = &geom.output {
    args.push("-o".into());
    args.push(out_name.clone());
  } else if geom.window_addr.is_some() {
    args.push("-g".into());
    args.push(format!("{},{} {}x{}", geom.x, geom.y, geom.w, geom.h));
  }
  args.push("-".into());
  (args, scale)
}

/// grim's arguments for an unscaled raw (PPM) capture of `geom`: grim's own
/// `-s` scaling costs ~200 ms on a 4K frame, a raw capture ~35 ms, and the
/// downscale and encode here a few ms more.
fn grim_raw_args(geom: &Geometry) -> Vec<String> {
  let mut args: Vec<String> = vec!["-t".into(), "ppm".into()];
  if let Some(out_name) = &geom.output {
    args.push("-o".into());
    args.push(out_name.clone());
  } else if geom.window_addr.is_some() {
    args.push("-g".into());
    args.push(format!("{},{} {}x{}", geom.x, geom.y, geom.w, geom.h));
  }
  args.push("-".into());
  args
}

/// The largest raw capture read: a side (a 16K screen) …
const MAX_PPM_SIDE: u32 = 16_384;
/// … and its pixels (an 8K screen's bytes are ~100 MB).
const MAX_PPM_BYTES: usize = 256 << 20;

/// A binary PPM (`P6`, 8 bits a channel, as grim writes it) as an image,
/// reusing `data`'s buffer for the pixels. The header is the magic, the
/// width, the height and the maximum value (255), separated by whitespace,
/// with `#` comments to the end of a line between them; after the maximum
/// value exactly one whitespace byte (a `\r\n` is not one: its `\n` would be
/// a pixel's), then the pixels, whose first bytes may be whitespace bytes
/// themselves. A zero or oversized image, or a short body, is none.
pub fn parse_ppm(mut data: Vec<u8>) -> Option<image::RgbImage> {
  let mut pos = 0;
  let mut field = || -> Option<std::ops::Range<usize>> {
    loop {
      while data.get(pos)?.is_ascii_whitespace() {
        pos += 1;
      }
      if data[pos] == b'#' {
        while *data.get(pos)? != b'\n' {
          pos += 1;
        }
        continue;
      }
      let start = pos;
      while !data.get(pos)?.is_ascii_whitespace() {
        pos += 1;
      }
      return Some(start..pos);
    }
  };
  let magic = field()?;
  let (w, h, max) = (field()?, field()?, field()?);
  // `pos` is at the separator after the maximum value.
  let body = pos + 1;
  let num = |r: std::ops::Range<usize>| std::str::from_utf8(&data[r]).ok()?.parse::<u32>().ok();
  if &data[magic] != b"P6" || num(max)? != 255 {
    return None;
  }
  let (w, h) = (num(w)?, num(h)?);
  if w == 0 || h == 0 || w > MAX_PPM_SIDE || h > MAX_PPM_SIDE {
    return None;
  }
  let len = (w as usize).checked_mul(h as usize)?.checked_mul(3)?;
  if len > MAX_PPM_BYTES || data.len() < body.checked_add(len)? {
    return None;
  }
  data.truncate(body + len);
  data.drain(..body);
  image::RgbImage::from_raw(w, h, data)
}

/// `src` shrunk to `w` x `h` by averaging the source pixels each output
/// pixel covers (a box filter: no aliasing on text, and a single pass over
/// the source), in bands over the available cores. An empty source is
/// returned as it is.
pub fn downscale(src: &image::RgbImage, w: u32, h: u32) -> image::RgbImage {
  let (sw, sh) = src.dimensions();
  if sw == 0 || sh == 0 {
    return src.clone();
  }
  let (w, h) = (w.clamp(1, sw), h.clamp(1, sh));
  if (w, h) == (sw, sh) {
    return src.clone();
  }
  // Each output pixel's span of source pixels: never empty, since w <= sw.
  let span = |o: u32, n: u32, s: u32| -> (usize, usize) {
    let a = (o as u64 * s as u64 / n as u64) as usize;
    let b = (((o + 1) as u64 * s as u64 / n as u64) as usize).max(a + 1);
    (a, b.min(s as usize))
  };
  let cols: Vec<(usize, usize)> = (0..w).map(|x| span(x, w, sw)).collect();
  let raw = src.as_raw();
  let stride = sw as usize * 3;
  let row_len = w as usize * 3;
  // (w <= sw and h <= sh: no larger than the source, which exists.)
  let mut out = vec![0u8; row_len * h as usize];
  let threads = std::thread::available_parallelism()
    .map(|n| n.get())
    .unwrap_or(1)
    .clamp(1, 16);
  let rows_per = (h as usize).div_ceil(threads);
  std::thread::scope(|s| {
    for (band, chunk) in out.chunks_mut(rows_per * row_len).enumerate() {
      let cols = &cols;
      s.spawn(move || {
        let mut acc = vec![0u64; stride];
        for (k, row) in chunk.chunks_mut(row_len).enumerate() {
          let oy = (band * rows_per + k) as u32;
          let (y0, y1) = span(oy, h, sh);
          acc.iter_mut().for_each(|a| *a = 0);
          for y in y0..y1 {
            for (a, v) in acc.iter_mut().zip(&raw[y * stride..(y + 1) * stride]) {
              *a += *v as u64;
            }
          }
          let rows = (y1 - y0) as u64;
          for (ox, &(x0, x1)) in cols.iter().enumerate() {
            let n = (rows * (x1 - x0) as u64).max(1);
            for c in 0..3 {
              let sum: u64 = (x0..x1).map(|x| acc[x * 3 + c]).sum();
              row[ox * 3 + c] = ((sum + n / 2) / n) as u8;
            }
          }
        }
      });
    }
  });
  image::RgbImage::from_raw(w, h, out).expect("downscale size")
}

/// The size of a `sw` x `sh` image shrunk to at most `max_width` wide (0:
/// not shrunk), its aspect kept; never zero.
fn shrunk_size(sw: u32, sh: u32, max_width: u32) -> (u32, u32) {
  if max_width == 0 || max_width >= sw || sw == 0 {
    return (sw.max(1), sh.max(1));
  }
  let w = max_width.max(1);
  let h = ((sh as u64 * w as u64 + sw as u64 / 2) / sw as u64).clamp(1, sh.max(1) as u64) as u32;
  (w, h)
}

/// An encoded whole-screen capture shrunk to at most `max_width` wide and
/// re-encoded, with the scale it was shrunk by (1: as it was, also when it
/// cannot be decoded).
fn shrink_encoded(data: Vec<u8>, max_width: u32, quality: u8) -> (Vec<u8>, f64) {
  let Ok(img) = image::load_from_memory(&data) else {
    return (data, 1.0);
  };
  let src = img.to_rgb8();
  let (sw, sh) = src.dimensions();
  let (w, h) = shrunk_size(sw, sh, max_width);
  if (w, h) == (sw, sh) {
    return (data, 1.0);
  }
  match super::encode_jpeg(&downscale(&src, w, h), quality) {
    Ok(jpeg) => (jpeg, w as f64 / sw as f64),
    Err(_) => (data, 1.0),
  }
}

/// A raw capture shrunk to `max_width` and encoded: the JPEG, its size, and
/// the raw capture's (the screen's pixels).
fn shrink_raw(ppm: Vec<u8>, max_width: u32, quality: u8) -> Option<(Vec<u8>, u32, u32, u32, u32)> {
  let src = parse_ppm(ppm)?;
  let (sw, sh) = src.dimensions();
  let (w, h) = shrunk_size(sw, sh, max_width);
  let img = downscale(&src, w, h);
  let jpeg = super::encode_jpeg(&img, quality).ok()?;
  Some((jpeg, w, h, sw, sh))
}

impl LinuxBackend {
  pub fn new() -> Self {
    Self {
      uinput: Arc::new(Mutex::new(None)),
      native: std::sync::Mutex::new(None),
    }
  }

  fn native_size(&self) -> (u32, u32) {
    self
      .native
      .lock()
      .expect("native size lock")
      .unwrap_or((1920, 1080))
  }

  async fn run_cmd(prog: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(prog);
    cmd.args(args);
    let out = super::run_command_output(&mut cmd, CMD_TIMEOUT, prog).await?;
    if !out.status.success() {
      let err = String::from_utf8_lossy(&out.stderr);
      return Err(format!("{prog} failed: {}", err.trim()));
    }
    Ok(out.stdout)
  }

  async fn hypr_monitors() -> Option<Vec<HyprMonitor>> {
    let out = Self::run_cmd("hyprctl", &["monitors", "-j"]).await.ok()?;
    serde_json::from_slice(&out).ok()
  }

  async fn hypr_clients() -> Option<Vec<HyprClient>> {
    let out = Self::run_cmd("hyprctl", &["clients", "-j"]).await.ok()?;
    serde_json::from_slice(&out).ok()
  }

  async fn desktop_bounds(&self) -> (i32, i32, u32, u32) {
    if let Some(monitors) = Self::hypr_monitors().await
      && !monitors.is_empty()
    {
      let min_x = monitors.iter().map(|m| m.x).min().unwrap_or(0);
      let min_y = monitors.iter().map(|m| m.y).min().unwrap_or(0);
      let max_x = monitors
        .iter()
        .map(|m| m.x + ((m.width as f64 / m.scale).round() as i32))
        .max()
        .unwrap_or(1920);
      let max_y = monitors
        .iter()
        .map(|m| m.y + ((m.height as f64 / m.scale).round() as i32))
        .max()
        .unwrap_or(1080);
      return (
        min_x,
        min_y,
        (max_x - min_x).max(1) as u32,
        (max_y - min_y).max(1) as u32,
      );
    }
    let (w, h) = self.native_size();
    (0, 0, w, h)
  }

  /// Refuses a capture of a window target that no display shows.
  async fn ensure_shown(target_id: &str) -> Result<(), String> {
    let Some(addr) = target_id.strip_prefix("window:") else {
      return Ok(());
    };
    let (Some(clients), Some(monitors)) = (Self::hypr_clients().await, Self::hypr_monitors().await)
    else {
      return Ok(());
    };
    match clients.iter().find(|c| c.address == addr) {
      Some(c) => window_shown(c, &monitors),
      None => Ok(()),
    }
  }

  async fn resolve_geometry(&self, target_id: &str) -> Result<Geometry, String> {
    if let Some(name) = target_id.strip_prefix("display:") {
      if name == "default" {
        let (x, y, w, h) = self.desktop_bounds().await;
        return Ok(Geometry {
          x,
          y,
          w,
          h,
          output: None,
          window_addr: None,
        });
      }
      if let Some(monitors) = Self::hypr_monitors().await
        && let Some(m) = monitors.into_iter().find(|m| m.name == name)
      {
        let w = (m.width as f64 / m.scale).round().max(1.0) as u32;
        let h = (m.height as f64 / m.scale).round().max(1.0) as u32;
        return Ok(Geometry {
          x: m.x,
          y: m.y,
          w,
          h,
          output: Some(m.name),
          window_addr: None,
        });
      }
      return Err(format!("unknown display {target_id}"));
    }
    if let Some(addr) = target_id.strip_prefix("window:") {
      let clients = Self::hypr_clients()
        .await
        .ok_or_else(|| "window targets require hyprctl".to_string())?;
      let c = clients
        .into_iter()
        .find(|c| c.address == addr)
        .ok_or_else(|| format!("window {addr} is no longer open"))?;
      if c.size[0] <= 0 || c.size[1] <= 0 {
        return Err(format!("window {addr} has zero size"));
      }
      return Ok(Geometry {
        x: c.at[0],
        y: c.at[1],
        w: c.size[0] as u32,
        h: c.size[1] as u32,
        output: None,
        window_addr: Some(c.address),
      });
    }
    Err(format!("unknown Linux desktop target {target_id}"))
  }

  async fn uinput_cmd(&self, payload: serde_json::Value) -> Result<(), String> {
    Self::uinput_cmd_with(&self.uinput, payload, Self::spawn_uinput).await
  }

  /// Sends a single non-idempotent input command to the persistent helper.
  /// Never respawns and replays after an error whose outcome is unknown (so
  /// partial text or clicks are never duplicated); drops the dead child so
  /// the next fresh input starts cleanly.
  async fn uinput_cmd_with<F, Fut>(
    slot: &Mutex<Option<UinputProc>>,
    payload: serde_json::Value,
    spawn: F,
  ) -> Result<(), String>
  where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<UinputProc, String>>,
  {
    let mut guard = slot.lock().await;
    if guard.is_none() {
      *guard = Some(spawn().await?);
    }
    let res = Self::send_uinput_once(guard.as_mut().expect("uinput spawned"), &payload).await;
    if res.is_err()
      && let Some(proc) = guard.take()
    {
      proc.terminate().await;
    }
    res
  }

  async fn spawn_uinput() -> Result<UinputProc, String> {
    let mut child = Command::new("python3")
      .args(["-u", "-c", UINPUT_HELPER])
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .kill_on_drop(true)
      .spawn()
      .map_err(|e| format!("failed to start uinput helper: {e}"))?;
    let stdin = child.stdin.take().ok_or("uinput stdin missing")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("uinput stdout missing")?);
    let mut ready = String::new();
    let read_res = tokio::time::timeout(Duration::from_secs(3), stdout.read_line(&mut ready)).await;
    let n = match read_res {
      Ok(Ok(n)) => n,
      Ok(Err(e)) => {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(format!("uinput helper read: {e}"));
      }
      Err(_) => {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err("uinput helper timed out starting".to_string());
      }
    };
    if n == 0 || !ready.contains("\"ready\"") {
      let _ = child.start_kill();
      let _ = child.wait().await;
      return Err(
        "uinput helper could not open /dev/uinput (check input group permissions)".into(),
      );
    }
    Ok(UinputProc {
      child,
      stdin,
      stdout,
    })
  }

  async fn send_uinput_once(
    proc: &mut UinputProc,
    payload: &serde_json::Value,
  ) -> Result<(), String> {
    let mut line = serde_json::to_string(payload).map_err(|e| e.to_string())?;
    line.push('\n');
    tokio::time::timeout(Duration::from_secs(5), async {
      proc
        .stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("uinput write: {e}"))?;
      proc
        .stdin
        .flush()
        .await
        .map_err(|e| format!("uinput flush: {e}"))?;
      let mut resp = String::new();
      let n = proc
        .stdout
        .read_line(&mut resp)
        .await
        .map_err(|e| format!("uinput read: {e}"))?;
      if n == 0 {
        return Err("uinput helper exited".into());
      }
      let v: serde_json::Value =
        serde_json::from_str(resp.trim()).map_err(|e| format!("uinput response: {e}"))?;
      if let Some(err) = v.get("error").and_then(serde_json::Value::as_str) {
        return Err(err.to_owned());
      }
      Ok(())
    })
    .await
    .map_err(|_| "uinput helper timed out".to_string())?
  }

  async fn paste_text_wayland(&self, text: &str) -> Result<(), String> {
    let mut child = Command::new("wl-copy")
      .stdin(Stdio::piped())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .kill_on_drop(true)
      .spawn()
      .map_err(|e| format!("wl-copy: {e}"))?;
    if let Some(mut stdin) = child.stdin.take()
      && let Err(e) = stdin.write_all(text.as_bytes()).await
    {
      let _ = child.start_kill();
      let _ = child.wait().await;
      return Err(format!("wl-copy write: {e}"));
    }
    let status = match tokio::time::timeout(CMD_TIMEOUT, child.wait()).await {
      Ok(Ok(s)) => s,
      Ok(Err(e)) => {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err(format!("wl-copy wait: {e}"));
      }
      Err(_) => {
        let _ = child.start_kill();
        let _ = child.wait().await;
        return Err("wl-copy timed out".into());
      }
    };
    if !status.success() {
      return Err("wl-copy failed".into());
    }
    self
      .uinput_cmd(json!({
        "op": "key",
        "key": "v",
        "action": "press",
        "modifiers": ["ctrl"],
      }))
      .await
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

fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
  ImageReader::new(Cursor::new(data))
    .with_guessed_format()
    .ok()?
    .into_dimensions()
    .ok()
}

impl SurfaceBackend for LinuxBackend {
  fn list_targets(&self) -> BackendFuture<'_, Result<Vec<ScreenTarget>, String>> {
    Box::pin(async move {
      let mut out = Vec::new();
      if let Some(monitors) = Self::hypr_monitors().await {
        for m in monitors {
          let w = (m.width as f64 / m.scale).round().max(1.0) as u32;
          let h = (m.height as f64 / m.scale).round().max(1.0) as u32;
          let desc = m
            .description
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|d| format!("{} ({d})", m.name))
            .unwrap_or_else(|| m.name.clone());
          out.push(ScreenTarget {
            id: format!("display:{}", m.name),
            title: desc,
            kind: "display".into(),
            width: w,
            height: h,
            interactive: true,
          });
        }
      }
      if let Some(clients) = Self::hypr_clients().await {
        for c in clients {
          if !c.mapped || c.hidden || c.size[0] <= 0 || c.size[1] <= 0 {
            continue;
          }
          let title = if c.title.is_empty() {
            c.class.clone()
          } else if c.class.is_empty() {
            c.title.clone()
          } else {
            format!("{} — {} [ws {}]", c.title, c.class, c.workspace.name)
          };
          out.push(ScreenTarget {
            id: format!("window:{}", c.address),
            title,
            kind: "window".into(),
            width: c.size[0] as u32,
            height: c.size[1] as u32,
            interactive: true,
          });
        }
      }
      if out.is_empty() {
        let (width, height) = self.native_size();
        out.push(ScreenTarget {
          id: "display:default".into(),
          title: "Default display".into(),
          kind: "display".into(),
          width,
          height,
          interactive: true,
        });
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
      Self::ensure_shown(&target_id).await?;
      let geom = self.resolve_geometry(&target_id).await?;
      let (args, scale) = grim_args(&geom, max_width, quality);
      // Shrinking: a raw capture, shrunk and encoded here (grim's own
      // scaling is the slow part); at native size grim's JPEG is the fastest.
      let shrunk = if scale < 1.0 {
        let raw_args = grim_raw_args(&geom);
        let raw_refs: Vec<&str> = raw_args.iter().map(String::as_str).collect();
        match Self::run_cmd("grim", &raw_refs).await {
          Ok(ppm) => tokio::task::spawn_blocking(move || shrink_raw(ppm, max_width, quality))
            .await
            .ok()
            .flatten(),
          Err(_) => None,
        }
      } else {
        None
      };
      if let Some((data, ew, eh, sw, sh)) = shrunk {
        let (lw, lh) = if target_id == "display:default" && Self::hypr_monitors().await.is_none() {
          // No layout to ask: the screen is what the capture measured.
          *self.native.lock().expect("native size lock") = Some((sw, sh));
          (sw, sh)
        } else {
          (geom.w, geom.h)
        };
        return Ok(CapturedFrame {
          width: lw,
          height: lh,
          encoded_width: ew,
          encoded_height: eh,
          codec: ScreenCodec::Jpeg,
          data,
        });
      }
      let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
      let (data, scale) = match Self::run_cmd("grim", &arg_refs).await {
        Ok(bytes) => (bytes, scale),
        Err(grim_err) => {
          // X11 fallback via ImageMagick `import` (the whole screen,
          // unscaled): only for the whole screen, never in place of a
          // display's or a window's region.
          if geom.output.is_some() || geom.window_addr.is_some() {
            return Err(format!("screen capture of {target_id} failed: {grim_err}"));
          }
          let x_args = ["-window", "root", "jpeg:-"];
          let bytes = Self::run_cmd("import", &x_args)
            .await
            .map_err(|_| format!("screen capture failed ({grim_err}); install `grim` (Wayland) or ImageMagick `import` (X11)"))?;
          // Shrunk to max_width here (off the async workers); the scale
          // says the screen's size, as grim's would.
          tokio::task::spawn_blocking(move || shrink_encoded(bytes, max_width, quality))
            .await
            .map_err(|e| format!("capture task: {e}"))?
        }
      };
      let (ew, eh) = jpeg_dimensions(&data).unwrap_or((geom.w, geom.h));
      let (lw, lh) = if target_id == "display:default" && Self::hypr_monitors().await.is_none() {
        // No layout to ask: the screen is what the capture measured, and
        // input is normalised over that size from now on.
        let native = (
          ((ew as f64) / scale).round().max(1.0) as u32,
          ((eh as f64) / scale).round().max(1.0) as u32,
        );
        *self.native.lock().expect("native size lock") = Some(native);
        native
      } else {
        (geom.w, geom.h)
      };
      Ok(CapturedFrame {
        width: lw,
        height: lh,
        encoded_width: ew,
        encoded_height: eh,
        codec: ScreenCodec::Jpeg,
        data,
      })
    })
  }

  /// The raw grim capture, shrunk, with no JPEG between.
  fn capture_pixels(
    &self,
    target_id: &str,
    max_width: u32,
  ) -> BackendFuture<'_, Result<PixelFrame, String>> {
    let target_id = target_id.to_owned();
    Box::pin(async move {
      Self::ensure_shown(&target_id).await?;
      let geom = self.resolve_geometry(&target_id).await?;
      let args = grim_raw_args(&geom);
      let refs: Vec<&str> = args.iter().map(String::as_str).collect();
      let raw = match Self::run_cmd("grim", &refs).await {
        Ok(ppm) => tokio::task::spawn_blocking(move || {
          let src = parse_ppm(ppm)?;
          let (sw, sh) = src.dimensions();
          let (w, h) = shrunk_size(sw, sh, max_width);
          if (w, h) == (sw, sh) {
            return Some((src, sw, sh));
          }
          Some((downscale(&src, w, h), sw, sh))
        })
        .await
        .ok()
        .flatten(),
        Err(_) => None,
      };
      // No grim (X11), or a capture it could not give: the encoded capture
      // of the same target (which keeps its own fallbacks), decoded.
      let Some((img, sw, sh)) = raw else {
        let frame = self.capture(&target_id, max_width, 90).await?;
        return super::decode_frame(frame).await;
      };
      let (width, height) =
        if target_id == "display:default" && Self::hypr_monitors().await.is_none() {
          // No layout to ask: the screen is what the capture measured.
          *self.native.lock().expect("native size lock") = Some((sw, sh));
          (sw, sh)
        } else {
          (geom.w, geom.h)
        };
      Ok(PixelFrame { width, height, img })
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
      let geom = self.resolve_geometry(&target_id).await?;
      let has_hypr = Self::hypr_monitors().await.is_some();
      let bounds = self.desktop_bounds().await;

      // Focus Hyprland window before clicking or typing into it.
      if let Some(addr) = &geom.window_addr
        && !matches!(input, ScreenInput::Move { .. })
      {
        let target = format!("address:{addr}");
        let _ = Self::run_cmd("hyprctl", &["dispatch", "focuswindow", &target]).await;
      }

      let to_global = |lx: f64, ly: f64| map_point(&geom, bounds, lx, ly);

      let move_cursor = |gx: i32, gy: i32| async move {
        if has_hypr {
          let xs = gx.to_string();
          let ys = gy.to_string();
          let _ = Self::run_cmd("hyprctl", &["dispatch", "movecursor", &xs, &ys]).await;
        }
      };

      match input {
        ScreenInput::Move { x, y } => {
          let (gx, gy, nx, ny) = to_global(x, y);
          if has_hypr {
            move_cursor(gx, gy).await;
          } else {
            self
              .uinput_cmd(json!({"op": "move_abs", "nx": nx, "ny": ny}))
              .await?;
          }
        }
        ScreenInput::Button { x, y, button, down } => {
          let (gx, gy, nx, ny) = to_global(x, y);
          if has_hypr {
            move_cursor(gx, gy).await;
            self
              .uinput_cmd(json!({"op": "button", "button": button_name(button), "down": down}))
              .await?;
          } else {
            self
              .uinput_cmd(json!({"op": "button", "nx": nx, "ny": ny, "button": button_name(button), "down": down}))
              .await?;
          }
        }
        ScreenInput::Click {
          x,
          y,
          button,
          count,
        } => {
          let (gx, gy, nx, ny) = to_global(x, y);
          if has_hypr {
            move_cursor(gx, gy).await;
            self
              .uinput_cmd(
                json!({"op": "click", "button": button_name(button), "count": count.max(1)}),
              )
              .await?;
          } else {
            self
              .uinput_cmd(json!({"op": "click", "nx": nx, "ny": ny, "button": button_name(button), "count": count.max(1)}))
              .await?;
          }
        }
        ScreenInput::Scroll { x, y, dx, dy } => {
          let (gx, gy, nx, ny) = to_global(x, y);
          if has_hypr {
            move_cursor(gx, gy).await;
            self
              .uinput_cmd(json!({"op": "scroll", "dx": dx, "dy": dy}))
              .await?;
          } else {
            self
              .uinput_cmd(json!({"op": "scroll", "nx": nx, "ny": ny, "dx": dx, "dy": dy}))
              .await?;
          }
        }
        ScreenInput::Key {
          key,
          action,
          modifiers,
        } => {
          self
            .uinput_cmd(json!({
              "op": "key",
              "key": key,
              "action": key_action_name(action),
              "modifiers": modifiers,
            }))
            .await?;
        }
        ScreenInput::Text { text } => {
          if text.is_ascii() {
            self.uinput_cmd(json!({"op": "text", "text": text})).await?;
          } else {
            self.paste_text_wayland(&text).await?;
          }
        }
      }
      Ok(())
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const MONITORS: &str = r#"[{"id":0,"name":"DP-1","description":"d","x":0,"y":0,"width":3840,"height":2160,"scale":2.0,
    "activeWorkspace":{"id":1,"name":"1"},"specialWorkspace":{"id":-98,"name":"special:magic"}},
    {"id":1,"name":"DP-2","x":3840,"y":0,"width":1920,"height":1080,
    "activeWorkspace":{"id":3,"name":"3"},"specialWorkspace":{"id":0,"name":""}}]"#;

  fn client(ws_id: i64, ws: &str, hidden: bool) -> HyprClient {
    serde_json::from_str(&format!(
      r#"{{"address":"0xa","mapped":true,"hidden":{hidden},"at":[0,0],"size":[10,10],
      "workspace":{{"id":{ws_id},"name":"{ws}"}},"class":"c","title":"t"}}"#
    ))
    .unwrap()
  }

  #[test]
  fn window_shown_only_on_displayed_workspaces() {
    let m: Vec<HyprMonitor> = serde_json::from_str(MONITORS).unwrap();
    assert!(window_shown(&client(1, "1", false), &m).is_ok());
    assert!(window_shown(&client(3, "3", false), &m).is_ok());
    assert!(window_shown(&client(-98, "special:magic", false), &m).is_ok());
    let err = window_shown(&client(2, "2", false), &m).unwrap_err();
    assert!(err.contains("workspace 2") && err.contains("no display shows"));
    assert!(window_shown(&client(1, "1", true), &m).is_err());
    // an unshown special workspace (id 0 on its monitor) matches nothing
    assert!(window_shown(&client(0, "special:x", false), &m).is_err());
    // older JSON without the workspace fields still parses
    let old: Vec<HyprMonitor> =
      serde_json::from_str(r#"[{"name":"A","x":0,"y":0,"width":1,"height":1}]"#).unwrap();
    assert!(window_shown(&client(1, "1", false), &old).is_err());
  }

  /// A window target (a nested gamescope's frame, as on a two-4K-display
  /// Hyprland desktop, 2026-12-04): captured at its logical size whatever
  /// the image's, and a point read off the image, scaled back by logical /
  /// image width, is clicked at the window's own pixel. What gamescope
  /// draws inside (a smaller app window, scaled and offset) does not enter:
  /// the frame's pixels are the coordinates, gamescope maps them inside.
  #[test]
  fn a_window_target_captures_and_acts_in_the_same_logical_pixels() {
    let geom = Geometry {
      x: 1926,
      y: 68,
      w: 1906,
      h: 2084,
      output: None,
      window_addr: Some("0x55c32ab59e50".into()),
    };
    let bounds = (0, 0, 7680, 2160);
    let (args, scale) = grim_args(&geom, 1440, 72);
    assert!(
      args.windows(2).any(|a| a == ["-g", "1926,68 1906x2084"]),
      "{args:?}"
    );
    assert!(args.windows(2).any(|a| a == ["-s", "0.756"]), "{args:?}");
    assert_eq!(scale, 0.756);
    // The image grim makes is ~1441 px wide; the capture says 1906x2084
    // logical. A button at image pixel (825, 1547) is logical
    // (825 * 1906 / 1441, ...) ≈ (1091, 2046): clicked at the window's
    // (1091, 2046), the global (3017, 2114).
    let image_w = (1906.0 * scale).round();
    let lx = 825.0 * 1906.0 / image_w;
    let ly = 1547.0 * 1906.0 / image_w;
    let (gx, gy, nx, ny) = map_point(&geom, bounds, lx, ly);
    assert_eq!(
      (gx - geom.x, gy - geom.y),
      (lx.round() as i32, ly.round() as i32)
    );
    assert_eq!((gx, gy), (1926 + 1091, 68 + 2046));
    assert!((nx - gx as f64 / 7680.0).abs() < 1e-9 && (ny - gy as f64 / 2160.0).abs() < 1e-9);
    // The window's corners are its own, not the display's.
    assert_eq!(map_point(&geom, bounds, 0.0, 0.0).0, 1926);
    assert_eq!(map_point(&geom, bounds, 1906.0, 2084.0).1, 68 + 2084);
    // Small enough: no scale asked, the image is the logical size.
    let (args, scale) = grim_args(&geom, 3840, 72);
    assert!(
      !args.contains(&"-s".to_string()) && scale == 1.0,
      "{args:?}"
    );
  }

  /// A shrinking capture is a raw grim capture of the same region, read
  /// and shrunk here: each output pixel the mean of those it covers.
  #[test]
  fn a_raw_capture_is_parsed_and_shrunk_by_averaging() {
    let geom = Geometry {
      x: 3840,
      y: 0,
      w: 3840,
      h: 2160,
      output: None,
      window_addr: Some("0x1".into()),
    };
    assert_eq!(
      grim_raw_args(&geom),
      ["-t", "ppm", "-g", "3840,0 3840x2160", "-"]
    );
    // A 6x4 image: left half black, right half white; a comment in the header.
    let mut ppm = b"P6\n# grim\n6 4\n255\n".to_vec();
    for _y in 0..4 {
      for x in 0..6 {
        let v = if x < 3 { 0 } else { 255 };
        ppm.extend([v, v, v]);
      }
    }
    let img = parse_ppm(ppm.clone()).expect("ppm");
    assert_eq!(img.dimensions(), (6, 4));
    assert_eq!(img.get_pixel(4, 2).0, [255, 255, 255]);
    assert!(
      parse_ppm(ppm[..ppm.len() - 1].to_vec()).is_none(),
      "short body"
    );
    assert!(
      parse_ppm(b"P5\n1 1\n255\n\0".to_vec()).is_none(),
      "greyscale"
    );
    assert!(
      parse_ppm(b"P6\n1 1\n65535\n\0\0\0\0\0\0".to_vec()).is_none(),
      "16-bit"
    );
    assert!(
      parse_ppm(b"P6\n0 4\n255\n".to_vec()).is_none(),
      "zero width"
    );
    assert!(
      parse_ppm(b"P6\n4 0\n255\n".to_vec()).is_none(),
      "zero height"
    );
    assert!(
      parse_ppm(b"P6\n100000 100000\n255\n\0".to_vec()).is_none(),
      "oversized"
    );
    assert!(parse_ppm(b"P6\n4294967295 3\n255\n".to_vec()).is_none());
    assert!(parse_ppm(b"P6 1".to_vec()).is_none(), "truncated header");
    // One separator byte after 255: the pixels may start with whitespace
    // bytes (a 10, a 32), and comments sit between header fields.
    let ws = parse_ppm(b"P6 #c\r\n2 # two\n1\n255\n\n \t\r\x0b\x0c".to_vec()).expect("ws");
    assert_eq!(ws.as_raw(), &[10, 32, 9, 13, 11, 12]);
    // A CRLF after 255 is not one separator: the LF is a pixel's, the body
    // one byte longer than the pixels (the extra one ignored).
    let crlf = parse_ppm(b"P6\n1 1\n255\r\n\x01\x02\x03".to_vec()).expect("crlf");
    assert_eq!(crlf.as_raw(), &[10, 1, 2]);
    // 6 -> 2 wide: each output pixel averages 3 columns (all black, all
    // white); 6 -> 4: the middle columns mix.
    let half = downscale(&img, 2, 2);
    assert_eq!(half.get_pixel(0, 0).0, [0, 0, 0]);
    assert_eq!(half.get_pixel(1, 1).0, [255, 255, 255]);
    let four = downscale(&img, 4, 2);
    assert_eq!(four.get_pixel(0, 0).0, [0; 3]);
    assert_eq!(four.get_pixel(3, 0).0, [255; 3]);
    // The full path: shrunk to the width asked, the height in proportion.
    let (jpeg, w, h, sw, sh) = shrink_raw(ppm, 3, 72).expect("shrink");
    assert_eq!((w, h, sw, sh), (3, 2, 6, 4));
    assert_eq!(jpeg_dimensions(&jpeg), Some((3, 2)));
    // An encoded capture (ImageMagick's import) shrunk the same way, its
    // scale giving the screen's size back; one already small, or not an
    // image, as it is.
    let wide = super::super::encode_jpeg(&image::RgbImage::new(1600, 900), 72).unwrap();
    let (small, scale) = shrink_encoded(wide, 800, 72);
    assert_eq!(jpeg_dimensions(&small), Some((800, 450)));
    assert_eq!(scale, 0.5);
    assert_eq!(
      shrink_encoded(b"no".to_vec(), 800, 72),
      (b"no".to_vec(), 1.0)
    );
    let narrow = super::super::encode_jpeg(&image::RgbImage::new(600, 300), 72).unwrap();
    assert_eq!(shrink_encoded(narrow.clone(), 800, 72), (narrow, 1.0));
    // Sizes never zero, nor larger than the source.
    assert_eq!(shrunk_size(3840, 2160, 1440), (1440, 810));
    assert_eq!(shrunk_size(3840, 1, 1440), (1440, 1));
    assert_eq!(shrunk_size(100, 50, 1440), (100, 50));
    assert_eq!(shrunk_size(100, 50, 0), (100, 50));
    assert_eq!(
      downscale(&image::RgbImage::new(0, 0), 4, 4).dimensions(),
      (0, 0)
    );
    assert_eq!(downscale(&img, 0, 0).dimensions(), (1, 1));
    // A bright, tall source: sums past u32 per output pixel are fine.
    let tall = image::RgbImage::from_pixel(2, 16_384, image::Rgb([255; 3]));
    assert_eq!(downscale(&tall, 1, 1).get_pixel(0, 0).0, [255; 3]);
  }

  /// Without Hyprland the screen's size is measured by the capture (the
  /// image size over the scale asked), and input is normalised over it: a
  /// 1280x720 screen captured at 0.75 still clicks where its image says.
  #[test]
  fn without_a_layout_input_is_normalised_over_the_measured_screen() {
    let b = LinuxBackend::new();
    assert_eq!(b.native_size(), (1920, 1080));
    *b.native.lock().unwrap() = Some((1280, 720));
    let geom = Geometry {
      x: 0,
      y: 0,
      w: 1280,
      h: 720,
      output: None,
      window_addr: None,
    };
    let (_, _, nx, ny) = map_point(&geom, (0, 0, 1280, 720), 640.0, 180.0);
    assert_eq!((nx, ny), (0.5, 0.25));
  }

  #[tokio::test]
  async fn uinput_helper_never_replays_failed_input() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("uinput.log");
    let script = format!(
      r#"
import json, sys
print(json.dumps({{"ready": True}}), flush=True)
for line in sys.stdin:
  with open({:?}, "a") as f:
    f.write(line)
  sys.exit(1)
"#,
      log.to_string_lossy()
    );
    let slot = Mutex::new(None);
    let err =
      LinuxBackend::uinput_cmd_with(&slot, json!({"op": "text", "text": "secret"}), || async {
        let mut child = Command::new("python3")
          .args(["-u", "-c", &script])
          .stdin(Stdio::piped())
          .stdout(Stdio::piped())
          .stderr(Stdio::piped())
          .kill_on_drop(true)
          .spawn()
          .map_err(|e| e.to_string())?;
        let stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        stdout.read_line(&mut ready).await.unwrap();
        Ok(UinputProc {
          child,
          stdin,
          stdout,
        })
      })
      .await
      .unwrap_err();
    assert!(!err.is_empty());
    assert!(slot.lock().await.is_none(), "failed helper must be dropped");
    let logged = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
      logged.lines().count(),
      1,
      "uinput input command must never be replayed after an error"
    );
  }
}
