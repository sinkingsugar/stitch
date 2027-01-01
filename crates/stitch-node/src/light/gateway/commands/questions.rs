//! A review is an expiring reference to one complete immutable local question.
//! No answer forwarding, no persistent grants and no inferred approvals.
use super::*;
use stitch_records::{Author, Draft, Ref, kinds};
use stitch_store::RecordRoot;

pub(super) struct Review {
  token: String,
  thread: RecordId,
  question: RecordId,
  fingerprint: Vec<u8>,
  expires: i64,
  issued: Instant,
}
impl Review {
  fn live(&self) -> bool {
    self.expires > now() && self.issued.elapsed() < Duration::from_secs(60)
  }
}
fn local(s: &Shared, thread: &RecordId, index: &Index) -> Option<()> {
  let t = index.record(thread).ok()??;
  let me = s.state().node.as_str();
  tail::visible(index, thread)?;
  (t.node == me
    && crate::weave::runner_in(index, thread, me) == me
    && !crate::rooms::is_room(index, thread))
  .then_some(())
}
fn eligible(s: &Shared, t: &RecordId) -> bool {
  !s.detached.is_stopping()
    && !crate::selfimprove::is_fixer(s, t)
    && crate::apps::threads::owner_of(s, t).is_none()
    && crate::spaces::open::open_space(s, t).is_none()
}
fn can_reply(s: &Shared, t: &RecordId) -> bool {
  if detached::is_running(s, t) {
    return false;
  }
  let Ok((root, _)) = s.thread_place(t) else {
    return false;
  };
  let Ok(mut index) = s.state().index.lock() else {
    return false;
  };
  index.refresh(&root).is_ok()
    && !crate::profile::is_untrusted(&index, t, &[])
    && local(s, t, &index).is_some()
    && index
      .sources(kinds::QUESTION, "thread", t, None)
      .is_ok_and(|qs| {
        qs.into_iter()
          .all(|q| index.question_answered(&Ref::to(q.id)).unwrap_or(false))
      })
}
struct Prompt {
  kind: &'static str,
  text: String,
  fingerprint: Vec<u8>,
}
fn prompt(
  s: &Shared,
  index: &Index,
  root: &RecordRoot,
  t: &RecordId,
  id: &RecordId,
) -> Option<Prompt> {
  let q = index.record(id).ok()??;
  if q.kind != kinds::QUESTION
    || q.node != s.state().node.as_str()
    || q.repo != index.record(t).ok()??.repo
    || index.is_deleted(id).ok()?
    || index.question_answered(&Ref::to(id.clone())).ok()?
  {
    return None;
  }
  let record = root.read_record(id).ok()?;
  if record.id != *id
    || record.author.node != s.state().node
    || record.kind.as_str() != kinds::QUESTION
    || !record.attachments.is_empty()
    || record.refs.get("thread") != [Ref::to(t.clone())]
    || record.refs.iter().count() != 1
    || serde_json::to_value(&record.fields).ok()? != q.fields
  {
    return None;
  }
  let fields = q.fields.as_object()?;
  if fields.keys().any(|k| {
    !matches!(
      k.as_str(),
      "approval" | "choices" | "command" | "session" | "grant" | "place"
    )
  }) {
    return None;
  }
  let (kind, text) = if q.fields["approval"] == true {
    let choices = &q.fields["choices"];
    if choices != &json!(["allow", "decline"]) && choices != &json!(["allow", "always", "decline"])
    {
      return None;
    }
    let session = q.fields["session"].as_str()?;
    // A short allowlist excludes persistent operations (folder sync, clone,
    // mode changes), browser context and handoffs even when no file is present.
    if !matches!(session, "main" | crate::tools::STEPS_SESSION) {
      return None;
    }
    let command = q.fields["command"].as_str()?;
    let place = q.fields["place"].as_str().unwrap_or("unspecified");
    (
      "approval",
      format!("Session: {session}\nPlace: {place}\nCommand:\n{command}"),
    )
  } else if fields
    .keys()
    .all(|k| matches!(k.as_str(), "approval" | "choices"))
    && (!fields.contains_key("approval") || q.fields["approval"] == false)
    && (!fields.contains_key("choices") || q.fields["choices"] == json!(["text"]))
  {
    ("text", record.body.clone())
  } else {
    return None;
  };
  if text.trim().is_empty()
    || text.len() > 2048
    || text.chars().any(|c| {
      (c.is_control() && c != '\n') || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
    })
  {
    return None;
  }
  Some(Prompt {
    kind,
    text,
    fingerprint: Sha256::digest(record.to_text()).to_vec(),
  })
}
impl Trial {
  pub(super) fn target(&self, s: &Shared, token: &str, reply: bool) -> Option<RecordId> {
    let t = self.threads.as_ref()?.offers.lock().ok()?.resolve(token)?;
    tail::read(&self.index, &t)?;
    (eligible(s, &t) && (!reply || can_reply(s, &t))).then_some(t)
  }
  pub(in crate::light) fn actions(&self, t: &RecordId, result: &mut Value) -> Option<()> {
    let cmds = self.commands()?;
    let s = cmds.owner.upgrade()?;
    if !(cmds.writes.reply || cmds.writes.answer) || !eligible(&s, t) {
      return None;
    }
    if cmds.writes.reply && can_reply(&s, t) {
      result["canReply"] = json!(true);
    }
    if !cmds.writes.answer {
      return None;
    }
    let (root, _) = s.thread_place(t).ok()?;
    let mut reviews = cmds.reviews.lock().ok()?;
    let mut index = s.state().index.lock().ok()?;
    index.refresh(&root).ok()?;
    local(&s, t, &index)?;
    reviews.retain(|r| r.live());
    let mut questions = Vec::new();
    for q in index.sources(kinds::QUESTION, "thread", t, None).ok()? {
      let Some(p) = prompt(&s, &index, &root, t, &q.id) else {
        continue;
      };
      let token = hex(&random::<24>()?);
      let expires = self.expires.min(now() + 60);
      questions.push(json!({"review":token,"kind":p.kind,"prompt":p.text,"expires":expires}));
      if reviews.len() >= 128 {
        reviews.remove(0);
      }
      reviews.push(Review {
        token,
        thread: t.clone(),
        question: q.id,
        fingerprint: p.fingerprint,
        expires,
        issued: Instant::now(),
      });
      if questions.len() >= 4 {
        break;
      }
    }
    result["questions"] = json!(questions);
    Some(())
  }
  pub(super) fn decide(&self, s: &Shared, a: Answer) -> Option<u8> {
    let t = self.target(s, &a.thread, false)?;
    let (root, _) = s.thread_place(&t).ok()?;
    let mut reviews = self.commands()?.reviews.lock().ok()?;
    let pos = reviews
      .iter()
      .position(|r| r.thread == t && r.token == a.review)?;
    let r = reviews.remove(pos);
    let mut index = s.state().index.lock().ok()?;
    index.refresh(&root).ok()?;
    local(s, &t, &index)?;
    let p = prompt(s, &index, &root, &t, &r.question)?;
    if r.fingerprint != p.fingerprint {
      return None;
    }
    let (choice, body) = match (p.kind, a.choice.as_str(), a.text) {
      ("text", "text", Some(text)) if valid(&text) => ("text", text),
      ("approval", "allow", None) => ("allow", String::new()),
      ("approval", "deny", None) => ("decline", String::new()),
      _ => return None,
    };
    let node = &s.state().node;
    let draft = Draft::new(kinds::ANSWER, Author::user(node.clone()))
      .ok()?
      .field("choice", choice)
      .ok()?
      .reference("answers", Ref::to(r.question.clone()))
      .ok()?
      .body(body);
    if !r.live() || !self.fresh(a.expires) {
      return None;
    }
    reviews.retain(|other| other.question != r.question);
    if root.publish(node, draft).is_err() || index.refresh(&root).is_err() {
      return Some(CLAIM);
    }
    s.detached.answered.notify_waiters();
    Some(ACCEPT)
  }
}
