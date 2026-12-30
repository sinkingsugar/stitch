//! A thread's open segment (design §2.5): the steps of a turn appended to
//! one file, `<root>/journal/<thread>/<segment>.jsonl`, as they are done,
//! never synced; sealed into the layout (`threads/<thread>/<segment>.jsonl`,
//! the same name and content) when the turn ends, before the repository
//! syncs, or when the node starts and finds one left. Readers on this node
//! read it with the sealed segments, so a step is seen the moment it is
//! written; other nodes see it once sealed. A segment per turn instead of
//! per step: fewer files, each fuller than a disk block.
//!
//! A write that fails (a full disk) is undone. What a crash still leaves is
//! read line by line: a last line cut short is left out. A file with no
//! readable header, or with another unreadable line, is kept beside as
//! `<segment>.jsonl.unreadable` (its readable steps sealed), so it never
//! stops the node from starting.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use jiff::Timestamp;
use stitch_records::{Event, NodeName, RecordId, Segment};

use crate::error::IoContext;
use crate::root::{ItemPath, RecordRoot};
use crate::{Error, Result};

const JOURNAL_DIR: &str = "journal";

/// One lock per thread journal in this process: appending and sealing
/// never overlap, so nothing is written into a file once it is sealed.
fn lock_of(dir: &Path) -> Arc<Mutex<()>> {
  static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
  LOCKS
    .get_or_init(Default::default)
    .lock()
    .expect("journal locks")
    .entry(dir.to_owned())
    .or_default()
    .clone()
}

impl RecordRoot {
  fn journal_dir(&self, thread: &RecordId) -> PathBuf {
    self.dir().join(JOURNAL_DIR).join(thread.as_str())
  }

  /// The open segment file of a thread, if any: its ID and path.
  fn journal_file(&self, thread: &RecordId) -> Result<Option<(RecordId, PathBuf)>> {
    let dir = self.journal_dir(thread);
    let Ok(entries) = fs::read_dir(&dir) else {
      return Ok(None);
    };
    let mut found = Vec::new();
    for e in entries {
      let e = e.at(&dir)?;
      let name = e.file_name();
      let Some(id) = name
        .to_str()
        .and_then(|n| n.strip_suffix(".jsonl"))
        .and_then(|n| n.parse::<RecordId>().ok())
      else {
        continue;
      };
      found.push((id, e.path()));
    }
    found.sort();
    Ok(found.pop())
  }

  /// Appends a step's events to the thread's open segment, starting one
  /// after `prev` when none is open (the turn's first step, or the open
  /// one was sealed meanwhile: `prev` is then the one sealed). Returns the
  /// open segment's ID, which it keeps once sealed.
  pub fn append_step(
    &self,
    node: &NodeName,
    thread: &RecordId,
    prev: Option<RecordId>,
    events: Vec<Event>,
  ) -> Result<RecordId> {
    self.append_step_from(node, thread, prev, None, events)
  }

