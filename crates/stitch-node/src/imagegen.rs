//! `generate_image` (design §2.8, Images): any thread's model asks for an
//! image, made by an image backend of the node's providers (e.g. Gemini's
//! image models or Antigravity's `image-generator`, `stitch_providers::images`).
//! What it makes becomes the calling turn's reply's attachments, as an image
//! model's own images do (the loop puts them there, `ToolOutcome::generated`),
//! so the user gets them in the reply and they replay to whatever model goes
//! on, for edits.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use stitch_providers::ToolDef;
use stitch_providers::images::{
  ASPECT_RATIOS, BACKGROUNDS, ImageCapabilities, ImageRequest, SIZES, TASKS,
};
use stitch_records::Attachment;
use stitch_store::BlobStore;

use crate::config::Config;
use crate::tools::{Spent, ToolOutcome};

/// The image model when `[images] model` names none and Gemini has a key.
pub const DEFAULT_MODEL: &str = "gemini/gemini-nano-banana-3";

/// Images given to the backend are fitted to this (preserving 1K/2K/4K inputs
/// for editing, masking, and 2K→8K upscaling).
const INPUT_SIDE: u32 = 4096;

/// An image model available on this node (`provider/model`), with its capabilities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AvailableModel {
  pub full: String,
  pub capabilities: ImageCapabilities,
}

/// The node's default image model and every available image backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Catalog {
  pub default: String,
  pub available: Vec<AvailableModel>,
}

/// All image models available on this node, in deterministic order.
pub(crate) fn available(config: &Config, data: &Path) -> Vec<AvailableModel> {
  let mut provider_names: Vec<String> = vec!["gemini".into(), crate::config::ANTIGRAVITY.into()];
  for name in config.providers.keys() {
    if !provider_names.contains(name) {
      provider_names.push(name.clone());
    }
  }
  let mut out = Vec::new();
  let mut seen = HashSet::new();
  for name in provider_names {
    let probe = format!("{name}/_");
    let Ok((provider, _, _)) = config.resolve(data, Some(&probe)) else {
      continue;
    };
    if !provider.has_key() {
      continue;
    }
    for m in provider.image_models() {
      let full = format!("{name}/{}", m.id);
      if seen.insert(full.clone()) {
        out.push(AvailableModel {
          full,
          capabilities: m.capabilities,
        });
      }
    }
  }
  if let Some(configured) = config.images.as_ref().and_then(|i| i.model.as_deref())
    && !seen.contains(configured)
    && let Ok((provider, _, m)) = config.resolve(data, Some(configured))
    && provider.has_key()
    && let Some(caps) = provider.image_capabilities(&m)
  {
    out.push(AvailableModel {
      full: configured.to_owned(),
      capabilities: caps,
    });
  }
  out
}

/// The image model catalog on this node, or `None` when none can be asked
/// (then `generate_image` is not offered).
pub(crate) fn catalog(config: &Config, data: &Path) -> Option<Catalog> {
  let mut avail = available(config, data);
  let default = match config.images.as_ref().and_then(|i| i.model.clone()) {
    Some(configured) => {
      let (provider, _, m) = config.resolve(data, Some(&configured)).ok()?;
      (provider.has_key() && provider.makes_images(&m)).then_some(configured)?
    }
    None => {
      if avail.iter().any(|m| m.full == DEFAULT_MODEL) {
        DEFAULT_MODEL.to_owned()
      } else if let Ok((provider, _, m)) = config.resolve(data, Some(DEFAULT_MODEL))
        && provider.has_key()
        && provider.makes_images(&m)
      {
        DEFAULT_MODEL.to_owned()
      } else {
        avail.first()?.full.clone()
      }
    }
  };
  if let Some(pos) = avail.iter().position(|m| m.full == default)
    && pos != 0
  {
    let item = avail.remove(pos);
    avail.insert(0, item);
  }
  Some(Catalog {
    default,
    available: avail,
  })
}

/// The default image model `generate_image` uses on this node (`provider/model`),
/// or `None` when none can be asked.
pub(crate) fn model(config: &Config, data: &Path) -> Option<String> {
  catalog(config, data).map(|c| c.default)
}

