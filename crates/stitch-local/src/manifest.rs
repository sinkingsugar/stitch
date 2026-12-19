//! A local model's manifest (design §2.36): a TOML file of this node's,
//! `<data>/local/<name>.toml`, never synced (its paths and flags are the
//! machine's), read as untrusted input.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::engines;
use crate::gguf;
use crate::manager::Spec;
use crate::protocol::Sampling;

/// The capabilities a manifest may declare.
pub const CAPABILITIES: &[&str] = &["tools", "images", "reasoning"];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
  /// The engine behind the protocol (`llama.cpp`).
  #[serde(default = "default_engine")]
  pub engine: String,
  /// `gguf`.
  #[serde(default = "default_format")]
  pub format: String,
  /// The model's file (its first shard).
  pub model: PathBuf,
  /// Its vision projector, for images.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub mmproj: Option<PathBuf>,
  /// The context window guaranteed (16384 when unset, at most the model's).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub context: Option<u32>,
  /// `auto` (fitted), `all`, or a count.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub gpu_layers: Option<toml::Value>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub mmproj_gpu: Option<bool>,
  /// `auto`, `on`, `off`.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub flash_attention: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cache_type_k: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cache_type_v: Option<String>,
  /// Tensor placement, `<pattern>=<buffer type>`: pinned, so measured, not
  /// fitted.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub overrides: Vec<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub image_max_tokens: Option<i32>,
  /// A Jinja chat template over the GGUF's own.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub template: Option<String>,
  /// Thinking by default (when the thread sets no effort).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub thinking: Option<bool>,
  /// A full-size cache for sliding-window layers (memory for exact reuse).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub swa_full: Option<bool>,
  /// Declared: `tools`, `images`, `reasoning`.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub capabilities: Vec<String>,
  /// Sampling over the GGUF's own defaults.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sampling: Option<Sampling>,
  /// Files this node downloaded for it (`rm --files` deletes those only).
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub downloaded: Vec<PathBuf>,
}

fn default_engine() -> String {
  engines::LLAMA.into()
}

fn default_format() -> String {
  "gguf".into()
}

/// The default context window.
pub const DEFAULT_CONTEXT: u32 = 16384;

/// Whether `name` may name a local model (`local/<name>`).
pub fn valid_name(name: &str) -> bool {
  !name.is_empty()
    && name.len() <= 64
    && !name.starts_with('.')
    && name
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The manifests' directory under a data directory.
pub fn dir(data: &Path) -> PathBuf {
  data.join("local")
}

/// Where the platform runs the engine, for the defaults that differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
  /// A worker process, a desktop's memory.
  Desktop,
  /// In the app's process (iOS, visionOS): conservative.
  Mobile,
}

impl Platform {
  pub const HERE: Platform = if cfg!(any(target_os = "ios", target_os = "visionos")) {
    Platform::Mobile
  } else {
    Platform::Desktop
  };
}

impl Manifest {
  pub fn parse(text: &str) -> Result<Manifest, String> {
    let m: Manifest = toml::from_str(text).map_err(|e| e.to_string())?;
    m.check()?;
    Ok(m)
  }

  /// Reads `<data>/local/<name>.toml`.
  pub fn read(data: &Path, name: &str) -> Result<Manifest, String> {
    if !valid_name(name) {
      return Err(format!("`{name}` is not a local model's name"));
    }
    let path = dir(data).join(format!("{name}.toml"));
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Manifest::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
  }

