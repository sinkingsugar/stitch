//! What of a thread's messages an agy session already holds, and what to
//! send it next: the pure part of the bridge.
//!
//! A session reflects a prefix of Stitch's messages, kept as one
//! fingerprint per message. A request whose messages start with that
//! prefix goes on in the session: the answer to the call agy is waiting
//! on, or a new prompt of the user messages after it. Anything else (a
//! rewind, a compaction, messages from another provider, a turn cut off)
//! starts a fresh session, its first prompt carrying the earlier
//! conversation as a transcript.

use base64::Engine as _;
use serde_json::{Value, json};
use stitch_providers::{Content, Message, Role};

/// The most of one tool result a transcript carries.
const RESULT_MAX: usize = 8_000;

/// A message's fingerprint: what stays the same when the node rebuilds
/// the message from its records. The model's turns by their text and the
/// IDs of their calls (the text is what this bridge returned); the user's
/// by the IDs of the results they carry, and their place in the sequence
/// (their text may gain notes as they are rebuilt: a pause's time, recalled
/// memories).
pub fn fingerprint(m: &Message) -> u64 {
  let mut h = blake3::Hasher::new();
  match m.role {
    Role::Assistant => {
      h.update(b"a\0");
      let text: String = m
        .content
        .iter()
        .filter_map(|c| match c {
          // The node adds the lines naming images a tool made for the
          // reply after the turn was returned.
          Content::Text(t) if !t.starts_with("[image ") => Some(t.as_str()),
          _ => None,
        })
        .collect();
      h.update(text.trim().as_bytes());
      for c in &m.content {
        if let Content::ToolCall { id, .. } = c {
          h.update(b"\0c");
          h.update(id.as_bytes());
        }
      }
    }
    Role::User => {
      h.update(b"u\0");
      for c in &m.content {
        if let Content::ToolResult { id, .. } = c {
          h.update(b"\0r");
          h.update(id.as_bytes());
        }
      }
    }
  }
  let bytes = h.finalize();
  u64::from_le_bytes(bytes.as_bytes()[..8].try_into().expect("8 bytes"))
}

pub fn fingerprints(messages: &[Message]) -> Vec<u64> {
  messages.iter().map(fingerprint).collect()
}

/// A block of a prompt (ACP's `ContentBlock`) or of a tool's result
/// (MCP's content): the two protocols share these shapes.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
  Text(String),
  Image {
    media_type: String,
    data: Vec<u8>,
  },
  /// A file embedded whole (a PDF): a `resource` with its bytes.
  Document {
    media_type: String,
    name: Option<String>,
    data: Vec<u8>,
  },
}

impl Block {
  pub fn to_acp(&self) -> Value {
    let b64 = |d: &[u8]| base64::engine::general_purpose::STANDARD.encode(d);
    match self {
      Block::Text(t) => json!({"type": "text", "text": t}),
      Block::Image { media_type, data } => json!({
        "type": "image",
        "mimeType": media_type,
        "data": b64(data),
      }),
      Block::Document {
        media_type,
        name,
        data,
      } => json!({
        "type": "resource",
        "resource": {
          "uri": format!("file:///{}", name.as_deref().unwrap_or("attachment")),
          "mimeType": media_type,
          "blob": b64(data),
        },
      }),
    }
  }
}

/// Whether `model` reads PDFs embedded (`resource` blocks) through agy:
/// Gemini's do; for others (Claude's) agy saves the file and names its
/// path, which the model cannot open here (agy's own tools are refused),
/// so they get the note naming it (checked live, 2026-11-28).
pub fn reads_pdfs(model: &str) -> bool {
  model.starts_with("gemini")
}

/// The node's line naming an image it carries (`[image img:… …]`), and a
/// tool's label before its images (`From view_file (call c1), …:`).
fn names_media(t: &str) -> bool {
  t.starts_with("[image ") || (t.starts_with("From ") && t.contains("(call "))
}

