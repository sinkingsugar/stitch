//! Captures compared: whether the screen is still the one an action was
//! aimed at.

use std::io::Cursor;

use image::RgbImage;
use image::imageops::{self, FilterType};

use crate::{Point, Result};

/// The height captures are compared at, and the one they are shown at.
const COMPARED: u32 = 874;
const SHOWN: u32 = 1568;

/// The status bar (clock, signal, battery) changes by itself.
pub(crate) const STATUS_BAR: f64 = 0.065;
/// Notification banners show above this.
pub(crate) const BANNER: f64 = 0.2;

/// A channel differing by no more than this is the same colour.
const TOLERANCE: u8 = 16;
/// The part of the screen below the banners that may differ.
const ELSEWHERE: f64 = 0.05;
/// The same with no finger to look under: typing goes where the cursor is,
/// which a small change may have moved.
const UNAIMED: f64 = 0.005;
/// The part of the band where banners show that may differ.
const TOP: f64 = 0.05;
/// The part of what is under the finger that may differ, and how far around
/// it that goes, as a fraction of the width.
const UNDER: f64 = 0.02;
const REACH: f64 = 0.07;

/// A decoded capture.
pub(crate) struct Screen {
  small: RgbImage,
}

/// How a screen compares with the one an action was aimed at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Now {
  Same,
  /// Only the band where banners show changed.
  Top,
  /// Another screen, or something else where the finger would go: how much
  /// of the screen changed.
  Other(f64),
}

/// A capture as the agent sees it.
pub(crate) struct Shown {
  pub jpeg: Vec<u8>,
  pub width: u32,
  pub height: u32,
}

/// Decodes a PNG capture: what is compared, and what is shown.
pub(crate) fn decode(png: &[u8]) -> Result<(Screen, Shown)> {
  let bad = |e: image::ImageError| format!("the phone's screenshot cannot be read: {e}");
  let full = image::load_from_memory_with_format(png, image::ImageFormat::Png)
    .map_err(bad)?
    .into_rgb8();
  let (w, h) = full.dimensions();
  if w == 0 || h == 0 {
    return Err("the phone's screenshot is empty".into());
  }
  let at = |height: u32| {
    let height = height.min(h);
    let width = (u64::from(w) * u64::from(height)).div_ceil(u64::from(h)) as u32;
    (width.max(1), height)
  };
  let (sw, sh) = at(COMPARED);
  let small = imageops::thumbnail(&full, sw, sh);
  let (width, height) = at(SHOWN);
  let shown = if (width, height) == (w, h) {
    full
  } else {
    imageops::resize(&full, width, height, FilterType::Triangle)
  };
  let mut jpeg = Cursor::new(Vec::new());
  image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
    .encode_image(&shown)
    .map_err(bad)?;
  Ok((
    Screen { small },
    Shown {
      jpeg: jpeg.into_inner(),
      width,
      height,
    },
  ))
}

impl Screen {
  /// Held sideways: touches are placed on the upright screen, so a point
  /// read off this image would land elsewhere.
  pub fn sideways(&self) -> bool {
    self.small.width() > self.small.height()
  }

  /// The part of the pixels that differ from `other`'s, of those `take`s
  /// (by their fractions of the width and height); all when the shapes
  /// differ.
  fn differs(&self, other: &Screen, take: impl Fn(f64, f64) -> bool) -> f64 {
    let (w, h) = self.small.dimensions();
    if other.small.dimensions() != (w, h) {
      return 1.0;
    }
    let (mut seen, mut changed) = (0u32, 0u32);
    for ((x, y, a), b) in self.small.enumerate_pixels().zip(other.small.pixels()) {
      if !take(
        (f64::from(x) + 0.5) / f64::from(w),
        (f64::from(y) + 0.5) / f64::from(h),
      ) {
        continue;
      }
      seen += 1;
      let far = a.0.iter().zip(b.0).any(|(a, b)| a.abs_diff(b) > TOLERANCE);
      changed += u32::from(far);
    }
    f64::from(changed) / f64::from(seen.max(1))
  }