  pub fn write(&self, data: &Path, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
      return Err(format!("`{name}` is not a local model's name"));
    }
    self.check()?;
    let d = dir(data);
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let path = d.join(format!("{name}.toml"));
    let text = toml::to_string(self).map_err(|e| e.to_string())?;
    let tmp = d.join(format!(".{name}.toml.tmp"));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(path)
  }

  /// The names of this node's manifests.
  pub fn names(data: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir(data))
      .into_iter()
      .flatten()
      .flatten()
      .filter_map(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        n.strip_suffix(".toml")
          .filter(|s| valid_name(s))
          .map(str::to_owned)
      })
      .collect();
    out.sort();
    out
  }

  /// What can be checked without the files.
  pub fn check(&self) -> Result<(), String> {
    if self.engine != engines::LLAMA {
      return Err(format!(
        "engine `{}`: this build has `{}`",
        self.engine,
        engines::LLAMA
      ));
    }
    if self.format != "gguf" {
      return Err(format!(
        "format `{}`: the llama.cpp engine reads `gguf`",
        self.format
      ));
    }
    for c in &self.capabilities {
      if !CAPABILITIES.contains(&c.as_str()) {
        return Err(format!(
          "capability `{c}`: one of {}",
          CAPABILITIES.join(", ")
        ));
      }
    }
    if let Some(c) = self.context
      && !(512..=4 << 20).contains(&c)
    {
      return Err(format!("context {c}: between 512 and 4M"));
    }
    if self.overrides.len() > 64
      || self
        .overrides
        .iter()
        .any(|o| o.len() > 512 || !o.contains('='))
    {
      return Err("overrides: at most 64, each `<pattern>=<buffer type>`".into());
    }
    if self.template.as_ref().is_some_and(|t| t.len() > 1 << 20) {
      return Err("template: at most 1 MB".into());
    }
    for (what, v) in [
      ("cache_type_k", &self.cache_type_k),
      ("cache_type_v", &self.cache_type_v),
    ] {
      if let Some(t) = v
        && ![
          "f32", "f16", "bf16", "q8_0", "q4_0", "q4_1", "iq4_nl", "q5_0", "q5_1",
        ]
        .contains(&t.as_str())
      {
        return Err(format!("{what} `{t}`: not a KV cache type"));
      }
    }
    if let Some(f) = &self.flash_attention
      && !["auto", "on", "off"].contains(&f.as_str())
    {
      return Err(format!("flash_attention `{f}`: auto, on or off"));
    }
    self.layers()?;
    Ok(())
  }

  fn layers(&self) -> Result<stitch_llama::engine::Layers, String> {
    use stitch_llama::engine::Layers;
    Ok(match &self.gpu_layers {
      None => Layers::Auto,
      Some(toml::Value::String(s)) if s == "auto" => Layers::Auto,
      Some(toml::Value::String(s)) if s == "all" => Layers::All,
      Some(toml::Value::Integer(n)) if (0..=100_000).contains(n) => Layers::Count(*n as i32),
      Some(other) => return Err(format!("gpu_layers {other}: auto, all or a count")),
    })
  }

  /// What the model's header says (no load).
  pub fn header(&self) -> Result<gguf::Header, String> {
    gguf::read(&self.model).map_err(|e| format!("{}: {e}", self.model.display()))
  }

  /// The context window this model guarantees: the manifest's, else 16k,
  /// at most what the model was trained for.
  pub fn context_window(&self, header: Option<&gguf::Header>) -> u32 {
    let want = self.context.unwrap_or(DEFAULT_CONTEXT);
    match header.and_then(|h| h.context_length) {
      Some(train) if train > 0 => want.min(train.min(u32::MAX as u64) as u32),
      _ => want,
    }
  }

  /// Whether it takes images (a projector, not declared otherwise).
  pub fn sees(&self) -> bool {
    self.mmproj.is_some()
      && (self.capabilities.is_empty() || self.capabilities.iter().any(|c| c == "images"))
  }

  /// The load the manager asks the engine for, with its fingerprint:
  /// checks the files (they exist, are GGUF, every shard is there).
  pub fn spec(&self, name: &str, platform: Platform) -> Result<Spec, String> {
    self.check()?;
    let shards = gguf::shards(&self.model)?;
    let header = self.header()?;
    if header.kind.as_deref() == Some("mmproj") {
      return Err(format!(
        "{}: a vision projector, not a model",
        self.model.display()
      ));
    }
    if let Some(p) = &self.mmproj {
      let h = gguf::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
      if !h.vision && h.architecture.as_deref() != Some("clip") {
        return Err(format!("{}: not a vision projector", p.display()));
      }
    }
    let context = self.context_window(Some(&header));
    let mobile = platform == Platform::Mobile;
    let mut p = stitch_llama::engine::Params::new(&self.model);
    p.mmproj = self.mmproj.clone();
    p.context = context;
    p.gpu_layers = self.layers()?;
    p.mmproj_gpu = self.mmproj_gpu.unwrap_or(true);
    p.flash_attention = self
      .flash_attention
      .clone()
      .unwrap_or_else(|| "auto".into());
    p.cache_type_k = self.cache_type_k.clone().unwrap_or_else(|| "f16".into());
    p.cache_type_v = self.cache_type_v.clone().unwrap_or_else(|| "f16".into());
    p.overrides = self.overrides.clone();
    p.template = self.template.clone();
    p.thinking = self.thinking;
    p.swa_full = self.swa_full.unwrap_or(false);
    // Budgets set on purpose (common's defaults are 32 checkpoints a slot
    // and an 8 GiB host prompt cache). On a phone one Metal call must
    // drain within a background task's window: small batches, bounded
    // images, no host prompt cache.
    p.batch = if mobile { 256 } else { 512 };
    p.ubatch = p.batch;
    p.image_max_tokens = Some(
      self
        .image_max_tokens
        .unwrap_or(if mobile { 512 } else { 1024 }),
    );
    p.cache_ram_mib = if mobile { 0 } else { 2048 };
    p.checkpoints = if mobile { 2 } else { 8 };
    // Device memory left free: 1.5 GiB, 2 with a projector on the device.
    p.margin_mib = if self.mmproj.is_some() && p.mmproj_gpu {
      2048
    } else {
      1536
    };
    // Unified memory (Apple): the device budget is also what the OS says
    // is free, measured at each load (the fingerprint below leaves it out:
    // it is no setting).
    let unified = crate::memory::unified_available().map(|b| b >> 20);
    let params = serde_json::to_value(&p).map_err(|e| e.to_string())?;

    // The fingerprint: the engine and its version, the parameters, and
    // each file by size and modification time.
    let mut fp = Fnv::default();
    fp.add(self.engine.as_bytes());
    fp.add(engines::LLAMA_VERSION.as_bytes());
    fp.add(params.to_string().as_bytes());
    for f in shards.iter().chain(self.mmproj.iter()) {
      let meta = std::fs::metadata(f).map_err(|e| format!("{}: {e}", f.display()))?;
      fp.add(f.to_string_lossy().as_bytes());
      fp.add(&meta.len().to_le_bytes());
      let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
      fp.add(&mtime.to_le_bytes());
    }
    let mut params = params;
    if let Some(mib) = unified {
      params["unified_budget_mib"] = serde_json::json!(mib);
    }
    Ok(Spec {
      name: name.to_owned(),
      key: format!("{name}:{:016x}", fp.0),
      engine: self.engine.clone(),
      params,
    })
  }
}