/// Content that rides with a tool's result: images (and PDFs, `pdfs`)
/// as blocks, each with the lines naming it; what agy cannot take (another
/// image type, audio, video) as a note. Other text is returned apart.
fn split_media(content: &[Content], pdfs: bool) -> (Vec<Block>, Vec<Content>) {
  let mut blocks = Vec::new();
  let mut other = Vec::new();
  let mut labels: Vec<String> = Vec::new();
  let flush_labels = |labels: &mut Vec<String>, other: &mut Vec<Content>| {
    other.extend(labels.drain(..).map(Content::Text));
  };
  for c in content {
    match c {
      Content::Text(t) if names_media(t) => labels.push(t.clone()),
      // The node's line about a file, or a PDF's pages: with the files.
      Content::Text(t) if t.starts_with(stitch_providers::FILE_NOTE) => {
        blocks.extend(labels.drain(..).map(Block::Text));
        blocks.push(Block::Text(t.clone()));
      }
      Content::Image { media_type, data } => {
        blocks.extend(labels.drain(..).map(Block::Text));
        let t = stitch_providers::media::image_type(media_type, data);
        if stitch_providers::media::PROVIDER_IMAGES.contains(&t) {
          blocks.push(Block::Image {
            media_type: t.to_owned(),
            data: data.clone(),
          });
        } else {
          blocks.push(Block::Text(format!(
            "[an image ({t}, {} bytes) this model cannot read]",
            data.len()
          )));
        }
      }
      Content::Document {
        media_type,
        name,
        data,
      } if pdfs && media_type == "application/pdf" => {
        blocks.extend(labels.drain(..).map(Block::Text));
        blocks.push(Block::Document {
          media_type: media_type.clone(),
          name: name.clone(),
          data: data.clone(),
        });
      }
      c @ (Content::Document { .. } | Content::File { .. }) => {
        blocks.extend(labels.drain(..).map(Block::Text));
        blocks.push(Block::Text(text_of(std::slice::from_ref(c))));
      }
      other_content => {
        flush_labels(&mut labels, &mut other);
        other.push(other_content.clone());
      }
    }
  }
  flush_labels(&mut labels, &mut other);
  (blocks, other)
}

/// What a request asks of the session.
#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
  /// The result of the call agy waits on: answer it and stream on.
  /// The blocks after its text: the images (and PDFs) it returned, each
  /// with the line naming it.
  Answer {
    output: String,
    is_error: bool,
    attached: Vec<Block>,
  },
  /// A new prompt in the same session.
  Prompt(Vec<Block>),
  /// A fresh session, its first prompt these blocks; why, for the log.
  Fresh { blocks: Vec<Block>, why: String },
}

/// What to do with `messages`, given the fingerprints the session holds
/// (`None`: no session) and the call agy waits on, if any.
/// `pdfs`: whether the model reads PDFs (`reads_pdfs`).
pub fn plan(
  synced: Option<&[u64]>,
  pending: Option<&str>,
  messages: &[Message],
  pdfs: bool,
) -> Plan {
  let fresh = |why: &str| Plan::Fresh {
    blocks: fresh_prompt(messages),
    why: why.to_owned(),
  };
  let Some(synced) = synced else {
    return fresh("no session");
  };
  let fps = fingerprints(messages);
  if !fps.starts_with(synced) {
    return fresh("the conversation is not the session's");
  }
  let rest = &messages[synced.len()..];
  if rest.is_empty() {
    return fresh("nothing new to send");
  }
  if rest.iter().any(|m| m.role == Role::Assistant) {
    return fresh("a model's turn the session did not make");
  }
  match pending {
    Some(call) => {
      let mut answer = None;
      let mut extra = Vec::new();
      for (i, m) in rest.iter().enumerate() {
        for c in &m.content {
          match c {
            Content::ToolResult {
              id,
              output,
              is_error,
            } if i == 0 && id == call && answer.is_none() => {
              answer = Some((output.clone(), *is_error));
            }
            Content::ToolResult { .. } => return fresh("a result of a call agy did not make"),
            other => extra.push(other.clone()),
          }
        }
      }
      let Some((mut output, is_error)) = answer else {
        return fresh("the waiting call got no result");
      };
      // Images a tool made for the reply (`generate_image`) are the call's
      // message's, after the call; a tool's other images come after its
      // result. Both go with the result.
      let mut made = Vec::new();
      if let Some(m) = synced.len().checked_sub(1).and_then(|i| messages.get(i)) {
        let after = m
          .content
          .iter()
          .position(|c| matches!(c, Content::ToolCall { id, .. } if id == call));
        if let Some(i) = after {
          made.extend(
            m.content[i + 1..]
              .iter()
              .filter(|c| match c {
                Content::Text(t) => names_media(t),
                Content::ToolCall { .. } => false,
                _ => true,
              })
              .cloned(),
          );
        }
      }
      let (mut attached, _) = split_media(&made, pdfs);
      let (blocks, extra) = split_media(&extra, pdfs);
      attached.extend(blocks);
      let said = text_of(&extra);
      if !said.trim().is_empty() {
        output
          .push_str("\n\n[Not part of the tool's output: a message that arrived while it ran.]\n");
        output.push_str(said.trim());
      }
      Plan::Answer {
        output,
        is_error,
        attached,
      }
    }
    None => {
      if rest
        .iter()
        .flat_map(|m| &m.content)
        .any(|c| matches!(c, Content::ToolResult { .. }))
      {
        return fresh("results of calls agy is not waiting on");
      }
      Plan::Prompt(blocks_of(rest))
    }
  }
}

