//! Edge inputs against the real model (STITCH_EMBED_MODEL /
//! STITCH_EMBED_PROJECTOR, else ~/.stitch/models): errors, not panics.

use std::path::PathBuf;

use stitch_candle::{Embedder, Options};

fn files() -> Option<(PathBuf, PathBuf)> {
  let dir = PathBuf::from(std::env::var("HOME").ok()?).join(".stitch/models");
  let m = std::env::var_os("STITCH_EMBED_MODEL")
    .map(PathBuf::from)
    .unwrap_or_else(|| dir.join("embeddinggemma-2-Q8_0.gguf"));
  let p = std::env::var_os("STITCH_EMBED_PROJECTOR")
    .map(PathBuf::from)
    .unwrap_or_else(|| dir.join("mmproj-embeddinggemma-2-Q8_0.gguf"));
  (m.is_file() && p.is_file()).then_some((m, p))
}

#[test]
fn edge_inputs_are_errors_not_panics() {
  let Some((m, p)) = files() else {
    eprintln!("no model: skipped");
    return;
  };
  // Not a GGUF, a missing file, the projector as the text model.
  assert!(
    Embedder::load(
      &PathBuf::from("/nonexistent.gguf"),
      None,
      &Options::default()
    )
    .is_err()
  );
  assert!(Embedder::load(&PathBuf::from("/etc/hostname"), None, &Options::default()).is_err());
  assert!(Embedder::load(&p, None, &Options::default()).is_err());
  let opts = Options {
    context: 2048,
    ..Options::default()
  };
  let mut e = Embedder::load(&m, None, &opts).unwrap();
  assert!(e.embed("").is_err());
  assert!(e.embed("   \n").is_err());
  assert!(e.embed_image(&[1, 2, 3], None).is_err(), "no projector yet");
  // Past the context: cut, not refused.
  assert_eq!(e.embed(&"parola ".repeat(10_000)).unwrap().len(), 768);
  // Control-token text and odd bytes.
  assert!(e.embed("<bos><eos><|image><pad>\u{0}\u{fffd}").is_ok());
  e.load_vision(&p).unwrap();
  e.load_audio(&p).unwrap();
  assert!(e.embed_image(&[1, 2, 3], None).is_err());
  assert!(e.embed_image(b"\x89PNG\r\n\x1a\n garbage", None).is_err());
  // A 1x1 image and a 4000x10 strip still embed.
  for (w, h) in [(1u32, 1u32), (4000, 10)] {
    let img = image::RgbImage::from_pixel(w, h, image::Rgb([200, 30, 30]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(img)
      .write_to(&mut out, image::ImageFormat::Png)
      .unwrap();
    assert_eq!(
      e.embed_image(out.get_ref(), None).unwrap().len(),
      768,
      "{w}x{h}"
    );
  }
  // Audio: too short, empty, NaN, over one segment.
  assert!(e.embed_audio(&[], None).is_err());
  assert!(e.embed_audio(&[0.0; 10], None).is_err());
  // NaN samples: the mel floor's clamp swallows them; no panic either way.
  let _ = e.embed_audio(&vec![f32::NAN; 16_000], None);
  assert!(e.embed_audio(&vec![0.0; 16_000 * 31], None).is_err());
  assert_eq!(e.embed_audio(&vec![0.0; 16_000], None).unwrap().len(), 768);
  // The context is too small for an image with its tokens.
  let mut small = Embedder::load(
    &m,
    Some(&p),
    &Options {
      context: 64,
      ..Options::default()
    },
  )
  .unwrap();
  let img = image::RgbImage::from_pixel(768, 768, image::Rgb([0, 0, 0]));
  let mut out = std::io::Cursor::new(Vec::new());
  image::DynamicImage::ImageRgb8(img)
    .write_to(&mut out, image::ImageFormat::Png)
    .unwrap();
  assert!(small.embed_image(out.get_ref(), None).is_err());
  let _ = &mut small;
}
