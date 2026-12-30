//! Deleting threads (design §2.5, "Deleting a thread" and "Ephemeral
//! threads"; docs/records.md §4, `deletion`): the user's `deletion` record
//! (or a node-authored `deletion` with `reason = "expired"` for an idle
//! ephemeral thread, never an agent's run) names threads; every node
//! removes each thread's record and segments, and the records that exist
//! only for it, and no sync brings them back.
//!
//! - **What goes with a thread:** a record of another kind than `thread`
//!   and `deletion` whose `thread`, `target`, `answers` or `claims`
//!   reference names it or another record going (its reports, questions
//!   and their answers, `set`s on it, its toolset changes, assignments for
//!   it and their claims), and a schedule that reports to it. Never another
//!   thread: the threads it spawned, its forks and the threads that report
//!   to it stay.
//! - **What a root refuses:** each root keeps the IDs it purged, and every
//!   deleted thread's, in `purged` (local, never synced). A file of a
//!   purged record, of a deleted thread's segments, or of a record that
//!   would go with one is not written, whether it comes by sync or from a
//!   loop still running here.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::sync::Arc;

use stitch_records::{BlobHash, Record, RecordId, kinds};

use crate::{BlobStore, Index, ItemPath, RecordRoot, Result};

/// Whether a record of `kind` goes with what its `rel` reference names.
pub fn goes_with(kind: &str, rel: &str) -> bool {
  if kind == kinds::THREAD || kind == kinds::DELETION {
    return false;
  }
  matches!(rel, "thread" | "target" | "answers" | "claims")
    || (kind == kinds::SCHEDULE && rel == "reports-to")
}

/// Whether `record` goes with one of `gone` (record IDs).
pub fn record_goes(record: &Record, gone: &HashSet<String>) -> bool {
  gone.contains(record.id.as_str())
    || record
      .refs
      .iter()
      .any(|(rel, t)| goes_with(record.kind.as_str(), rel) && gone.contains(t.id.as_str()))
}

/// What deleting threads takes, as the index knows it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
  /// The threads, and every record going with them (theirs included).
  pub records: BTreeSet<RecordId>,
  /// The files: `(repository, path)`, records and segments.
  pub files: Vec<(String, String)>,
  /// Blobs they reference (removed when nothing else does).
  pub blobs: BTreeSet<String>,
}

/// What a purge did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Purged {
  pub files: usize,
  pub blobs: usize,
}

impl Index {
  /// The threads deleted: what `deletes` names in `deletion` records the
  /// user wrote, or a node's expiry tombstone (`reason = "expired"`, not an
  /// agent's run). Any other node- or agent-written `deletion` counts for
  /// nothing.
  pub fn deleted_threads(&self) -> Result<BTreeSet<RecordId>> {
    Ok((*self.deleted_threads_shared()?).clone())
  }

  /// Cached `deleted_threads` snapshot, kept until the index changes.
  pub fn deleted_threads_shared(&self) -> Result<Arc<BTreeSet<RecordId>>> {
    let autocommit = self.conn.is_autocommit();
    let stamp = if autocommit {
      let s = self.stamp()?;
      let mut kept = self.kept.borrow_mut();
      kept.sync(s);
      if let Some(v) = &kept.deleted {
        return Ok(v.clone());
      }
      Some(s)
    } else {
      None
    };
    let mut st = self.conn.prepare_cached(
      "SELECT DISTINCT e.dst FROM edges e JOIN records r ON r.id = e.src
       WHERE r.kind = ?1
         AND (r.by_user = 1 OR (r.run IS NULL AND json_extract(r.fields, '$.reason') = 'expired'))
         AND e.rel = 'deletes' AND e.derived = 0",
    )?;
    let rows = st.query_map([kinds::DELETION], |r| r.get::<_, String>(0))?;
    let set: BTreeSet<RecordId> = rows
      .collect::<rusqlite::Result<Vec<_>>>()?
      .into_iter()
      .filter_map(|s| s.parse().ok())
      .collect();
    let v = Arc::new(set);
    if let Some(s) = stamp {
      let mut kept = self.kept.borrow_mut();
      kept.sync(s);
      kept.deleted = Some(v.clone());
    }
    Ok(v)
  }

