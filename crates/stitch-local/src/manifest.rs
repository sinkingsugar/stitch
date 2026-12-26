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
pub const CAPABILITIES: &[&str] = &["tools", "images", "audio", "reasoning"];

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
  /// Steering adapters, loaded with the model: a thread picks one with
  /// the variant `local/<name>+<adapter>`; `local/<name>` is the stock
  /// model, on the same loaded engine.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub adapters: Vec<AdapterManifest>,
  /// A draft model for speculative decoding (a DFlash GGUF made for this
  /// model): faster generation, the same output (the model verifies every
  /// drafted token). Left out at load when it would cost the model GPU
  /// layers.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub drafter: Option<DrafterManifest>,
}

/// A manifest's drafter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DrafterManifest {
  pub path: PathBuf,
  /// The most tokens drafted a step (default 15; llama.cpp clamps it to
  /// the drafter's trained block).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub n_max: Option<u32>,
  /// Drafting stops at a token the drafter is less sure of than this (0
  /// to 1; none by default).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub p_min: Option<f32>,
  /// `all` (the default) or a count; 0 keeps it on the CPU.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub gpu_layers: Option<toml::Value>,
  /// `greedy` (the default: the drafter's best guess, kept while the
  /// model samples the same) or `probabilistic` (sampled, verified by
  /// rejection).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sampling: Option<String>,
}

/// The drafter's default draft length.
pub const DEFAULT_DRAFT: u32 = 15;

impl DrafterManifest {
  fn layers(&self) -> Result<stitch_llama::engine::Layers, String> {
    use stitch_llama::engine::Layers;
    Ok(match &self.gpu_layers {
      None => Layers::All,
      Some(toml::Value::String(s)) if s == "all" => Layers::All,
      Some(toml::Value::Integer(n)) if (0..=100_000).contains(n) => Layers::Count(*n as i32),
      Some(other) => return Err(format!("drafter gpu_layers {other}: all or a count")),
    })
  }

  fn sampling(&self) -> &str {
    self.sampling.as_deref().unwrap_or("greedy")
  }

  fn check(&self) -> Result<(), String> {
    if let Some(n) = self.n_max
      && !(1..=64).contains(&n)
    {
      return Err(format!("drafter n_max {n}: 1 to 64"));
    }
    if let Some(p) = self.p_min
      && !(0.0..=1.0).contains(&p)
    {
      return Err(format!("drafter p_min {p}: 0 to 1"));
    }
    if !["greedy", "probabilistic"].contains(&self.sampling()) {
      return Err(format!(
        "drafter sampling `{}`: greedy or probabilistic",
        self.sampling()
      ));
    }
    self.layers()?;
    Ok(())
  }

  /// Checks its file without a load: a DFlash draft model's GGUF.
  pub fn check_file(&self) -> Result<gguf::Header, String> {
    let h = gguf::read(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
    if h.architecture.as_deref() != Some("dflash")
      || h.kind.as_deref().is_some_and(|k| k != "model")
    {
      return Err(format!(
        "{}: not a DFlash drafter (its architecture is `{}`)",
        self.path.display(),
        h.architecture.as_deref().unwrap_or("?")
      ));
    }
    Ok(h)
  }

  /// How a listing says it.
  pub fn describe(&self) -> String {
    let mut s = format!(
      "{} (drafts up to {}, {}",
      self.path.display(),
      self.n_max.unwrap_or(DEFAULT_DRAFT),
      self.sampling()
    );
    if let Some(p) = self.p_min {
      s.push_str(&format!(", p_min {p}"));
    }
    match self.layers() {
      Ok(stitch_llama::engine::Layers::Count(0)) => s.push_str(", on the CPU"),
      Ok(stitch_llama::engine::Layers::Count(n)) => s.push_str(&format!(", {n} layers on the GPU")),
      _ => {}
    }
    s.push(')');
    s
  }
}

/// A steering adapter of a manifest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterManifest {
  /// Its name in the variant (`local/<model>+<name>`).
  pub name: String,
  /// `lora` (a LoRA GGUF for this model) or `ablation` (a control-vector
  /// GGUF, `direction.<block>`, projected out of the residual stream).
  pub kind: String,
  pub path: PathBuf,
  /// 1.0 when unset: a LoRA's scale; an ablation's share of each
  /// direction removed (1 removes it all).
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub scale: Option<f32>,
  /// Ablation only: `"a:b"`, the blocks it applies after, inclusive and
  /// zero-based (as `direction.<n>` names them); all when unset.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub layers: Option<String>,
}

