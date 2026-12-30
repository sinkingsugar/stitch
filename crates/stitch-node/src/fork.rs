//! Forks of a thread (design §2.9): a new thread that continues another
//! from one of its messages, read from it, never copied; with or without
//! its attachments and tool calls, all of it or its last messages, and
//! summarized: "summarize and continue" (a summary stands for all of it)
//! and "summarize and truncate" (a summary, then its last messages
//! verbatim), as edge talk had them. A thread that grows past its model's
//! context window continues the same way, in a new thread (`compact`).

use std::sync::Arc;

use stitch_providers::{Content, Message, Request};
use stitch_records::{Author, Draft, Event, RecordId, kinds};

use crate::api::Compaction;
use crate::chat::{ChatContext, Continues, Shape, Upto};
use crate::live::LiveEvent;
use crate::node::Shared;
use crate::{Error, Result};

/// What a fork takes.
#[derive(Clone, Debug)]
pub struct ForkSpec {
  pub thread: RecordId,
  /// Up to this message (`m12`); the thread's latest by default.
  pub upto: Option<String>,
  /// Only its last messages.
  pub last: Option<usize>,
  pub no_attachments: bool,
  pub no_tools: bool,
  /// A summary stands for what is not kept (all of it, without `last`).
  pub summarize: bool,
  /// On a room: fork into a 1:1 chat instead of keeping the room.
  pub as_chat: bool,
  /// What it may not go past besides what it is a fork of: whoever asked's
  /// (a compaction, the same conversation going on, takes none).
  pub ceilings: crate::toolset::Ceilings,
}

const NOTHING_TO_SUMMARIZE: &str = "nothing to summarize";

/// How each kind of fork is titled (edge talk's prefixes).
fn prefix(spec: &ForkSpec) -> &'static str {
  match (spec.summarize, spec.last) {
    (true, Some(_)) => "✂",
    (true, None) => "↻",
    (false, _) => "⑂",
  }
}

/// The instruction edge talk summarized with, for agent work as well.
const SUMMARY_SYSTEM: &str =
  "You are a helpful assistant that generates a summary of a conversation.";

const SUMMARY_PROMPT: &str = "Generate a comprehensive summary of the conversation above, \
for continuing it in a new conversation that sees only this summary (and, when kept, its last \
messages). Structure as follows:
**[TOPICS:]** $comma_separated_keywords
*(Identify 3-5 concrete nouns/phrases representing core subjects)*

**Executive Context:**
In 2-3 sentences, state the conversation's central focus using specific terminology from the discussion. Begin with \"This dialogue examined/explored...\" followed by:
- Primary subjects of analysis
- Critical relationships between concepts
- Concrete examples discussed

---

**Structured Breakdown:**

1. **Foundational Elements**
   - Essential definitions/parameters
   - Frameworks/models referenced
   - Baseline assumptions established

2. **Concrete Particulars**
   - Specific examples/case studies
   - Structural relationships mapped
   - Comparative analyses performed

3. **Resolution Matrix**
   - Definitive conclusions reached
   - Chosen frameworks/methods
   - Identified next-phase requirements

---

**Memorable Anchors:**
- Verbatim critical statements
- Signature analogies/metaphors
- Decision rationale quotes
- Tools used, if any

**Referenced files: (optional)**
- List of files referenced in the conversation if any
- List of relevant folders if any

**Work state: (when work was done)**
- What was changed (files, commits, branches) and what was run, with results
- Threads spawned and what they reported
- What is in progress, what is next, and what the user asked for that is not done

---

**Continuity Cheat Sheet:**
Any relevant details that will be required to continue the conversation.

**Outcome Synthesis:**
2-3 sentences distilling operational conclusions using domain-specific terminology from the conversation. No commentary.";

/// Starts a fork: writes its thread record (no message yet; the first
/// one the user sends continues it) and returns its ID. Summarizing asks
/// a model (`[threads] summary_model`, else quick, with a thread-model
/// fallback for context/completeness when quick was chosen automatically).
pub(crate) async fn fork(s: &Arc<Shared>, spec: ForkSpec) -> Result<RecordId> {
  let from = spec.thread.clone();
  let stay_room = !spec.as_chat && crate::rooms::is_room_here(s, &from);
  let budget = stay_room
    .then(|| {
      s.thread_place(&from)
        .ok()
        .and_then(|(r, _)| r.read_record(&from).ok())
        .and_then(|rec| rec.fields.get("budget").cloned())
    })
    .flatten();
  let id = fork_with(
    s,
    spec,
    |mut draft| {
      if let Some(b) = budget {
        draft = draft.field("budget", b)?;
      }
      Ok(draft)
    },
    &mut SummarySpent::default(),
    None,
  )
  .await?;
  // A fork of an imported thread has tools (design §2.31).
  crate::share::forked(s, &from, &id)?;
  Ok(id)
}

/// What a fork of `spec` continues, and the events it takes of it.
fn continues_of(ctx: &ChatContext<'_>, spec: &ForkSpec) -> Result<(Continues, Vec<Event>)> {
  let (head, open) = crate::chat::line_end(ctx, &spec.thread)?;
  let head = head.ok_or_else(|| {
    Error::Config(format!(
      "thread {} has nothing to fork yet: no message is written",
      spec.thread
    ))
  })?;
  let shape = Shape {
    // Its line ends at a rewind: up to the message it goes on from, not
    // what its head holds after it.
    upto: spec.upto.clone().or_else(|| open.and_then(|r| r.upto)),
    no_attachments: spec.no_attachments,
    no_tools: spec.no_tools,
    last: spec.last,
    summary: None,
  };
  let continues = Continues {
    thread: spec.thread.clone(),
    at: Upto::Segment(head),
    shape,
  };
  // What it would take, read now: a message not there fails here.
  let taken = crate::chat::inherited_from(ctx, &continues)?;
  Ok((continues, taken))
}

/// What a summary of a fork stands for: everything before the kept
/// messages (`taken`).
fn summarized(
  ctx: &ChatContext<'_>,
  continues: &Continues,
  spec: &ForkSpec,
  taken: &[Event],
) -> Result<Vec<Event>> {
  let mut whole = continues.clone();
  whole.shape.last = None;
  let all = crate::chat::inherited_from(ctx, &whole)?;
  let before: Vec<Event> = match spec.last {
    Some(_) => {
      let kept = taken.len();
      all[..all.len().saturating_sub(kept)].to_vec()
    }
    None => all,
  };
  if before.is_empty() {
    return Err(Error::Config(format!(
      "{NOTHING_TO_SUMMARIZE}: the messages kept are all of it"
    )));
  }
  Ok(before)
}

/// The model a summary of `thread` is asked of (`[threads] summary_model`,
/// else quick), and the model it may give way to (only for the automatic
/// quick choice: an explicitly configured summary model must either work
/// or say why): `turn`'s, the model of the turn that compacts it (the one
/// its client just picked, which the thread may not keep yet), else the
/// thread's own.
async fn summary_models(
  s: &Arc<Shared>,
  thread: &RecordId,
  turn: Option<&str>,
) -> Result<(String, Option<String>)> {
  let place = s.thread_place(thread)?.1;
  let configured = s
    .config
    .threads
    .as_ref()
    .and_then(|t| t.summary_model.as_deref());
  let model = crate::modelset::named(s, Some(&place), Some(configured.unwrap_or("quick"))).await;
  let fallback = if configured.is_none() {
    Some(match turn {
      Some(m) => m.to_owned(),
      None => crate::modelset::chat_model(s, Some(thread), &place, None).await,
    })
  } else {
    None
  };
  Ok((model, fallback))
}