  /// `append_step`; a segment it starts begins a branch from `rewind`
  /// (the rewind record, and the message of `prev` it follows: design
  /// §2.15, "Rewinding a thread").
  pub fn append_step_from(
    &self,
    node: &NodeName,
    thread: &RecordId,
    prev: Option<RecordId>,
    rewind: Option<(RecordId, Option<String>)>,
    events: Vec<Event>,
  ) -> Result<RecordId> {
    if self.purged().contains(thread.as_str()) {
      return Err(Error::Mismatch {
        path: format!("journal/{thread}"),
        message: "the thread was deleted".into(),
      });
    }
    let dir = self.journal_dir(thread);
    let lock = lock_of(&dir);
    let _held = lock.lock().expect("journal lock");
    let mut lines = String::new();
    for e in &events {
      lines.push_str(&serde_json::to_string(&e.to_value()).expect("an event serializes"));
      lines.push('\n');
    }
    match self.journal_file(thread)? {
      // The one this turn writes: the step goes on it. Not after a line a
      // crash cut short: the step would be lost with it.
      Some((id, path)) if prev.as_ref() == Some(&id) && ends_a_line(&path)? => {
        let mut f = fs::OpenOptions::new().append(true).open(&path).at(&path)?;
        let len = f.metadata().at(&path)?.len();
        if let Err(e) = f.write_all(lines.as_bytes()).and_then(|()| f.sync_data()) {
          // No torn line for later steps to follow, none written twice.
          let _ = f.set_len(len);
          return Err(e).at(&path);
        }
        self.note_journal_changed();
        Ok(id)
      }
      open => {
        // One left by a loop before this one: it goes first, whole.
        if open.is_some() {
          self.seal_locked(thread)?;
        }
        let at = Timestamp::now();
        let id = RecordId::generate(at, node, &mut rand::rng());
        let mut segment = Segment::new(id.clone(), thread.clone(), at, node.clone(), prev);
        if let Some((r, upto)) = rewind {
          segment.header.rewind = Some(r);
          segment.header.upto = upto;
        }
        let mut text = segment.to_text();
        text.push_str(&lines);
        fs::create_dir_all(&dir).at(&dir)?;
        let path = dir.join(format!("{id}.jsonl"));
        let mut f = fs::OpenOptions::new()
          .write(true)
          .create_new(true)
          .open(&path)
          .at(&path)?;
        if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
          let _ = fs::remove_file(&path);
          return Err(e).at(&path);
        }
        if let Ok(d) = fs::File::open(&dir) {
          let _ = d.sync_all();
        }
        self.note_journal_changed();
        Ok(id)
      }
    }
  }

  /// The thread's open segment as written so far (what of it reads), and
  /// when its last step was written.
  pub fn open_segment(&self, thread: &RecordId) -> Result<Option<(Segment, Timestamp)>> {
    let Some((_, path)) = self.journal_file(thread)? else {
      return Ok(None);
    };
    let Ok(bytes) = fs::read(&path) else {
      // Sealed meanwhile.
      return Ok(None);
    };
    let at = fs::metadata(&path)
      .and_then(|m| m.modified())
      .ok()
      .and_then(|t| Timestamp::try_from(t).ok())
      .unwrap_or_else(Timestamp::now);
    Ok(parse_open(&bytes).map(|(s, _)| (s, at)))
  }

  /// When the thread's open segment last had a step written, without
  /// reading it (a reader polling for news: `None` when none is open).
  pub fn open_segment_at(&self, thread: &RecordId) -> Option<Timestamp> {
    let (_, path) = self.journal_file(thread).ok()??;
    fs::metadata(&path)
      .and_then(|m| m.modified())
      .ok()
      .and_then(|t| Timestamp::try_from(t).ok())
  }

  /// Seals the thread's open segment: into the layout, whole and
  /// immutable, under the same ID. Returns it, if one was open.
  pub fn seal(&self, thread: &RecordId) -> Result<Option<RecordId>> {
    let dir = self.journal_dir(thread);
    let lock = lock_of(&dir);
    let _held = lock.lock().expect("journal lock");
    self.seal_locked(thread)
  }

  fn seal_locked(&self, thread: &RecordId) -> Result<Option<RecordId>> {
    // A file set aside leaves an older one, if any, to seal.
    while let Some((id, path)) = self.journal_file(thread)? {
      // A deleted thread's turn, stopping: what it wrote goes.
      if self.purged().contains(thread.as_str()) {
        let _ = fs::remove_dir_all(self.journal_dir(thread));
        return Ok(None);
      }
      let bytes = fs::read(&path).at(&path)?;
      let Some((segment, damaged)) = parse_open(&bytes) else {
        set_aside(&path, "no readable header")?;
        continue;
      };
      let whole = segment.to_text();
      let item = ItemPath::Segment {
        thread: thread.clone(),
        segment: id.clone(),
      };
      // Sealed before, the journal left behind (a crash between the two).
      if !self.write_new_item(&item, whole.as_bytes())? && self.read(&item)? != whole.as_bytes() {
        set_aside(&path, "already sealed with different content")?;
        continue;
      }
      if damaged {
        set_aside(&path, "sealed without its unreadable lines")?;
      } else {
        fs::remove_file(&path).at(&path)?;
      }
      let _ = fs::remove_dir(self.journal_dir(thread));
      return Ok(Some(id));
    }
    Ok(None)
  }

  /// Seals every open segment of the root (before it syncs, and when the
  /// node starts). Returns how many.
  pub fn seal_all(&self) -> Result<usize> {
    Ok(self.seal_all_segments()?.len())
  }

  /// `seal_all`, telling what it sealed: each thread with its segment.
  pub fn seal_all_segments(&self) -> Result<Vec<(RecordId, RecordId)>> {
    let (sealed, result) = self.seal_each();
    result.map(|()| sealed)
  }

  /// `seal_all_segments`, going on past a thread that fails: what was
  /// sealed (for the caller to index), and the first failure.
  pub(crate) fn seal_each(&self) -> (Vec<(RecordId, RecordId)>, Result<()>) {
    let mut sealed = Vec::new();
    let mut result = Ok(());
    let top = self.dir().join(JOURNAL_DIR);
    let Ok(entries) = fs::read_dir(&top) else {
      return (sealed, result);
    };
    for e in entries {
      let thread = match e.at(&top) {
        Ok(e) => e.file_name().to_str().and_then(|t| t.parse().ok()),
        Err(e) => {
          result = result.and(Err(e));
          break;
        }
      };
      let Some(thread): Option<RecordId> = thread else {
        continue;
      };
      match self.seal(&thread) {
        Ok(Some(segment)) => sealed.push((thread, segment)),
        Ok(None) => {}
        Err(e) => result = result.and(Err(e)),
      }
    }
    (sealed, result)
  }
}

