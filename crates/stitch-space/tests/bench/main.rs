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
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use data_encoding::HEXLOWER;
use fixture::{Fixture, LogBatch, MEMBERS};
use stitch_space::store::Error;
use stitch_space::{Allowance, Caps, Signed, Store};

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

fn plenty() -> Allowance {
  Allowance {
    new_bytes: 1 << 40,
    ..Allowance::default()
  }
}

/// Writes a store's files as `Store` lays them out (store.rs), without
/// going through it: with the store as first built, taking 200,000
/// records one call at a time would not end.
mod raw {
  use super::*;

  fn hex(b: &[u8]) -> String {
    HEXLOWER.encode(b)
  }

  pub fn begin(dir: &Path, f: &Fixture) {
    for sub in ["statements", "logs", "payloads", "blobs"] {
      fs::create_dir_all(dir.join(sub)).unwrap();
    }
    fs::write(dir.join("space"), f.space.to_string()).unwrap();
  }

  pub fn statements(dir: &Path, statements: &[Signed]) {
    for s in statements {
      let bytes = postcard::to_stdvec(&vec![s.clone()]).unwrap();
      fs::write(dir.join("statements").join(hex(&s.hash().0)), bytes).unwrap();
    }
  }

  pub fn log(dir: &Path, f: &Fixture, b: &LogBatch) {
    let d = dir.join("logs").join(hex(&b.member.0)).join(hex(&b.log.0));
    fs::create_dir_all(d.join("checkpoints")).unwrap();
    let mut pack = Vec::new();
    for (_, bytes) in &b.headers {
      pack.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
      pack.extend_from_slice(bytes);
    }
    fs::File::create(d.join("headers.pack"))
      .unwrap()
      .write_all(&pack)
      .unwrap();
    for c in &b.checkpoints {
      let device = f.device_of(b.member, b.log);
      let name = format!("{}-{}", hex(&device.0[..8]), hex(&c.head.0));
      let bytes = postcard::to_stdvec(&(device, c)).unwrap();
      fs::write(d.join("checkpoints").join(name), bytes).unwrap();
    }
    for (hash, p) in &b.payloads {
      let mut bytes = p.salt.to_vec();
      bytes.extend_from_slice(&p.bytes);
      fs::write(dir.join("payloads").join(hex(&hash.0)), bytes).unwrap();
    }
  }
}

/// One sync's worth of one log, through the store's calls; of its
/// payloads at most `payloads` (as first built each one re-reads the
/// space). The time the payloads took.
fn ingest(store: &mut Store, b: &LogBatch, payloads: usize) -> Duration {
  for c in &b.checkpoints {
    store.ingest_checkpoint(c).unwrap();
  }
  let newest_first: Vec<Vec<u8>> = b.headers.iter().rev().map(|h| h.1.clone()).collect();
  for chunk in newest_first.chunks(64) {
    store.ingest_headers(b.member, b.log, chunk).unwrap();
  }
  let t = Instant::now();
  for (hash, p) in b.payloads.iter().take(payloads) {
    match store.ingest_payload(*hash, p) {
      Ok(_) | Err(Error::Refused(_)) => {}
      Err(e) => panic!("{e}"),
    }
  }
  t.elapsed()
}

struct Row {
  records: usize,
  build: Duration,
  open: Duration,
  open_again: Duration,
  one: Duration,
  hundred: Duration,
  removal: Duration,
  search: Duration,
  hits: usize,
  rss: u64,
  peak: u64,
  disk: u64,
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

fn run(records: usize, at: &Path) -> Row {
  let dir = at.join(format!("space-{records}"));
  let _ = fs::remove_dir_all(&dir);
  let ((mut f, statements), signing) = timed(|| Fixture::new(records));
  eprintln!(
    "[{records}] {} trust statements signed in {}",
    statements.len(),
    ms(signing)
  );
  let ((), build) = timed(|| {
    raw::begin(&dir, &f);
    raw::statements(&dir, &statements);
    for i in 0..f.logs() {
      let b = f.log(i);
      raw::log(&dir, &f, &b);
    }
    raw::statements(&dir, &f.endings());
  });
  // What the measured calls will bring, made before the clock starts.
  let one = f.more(9, 1);
  let hundred: Vec<LogBatch> = (0..10).map(|i| f.more(20 + i * 7, 10)).collect();
  let removal = f.removal(MEMBERS - 6);
  let word = f.common_word().to_owned();
  drop(f);
  drop(statements);

  // The first opening settles what the files say (erasures drop bytes).
  let (store, first) = timed(|| Store::open(&dir, roomy()).unwrap());
  eprintln!(
    "[{records}] built in {}, first opening {}",
    ms(build),
    ms(first)
  );
  drop(store);
  reset_peak();
  let (mut store, open) = timed(|| Store::open(&dir, roomy()).unwrap());
  let standing = store.view().records.len();
  let (payload, t_one) = timed(|| ingest(&mut store, &one, 1));
  let (_, t_hundred) = timed(|| {
    hundred.iter().for_each(|b| {
      ingest(&mut store, b, 0);
    })
  });
  eprintln!("[{records}] one payload: {}", ms(payload));
  let (r, t_removal) = timed(|| store.ingest_statements(&[removal]).unwrap());
  assert_eq!(r.kept, 1);
  let (found, t_search) = timed(|| store.search(&word, 20).unwrap());
  let _ = store.plan(&plenty());
  let (now, peak) = rss();
  eprintln!(
    "[{records}] {standing} standing, {} after; search {} hits",
    store.view().records.len(),
    found.len()
  );
  drop(store);
  let (store, open_again) = timed(|| Store::open(&dir, roomy()).unwrap());
  drop(store);
  let disk = dir_size(&dir);
  fs::remove_dir_all(&dir).unwrap();
  Row {
    records,
    build,
    open,
    open_again,
    one: t_one,
    hundred: t_hundred,
    removal: t_removal,
    search: t_search,
    hits: found.len(),
    rss: now,
    peak,
    disk,
  }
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
    "| records | build | open | open again | +1 entry | +100 entries | a removal | search | RSS | peak RSS | on disk |"
  );
  eprintln!("|---|---|---|---|---|---|---|---|---|---|---|");
  for r in rows {
    eprintln!(
      "| {} | {} | {} | {} | {} | {} | {} | {} ({} hits) | {} MiB | {} MiB | {} MiB |",
      r.records,
      ms(r.build),
      ms(r.open),
      ms(r.open_again),
      ms(r.one),
      ms(r.hundred),
      ms(r.removal),
      ms(r.search),
      r.hits,
      r.rss,
      r.peak,
      r.disk >> 20,
    );
  }
}