/// Whether a locally readable system prompt is a plain Stitch-generated root
/// prompt with no custom suffix (`spec.system`), safe to rebuild fresh on
/// compaction.
pub(crate) fn is_plain_stitch_prompt(record: &stitch_records::Record, prompt: &str) -> bool {
  if record.field_bool("system_extra") == Some(true) {
    return false;
  }
  if !prompt.contains("\n# This node\n- name: ") {
    return false;
  }
  // `detached::spawn` appends `spec.system` as `\n\n{extra}` after
  // `prompt::ssh_hosts`, which is always a single paragraph.
  if let Some((_, tail)) = prompt.rsplit_once("\n\n# SSH hosts\n\n")
    && tail.trim_end().contains("\n\n")
  {
    return false;
  }
  true
}

/// `fork`, with `more` added to the new thread's record; what its
/// summary's model calls spent is added to `spent`, whether it is made or
/// fails after them; `turn`: the model of the turn it is made for
/// (`summary_models`).
async fn fork_with(
  s: &Arc<Shared>,
  spec: ForkSpec,
  more: impl FnOnce(Draft) -> Result<Draft>,
  spent: &mut SummarySpent,
  turn: Option<&str>,
) -> Result<RecordId> {
  let (root, place) = s.thread_place(&spec.thread)?;
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  let original = root.read_record(&spec.thread)?;
  let from_room = crate::rooms::is_room(&state.index.lock().expect("index lock"), &spec.thread);
  let stay_room = from_room && !spec.as_chat;
  let (mut continues, taken) = continues_of(&ctx, &spec)?;
  if taken.is_empty() && !spec.summarize {
    return Err(Error::Config("nothing to fork: no message is kept".into()));
  }
  if spec.summarize {
    let before = summarized(&ctx, &continues, &spec, &taken)?;
    let (model, fallback) = summary_models(s, &spec.thread, turn).await?;
    let summary = summarize(
      s,
      &ctx,
      &spec.thread,
      &before,
      &model,
      fallback.as_deref(),
      spent,
      from_room,
    )
    .await?;
    continues.shape.summary = Some(summary);
    // Summarized, it is all of what came before: the last messages are
    // counted again from what was taken (`shaped` keeps them).
    continues.shape.last = Some(spec.last.unwrap_or(0));
  }
  let title = state
    .index
    .lock()
    .expect("index lock")
    .title(&spec.thread)?
    .unwrap_or_else(|| "Chat".into());
  let title = title.trim_start_matches(['⑂', '↻', '✂', ' ']).to_owned();
  let headed = format!("{} {title}", prefix(&spec));
  let id = RecordId::random(jiff::Timestamp::now(), &state.node);
  let mut draft =
    Draft::new(kinds::THREAD, Author::user(state.node.clone()))?.body(format!("# {headed}\n"));
  if stay_room {
    draft = draft.field("room", true)?.field("titled", true)?;
  } else if spec.summarize
    && (original.field_str("system").is_some() || original.field_str("system_prompt").is_some())
  {
    // Compaction / summarized fork replaces the history prefix anyway, so
    // rebuild fresh when the existing prompt blob is locally readable,
    // demonstrably a plain Stitch-generated or plain app prompt, and this node
    // actually has the project checkout / folder locally (so a phone without
    // the checkout does not regenerate without project instructions). If the
    // blob or checkout is missing locally, custom, or carries a custom
    // `spec.system` suffix (`system_extra`), preserve the original reference
    // rather than silently overwriting it.
    let can_check = if s.embedded.is_some() {
      true
    } else if let Ok(Some(old)) = crate::chat::system_of(&ctx, &original) {
      if original.field_str("app_name").is_some() {
        original.field_bool("system_extra") != Some(true)
      } else {
        is_plain_stitch_prompt(&original, &old)
      }
    } else {
      false
    };
    let mut rebuilt = false;
    if can_check {
      let start = s.start_dir(&place, None, Some(&spec.thread));
      let has_local_place = s.embedded.is_some()
        || !matches!(
          place,
          crate::place::Place::Project(_) | crate::place::Place::Folder(_)
        )
        || start.is_some();
      if has_local_place {
        let selection = s.selection(&place, start.as_deref(), Some(&spec.thread));
        let context = s.context_for(
          &place,
          start.as_deref(),
          &selection,
          Some(&spec.thread),
          Some(&id),
        );
        let fresh = match original.field_str("app_name") {
          Some(name) => crate::apps::threads::system_prompt(name, &context),
          None => s.system_prompt(original.field_bool("detached") == Some(true), &context),
        };
        draft = crate::chat::with_system(&state.blobs, draft, &fresh)?;
        rebuilt = true;
      }
    }
    if !rebuilt {
      draft = crate::chat::with_system_of(draft, &original)?;
      if original.field_bool("system_extra") == Some(true) {
        draft = draft.field("system_extra", true)?;
      }
    }
  } else {
    // Named, not read: the blob may be on another node only (design §5,
    // milestone 4: a phone's fork of a thread a Mac started).
    draft = crate::chat::with_system_of(draft, &original)?;
    if original.field_bool("system_extra") == Some(true) {
      draft = draft.field("system_extra", true)?;
    }
  }
  if let Some(folder) = original.fields.get("folder") {
    draft = draft.field("folder", folder.clone())?;
  }
  if let Some(cwd) = original.fields.get("cwd") {
    draft = draft.field("cwd", cwd.clone())?;
    let cwd_node = original
      .field_str("cwd_node")
      .unwrap_or(original.author.node.as_str());
    draft = draft.field("cwd_node", cwd_node)?;
  }
  let draft = more(continues.write(draft)?)?;
  let (record, cloned) = {
    // Switches and taint merges precede the snapshot or see the indexed
    // successor. Include the roster, but never hold the gate over an await.
    let _gate = s.mode_gate.lock().expect("mode gate");
    let taint =
      crate::profile::successor_taint(&state.index.lock().expect("index lock"), &spec.thread)?;
    crate::profile::inherit(s, &root, &id, &taint)?;
    if !stay_room {
      // Its tools and skills as the thread had them changed, under the
      // same ceilings, and whoever asked's.
      let mut sets =
        crate::toolset::changes(&state.index.lock().expect("index lock"), &spec.thread)?;
      sets.ceilings = sets.ceilings.and(spec.ceilings.clone());
      crate::toolset::write_changes(&root, &state.index, &state.node, &id, &sets)?;
    }

    let draft = if spec.summarize
      && crate::meta::successor_read_only(&state.index.lock().expect("index lock"), &spec.thread)
    {
      draft.field("approval", "read-only")?
    } else {
      draft
    };
    let record = draft.into_record(id, jiff::Timestamp::now());
    root.publish_record(&record)?;
    state.index.lock().expect("index lock").refresh(&root)?;
    let cloned = if stay_room {
      let folder = state
        .index
        .lock()
        .expect("index lock")
        .record(&spec.thread)?
        .and_then(|r| r.fields.get("folder").cloned());
      crate::rooms::clone_room_state(
        s,
        &spec.thread,
        &record.id,
        &headed,
        &root,
        &place,
        folder.as_ref(),
        spec.summarize,
        &taint,
        &spec.ceilings,
      )
    } else {
      Ok(())
    };
    (record, cloned)
  };
  if let Err(e) = cloned {
    crate::delete::purge_one(s, &record.id).await;
    return Err(e);
  }
  Ok(record.id)
}

