//! Comparing captures: whether the screen is still the one a tap was meant
//! for, and whether the tap changed it.

use std::io::Cursor;

use crate::device::Result;

/// Left out at the top: the status bar (clock, signal, battery) changes by
/// itself.
pub const STATUS_BAR: f64 = 0.065;
/// A channel differing by less than this is the same colour.
const TOLERANCE: u8 = 12;
/// At most this fraction of pixels may differ for the screen to be the same.
pub const SAME: f64 = 0.002;

pub struct Screen {
  width: usize,
  height: usize,
  channels: usize,
  data: Vec<u8>,
}

impl Screen {
  pub fn decode(png: &[u8]) -> Result<Self> {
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
    Ok(Self {
      width: info.width as usize,
      height: info.height as usize,
      channels: info.color_type.samples(),
      data,
    })
  }
}

/// Everything but the status bar.
pub fn below_status_bar(y: f64) -> bool {
  y >= STATUS_BAR
}

/// The fraction of pixels that differ, of those in the rows `rows` takes (by
/// their fraction of the height); 1 when the two do not have the same shape
/// (the phone was turned).
pub fn difference(a: &Screen, b: &Screen, rows: impl Fn(f64) -> bool) -> f64 {
  if (a.width, a.height, a.channels) != (b.width, b.height, b.channels) {
    return 1.0;
  }
  let (mut seen, mut changed) = (0usize, 0usize);
  let line = a.width * a.channels;
  let lines = a.data.chunks_exact(line).zip(b.data.chunks_exact(line));
  for (y, (p, q)) in lines.enumerate() {
    if !rows(y as f64 / a.height as f64) {
      continue;
    }
    seen += a.width;
    changed += p
      .chunks_exact(a.channels)
      .zip(q.chunks_exact(a.channels))
      .filter(|(p, q)| p.iter().zip(*q).any(|(x, y)| x.abs_diff(*y) > TOLERANCE))
      .count();
  }
  changed as f64 / seen.max(1) as f64
}

#[cfg(test)]
mod tests {
  use super::*;

  fn image(paint: impl Fn(usize, usize) -> [u8; 3]) -> Screen {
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
    Screen::decode(&out).unwrap()
  }

  #[test]
  fn the_status_bar_and_noise_do_not_count() {
    let a = image(|_, _| [10, 10, 10]);
    let b = image(|_, y| if y < 10 { [255; 3] } else { [15, 10, 10] });
    assert_eq!(difference(&a, &b, below_status_bar), 0.0);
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
    assert!(difference(&a, &menu, below_status_bar) > SAME);
    assert_eq!(difference(&a, &a, below_status_bar), 0.0);
  }
}
