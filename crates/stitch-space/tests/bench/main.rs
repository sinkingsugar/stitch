//! The store's speed on big spaces (crates/stitch-space/BENCH.md). Not
//! run by default:
//!
//! ```text
//! cargo test -p stitch-space --release --test bench -- --ignored --nocapture
//! ```
//!
//! `SPACE_BENCH=1000,200000` chooses the sizes (records).

mod fixture;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use fixture::{Fixture, LogBatch, MEMBERS};
use stitch_space::engine::Work;
use stitch_space::store::Error;
use stitch_space::{Allowance, Batch, Caps, Local, SpaceId, Store};

/// What the store is meant to do on a space of 50 members, 200 logs,
/// 200,000 records and 2,000 statements.
const TARGETS: &str = "targets at 200k: open well under 1 s and not proportional to history; \
100 new tip entries in milliseconds, whatever the history; a removal proportional to that \
member's logs; memory bounded (no header of the space held in RAM to answer a query)";

fn rss() -> (u64, u64) {
  let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
  let field = |name: &str| {
    status
      .lines()
      .find(|l| l.starts_with(name))
      .and_then(|l| l.split_whitespace().nth(1))
      .and_then(|kb| kb.parse::<u64>().ok())
      .map_or(0, |kb| kb / 1024)
  };
  (field("VmRSS:"), field("VmHWM:"))
}

/// Starts the peak again (Linux).
fn reset_peak() {
  let _ = fs::write("/proc/self/clear_refs", "5");
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
  let t = Instant::now();
  let out = f();
  (out, t.elapsed())
}

fn ms(d: Duration) -> String {
  let ms = d.as_secs_f64() * 1000.0;
  if ms < 10.0 {
    format!("{ms:.2} ms")
  } else if ms < 10_000.0 {
    format!("{ms:.0} ms")
  } else {
    format!("{:.1} s", ms / 1000.0)
  }
}

fn roomy() -> Caps {
  Caps {
    kept_per_member: 64 << 30,
    space_total: 256 << 30,
    ..Caps::default()
  }
}

/// What a node gives its stores: a secret, so that signatures verified
/// once are not verified at every opening.
fn local() -> Local {
  Local {
    secret: Some([0xbe; 32]),
    index: None,
  }
}

fn plenty() -> Allowance {
  Allowance {
    new_bytes: 1 << 40,
    ..Allowance::default()
  }
}

/// One sync's worth of one log, within a batch: its checkpoints, its
/// headers newest first in pages, its payloads.
fn ingest(t: &mut Batch<'_>, b: &LogBatch) -> Result<(), Error> {
  for c in &b.checkpoints {
    t.ingest_checkpoint(c)?;
  }
  let by_hash: std::collections::HashMap<_, _> = b.headers.iter().map(|h| (h.0, &h.1)).collect();
  loop {
    let mut page = Vec::new();
    for (member, log, hash) in t.wanted_headers() {
      if (member, log) == (b.member, b.log)
        && let Some(bytes) = by_hash.get(&hash)
      {
        page.push((*bytes).clone());
      }
    }
    if page.is_empty() {
      break;
    }
    // Each wanted header, and what is before it, as a peer would page it.
    for first in page {
      let mut run = vec![first];
      while run.len() < 256 {
        let prev = stitch_space::Header::decode(run.last().expect("one"))
          .ok()
          .and_then(|h| h.prev);
        match prev.and_then(|p| by_hash.get(&p)) {
          Some(bytes) => run.push((*bytes).clone()),
          None => break,
        }
      }
      t.ingest_headers(b.member, b.log, &run)?;
    }
  }
  for (hash, p) in &b.payloads {
    match t.ingest_payload(*hash, p) {
      Ok(_) | Err(Error::Refused(_)) => {}
      Err(e) => return Err(e),
    }
  }
  Ok(())
}

fn delta(after: Work, before: Work) -> String {
  format!(
    "{} logs whole, {} from a seq, {} entries, {} acts{}",
    after.logs_whole - before.logs_whole,
    after.logs_from_seq - before.logs_from_seq,
    after.entries - before.entries,
    after.acts - before.acts,
    if after.all_space_acts > before.all_space_acts {
      ", every act of the space"
    } else {
      ""
    }
  )
}