/// An open file's segment: its header and every event line that reads, and
/// whether more than a last line cut short (a crash mid-write) was left out.
/// `None` without a readable header.
fn parse_open(bytes: &[u8]) -> Option<(Segment, bool)> {
  if let Some(s) = std::str::from_utf8(bytes)
    .ok()
    .and_then(|t| Segment::parse(t).ok())
  {
    return Some((s, false));
  }
  let mut lines = bytes.split(|b| *b == b'\n').peekable();
  let header = std::str::from_utf8(lines.next()?).ok()?;
  let mut segment = Segment::parse(header).ok()?;
  let mut damaged = false;
  while let Some(line) = lines.next() {
    // Each line read as a segment of its own, under the same header.
    let read = std::str::from_utf8(line)
      .ok()
      .and_then(|l| Segment::parse(&format!("{header}\n{l}\n")).ok());
    match read {
      Some(s) => segment.events.extend(s.events),
      // The last piece has no newline after it: cut short.
      None => damaged |= lines.peek().is_some(),
    }
  }
  Some((segment, damaged))
}

/// Whether the file ends where a line does (or cannot take one: empty).
fn ends_a_line(path: &Path) -> Result<bool> {
  let mut f = fs::File::open(path).at(path)?;
  if f.metadata().at(path)?.len() == 0 {
    return Ok(false);
  }
  let mut last = [0];
  f.seek(SeekFrom::End(-1)).at(path)?;
  f.read_exact(&mut last).at(path)?;
  Ok(last == *b"\n")
}