/// What a summary's model calls spent: their usage and, where a price is
/// known, their money (`counted`). Every compaction writes it as usage on
/// the thread compacted (`calls`), made or failed, so the chain's budget
/// counts it once (`detached::spent_by_chain`); a turn compacted midway
/// also takes it off its own limits (`detached::goes_on_compacted`).
#[derive(Clone, Debug, Default)]
pub(crate) struct SummarySpent {
  pub(crate) usage: stitch_providers::Usage,
  pub(crate) usd: Option<f64>,
  /// Each call, as a `usage` event (empty for a bound, `compaction_bound`).
  pub(crate) calls: Vec<stitch_records::Usage>,
}

impl SummarySpent {
  fn add(&mut self, usage: &stitch_providers::Usage, usd: Option<f64>) {
    self.usage.input_tokens += usage.input_tokens;
    self.usage.output_tokens += usage.output_tokens;
    self.usage.cache_read_tokens += usage.cache_read_tokens;
    self.usage.cache_write_tokens += usage.cache_write_tokens;
    self.usage.cache_write_1h_tokens += usage.cache_write_1h_tokens;
    if let Some(u) = usd {
      *self.usd.get_or_insert(0.0) += u;
    }
  }

  /// Its tokens, as a turn's limit counts them.
  pub(crate) fn tokens(&self) -> u64 {
    self.usage.input_tokens + self.usage.output_tokens
  }
}

/// The money a model call of `full` (`provider/model`) counts against a
/// turn's limit: what the provider billed, else its price; nothing on a
/// subscription (as a turn's own steps count, `chat`).
fn counted(
  provider: &stitch_providers::Provider,
  full: &str,
  model: &str,
  usage: &stitch_providers::Usage,
  cost: Option<f64>,
) -> Option<f64> {
  if cost.is_none() && provider.is_subscription() {
    return None;
  }
  if !provider.metered() {
    return cost;
  }
  crate::pricing::priced(model, usage, cost).or_else(|| crate::pricing::priced(full, usage, None))
}

/// A summary of `events` by a model; what its calls spent is added to
/// `spent`, those of a summary that then fails too.
#[allow(clippy::too_many_arguments)]
async fn summarize(
  s: &Arc<Shared>,
  ctx: &ChatContext<'_>,
  thread: &RecordId,
  events: &[Event],
  model: &str,
  fallback: Option<&str>,
  spent: &mut SummarySpent,
  from_room: bool,
) -> Result<String> {
  let (conversation, _) = crate::chat::messages_from(events.iter(), ctx.blobs)?;
  let mut messages = conversation.clone();
  messages.push(Message::user(vec![Content::Text(summary_prompt(
    from_room,
  ))]));
  // Deliberately conservative (bytes, including attachment payloads, not
  // a tokenizer). Never truncate history to squeeze it into quick.
  let input_bound = summary_input_bound(&messages);
  // What the conversation is likely to take: past the last model's window,
  // it is summarized in parts (`summarize_in_parts`), not asked whole.
  let estimate = conversation_tokens(&messages);
  let fallback = fallback.filter(|f| *f != model);
  let mut candidates = vec![model];
  if let Some(f) = fallback {
    candidates.push(f);
  }
  for (i, full) in candidates.iter().enumerate() {
    let can_fallback = i + 1 < candidates.len();
    let window = crate::window::of(s, full).await;
    if can_fallback && !summary_fits(input_bound, window) {
      eprintln!("summary: {full} may not fit the conversation; using the turn's model");
      continue;
    }
    // Clearly past it (a window too small for a summary's reserve is a
    // guess, so asked whole): not sent whole only to be refused.
    if !can_fallback && window >= MIN_PARTS_WINDOW && estimate >= window {
      eprintln!(
        "summary: the conversation (about {estimate} tokens) is more than {full} reads at \
         once; summarizing it in parts"
      );
      break;
    }
    match ask_summary(s, thread, full, window, messages.clone(), spent).await? {
      Asked::Summary(text) => return Ok(text),
      Asked::Unavailable(e) if can_fallback => {
        eprintln!("summary: {full} cannot be asked ({e}); using the turn's model");
      }
      Asked::TooLong(_) if can_fallback => {}
      Asked::TooLong(e) => {
        eprintln!(
          "summary: {full} refused the conversation as too long ({e}); summarizing it in parts"
        );
        break;
      }
      // Out of usage (a subscription's limit, credit gone) or refused
      // credentials: the turn's model, maybe another provider's, may
      // still answer.
      Asked::GivesWay(e) if can_fallback => {
        eprintln!("summary: {full} failed ({e}); using the turn's model");
      }
      Asked::Incomplete if can_fallback => {
        eprintln!("summary: {full} returned an incomplete summary; using the turn's model");
      }
      Asked::Unavailable(e) | Asked::GivesWay(e) => return Err(e),
      Asked::Incomplete => {
        return Err(Error::Config(
          "the summary was empty or incomplete; nothing was forked".into(),
        ));
      }
    }
  }
  // Bigger than any summary model reads at once (issue
  // 2026-12-11T142121Z-gamer-7y8d): in parts, each with the summary of
  // those before it, so a compaction works at any size.
  summarize_in_parts(s, thread, &conversation, &candidates, from_room, spent).await
}

/// The instruction a summary ends with; in a room, who said what counts.
fn summary_prompt(from_room: bool) -> String {
  if from_room {
    format!(
      "{SUMMARY_PROMPT}\n\nNote: this conversation took place in a multi-participant room \
       (`[slug · model]: …`); preserve who proposed or argued each key point when relevant."
    )
  } else {
    SUMMARY_PROMPT.into()
  }
}

/// What came of asking a model for a summary (`ask_summary`).
enum Asked {
  Summary(String),
  /// Not asked: no credentials, or not configured.
  Unavailable(Error),
  /// Refused as longer than its window.
  TooLong(Error),
  /// Out of usage, or its credentials refused (`gives_way`).
  GivesWay(Error),
  /// Cut off, or empty: thrown away.
  Incomplete,
}

/// Asks `full` (`provider/model`, of `window` tokens) for a summary of
/// `messages`; what the call spent is added to `spent` (and to an app
/// thread's family), whatever came of it. Errors that no other model
/// would answer otherwise are returned as errors.
async fn ask_summary(
  s: &Arc<Shared>,
  thread: &RecordId,
  full: &str,
  window: u64,
  messages: Vec<Message>,
  spent: &mut SummarySpent,
) -> Result<Asked> {
  let (provider, _, model) = match s.config.resolve_authenticated(&s.data, Some(full)).await {
    Ok(r) => r,
    Err(e) => return Ok(Asked::Unavailable(e)),
  };
  let mut request = Request::new(model, messages);
  request.system = Some(SUMMARY_SYSTEM.into());
  request.max_tokens = summary_max_tokens(window);
  let response = match provider.stream(&request, &mut |_| {}).await {
    Ok(r) => r,
    Err(e) if too_long_said(&e.to_string()) => return Ok(Asked::TooLong(e.into())),
    Err(e) if gives_way(&e) => return Ok(Asked::GivesWay(e.into())),
    Err(e) => return Err(e.into()),
  };
  let usd = counted(
    &provider,
    full,
    &response.model,
    &response.usage,
    response.cost,
  );
  spent.add(&response.usage, usd);
  spent.calls.push(stitch_records::Usage {
    at: jiff::Timestamp::now(),
    model: response.model.clone(),
    input_tokens: response.usage.input_tokens,
    output_tokens: response.usage.output_tokens,
    cache_read_tokens: Some(response.usage.cache_read_tokens),
    cache_write_tokens: Some(response.usage.cache_write_tokens),
    usd,
    context_tokens: None,
    context_window: None,
  });
  // An app's thread: the summary is its family's spend too (design
  // §2.22), only when the summary model is metered (not on a subscription
  // or local model).
  if let Some(owner) = crate::apps::threads::owner_of(s, thread)
    && let Some(usd) = usd
  {
    s.apps.family.ledgers.charge(s, &owner, usd).await;
  }
  if !summary_complete(&response) {
    return Ok(Asked::Incomplete);
  }
  Ok(Asked::Summary(response.text().trim().to_owned()))
}