  /// Whether this thread was deleted (by the user or by an expiry tombstone).
  /// Uses the warm `deleted_threads_shared` cache when present, otherwise a
  /// single indexed point lookup so write-heavy paths avoid rebuilding the set.
  pub fn is_deleted(&self, thread: &RecordId) -> Result<bool> {
    if self.conn.is_autocommit() {
      let stamp = self.stamp()?;
      let kept = self.kept.borrow();
      if kept.stamp == Some(stamp)
        && let Some(set) = &kept.deleted
      {
        return Ok(set.contains(thread));
      }
    }
    let mut st = self.conn.prepare_cached(
      "SELECT EXISTS(
         SELECT 1 FROM edges e JOIN records r ON r.id = e.src
         WHERE e.dst = ?1 AND e.rel = 'deletes' AND e.derived = 0
           AND r.kind = ?2
           AND (r.by_user = 1 OR (r.run IS NULL AND json_extract(r.fields, '$.reason') = 'expired'))
       )",
    )?;
    let exists: i64 = st.query_row(rusqlite::params![thread.as_str(), kinds::DELETION], |r| {
      r.get(0)
    })?;
    Ok(exists != 0)
  }

  /// What deleting `threads` (with `more`, records the caller adds) takes
  /// of what this node holds.
  pub fn purge_plan(&self, threads: &BTreeSet<RecordId>, more: &[RecordId]) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut frontier: Vec<String> = threads.iter().chain(more).map(|t| t.to_string()).collect();
    let mut seen: HashSet<String> = frontier.iter().cloned().collect();
    let mut deps = self.conn.prepare(
      "SELECT e.src, r.kind, e.rel FROM edges e JOIN records r ON r.id = e.src
       WHERE e.dst = ?1 AND e.derived = 0",
    )?;
    while let Some(id) = frontier.pop() {
      let rows = deps
        .query_map([&id], |r| {
          Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
          ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
      for (src, kind, rel) in rows {
        // A schedule reporting to a thread goes with the thread only.
        let thread = threads.iter().any(|t| t.as_str() == id);
        if goes_with(&kind, &rel) && (rel != "reports-to" || thread) && seen.insert(src.clone()) {
          frontier.push(src);
        }
      }
    }
    for id in &seen {
      let Ok(rid) = id.parse::<RecordId>() else {
        continue;
      };
      let found: Option<(String, String)> = self
        .conn
        .query_row("SELECT repo, path FROM records WHERE id = ?1", [id], |r| {
          Ok((r.get(0)?, r.get(1)?))
        })
        .ok();
      if let Some(f) = found {
        plan.files.push(f);
      }
      plan.records.insert(rid);
    }
    let mut segs = self
      .conn
      .prepare("SELECT id, repo, path FROM segments WHERE thread = ?1")?;
    let mut owners: Vec<String> = seen.iter().cloned().collect();
    for t in threads {
      let rows = segs
        .query_map([t.as_str()], |r| {
          Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
          ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
      for (id, repo, path) in rows {
        owners.push(id);
        plan.files.push((repo, path));
      }
    }
    let mut blobs = self
      .conn
      .prepare("SELECT hash FROM blob_refs WHERE owner = ?1")?;
    for o in &owners {
      for h in blobs.query_map([o], |r| r.get::<_, String>(0))? {
        plan.blobs.insert(h?);
      }
    }
    plan.files.sort();
    Ok(plan)
  }

  /// Whether any record or segment still references a blob.
  fn blob_referenced(&self, hash: &str) -> Result<bool> {
    let n: i64 = self.conn.query_row(
      "SELECT COUNT(*) FROM blob_refs WHERE hash = ?1",
      [hash],
      |r| r.get(0),
    )?;
    Ok(n > 0)
  }
}

impl RecordRoot {
  fn purged_path(&self) -> std::path::PathBuf {
    self.dir().join("purged")
  }

  /// The IDs this root refuses (see the module's docs).
  pub fn purged(&self) -> HashSet<String> {
    fs::read_to_string(self.purged_path())
      .map(|t| t.lines().map(str::to_owned).collect())
      .unwrap_or_default()
  }

  /// Adds IDs to those this root refuses.
  pub fn add_purged<'a>(&self, ids: impl IntoIterator<Item = &'a str>) -> Result<()> {
    let have = self.purged();
    let new: Vec<&str> = ids
      .into_iter()
      .filter(|i| !have.contains(*i))
      .collect::<BTreeSet<_>>()
      .into_iter()
      .collect();
    if new.is_empty() {
      return Ok(());
    }
    use std::io::Write;
    let path = self.purged_path();
    let mut f = fs::OpenOptions::new()
      .create(true)
      .append(true)
      .open(&path)
      .map_err(|source| crate::Error::Io {
        path: path.clone(),
        source,
      })?;
    for id in new {
      writeln!(f, "{id}").map_err(|source| crate::Error::Io {
        path: path.clone(),
        source,
      })?;
    }
    Ok(())
  }

  /// Whether this root refuses `item` (`record`: its content, when it is
  /// one).
  pub fn refuses(&self, item: &ItemPath, record: Option<&Record>) -> bool {
    let gone = self.purged();
    if gone.is_empty() {
      return false;
    }
    match item {
      ItemPath::Segment { thread, .. } => gone.contains(thread.as_str()),
      ItemPath::Record(id) => {
        gone.contains(id.as_str()) || record.is_some_and(|r| record_goes(r, &gone))
      }
    }
  }
}

/// Deletes `threads` on this node (with `more`, records the caller found
/// to go too: memory records only of them): every file of the plan, their
/// directories and open segments, then the blobs nothing references any
/// more. Every root refuses them from then on, also roots that held
/// none of it (a record for them may come to any). The roots are
/// refreshed in the index.
pub fn purge(
  index: &mut Index,
  roots: &[RecordRoot],
  blobs: &BlobStore,
  threads: &BTreeSet<RecordId>,
  more: &[RecordId],
) -> Result<Purged> {
  let plan = index.purge_plan(threads, more)?;
  let ids: Vec<&str> = plan.records.iter().map(RecordId::as_str).collect();
  for root in roots {
    root.add_purged(ids.iter().copied())?;
  }
  let mut out = Purged::default();
  for (repo, path) in &plan.files {
    let Some(root) = roots.iter().find(|r| r.repo().as_str() == repo) else {
      continue;
    };
    let Some(item) = ItemPath::parse(path) else {
      continue;
    };
    if fs::remove_file(root.path_of(&item)).is_ok() {
      root.note_files_changed();
      out.files += 1;
    }
  }
  for root in roots {
    for t in threads {
      for dir in [
        root.dir().join("threads").join(t.as_str()),
        root.dir().join("journal").join(t.as_str()),
      ] {
        if dir.exists() && fs::remove_dir_all(&dir).is_ok() {
          root.note_files_changed();
        }
      }
    }
    index.refresh(root)?;
  }
  for hash in &plan.blobs {
    if index.blob_referenced(hash)? {
      continue;
    }
    if let Ok(h) = hash.parse::<BlobHash>()
      && fs::remove_file(blobs.path(&h)).is_ok()
    {
      out.blobs += 1;
    }
  }
  Ok(out)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Role;
  use stitch_records::{Author, Draft, NodeName, Ref};

  #[test]
  fn expired_node_tombstone_honoured_while_plain_node_or_agent_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
    let node: NodeName = "gamer".parse().unwrap();
    let t_plain = root
      .publish(
        &node,
        Draft::new(kinds::THREAD, Author::user(node.clone())).unwrap(),
      )
      .unwrap()
      .id;
    let t_agent = root
      .publish(
        &node,
        Draft::new(kinds::THREAD, Author::user(node.clone())).unwrap(),
      )
      .unwrap()
      .id;
    let t_expired = root
      .publish(
        &node,
        Draft::new(kinds::THREAD, Author::user(node.clone())).unwrap(),
      )
      .unwrap()
      .id;

    // Plain node deletion without reason="expired": ignored.
    root
      .publish(
        &node,
        Draft::new(kinds::DELETION, Author::node(node.clone()))
          .unwrap()
          .reference("deletes", Ref::to(t_plain.clone()))
          .unwrap(),
      )
      .unwrap();
    // Agent run deletion even with reason="expired": ignored.
    root
      .publish(
        &node,
        Draft::new(kinds::DELETION, Author::run(node.clone(), t_agent.clone()))
          .unwrap()
          .field("reason", "expired")
          .unwrap()
          .reference("deletes", Ref::to(t_agent.clone()))
          .unwrap(),
      )
      .unwrap();
    // Node-authored expiry deletion with reason="expired": honoured.
    root
      .publish(
        &node,
        Draft::new(kinds::DELETION, Author::node(node.clone()))
          .unwrap()
          .field("reason", "expired")
          .unwrap()
          .reference("deletes", Ref::to(t_expired.clone()))
          .unwrap(),
      )
      .unwrap();

    let mut index = Index::open_in_memory().unwrap();
    index.refresh(&root).unwrap();
    assert!(!index.is_deleted(&t_plain).unwrap());
    assert!(!index.is_deleted(&t_agent).unwrap());
    assert!(index.is_deleted(&t_expired).unwrap());
    let all = index.deleted_threads().unwrap();
    assert!(!all.contains(&t_plain));
    assert!(!all.contains(&t_agent));
    assert!(all.contains(&t_expired));
  }
}
