//! An image's media type from its bytes (design §2.11, "Media types from
//! the bytes"): a file's name, its extension or a picker's word can be
//! wrong (a `Photo.jpg` that is PNG), and providers refuse an image whose
//! label disagrees with its bytes. So where the bytes say what they are,
//! that wins: when an attachment is stored, and again when a request is
//! built, which repairs records stored with a wrong label.

/// The image types every adapter that reads images takes.
pub const PROVIDER_IMAGES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The media type an image's bytes declare by their signature: PNG, JPEG,
/// GIF, WebP, and HEIC, HEIF and AVIF (ISO base media files, by the brand
/// of their `ftyp` box); `None` when they match none of them.
pub fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
  match bytes {
    [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, ..] => Some("image/png"),
    [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
    [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
    [
      b'R',
      b'I',
      b'F',
      b'F',
      _,
      _,
      _,
      _,
      b'W',
      b'E',
      b'B',
      b'P',
      ..,
    ] => Some("image/webp"),
    [_, _, _, _, b'f', b't', b'y', b'p', ..] => ftyp(bytes),
    _ => None,
  }
}

/// An ISO base media file's image type, from its major brand, else its
/// compatible brands (`mif1` alone, a HEIF that names no codec, comes last).
fn ftyp(bytes: &[u8]) -> Option<&'static str> {
  let size = u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
  let end = size.clamp(16, 256).min(bytes.len());
  let brand = |b: &[u8]| match b {
    b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"hevm" | b"hevs" => {
      Some("image/heic")
    }
    b"avif" | b"avis" => Some("image/avif"),
    b"heif" | b"mif1" | b"msf1" => Some("image/heif"),
    _ => None,
  };
  let major = bytes.get(8..12).and_then(brand);
  let compatible = || {
    let all: Vec<_> = bytes
      .get(16..end)?
      .as_chunks::<4>()
      .0
      .iter()
      .filter_map(|b| brand(b))
      .collect();
    let specific = all.iter().find(|t| **t != "image/heif");
    specific.or(all.first()).copied()
  };
  match major {
    Some("image/heif") | None => compatible().or(major),
    some => some,
  }
}

/// The type to send an image as: what its bytes say, else its label.
pub fn image_type<'a>(declared: &'a str, bytes: &[u8]) -> &'a str {
  sniff_image(bytes).unwrap_or(declared)
}

/// A note in place of an image no adapter but Gemini reads (HEIC, HEIF,
/// AVIF), so the request goes out and the model knows what it missed.
pub(crate) fn unsendable(media_type: &str, bytes: usize) -> String {
  format!(
    "[Attached image ({media_type}, {bytes} bytes): this model cannot read {media_type} \
     images; attach it as JPEG or PNG.]"
  )
}

/// The media type an audio file's bytes declare by their signature: WAV,
/// MP3 (an ID3 tag or an MPEG frame), AAC (ADTS), OGG, FLAC, AIFF, WebM
/// (Matroska) and MP4 (an ISO base media file: M4A); `None` when they
/// match none of them. Only for a file already known to be audio: an MP4
/// or WebM may hold video too.
pub fn sniff_audio(bytes: &[u8]) -> Option<&'static str> {
  match bytes {
    [
      b'R',
      b'I',
      b'F',
      b'F',
      _,
      _,
      _,
      _,
      b'W',
      b'A',
      b'V',
      b'E',
      ..,
    ] => Some("audio/wav"),
    [b'I', b'D', b'3', ..] => Some("audio/mpeg"),
    // ADTS (AAC): the frame sync and layer `00`; MPEG audio: a layer.
    [0xFF, b, ..] if b & 0xF6 == 0xF0 => Some("audio/aac"),
    [0xFF, b, ..] if b & 0xE0 == 0xE0 && b & 0x06 != 0 => Some("audio/mpeg"),
    [b'O', b'g', b'g', b'S', ..] => Some("audio/ogg"),
    [b'f', b'L', b'a', b'C', ..] => Some("audio/flac"),
    [
      b'F',
      b'O',
      b'R',
      b'M',
      _,
      _,
      _,
      _,
      b'A',
      b'I',
      b'F',
      b'F' | b'C',
      ..,
    ] => Some("audio/aiff"),
    [0x1A, 0x45, 0xDF, 0xA3, ..] => Some("audio/webm"),
    [_, _, _, _, b'f', b't', b'y', b'p', ..] => Some("audio/mp4"),
    _ => None,
  }
}