/// The smallest window a conversation is summarized in parts for before it
/// is refused whole: below it, a summary's own reserve (8192 tokens) takes
/// half of it.
const MIN_PARTS_WINDOW: u64 = 16_384;

/// The most parts a summary in parts is cut into, splits included.
const MAX_SUMMARY_PARTS: usize = 400;

/// A summary of a conversation too long for any summary model to read at
/// once: its transcript, as text (`transcript_entries`), cut into parts
/// that fit the model's window with the summary so far
/// (`part_capacity`), each summarized with the summary of those before it
/// (a rolling summary); the last one's is the summary. A part refused as
/// too long anyway is cut in two; a model out of usage or refused gives
/// way to the next of `candidates` (the turn's model).
async fn summarize_in_parts(
  s: &Arc<Shared>,
  thread: &RecordId,
  conversation: &[Message],
  candidates: &[&str],
  from_room: bool,
  spent: &mut SummarySpent,
) -> Result<String> {
  let entries = transcript_entries(conversation);
  let mut at = 0;
  let mut window = crate::window::of(s, candidates[at]).await;
  let mut parts = pack_parts(&entries, part_capacity(window));
  let mut summary: Option<String> = None;
  let mut k = 0;
  eprintln!(
    "summary: {} parts for {}, of up to {} bytes each",
    parts.len(),
    candidates[at],
    part_capacity(window)
  );
  while k < parts.len() {
    if parts.len() > MAX_SUMMARY_PARTS {
      return Err(Error::Config(format!(
        "the conversation is too long to summarize: more than {MAX_SUMMARY_PARTS} parts"
      )));
    }
    let prompt = part_prompt(summary.as_deref(), k + 1, parts.len(), &parts[k], from_room);
    let full = candidates[at];
    let messages = vec![Message::user(vec![Content::Text(prompt)])];
    let n = parts.len();
    let next = |at: usize, why: &str| -> Result<usize> {
      if at + 1 < candidates.len() {
        eprintln!("summary: {full} {why}; using the turn's model for the parts left");
        Ok(at + 1)
      } else {
        Err(Error::Config(format!(
          "the summary of part {} of {n} failed: {full} {why}; nothing was forked",
          k + 1
        )))
      }
    };
    match ask_summary(s, thread, full, window, messages, spent).await? {
      Asked::Summary(text) => {
        summary = Some(text);
        k += 1;
      }
      Asked::TooLong(e) => {
        let part = parts.remove(k);
        let half = part.len() / 2;
        if half < 1024 {
          return Err(Error::Config(format!(
            "the summary of a part failed: {full} refused it as too long ({e}); nothing was \
             forked"
          )));
        }
        let cut = (half..part.len())
          .find(|&i| part.is_char_boundary(i))
          .unwrap_or(part.len());
        parts.insert(k, part[cut..].to_owned());
        parts.insert(k, part[..cut].to_owned());
      }
      Asked::Unavailable(e) | Asked::GivesWay(e) => {
        if at + 1 == candidates.len() {
          return Err(e);
        }
        at = next(at, &format!("failed ({e})"))?;
        window = crate::window::of(s, candidates[at]).await;
      }
      Asked::Incomplete => {
        at = next(at, "returned an incomplete summary")?;
        window = crate::window::of(s, candidates[at]).await;
      }
    }
  }
  summary.ok_or_else(|| Error::Config(format!("{NOTHING_TO_SUMMARIZE}: the conversation is empty")))
}

/// The message asking for the summary of part `k` of `n`, with the summary
/// of the parts before it.
fn part_prompt(before: Option<&str>, k: usize, n: usize, part: &str, from_room: bool) -> String {
  let mut out = String::from(
    "The conversation below is too long to read at once, so it is summarized in parts: each \
     part comes with the summary of the parts before it.\n\n",
  );
  if let Some(b) = before {
    out.push_str(&format!(
      "The summary of parts 1 to {}:\n<summary>\n{b}\n</summary>\n\n",
      k - 1
    ));
  }
  out.push_str(&format!(
    "Part {k} of {n} of the conversation:\n<conversation>\n{part}\n</conversation>\n\n"
  ));
  out.push_str(
    "Summarize all of the conversation so far as one (the summary of the earlier parts, when \
     given, and this part), keeping what the earlier summary holds that still matters.\n\n",
  );
  out.push_str(&summary_prompt(from_room));
  out
}

/// A conversation as text, one entry per part of a message: what a
/// summary in parts reads (images and files named, not sent).
fn transcript_entries(messages: &[Message]) -> Vec<String> {
  let mut out = Vec::new();
  for m in messages {
    let who = match m.role {
      stitch_providers::Role::User => "User",
      stitch_providers::Role::Assistant => "Assistant",
    };
    for c in &m.content {
      out.push(match c {
        Content::Text(t) | Content::Developer(t) if t.trim().is_empty() => continue,
        Content::Text(t) | Content::Developer(t) => format!("[{who}]: {t}"),
        Content::ToolCall { name, input, .. } => format!("[{who} called {name}]: {input}"),
        Content::ToolResult {
          output, is_error, ..
        } => {
          let error = if *is_error { " (error)" } else { "" };
          format!("[Tool result{error}]: {output}")
        }
        Content::Image { media_type, .. } => format!("[{who}: an image, {media_type}]"),
        Content::Document {
          media_type, name, ..
        }
        | Content::File {
          media_type, name, ..
        } => format!(
          "[{who}: a file, {}, {media_type}]",
          name.as_deref().unwrap_or("unnamed")
        ),
      });
    }
  }
  out
}

/// Entries packed into parts of at most `capacity` bytes, in order; an
/// entry longer than that is cut (at character boundaries) across parts.
fn pack_parts(entries: &[String], capacity: usize) -> Vec<String> {
  let capacity = capacity.max(1024);
  let mut parts = Vec::new();
  let mut current = String::new();
  for entry in entries {
    let mut rest = entry.as_str();
    while !rest.is_empty() {
      let room = capacity.saturating_sub(current.len());
      if rest.len() + 2 <= room {
        current.push_str(rest);
        current.push_str("\n\n");
        break;
      }
      // Too long for what is left: a part of its own when it fits one,
      // else as much as fits here.
      if rest.len() + 2 <= capacity && !current.is_empty() {
        parts.push(std::mem::take(&mut current));
        continue;
      }
      if room < 256 && !current.is_empty() {
        parts.push(std::mem::take(&mut current));
        continue;
      }
      let mut cut = room.saturating_sub(2).min(rest.len());
      while !rest.is_char_boundary(cut) {
        cut -= 1;
      }
      current.push_str(&rest[..cut]);
      current.push_str("\n\n");
      parts.push(std::mem::take(&mut current));
      rest = &rest[cut..];
    }
  }
  if !current.is_empty() {
    parts.push(current);
  }
  parts
}

