//! Attached files as the provider asked can take them (design §2.3,
//! attachments). A provider that reads PDFs gets them whole. Any other
//! gets their first pages read as `view_file` reads them (their text, and
//! the pages that need seeing as images) and where the file is on this
//! machine; the other files it cannot read get their paths too.
//!
//! Only the request's copy of the messages is changed: never the loop's,
//! so a fallback to another model starts from the files again, nor the
//! transcript, which keeps no path of this machine.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use stitch_providers::{Content, FILE_NOTE, Message, Provider, Role};
use stitch_records::BlobHash;
use stitch_store::BlobStore;

use crate::web::files;

/// Pages of each PDF read here: `view_file`'s default.
const PAGES: usize = 10;
/// Characters of one PDF's text, at most (`view_file`'s), and at least
/// where the model's window is small.
const MAX_TEXT: usize = 32_000;
const MIN_TEXT: usize = 4_000;
/// One request carries the text of this many PDFs at their most, and this
/// many page images: the newest first, the others by their path alone.
const REQUEST_TEXTS: usize = 3;
const REQUEST_IMAGES: usize = 20;

/// A PDF as read: its text, and its pages rendered as (type, bytes).
#[derive(Debug)]
struct Pages {
  text: String,
  images: Vec<(String, Vec<u8>)>,
}

/// What was read, kept for the turn: its steps send the same files again.
#[derive(Default)]
pub(crate) struct Attached(HashMap<BlobHash, Arc<Pages>>);

/// Who a request goes to.
pub(crate) struct To<'a> {
  pub provider: &'a Provider,
  pub model: &'a str,
  pub blobs: &'a BlobStore,
  /// The model has `view_file`.
  pub view: bool,
  pub window: Option<u64>,
}

impl Attached {
  /// Makes `messages`, a request's own copy, what `to` can take.
  pub(crate) async fn prepare(&mut self, messages: &mut [Message], to: &To<'_>) {
    let reads_pdfs = to.provider.reads_pdfs();
    let small = crate::mobile::small(to.provider.kind());
    // A small (on-device) model takes neither many images nor much text.
    let images = !small && to.provider.takes_images();
    let per_pdf = if small {
      MIN_TEXT
    } else {
      // A character for each token of the window: about a third of it.
      to.window.map_or(MAX_TEXT, |w| {
        usize::try_from(w)
          .unwrap_or(MAX_TEXT)
          .clamp(MIN_TEXT, MAX_TEXT)
      })
    };
    let mut text_left = per_pdf * REQUEST_TEXTS;
    let mut images_left = REQUEST_IMAGES;
    let raw_from = raw_tool_results(messages, to);
    for (i, message) in messages.iter_mut().enumerate().rev() {
      if message.role != Role::User {
        continue;
      }
      let mut out = Vec::with_capacity(message.content.len());
      // Backwards, for the newest to be read first; turned round below.
      for content in std::mem::take(&mut message.content).into_iter().rev() {
        match content {
          Content::Document {
            media_type,
            name,
            data,
          } if media_type == "application/pdf" && !reads_pdfs => {
            let name = name.unwrap_or_else(|| "document.pdf".into());
            let path = stored(to.blobs, &data);
            let about = format!(
              "{FILE_NOTE}`{name}` (application/pdf, {} bytes)",
              data.len()
            );
            if raw_from.is_some_and(|from| i >= from) {
              // Agy passes a tool result's PDF on; the path is for when
              // it starts a new session instead, which passes none.
              out.push(Content::Text(format!("{about}{}]", at(&path, to.view))));
              out.push(Content::Document {
                media_type,
                name: Some(name),
                data,
              });
              continue;
            }
            if text_left < MIN_TEXT.min(per_pdf) {
              out.push(Content::Text(format!(
                "{about}: not read here, this request carries newer ones{}]",
                at(&path, to.view)
              )));
              continue;
            }
            let pages = self.read(path.clone(), data).await;
            let cap = per_pdf.min(text_left);
            let mut text: String = pages.text.chars().take(cap).collect();
            if text.len() < pages.text.len() {
              text.push_str(&format!("\n\n[… cut at {cap} characters]"));
            }
            text_left = text_left.saturating_sub(text.chars().count());
            let shown = if images {
              pages.images.len().min(images_left)
            } else {
              0
            };
            images_left -= shown;
            if shown < pages.images.len() {
              text = text.replace(
                "is also attached as an image",
                if shown == 0 {
                  "has more to see, not shown here"
                } else {
                  "has more to see, shown as an image only for the first such pages"
                },
              );
            }
            for (media_type, data) in pages.images[..shown].iter().rev() {
              out.push(Content::Image {
                media_type: media_type.clone(),
                data: data.clone(),
              });
            }
            out.push(Content::Text(format!(
              "{about}: this model takes no PDF files, so its first pages follow as read here{}]\
               \n\n{text}",
              at(&path, to.view)
            )));
          }
          Content::File {
            media_type,
            name,
            path,
            bytes,
          } if !to.provider.reads_file(to.model, &media_type) => {
            let name = name.unwrap_or_else(|| "attachment".into());
            let sound = media_type.starts_with("audio/");
            // Audio and video stay for the adapters that hear or see them
            // in the latest message; an on-device model refuses a file it
            // cannot take, and reads only WAV sound (`mobile::compact`).
            // Any other file is the note alone, not the adapter's too.
            let kept = if small {
              media_type == "audio/wav"
            } else {
              sound || media_type.starts_with("video/")
            };
            let cannot = if kept {
              ""
            } else {
              ": this model cannot read it"
            };
            out.push(Content::Text(format!(
              "{FILE_NOTE}`{name}` ({media_type}, {bytes} bytes){cannot}{}]",
              at(&path, to.view)
            )));
            if kept {
              out.push(Content::File {
                media_type,
                name: Some(name),
                path,
                bytes,
              });
            }
          }
          other => out.push(other),
        }
      }
      out.reverse();
      message.content = out;
    }
  }

