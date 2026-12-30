use super::*;
use std::time::Instant;

#[allow(unsafe_code)]
fn cpu_us() -> u64 {
  #[cfg(any(target_vendor = "apple", target_os = "linux"))]
  {
    let mut t = libc::timespec {
      tv_sec: 0,
      tv_nsec: 0,
    };
    // SAFETY: writable timespec; the clock counts only the calling worker.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) } == 0 {
      return t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000;
    }
  }
  0
}

#[derive(uniffi::Record)]
pub struct DashboardCard {
  pub lane: String,
  pub title: String,
  pub subtitle: String,
  pub at: i64,
  pub thread: Option<String>,
  pub question: Option<String>,
  pub pinned: bool,
}

#[derive(uniffi::Record)]
pub struct DashboardSnapshot {
  pub cards: Vec<DashboardCard>,
  pub queue_us: u64,
  /// Open the reader and acquire its WAL snapshot (no shared index mutex).
  pub lock_us: u64,
  pub questions_us: u64,
  pub threads_us: u64,
  pub cpu_us: u64,
}

fn elapsed(start: Instant) -> u64 {
  start.elapsed().as_micros() as u64
}

impl Stitch {
  pub(super) fn dashboard_now(
    &self,
    queued: Instant,
    running: Vec<String>,
  ) -> Result<DashboardSnapshot> {
    DashboardSnapshot::read(
      &self.data.join("index.sqlite"),
      Some(self.name.as_str()),
      queued,
      running,
    )
  }
}

impl DashboardSnapshot {
  /// Dashboard from an existing index alone, without in-process running hints.
  pub fn from_index(path: &Path) -> Result<Self> {
    Self::read(path, None, Instant::now(), Vec::new())
  }