/// The most of a prompt's text a fresh session's first prompt sends. agy
/// passes on about 191 KB of a prompt's text (its text blocks joined) and
/// cuts the rest off its end (`<truncated N bytes>`; measured 2026-12-07,
/// agy 1.5.x, `live_agy.rs`), so a fresh session's new message, which
/// comes last, was lost whenever the transcript before it was longer
/// (issue 2026-12-07T091259Z-gamer-im4j). Kept well under it.
pub const PROMPT_MAX: usize = 160_000;

/// The least of the transcript a fresh prompt carries, however long the
/// new messages are.
const TRANSCRIPT_MIN: usize = 4_000;

/// The first prompt of a fresh session: the conversation before the last
/// run of the user's messages as a transcript, then those messages; the
/// whole within `PROMPT_MAX`, the transcript keeping its latest messages
/// and saying how to read the ones it leaves out.
pub fn fresh_prompt(messages: &[Message]) -> Vec<Block> {
  let mut start = messages.len();
  while start > 0 {
    let m = &messages[start - 1];
    if m.role == Role::User
      && !m
        .content
        .iter()
        .any(|c| matches!(c, Content::ToolResult { .. }))
    {
      start -= 1;
    } else {
      break;
    }
  }
  let (earlier, new) = messages.split_at(start);
  let tail = if new.is_empty() {
    vec![Block::Text("Go on from where the transcript ends.".into())]
  } else {
    blocks_of(new)
  };
  let mut blocks = Vec::new();
  if !earlier.is_empty() {
    let new_len: usize = tail
      .iter()
      .map(|b| match b {
        Block::Text(t) => t.len(),
        _ => 0,
      })
      .sum();
    let budget = PROMPT_MAX.saturating_sub(new_len).max(TRANSCRIPT_MIN);
    blocks.push(Block::Text(transcript_within(earlier, budget)));
  }
  blocks.extend(tail);
  blocks
}

const HEAD: &str = "[Stitch: this conversation began before this session. What was said so far, as a \
                    transcript; the conversation goes on after it.]\n";
const END: &str = "\n[End of the transcript.]";

/// Messages as a transcript in text: who said what, the calls made and
/// their results (long ones cut).
pub fn transcript(messages: &[Message]) -> String {
  let mut out = String::from(HEAD);
  for e in entries(messages) {
    out.push_str(&e);
  }
  out.push_str(END);
  out
}