impl AdapterManifest {
  fn kind(&self) -> Result<stitch_llama::engine::AdapterKind, String> {
    use stitch_llama::engine::AdapterKind;
    match self.kind.as_str() {
      "lora" => Ok(AdapterKind::Lora),
      "ablation" => Ok(AdapterKind::Ablation),
      k => Err(format!(
        "adapter `{}`: kind `{k}` (lora or ablation)",
        self.name
      )),
    }
  }

  fn layers(&self) -> Result<Option<[u32; 2]>, String> {
    let Some(l) = &self.layers else {
      return Ok(None);
    };
    let bad = || {
      format!(
        "adapter `{}`: layers `{l}`: `first:last`, block indices",
        self.name
      )
    };
    let (a, b) = l.split_once(':').ok_or_else(bad)?;
    let (a, b): (u32, u32) = (
      a.trim().parse().map_err(|_| bad())?,
      b.trim().parse().map_err(|_| bad())?,
    );
    if a > b || b > 4096 {
      return Err(bad());
    }
    Ok(Some([a, b]))
  }

  fn check(&self) -> Result<(), String> {
    if !valid_name(&self.name) {
      return Err(format!(
        "adapter `{}`: letters, digits, `-`, `_` and `.` (at most 64)",
        self.name
      ));
    }
    let kind = self.kind()?;
    if self.layers.is_some() && kind != stitch_llama::engine::AdapterKind::Ablation {
      return Err(format!("adapter `{}`: layers are an ablation's", self.name));
    }
    self.layers()?;
    if let Some(s) = self.scale
      && !(s.is_finite() && s.abs() <= 1000.0)
    {
      return Err(format!("adapter `{}`: scale {s}", self.name));
    }
    Ok(())
  }

  /// Checks its file against the model's header (without a load).
  fn check_file(&self, model_arch: Option<&str>) -> Result<(), String> {
    let h = gguf::read(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
    match self.kind()? {
      stitch_llama::engine::AdapterKind::Lora => {
        if h.kind.as_deref() != Some("adapter")
          || h.values.get("adapter.type").map(String::as_str) != Some("lora")
        {
          return Err(format!("{}: not a LoRA adapter", self.path.display()));
        }
        if model_arch.is_some() && h.architecture.as_deref() != model_arch {
          return Err(format!(
            "{}: a LoRA for `{}`, the model is `{}`",
            self.path.display(),
            h.architecture.as_deref().unwrap_or("?"),
            model_arch.unwrap_or("?")
          ));
        }
      }
      stitch_llama::engine::AdapterKind::Ablation => {
        if h.architecture.as_deref() != Some("controlvector") {
          return Err(format!(
            "{}: not a control-vector GGUF (`direction.<block>` tensors)",
            self.path.display()
          ));
        }
      }
    }
    Ok(())
  }
}

/// A model's name and its variant's adapter: `name+adapter`, or `name`.
pub fn split_variant(model: &str) -> (&str, Option<&str>) {
  match model.split_once('+') {
    Some((m, a)) => (m, Some(a)),
    None => (model, None),
  }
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
    let mut m = Manifest::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    // Mobile app containers move between updates. Keep the durable path
    // relative to the manifest, not to the app's working directory.
    for path in std::iter::once(&mut m.model).chain(m.mmproj.iter_mut()) {
      if path.parent() == Some(Path::new("files")) && path.file_name().is_some() {
        *path = dir(data).join(&*path);
      }
    }
    Ok(m)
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
    if self.adapters.len() > 16 {
      return Err("adapters: at most 16".into());
    }
    if let Some(d) = &self.drafter {
      d.check()?;
    }
    for (i, a) in self.adapters.iter().enumerate() {
      a.check()?;
      if self.adapters[..i].iter().any(|b| b.name == a.name) {
        return Err(format!("two adapters named `{}`", a.name));
      }
    }
    Ok(())
  }

  /// The variants a thread may pick: `name`, then `name+<adapter>` for
  /// each adapter (from the manifest: nothing loads).
  pub fn variants(&self, name: &str) -> Vec<String> {
    std::iter::once(name.to_owned())
      .chain(self.adapters.iter().map(|a| format!("{name}+{}", a.name)))
      .collect()
  }

