//! Hardware buttons and keyboard keys, as HID usages.
//!
//! The tables are adapted from idevice v0.1.68, `tools/src/hid.rs`, and
//! Derrors/iphone-control, `crates/ictl-device/src/hid.rs`. Both are MIT: see
//! NOTICE.md.

pub(crate) const LEFT_SHIFT: u64 = 0xE1;

/// The phone's own buttons. Not the side button: it locks the phone, and
/// nothing here unlocks one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
  Home,
  VolumeUp,
  VolumeDown,
}

impl Button {
  pub const NAMES: [&str; 3] = ["home", "volume_up", "volume_down"];

  pub fn parse(name: &str) -> Option<Self> {
    Some(match name {
      "home" => Self::Home,
      "volume_up" => Self::VolumeUp,
      "volume_down" => Self::VolumeDown,
      _ => return None,
    })
  }

  /// On the Consumer page.
  pub(crate) fn usage(self) -> u64 {
    match self {
      Self::Home => 0x40,
      Self::VolumeUp => 0xE9,
      Self::VolumeDown => 0xEA,
    }
  }
}

/// The keyboard's keys that are not text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
  Return,
  Backspace,
  Tab,
  Escape,
}

impl Key {
  pub const NAMES: [&str; 4] = ["return", "backspace", "tab", "escape"];

  pub fn parse(name: &str) -> Option<Self> {
    Some(match name {
      "return" => Self::Return,
      "backspace" => Self::Backspace,
      "tab" => Self::Tab,
      "escape" => Self::Escape,
      _ => return None,
    })
  }

  pub(crate) fn usage(self) -> u64 {
    match self {
      Self::Return => 0x28,
      Self::Escape => 0x29,
      Self::Backspace => 0x2A,
      Self::Tab => 0x2B,
    }
  }
}

/// The key of a printable ASCII character on a US keyboard, and whether it
/// takes Shift.
pub(crate) fn key_of(c: char) -> Option<(u64, bool)> {
  const DIGITS: &str = "1234567890";
  const SHIFTED: &str = "!@#$%^&*()";
  const PLAIN: &str = "-=[]\\;'`,./";
  const PLAIN_SHIFTED: &str = "_+{}|:\"~<>?";
  const PLAIN_USAGES: [u64; 11] = [
    0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38,
  ];
  match c {
    'a'..='z' => return Some((0x04 + u64::from(c as u8 - b'a'), false)),
    'A'..='Z' => return Some((0x04 + u64::from(c as u8 - b'A'), true)),
    ' ' => return Some((0x2C, false)),
    _ => {}
  }
  for (set, shift) in [(DIGITS, false), (SHIFTED, true)] {
    if let Some(i) = set.find(c) {
      return Some((0x1E + i as u64, shift));
    }
  }
  for (set, shift) in [(PLAIN, false), (PLAIN_SHIFTED, true)] {
    if let Some(i) = set.find(c) {
      return Some((PLAIN_USAGES[i], shift));
    }
  }
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn every_printable_ascii_character_has_a_key_and_nothing_else_does() {
    let mut keys = std::collections::HashSet::new();
    for c in ' '..='~' {
      let key = key_of(c).unwrap_or_else(|| panic!("{c:?} has no key"));
      assert!(keys.insert(key), "{c:?} shares a key");
    }
    assert_eq!(key_of('a'), Some((0x04, false)));
    assert_eq!(key_of('0'), Some((0x27, false)));
    assert_eq!(key_of(')'), Some((0x27, true)));
    assert_eq!(key_of('?'), Some((0x38, true)));
    for c in ['\n', '\t', 'é', '日'] {
      assert_eq!(key_of(c), None);
    }
  }
}