/// `transcript`, within `max` bytes: its latest messages, the earlier
/// ones left out with a note saying so and where to read them (the
/// thread's own record, `read_thread`); a latest message longer than
/// all of it keeps its end.
pub fn transcript_within(messages: &[Message], max: usize) -> String {
  let whole = transcript(messages);
  if whole.len() <= max {
    return whole;
  }
  let entries = entries(messages);
  // The head that says what was left out, at its longest.
  let note = |left: usize| {
    format!(
      "[Stitch: this conversation began before this session. Its first {left} messages \
       are left out here, since this prompt's length is limited: read them with \
       `read_thread` on this thread (its ID is in your instructions) when you need what \
       was said or done there. What was said since, as a transcript; the conversation \
       goes on after it.]\n"
    )
  };
  let room = max.saturating_sub(note(messages.len()).len() + END.len());
  let mut used = 0;
  let mut from = entries.len();
  while from > 0 && used + entries[from - 1].len() <= room {
    from -= 1;
    used += entries[from].len();
  }
  let mut body = String::new();
  if from == entries.len() {
    // Not even the latest message fits: its end.
    let last = &entries[entries.len() - 1];
    // Room for the line saying so, its number at its longest.
    let marker = format!("\n[… the first {} bytes of this message cut]", last.len()).len();
    let mut cut = last.len() - room.saturating_sub(marker).min(last.len());
    while !last.is_char_boundary(cut) {
      cut += 1;
    }
    body.push_str(&format!("\n[… the first {cut} bytes of this message cut]"));
    body.push_str(&last[cut..]);
    from = entries.len() - 1;
  } else {
    for e in &entries[from..] {
      body.push_str(e);
    }
  }
  // One entry per message: `from` messages are left out.
  format!("{}{body}{END}", note(from))
}

/// Each message as the transcript says it (one entry per message).
fn entries(messages: &[Message]) -> Vec<String> {
  let mut names = std::collections::HashMap::new();
  for m in messages {
    for c in &m.content {
      if let Content::ToolCall { id, name, .. } = c {
        names.insert(id.as_str(), name.as_str());
      }
    }
  }
  let mut all = Vec::with_capacity(messages.len());
  for m in messages {
    let mut out = String::new();
    let who = match m.role {
      Role::User => "User",
      Role::Assistant => "Assistant",
    };
    let mut text = Vec::new();
    for c in &m.content {
      match c {
        Content::ToolCall { name, input, .. } => {
          flush(&mut out, who, &mut text);
          out.push_str(&format!(
            "\nAssistant called the tool `{name}` with {input}\n"
          ));
        }
        Content::ToolResult {
          id,
          output,
          is_error,
        } => {
          flush(&mut out, who, &mut text);
          let name = names.get(id.as_str()).copied().unwrap_or("a tool");
          let failed = if *is_error { " (failed)" } else { "" };
          out.push_str(&format!(
            "\nResult of `{name}`{failed}:\n{}\n",
            cut(output, RESULT_MAX)
          ));
        }
        other => text.push(other.clone()),
      }
    }
    flush(&mut out, who, &mut text);
    all.push(out);
  }
  all
}

fn flush(out: &mut String, who: &str, text: &mut Vec<Content>) {
  let t = text_of(text);
  text.clear();
  if !t.trim().is_empty() {
    out.push_str(&format!("\n{who}:\n{}\n", t.trim()));
  }
}

/// `s` cut to at most `max` bytes (at a character boundary), saying so.
fn cut(s: &str, max: usize) -> String {
  if s.len() <= max {
    return s.to_owned();
  }
  let mut end = max;
  while !s.is_char_boundary(end) {
    end -= 1;
  }
  format!("{}\n[… {} more bytes cut]", &s[..end], s.len() - end)
}

/// Content as text: images and files named, not carried.
pub fn text_of(content: &[Content]) -> String {
  let mut parts = Vec::new();
  for c in content {
    match c {
      Content::Text(t) | Content::Developer(t) => parts.push(t.clone()),
      Content::Image { media_type, .. } => parts.push(format!("[an image ({media_type})]")),
      Content::Document {
        media_type, name, ..
      }
      | Content::File {
        media_type, name, ..
      } => parts.push(format!(
        "[attached `{}` ({media_type}): this model cannot read it]",
        name.as_deref().unwrap_or("a file")
      )),
      Content::ToolCall { name, input, .. } => {
        parts.push(format!("[called `{name}` with {input}]"))
      }
      Content::ToolResult { output, .. } => parts.push(output.clone()),
    }
  }
  parts.join("\n\n")
}