  /// How a request turns thinking off with its chat template (the
  /// manifest's, else the GGUF's), read from the template without a load;
  /// a description for listings: some templates cannot, and the model
  /// then thinks at its lowest effort.
  pub fn thinking_off(&self, header: &gguf::Header) -> Option<String> {
    use stitch_llama::engine::ThinkingOff;
    let t = self
      .template
      .as_deref()
      .or(header.chat_template_text.as_deref())?;
    Some(match stitch_llama::engine::template_thinking(t) {
      Ok((ThinkingOff::Template, _)) => "thinking can be turned off".into(),
      Ok((ThinkingOff::EffortNone, _)) => "thinking can be turned off (effort none)".into(),
      Ok((ThinkingOff::LowestEffort, e)) => {
        format!("thinking cannot be turned off: at least effort `{e}`")
      }
      Ok((ThinkingOff::Never, _)) => "no thinking control in its template".into(),
      Err(e) => format!("its chat template: {e}"),
    })
  }

  /// Whether `adapter` is one of its adapters.
  pub fn has_adapter(&self, adapter: &str) -> bool {
    self.adapters.iter().any(|a| a.name == adapter)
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

  /// (vision, audio) from the projector, restricted by any explicit allowlist.
  /// Older CLIP projectors may predate the encoder booleans.
  pub fn modalities(&self, platform: Platform) -> Result<(bool, bool), String> {
    let Some(p) = &self.mmproj else {
      return Ok((false, false));
    };
    let h = gguf::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let legacy = platform == Platform::Desktop
      && !h.audio
      && !h.values.contains_key("clip.has_vision_encoder");
    if h.architecture.as_deref() != Some("clip")
      || h.kind.as_deref().is_some_and(|k| k != "mmproj")
      || h.tensors == 0
      || h.split_count.unwrap_or(1) != 1
      || !(h.vision || h.audio || legacy)
    {
      return Err(format!(
        "{}: expected a single-file vision or audio projector",
        p.display()
      ));
    }
    let allows = |s| self.capabilities.is_empty() || self.capabilities.iter().any(|c| c == s);
    Ok((
      (legacy || h.vision) && allows("images"),
      h.audio && allows("audio"),
    ))
  }
  pub fn sees(&self) -> bool {
    self.modalities(Platform::HERE).is_ok_and(|m| m.0)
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
    self.modalities(platform)?;
    let context = self.context_window(Some(&header));
    let mobile = platform == Platform::Mobile;
    let mut p = stitch_llama::engine::Params::new(&self.model);
    p.mmproj = self.mmproj.clone();
    p.context = context;
    // Fingerprint the policy, not transient free memory. Resolve Auto only
    // after the previous engine has been released.
    if mobile {
      p.mobile_context = Some(self.context.unwrap_or(0));
    }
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
    for a in &self.adapters {
      a.check_file(header.architecture.as_deref())?;
      p.adapters.push(stitch_llama::engine::Adapter {
        name: a.name.clone(),
        kind: a.kind()?,
        path: a.path.clone(),
        scale: a.scale.unwrap_or(1.0),
        layers: a.layers()?,
      });
    }
    if let Some(d) = &self.drafter {
      d.check_file()?;
      p.drafter = Some(stitch_llama::engine::Drafter {
        path: d.path.clone(),
        n_max: d.n_max.unwrap_or(DEFAULT_DRAFT),
        p_min: d.p_min,
        gpu_layers: d.layers()?,
        sampling: d.sampling().to_owned(),
      });
    }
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
    for f in shards
      .iter()
      .chain(self.mmproj.iter())
      .chain(self.adapters.iter().map(|a| &a.path))
      .chain(self.drafter.iter().map(|d| &d.path))
    {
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
    assert!(m.modalities(Platform::Mobile).is_err()); // missing projector
    assert!(
      Manifest::parse("model = \"/x.gguf\"\ndrafter = \"/d.gguf\"").is_err(),
      "a drafter is a table"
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
  fn adapters_are_checked_and_make_variants() {
    let m = Manifest::parse(
      r#"
model = "/m/x.gguf"
[[adapters]]
name = "style"
kind = "lora"
path = "/m/style.gguf"
scale = 0.5
[[adapters]]
name = "abl"
kind = "ablation"
path = "/m/dir.gguf"
layers = "1:51"
"#,
    )
    .unwrap();
    assert_eq!(m.variants("x"), ["x", "x+style", "x+abl"]);
    assert!(m.has_adapter("abl") && !m.has_adapter("x"));
    assert_eq!(m.adapters[1].layers().unwrap(), Some([1, 51]));
    assert_eq!(split_variant("x+abl"), ("x", Some("abl")));
    assert_eq!(split_variant("x"), ("x", None));
    let one = |a: &str| Manifest::parse(&format!("model = \"/x.gguf\"\n[[adapters]]\n{a}"));
    assert!(one("name = \"a\"\nkind = \"lora\"\npath = \"/a.gguf\"").is_ok());
    // Unknown kinds and fields, bad names, layers on a LoRA or out of
    // order, scales that are not numbers.
    assert!(one("name = \"a\"\nkind = \"steer\"\npath = \"/a.gguf\"").is_err());
    assert!(one("name = \"a\"\nkind = \"lora\"\npath = \"/a.gguf\"\nrank = 2").is_err());
    assert!(one("name = \"a+b\"\nkind = \"lora\"\npath = \"/a.gguf\"").is_err());
    assert!(one("name = \"a\"\nkind = \"lora\"\npath = \"/a.gguf\"\nlayers = \"1:2\"").is_err());
    assert!(
      one("name = \"a\"\nkind = \"ablation\"\npath = \"/a.gguf\"\nlayers = \"9:2\"").is_err()
    );
    assert!(one("name = \"a\"\nkind = \"ablation\"\npath = \"/a.gguf\"\nlayers = \"x\"").is_err());
    assert!(one("name = \"a\"\nkind = \"lora\"\npath = \"/a.gguf\"\nscale = nan").is_err());
    // Two of one name.
    assert!(
      Manifest::parse(
        "model = \"/x.gguf\"\n[[adapters]]\nname = \"a\"\nkind = \"lora\"\npath = \"/a\"\n\
         [[adapters]]\nname = \"a\"\nkind = \"ablation\"\npath = \"/b\""
      )
      .is_err()
    );
  }

  #[test]
  fn an_adapters_file_is_checked_against_the_model() {
    let dir = std::env::temp_dir().join(format!("stitch-manifest-adapters-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // GGUF headers with only key/values (no tensors).
    let write = |name: &str, kv: &[(&str, &str)]| {
      let mut out = Vec::new();
      out.extend_from_slice(b"GGUF");
      out.extend_from_slice(&3u32.to_le_bytes());
      out.extend_from_slice(&0u64.to_le_bytes());
      out.extend_from_slice(&(kv.len() as u64).to_le_bytes());
      for (k, v) in kv {
        out.extend_from_slice(&(k.len() as u64).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(v.len() as u64).to_le_bytes());
        out.extend_from_slice(v.as_bytes());
      }
      let p = dir.join(name);
      std::fs::write(&p, out).unwrap();
      p
    };
    let model = write("m.gguf", &[("general.architecture", "llama")]);
    let lora = write(
      "l.gguf",
      &[
        ("general.architecture", "llama"),
        ("general.type", "adapter"),
        ("adapter.type", "lora"),
      ],
    );
    let other = write(
      "o.gguf",
      &[
        ("general.architecture", "qwen3"),
        ("general.type", "adapter"),
        ("adapter.type", "lora"),
      ],
    );
    let cvec = write("c.gguf", &[("general.architecture", "controlvector")]);
    let with = |kind: &str, path: &Path| Manifest {
      engine: engines::LLAMA.into(),
      format: "gguf".into(),
      model: model.clone(),
      adapters: vec![AdapterManifest {
        name: "a".into(),
        kind: kind.into(),
        path: path.to_owned(),
        scale: None,
        layers: None,
      }],
      ..Manifest::default()
    };
    let spec = with("lora", &lora).spec("m", Platform::Desktop).unwrap();
    assert_eq!(spec.params["adapters"][0]["kind"], "lora");
    assert_eq!(spec.params["adapters"][0]["scale"], 1.0);
    assert!(with("ablation", &cvec).spec("m", Platform::Desktop).is_ok());
    // Another model's LoRA, a LoRA that is a control vector and back, the
    // model itself as an adapter.
    assert!(
      with("lora", &other)
        .spec("m", Platform::Desktop)
        .unwrap_err()
        .contains("qwen3")
    );
    assert!(with("lora", &cvec).spec("m", Platform::Desktop).is_err());
    assert!(
      with("ablation", &lora)
        .spec("m", Platform::Desktop)
        .is_err()
    );
    assert!(with("lora", &model).spec("m", Platform::Desktop).is_err());
    // The adapter's file is part of the load's fingerprint.
    let a = with("lora", &lora)
      .spec("m", Platform::Desktop)
      .unwrap()
      .key;
    let stock = Manifest {
      engine: engines::LLAMA.into(),
      format: "gguf".into(),
      model: model.clone(),
      ..Manifest::default()
    }
    .spec("m", Platform::Desktop)
    .unwrap()
    .key;
    assert_ne!(a, stock);
    let _ = std::fs::remove_dir_all(&dir);
  }

  #[test]
  fn a_drafter_is_checked_and_part_of_the_load() {
    let d = |t: &str| Manifest::parse(&format!("model = \"/x.gguf\"\n[drafter]\n{t}"));
    let m = d("path = \"/d.gguf\"\nn_max = 15\np_min = 0.3\ngpu_layers = \"all\"\nsampling = \"probabilistic\"")
      .unwrap();
    assert_eq!(m.drafter.as_ref().unwrap().p_min, Some(0.3));
    assert!(d("path = \"/d.gguf\"").is_ok());
    assert!(d("path = \"/d.gguf\"\nn_max = 0").is_err());
    assert!(d("path = \"/d.gguf\"\nn_max = 65").is_err());
    assert!(d("path = \"/d.gguf\"\np_min = 1.5").is_err());
    assert!(d("path = \"/d.gguf\"\np_min = nan").is_err());
    assert!(d("path = \"/d.gguf\"\nsampling = \"typical\"").is_err());
    assert!(d("path = \"/d.gguf\"\ngpu_layers = \"auto\"").is_err());
    assert!(d("path = \"/d.gguf\"\ntype = \"dflash\"").is_err());
    assert!(d("n_max = 4").is_err(), "a path");

    let dir = std::env::temp_dir().join(format!("stitch-manifest-drafter-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, kv: &[(&str, &str)]| {
      let mut out = Vec::new();
      out.extend_from_slice(b"GGUF");
      out.extend_from_slice(&3u32.to_le_bytes());
      out.extend_from_slice(&0u64.to_le_bytes());
      out.extend_from_slice(&(kv.len() as u64).to_le_bytes());
      for (k, v) in kv {
        out.extend_from_slice(&(k.len() as u64).to_le_bytes());
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(v.len() as u64).to_le_bytes());
        out.extend_from_slice(v.as_bytes());
      }
      let p = dir.join(name);
      std::fs::write(&p, out).unwrap();
      p
    };
    let model = write("m.gguf", &[("general.architecture", "llama")]);
    let drafter = write(
      "d.gguf",
      &[
        ("general.architecture", "dflash"),
        ("general.type", "model"),
      ],
    );
    let with = |path: &Path| Manifest {
      engine: engines::LLAMA.into(),
      format: "gguf".into(),
      model: model.clone(),
      drafter: Some(DrafterManifest {
        path: path.to_owned(),
        n_max: None,
        p_min: None,
        gpu_layers: None,
        sampling: None,
      }),
      ..Manifest::default()
    };
    let spec = with(&drafter).spec("m", Platform::Desktop).unwrap();
    assert_eq!(spec.params["drafter"]["n_max"], 15);
    assert_eq!(spec.params["drafter"]["gpu_layers"], "all");
    assert_eq!(spec.params["drafter"]["sampling"], "greedy");
    assert!(spec.params["drafter"].get("p_min").is_none());
    // The model itself, or a missing file, is no drafter.
    assert!(
      with(&model)
        .spec("m", Platform::Desktop)
        .unwrap_err()
        .contains("not a DFlash drafter")
    );
    assert!(
      with(&dir.join("none.gguf"))
        .spec("m", Platform::Desktop)
        .is_err()
    );
    // The drafter is part of the load's fingerprint.
    let mut stock = with(&drafter);
    stock.drafter = None;
    assert_ne!(spec.key, stock.spec("m", Platform::Desktop).unwrap().key);
    let _ = std::fs::remove_dir_all(&dir);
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