  fn read(path: &Path, node: Option<&str>, queued: Instant, running: Vec<String>) -> Result<Self> {
    let queue_us = elapsed(queued);
    let cpu = cpu_us();
    let start = Instant::now();
    let index = Index::snapshot(path).map_err(StitchError::of)?;
    let lock_us = elapsed(start);
    let start = Instant::now();
    let mut cards = Vec::with_capacity(42);
    let mut asked = std::collections::HashSet::new();
    for (id, _) in index.first_open_questions(12).map_err(StitchError::of)? {
      let Some(q) = index.record(&id).map_err(StitchError::of)? else {
        continue;
      };
      let thread = index
        .edges_from(&id)
        .map_err(StitchError::of)?
        .into_iter()
        .find(|e| e.rel == "thread")
        .map(|e| e.dst.id);
      let title = thread.as_ref().and_then(|t| index.title(t).ok().flatten());
      if let Some(t) = &thread {
        asked.insert(t.clone());
      }
      cards.push(DashboardCard {
        lane: "attention".into(),
        title: title.unwrap_or_else(|| "Review request".into()),
        subtitle: format!("Review · {}", q.node),
        at: q.created.as_second(),
        thread: thread.map(|t| t.to_string()),
        question: Some(id.to_string()),
        pinned: false,
      });
    }
    let questions_us = elapsed(start);
    let start = Instant::now();
    let running: std::collections::HashSet<_> = running.into_iter().collect();
    // Only the local app opens record roots and shows place paths.
    let local = node.map(|name| {
      let home = roots(&index)
        .into_iter()
        .find(|r| r.config().role == Role::Home)
        .map(|r| r.repo().clone());
      (name, home, place::Places::load(&index))
    });
    let mut lanes = [Vec::new(), Vec::new(), Vec::new()];
    // Already in pin/activity order. Recent ignores pins but keeps list
    // order on ties at the client's one-second precision.
    for (r, at, pinned) in index.listed_with_pins().map_err(StitchError::of)? {
      if asked.contains(&r.id) {
        continue;
      }
      let state = stitch_node::chat::detached_state(&index, &r).map_err(StitchError::of)?;
      let lane = match state.as_deref() {
        Some("blocked" | "waiting") => 0,
        Some("working" | "running") => 1,
        _ if running.contains(r.id.as_str()) => 1,
        _ => 2,
      };
      let rows = &mut lanes[lane];
      let at = at.as_second();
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
        let subtitle = if let Some((name, home, places)) = &local {
          let p = Place::of_thread(&r, home.as_ref(), places);
          if p == Place::Global {
            state.unwrap_or_else(|| "Global".into())
          } else {
            p.label(name, places)
          }
        } else {
          state.unwrap_or_else(|| "Thread".into())
        };
        cards.push(DashboardCard {
          lane: lane.into(),
          title: index
            .lineage_title(&r.id)
            .unwrap_or_else(|| "(untitled)".into()),
          subtitle,
          at,
          thread: Some(r.id.to_string()),
          question: None,
          pinned,
        });
      }
    }
    drop(index);
    Ok(DashboardSnapshot {
      cards,
      queue_us,
      lock_us,
      questions_us,
      threads_us: elapsed(start),
      cpu_us: cpu_us().saturating_sub(cpu),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;
  fn fixture(n: usize) -> (tempfile::TempDir, Arc<Stitch>) {
    let d = tempfile::tempdir().unwrap();
    let s = Stitch::open(d.path().display().to_string(), "sample".into()).unwrap();
    let mut db = rusqlite::Connection::open(d.path().join("index.sqlite")).unwrap();
    let tx = db.transaction().unwrap();
    let unique = std::cell::Cell::new(0i64);
    let next_id = || {
      unique.set(unique.get() + 1);
      RecordId::random(
        jiff::Timestamp::from_second(1700000000 + unique.get()).unwrap(),
        &"sample".parse().unwrap(),
      )
      .to_string()
    };
    for i in 0..n {
      let at = 1700000000000i64 + i as i64 * 1000;
      let record = |kind: &str, fields: serde_json::Value, edge: Option<(&str, &str)>| {
        let id = next_id();
        tx.prepare_cached("INSERT INTO records VALUES(?1,'sample','',?2,?3,'sample',1,NULL,?4,?5)")
          .unwrap()
          .execute(rusqlite::params![
            id,
            kind,
            at,
            format!("Thread {i}"),
            fields.to_string()
          ])
          .unwrap();
        if let Some((rel, to)) = edge {
          tx.prepare_cached("INSERT INTO edges VALUES(?1,?2,?3,'',NULL,?4,0)")
            .unwrap()
            .execute(rusqlite::params![id, rel, to, at])
            .unwrap();
        }
        id
      };
      let t = record(
        "thread",
        json!({"detached":i%3!=0,"goal":"example ".repeat(100)}),
        None,
      );
      if i % 3 != 0 && i % 5 != 0 {
        record(
          "report",
          json!({"outcome":if i%4==0 {"blocked"}else{"done"}}),
          Some(("thread", &t)),
        );
      }
      if i % 7 == 0 {
        record(
          "set",
          json!({"field":"pinned","value":true}),
          Some(("target", &t)),
        );
      }
      let q = record(
        "question",
        json!({"command":"example"}),
        Some(("thread", &t)),
      );
      if i >= 16 {
        record("answer", json!({}), Some(("answers", &q)));
      }
      for j in 0..8 {
        let seg = next_id();
        tx.prepare_cached("INSERT INTO segments VALUES(?1,'sample','',?2,NULL,?3,'sample',NULL)")
          .unwrap()
          .execute(rusqlite::params![seg, t, at + j])
          .unwrap();
        for k in 0..4 {
          tx.prepare_cached("INSERT INTO usage VALUES(?1,?2,?3,?4,'sample',100,20,NULL,2000,8000)")
            .unwrap()
            .execute(rusqlite::params![seg, k, t, at + j])
            .unwrap();
        }
      }
    }
    tx.commit().unwrap();
    (d, s)
  }

  #[test]
  fn index_only_matches_local_ranking_without_running_hints() {
    let (dir, s) = fixture(60);
    let index = dir.path().join("index.sqlite");
    let light = DashboardSnapshot::from_index(&index).unwrap();
    let local = s.dashboard_now(Instant::now(), Vec::new()).unwrap();
    let rank = |board: DashboardSnapshot| {
      board
        .cards
        .into_iter()
        .map(|c| (c.lane, c.thread, c.question, c.title, c.at))
        .collect::<Vec<_>>()
    };
    assert!(!light.cards.is_empty());
    assert_eq!(rank(light), rank(local));
    let missing = dir.path().join("missing.sqlite");
    assert!(DashboardSnapshot::from_index(&missing).is_err());
    assert!(!missing.exists());
  }

  #[test]
  fn ranked_like_full_list() {
    let (_d, s) = fixture(180);
    let rows = s.threads_now().unwrap();
    let qs = s.questions_now().unwrap();
    assert_eq!(qs.len(), 16);
    let live = rows
      .iter()
      .find(|t| t.state.is_none() && t.pinned)
      .unwrap()
      .id
      .clone();
    let _guard = s.index.lock().unwrap(); // projection never takes this lock
    let board = s
      .rt
      .block_on(s.clone().dashboard(vec![live.clone()]))
      .unwrap();
    assert_eq!(board.cards.len(), 42);
    for (q, c) in qs.iter().take(12).zip(&board.cards) {
      assert_eq!(c.question.as_ref(), Some(&q.id));
    }
    for (n, lane) in ["attention", "active", "recent"].into_iter().enumerate() {
      let mut expected: Vec<_> = rows
        .iter()
        .filter(|t| !qs.iter().take(12).any(|q| q.thread.as_ref() == Some(&t.id)))
        .filter(|t| {
          let kind = if matches!(t.state.as_deref(), Some("blocked" | "waiting")) {
            "attention"
          } else if t.id == live || t.state.as_deref() == Some("running") {
            "active"
          } else {
            "recent"
          };
          kind == lane
        })
        .collect();
      expected.sort_by_key(|t| std::cmp::Reverse((lane != "recent" && t.pinned, t.at)));
      for (t, c) in expected.iter().take(10).zip(&board.cards[12 + n * 10..]) {
        assert_eq!(c.lane, lane);
        assert_eq!(c.thread.as_ref(), Some(&t.id));
        assert_eq!(c.title, t.title);
        assert_eq!(c.pinned, t.pinned);
      }
    }
  }

  #[test]
  #[ignore = "synthetic release timings"]
  fn bench_dashboard() {
    let (_d, s) = fixture(3000);
    for _ in 0..4 {
      let snap = s.rt.block_on(s.clone().dashboard(Vec::new())).unwrap();
      eprintln!(
        "dashboard queue {} lock {} questions {} threads {} cpu {} us",
        snap.queue_us, snap.lock_us, snap.questions_us, snap.threads_us, snap.cpu_us
      );
      let mut wire = Vec::new();
      let begin = Instant::now();
      <DashboardSnapshot as uniffi::Lower<UniFfiTag>>::write(snap, &mut wire);
      eprintln!("dashboard lower {} bytes {:?}", wire.len(), begin.elapsed());
      let start = Instant::now();
      let cpu = cpu_us();
      let list = s.index.lock().unwrap().listed_threads().unwrap();
      let listed = start.elapsed();
      for (r, _) in &list {
        std::hint::black_box(s.index.lock().unwrap().record(&r.id).unwrap());
      }
      let records = start.elapsed() - listed;
      // Original traversal, even giving it the updated statement cache.
      let before = Instant::now();
      let mut locks = std::time::Duration::ZERO;
      let old_cpu = cpu_us();
      for (r, _) in &list {
        let t = Instant::now();
        let guard = s.index.lock().unwrap();
        locks += t.elapsed();
        std::hint::black_box(RowFacts::read(&guard, r, false));
      }
      eprintln!(
        "old row facts {:?} CPU {}us including mutex {locks:?}",
        before.elapsed(),
        cpu_us() - old_cpu
      );
      let a = Instant::now();
      let rows = s.threads_now().unwrap();
      let threads = a.elapsed();
      let b = Instant::now();
      let qs = s.questions_now().unwrap();
      let questions = b.elapsed();
      let c = Instant::now();
      let mut buf = Vec::new();
      <Vec<ThreadInfo> as uniffi::Lower<UniFfiTag>>::write(rows, &mut buf);
      eprintln!(
        "listed {listed:?}, record x3000 {records:?}, threads {threads:?}, questions {} {questions:?}, lower {} bytes {:?}, total CPU {}us",
        qs.len(),
        buf.len(),
        c.elapsed(),
        cpu_us() - cpu
      );
    }
  }
}