/// The user's messages as prompt blocks: text joined, images as images,
/// files as notes: agy passes a prompt's embedded PDF (`resource`) to no
/// model (checked live, 2026-11-28), where a tool result's reaches
/// Gemini's.
pub fn blocks_of(messages: &[Message]) -> Vec<Block> {
  let mut blocks: Vec<Block> = Vec::new();
  let mut text = Vec::new();
  let push = |blocks: &mut Vec<Block>, text: &mut Vec<Content>, b: Block| {
    if !text.is_empty() {
      blocks.push(Block::Text(text_of(text)));
      text.clear();
    }
    blocks.push(b);
  };
  for m in messages {
    for c in &m.content {
      match c {
        Content::Image { media_type, data }
          if stitch_providers::media::PROVIDER_IMAGES
            .contains(&stitch_providers::media::image_type(media_type, data)) =>
        {
          let b = Block::Image {
            media_type: stitch_providers::media::image_type(media_type, data).to_owned(),
            data: data.clone(),
          };
          push(&mut blocks, &mut text, b);
        }
        other => text.push(other.clone()),
      }
    }
  }
  if !text.is_empty() {
    blocks.push(Block::Text(text_of(&text)));
  }
  if blocks.is_empty() {
    blocks.push(Block::Text("(an empty message)".into()));
  }
  blocks
}

#[cfg(test)]
mod tests {
  use super::*;

  fn user(t: &str) -> Message {
    Message::user(vec![Content::Text(t.into())])
  }
  fn assistant(content: Vec<Content>) -> Message {
    Message {
      role: Role::Assistant,
      content,
      native: None,
    }
  }
  fn call(id: &str) -> Content {
    Content::ToolCall {
      id: id.into(),
      name: "shell_run".into(),
      input: json!({"command": "ls"}),
    }
  }
  fn result(id: &str, out: &str) -> Content {
    Content::ToolResult {
      id: id.into(),
      output: out.into(),
      is_error: false,
    }
  }

  #[test]
  fn a_new_user_message_is_prompted_in_the_same_session() {
    let mut m = vec![user("hi"), assistant(vec![Content::Text("hello".into())])];
    let synced = fingerprints(&m);
    m.push(user("next"));
    assert_eq!(
      plan(Some(&synced), None, &m, true),
      Plan::Prompt(vec![Block::Text("next".into())])
    );
  }

  #[test]
  fn the_waiting_call_gets_its_result_and_the_steering_after_it() {
    let mut m = vec![
      user("list"),
      assistant(vec![Content::Text("Looking.".into()), call("c1")]),
    ];
    let synced = fingerprints(&m);
    m.push(Message::user(vec![result("c1", "a\nb")]));
    m.push(user("also check c"));
    match plan(Some(&synced), Some("c1"), &m, true) {
      Plan::Answer {
        output, is_error, ..
      } => {
        assert!(!is_error);
        assert!(output.starts_with("a\nb\n\n[Not part of the tool's output"));
        assert!(output.ends_with("also check c"));
      }
      other => panic!("{other:?}"),
    }
    // Without steering, the result alone.
    let m2 = &m[..3];
    assert_eq!(
      plan(Some(&synced), Some("c1"), m2, true),
      Plan::Answer {
        output: "a\nb".into(),
        is_error: false,
        attached: Vec::new(),
      }
    );
    // Another call's result: a fresh session.
    assert!(matches!(
      plan(Some(&synced), Some("c2"), m2, true),
      Plan::Fresh { .. }
    ));
  }