/// The bytes of transcript one part holds for a model of `window` tokens:
/// what is left of the window after the summary of the parts before (at
/// most a summary's length), the one it writes, and the instructions,
/// counted at two bytes a token (a part refused anyway is cut in two).
fn part_capacity(window: u64) -> usize {
  let out = u64::from(summary_max_tokens(window));
  let tokens = window
    .saturating_sub(2 * out + PART_OVERHEAD)
    .max(window / 4);
  (tokens * 2) as usize
}

/// The tokens a part's instructions take, beside its transcript.
const PART_OVERHEAD: u64 = 4_096;

/// Bytes of text a token stands for, about, in the size of a conversation
/// (`conversation_tokens`): prose, and tool calls and results (code, JSON,
/// logs: denser). Measured on the issue's thread: 2.4 MB of messages,
/// most of them tool results, were 1.08M tokens to Anthropic.
const TEXT_BYTES_PER_TOKEN: u64 = 3;
const TOOL_BYTES_PER_TOKEN: u64 = 2;
/// The tokens an image counts for, about (Anthropic's for a large one).
const IMAGE_TOKENS: u64 = 1_600;

/// About how many tokens `messages` take, as a model reads them: text at
/// `TEXT_BYTES_PER_TOKEN` (tools' at `TOOL_BYTES_PER_TOKEN`), an image as
/// `IMAGE_TOKENS`. It is the size of the
/// conversation as Stitch holds it, whatever a provider that keeps its
/// own session reported (`prompt_tokens`).
pub(crate) fn conversation_tokens(messages: &[Message]) -> u64 {
  messages.iter().map(|m| content_tokens(&m.content)).sum()
}

/// The size of a thread's conversation now, in tokens (an estimate): as its
/// latest step measured it (`Usage::context_tokens`, in `events`, its own
/// since its compaction), else measured from its history (a thread from
/// before steps measured it, or with none yet: just compacted, forked).
/// Never the provider's count, which a provider keeping a session of its
/// own gives wrong (issue 2026-12-11T142121Z-gamer-7y8d).
pub fn context_tokens(
  ctx: &ChatContext<'_>,
  thread: &RecordId,
  events: &[stitch_records::Event],
) -> Option<u64> {
  events
    .iter()
    .rev()
    .find_map(|e| match e {
      stitch_records::Event::Usage(u) => u.context_tokens,
      _ => None,
    })
    .or_else(|| {
      crate::chat::history(ctx, thread)
        .ok()
        .map(|h| conversation_tokens(&h.messages))
    })
}

/// The window the node running a thread measures its model against, as
/// its latest step that said wrote it (`Usage::context_window`); `None`
/// before one did. Shown before any guess by name, so every client says
/// the window that node compacts at.
pub fn context_window(events: &[stitch_records::Event]) -> Option<u64> {
  events.iter().rev().find_map(|e| match e {
    stitch_records::Event::Usage(u) => u.context_window,
    _ => None,
  })
}

/// `conversation_tokens` of one message's content.
pub(crate) fn content_tokens(content: &[Content]) -> u64 {
  let text = |n: usize| (n as u64).div_ceil(TEXT_BYTES_PER_TOKEN);
  let tool = |n: usize| (n as u64).div_ceil(TOOL_BYTES_PER_TOKEN);
  content
    .iter()
    .map(|c| match c {
      Content::Text(t) | Content::Developer(t) => text(t.len()),
      Content::ToolCall { id, name, input } => {
        tool(id.len() + name.len() + input.to_string().len())
      }
      Content::ToolResult { id, output, .. } => tool(id.len() + output.len()),
      Content::Image { .. } => IMAGE_TOKENS,
      // A PDF is read as text and page images: counted by its bytes.
      Content::Document { data, .. } => text(data.len()),
      Content::File { .. } => 64,
    })
    .map(|t| t + 4)
    .sum()
}

/// A summary model's failure the next candidate may not share: its
/// account out of usage, no key, or its credentials refused.
fn gives_way(e: &stitch_providers::Error) -> bool {
  matches!(
    e,
    stitch_providers::Error::OutOfUsage { .. } | stitch_providers::Error::NoKey(_)
  ) || e.is_unauthorized()
}

fn summary_input_bound(messages: &[Message]) -> u64 {
  messages
    .iter()
    .fold(SUMMARY_SYSTEM.len() as u64, |total, m| {
      let content = m.content.iter().fold(64u64, |n, c| {
        n.saturating_add(match c {
          Content::Text(t) | Content::Developer(t) => t.len() as u64,
          Content::ToolCall { id, name, input } => {
            (id.len() + name.len() + input.to_string().len()) as u64
          }
          Content::ToolResult { id, output, .. } => (id.len() + output.len()) as u64,
          // Native media tokenization differs by provider. Counting bytes
          // conservatively avoids trusting a small quick window with it.
          Content::Image { data, .. } | Content::Document { data, .. } => data.len() as u64,
          Content::File { bytes, .. } => *bytes,
        })
        .saturating_add(64)
      });
      let native = m
        .native
        .as_ref()
        .map_or(0, |n| n.content.to_string().len() as u64);
      total.saturating_add(content.max(native))
    })
}

/// The most a summary by a model of `window` tokens may write: a tenth of
/// its window, at least 8192, at most what a turn asks for (64k, which
/// every provider takes). A long chain's summary carries more each time;
/// cut off, it is thrown away (`summary_complete`), so a tight cap fails
/// every compaction of it.
fn summary_max_tokens(window: u64) -> u32 {
  (window / 10).clamp(8192, 64_000) as u32
}

fn summary_fits(input_bound: u64, window: u64) -> bool {
  input_bound.saturating_add(u64::from(summary_max_tokens(window))) < window
}

fn summary_complete(response: &stitch_providers::Response) -> bool {
  response.stop == stitch_providers::StopReason::EndTurn && !response.text().trim().is_empty()
}

/// What a compacted thread continues in: the latest thread compacted from
/// it (`compacted = true`, continuing it), followed to the newest.
pub(crate) fn current(s: &Shared, thread: &RecordId) -> RecordId {
  lineage(s, thread).pop().expect("one")
}

/// A thread and those compacted from it, oldest first: a report from any
/// of them is the thread's.
pub(crate) fn lineage(s: &Shared, thread: &RecordId) -> Vec<RecordId> {
  let mut out = vec![thread.clone()];
  loop {
    let last = out.last().expect("one").clone();
    let next = current_step(s, &last);
    match next {
      Some(n) if !out.contains(&n) && out.len() < 64 => out.push(n),
      _ => break,
    }
  }
  out
}

/// The thread a thread's conversation starts in: what it continues
/// (forks and compactions read it, never copied), followed to the first.
pub(crate) fn origin(s: &Shared, thread: &RecordId) -> RecordId {
  let index = s.state().index.lock().expect("index lock");
  let mut out = thread.clone();
  for _ in 0..64 {
    let prev = index
      .edges_from(&out)
      .unwrap_or_default()
      .into_iter()
      .find(|e| e.rel == "continues")
      .map(|e| e.dst.id);
    match prev {
      Some(p) if p != out => out = p,
      _ => break,
    }
  }
  out
}

