//! Telling whether a desktop target's pixels changed between two captures,
//! for `desktop_capture`'s and `desktop_act`'s `wait_change_ms`: an agent
//! waits for a slow UI to move instead of sleeping a guessed time.
//!
//! A capture is reduced to a fingerprint: the hash of its encoded bytes (the
//! same pixels encode to the same bytes, so an unchanged screen is found
//! without decoding) and a small thumbnail, compared pixel by pixel with
//! a tolerance so the encoder's noise is not a change. A frame that cannot be
//! decoded is compared by its hash alone.

use std::io::Cursor;

use image::ImageReader;

/// The thumbnail's width (its height keeps the frame's aspect).
const THUMB_W: u32 = 192;
/// A thumbnail pixel differs when one of its channels moved further.
const PIXEL_TOLERANCE: u8 = 24;

#[derive(Clone, Debug)]
pub(crate) struct Fingerprint {
  hash: [u8; 32],
  thumb: Option<(u32, u32, Vec<u8>)>,
}

impl Fingerprint {
  pub(crate) fn of(data: &[u8]) -> Self {
    let hash = *blake3::hash(data).as_bytes();
    let thumb = ImageReader::new(Cursor::new(data))
      .with_guessed_format()
      .ok()
      .and_then(|r| r.decode().ok())
      .map(|img| {
        let w = THUMB_W.min(img.width()).max(1);
        let h = ((img.height() as u64 * w as u64) / img.width().max(1) as u64).max(1) as u32;
        let g = img
          .resize_exact(w, h, image::imageops::FilterType::Triangle)
          .to_rgb8();
        (w, h, g.into_raw())
      });
    Self { hash, thumb }
  }

  /// The fingerprint of pixels (a capture that was never encoded): it
  /// compares with an encoded capture's by thumbnail.
  pub(crate) fn of_image(img: &image::RgbImage) -> Self {
    let hash = *blake3::hash(img.as_raw()).as_bytes();
    let w = THUMB_W.min(img.width()).max(1);
    let h = ((img.height() as u64 * w as u64) / img.width().max(1) as u64).max(1) as u32;
    let g = image::imageops::resize(img, w, h, image::imageops::FilterType::Triangle);
    Self {
      hash,
      thumb: Some((w, h, g.into_raw())),
    }
  }

  /// Where `img` differs from this fingerprint, on its thumbnail's grid
  /// (none without a thumbnail: nothing is known of where).
  pub(crate) fn changed_mask(&self, img: &image::RgbImage) -> Option<super::expose::ChangeMask> {
    let (w, h, thumb) = self.thumb.as_ref()?;
    let g = image::imageops::resize(img, *w, *h, image::imageops::FilterType::Triangle);
    let bits = thumb
      .as_chunks::<3>()
      .0
      .iter()
      .zip(g.as_raw().as_chunks::<3>().0)
      .map(|(p, q)| {
        p.iter()
          .zip(q)
          .any(|(x, y)| x.abs_diff(*y) > PIXEL_TOLERANCE)
      })
      .collect();
    Some(super::expose::ChangeMask { w: *w, h: *h, bits })
  }

  /// Whether `other` shows something else than `self`: more than one pixel
  /// in 2,000 of the thumbnail (at least 2) moved past the tolerance; a
  /// thumbnail of another size (the target resized) is a change.
  pub(crate) fn differs(&self, other: &Fingerprint) -> bool {
    if self.hash == other.hash {
      return false;
    }
    match (&self.thumb, &other.thumb) {
      (Some((aw, ah, a)), Some((bw, bh, b))) => {
        if (aw, ah) != (bw, bh) {
          return true;
        }
        let moved = a
          .as_chunks::<3>()
          .0
          .iter()
          .zip(b.as_chunks::<3>().0)
          .filter(|(p, q)| {
            p.iter()
              .zip(q.iter())
              .any(|(x, y)| x.abs_diff(*y) > PIXEL_TOLERANCE)
          })
          .count();
        moved >= (a.len() / 3 / 2000).max(2)
      }
      _ => true,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use image::{ImageBuffer, Rgb};

  fn jpeg(f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let img = ImageBuffer::from_fn(640, 400, |x, y| Rgb(f(x, y)));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
      .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
      .unwrap();
    out
  }

  #[test]
  fn the_same_screen_is_not_a_change_and_a_new_page_is() {
    let page = |x: u32, y: u32| {
      if (100..300).contains(&x) && (50..90).contains(&y) {
        [20, 20, 200]
      } else {
        [240, 240, 240]
      }
    };
    let a = Fingerprint::of(&jpeg(page));
    let again = Fingerprint::of(&jpeg(page));
    assert!(!a.differs(&again));
    // A button's colour changing (a hover, a press) is a change.
    let pressed = Fingerprint::of(&jpeg(|x, y| {
      if (100..300).contains(&x) && (50..90).contains(&y) {
        [200, 20, 20]
      } else {
        [240, 240, 240]
      }
    }));
    assert!(a.differs(&pressed));
    // Slight noise everywhere (another encoding of almost the same pixels) is not.
    let noisy = Fingerprint::of(&jpeg(|x, y| {
      let [r, g, b] = page(x, y);
      let n = ((x * 7 + y * 13) % 5) as u8;
      [
        r.saturating_sub(n),
        g.saturating_sub(n),
        b.saturating_sub(n),
      ]
    }));
    assert!(!a.differs(&noisy));
    // Undecodable bytes: by hash.
    let x = Fingerprint::of(b"abc");
    assert!(!x.differs(&Fingerprint::of(b"abc")));
    assert!(x.differs(&Fingerprint::of(b"abd")));
  }
}