  #[test]
  fn a_rewind_or_a_compaction_starts_fresh_with_the_transcript() {
    let m = vec![
      user("hi"),
      assistant(vec![Content::Text("hello".into()), call("c1")]),
      Message::user(vec![result("c1", "files")]),
      assistant(vec![Content::Text("done".into())]),
    ];
    let synced = fingerprints(&m);
    // Rewound: the last reply gone, another message instead.
    let mut r = m[..3].to_vec();
    r.push(assistant(vec![Content::Text("other".into())]));
    r.push(user("again"));
    match plan(Some(&synced), None, &r, true) {
      Plan::Fresh { blocks, .. } => {
        let Block::Text(t) = &blocks[0] else { panic!() };
        assert!(t.contains("User:\nhi"));
        assert!(t.contains("Assistant called the tool `shell_run` with {\"command\":\"ls\"}"));
        assert!(t.contains("Result of `shell_run`:\nfiles"));
        assert!(t.contains("Assistant:\nother"));
        assert_eq!(blocks[1], Block::Text("again".into()));
      }
      other => panic!("{other:?}"),
    }
    // Compacted: a summary first.
    let c = vec![user("[summary] …"), user("go on")];
    assert!(matches!(
      plan(Some(&synced), None, &c, true),
      Plan::Fresh { .. }
    ));
  }

  #[test]
  fn a_long_history_keeps_the_new_message_and_the_latest_turns() {
    // Issue im4j: ~930 KB of transcript, agy kept its first ~40 KB and
    // the new message, last, was lost.
    let mut m = Vec::new();
    for i in 0..400 {
      m.push(user(&format!("question {i}")));
      m.push(assistant(vec![
        Content::Text(format!("answer {i}")),
        call(&format!("c{i}")),
      ]));
      m.push(Message::user(vec![result(
        &format!("c{i}"),
        &format!("output {i} {}", "y".repeat(RESULT_MAX)),
      )]));
      m.push(assistant(vec![Content::Text(format!("done {i}"))]));
    }
    m.push(user("let the ops thread know"));
    assert!(transcript(&m).len() > 3_000_000);
    let blocks = fresh_prompt(&m);
    let total: usize = blocks
      .iter()
      .map(|b| match b {
        Block::Text(t) => t.len(),
        _ => 0,
      })
      .sum();
    assert!(total <= PROMPT_MAX, "{total}");
    assert_eq!(
      blocks.last(),
      Some(&Block::Text("let the ops thread know".into()))
    );
    let Block::Text(t) = &blocks[0] else { panic!() };
    assert!(t.contains("done 399"), "the latest turn kept");
    assert!(!t.contains("question 0\n"), "the oldest left out");
    assert!(t.contains("are left out here") && t.contains("read_thread"));
    assert!(t.ends_with("[End of the transcript.]"));
    // A short history goes whole.
    let short = vec![
      user("hi"),
      assistant(vec![Content::Text("hello".into())]),
      user("again"),
    ];
    let Block::Text(t) = &fresh_prompt(&short)[0] else {
      panic!()
    };
    assert_eq!(*t, transcript(&short[..2]));
    // A latest message longer than the budget keeps its end.
    let huge = vec![
      assistant(vec![Content::Text(format!(
        "{}TAIL",
        "z".repeat(PROMPT_MAX * 2)
      ))]),
      user("next"),
    ];
    let b = fresh_prompt(&huge);
    let Block::Text(t) = &b[0] else { panic!() };
    assert!(t.len() <= PROMPT_MAX && t.contains("TAIL") && t.contains("bytes of this message cut"));
    assert_eq!(b[1], Block::Text("next".into()));
  }

  #[test]
  fn texts_of_user_messages_do_not_count_but_the_models_do() {
    // A user message rebuilt with a time note is still the same message.
    let a = vec![user("hi"), assistant(vec![Content::Text("hello".into())])];
    let b = vec![
      user("[2 hours later]\nhi"),
      assistant(vec![Content::Text("hello\n".into())]),
    ];
    assert_eq!(fingerprints(&a), fingerprints(&b));
    let c = vec![user("hi"), assistant(vec![Content::Text("bye".into())])];
    assert_ne!(fingerprints(&a), fingerprints(&c));
  }