pub(crate) fn definition(catalog: &Catalog) -> ToolDef {
  let mut description = format!(
    "Make an image from a prompt, or edit images: name them by their IDs (`img:…`: the \
     user's, a tool's, or ones this tool made) in `images` and say what to change. Supports \
     transparent backgrounds (`background: \"transparent\"`), isolating objects, splitting \
     scenes into multiple layers (returns one image per layer), hard-mask edits (`mask`), \
     high resolution (`size`), upscaling (`task: \"upscale\"`), and layered SVGs (`task: \
     \"svg_layering\"`), where supported by the chosen model. Generated images are shown to the \
     user in your reply, as files they keep, and come back to you with their IDs and paths on \
     disk. Defaults to {} unless `model` names another image model (`provider/model`).",
    catalog.default
  );
  if !catalog.available.is_empty() {
    description.push_str("\nAvailable image models on this node:");
    for m in &catalog.available {
      let tag = if m.full == catalog.default {
        " (default)"
      } else {
        ""
      };
      description.push_str(&format!("\n- {}{tag}: {}", m.full, m.capabilities.note));
    }
  }
  let model_desc = if catalog.available.is_empty() {
    format!(
      "Image model (`provider/model`). Defaults to {}.",
      catalog.default
    )
  } else {
    let names: Vec<&str> = catalog.available.iter().map(|m| m.full.as_str()).collect();
    format!(
      "Image model (`provider/model`). Defaults to {}. Available: {}.",
      catalog.default,
      names.join(", ")
    )
  };
  ToolDef {
    name: "generate_image".into(),
    description,
    input_schema: json!({
      "type": "object", "additionalProperties": false,
      "properties": {
        "prompt": {"type": "string",
          "description": "What to make, or what to change in `images` (optional for `task: \"upscale\"`)."},
        "images": {"type": "array", "items": {"type": "string"},
          "description": "IDs (`img:…`) of images to edit or to work from, in order."},
        "aspect_ratio": {"type": "string", "enum": ASPECT_RATIOS},
        "size": {"type": "string", "enum": SIZES,
          "description": "Output resolution (`1K` default; `2K` recommended for dense text/layers; `4K`, `8K`)."},
        "background": {"type": "string", "enum": BACKGROUNDS,
          "description": "Background transparency (`transparent` for RGBA PNG/cutouts, `opaque`, or `auto`)."},
        "mask": {"type": "string",
          "description": "ID (`img:…`) of a binary PNG mask over `images[0]` (white = edit, black = keep)."},
        "task": {"type": "string", "enum": TASKS,
          "description": "`upscale` (no `aspect_ratio`) or `svg_layering` (returns editable SVG + PNG preview)."},
        "model": {"type": "string", "description": model_desc}
      }
    }),
  }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
  #[serde(default)]
  prompt: String,
  #[serde(default)]
  images: Vec<String>,
  #[serde(default)]
  aspect_ratio: Option<String>,
  #[serde(default)]
  size: Option<String>,
  #[serde(default)]
  background: Option<String>,
  #[serde(default)]
  mask: Option<String>,
  #[serde(default)]
  task: Option<String>,
  #[serde(default)]
  model: Option<String>,
}

/// The media type of image bytes, by their signature.
pub(crate) fn sniff(bytes: &[u8]) -> Option<&'static str> {
  if bytes.starts_with(b"\x89PNG") {
    Some("image/png")
  } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
    Some("image/jpeg")
  } else if bytes.starts_with(b"GIF8") {
    Some("image/gif")
  } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
    Some("image/webp")
  } else {
    None
  }
}

