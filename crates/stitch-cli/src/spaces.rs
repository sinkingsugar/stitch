//! `stitch space`: the node's spaces from a terminal (docs/spaces.md). The
//! node does all of it and refuses a thread's commands; what is here shows
//! it, and asks the person before a publication.
//!
//! Text from a space or a draft is shown inert: what a terminal would act
//! on or hide is written out, and every line of a body is marked, so it
//! cannot pass for the lines around it.

use std::io::{BufRead, IsTerminal, Write};

use clap::Subcommand;
use serde::de::DeserializeOwned;
use stitch_node::api::{Reply, Request, SpaceOp};
use stitch_node::client::Client;
use stitch_node::spaces::{Hit, MemberLine, Preview, Published, Record, SpaceInfo, SpaceLine};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum SpaceCommand {
  /// Start a space. Only you are in it; nothing is shared.
  Create {
    /// What it is called here.
    name: String,
    /// Your name in it, for good: its members see it.
    #[arg(long = "as")]
    as_name: String,
  },
  /// The spaces here.
  Ls,
  /// A space: you and its members.
  Show { space: String },
  /// Freeze a post for review, and show what would be published. Nothing
  /// is published.
  Draft {
    space: String,
    /// The text, or `@file`.
    text: String,
    #[arg(long)]
    title: Option<String>,
    /// The record it replies to (the start of its ID).
    #[arg(long)]
    reply_to: Option<String>,
    /// An attempt: what was tried, where, and what happened.
    #[arg(long)]
    attempt: bool,
    /// The commit concerned.
    #[arg(long)]
    commit: Option<String>,
  },
  /// What a draft would publish.
  Preview { draft: String },
  /// Show a draft, ask, and publish it. In a terminal only.
  Publish { draft: String },
  /// Drop a draft. What was published stays.
  Discard { draft: String },
  /// The posts whose title or text has every word.
  Search {
    space: String,
    #[arg(required = true)]
    query: Vec<String>,
    #[arg(long, default_value_t = 20)]
    limit: usize,
  },
  /// A record, with the replies to it.
  Read { space: String, record: String },
}

/// `text` with what a terminal would act on, or not show, written out.
fn visible(text: &str, lines: bool) -> String {
  let mut out = String::with_capacity(text.len());
  for c in text.chars() {
    let hidden = c.is_control()
      || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{2069}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}');
    if hidden && !(lines && matches!(c, '\n' | '\t')) {
      out.push_str(&format!("⟨U+{:04X}⟩", c as u32));
    } else {
      out.push(c);
    }
  }
  out
}

fn one(text: &str) -> String {
  visible(text, false)
}

fn body(text: &str) {
  for line in visible(text, true).split('\n') {
    println!("  │ {line}");
  }
}

fn who(m: &MemberLine) -> String {
  let machine = if m.machine { ", a machine" } else { "" };
  format!("{} ({}{machine})", one(&m.name), m.id)
}

fn short(record: &str) -> &str {
  record.get(..12).unwrap_or(record)
}

async fn ask<T: DeserializeOwned>(c: &mut Client, op: SpaceOp) -> Result<T> {
  match c.request(&Request::Space { op }).await? {
    Reply::Lines(l) if !l.is_empty() => Ok(serde_json::from_str(&l[0])?),
    Reply::Error(e) => Err(e.into()),
    other => Err(format!("unexpected reply: {other:?}").into()),
  }
}

fn print_space(s: &SpaceInfo) {
  println!("{}  {}", one(&s.name), short(&s.id));
  println!("you: {}", who(&s.you));
  println!(
    "members: {}",
    s.members.iter().map(who).collect::<Vec<_>>().join(", ")
  );
  for n in &s.notes {
    println!("{n}");
  }
}

fn print_preview(p: &Preview) {
  println!(
    "draft {}: a {} to \"{}\" ({}), as {}",
    p.draft,
    p.kind,
    one(&p.destination),
    short(&p.space),
    who(&p.member)
  );
  println!(
    "members known here: {}",
    p.roster.iter().map(who).collect::<Vec<_>>().join(", ")
  );
  println!("\nWhat is published, all of it:");
  if let Some(t) = &p.title {
    println!("title:  {}", one(t));
  }
  if let Some(c) = &p.commit {
    println!("commit: {}", one(c));
  }
  if let Some(r) = &p.reply_to {
    println!("reply to: {r}");
  }
  if let Some(t) = p
    .claimed_at
    .and_then(|t| jiff::Timestamp::from_second(t).ok())
  {
    println!("time:   {t}");
  }
  body(&p.text);
  if p.redactions > 0 {
    println!("{} field(s) had a secret value redacted", p.redactions);
  }
  if p.findings.is_empty() {
    println!("The leak scan found nothing. It knows identifiers, not meaning: read it.");
  } else {
    println!("The leak scan found:");
    for f in &p.findings {
      println!(
        "  {:<16} {}  (×{}, first in {})",
        f.kind,
        one(&f.text),
        f.count,
        f.at
      );
    }
  }
  println!("{}", p.notice);
  if let Some(r) = &p.published {
    println!("Already published: {r}");
  }
}

