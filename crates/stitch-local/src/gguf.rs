//! A GGUF file's header, read with bounds (design §2.36: model files are
//! untrusted input): its key/value metadata, without the tensors. For
//! listings and context windows that never load a model.

use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

/// What a listing needs of a GGUF.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Header {
  pub version: u32,
  pub tensors: u64,
  /// `general.architecture`.
  pub architecture: Option<String>,
  /// `general.name`.
  pub name: Option<String>,
  /// `general.type` (`model`, `mmproj`, …).
  pub kind: Option<String>,
  /// `<architecture>.context_length`.
  pub context_length: Option<u64>,
  /// The size of `tokenizer.chat_template`, when there is one.
  pub chat_template: Option<usize>,
  /// `tokenizer.chat_template` itself, when at most 1 MiB.
  pub chat_template_text: Option<String>,
  /// `clip.has_vision_encoder` (a vision projector).
  pub vision: bool,
  pub audio: bool,
  /// `split.count` (a model in shards).
  pub split_count: Option<u32>,
  /// The other values that are numbers or short strings.
  pub values: BTreeMap<String, String>,
}

#[derive(Debug, thiserror::Error)]
pub enum GgufError {
  #[error("{0}")]
  Io(#[from] std::io::Error),
  #[error("not a GGUF file")]
  NotGguf,
  #[error("GGUF version {0} is not one this reads (2 or 3)")]
  Version(u32),
  #[error("a GGUF header over its bounds: {0}")]
  Bounds(&'static str),
}

const MAX_KV: u64 = 1 << 16;
const MAX_KEY: u64 = 1 << 12;
const MAX_STRING: u64 = 64 << 20;
const MAX_ARRAY: u64 = 1 << 24;
/// All the header together (tokenizer vocabularies are the bulk).
const MAX_HEADER: u64 = 512 << 20;

struct Bounded<R> {
  r: R,
  read: u64,
}

impl<R: Read> Bounded<R> {
  /// Counts `n` more bytes against the header's bound, before reading
  /// them (checked: a crafted length must not wrap the count).
  fn take(&mut self, n: u64) -> Result<(), GgufError> {
    self.read = self
      .read
      .checked_add(n)
      .filter(|r| *r <= MAX_HEADER)
      .ok_or(GgufError::Bounds("header size"))?;
    Ok(())
  }

  fn bytes(&mut self, n: u64) -> Result<Vec<u8>, GgufError> {
    self.take(n)?;
    let mut v = vec![0u8; n as usize];
    self.r.read_exact(&mut v)?;
    Ok(v)
  }

  fn skip(&mut self, n: u64) -> Result<(), GgufError> {
    self.take(n)?;
    let copied = std::io::copy(&mut (&mut self.r).take(n), &mut std::io::sink())?;
    if copied != n {
      return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
    }
    Ok(())
  }

  fn u32(&mut self) -> Result<u32, GgufError> {
    Ok(u32::from_le_bytes(
      self.bytes(4)?.try_into().expect("4 bytes"),
    ))
  }

  fn u64(&mut self) -> Result<u64, GgufError> {
    Ok(u64::from_le_bytes(
      self.bytes(8)?.try_into().expect("8 bytes"),
    ))
  }

  fn string(&mut self, max: u64) -> Result<String, GgufError> {
    let n = self.u64()?;
    if n > max {
      return Err(GgufError::Bounds("string length"));
    }
    Ok(String::from_utf8_lossy(&self.bytes(n)?).into_owned())
  }
}

/// A value: kept as text when it is a scalar or a short string, its
/// length when a long string, skipped when an array.
enum Value {
  Text(String),
  Long(usize),
  Bool(bool),
  Skipped,
}

fn scalar_size(t: u32) -> Option<u64> {
  Some(match t {
    0 | 1 | 7 => 1,
    2 | 3 => 2,
    4..=6 => 4,
    10..=12 => 8,
    _ => return None,
  })
}

fn value<R: Read>(b: &mut Bounded<R>, t: u32) -> Result<Value, GgufError> {
  Ok(match t {
    8 => {
      let n = b.u64()?;
      if n > MAX_STRING {
        return Err(GgufError::Bounds("string length"));
      }
      if n > 256 {
        b.skip(n)?;
        Value::Long(n as usize)
      } else {
        Value::Text(String::from_utf8_lossy(&b.bytes(n)?).into_owned())
      }
    }
    9 => {
      let et = b.u32()?;
      let n = b.u64()?;
      if n > MAX_ARRAY {
        return Err(GgufError::Bounds("array length"));
      }
      if let Some(size) = scalar_size(et) {
        b.skip(
          n.checked_mul(size)
            .ok_or(GgufError::Bounds("array length"))?,
        )?;
      } else if et == 8 {
        for _ in 0..n {
          let len = b.u64()?;
          if len > MAX_STRING {
            return Err(GgufError::Bounds("string length"));
          }
          b.skip(len)?;
        }
      } else {
        // Arrays of arrays: no GGUF writer makes them.
        return Err(GgufError::Bounds("nested array"));
      }
      Value::Skipped
    }
    7 => Value::Bool(b.bytes(1)?[0] != 0),
    0 => Value::Text(b.bytes(1)?[0].to_string()),
    1 => Value::Text((b.bytes(1)?[0] as i8).to_string()),
    2 => Value::Text(u16::from_le_bytes(b.bytes(2)?.try_into().expect("2")).to_string()),
    3 => Value::Text(i16::from_le_bytes(b.bytes(2)?.try_into().expect("2")).to_string()),
    4 => Value::Text(b.u32()?.to_string()),
    5 => Value::Text((b.u32()? as i32).to_string()),
    6 => Value::Text(f32::from_le_bytes(b.bytes(4)?.try_into().expect("4")).to_string()),
    10 => Value::Text(b.u64()?.to_string()),
    11 => Value::Text((b.u64()? as i64).to_string()),
    12 => Value::Text(f64::from_le_bytes(b.bytes(8)?.try_into().expect("8")).to_string()),
    _ => return Err(GgufError::Bounds("value type")),
  })
}

/// Reads `path`'s header.
pub fn read(path: &Path) -> Result<Header, GgufError> {
  let f = std::fs::File::open(path)?;
  read_from(BufReader::with_capacity(1 << 16, f))
}

pub fn read_from(r: impl Read) -> Result<Header, GgufError> {
  let mut b = Bounded { r, read: 0 };
  if b.bytes(4)? != b"GGUF" {
    return Err(GgufError::NotGguf);
  }
  let version = b.u32()?;
  if !(2..=3).contains(&version) {
    return Err(GgufError::Version(version));
  }
  let tensors = b.u64()?;
  let n_kv = b.u64()?;
  if n_kv > MAX_KV {
    return Err(GgufError::Bounds("key count"));
  }
  let mut h = Header {
    version,
    tensors,
    ..Header::default()
  };
  for _ in 0..n_kv {
    let key = b.string(MAX_KEY)?;
    let t = b.u32()?;
    if key == "tokenizer.chat_template" && t == 8 {
      // Kept whole up to 1 MiB (what a manifest's own may be): how it
      // turns thinking off is read from it without a load.
      let n = b.u64()?;
      if n > MAX_STRING {
        return Err(GgufError::Bounds("string length"));
      }
      h.chat_template = Some(n as usize);
      if n <= 1 << 20 {
        h.chat_template_text = Some(String::from_utf8_lossy(&b.bytes(n)?).into_owned());
      } else {
        b.skip(n)?;
      }
      continue;
    }
    match value(&mut b, t)? {
      Value::Text(s) => {
        match key.as_str() {
          "general.architecture" => h.architecture = Some(s.clone()),
          "general.name" => h.name = Some(s.clone()),
          "general.type" => h.kind = Some(s.clone()),
          "split.count" => h.split_count = s.parse().ok(),
          "tokenizer.chat_template" => h.chat_template = Some(s.len()),
          _ => {}
        }
        h.values.insert(key, s);
      }
      Value::Long(n) => {
        if key == "tokenizer.chat_template" {
          h.chat_template = Some(n);
        }
      }
      Value::Bool(v) => {
        if key == "clip.has_vision_encoder" {
          h.vision = v;
        } else if key == "clip.has_audio_encoder" {
          h.audio = v;
        }
        h.values.insert(key, v.to_string());
      }
      Value::Skipped => {}
    }
  }
  if let Some(arch) = &h.architecture {
    h.context_length = h
      .values
      .get(&format!("{arch}.context_length"))
      .and_then(|v| v.parse().ok());
  }
  Ok(h)
}

/// The files of a model in shards (`…-00001-of-00003.gguf`), the first
/// given, each checked to exist; the one file otherwise.
pub fn shards(first: &Path) -> Result<Vec<PathBuf>, String> {
  let name = first
    .file_name()
    .and_then(|n| n.to_str())
    .ok_or_else(|| format!("{}: not a file name", first.display()))?;
  let Some(stem) = name.strip_suffix(".gguf") else {
    return Ok(vec![first.to_owned()]);
  };
  // `-00001-of-00003`
  let parts: Vec<&str> = stem.rsplitn(4, '-').collect();
  if parts.len() == 4 && parts[1] == "of" && parts[0].len() == 5 && parts[2].len() == 5 {
    let (Ok(count), Ok(index)) = (parts[0].parse::<u32>(), parts[2].parse::<u32>()) else {
      return Ok(vec![first.to_owned()]);
    };
    if index != 1 {
      return Err(format!("{name}: name the first shard (-00001-of-…)"));
    }
    let dir = first.parent().unwrap_or(Path::new("."));
    let mut out = Vec::new();
    for i in 1..=count {
      let p = dir.join(format!("{}-{i:05}-of-{count:05}.gguf", parts[3]));
      if !p.is_file() {
        return Err(format!("{}: a shard is missing", p.display()));
      }
      out.push(p);
    }
    return Ok(out);
  }
  Ok(vec![first.to_owned()])
}

#[cfg(test)]
mod tests {
  use super::*;

  fn kv_string(out: &mut Vec<u8>, key: &str, v: &str) {
    out.extend_from_slice(&(key.len() as u64).to_le_bytes());
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(&8u32.to_le_bytes());
    out.extend_from_slice(&(v.len() as u64).to_le_bytes());
    out.extend_from_slice(v.as_bytes());
  }

  fn header(kvs: &[(&str, &str)], extra: impl Fn(&mut Vec<u8>), n_extra: u64) -> Vec<u8> {
    let mut out = b"GGUF".to_vec();
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&(kvs.len() as u64 + n_extra).to_le_bytes());
    for (k, v) in kvs {
      kv_string(&mut out, k, v);
    }
    extra(&mut out);
    out
  }

  #[test]
  fn the_header_says_what_a_listing_needs() {
    let template = "x".repeat(1000);
    let h = header(
      &[
        ("general.architecture", "muse"),
        ("general.name", "Muse"),
        ("tokenizer.chat_template", &template),
      ],
      |out| {
        // muse.context_length: u32 32768
        let k = "muse.context_length";
        out.extend_from_slice(&(k.len() as u64).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&32768u32.to_le_bytes());
        // tokenizer.ggml.tokens: an array of 3 strings
        let k = "tokenizer.ggml.tokens";
        out.extend_from_slice(&(k.len() as u64).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&9u32.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&3u64.to_le_bytes());
        for t in ["a", "bb", "ccc"] {
          out.extend_from_slice(&(t.len() as u64).to_le_bytes());
          out.extend_from_slice(t.as_bytes());
        }
      },
      2,
    );
    let r = read_from(&h[..]).unwrap();
    assert_eq!(r.architecture.as_deref(), Some("muse"));
    assert_eq!(r.name.as_deref(), Some("Muse"));
    assert_eq!(r.context_length, Some(32768));
    assert_eq!(r.chat_template, Some(1000));
    // Kept whole: how it turns thinking off is read from it.
    assert_eq!(r.chat_template_text.as_deref(), Some(template.as_str()));
  }

  #[test]
  fn hostile_headers_are_refused_without_allocating() {
    assert!(matches!(read_from(&b"NOPE"[..]), Err(GgufError::NotGguf)));
    // A key count of 2^40.
    let mut h = b"GGUF".to_vec();
    h.extend_from_slice(&3u32.to_le_bytes());
    h.extend_from_slice(&0u64.to_le_bytes());
    h.extend_from_slice(&(1u64 << 40).to_le_bytes());
    assert!(matches!(
      read_from(&h[..]),
      Err(GgufError::Bounds("key count"))
    ));
    // A string claiming 2^62 bytes.
    let h = header(
      &[],
      |out| {
        out.extend_from_slice(&3u64.to_le_bytes());
        out.extend_from_slice(b"key");
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(1u64 << 62).to_le_bytes());
      },
      1,
    );
    assert!(matches!(
      read_from(&h[..]),
      Err(GgufError::Bounds("string length"))
    ));
    // An array claiming 2^50 elements.
    let h = header(
      &[],
      |out| {
        out.extend_from_slice(&3u64.to_le_bytes());
        out.extend_from_slice(b"key");
        out.extend_from_slice(&9u32.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&(1u64 << 50).to_le_bytes());
      },
      1,
    );
    assert!(matches!(
      read_from(&h[..]),
      Err(GgufError::Bounds("array length"))
    ));
    // A length that would wrap the byte count (u64::MAX - 3 after the 24
    // read so far): refused, not a panic.
    let h = header(
      &[],
      |out| {
        out.extend_from_slice(&3u64.to_le_bytes());
        out.extend_from_slice(b"key");
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(MAX_STRING - 1).to_le_bytes());
      },
      1,
    );
    assert!(read_from(&h[..]).is_err());
    let mut b = Bounded {
      r: &b""[..],
      read: 40,
    };
    assert!(matches!(
      b.bytes(u64::MAX - 3),
      Err(GgufError::Bounds("header size"))
    ));
    assert!(matches!(
      b.skip(u64::MAX),
      Err(GgufError::Bounds("header size"))
    ));
    // Cut short.
    let h = header(&[("general.architecture", "x")], |_| {}, 0);
    assert!(read_from(&h[..h.len() - 3]).is_err());
  }

  #[test]
  fn shards_are_found_from_the_first() {
    let dir = tempfile::tempdir().unwrap();
    for i in 1..=3 {
      std::fs::write(dir.path().join(format!("m-Q4-{i:05}-of-00003.gguf")), b"x").unwrap();
    }
    let s = shards(&dir.path().join("m-Q4-00001-of-00003.gguf")).unwrap();
    assert_eq!(s.len(), 3);
    assert!(shards(&dir.path().join("m-Q4-00002-of-00003.gguf")).is_err());
    std::fs::remove_file(dir.path().join("m-Q4-00003-of-00003.gguf")).unwrap();
    assert!(shards(&dir.path().join("m-Q4-00001-of-00003.gguf")).is_err());
    assert_eq!(
      shards(Path::new("/x/one.gguf")).unwrap(),
      vec![PathBuf::from("/x/one.gguf")]
    );
  }
}
