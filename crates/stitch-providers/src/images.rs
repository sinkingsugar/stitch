//! Image generation behind one shape (design §2.8, Images), for the
//! node's `generate_image` tool: a prompt, the images it works from (to
//! edit or to follow), an aspect ratio. Each provider kind that makes
//! images answers it its own way; Gemini's image models are the first.
//! Another backend (OpenAI's Images API, xAI's) is one more arm in
//! [`Provider::generate_image`] and [`Provider::makes_images`]; the node's
//! tool, its result and the app's image views stay as they are.

use crate::{Content, Error, Provider, Result, Usage};

/// What to make.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageRequest {
  /// The provider's model, without the provider's name.
  pub model: String,
  pub prompt: String,
  /// Images to work from, in order: `(media type, bytes)`.
  pub images: Vec<(String, Vec<u8>)>,
  /// `1:1`, `16:9`, …; `None` leaves the model's.
  pub aspect_ratio: Option<String>,
  /// Resolution preset (`1K`, `2K`, `4K`, `8K`); `None` leaves the model's.
  pub size: Option<String>,
  /// Background transparency (`auto`, `opaque`, `transparent`); `None` leaves the model's.
  pub background: Option<String>,
  /// Binary PNG mask over `images[0]` (`(media type, bytes)`): white = edit, black = keep.
  pub mask: Option<(String, Vec<u8>)>,
  /// Specialized task (`upscale`, `svg_layering`); `None` lets the model decide.
  pub task: Option<String>,
}

/// What came back.
#[derive(Clone, Debug, PartialEq)]
pub struct Generated {
  pub model: String,
  /// `(media type, bytes)`, in the order made.
  pub images: Vec<(String, Vec<u8>)>,
  /// What the model said with them.
  pub text: String,
  pub usage: Usage,
}

/// The aspect ratios the tool offers (Gemini's).
pub const ASPECT_RATIOS: &[&str] = &[
  "1:1", "1:4", "4:1", "1:8", "8:1", "2:3", "3:2", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9",
  "21:9",
];

/// Resolution presets the tool offers (`imageConfig.imageSize`).
pub const SIZES: &[&str] = &["1K", "2K", "4K", "8K"];

/// Background modes the tool offers (`imageConfig.background`).
pub const BACKGROUNDS: &[&str] = &["auto", "opaque", "transparent"];

/// Specialized image tasks (`imageConfig.task`).
pub const TASKS: &[&str] = &["upscale", "svg_layering"];

/// What an image model supports, used to advertise available models to the
/// calling model and reject unsupported parameters before calling the backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageCapabilities {
  /// Short 1-line hint shown in `generate_image`'s model menu.
  pub note: &'static str,
  /// Supported `aspect_ratio` values (empty = not configurable).
  pub aspect_ratios: &'static [&'static str],
  /// Supported `size` presets (`1K`, `2K`, `4K`, `8K`; empty = not configurable).
  pub sizes: &'static [&'static str],
  /// Supported `background` modes (`auto`, `opaque`, `transparent`; empty = not configurable).
  pub backgrounds: &'static [&'static str],
  /// Whether binary PNG `mask` editing is supported.
  pub mask: bool,
  /// Supported `task` values (`upscale`, `svg_layering`; empty = none).
  pub tasks: &'static [&'static str],
  /// Maximum number of input images in `images` (`None` = no backend cap enforced here).
  pub max_images: Option<usize>,
}

/// An image model a provider offers, with its capabilities.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageModel {
  /// Model ID without provider prefix (e.g. `gemini-nano-banana-3`, `image-generator`).
  pub id: String,
  pub capabilities: ImageCapabilities,
}

impl Provider {
  /// Primary image models this provider offers, with their capabilities.
  pub fn image_models(&self) -> Vec<ImageModel> {
    match self {
      Provider::Gemini(_) => crate::gemini::image_models(),
      Provider::External(p) => p.image_models(),
      _ => Vec::new(),
    }
  }

  /// Whether `model` of this provider makes images.
  pub fn makes_images(&self, model: &str) -> bool {
    match self {
      Provider::Gemini(_) => crate::gemini::makes_images(model),
      Provider::External(p) => p.makes_images(model),
      _ => false,
    }
  }

  /// What `model` of this provider supports, if it makes images.
  pub fn image_capabilities(&self, model: &str) -> Option<ImageCapabilities> {
    match self {
      Provider::Gemini(_) => crate::gemini::image_capabilities(model),
      Provider::External(p) => p.image_capabilities(model),
      _ => None,
    }
  }

  /// Makes images, where this kind of provider can.
  pub async fn generate_image(&self, r: &ImageRequest) -> Result<Generated> {
    let response = match self {
      Provider::Gemini(p) => p.generate_image(r).await?,
      Provider::External(p) => return p.generate_image(r).await,
      other => {
        return Err(Error::Protocol {
          provider: other.kind(),
          message: "this kind of provider makes no images".into(),
        });
      }
    };
    let text = response.text();
    let images = response
      .content
      .into_iter()
      .filter_map(|c| match c {
        Content::Image { media_type, data } => Some((media_type, data)),
        _ => None,
      })
      .collect();
    Ok(Generated {
      model: response.model,
      images,
      text,
      usage: response.usage,
    })
  }
}
