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
use stitch_node::api::{Reply, Request, SpaceAct, SpaceChange, SpaceOp};
use stitch_node::client::Client;
use stitch_node::spaces::{
  ActPreview, ChangePreview, Changed, EXPERIMENTAL, Hit, Invited, JoinRequest, JoinState, Joining,
  MemberLine, OpenMessage, OpenRead, OpenThread, Preview, Published, Record, SpaceInfo, SpaceLine,
  Synced,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum SpaceCommand {
  /// Start a space. Only you are in it; nothing is shared. Spaces are
  /// experimental: for people you trust, and one may have to be made again
  /// if their format changes.
  Create {
    /// What it is called here.
    name: String,
    /// Your name in it, for good: its members see it.
    #[arg(long = "as")]
    as_name: String,
  },
  /// The spaces here.
  Ls,
  /// A space: you, its members and its admins.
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
  /// Open a thread to a space: its members read what you and your agent
  /// say in it, as you go. Not what tools print. Secrets' values are taken
  /// out.
  Open {
    space: String,
    /// The thread's ID (`stitch ls`).
    thread: String,
    /// What was said before too, from its start.
    #[arg(long)]
    history: bool,
    /// What teammates write in it starts a turn of your agent, at your
    /// cost. Without it their messages wait there for your next one.
    #[arg(long)]
    answer: bool,
  },
  /// Stop giving a thread's messages, and taking teammates'. What was
  /// given stays.
  Close { thread: String },
  /// Whether your agent answers what teammates write in a thread you
  /// opened, from their next message on.
  Answer {
    thread: String,
    #[arg(value_enum)]
    on: OnOff,
  },
  /// Write in a teammate's conversation, under your name.
  Say {
    space: String,
    /// Its ID (`stitch space threads`).
    id: String,
    /// The text, `@file`, or `-` for what is piped in.
    text: String,
  },
  /// The conversations open in a space: who works on what.
  Threads { space: String },
  /// Read one of them. Your agent reads it too: name it
  /// `space:<space>/<id>` in a message.
  Thread {
    space: String,
    id: String,
    /// Stay, and show what is said as it comes.
    #[arg(long, short)]
    follow: bool,
    #[arg(long, default_value_t = 20)]
    limit: usize,
  },
  /// Make a ticket for one newcomer, and wait to let them in. They read
  /// everything in the space, past and to come.
  Invite {
    space: String,
    /// For an always-on machine of the space, not a person: it keeps a
    /// copy of everything and decides nothing.
    #[arg(long)]
    machine: bool,
    /// Print the ticket and return: `stitch space requests` shows who
    /// asks.
    #[arg(long)]
    no_wait: bool,
  },
  /// Who holds a ticket and waits to be let in.
  Requests { space: Option<String> },
  /// Let someone in who waits. In a terminal only.
  Admit {
    request: String,
    /// They may also name the space's projects and decisions.
    #[arg(long)]
    can_act: bool,
  },
  /// Turn away someone who waits.
  Deny { request: String },
  /// Join a space by its ticket. The inviter has to let you in. Spaces are
  /// experimental: for people you trust, and one may have to be made again
  /// if their format changes.
  Join {
    ticket: String,
    /// Your name in it, for good: its members see it.
    #[arg(long = "as")]
    as_name: String,
    /// What it is called here, when not as the inviter calls it.
    #[arg(long)]
    name: Option<String>,
  },
  /// Sync with the other members now (it goes on by itself too).
  Sync { space: String },
  /// Remove a member, for good. An admin's; in a terminal only. What they
  /// published stays, and they keep the copy they have. Also for a lost
  /// device: they join again as someone new.
  Remove {
    space: String,
    /// Their name, or the start of their ID.
    member: String,
  },
  /// Make a member an admin, or no longer one. An admin's; in a terminal
  /// only.
  Admin {
    #[command(subcommand)]
    action: AdminCommand,
  },
  /// Leave a space: another member is told, then it goes from this node,
  /// your key in it too. What you published stays with it. Alone in it,
  /// it is deleted. In a terminal only.
  Leave {
    space: String,
    /// Take it off this node now, telling nobody.
    #[arg(long)]
    forget: bool,
  },
  /// Hide what you published. Another member can restore it, or accept
  /// that it is erased.
  Hide { space: String, record: String },
  /// What was hidden and waits for another member.
  Hidden { space: String },
  /// Erase a record's content, for everyone and for good.
  Erase { space: String, record: String },
  /// Show again what its author hid.
  Restore { space: String, record: String },
}

#[derive(Clone, Subcommand)]
pub(crate) enum AdminCommand {
  /// They can invite, remove members, change the admins, and erase.
  Add { space: String, member: String },
  /// They stay a member, and so do those they let in.
  Drop { space: String, member: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum OnOff {
  On,
  Off,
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
    s.members
      .iter()
      .map(|m| {
        let admin = if s.admins.contains(&m.id) {
          ", admin"
        } else {
          ""
        };
        format!("{}{admin}", who(m))
      })
      .collect::<Vec<_>>()
      .join("; ")
  );
  for (removed, said) in [(false, "left"), (true, "removed")] {
    let of = s.gone.iter().filter(|g| g.removed == removed);
    let names: Vec<String> = of.map(|g| who(&g.member)).collect();
    if !names.is_empty() {
      println!("{said}: {}", names.join("; "));
    }
  }
  for n in &s.notes {
    println!("{n}");
  }
}

fn print_preview(p: &Preview) {
  println!(
    "draft {}: {} to \"{}\" ({}), as {}",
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

/// A person at a terminal says yes, or nothing is done: there is no flag
/// that says it for them.
fn confirmed(question: &str) -> Result<bool> {
  if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
    return Err("not done: this asks a person, at a terminal".into());
  }
  print!("{question} Type yes: ");
  std::io::stdout().flush()?;
  let mut line = String::new();
  std::io::stdin().lock().read_line(&mut line)?;
  Ok(line.trim() == "yes")
}

fn when(t: Option<i64>) -> String {
  t.and_then(|t| jiff::Timestamp::from_second(t).ok())
    .map(|t| {
      t.to_zoned(jiff::tz::TimeZone::system())
        .strftime("%b %d %H:%M")
        .to_string()
    })
    .unwrap_or_default()
}

fn print_thread(space: &str, t: &OpenThread) {
  println!(
    "{}  \"{}\"  {}{}  {} messages  {}",
    short(&t.record),
    one(&t.title),
    one(&t.by.name),
    if t.mine.is_some() { " (you)" } else { "" },
    t.messages,
    when(t.last)
  );
  println!("  │ space:{}/{}", one(space), short(&t.record));
  if let Some(s) = &t.sharing {
    println!(
      "  │ {}",
      match (s.open, s.answers) {
        (false, _) => "closed: nothing more is given or taken",
        (true, true) => "open; your agent answers what teammates write",
        (true, false) => "open; what teammates write waits for your next message",
      }
    );
    if let Some(why) = &s.held {
      println!("  │ teammates' messages wait: {}", one(why));
    }
    if let Some(why) = &s.unshared {
      println!("  │ {}", one(why));
    }
  }
}

/// Shows a conversation; with `follow`, what is said after too.
async fn read_open(
  c: &mut Client,
  space: &str,
  id: &str,
  follow: bool,
  limit: usize,
) -> Result<()> {
  let mut from = None;
  // One written earlier can come late, and moves the numbers: each look
  // reads the last ones again, and shows what was not shown.
  let mut seen = std::collections::HashSet::new();
  loop {
    let r: OpenRead = ask(
      c,
      SpaceOp::Thread {
        space: space.to_owned(),
        thread: id.to_owned(),
        from,
        limit: if from.is_some() { 500 } else { limit },
      },
    )
    .await?;
    if from.is_none() {
      print_thread(space, &r.thread);
    }
    for m in r.messages.iter().filter(|m| seen.insert(m.record.clone())) {
      let model = m
        .model
        .as_deref()
        .map(|m| format!("'s agent ({})", one(m)))
        .unwrap_or_default();
      println!("\n{}{model}  {}", one(&m.by.name), when(m.at));
      body(&m.text);
    }
    if !follow {
      return Ok(());
    }
    from = Some((r.from + r.messages.len()).saturating_sub(50).max(r.from));
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
  }
}

fn print_request(r: &JoinRequest) {
  println!(
    "{}  {} asks to join \"{}\"{}",
    r.request,
    who(&r.who),
    one(&r.space.name),
    if r.who.machine { ", as a machine" } else { "" }
  );
  println!("  words: {}  (theirs must be the same)", r.words);
  if r.reads_history {
    println!("  Let in, they read everything published here, past and to come.");
  }
}

async fn answer(c: &mut Client, request: &str, yes: bool, can_act: bool) -> Result<()> {
  ask(
    c,
    SpaceOp::Admit {
      request: request.to_owned(),
      yes,
      can_act,
    },
  )
  .await
}

/// Puts each newcomer to `space` to the person here, until one is let in.
async fn wait_for_newcomer(c: &mut Client, space: &str) -> Result<()> {
  loop {
    let waiting: Vec<JoinRequest> = ask(
      c,
      SpaceOp::Requests {
        space: Some(space.to_owned()),
      },
    )
    .await?;
    for r in &waiting {
      print_request(r);
      let yes = confirmed("Let them in?")?;
      // In a space of two, both name projects and decisions.
      answer(c, &r.request, yes, r.second && !r.who.machine).await?;
      if yes {
        println!("{} is in.", one(&r.who.name));
        return Ok(());
      }
      println!("turned away");
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
  }
}

async fn act(c: &mut Client, space: &str, act: SpaceAct, record: &str) -> Result<()> {
  let p: ActPreview = ask(
    c,
    SpaceOp::Act {
      space: space.to_owned(),
      act,
      record: record.to_owned(),
    },
  )
  .await?;
  print_hit(&p.record);
  println!("{}", p.notice);
  let word = match act {
    SpaceAct::Hide => "Hide",
    SpaceAct::Erase => "Erase",
    SpaceAct::Restore => "Restore",
  };
  if !confirmed(&format!("{word} it in \"{}\"?", one(&p.destination)))? {
    println!("nothing done");
    return Ok(());
  }
  let after: Hit = ask(
    c,
    SpaceOp::Apply {
      space: space.to_owned(),
      act,
      record: p.record.record.clone(),
      confirm: p.confirm,
    },
  )
  .await?;
  print_hit(&after);
  Ok(())
}

fn names(l: &[MemberLine]) -> String {
  l.iter().map(who).collect::<Vec<_>>().join(", ")
}

fn print_change(p: &ChangePreview) {
  let to = one(&p.destination);
  let whom = who(&p.who);
  match &p.change {
    SpaceChange::Remove { .. } => println!("Remove {whom} from \"{to}\"."),
    SpaceChange::AdminAdd { .. } => println!("Make {whom} an admin of \"{to}\"."),
    SpaceChange::AdminDrop { .. } => println!("{whom} is no longer an admin of \"{to}\"."),
    SpaceChange::Leave | SpaceChange::Forget => println!("Leave \"{to}\", as {whom}."),
  }
  if let SpaceChange::Remove { .. } = p.change {
    println!("Of what they published, {} stay(s).", p.stays);
    if p.cut > 0 {
      println!(
        "{} is cut off: their log parts there, or something before it is missing.",
        p.cut
      );
    }
  }
  if !p.unasked.is_empty() {
    println!(
      "Could not be asked: {}. What only they have of {}'s is lost with this: do it when they are \
       reachable, if it can wait.",
      names(&p.unasked),
      one(&p.who.name)
    );
  }
  if !p.carried.is_empty() {
    println!("Let in anew, so that they stay: {}.", names(&p.carried));
  }
  if !matches!(p.change, SpaceChange::Leave | SpaceChange::Forget) {
    println!("Admins after it: {}.", names(&p.admins));
  }
  p.notice.iter().for_each(|n| println!("{}", one(n)));
}

async fn change(c: &mut Client, space: &str, change: SpaceChange) -> Result<()> {
  if matches!(
    change,
    SpaceChange::Remove { .. } | SpaceChange::AdminDrop { .. }
  ) {
    println!("Asking the others what they have of theirs…");
  }
  let p: ChangePreview = ask(
    c,
    SpaceOp::Change {
      space: space.to_owned(),
      change: change.clone(),
    },
  )
  .await?;
  print_change(&p);
  if !confirmed("Do it?")? {
    println!("nothing done");
    return Ok(());
  }
  let done: Changed = ask(
    c,
    SpaceOp::Make {
      space: p.space.clone(),
      change: change.clone(),
      confirm: p.confirm,
    },
  )
  .await?;
  if !done.told.is_empty() {
    println!("told: {}", names(&done.told));
  }
  for u in &done.untold {
    println!("not told yet: {} ({})", who(&u.member), one(&u.why));
  }
  if done.gone {
    println!("\"{}\" is off this node.", one(&p.destination));
  } else if done.waits {
    println!(
      "Nobody could be told, so it is kept here for now, and nothing more is written in it. It is \
       tried again while this node runs, and then goes by itself. To take it off now, telling \
       nobody: stitch space leave \"{}\" --forget",
      one(&p.destination)
    );
  } else {
    println!("done");
    if !done.untold.is_empty() && matches!(change, SpaceChange::Remove { .. }) {
      println!(
        "Until they hear of it, {} is still a member to them.",
        one(&p.who.name)
      );
    }
  }
  Ok(())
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
      println!("{EXPERIMENTAL}");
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
      let question = format!(
        "Publish to \"{}\", to current and future members?",
        one(&p.destination)
      );
      if !confirmed(&question)? {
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
        "published: {} (the others get it as their nodes sync)",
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
    SpaceCommand::Invite {
      space,
      machine,
      no_wait,
    } => {
      let i: Invited = ask(
        c,
        SpaceOp::Invite {
          space: space.clone(),
          machine: *machine,
        },
      )
      .await?;
      println!("{}", i.ticket);
      println!(
        "\nFor one newcomer to \"{}\", for {} hours while this node runs. Send it privately.",
        one(&i.space.name),
        i.lasts / 3600
      );
      println!("They run: stitch space join <ticket> --as <their name>");
      if *no_wait || !std::io::stdin().is_terminal() {
        println!("Then: stitch space requests");
      } else {
        println!("Waiting for them here (Ctrl+C: they can still be let in with `admit`)…\n");
        wait_for_newcomer(c, &i.space.id).await?;
      }
    }
    SpaceCommand::Open {
      space,
      thread,
      history,
      answer,
    } => {
      let t: OpenThread = ask(
        c,
        SpaceOp::Open {
          space: space.clone(),
          thread: thread.clone(),
          history: *history,
          answer: *answer,
        },
      )
      .await?;
      print_thread(space, &t);
      println!(
        "Open to \"{}\": what you and your agent say in it goes to its members, {}.",
        one(space),
        if *history {
          "from its start"
        } else {
          "from now on"
        }
      );
      if *answer {
        println!(
          "What teammates write in it starts a turn of your agent, at your cost, {} an hour at \
           most.",
          stitch_node::spaces::TURNS_PER_HOUR
        );
      } else {
        println!(
          "What teammates write in it waits there for your next message (to have your agent \
           answer: stitch space answer {thread} on)."
        );
      }
      println!("Your memory is not searched from it. To stop: stitch space close {thread}");
      if t.sharing.is_some_and(|s| s.recalled) {
        println!(
          "Note: your memory was recalled in it before now. Your agent still has that in view and \
           may repeat it: for a clean start, open a new thread instead."
        );
      }
    }
    SpaceCommand::Answer { thread, on } => {
      let t: OpenThread = ask(
        c,
        SpaceOp::Answer {
          thread: thread.clone(),
          on: *on == OnOff::On,
        },
      )
      .await?;
      if *on == OnOff::On {
        println!(
          "\"{}\": from their next message on, your agent answers teammates, at your cost, {} \
           an hour at most",
          one(&t.title),
          stitch_node::spaces::TURNS_PER_HOUR
        );
      } else {
        println!(
          "\"{}\": what teammates write waits for your next message",
          one(&t.title)
        );
      }
    }
    SpaceCommand::Say {
      space,
      id,
      text: given,
    } => {
      let m: OpenMessage = ask(
        c,
        SpaceOp::Say {
          space: space.clone(),
          thread: id.clone(),
          text: text.unwrap_or_else(|| given.clone()),
        },
      )
      .await?;
      println!("{}  said, as {}", short(&m.record), who(&m.by));
      println!(
        "To read on: stitch space thread \"{}\" {id} --follow",
        one(space)
      );
    }
    SpaceCommand::Close { thread } => {
      let () = ask(
        c,
        SpaceOp::Close {
          thread: thread.clone(),
        },
      )
      .await?;
      println!("closed: nothing more of it is given, and what teammates write stays in the space");
    }
    SpaceCommand::Threads { space } => {
      let list: Vec<OpenThread> = ask(
        c,
        SpaceOp::Threads {
          space: space.clone(),
        },
      )
      .await?;
      if list.is_empty() {
        println!(
          "nothing is open yet (`stitch space open {} <thread>`)",
          one(space)
        );
      }
      list.iter().for_each(|t| print_thread(space, t));
    }
    SpaceCommand::Thread {
      space,
      id,
      follow,
      limit,
    } => read_open(c, space, id, *follow, *limit).await?,
    SpaceCommand::Requests { space } => {
      let list: Vec<JoinRequest> = ask(
        c,
        SpaceOp::Requests {
          space: space.clone(),
        },
      )
      .await?;
      if list.is_empty() {
        println!("no one waits");
      }
      list.iter().for_each(print_request);
    }
    SpaceCommand::Admit { request, can_act } => {
      let list: Vec<JoinRequest> = ask(c, SpaceOp::Requests { space: None }).await?;
      let r = list
        .iter()
        .find(|r| r.request == *request)
        .ok_or("no one waits as that (`stitch space requests`)")?;
      print_request(r);
      if confirmed("Let them in?")? {
        answer(c, request, true, *can_act).await?;
        println!("{} is in.", one(&r.who.name));
      } else {
        println!("they still wait");
      }
    }
    SpaceCommand::Deny { request } => {
      answer(c, request, false, false).await?;
      println!("turned away");
    }
    SpaceCommand::Join {
      ticket,
      as_name,
      name,
    } => {
      println!("Reaching the inviter…");
      let mut j: JoinState = ask(
        c,
        SpaceOp::Join {
          ticket: ticket.clone(),
          name: name.clone(),
          as_name: as_name.clone(),
        },
      )
      .await?;
      if let Joining::Waiting { inviter, words } = &j.state {
        println!("{} has to let you in. Words: {words}", one(inviter));
        println!("If theirs are not the same, someone is between you: have them say no.");
      }
      while matches!(j.state, Joining::Dialing | Joining::Waiting { .. }) {
        j = ask(c, SpaceOp::Joined { join: j.join }).await?;
      }
      match j.state {
        Joining::Joined(s) => {
          println!("You are in \"{}\" ({}).", one(&s.name), short(&s.id));
          println!("{EXPERIMENTAL}");
          println!("Your key in it is on this device only: lost, you join again as someone new.");
        }
        Joining::Failed(e) => return Err(e.into()),
        _ => unreachable!("waited for"),
      }
    }
    SpaceCommand::Sync { space } => {
      let with: Vec<Synced> = ask(
        c,
        SpaceOp::Sync {
          space: space.clone(),
        },
      )
      .await?;
      if with.is_empty() {
        println!("no other member's device to sync with yet");
      }
      for p in &with {
        match &p.error {
          None => println!(
            "{}: synced, {} new{}",
            who(&p.member),
            p.records,
            if p.complete {
              ""
            } else {
              " (not all of it: a daily limit, or something it does not have)"
            }
          ),
          Some(e) => println!("{}: {}", who(&p.member), one(e)),
        }
      }
    }
    SpaceCommand::Remove { space, member } => {
      let member = member.clone();
      change(c, space, SpaceChange::Remove { member }).await?;
    }
    SpaceCommand::Admin { action } => match action.clone() {
      AdminCommand::Add { space, member } => {
        change(c, &space, SpaceChange::AdminAdd { member }).await?
      }
      AdminCommand::Drop { space, member } => {
        change(c, &space, SpaceChange::AdminDrop { member }).await?
      }
    },
    SpaceCommand::Leave { space, forget } => {
      let what = if *forget {
        SpaceChange::Forget
      } else {
        SpaceChange::Leave
      };
      change(c, space, what).await?;
    }
    SpaceCommand::Hide { space, record } => act(c, space, SpaceAct::Hide, record).await?,
    SpaceCommand::Erase { space, record } => act(c, space, SpaceAct::Erase, record).await?,
    SpaceCommand::Restore { space, record } => act(c, space, SpaceAct::Restore, record).await?,
    SpaceCommand::Hidden { space } => {
      let list: Vec<Hit> = ask(
        c,
        SpaceOp::Hidden {
          space: space.clone(),
        },
      )
      .await?;
      if list.is_empty() {
        println!("nothing is hidden");
      }
      list.iter().for_each(print_hit);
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
