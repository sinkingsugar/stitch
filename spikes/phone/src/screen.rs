//! Comparing captures: whether the screen is still the one a tap was meant
//! for, and whether the tap changed it.

use std::io::Cursor;

use crate::device::Result;

/// Left out at the top: the status bar (clock, signal, battery) changes by
/// itself.
const STATUS_BAR: f64 = 0.065;
/// A channel differing by less than this is the same colour.
const TOLERANCE: u8 = 12;
/// At most this fraction of pixels may differ for the screen to be the same.
pub const SAME: f64 = 0.002;

struct Pixels {
  width: usize,
  height: usize,
  channels: usize,
  data: Vec<u8>,
}

fn decode(png: &[u8]) -> Result<Pixels> {
  let mut decoder = png::Decoder::new(Cursor::new(png));
  decoder.set_transformations(png::Transformations::normalize_to_color8());
  let mut reader = decoder.read_info()?;
  let mut data = vec![
    0;
    reader
      .output_buffer_size()
      .ok_or("the image is too large")?
  ];
  let info = reader.next_frame(&mut data)?;
  data.truncate(info.buffer_size());
  Ok(Pixels {
    width: info.width as usize,
    height: info.height as usize,
    channels: info.color_type.samples(),
    data,
  })
}

/// The fraction of pixels that differ below the status bar; 1 when the two
/// do not have the same shape (the phone was turned).
pub fn difference(a: &[u8], b: &[u8]) -> Result<f64> {
  let (a, b) = (decode(a)?, decode(b)?);
  if (a.width, a.height, a.channels) != (b.width, b.height, b.channels) {
    return Ok(1.0);
  }
  let skip = (a.height as f64 * STATUS_BAR) as usize * a.width * a.channels;
  let (a_px, b_px) = (&a.data[skip..], &b.data[skip..]);
  let changed = a_px
    .chunks_exact(a.channels)
    .zip(b_px.chunks_exact(a.channels))
    .filter(|(p, q)| p.iter().zip(*q).any(|(x, y)| x.abs_diff(*y) > TOLERANCE))
    .count();
  Ok(changed as f64 / (a_px.len() / a.channels) as f64)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn image(paint: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, 100, 200);
    encoder.set_color(png::ColorType::Rgb);
    let mut writer = encoder.write_header().unwrap();
    let data: Vec<u8> = (0..200)
      .flat_map(|y| (0..100).map(move |x| (x, y)))
      .flat_map(|(x, y)| paint(x, y))
      .collect();
    writer.write_image_data(&data).unwrap();
    writer.finish().unwrap();
    out
  }

  #[test]
  fn the_status_bar_and_noise_do_not_count() {
    let a = image(|_, _| [10, 10, 10]);
    let b = image(|_, y| if y < 10 { [255; 3] } else { [15, 10, 10] });
    assert_eq!(difference(&a, &b).unwrap(), 0.0);
  }

  #[test]
  fn another_screen_is_not_the_same() {
    let a = image(|_, _| [10, 10, 10]);
    let menu = image(|x, y| {
      if x > 50 && (20..60).contains(&y) {
        [90; 3]
      } else {
        [10; 3]
      }
    });
    assert!(difference(&a, &menu).unwrap() > SAME);
    assert_eq!(difference(&a, &a).unwrap(), 0.0);
  }
}