fn current_step(s: &Shared, thread: &RecordId) -> Option<RecordId> {
  let index = s.state().index.lock().expect("index lock");
  index.compacted_into(thread)
}

/// The share of the window past which a thread is compacted (0: never).
fn compact_percent(s: &Shared) -> u8 {
  s.config
    .threads
    .as_ref()
    .and_then(|t| t.compact_at)
    .unwrap_or(80)
    .min(100)
}

fn compact_keep(s: &Shared) -> usize {
  s.config
    .threads
    .as_ref()
    .and_then(|t| t.compact_keep)
    .unwrap_or(10)
}

/// Below this many tokens sent, a thread is near no model's window, and
/// its model's window is not looked up.
const NEAR_NO_WINDOW: u64 = 2_048;

/// Whether a thread's last step sent `model` more than the share of its
/// window `[threads] compact_at` allows.
pub(crate) async fn needs_compacting(s: &Shared, thread: &RecordId, model: &str) -> bool {
  if crate::mobile::small_model(model) {
    return false;
  }
  let pct = compact_percent(s);
  if pct == 0 {
    return false;
  }
  let Ok((root, _)) = s.thread_place(thread) else {
    return false;
  };
  let state = s.state();
  let ctx = ChatContext {
    node: &state.node,
    root: &root,
    index: &state.index,
    blobs: &state.blobs,
  };
  let Some(used) = prompt_tokens(s, &ctx, thread, model) else {
    return false;
  };
  if used < NEAR_NO_WINDOW && crate::window::configured(s, model).is_none() {
    return false;
  }
  used * 100 >= crate::window::of(s, model).await * u64::from(pct)
}

/// How full a thread's next prompt is, in tokens: what its last step sent
/// (the provider's count), or the size of its conversation as Stitch
/// holds it (`conversation_tokens`), whichever is more. A provider that
/// keeps a session of its own (Antigravity) reports only what that
/// session holds, which may be a small part of the conversation another
/// model would be sent (issue 2026-12-11T142121Z-gamer-7y8d: a thread
/// grew to 1.1M tokens while each step reported 114K, never compacted).
///
/// The provider's count is exact when `model` itself reported it, of a
/// provider sent the whole conversation: then it alone counts (the
/// estimate is rough, and its tool definitions and prompt are in it).
pub(crate) fn prompt_tokens(
  s: &Shared,
  ctx: &ChatContext<'_>,
  thread: &RecordId,
  model: &str,
) -> Option<u64> {
  let last = crate::chat::last_usage(ctx, thread).ok().flatten();
  let reported = last
    .as_ref()
    .map(|u| u.input_tokens + u.cache_read_tokens.unwrap_or(0) + u.cache_write_tokens.unwrap_or(0));
  let (provider, name) = model.split_once('/').unwrap_or(("", model));
  let own_session = s
    .config
    .provider_config(provider)
    .is_some_and(|p| p.kind == crate::config::ANTIGRAVITY);
  // No step yet (a thread just compacted, or forked): as before, nothing
  // to measure; a prompt refused as too long is compacted then.
  let reported = reported?;
  let exact = !own_session && last.is_some_and(|u| u.model == name || u.model == model);
  if exact {
    return Some(reported);
  }
  let held = crate::chat::history(ctx, thread)
    .ok()
    .map(|h| conversation_tokens(&h.messages))
    .unwrap_or(0);
  Some(reported.max(held))
}

/// Whether a provider's error says the prompt did not fit.
pub(crate) fn too_long(e: &Error) -> bool {
  too_long_said(&e.to_string())
}

/// `too_long`, from what the error says.
pub(crate) fn too_long_said(said: &str) -> bool {
  let text = said.to_ascii_lowercase();
  [
    "prompt is too long",
    "context_length_exceeded",
    "context window",
    "maximum context length",
    "too many tokens",
    "input is too long",
    // llama.cpp.
    "available context size",
  ]
  .iter()
  .any(|m| text.contains(m))
}

/// Continues a thread in a new one, from a summary and its last messages
/// (`[threads] compact_keep`), marked `compacted`: what is sent to the
/// thread, its reports and its loops go there from now on. A detached
/// thread's new one is detached as it was (goal, budget, model, who it
/// reports to); out of memory, it stays out.
///
/// `outgrew` is the model whose window it outgrew: the new record keeps it,
/// with that window and what the last step sent (`compacted_model`,
/// `compacted_window`, `compacted_tokens`), for the divider the lineage
/// transcript shows. Every path that compacts comes here, so here clients
/// are told (design §2.15, "One conversation"): a note on the old
/// thread's live feed while the summary is written, then
/// `LiveEvent::Compacted` on both feeds.
pub(crate) async fn compact(
  s: &Arc<Shared>,
  thread: &RecordId,
  outgrew: &str,
) -> Result<(RecordId, Compaction)> {
  compact_counted(s, thread, outgrew)
    .await
    .map(|(id, said, _)| (id, said))
}

/// `compact`, with what its summary's model calls spent.
pub(crate) async fn compact_counted(
  s: &Arc<Shared>,
  thread: &RecordId,
  outgrew: &str,
) -> Result<(RecordId, Compaction, SummarySpent)> {
  compact_as(s, thread, outgrew, compact_keep(s), false).await
}

/// The most a compaction of `thread` now (`compact`) may spend on its
/// summary, for a turn with a limit to say beforehand whether it can pay
/// for it. Every summary model it may ask (`summary_models`; the quick one
/// and the thread's, when quick is not enough, both paid) is counted with
/// all it may read, bounded by the bytes it would send (a token is at
/// least a byte: `summary_input_bound`) and by that model's window (more
/// is refused, unpaid), and the most it may write (`summary_max_tokens`). `usd` is `None`
/// when a model's price is not known beforehand.
pub(crate) async fn compaction_bound(
  s: &Arc<Shared>,
  thread: &RecordId,
  turn: &str,
) -> Result<SummarySpent> {
  let (root, _) = s.thread_place(thread)?;
  let before = {
    let state = s.state();
    let ctx = ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    let mut spec = compaction_spec(thread, compact_keep(s));
    let before = loop {
      let (continues, taken) = continues_of(&ctx, &spec)?;
      match summarized(&ctx, &continues, &spec, &taken) {
        // A thread shorter than what is kept is summarized whole.
        Err(Error::Config(e)) if e.starts_with(NOTHING_TO_SUMMARIZE) && spec.last.is_some() => {
          spec.last = None;
        }
        other => break other?,
      }
    };
    let (mut messages, _) = crate::chat::messages_from(before.iter(), ctx.blobs)?;
    messages.push(Message::user(vec![Content::Text(SUMMARY_PROMPT.into())]));
    summary_input_bound(&messages)
  };
  let (model, fallback) = summary_models(s, thread, Some(turn)).await?;
  let mut candidates = vec![model.clone()];
  candidates.extend(fallback.filter(|f| *f != model));
  let mut bound = SummarySpent {
    usd: Some(0.0),
    ..SummarySpent::default()
  };
  let mut unpriced = false;
  for full in &candidates {
    let Ok((provider, _, name)) = s.config.resolve_authenticated(&s.data, Some(full)).await else {
      // Not asked: the summary fails before its call.
      continue;
    };
    let window = crate::window::of(s, full).await;
    let out = u64::from(summary_max_tokens(window));
    let usage = if summary_fits(before, window) {
      stitch_providers::Usage {
        input_tokens: before,
        output_tokens: out,
        ..Default::default()
      }
    } else {
      // Asked whole (refused unpaid when too long), else in parts
      // (`summarize_in_parts`): all of it read once, each part with the
      // summary before it, a summary written for each; a part cut in two
      // once, at worst.
      let parts = 2 * before.div_ceil(part_capacity(window) as u64).max(1);
      stitch_providers::Usage {
        input_tokens: before.min(window) + before + parts * (out + PART_OVERHEAD),
        output_tokens: out * (parts + 1),
        ..Default::default()
      }
    };
    let usd = counted(&provider, full, &name, &usage, None);
    unpriced |= usd.is_none() && provider.metered() && !provider.is_subscription();
    bound.add(&usage, usd);
  }
  if unpriced {
    bound.usd = None;
  }
  Ok(bound)
}