#[derive(Default)]
struct Row {
  records: usize,
  build: Duration,
  open: Duration,
  one: Duration,
  hundred: Duration,
  removal: Duration,
  admin: Duration,
  search: Duration,
  rebuild: Duration,
  rss: u64,
  peak: u64,
  disk: u64,
  join: Duration,
  join_search: Duration,
  join_headers: u64,
  join_peak: u64,
  flood: usize,
  flood_join: Duration,
  flood_headers: u64,
}

fn dir_size(dir: &Path) -> u64 {
  let mut n = 0;
  for e in fs::read_dir(dir).into_iter().flatten().flatten() {
    let m = e.metadata().unwrap();
    n += if m.is_dir() {
      dir_size(&e.path())
    } else {
      m.len()
    };
  }
  n
}

/// A new member's node takes the whole space from one that has it,
/// through the store's calls, as a protocol would carry them: the trust
/// statements, the checkpoints, every header from each tip back, then the
/// payloads `plan` names, the newest first.
fn join(space: SpaceId, from: &Store, dir: &Path, row: &mut Row, word: &str) -> u64 {
  let before = row.join_headers;
  reset_peak();
  let t0 = Instant::now();
  let mut to = Store::join_with(dir, space, roomy(), local()).unwrap();
  let ((), _) = to
    .batch(|t| {
      t.ingest_statements(&from.statements())?;
      for c in from.checkpoints() {
        t.ingest_checkpoint(&c)?;
      }
      loop {
        let wanted = t.wanted_headers();
        if wanted.is_empty() {
          break;
        }
        let mut taken = 0;
        for (member, log, hash) in &wanted {
          let page = from.headers_from(*member, *log, *hash, 512);
          row.join_headers += page.iter().map(|h| h.len() as u64).sum::<u64>();
          taken += t.ingest_headers(*member, *log, &page)?;
        }
        if taken == 0 {
          // What nobody reached has: a log waits there.
          eprintln!(
            "[{}] {} headers wanted that the peer does not give",
            row.records,
            wanted.len()
          );
          for (member, log, hash) in wanted.iter().take(3) {
            eprintln!(
              "  {member} {log} {hash}: {:?}",
              from.held_back(hash).unwrap()
            );
          }
          break;
        }
      }
      Ok(())
    })
    .unwrap();
  let headers = t0.elapsed();
  // Everything there is backlog: fetched newest first, members in turn.
  let tips: Vec<_> = to
    .tips()
    .unwrap()
    .iter()
    .map(|t| (t.member, t.log, t.seq))
    .collect();
  to.set_backlog(&tips).unwrap();
  let mut fetched = 0usize;
  loop {
    let plan = to.plan_some(&plenty(), 1000);
    if plan.payloads.is_empty() {
      break;
    }
    let (got, _) = to
      .batch(|t| {
        let mut got = 0;
        for f in &plan.payloads {
          match from.payload_for_peer(&f.record)? {
            Some(p) => got += t.ingest_payload(f.record, &p)? as usize,
            None => t.mark_unavailable(f.record)?,
          }
        }
        Ok(got)
      })
      .unwrap();
    if got == 0 {
      // What is left, the peer does not have either (restored after it
      // had declined the bytes of what was then hidden).
      break;
    }
    if fetched == 0 {
      // The newest thousand are here: can they be found?
      assert!(!to.search(word, 5).unwrap().is_empty());
      row.join_search = t0.elapsed();
    }
    fetched += got;
  }
  row.join = t0.elapsed();
  row.join_peak = rss().1;
  let (stand, wait, refused) = to.counts().unwrap();
  eprintln!(
    "[{}] joined: headers in {}, {fetched} payloads, {stand} standing, {wait} waiting, {refused} refused; {:?}",
    row.records,
    ms(headers),
    to.work()
  );
  // (What a removal cut off of a log of which nothing stays is not offered.)
  assert_eq!(to.counts().unwrap().0, from.counts().unwrap().0);
  row.join_headers - before
}