  #[test]
  fn long_results_are_cut_and_images_named() {
    let long = "x".repeat(RESULT_MAX + 10);
    let t = transcript(&[
      assistant(vec![call("c")]),
      Message::user(vec![
        result("c", &long),
        Content::Image {
          media_type: "image/png".into(),
          data: vec![1],
        },
      ]),
    ]);
    assert!(t.contains("[… 10 more bytes cut]"));
    assert!(t.contains("[an image (image/png)]"));
    // A new message's images go as images.
    let b = blocks_of(&[Message::user(vec![
      Content::Text("see".into()),
      Content::Image {
        media_type: "image/png".into(),
        data: vec![1, 2],
      },
    ])]);
    assert_eq!(b.len(), 2);
    assert_eq!(b[1].to_acp()["type"], "image");
  }

  #[test]
  fn a_line_about_a_file_stays_with_the_tools_result() {
    let mut m = vec![user("look"), assistant(vec![call("c1")])];
    let synced = fingerprints(&m);
    let note = format!("{}`a.pdf`: its pages]", stitch_providers::FILE_NOTE);
    m.push(Message::user(vec![result("c1", "shown")]));
    m.push(Message::user(vec![Content::Text(note.clone())]));
    let Plan::Answer {
      output, attached, ..
    } = plan(Some(&synced), Some("c1"), &m, false)
    else {
      panic!()
    };
    assert_eq!(output, "shown");
    assert_eq!(attached, [Block::Text(note)]);
  }

  #[test]
  fn a_tools_images_and_pdfs_ride_with_its_result() {
    let png = Content::Image {
      media_type: "image/png".into(),
      data: b"\x89PNG\r\n\x1a\n....".to_vec(),
    };
    let pdf = Content::Document {
      media_type: "application/pdf".into(),
      name: Some("a.pdf".into()),
      data: b"%PDF-1.4".to_vec(),
    };
    let made = Content::Image {
      media_type: "image/png".into(),
      data: b"\x89PNG\r\n\x1a\nmade".to_vec(),
    };
    let mut m = vec![
      user("look"),
      assistant(vec![Content::Text("Looking.".into()), call("c1")]),
    ];
    let synced = fingerprints(&m);
    // `generate_image`'s images, added to the call's message by the node:
    // the turn is still the session's.
    m[1]
      .content
      .push(Content::Text("[image img:1234abcd]".into()));
    m[1].content.push(made.clone());
    assert_eq!(fingerprints(&m), synced);
    m.push(Message::user(vec![result("c1", "shown")]));
    m.push(Message::user(vec![
      Content::Text("From view_file (call c1), a.png:".into()),
      Content::Text("[image img:5678]".into()),
      png.clone(),
      Content::Text("From view_file (call c1):".into()),
      pdf.clone(),
    ]));
    m.push(user("and quickly"));
    let Plan::Answer {
      output, attached, ..
    } = plan(Some(&synced), Some("c1"), &m, true)
    else {
      panic!()
    };
    assert!(output.starts_with("shown\n\n[Not part"));
    assert!(output.ends_with("and quickly"));
    let kinds: Vec<String> = attached
      .iter()
      .map(|b| b.to_acp()["type"].as_str().unwrap().to_owned())
      .collect();
    assert_eq!(
      kinds,
      ["text", "image", "text", "text", "image", "text", "resource"]
    );
    assert_eq!(attached[0], Block::Text("[image img:1234abcd]".into()));
    let res = attached[6].to_acp();
    assert_eq!(res["resource"]["mimeType"], "application/pdf");
    assert_eq!(res["resource"]["uri"], "file:///a.pdf");
    // A model that does not read PDFs: the note.
    let Plan::Answer { attached, .. } = plan(Some(&synced), Some("c1"), &m, false) else {
      panic!()
    };
    assert!(
      matches!(&attached[6], Block::Text(t) if t.contains("cannot read")),
      "{:?}",
      attached[6]
    );
    assert!(reads_pdfs("gemini-3.8-flash") && !reads_pdfs("claude-sonnet-4-6"));
  }
}