/// The type to send audio as: what its bytes say, else its label with
/// the usual aliases folded (`audio/x-wav` is `audio/wav`, `audio/mp3`
/// `audio/mpeg`, `audio/x-m4a` `audio/mp4`).
pub fn audio_type(declared: &str, bytes: &[u8]) -> String {
  if let Some(t) = sniff_audio(bytes) {
    return t.to_owned();
  }
  let label = declared
    .split(';')
    .next()
    .unwrap_or_default()
    .trim()
    .to_ascii_lowercase();
  match label.as_str() {
    "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => "audio/wav".into(),
    "audio/mp3" | "audio/x-mp3" | "audio/mpeg3" | "audio/x-mpeg" => "audio/mpeg".into(),
    "audio/m4a" | "audio/x-m4a" => "audio/mp4".into(),
    "audio/opus" | "audio/vorbis" | "audio/x-ogg" => "audio/ogg".into(),
    "audio/x-flac" => "audio/flac".into(),
    "audio/x-aiff" => "audio/aiff".into(),
    _ => label,
  }
}

/// A PNG's bytes labelled JPEG, as a `Photo.jpg` that is PNG is stored.
#[cfg(test)]
pub(crate) fn png_labelled_jpeg() -> crate::Content {
  crate::Content::Image {
    media_type: "image/jpeg".into(),
    data: vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13],
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn boxed(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
    let size = 16 + 4 * compatible.len() as u32;
    let mut b = size.to_be_bytes().to_vec();
    b.extend_from_slice(b"ftyp");
    b.extend_from_slice(major);
    b.extend_from_slice(&[0, 0, 0, 0]);
    for c in compatible {
      b.extend_from_slice(*c);
    }
    b.extend_from_slice(&[0; 8]);
    b
  }

  #[test]
  fn each_signature() {
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];
    assert_eq!(sniff_image(&png), Some("image/png"));
    assert_eq!(
      sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0, 0]),
      Some("image/jpeg")
    );
    assert_eq!(sniff_image(b"GIF87a\x01\x00"), Some("image/gif"));
    assert_eq!(sniff_image(b"GIF89a\x01\x00"), Some("image/gif"));
    assert_eq!(sniff_image(b"RIFF\x24\0\0\0WEBPVP8 "), Some("image/webp"));
    assert_eq!(
      sniff_image(&boxed(b"heic", &[b"mif1", b"heic"])),
      Some("image/heic")
    );
    assert_eq!(
      sniff_image(&boxed(b"mif1", &[b"mif1", b"heic"])),
      Some("image/heic")
    );
    assert_eq!(sniff_image(&boxed(b"mif1", &[b"mif1"])), Some("image/heif"));
    assert_eq!(
      sniff_image(&boxed(b"avif", &[b"mif1", b"avif"])),
      Some("image/avif")
    );
  }

  #[test]
  fn not_images() {
    assert_eq!(sniff_image(b""), None);
    assert_eq!(sniff_image(b"\x89PNG"), None);
    assert_eq!(sniff_image(b"GIF88a"), None);
    assert_eq!(sniff_image(b"RIFF\x24\0\0\0WAVEfmt "), None);
    assert_eq!(sniff_image(&boxed(b"isom", &[b"mp41"])), None);
    assert_eq!(sniff_image(b"%PDF-1.7"), None);
  }

  #[test]
  fn audio_signatures_and_labels() {
    assert_eq!(sniff_audio(b"RIFF\x24\0\0\0WAVEfmt "), Some("audio/wav"));
    assert_eq!(sniff_audio(b"ID3\x04\0"), Some("audio/mpeg"));
    assert_eq!(sniff_audio(&[0xFF, 0xFB, 0x90]), Some("audio/mpeg"));
    assert_eq!(sniff_audio(&[0xFF, 0xF1, 0x50]), Some("audio/aac"));
    assert_eq!(sniff_audio(b"OggS\0\x02"), Some("audio/ogg"));
    assert_eq!(sniff_audio(b"fLaC\0\0"), Some("audio/flac"));
    assert_eq!(sniff_audio(b"FORM\0\0\0\x10AIFFCOMM"), Some("audio/aiff"));
    assert_eq!(
      sniff_audio(&[0x1A, 0x45, 0xDF, 0xA3, 1]),
      Some("audio/webm")
    );
    assert_eq!(sniff_audio(&boxed(b"M4A ", &[b"isom"])), Some("audio/mp4"));
    assert_eq!(sniff_audio(b"hello"), None);
    // The bytes win; else the label, its aliases folded.
    assert_eq!(audio_type("audio/mpeg", b"fLaC\0"), "audio/flac");
    assert_eq!(audio_type("audio/x-m4a", b""), "audio/mp4");
    assert_eq!(audio_type("Audio/X-WAV; codecs=1", b""), "audio/wav");
    assert_eq!(audio_type("audio/mp3", b""), "audio/mpeg");
  }

  #[test]
  fn the_bytes_win_over_the_label() {
    let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    assert_eq!(image_type("image/jpeg", &png), "image/png");
    assert_eq!(image_type("image/jpeg", b"unknown"), "image/jpeg");
  }
}
