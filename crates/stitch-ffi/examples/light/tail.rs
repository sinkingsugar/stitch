use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

const WINDOW: Duration = Duration::from_secs(600);
struct Offer {
  thread: RecordId,
  token: String,
  offered: Instant,
}
#[derive(Default)]
pub(super) struct Offers(Vec<Offer>);
impl Offers {
  pub(super) fn offer(&mut self, thread: RecordId) -> Option<String> {
    self.0.retain(|o| o.offered.elapsed() < WINDOW);
    let token = match self.0.iter().position(|o| o.thread == thread) {
      Some(i) => self.0.remove(i).token,
      None => URL_SAFE_NO_PAD.encode(random::<24>()?),
    };
    if self.0.len() >= 128 {
      self.0.remove(0);
    }
    self.0.push(Offer {
      thread,
      token: token.clone(),
      offered: Instant::now(),
    });
    Some(token)
  }
  pub(super) fn resolve(&self, token: &str) -> Option<RecordId> {
    self
      .0
      .iter()
      .find(|o| o.token == token && o.offered.elapsed() < WINDOW)
      .map(|o| o.thread.clone())
  }
}

#[test]
fn expired_offer_is_not_renewed_by_lookup() {
  let mut offers = Offers::default();
  let id = RecordId::random(jiff::Timestamp::now(), &"sample".parse().unwrap());
  let old = offers.offer(id.clone()).unwrap();
  offers.0[0].offered -= WINDOW;
  assert!(offers.resolve(&old).is_none());
  assert_ne!(offers.offer(id).unwrap(), old);
}

// A question's edge alone isn't authority. Only offer extant listed thread
// records, and recheck on a fresh snapshot even for a recent offer.
pub(super) fn visible(index: &Index, id: &RecordId) -> Option<PathBuf> {
  let r = index.record(id).ok()??;
  if r.kind != stitch_records::kinds::THREAD
    || index.is_deleted(id).ok()?
    || index.try_compaction_newest(id).ok()? != *id
    || !index.rewinds(id).ok()?.is_empty()
    || !index.segment_rewinds(id).ok()?.is_empty()
  {
    return None;
  }
  Some(PathBuf::from(index.roots().ok()?.get(&r.repo.to_string())?))
}

fn message(event: Event) -> Option<Value> {
  let Event::Msg(m) = event else { return None };
  if stitch_node::chat::unshown(&m) || m.id == "summary" {
    return None;
  }
  let role = match (m.role, m.from.as_deref()) {
    (Role::User, None | Some("user")) => "user",
    (Role::User, Some(from)) if from.starts_with("user@") => "user",
    (Role::Assistant, None) => "assistant",
    _ => return None,
  };
  let mut text = String::new();
  for part in m.parts {
    if let Part::Text { text: part } = part {
      if !text.is_empty() && !text.ends_with('\n') {
        text.push_str("\n\n");
      }
      text.push_str(&part);
    }
  }
  let text = stitch_memory::without_markers(&text);
  let text: String = text
    .trim()
    .chars()
    .take(1200)
    .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
    .collect();
  (!text.is_empty()).then(|| json!({"role":role,"text":text}))
}

pub(super) fn read(path: &Path, thread: &RecordId) -> Option<Vec<Value>> {
  let index = Index::snapshot(path).ok()?;
  let root = visible(&index, thread)?;
  let segments = index.thread_segments(thread).ok()?;
  drop(index);
  // Don't guess a branch on a fork, rewind or incomplete sync. Require a
  // single linear chain and never use a client- or index-supplied file name.
  let mut children = std::collections::HashMap::new();
  for (id, prev, _) in &segments {
    if children.insert(prev.as_ref(), id).is_some() {
      return None;
    }
  }
  let mut chain = Vec::new();
  let mut prev = None;
  while let Some(id) = children.remove(&prev) {
    chain.push(id);
    prev = Some(id);
  }
  if !children.is_empty() {
    return None;
  }
  let mut messages = Vec::new();
  let mut remaining = 8 * 1024 * 1024_u64;
  let dir = root.join("threads").join(thread.as_str());
  for i in (0..chain.len()).rev().take(24) {
    let id = chain[i];
    let file = dir.join(format!("{id}.jsonl"));
    for component in [&root.join("threads"), &dir, &file] {
      if component.symlink_metadata().ok()?.is_symlink() {
        return None;
      }
    }
    if !file.is_file() {
      return None;
    }
    let mut text = String::new();
    let n = std::fs::File::open(file)
      .ok()?
      .take(remaining + 1)
      .read_to_string(&mut text)
      .ok()?;
    remaining = remaining.checked_sub(n as u64)?;
    let s = Segment::parse(&text).ok()?;
    if s.header.thread != *thread
      || s.header.segment != *id
      || s.header.rewind.is_some()
      || s.header.upto.is_some()
      || s.header.prev.as_ref() != i.checked_sub(1).map(|j| chain[j])
    {
      return None;
    }
    messages.extend(
      s.events
        .into_iter()
        .rev()
        .filter_map(message)
        .take(10 - messages.len()),
    );
    if messages.len() == 10 {
      break;
    }
  }
  messages.reverse();
  Some(messages)
}