fn run(records: usize, at: &Path) -> Row {
  let dir = at.join(format!("space-{records}"));
  let joiner = at.join(format!("joiner-{records}"));
  let _ = fs::remove_dir_all(&dir);
  let _ = fs::remove_dir_all(&joiner);
  let mut row = Row {
    records,
    ..Row::default()
  };
  let ((mut f, statements), signing) = timed(|| Fixture::new(records));
  eprintln!(
    "[{records}] {} trust statements signed in {}",
    statements.len(),
    ms(signing)
  );
  // The space, taken log by log as from its members: a batch a log.
  let (store, build) = timed(|| {
    let mut store = Store::join_with(&dir, f.space, roomy(), local()).unwrap();
    // In a batch, as a sync brings them: a call alone forces each file
    // to disk.
    store
      .batch(|t| t.ingest_statements(&statements).map(drop))
      .unwrap();
    for i in 0..f.logs() {
      let b = f.log(i);
      store.batch(|t| ingest(t, &b)).unwrap();
    }
    store.ingest_statements(&f.endings()).unwrap();
    store
  });
  row.build = build;
  // What the measured calls will bring, made before the clock starts.
  let one = f.more(9, 1);
  let hundred: Vec<LogBatch> = (0..10).map(|i| f.more(20 + i * 7, 10)).collect();
  let removal = f.removal(MEMBERS - 6);
  let admin = f.another_admin();
  // A member who floods one of their logs, and is then removed with the
  // pins of before the flood.
  let flooder = MEMBERS - 7;
  let cut = f.removal(flooder);
  row.flood = (records / 4).max(100);
  let flood = f.more(flooder * fixture::LOGS_EACH + 1, row.flood);
  let word = f.common_word().to_owned();
  let space = f.space;
  drop(f);
  drop(statements);
  eprintln!(
    "[{records}] built in {}: {} statements kept, {:?}",
    ms(build),
    store.statements().len(),
    store.work()
  );
  drop(store);
  if std::env::var("SPACE_BENCH_KEEP").is_ok() {
    // For the measurements in a process of their own (below): the space
    // as built, and what the measured calls bring.
    let kept = at.join(format!("kept-{records}"));
    let _ = fs::remove_dir_all(&kept);
    let ok = std::process::Command::new("cp")
      .args(["-r", "--reflink=auto"])
      .arg(&dir)
      .arg(&kept)
      .status()
      .unwrap();
    assert!(ok.success());
    let more: Vec<Carried> = std::iter::once(&one)
      .chain(&hundred)
      .map(|b| {
        (
          b.member,
          b.log,
          b.headers.clone(),
          b.payloads.clone(),
          b.checkpoints.clone(),
        )
      })
      .collect();
    fs::write(kept.join("more"), postcard::to_stdvec(&more).unwrap()).unwrap();
  }

  reset_peak();
  let (mut store, open) = timed(|| Store::open_with(&dir, roomy(), local()).unwrap());
  row.open = open;
  let o = store.opened();
  assert!(!o.rebuilt && o.repaired == 0 && o.verified == 0, "{o:?}");
  let before = store.counts().unwrap();
  let w0 = store.work();
  let (_, t) = timed(|| store.batch(|t| ingest(t, &one)).unwrap());
  row.one = t;
  let w1 = store.work();
  let (_, t) = timed(|| {
    store
      .batch(|t| hundred.iter().try_for_each(|b| ingest(t, b)))
      .unwrap()
  });
  row.hundred = t;
  let w2 = store.work();
  let (r, t) = timed(|| store.ingest_statements(&[removal]).unwrap());
  assert_eq!(r.kept, 1);
  row.removal = t;
  let w3 = store.work();
  let (found, t) = timed(|| store.search(&word, 20).unwrap());
  row.search = t;
  let (now, peak) = rss();
  row.rss = now;
  row.peak = peak;
  let (r, t) = timed(|| store.ingest_statements(&[admin]).unwrap());
  assert_eq!(r.kept, 1);
  row.admin = t;
  let w4 = store.work();
  eprintln!(
    "[{records}] {:?} standing/waiting/refused, {:?} after; search {} hits",
    before,
    store.counts().unwrap(),
    found.len()
  );
  eprintln!("[{records}] +1 entry: {}", delta(w1, w0));
  eprintln!("[{records}] +100 entries: {}", delta(w2, w1));
  eprintln!("[{records}] a removal: {}", delta(w3, w2));
  eprintln!("[{records}] another admin: {}", delta(w4, w3));
  row.disk = dir_size(&dir);

  join(space, &store, &joiner, &mut row, &word);
  fs::remove_dir_all(&joiner).unwrap();
  // The same after the flood and the flooder's removal: what is past the
  // pins is not handed over, but the headers between a pinned entry and
  // the checkpoint over it are, as its proof (READINGS.md 48).
  store.batch(|t| ingest(t, &flood)).unwrap();
  let (_, t) = timed(|| store.ingest_statements(&[cut]).unwrap());
  eprintln!(
    "[{records}] the flooder ({} entries) removed in {}",
    row.flood,
    ms(t)
  );
  let (first, at) = (row.join, row.join_search);
  let (peak, n) = (row.join_peak, row.join_headers);
  let (headers, t) = timed(|| join(space, &store, &joiner, &mut row, &word));
  row.flood_join = t;
  row.flood_headers = headers;
  (row.join, row.join_search, row.join_peak, row.join_headers) = (first, at, peak, n);
  drop(store);
  fs::remove_dir_all(&joiner).unwrap();

  // The index made again from the files: what a lost or doubted index,
  // or one of another version, costs.
  fs::remove_file(dir.join("index.sqlite")).unwrap();
  let (store, t) = timed(|| Store::open_with(&dir, roomy(), local()).unwrap());
  assert!(store.opened().rebuilt);
  row.rebuild = t;
  drop(store);
  fs::remove_dir_all(&dir).unwrap();
  row
}

