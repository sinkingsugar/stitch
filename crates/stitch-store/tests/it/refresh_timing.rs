//! The time of a refresh that finds nothing new, over a root of ~23k
//! files (a home workspace's size): `cargo test -p stitch-store --release
//! --test it refresh_timing -- --ignored --nocapture`.

use std::time::Instant;

use jiff::Timestamp;
use stitch_records::{Author, Draft, NodeName, RecordId, Segment};
use stitch_store::{Index, ItemPath, RecordRoot, Role};

#[test]
#[ignore]
fn unchanged_refresh() {
  let dir = tempfile::tempdir().unwrap();
  let node: NodeName = "gamer".parse().unwrap();
  let root = RecordRoot::init(&dir.path().join("r"), "home".parse().unwrap(), Role::Home).unwrap();
  let mut rng = rand::rng();
  let t = Instant::now();
  let base = Timestamp::now();
  for i in 0..16_000i64 {
    let at = base - jiff::SignedDuration::from_mins(i * 7);
    let id = RecordId::generate(at, &node, &mut rng);
    let r = Draft::new("note", Author::user(node.clone()))
      .unwrap()
      .body(format!("note {i}"))
      .into_record(id.clone(), at);
    root
      .insert(&ItemPath::Record(id).to_string(), r.to_text().as_bytes())
      .unwrap();
  }
  for i in 0..7_300i64 {
    let at = base - jiff::SignedDuration::from_mins(i * 11);
    let thread = RecordId::generate(at, &node, &mut rng);
    let seg = RecordId::generate(at, &node, &mut rng);
    let s = Segment::new(seg.clone(), thread.clone(), at, node.clone(), None);
    let item = ItemPath::Segment {
      thread,
      segment: seg,
    };
    root
      .insert(&item.to_string(), s.to_text().as_bytes())
      .unwrap();
  }
  println!("wrote in {:?}", t.elapsed());
  let mut index = Index::open(&dir.path().join("index.sqlite")).unwrap();
  let t = Instant::now();
  index.refresh(&root).unwrap();
  println!("first refresh {:?}", t.elapsed());
  for _ in 0..3 {
    let t = Instant::now();
    root.seal_all().unwrap();
    let r = index.refresh(&root).unwrap();
    assert_eq!(r.records + r.segments + r.removed, 0);
    println!("unchanged seal + refresh {:?}", t.elapsed());
  }
  for _ in 0..3 {
    let t = Instant::now();
    let scanned = root.scan().unwrap();
    println!(
      "RecordRoot::scan {:?} ({} files)",
      t.elapsed(),
      scanned.len()
    );
  }
  for _ in 0..3 {
    let t = Instant::now();
    index.seal_open(&root).unwrap();
    let scanned = Index::scan(&root).unwrap();
    let scan = t.elapsed();
    let t = Instant::now();
    index.refresh_scanned(&root, &scanned, None).unwrap();
    println!(
      "seal_open + Index::scan {scan:?} (no index), refresh_scanned {:?} (the index's part)",
      t.elapsed()
    );
  }
}