/// Checks `req` against `caps` for `full` before calling the backend; when a
/// parameter is unsupported, names any other available model that supports it.
fn validate_capabilities(
  full: &str,
  caps: &ImageCapabilities,
  req: &Input,
  avail: &[AvailableModel],
) -> Result<(), String> {
  let suggest = |pred: &dyn Fn(&ImageCapabilities) -> bool| -> String {
    let alts: Vec<&str> = avail
      .iter()
      .filter(|m| m.full != full && pred(&m.capabilities))
      .map(|m| m.full.as_str())
      .collect();
    if alts.is_empty() {
      String::new()
    } else {
      format!("; try `model`: {}", alts.join(", "))
    }
  };
  if req.mask.is_some() && !caps.mask {
    return Err(format!(
      "{full} does not support `mask`{}",
      suggest(&|c| c.mask)
    ));
  }
  if let Some(t) = &req.task
    && !caps.tasks.contains(&t.as_str())
  {
    return Err(format!(
      "{full} does not support `task` \"{t}\"{}",
      suggest(&|c| c.tasks.contains(&t.as_str()))
    ));
  }
  if let Some(sz) = &req.size
    && !caps.sizes.contains(&sz.as_str())
  {
    return Err(format!(
      "{full} does not support `size` \"{sz}\"{}",
      suggest(&|c| c.sizes.contains(&sz.as_str()))
    ));
  }
  if let Some(bg) = &req.background
    && !caps.backgrounds.contains(&bg.as_str())
  {
    return Err(format!(
      "{full} does not support `background` \"{bg}\"{}",
      suggest(&|c| c.backgrounds.contains(&bg.as_str()))
    ));
  }
  if let Some(r) = &req.aspect_ratio
    && !caps.aspect_ratios.contains(&r.as_str())
  {
    return Err(format!(
      "{full} does not support `aspect_ratio` \"{r}\"{}",
      suggest(&|c| c.aspect_ratios.contains(&r.as_str()))
    ));
  }
  if let Some(max) = caps.max_images
    && req.images.len() > max
  {
    let n = req.images.len();
    return Err(format!(
      "{full} accepts at most {max} input images (got {n}){}",
      suggest(&|c| c.max_images.is_none_or(|m| m >= n))
    ));
  }
  Ok(())
}

/// The extension a file of `media_type` takes.
pub(crate) fn extension(media_type: &str) -> &'static str {
  match media_type {
    "image/jpeg" => "jpg",
    "image/webp" => "webp",
    "image/gif" => "gif",
    "image/svg+xml" => "svg",
    _ => "png",
  }
}

