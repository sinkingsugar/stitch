//! `generate_image` (design §2.8, Images): any thread's model asks for an
//! image, made by an image backend of the node's providers (Gemini's image
//! models for now, `stitch_providers::images`). What it makes becomes the
//! calling turn's reply's attachments, as an image model's own images do
//! (the loop puts them there, `ToolOutcome::generated`), so the user gets
//! them in the reply and they replay to whatever model goes on, for edits.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use stitch_providers::ToolDef;
use stitch_providers::images::{ASPECT_RATIOS, BACKGROUNDS, ImageRequest, SIZES, TASKS};
use stitch_records::Attachment;
use stitch_store::BlobStore;

use crate::config::Config;
use crate::tools::{Spent, ToolOutcome};

/// The image model when `[images] model` names none.
pub const DEFAULT_MODEL: &str = "gemini/gemini-nano-banana-3";

/// Images given to the backend are fitted to this (preserving 1K/2K/4K inputs
/// for editing, masking, and 2K→8K upscaling).
const INPUT_SIDE: u32 = 4096;

/// The image model `generate_image` uses on this node (`provider/model`),
/// or `None` when none can be asked (no key for its provider, or a model
/// that makes no images): then the tool is not offered.
pub(crate) fn model(config: &Config, data: &std::path::Path) -> Option<String> {
  let model = config
    .images
    .as_ref()
    .and_then(|i| i.model.clone())
    .unwrap_or_else(|| DEFAULT_MODEL.into());
  let (provider, _, m) = config.resolve(data, Some(&model)).ok()?;
  (provider.has_key() && provider.makes_images(&m)).then_some(model)
}

pub(crate) fn definition(model: &str) -> ToolDef {
  ToolDef {
    name: "generate_image".into(),
    description: format!(
      "Make an image from a prompt, or edit images: name them by their IDs (`img:…`: the \
       user's, a tool's, or ones this tool made) in `images` and say what to change. Supports \
       transparent backgrounds (`background: \"transparent\"`), isolating objects, splitting \
       scenes into multiple layers (returns one image per layer), hard-mask edits (`mask`), \
       high resolution (`size`), upscaling (`task: \"upscale\"`), and layered SVGs (`task: \
       \"svg_layering\"`). Generated images are shown to the user in your reply, as files \
       they keep, and come back to you with their IDs and paths on disk. Uses {model} unless \
       `model` names another image model (`provider/model`)."
    ),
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
        "model": {"type": "string", "description": "Another image model, `provider/model`."}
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

  #[test]
  fn extensions_include_svg() {
    assert_eq!(extension("image/png"), "png");
    assert_eq!(extension("image/jpeg"), "jpg");
    assert_eq!(extension("image/webp"), "webp");
    assert_eq!(extension("image/gif"), "gif");
    assert_eq!(extension("image/svg+xml"), "svg");
  }
}
