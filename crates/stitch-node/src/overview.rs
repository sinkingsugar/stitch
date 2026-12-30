//! Shared ranking for local FFI dashboards and light reads. No network or sync.
use std::{collections::HashSet, time::Instant};
use stitch_store::{Index, IndexedRecord};

pub struct Card {
  pub lane: String,
  pub title: String,
  pub subtitle: String,
  pub at: i64,
  pub thread: Option<String>,
  pub question: Option<String>,
  pub pinned: bool,
}

pub fn cards(
  index: &Index,
  running: Vec<String>,
  subtitle: impl Fn(&IndexedRecord, Option<String>) -> String,
) -> crate::Result<(Vec<Card>, u64)> {
  let start = Instant::now();
  let mut cards = Vec::with_capacity(42);
  let mut asked = HashSet::new();
  for (id, _) in index.first_open_questions(12)? {
    let Some(q) = index.record(&id)? else {
      continue;
    };
    let thread = index
      .edges_from(&id)?
      .into_iter()
      .find(|e| e.rel == "thread")
      .map(|e| e.dst.id);
    let title = thread.as_ref().and_then(|t| index.title(t).ok().flatten());
    if let Some(t) = &thread {
      asked.insert(t.clone());
    }
    cards.push(Card {
      lane: "attention".into(),
      title: title.unwrap_or_else(|| "Review request".into()),
      subtitle: format!("Review · {}", q.node),
      at: q.created.as_second(),
      thread: thread.map(|t| t.to_string()),
      question: Some(id.to_string()),
      pinned: false,
    });
  }
  let questions = start.elapsed().as_micros() as u64;
  let running: HashSet<_> = running.into_iter().collect();

  let mut lanes = [Vec::new(), Vec::new(), Vec::new()];
  for (r, at, pinned) in index.listed_with_pins()? {
    if asked.contains(&r.id) {
      continue;
    }
    let state = crate::chat::detached_state(index, &r)?;
    let lane = match state.as_deref() {
      Some("blocked" | "waiting") => 0,
      Some("working" | "running") => 1,
      _ if running.contains(r.id.as_str()) => 1,
      _ => 2,
    };
    let rows = &mut lanes[lane];
    let at = at.as_second();
    // Recent ignores pins but keeps list order on ties at one-second precision.
    let pos = if lane == 2 {
      rows.partition_point(|(_, time, _, _)| *time >= at)
    } else {
      rows.len()
    };
    if pos < 10 {
      rows.insert(pos, (r, at, pinned, state));
      rows.truncate(10);
    }
  }
  for (lane, rows) in ["attention", "active", "recent"].into_iter().zip(lanes) {
    for (r, at, pinned, state) in rows {
      cards.push(Card {
        lane: lane.into(),
        title: index
          .lineage_title(&r.id)
          .unwrap_or_else(|| "(untitled)".into()),
        subtitle: subtitle(&r, state),
        at,
        thread: Some(r.id.to_string()),
        question: None,
        pinned,
      });
    }
  }
  Ok((cards, questions))
}