/// Renames an open segment that cannot be sealed as it is, so it is kept
/// and no longer read. A rename needs no disk space.
fn set_aside(path: &Path, why: &str) -> Result<()> {
  let size = fs::metadata(path).at(path)?.len();
  let mut to = path.as_os_str().to_owned();
  to.push(".unreadable");
  fs::rename(path, &to).at(path)?;
  eprintln!(
    "{}: open segment of {size} bytes, {why}: set aside as {}",
    path.display(),
    Path::new(&to).display()
  );
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::root::Role;
  use stitch_records::{Msg, Part, Role as MRole};

  fn msg(id: &str, text: &str) -> Event {
    Event::Msg(Msg {
      id: id.into(),
      at: Timestamp::now(),
      role: MRole::User,
      from: None,
      model: None,
      parts: vec![Part::Text { text: text.into() }],
      native: None,
    })
  }

  #[test]
  fn steps_go_on_one_segment_sealed_whole_under_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let node: NodeName = "mbp".parse().unwrap();
    let thread = RecordId::generate(Timestamp::now(), &node, &mut rand::rng());
    let a = root
      .append_step(&node, &thread, None, vec![msg("m1", "one")])
      .unwrap();
    let b = root
      .append_step(&node, &thread, Some(a.clone()), vec![msg("m2", "two")])
      .unwrap();
    assert_eq!(a, b, "one segment for the turn");
    let (open, _) = root.open_segment(&thread).unwrap().unwrap();
    assert_eq!(open.events.len(), 2);
    // Not in the layout (nothing syncs it) until sealed.
    assert!(root.scan().unwrap().is_empty());
    // Sealed meanwhile (a sync): the next step starts the next segment.
    assert_eq!(root.seal(&thread).unwrap(), Some(a.clone()));
    assert_eq!(root.scan().unwrap().len(), 1);
    let c = root
      .append_step(&node, &thread, Some(a.clone()), vec![msg("m3", "three")])
      .unwrap();
    assert_ne!(c, a);
    let (open, _) = root.open_segment(&thread).unwrap().unwrap();
    assert_eq!(open.header.prev, Some(a.clone()));
    // A line cut short by a crash is left out when sealed.
    let path = root.journal_file(&thread).unwrap().unwrap().1;
    fs::OpenOptions::new()
      .append(true)
      .open(&path)
      .unwrap()
      .write_all(b"{\"t\":\"msg\",\"id\":")
      .unwrap();
    assert_eq!(root.seal_all().unwrap(), 1);
    let sealed = Segment::parse(
      &String::from_utf8(
        root
          .read(&ItemPath::Segment {
            thread: thread.clone(),
            segment: c,
          })
          .unwrap(),
      )
      .unwrap(),
    )
    .unwrap();
    assert_eq!(sealed.events.len(), 1);
    assert!(root.open_segment(&thread).unwrap().is_none());
  }

  struct Fx {
    _dir: tempfile::TempDir,
    root: RecordRoot,
    node: NodeName,
  }

  impl Fx {
    fn new() -> Fx {
      let dir = tempfile::tempdir().unwrap();
      let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
      Fx {
        _dir: dir,
        root,
        node: "mbp".parse().unwrap(),
      }
    }

    fn thread(&self) -> RecordId {
      RecordId::generate(Timestamp::now(), &self.node, &mut rand::rng())
    }

    fn step(&self, thread: &RecordId, prev: Option<RecordId>, m: &str) -> (RecordId, PathBuf) {
      let id = self
        .root
        .append_step(&self.node, thread, prev, vec![msg(m, "héllo")])
        .unwrap();
      let path = self.root.journal_file(thread).unwrap().unwrap().1;
      (id, path)
    }

    fn sealed(&self, thread: &RecordId, segment: &RecordId) -> Segment {
      let bytes = self
        .root
        .read(&ItemPath::Segment {
          thread: thread.clone(),
          segment: segment.clone(),
        })
        .unwrap();
      Segment::parse(&String::from_utf8(bytes).unwrap()).unwrap()
    }
  }

  fn aside(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.unreadable", path.display()))
  }

  fn append(path: &Path, bytes: &[u8]) {
    let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
  }

  fn ids(s: &Segment) -> Vec<&str> {
    s.events
      .iter()
      .map(|e| match e {
        Event::Msg(m) => m.id.as_str(),
        _ => panic!("a message"),
      })
      .collect()
  }

  /// What a full disk leaves: a segment with no readable header.
  #[test]
  fn a_segment_without_a_header_is_set_aside_and_the_rest_seal() {
    for left in [&b""[..], b"{\"v\":1,\"segment\":\"2026-"] {
      let fx = Fx::new();
      let (broken, other) = (fx.thread(), fx.thread());
      let (_, path) = fx.step(&broken, None, "m1");
      fs::write(&path, left).unwrap();
      let (kept, _) = fx.step(&other, None, "m1");
      assert!(fx.root.open_segment(&broken).unwrap().is_none());
      assert_eq!(fx.root.seal_all().unwrap(), 1);
      assert_eq!(ids(&fx.sealed(&other, &kept)), ["m1"]);
      assert!(!path.exists());
      assert_eq!(fs::read(aside(&path)).unwrap(), left);
      let (next, _) = fx.step(&broken, None, "m2");
      assert_eq!(fx.root.seal(&broken).unwrap(), Some(next));
    }
  }

  #[test]
  fn an_older_open_segment_seals_past_an_unreadable_newer_one() {
    let fx = Fx::new();
    let thread = fx.thread();
    let (older, path) = fx.step(&thread, None, "m1");
    let newer = path.with_file_name("2099-01-01T000000Z-mbp-aaaa.jsonl");
    fs::write(&newer, b"").unwrap();
    assert_eq!(fx.root.seal_all().unwrap(), 1);
    assert_eq!(ids(&fx.sealed(&thread, &older)), ["m1"]);
    assert!(aside(&newer).exists());
  }

  #[test]
  fn a_file_cut_inside_a_character_keeps_its_earlier_steps() {
    let fx = Fx::new();
    let thread = fx.thread();
    let (id, path) = fx.step(&thread, None, "m1");
    append(&path, b"{\"t\":\"msg\",\"id\":\"m2\",\"x\":\"h\xc3");
    assert_eq!(
      ids(&fx.root.open_segment(&thread).unwrap().unwrap().0),
      ["m1"]
    );
    assert_eq!(fx.root.seal_all().unwrap(), 1);
    assert_eq!(ids(&fx.sealed(&thread, &id)), ["m1"]);
    assert!(!path.exists() && !aside(&path).exists(), "only cut short");
  }

  #[test]
  fn an_unreadable_line_loses_no_readable_step() {
    let fx = Fx::new();
    let thread = fx.thread();
    let (id, path) = fx.step(&thread, None, "m1");
    append(&path, b"\0\0\xff\0\n");
    fx.step(&thread, Some(id.clone()), "m2");
    let left = fs::read(&path).unwrap();
    let (open, _) = fx.root.open_segment(&thread).unwrap().unwrap();
    assert_eq!(ids(&open), ["m1", "m2"]);
    assert_eq!(fx.root.seal_all().unwrap(), 1);
    assert_eq!(ids(&fx.sealed(&thread, &id)), ["m1", "m2"]);
    assert!(!path.exists());
    assert_eq!(fs::read(aside(&path)).unwrap(), left);
  }

  #[test]
  fn a_step_never_follows_a_line_cut_short() {
    let fx = Fx::new();
    let thread = fx.thread();
    let (first, path) = fx.step(&thread, None, "m1");
    append(&path, b"{\"t\":\"msg\",");
    let (next, _) = fx.step(&thread, Some(first.clone()), "m2");
    assert_ne!(next, first);
    assert_eq!(ids(&fx.sealed(&thread, &first)), ["m1"]);
    let (open, _) = fx.root.open_segment(&thread).unwrap().unwrap();
    assert_eq!(ids(&open), ["m2"]);
    assert_eq!(open.header.prev, Some(first));
  }

  #[test]
  fn a_segment_sealed_with_other_content_is_left_and_the_journals_set_aside() {
    let fx = Fx::new();
    let thread = fx.thread();
    let (id, path) = fx.step(&thread, None, "m1");
    let left = fs::read(&path).unwrap();
    assert_eq!(fx.root.seal_all().unwrap(), 1);
    let sealed = fx.sealed(&thread, &id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &left).unwrap();
    append(
      &path,
      format!("{}\n", msg("m2", "two").to_value()).as_bytes(),
    );
    let journal = fs::read(&path).unwrap();
    assert_eq!(fx.root.seal_all().unwrap(), 0);
    assert_eq!(fx.sealed(&thread, &id), sealed);
    assert!(!path.exists());
    assert_eq!(fs::read(aside(&path)).unwrap(), journal);
  }
}