  /// `now` against this capture, for an action on `points` (none: the
  /// screen as a whole).
  pub fn compare(&self, now: &Screen, points: &[Point]) -> Now {
    let all = self.differs(now, |_, y| y >= STATUS_BAR);
    let may = if points.is_empty() {
      UNAIMED
    } else {
      ELSEWHERE
    };
    if self.differs(now, |_, y| y >= BANNER) > may {
      return Now::Other(all);
    }
    let ratio = f64::from(self.small.width()) / f64::from(self.small.height());
    // A banner that reaches into the box of a point below is the band's.
    let under = |p: &Point| {
      let from = if p.y < BANNER { STATUS_BAR } else { BANNER };
      self.differs(now, |x, y| {
        (x - p.x).abs() <= REACH && (y - p.y).abs() <= REACH * ratio && y >= from
      }) > UNDER
    };
    // What changed under a point in the band may be a banner, which goes.
    let (above, below): (Vec<&Point>, Vec<&Point>) = points.iter().partition(|p| p.y < BANNER);
    if below.into_iter().any(under) {
      return Now::Other(all);
    }
    let top = self.differs(now, |_, y| (STATUS_BAR..BANNER).contains(&y)) > TOP;
    if top || above.into_iter().any(under) {
      return Now::Top;
    }
    Now::Same
  }
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;

  /// A 402x874 screen, as PNG.
  pub(crate) fn png(paint: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    sized(402, 874, paint)
  }

  pub(crate) fn sized(w: u32, h: u32, paint: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let img = RgbImage::from_fn(w, h, |x, y| image::Rgb(paint(x, y)));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
  }

  fn screen(paint: impl Fn(u32, u32) -> [u8; 3]) -> Screen {
    decode(&png(paint)).unwrap().0
  }

  const KEY: Point = Point { x: 0.5, y: 0.6 };

  #[test]
  fn the_status_bar_and_a_small_change_elsewhere_are_the_same_screen() {
    let was = screen(|_, _| [10; 3]);
    let now = screen(|x, y| match y {
      0..50 => [255; 3],
      // A number that changed, away from the finger.
      300..320 if x > 200 => [255; 3],
      _ => [14; 3],
    });
    assert_eq!(was.compare(&now, &[KEY]), Now::Same);
  }

  #[test]
  fn a_banner_is_told_from_another_screen() {
    let was = screen(|_, _| [10; 3]);
    let banner = |x: u32, y: u32| (10..390).contains(&x) && (60..140).contains(&y);
    let now = screen(|x, y| if banner(x, y) { [90; 3] } else { [10; 3] });
    assert_eq!(was.compare(&now, &[KEY]), Now::Top);
    let up = Point { x: 0.9, y: 0.1 };
    assert_eq!(was.compare(&now, &[up]), Now::Top);
    let near = Point { x: 0.5, y: 0.21 };
    let low = |x: u32, y: u32| (10..390).contains(&x) && (60..174).contains(&y);
    let now = screen(|x, y| if low(x, y) { [90; 3] } else { [10; 3] });
    assert_eq!(was.compare(&now, &[near]), Now::Top);
    let other = screen(|_, y| if y % 4 == 0 { [200; 3] } else { [10; 3] });
    assert!(matches!(was.compare(&other, &[KEY]), Now::Other(p) if p > 0.2));
  }

  #[test]
  fn what_is_under_the_finger_counts_however_small() {
    let was = screen(|_, _| [10; 3]);
    let button = |x: u32, y: u32| (190..212).contains(&x) && (515..535).contains(&y);
    let now = screen(|x, y| if button(x, y) { [200; 3] } else { [10; 3] });
    assert!(matches!(was.compare(&now, &[KEY]), Now::Other(p) if p < 0.01));
    assert_eq!(was.compare(&now, &[]), Now::Same);
    // Typing is stricter about the whole.
    let line = screen(|_, y| {
      if (300..310).contains(&y) {
        [200; 3]
      } else {
        [10; 3]
      }
    });
    assert_eq!(was.compare(&line, &[KEY]), Now::Same);
    assert!(matches!(was.compare(&line, &[]), Now::Other(_)));
  }

  #[test]
  fn a_turned_phone_is_another_screen_and_sideways() {
    let was = screen(|_, _| [10; 3]);
    let now = decode(&sized(874, 402, |_, _| [10; 3])).unwrap().0;
    assert_eq!(was.compare(&now, &[]), Now::Other(1.0));
    assert!(now.sideways() && !was.sideways());
  }

  #[test]
  fn a_capture_is_shown_no_taller_than_models_take() {
    let (_, shown) = decode(&sized(1206, 2622, |_, _| [10; 3])).unwrap();
    assert_eq!((shown.width, shown.height), (722, 1568));
    assert!(decode(b"not a png").is_err());
  }
}