  async fn read(&mut self, path: PathBuf, data: Vec<u8>) -> Arc<Pages> {
    let hash = BlobHash::of(&data);
    if let Some(pages) = self.0.get(&hash) {
      return pages.clone();
    }
    let pages = tokio::task::spawn_blocking(move || read_pages(path, data))
      .await
      .unwrap_or_else(|e| Pages {
        text: format!("The PDF could not be read: {e}"),
        images: Vec::new(),
      });
    let pages = Arc::new(pages);
    self.0.insert(hash, pages.clone());
    pages
  }
}

/// The first pages of a PDF, as `view_file` reads them.
fn read_pages(path: PathBuf, data: Vec<u8>) -> Pages {
  let failed = |text: String| Pages {
    text,
    images: Vec::new(),
  };
  if data.len() as u64 > files::MAX_DOWNLOAD {
    return failed(format!(
      "Not read: it is over {} MiB.",
      files::MAX_DOWNLOAD >> 20
    ));
  }
  let scratch = match tempfile::tempdir() {
    Ok(d) => d,
    Err(e) => return failed(format!("The PDF could not be read: {e}")),
  };
  let mut file = files::Fetched::local(path, data);
  file.mime = "application/pdf".into();
  let reading = files::read(&file, scratch.path(), (1, PAGES));
  // Its first line names the file, as the note before it does.
  let text = reading
    .text
    .split_once("\n\n")
    .map_or(reading.text.as_str(), |(_, rest)| rest)
    .to_owned();
  let images = reading
    .images
    .iter()
    .filter_map(|image| {
      let bytes = std::fs::read(&image.path).ok()?;
      let fitted = crate::images::fit(bytes, &image.media_type, None);
      Some((fitted.media_type, fitted.data))
    })
    .collect();
  Pages { text, images }
}

/// Where an attached file's bytes are on this machine: its blob, as every
/// attachment's are before it is sent.
fn stored(blobs: &BlobStore, data: &[u8]) -> PathBuf {
  blobs.path(&BlobHash::of(data))
}

fn at(path: &Path, view: bool) -> String {
  let path = path.display();
  if view {
    format!(
      ". It is on this machine at {path}: open it with view_file (a PDF's other pages with \
       start_page and max_pages)"
    )
  } else {
    format!(". It is on this machine at {path}")
  }
}

/// From which message on PDFs stay whole for a model that reads none in a
/// prompt but does in a tool's result: Antigravity's Gemini models, for
/// what arrived since the model last spoke, when that answers a call.
#[cfg(not(mobile))]
fn raw_tool_results(messages: &[Message], to: &To<'_>) -> Option<usize> {
  if to.provider.kind() != crate::antigravity::KIND || !crate::antigravity::reads_pdfs(to.model) {
    return None;
  }
  let from = messages
    .iter()
    .rposition(|m| m.role == Role::Assistant)
    .map_or(0, |i| i + 1);
  messages[from..]
    .iter()
    .flat_map(|m| &m.content)
    .any(|c| matches!(c, Content::ToolResult { .. }))
    .then_some(from)
}