fn print_hit(h: &Hit) {
  let title = h.title.as_deref().map(one).unwrap_or_default();
  let marks = if h.marks.is_empty() {
    String::new()
  } else {
    format!(" [{}]", h.marks.join(", "))
  };
  println!("{}  {}{marks}  {title}", short(&h.record), who(&h.author));
  println!("  │ {}", one(&h.excerpt));
}

fn print_record(r: &Record) {
  println!("{} {}", r.kind, r.record);
  println!("by {}", who(&r.author));
  if !r.marks.is_empty() {
    println!("marked: {}", r.marks.join(", "));
  }
  if let Some(t) = &r.title {
    println!("title:  {}", one(t));
  }
  if let Some(c) = &r.commit {
    println!("commit (as claimed): {}", one(c));
  }
  if let Some(to) = &r.reply_to {
    println!("reply to: {to}");
  }
  if let Some(t) = r
    .claimed_at
    .and_then(|t| jiff::Timestamp::from_second(t).ok())
  {
    println!("time (as claimed): {t}");
  }
  match &r.text {
    Some(t) => body(t),
    None => println!("({})", r.state),
  }
  if !r.replies.is_empty() {
    println!("\nreplies:");
    r.replies.iter().for_each(print_hit);
  }
}

/// A person at a terminal says yes, or nothing is published: there is no
/// flag that says it for them.
fn confirmed(destination: &str) -> Result<bool> {
  if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
    return Err("not published: publishing asks a person, at a terminal".into());
  }
  print!(
    "Publish to \"{}\", to current and future members? Type yes: ",
    one(destination)
  );
  std::io::stdout().flush()?;
  let mut line = String::new();
  std::io::stdin().lock().read_line(&mut line)?;
  Ok(line.trim() == "yes")
}

pub(crate) async fn run(
  c: &mut Client,
  command: &SpaceCommand,
  text: Option<String>,
) -> Result<()> {
  match command {
    SpaceCommand::Create { name, as_name } => {
      let s: SpaceInfo = ask(
        c,
        SpaceOp::Create {
          name: name.clone(),
          as_name: as_name.clone(),
        },
      )
      .await?;
      print_space(&s);
      println!("A member's key is kept on this device only: lost, you join again as someone new.");
    }
    SpaceCommand::Ls => {
      let list: Vec<SpaceLine> = ask(c, SpaceOp::List).await?;
      for s in &list {
        println!("{}  {}", short(&s.id), one(&s.name));
      }
    }
    SpaceCommand::Show { space } => {
      let s: SpaceInfo = ask(
        c,
        SpaceOp::Show {
          space: space.clone(),
        },
      )
      .await?;
      print_space(&s);
    }
    SpaceCommand::Draft {
      space,
      text: given,
      title,
      reply_to,
      attempt,
      commit,
    } => {
      let p: Preview = ask(
        c,
        SpaceOp::Draft {
          space: space.clone(),
          text: text.unwrap_or_else(|| given.clone()),
          title: title.clone(),
          reply_to: reply_to.clone(),
          attempt: *attempt,
          commit: commit.clone(),
        },
      )
      .await?;
      print_preview(&p);
      println!(
        "\nNot published. To publish: stitch space publish {}",
        p.draft
      );
    }
    SpaceCommand::Preview { draft } => {
      let p: Preview = ask(
        c,
        SpaceOp::Preview {
          draft: draft.clone(),
        },
      )
      .await?;
      print_preview(&p);
    }
    SpaceCommand::Publish { draft } => {
      let p: Preview = ask(
        c,
        SpaceOp::Preview {
          draft: draft.clone(),
        },
      )
      .await?;
      print_preview(&p);
      if p.published.is_some() {
        return Ok(());
      }
      if !confirmed(&p.destination)? {
        println!("not published");
        return Ok(());
      }
      let done: Published = ask(
        c,
        SpaceOp::Publish {
          draft: draft.clone(),
          confirm: p.confirm,
        },
      )
      .await?;
      println!(
        "published here: {} (awaiting sync: nothing reaches another member yet)",
        done.record
      );
    }
    SpaceCommand::Discard { draft } => {
      let _: String = ask(
        c,
        SpaceOp::Discard {
          draft: draft.clone(),
        },
      )
      .await?;
      println!("discarded");
    }
    SpaceCommand::Search {
      space,
      query,
      limit,
    } => {
      let hits: Vec<Hit> = ask(
        c,
        SpaceOp::Search {
          space: space.clone(),
          query: query.join(" "),
          limit: *limit,
        },
      )
      .await?;
      if hits.is_empty() {
        println!("nothing found");
      }
      hits.iter().for_each(print_hit);
    }
    SpaceCommand::Read { space, record } => {
      let r: Record = ask(
        c,
        SpaceOp::Read {
          space: space.clone(),
          record: record.clone(),
        },
      )
      .await?;
      print_record(&r);
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::visible;

  #[test]
  fn what_a_terminal_acts_on_is_written_out() {
    assert_eq!(
      visible("a\u{1b}[2Jb\u{202e}c\rd", true),
      "a⟨U+001B⟩[2Jb⟨U+202E⟩c⟨U+000D⟩d"
    );
    assert_eq!(visible("a\n\tb", true), "a\n\tb");
    assert_eq!(visible("a\nb", false), "a⟨U+000A⟩b");
  }
}