#[test]
#[ignore = "a benchmark: release mode, minutes"]
fn the_store_on_big_spaces() {
  let sizes: Vec<usize> = std::env::var("SPACE_BENCH")
    .unwrap_or_else(|_| "1000,10000,100000,200000".into())
    .split(',')
    .filter_map(|s| s.trim().parse().ok())
    .collect();
  let at = Path::new(env!("CARGO_TARGET_TMPDIR")).join("space-bench");
  fs::create_dir_all(&at).unwrap();
  eprintln!("{TARGETS}");
  let rows: Vec<Row> = sizes.iter().map(|n| run(*n, &at)).collect();
  eprintln!();
  eprintln!(
    "| records | open | +1 entry | +100 entries | a removal | another admin | search | RSS | peak RSS | on disk | built | index made again |"
  );
  eprintln!("|---|---|---|---|---|---|---|---|---|---|---|---|");
  for r in &rows {
    eprintln!(
      "| {} | {} | {} | {} | {} | {} | {} | {} MiB | {} MiB | {} MiB | {} | {} |",
      r.records,
      ms(r.open),
      ms(r.one),
      ms(r.hundred),
      ms(r.removal),
      ms(r.admin),
      ms(r.search),
      r.rss,
      r.peak,
      r.disk >> 20,
      ms(r.build),
      ms(r.rebuild),
    );
  }
  eprintln!();
  eprintln!(
    "| records | a join | until the newest 1,000 are searched | header bytes | peak RSS | a join after a flooder was removed | its header bytes |"
  );
  eprintln!("|---|---|---|---|---|---|---|");
  for r in &rows {
    eprintln!(
      "| {} | {} | {} | {:.1} MiB | {} MiB | {} (+{} entries) | {:.1} MiB |",
      r.records,
      ms(r.join),
      ms(r.join_search),
      r.join_headers as f64 / 1048576.0,
      r.join_peak,
      ms(r.flood_join),
      r.flood,
      r.flood_headers as f64 / 1048576.0,
    );
  }
}

type Carried = (
  stitch_space::MemberId,
  stitch_space::LogId,
  Vec<(stitch_space::RecordHash, Vec<u8>)>,
  Vec<(stitch_space::RecordHash, stitch_space::Payload)>,
  Vec<stitch_space::Checkpoint>,
);

fn kept() -> std::path::PathBuf {
  let records = std::env::var("SPACE_BENCH").unwrap_or_else(|_| "200000".into());
  Path::new(env!("CARGO_TARGET_TMPDIR"))
    .join("space-bench")
    .join(format!("kept-{records}"))
}