/// Whether a fork asked for is a compaction (design §2.15, "One
/// conversation"): "summarize and truncate" (a summary, then its last
/// messages) at the thread's latest message, dropping nothing, is the
/// same conversation going on, as the app's button and the TUI's
/// `/compact` mean it. A plain fork, a summary of all of it (`/summarize`)
/// and a fork up to a message or without attachments or tool calls stay
/// forks the user made.
pub(crate) fn is_compaction(spec: &ForkSpec) -> bool {
  spec.summarize
    && spec.last.is_some()
    && spec.upto.is_none()
    && !spec.no_attachments
    && !spec.no_tools
    && !spec.as_chat
}

/// A fork as `Request::Fork` asks it: a compaction when it is one
/// (`is_compaction`), else a fork.
pub(crate) async fn requested(s: &Arc<Shared>, spec: ForkSpec) -> Result<RecordId> {
  match spec.last {
    Some(keep) if is_compaction(&spec) => compact_by_user(s, &spec.thread, keep)
      .await
      .map(|(id, _)| id),
    _ => fork(s, spec).await,
  }
}

/// Compacts a thread as the user asked, keeping its last `keep`
/// messages: the newest of its compactions (an earlier one is the same
/// conversation), never while a turn runs on it (its lock is held while
/// the summary is written, as a chat's compaction holds it: a turn sent
/// meanwhile waits and then runs on the new thread), nor while another
/// node's turn has it.
pub(crate) async fn compact_by_user(
  s: &Arc<Shared>,
  thread: &RecordId,
  keep: usize,
) -> Result<(RecordId, Compaction)> {
  let thread = current(s, thread);
  let busy = || {
    if s.rooms.busy(&thread) {
      return Err(Error::Config(format!(
        "a round runs in room {thread}: compact it once the round is over"
      )));
    }
    Ok(())
  };
  busy()?;
  let stand = if crate::rooms::is_room_here(s, &thread) {
    Some(crate::rooms::refuse_if_run_there(s, &thread).await?)
  } else {
    None
  };
  let Ok(_held) = s.detached.locks.of(&thread).try_lock_owned() else {
    return Err(Error::Config(format!(
      "a turn runs on thread {thread}: compact it once the turn is over"
    )));
  };
  // Again, held: one taken since waits for this (`rooms::take_round`).
  busy()?;
  let _compacting = stand
    .as_ref()
    .map(|stand| crate::rooms::Compacting::begin(s, &thread, stand))
    .transpose()?;
  let (root, place) = s.thread_place(&thread)?;
  {
    let state = s.state();
    let ctx = ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    if let Some(crate::chat::Unfinished {
      elsewhere: Some(node),
      ..
    }) = crate::chat::unfinished(&ctx, &thread)?
      && node != state.node.as_str()
    {
      return Err(Error::Config(format!(
        "{node} has the turn of thread {thread}: compact it once the turn is over"
      )));
    }
  }
  let model = crate::modelset::chat_model(s, Some(&thread), &place, None).await;
  compact_as(s, &thread, &model, keep, true)
    .await
    .map(|(id, said, _)| (id, said))
}

/// `compact`, keeping the last `keep` messages; `by_user`: the user asked
/// for it (`compact_by_user`), `model` then the thread's own, its window
/// and what its last step sent said as for one that outgrew it, and the
/// record marked `compacted_by_user`.
async fn compact_as(
  s: &Arc<Shared>,
  thread: &RecordId,
  outgrew: &str,
  keep: usize,
  by_user: bool,
) -> Result<(RecordId, Compaction, SummarySpent)> {
  let is_room = crate::rooms::is_room_here(s, thread);
  let window = if is_room {
    0
  } else {
    crate::window::of(s, outgrew).await
  };
  let compacted_model = if is_room { "room" } else { outgrew };
  let tokens = if is_room {
    None
  } else {
    let (root, _) = s.thread_place(thread)?;
    let state = s.state();
    let ctx = ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    prompt_tokens(s, &ctx, thread, outgrew)
  };
  let note = if by_user {
    "[Compacted as asked: this thread continues in a new thread, from a summary of it and its \
     last messages.]"
      .to_owned()
  } else {
    format!(
      "[This thread is near the {}k-token window of {outgrew}: it continues in a new thread, \
       from a summary of it and its last messages.]",
      window / 1000
    )
  };
  s.live.push(thread.as_str(), LiveEvent::Note(note));
  let spec = compaction_spec(thread, keep);
  let (root, _) = s.thread_place(thread)?;
  let original = root.read_record(thread)?;
  // Its budget as it stands: one the user lifted stays lifted.
  let lifted = s
    .state()
    .index
    .lock()
    .expect("index lock")
    .current_user_value(thread, "budget")
    .ok()
    .flatten()
    .is_some();
  // Its model as it stands: the one its client last picked, else the
  // one it was spawned on.
  // (else the one it last ran on: the continuation keeps it).
  let model = crate::modelset::thread_own(s, thread).await;
  let effective_ttl = crate::meta::thread_ttl(&s.state().index.lock().expect("index lock"), thread);
  let carry = |mut draft: Draft| -> Result<Draft> {
    draft = draft.field("compacted", true)?;
    draft = draft.field("compacted_model", compacted_model)?;
    draft = draft.field("compacted_window", window as i64)?;
    if by_user {
      draft = draft.field("compacted_by_user", true)?;
    }
    if let Some(t) = tokens {
      draft = draft.field("compacted_tokens", t as i64)?;
    }
    if let Some(ttl) = effective_ttl {
      draft = draft.field("ttl_secs", ttl as i64)?;
    }
    for key in [
      "detached",
      "goal",
      "budget",
      "wake",
      "tools",
      "app",
      "app_name",
      "selection",
      "selection_fallback",
      "parent_model",
    ] {
      if key == "budget" && lifted {
        continue;
      }
      if let Some(v) = original.fields.get(key) {
        draft = draft.field(key, v.clone())?;
      }
    }
    if !is_room && let Some(m) = &model {
      draft = draft.field("model", m.as_str())?;
    }
    for rel in ["spawned-by", "reports-to", "assignment"] {
      if let Some(r) = original.refs.first(rel) {
        draft = draft.reference(rel, r.clone())?;
      }
    }
    Ok(draft)
  };
  // A thread shorter than what is kept is summarized whole.
  let mut spent = SummarySpent::default();
  let made = match fork_with(s, spec.clone(), carry, &mut spent, Some(outgrew)).await {
    Err(Error::Config(e)) if e.starts_with(NOTHING_TO_SUMMARIZE) => {
      fork_with(
        s,
        ForkSpec { last: None, ..spec },
        carry,
        &mut spent,
        Some(outgrew),
      )
      .await
    }
    other => other,
  };
  // What its summary's calls spent, made or not, is spent on the thread
  // compacted (whose lock its caller holds): its chain's budget, a
  // schedule's caps and the cost shown count it, once
  // (`detached::spent_by_chain`).
  write_spent(s, thread, &spent);
  let id = made?;
  if s.memory.is_off(thread) {
    let recall = s.memory.may_recall(thread);
    s.memory.switch(s.state(), &root, &id, false, recall)?;
  } else if s.memory.is_switched(thread) {
    // Brought back by the user (`/memory on`): so is its continuation,
    // whatever its place's `memory = false` says (design §2.9).
    s.memory.switch(s.state(), &root, &id, true, false)?;
  }
  eprintln!("thread {thread}: compacted into {id}");
  let said = {
    let index = s.state().index.lock().expect("index lock");
    compaction_of(&index, &id)
  }
  .unwrap_or_else(|| Compaction {
    from: thread.to_string(),
    to: id.to_string(),
    model: outgrew.to_owned(),
    window,
    tokens,
    ..Compaction::default()
  });
  s.live
    .push(thread.as_str(), LiveEvent::Compacted(said.clone()));
  s.live.push(id.as_str(), LiveEvent::Compacted(said.clone()));
  Ok((id, said, spent))
}