/// FNV-1a, 64 bits: a fingerprint stable across builds.
struct Fnv(u64);

impl Default for Fnv {
  fn default() -> Fnv {
    Fnv(0xcbf29ce484222325)
  }
}

impl Fnv {
  fn add(&mut self, bytes: &[u8]) {
    for b in bytes {
      self.0 ^= u64::from(*b);
      self.0 = self.0.wrapping_mul(0x100000001b3);
    }
    // A separator, so ("ab", "c") and ("a", "bc") differ.
    self.0 ^= 0xff;
    self.0 = self.0.wrapping_mul(0x100000001b3);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_manifest_reads_and_refuses_what_it_does_not_know() {
    let m = Manifest::parse(
      r#"
model = "/m/x.gguf"
mmproj = "/m/p.gguf"
context = 32768
gpu_layers = "auto"
cache_type_k = "q8_0"
capabilities = ["tools", "images"]
[sampling]
temperature = 0.7
"#,
    )
    .unwrap();
    assert_eq!(m.engine, "llama.cpp");
    assert_eq!(m.context, Some(32768));
    assert!(m.sees());
    assert!(
      Manifest::parse("model = \"/x.gguf\"\ndrafter = \"/d.gguf\"").is_err(),
      "no drafter"
    );
    assert!(Manifest::parse("model = \"/x.gguf\"\ngpu_layers = \"most\"").is_err());
    assert!(Manifest::parse("model = \"/x.gguf\"\ncache_type_k = \"q3\"").is_err());
    assert!(Manifest::parse("model = \"/x.gguf\"\ncapabilities = [\"flying\"]").is_err());
    assert!(Manifest::parse("model = \"/x.gguf\"\nengine = \"mlx\"").is_err());
    assert!(
      valid_name("glimmer-30b")
        && !valid_name("../x")
        && !valid_name(".hidden")
        && !valid_name("a/b")
    );
  }

  #[test]
  fn the_window_is_the_manifests_within_the_models() {
    let h = gguf::Header {
      context_length: Some(8192),
      ..gguf::Header::default()
    };
    let mut m = Manifest {
      model: "/x.gguf".into(),
      ..Manifest::default()
    };
    assert_eq!(m.context_window(None), DEFAULT_CONTEXT);
    assert_eq!(m.context_window(Some(&h)), 8192);
    m.context = Some(4096);
    assert_eq!(m.context_window(Some(&h)), 4096);
  }
}