/// Memory, in a process that did nothing else: a space kept by a run
/// with `SPACE_BENCH_KEEP=1 SPACE_BENCH=200000` is opened, and takes one
/// entry and then a hundred. (It leaves them there: keep the space again
/// to measure again.)
#[test]
#[ignore = "a measurement: after a run that kept its space"]
fn memory_of_an_opening_and_what_it_takes() {
  let dir = kept();
  let more: Vec<Carried> = postcard::from_bytes(&fs::read(dir.join("more")).unwrap()).unwrap();
  let batches: Vec<LogBatch> = more
    .into_iter()
    .map(|(member, log, headers, payloads, checkpoints)| LogBatch {
      member,
      log,
      headers,
      payloads,
      checkpoints,
    })
    .collect();
  let (start, _) = rss();
  let (mut store, open) = timed(|| Store::open_with(&dir, roomy(), local()).unwrap());
  let (opened, _) = rss();
  let (_, one) = timed(|| store.batch(|t| ingest(t, &batches[0])).unwrap());
  let (_, hundred) = timed(|| {
    store
      .batch(|t| batches[1..].iter().try_for_each(|b| ingest(t, b)))
      .unwrap()
  });
  let (now, peak) = rss();
  eprintln!(
    "a fresh process: {start} MiB before; opened in {} ({opened} MiB); +1 in {}, +100 in {}; {now} MiB resident, {peak} MiB at its peak",
    ms(open),
    ms(one),
    ms(hundred)
  );
}

/// Memory of a join in batches of 5,000 headers, in a process that did
/// nothing else but open the store it takes from (whose own memory is
/// said first).
#[test]
#[ignore = "a measurement: after a run that kept its space"]
fn memory_of_a_join_in_batches() {
  let dir = kept();
  let from = Store::open_with(&dir, roomy(), local()).unwrap();
  let (serving, _) = rss();
  let at = dir.with_extension("joiner");
  let _ = fs::remove_dir_all(&at);
  let t0 = Instant::now();
  let mut to = Store::join_with(&at, from.space(), roomy(), local()).unwrap();
  to.batch(|t| {
    t.ingest_statements(&from.statements())?;
    for c in from.checkpoints() {
      t.ingest_checkpoint(&c)?;
    }
    Ok(())
  })
  .unwrap();
  let mut headers = 0usize;
  loop {
    let (taken, _) = to
      .batch(|t| {
        let mut taken = 0;
        while taken < 5_000 {
          let wanted = t.wanted_headers();
          let mut got = 0;
          for (member, log, hash) in &wanted {
            let page = from.headers_from(*member, *log, *hash, 512);
            got += t.ingest_headers(*member, *log, &page)?;
            if taken + got >= 5_000 {
              break;
            }
          }
          if got == 0 {
            break;
          }
          taken += got;
        }
        Ok(taken)
      })
      .unwrap();
    if taken == 0 {
      break;
    }
    headers += taken;
  }
  let judged = t0.elapsed();
  let (after_headers, peak_headers) = rss();
  let tips: Vec<_> = to
    .tips()
    .unwrap()
    .iter()
    .map(|t| (t.member, t.log, t.seq))
    .collect();
  to.set_backlog(&tips).unwrap();
  let mut fetched = 0usize;
  loop {
    let plan = to.plan_some(&plenty(), 1000);
    if plan.payloads.is_empty() {
      break;
    }
    let (got, _) = to
      .batch(|t| {
        let mut got = 0;
        for f in &plan.payloads {
          match from.payload_for_peer(&f.record)? {
            Some(p) => got += t.ingest_payload(f.record, &p)? as usize,
            None => t.mark_unavailable(f.record)?,
          }
        }
        Ok(got)
      })
      .unwrap();
    if got == 0 {
      break;
    }
    fetched += got;
  }
  let (now, peak) = rss();
  eprintln!(
    "a join in batches of 5,000 headers, a fresh process: the serving store {serving} MiB; {headers} headers in {} ({after_headers} MiB, peak {peak_headers} MiB); {fetched} payloads, all in {}; {now} MiB resident, {peak} MiB at its peak (both stores)",
    ms(judged),
    ms(t0.elapsed())
  );
  assert_eq!(to.counts().unwrap().0, from.counts().unwrap().0);
  drop(to);
  fs::remove_dir_all(&at).unwrap();
}