/// Writes a summary's model calls (`spent.calls`) as `usage` on `thread`.
fn write_spent(s: &Arc<Shared>, thread: &RecordId, spent: &SummarySpent) {
  if spent.calls.is_empty() {
    return;
  }
  let written = s.thread_place(thread).and_then(|(root, _)| {
    let state = s.state();
    let ctx = ChatContext {
      node: &state.node,
      root: &root,
      index: &state.index,
      blobs: &state.blobs,
    };
    let events = spent.calls.iter().cloned().map(Event::Usage).collect();
    crate::chat::write_spent(&ctx, thread, events)
  });
  if let Err(e) = written {
    eprintln!("thread {thread}: its summary's spend not written: {e}");
  }
}

/// The fork a compaction is: summarize & truncate at the latest message,
/// keeping its last `keep` messages.
fn compaction_spec(thread: &RecordId, keep: usize) -> ForkSpec {
  ForkSpec {
    thread: thread.clone(),
    upto: None,
    last: Some(keep),
    no_attachments: false,
    no_tools: false,
    summarize: true,
    as_chat: false,
    ceilings: Default::default(),
  }
}

/// The compaction a thread is (`compacted = true`, continuing `from`),
/// as clients are told of it: none for any other thread. A compaction
/// written before its figures were kept has `model` empty and `window` 0.
pub fn compaction_of(index: &stitch_store::Index, thread: &RecordId) -> Option<Compaction> {
  let from = index.compacted_from(thread)?;
  let r = index.record(thread).ok().flatten()?;
  let f = &r.fields;
  Some(Compaction {
    from: from.to_string(),
    to: r.id.to_string(),
    model: f
      .get("compacted_model")
      .and_then(serde_json::Value::as_str)
      .unwrap_or_default()
      .to_owned(),
    window: f
      .get("compacted_window")
      .and_then(serde_json::Value::as_u64)
      .unwrap_or(0),
    tokens: f
      .get("compacted_tokens")
      .and_then(serde_json::Value::as_u64),
    kept: f
      .get("continues_last")
      .and_then(serde_json::Value::as_u64)
      .unwrap_or(0),
    summary: f
      .get("summary")
      .and_then(serde_json::Value::as_str)
      .unwrap_or_default()
      .to_owned(),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn summary_writes_a_tenth_of_the_window_within_bounds() {
    assert_eq!(summary_max_tokens(32_000), 8192);
    assert_eq!(summary_max_tokens(200_000), 20_000);
    assert_eq!(summary_max_tokens(1_000_000), 64_000);
    // The reserve for the summary counts in whether a model fits.
    assert!(summary_fits(170_000, 200_000));
    assert!(!summary_fits(185_000, 200_000));
  }

  /// A summary in parts reads every byte of the transcript once, in
  /// order, each part within its capacity, a long entry cut across parts
  /// at character boundaries (issue 2026-12-11T144251Z-gamer-5qkn).
  #[test]
  fn parts_hold_the_whole_transcript_in_order_within_capacity() {
    let entries: Vec<String> = vec![
      "[User]: short".into(),
      format!("[Tool result]: {}", "é".repeat(3000)),
      "[Assistant]: done".into(),
      "x".repeat(900),
    ];
    let parts = pack_parts(&entries, 2048);
    assert!(parts.len() >= 3, "{}", parts.len());
    assert!(parts.iter().all(|p| p.len() <= 2048), "within capacity");
    let joined: String = parts.concat().replace("\n\n", "");
    assert_eq!(joined, entries.concat(), "nothing lost, in order");
    // What fits in one part is one part.
    assert_eq!(pack_parts(&entries[..1], 2048).len(), 1);
  }

  #[test]
  fn a_part_leaves_room_for_the_summaries_in_the_window() {
    // 1M tokens: 64k for the summary before and 64k for the new one.
    assert_eq!(part_capacity(1_000_000), (1_000_000 - 128_000 - 4_096) * 2);
    // Never nothing, however small the window.
    assert!(part_capacity(16_000) >= 8_000);
  }

  /// The size of a conversation as Stitch holds it: text by its bytes,
  /// an image by a fixed count, not its bytes.
  #[test]
  fn a_conversations_size_counts_text_and_images() {
    let messages = vec![
      Message::user(vec![Content::Text("a".repeat(3_000))]),
      Message::user(vec![Content::Image {
        media_type: "image/png".into(),
        data: vec![0; 5_000_000],
      }]),
    ];
    let t = conversation_tokens(&messages);
    assert!((2_600..2_700).contains(&t), "{t}");
    let shown = transcript_entries(&messages);
    assert_eq!(shown[1], "[User: an image, image/png]");
  }

  #[test]
  fn is_plain_stitch_prompt_rejects_custom_and_suffixed_prompts() {
    let rec = |extra: bool| {
      let mut d = Draft::new(kinds::THREAD, Author::user("mbp".parse().unwrap())).unwrap();
      if extra {
        d = d.field("system_extra", true).unwrap();
      }
      d.into_record(
        RecordId::random(jiff::Timestamp::now(), &"mbp".parse().unwrap()),
        jiff::Timestamp::now(),
      )
    };
    let mut plain = crate::prompt::root(
      None,
      "mbp",
      false,
      "# Instructions\n\nRule.\n",
      &Default::default(),
    );
    plain.push_str(&crate::prompt::ssh_hosts(&[]));
    assert!(is_plain_stitch_prompt(&rec(false), &plain));
    assert!(!is_plain_stitch_prompt(&rec(true), &plain));
    assert!(!is_plain_stitch_prompt(
      &rec(false),
      "You are a custom bot."
    ));
    let suffixed = format!("{plain}\n\nExtra custom instructions.");
    assert!(!is_plain_stitch_prompt(&rec(false), &suffixed));
  }
}