/// Runs a call: the images named read from the blob store and fitted, the
/// backend asked, what it made stored as blobs.
pub(crate) async fn generate(
  shared: Option<Arc<crate::node::Shared>>,
  blobs: BlobStore,
  default: String,
  input: Value,
) -> ToolOutcome {
  let Some(s) = shared else {
    return ToolOutcome::err("the node is stopping");
  };
  let req: Input = match serde_json::from_value(input) {
    Ok(r) => r,
    Err(e) => return ToolOutcome::err(e.to_string()),
  };
  if let Some(r) = &req.aspect_ratio
    && !ASPECT_RATIOS.contains(&r.as_str())
  {
    return ToolOutcome::err(format!(
      "aspect_ratio is one of {}",
      ASPECT_RATIOS.join(", ")
    ));
  }
  if let Some(sz) = &req.size
    && !SIZES.contains(&sz.as_str())
  {
    return ToolOutcome::err(format!("size is one of {}", SIZES.join(", ")));
  }
  if let Some(bg) = &req.background
    && !BACKGROUNDS.contains(&bg.as_str())
  {
    return ToolOutcome::err(format!("background is one of {}", BACKGROUNDS.join(", ")));
  }
  if let Some(t) = &req.task
    && !TASKS.contains(&t.as_str())
  {
    return ToolOutcome::err(format!("task is one of {}", TASKS.join(", ")));
  }
  let is_upscale = req.task.as_deref() == Some("upscale");
  if is_upscale {
    if req.images.is_empty() {
      return ToolOutcome::err("task \"upscale\" needs at least one image in `images`");
    }
    if req.aspect_ratio.is_some() {
      return ToolOutcome::err("aspect_ratio cannot be set with task \"upscale\"");
    }
  } else if req.prompt.trim().is_empty() {
    return ToolOutcome::err("prompt is required");
  }
  if req.mask.is_some() && req.images.is_empty() {
    return ToolOutcome::err("mask needs a base image in `images`");
  }
  let full = req.model.clone().unwrap_or(default);
  let (provider, name, model) = match s.config.resolve_authenticated(&s.data, Some(&full)).await {
    Ok(r) => r,
    Err(e) => return ToolOutcome::err(e.to_string()),
  };
  if !provider.makes_images(&model) {
    return ToolOutcome::err(format!("{full} makes no images: name an image model"));
  }
  if let Some(caps) = provider.image_capabilities(&model) {
    let avail = available(&s.config, &s.data);
    if let Err(msg) = validate_capabilities(&full, &caps, &req, &avail) {
      return ToolOutcome::err(msg);
    }
  }
  let mut images = Vec::new();
  let mut base_shrunk_to = None;
  for (idx, id) in req.images.iter().enumerate() {
    let Some(hash) = crate::images::resolve(&blobs, id) else {
      return ToolOutcome::err(format!(
        "no image {id} here: use the `img:…` ID shown with it"
      ));
    };
    let bytes = match std::fs::read(blobs.path(&hash)) {
      Ok(b) => b,
      Err(e) => return ToolOutcome::err(format!("{id}: {e}")),
    };
    let Some(media_type) = sniff(&bytes) else {
      return ToolOutcome::err(format!("{id} is not an image (PNG, JPEG, GIF or WebP)"));
    };
    let fitted = match crate::images::shrink(&bytes, INPUT_SIDE) {
      Some(f) => {
        if idx == 0 {
          base_shrunk_to = f.scaled.map(|s| s.to);
        }
        (f.media_type, f.data)
      }
      None => (media_type.to_owned(), bytes),
    };
    images.push(fitted);
  }
  let mask = match &req.mask {
    Some(id) => {
      let Some(hash) = crate::images::resolve(&blobs, id) else {
        return ToolOutcome::err(format!(
          "no image {id} here: use the `img:…` ID shown with it"
        ));
      };
      let bytes = match std::fs::read(blobs.path(&hash)) {
        Ok(b) => b,
        Err(e) => return ToolOutcome::err(format!("{id}: {e}")),
      };
      if sniff(&bytes) != Some("image/png") {
        return ToolOutcome::err(format!("{id} must be a PNG image to use as a mask"));
      }
      let data = match base_shrunk_to {
        Some((w, h)) => match crate::images::resize_mask_png(&bytes, w, h) {
          Ok(b) => b,
          Err(e) => return ToolOutcome::err(format!("{id}: {e}")),
        },
        None => bytes,
      };
      Some(("image/png".to_owned(), data))
    }
    None => None,
  };
  let request = ImageRequest {
    model: model.clone(),
    prompt: req.prompt,
    images,
    aspect_ratio: req.aspect_ratio,
    size: req.size,
    background: req.background,
    mask,
    task: req.task,
  };
  let made = match provider.generate_image(&request).await {
    Ok(m) => m,
    Err(e) => return ToolOutcome::err(format!("{full}: {e}")),
  };
  let spent = Some(Spent {
    model: format!("{name}/{}", made.model),
    usage: made.usage,
    usd: None,
  });
  if made.images.is_empty() {
    let mut out = ToolOutcome::err(format!(
      "{full} made no image{}",
      if made.text.trim().is_empty() {
        String::new()
      } else {
        format!("; it said: {}", made.text.trim())
      }
    ));
    out.spent = spent;
    return out;
  }
  let mut generated = Vec::new();
  let mut lines = Vec::new();
  for (media_type, data) in made.images {
    let media_type = stitch_providers::media::image_type(&media_type, &data).to_owned();
    let hash = match blobs.put_bytes(&data) {
      Ok(h) => h,
      Err(e) => return ToolOutcome::err(e.to_string()),
    };
    let id = crate::images::short_id(&hash);
    let size = crate::images::dimensions(&data)
      .map(|(w, h)| format!(", {w}×{h}"))
      .unwrap_or_default();
    lines.push(format!(
      "{id}{size}, file {} ({media_type})",
      blobs.path(&hash).display()
    ));
    generated.push(Attachment {
      name: Some(format!(
        "generated-{}.{}",
        &hash.hex()[..8],
        extension(&media_type)
      )),
      hash,
      media_type,
      bytes: data.len() as u64,
    });
  }
  let mut output = format!(
    "Made with {full}: {}. Shown to the user in your reply; the image follows. To change it, \
     call generate_image again with its ID in `images`. Each file is the node's stored copy: \
     to use one with shell tools, copy it (`cp <path> ./name.jpg`), never change it in place.",
    lines.join("; ")
  );
  if !made.text.trim().is_empty() {
    output.push_str(&format!("\nThe image model said: {}", made.text.trim()));
  }
  ToolOutcome {
    ok: true,
    output,
    generated,
    spent,
    ..ToolOutcome::default()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn gemini_caps() -> ImageCapabilities {
    stitch_providers::gemini::image_capabilities("gemini-nano-banana-3").unwrap()
  }

  fn agy_caps() -> ImageCapabilities {
    ImageCapabilities {
      note: "Antigravity quota via agy; generate/edit/transparent/layers; slower, up to 3 input images, no masks/size/upscale/SVG",
      aspect_ratios: ASPECT_RATIOS,
      sizes: &[],
      backgrounds: BACKGROUNDS,
      mask: false,
      tasks: &[],
      max_images: Some(3),
    }
  }

  fn empty_input() -> Input {
    Input {
      prompt: "a leaf".into(),
      images: Vec::new(),
      aspect_ratio: None,
      size: None,
      background: None,
      mask: None,
      task: None,
      model: None,
    }
  }

  #[test]
  fn extensions_include_svg() {
    assert_eq!(extension("image/png"), "png");
    assert_eq!(extension("image/jpeg"), "jpg");
    assert_eq!(extension("image/webp"), "webp");
    assert_eq!(extension("image/gif"), "gif");
    assert_eq!(extension("image/svg+xml"), "svg");
  }

  #[test]
  fn definition_lists_available_models_and_default() {
    let cat = Catalog {
      default: DEFAULT_MODEL.into(),
      available: vec![
        AvailableModel {
          full: DEFAULT_MODEL.into(),
          capabilities: gemini_caps(),
        },
        AvailableModel {
          full: "antigravity/image-generator".into(),
          capabilities: agy_caps(),
        },
      ],
    };
    let def = definition(&cat);
    assert!(
      def
        .description
        .contains("gemini/gemini-nano-banana-3 (default)")
    );
    assert!(def.description.contains("antigravity/image-generator:"));
    let model_prop = def.input_schema["properties"]["model"]["description"]
      .as_str()
      .unwrap();
    assert!(model_prop.contains("gemini/gemini-nano-banana-3"));
    assert!(model_prop.contains("antigravity/image-generator"));
  }

  #[test]
  fn validate_capabilities_rejects_unsupported_and_suggests_alternative() {
    let both = vec![
      AvailableModel {
        full: DEFAULT_MODEL.into(),
        capabilities: gemini_caps(),
      },
      AvailableModel {
        full: "antigravity/image-generator".into(),
        capabilities: agy_caps(),
      },
    ];
    let agy_only = vec![both[1].clone()];

    // Allowed on antigravity/image-generator.
    let ok_req = Input {
      images: vec!["img:1".into(), "img:2".into(), "img:3".into()],
      aspect_ratio: Some("16:9".into()),
      background: Some("transparent".into()),
      ..empty_input()
    };
    assert!(
      validate_capabilities("antigravity/image-generator", &agy_caps(), &ok_req, &both).is_ok()
    );

    // Mask rejected, suggests Gemini when available and omits when alone.
    let mask_req = Input {
      images: vec!["img:1".into()],
      mask: Some("img:2".into()),
      ..empty_input()
    };
    let err = validate_capabilities("antigravity/image-generator", &agy_caps(), &mask_req, &both)
      .unwrap_err();
    assert!(err.contains("mask"), "{err}");
    assert!(err.contains("gemini/gemini-nano-banana-3"), "{err}");
    let err_alone = validate_capabilities(
      "antigravity/image-generator",
      &agy_caps(),
      &mask_req,
      &agy_only,
    )
    .unwrap_err();
    assert!(err_alone.contains("mask"), "{err_alone}");
    assert!(!err_alone.contains("try `model`"), "{err_alone}");

    // Size, task, and >3 images rejected with suggestion.
    let size_req = Input {
      size: Some("2K".into()),
      ..empty_input()
    };
    let err = validate_capabilities("antigravity/image-generator", &agy_caps(), &size_req, &both)
      .unwrap_err();
    assert!(
      err.contains("size") && err.contains("gemini/gemini-nano-banana-3"),
      "{err}"
    );

    let task_req = Input {
      task: Some("svg_layering".into()),
      ..empty_input()
    };
    let err = validate_capabilities("antigravity/image-generator", &agy_caps(), &task_req, &both)
      .unwrap_err();
    assert!(
      err.contains("task") && err.contains("gemini/gemini-nano-banana-3"),
      "{err}"
    );

    let many_req = Input {
      images: vec![
        "img:1".into(),
        "img:2".into(),
        "img:3".into(),
        "img:4".into(),
      ],
      ..empty_input()
    };
    let err = validate_capabilities("antigravity/image-generator", &agy_caps(), &many_req, &both)
      .unwrap_err();
    assert!(
      err.contains("at most 3") && err.contains("gemini/gemini-nano-banana-3"),
      "{err}"
    );

    // All of the above succeed on Gemini.
    for req in [&mask_req, &size_req, &task_req, &many_req] {
      assert!(validate_capabilities(DEFAULT_MODEL, &gemini_caps(), req, &both).is_ok());
    }
  }
}