/// No Antigravity on a phone.
#[cfg(mobile)]
fn raw_tool_results(_: &[Message], _: &To<'_>) -> Option<usize> {
  None
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::web::files::fixture_pdf as pdf;

  fn document(data: &[u8]) -> Content {
    Content::Document {
      media_type: "application/pdf".into(),
      name: Some("a.pdf".into()),
      data: data.to_vec(),
    }
  }

  fn openai(base: &str) -> Provider {
    Provider::OpenAi(stitch_providers::OpenAiCompat::new(base, None))
  }

  async fn prepared(provider: &Provider, model: &str, messages: Vec<Message>) -> Vec<Message> {
    let dir = tempfile::tempdir().unwrap();
    let blobs = BlobStore::open(dir.path()).unwrap();
    let mut out = messages.clone();
    let to = To {
      provider,
      model,
      blobs: &blobs,
      view: true,
      window: None,
    };
    Attached::default().prepare(&mut out, &to).await;
    out
  }

  fn texts(m: &Message) -> String {
    m.content
      .iter()
      .filter_map(|c| match c {
        Content::Text(t) => Some(t.as_str()),
        _ => None,
      })
      .collect::<Vec<_>>()
      .join("\n")
  }

  fn images(m: &[Message]) -> usize {
    m.iter()
      .flat_map(|m| &m.content)
      .filter(|c| matches!(c, Content::Image { .. }))
      .count()
  }

  fn documents(m: &[Message]) -> usize {
    m.iter()
      .flat_map(|m| &m.content)
      .filter(|c| matches!(c, Content::Document { .. }))
      .count()
  }

  #[tokio::test]
  async fn native_providers_keep_the_pdf_and_others_get_its_pages() {
    let asked = vec![Message::user(vec![document(&pdf(false))])];
    let claude = Provider::Anthropic(stitch_providers::Anthropic::new("k"));
    let openrouter = openai("https://openrouter.ai/api/v1");
    let responses = Provider::Responses(stitch_providers::Responses::new(
      "https://api.openai.com/v1",
      "k".into(),
    ));
    let gemini = Provider::Gemini(stitch_providers::Gemini::new("k"));
    for native in [&claude, &openrouter, &responses, &gemini] {
      assert_eq!(
        prepared(native, "m", asked.clone()).await,
        asked,
        "{native:?}"
      );
    }
    let xai = Provider::Responses(stitch_providers::Responses::new(
      "https://api.x.ai/v1",
      "k".into(),
    ));
    let moonshot = Provider::Anthropic(stitch_providers::Anthropic::moonshot(
      "k",
      "http://localhost",
    ));
    // A scanned page is seen as an image; DeepSeek takes none.
    for (other, seen) in [
      (&xai, 1),
      (&moonshot, 1),
      (&openai("http://localhost:11434/v1"), 1),
      (&openai(stitch_providers::DEEPSEEK_URL), 0),
    ] {
      let out = prepared(other, "m", asked.clone()).await;
      assert_eq!(documents(&out), 0, "{other:?}");
      assert_eq!(images(&out), seen, "{other:?}");
      let said = texts(&out[0]);
      assert!(
        said.contains("(no text layer)") && said.contains("open it with view_file"),
        "{said}"
      );
      assert_eq!(said.contains("is also attached as an image"), seen == 1);
    }
  }

  #[tokio::test]
  async fn a_broken_pdf_is_said_and_many_are_bounded() {
    let local = openai("http://localhost:11434/v1");
    let out = prepared(
      &local,
      "m",
      vec![Message::user(vec![document(b"%PDF-1.4 nothing else")])],
    )
    .await;
    assert!(texts(&out[0]).contains("could not be read"), "{out:?}");
    let many = (0..25)
      .map(|_| Message::user(vec![document(&pdf(false))]))
      .collect();
    let out = prepared(&local, "m", many).await;
    assert_eq!(images(&out), REQUEST_IMAGES);
    assert_eq!(images(&out[24..]), 1, "the newest is seen");
    assert_eq!(images(&out[..5]), 0);
  }

  #[cfg(not(mobile))]
  #[tokio::test]
  async fn antigravitys_gemini_keeps_a_tool_results_pdf() {
    let provider = crate::antigravity::provider(Path::new("/nonexistent"), None);
    let messages = vec![
      Message::user(vec![document(&pdf(true))]),
      Message {
        role: Role::Assistant,
        content: vec![Content::Text("reading".into())],
        native: None,
      },
      Message::user(vec![
        Content::ToolResult {
          id: "c1".into(),
          output: "ok".into(),
          is_error: false,
        },
        document(&pdf(true)),
      ]),
    ];
    let out = prepared(&provider, "gemini-3.8-flash", messages.clone()).await;
    assert_eq!(documents(&out[..1]), 0);
    assert_eq!(documents(&out[2..]), 1);
    let out = prepared(&provider, "claude-sonnet-4-6", messages).await;
    assert_eq!(documents(&out), 0);
  }
}
