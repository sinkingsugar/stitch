//! The user's own iPhone, seen and driven over USB with nothing installed on
//! it (design §2.37): iOS 27 or later, paired, in Developer Mode, with Apple's
//! developer image.
//!
//! [`Engine`] is what the node's `phone` tools call: one session per phone,
//! its operations one at a time, and the rules that keep a tap from landing
//! on something nobody looked at. How the phone is reached is behind
//! [`Backend`] and [`Link`]; [`usb::Usb`] is the real one.
//!
//! Empty on iOS and visionOS.
#![cfg(not(any(target_os = "ios", target_os = "visionos")))]

mod engine;
mod keys;
mod screen;
mod state;
mod stream;
pub mod usb;

use std::future::Future;
use std::pin::Pin;

pub use engine::{Acted, Engine, Given, Listed, Planned, Run, Shot, Who};
pub use keys::{Button, Key};

pub type Result<T> = std::result::Result<T, String>;
pub type Fut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Writes down that a display stream is about to start (true), or that it
/// surely stopped (false).
pub type Mark<'a> = &'a (dyn Fn(bool) -> Result<()> + Sync);

/// Whether to go on with an input.
pub type Go<'a> = &'a (dyn Fn() -> bool + Sync);

/// The oldest iOS whose developer services take touches.
pub const MIN_IOS: u32 = 27;

/// A point as fractions (0 to 1) of the screen held upright, from its top
/// left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
  pub x: f64,
  pub y: f64,
}

/// One input, as a [`Link`] delivers it.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
  Tap(Point),
  /// Held this many milliseconds.
  LongPress(Point, u64),
  /// From, to, in this many milliseconds.
  Swipe(Point, Point, u64),
  /// Printable ASCII, typed as a US hardware keyboard's.
  Text(String),
  Key(Key),
  Button(Button),
  /// Opens an app by its bundle identifier.
  Launch(String),
}

/// A phone on USB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
  pub udid: String,
}

/// An installed app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
  pub name: String,
  pub bundle: String,
}

/// One thing a phone needs, and whether it is there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
  pub what: &'static str,
  pub good: bool,
  pub said: String,
  /// What the user does about it, when it is not good.
  pub fix: Option<String>,
}

/// How phones are found and reached.
pub trait Backend: Send + Sync {
  fn list(&self) -> Fut<'_, Result<Vec<Found>>>;
  /// What the phone needs, in the order to put it right; it stops at what
  /// the rest depends on. Changes nothing.
  fn check<'a>(&'a self, udid: &'a str) -> Fut<'a, Vec<Check>>;
  /// Opens a session. `stream_left`: one opened before may have left its
  /// display stream running on the phone, which this one stops.
  fn open<'a>(&'a self, udid: &'a str, stream_left: bool) -> Fut<'a, Result<Box<dyn Link>>>;
}

/// An open session with a phone.
pub trait Link: Send {
  fn locked(&mut self) -> Fut<'_, Result<bool>>;
  /// The screen, as PNG.
  fn screenshot(&mut self) -> Fut<'_, Result<Vec<u8>>>;
  /// Opens what `input` goes through, so that sending it is quick. Sends
  /// nothing: safe to repeat. Asked before every input: a connection that was
  /// left unused may be dead, which sending over it would show too late.
  ///
  /// It calls `streaming(true)` just before it starts a display stream, which goes
  /// on on the phone when the link is lost; and starts none when that fails.
  fn ready<'a>(&'a mut self, input: &'a Input, streaming: Mark<'a>) -> Fut<'a, Result<()>>;
  /// Sends `input`, once. `Ok` says that it was sent, not that it landed; an
  /// error does not say that it was not. A long one stops at the next whole
  /// key when `go` says no.
  fn send<'a>(&'a mut self, input: &'a Input, go: Go<'a>) -> Fut<'a, Result<()>>;
  fn apps(&mut self) -> Fut<'_, Result<Vec<App>>>;
  /// Ends it. An error when its display stream may still run on the phone.
  fn close(self: Box<Self>) -> Fut<'static, Result<()>>;
}
