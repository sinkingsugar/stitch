//! A write to the journal that fails part-way (a full disk) leaves no
//! partial segment and no torn line. A file size limit on the process makes
//! a real write fail so, hence one test alone in its binary.

#![cfg(unix)]
#![allow(unsafe_code)]

use std::fs;

use jiff::Timestamp;
use stitch_records::{Event, Msg, NodeName, Part, RecordId, Role as MRole};
use stitch_store::{RecordRoot, Role};

fn msg(id: &str, len: usize) -> Event {
  Event::Msg(Msg {
    id: id.into(),
    at: Timestamp::now(),
    role: MRole::User,
    from: None,
    model: None,
    parts: vec![Part::Text {
      text: "x".repeat(len),
    }],
    native: None,
  })
}

/// Sets the soft limit on a file's size, returning the one before.
fn limit_files(to: libc::rlim_t) -> libc::rlim_t {
  let mut limit = libc::rlimit {
    rlim_cur: 0,
    rlim_max: 0,
  };
  // SAFETY: both calls are given a valid rlimit.
  unsafe {
    assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
    let before = limit.rlim_cur;
    limit.rlim_cur = to;
    assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
    before
  }
}

#[test]
fn a_failed_write_leaves_the_journal_as_it_was() {
  // Past the limit a write fails with EFBIG, once the signal is ignored.
  // SAFETY: ignoring a signal installs no handler.
  unsafe {
    libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
  }
  let dir = tempfile::tempdir().unwrap();
  let root = RecordRoot::init(dir.path(), "home".parse().unwrap(), Role::Home).unwrap();
  let node: NodeName = "mbp".parse().unwrap();
  let thread = || RecordId::generate(Timestamp::now(), &node, &mut rand::rng());
  let (open, starting) = (thread(), thread());
  let id = root
    .append_step(&node, &open, None, vec![msg("m1", 10)])
    .unwrap();
  let journal = dir.path().join("journal");
  let path = journal.join(open.as_str()).join(format!("{id}.jsonl"));
  let before = fs::read(&path).unwrap();

  let unlimited = limit_files(4096);
  let started = root.append_step(&node, &starting, None, vec![msg("m1", 8192)]);
  let appended = root.append_step(&node, &open, Some(id.clone()), vec![msg("m2", 8192)]);
  limit_files(unlimited);

  assert!(started.is_err() && appended.is_err());
  let left = fs::read_dir(journal.join(starting.as_str()))
    .map(|d| d.count())
    .unwrap_or(0);
  assert_eq!(left, 0, "no partial segment");
  assert_eq!(fs::read(&path).unwrap(), before, "no torn line");

  let again = root
    .append_step(&node, &open, Some(id.clone()), vec![msg("m2", 8192)])
    .unwrap();
  assert_eq!(again, id);
  assert_eq!(root.open_segment(&open).unwrap().unwrap().0.events.len(), 2);
  assert_eq!(root.seal_all().unwrap(), 1);
}
