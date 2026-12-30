//! Invoke CLI in process: spawning it as a node child correctly denies user standing.
use super::*;
use clap::Parser;
use stitch_node::config::{AppsSettings, Config};
use stitch_records::{Author, Draft, kinds};
use stitch_store::{Index, RecordRoot, Role};

#[test]
fn run_holds_survivors_and_accounts_only_owned_storage() {
  let tmp = tempfile::tempdir().unwrap();
  let base = tmp.path().canonicalize().unwrap();
  let data = base.join("data");
  Config {
    node: Some("test".into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    ..Default::default()
  }
  .save(&data)
  .unwrap();
  std::fs::write(data.join("node.key"), [7u8; 32]).unwrap();
  let root = RecordRoot::init(&base.join("home"), "home".parse().unwrap(), Role::Home).unwrap();
  let me: stitch_records::NodeName = "test".parse().unwrap();
  let owner = root
    .publish(
      &me,
      Draft::new(kinds::THREAD, Author::user(me.clone())).unwrap(),
    )
    .unwrap()
    .id
    .to_string();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();
  let rt = tokio::runtime::Builder::new_multi_thread()
    .worker_threads(2)
    .enable_all()
    .build()
    .unwrap();
  let node = rt.block_on(stitch_node::start(&data)).unwrap();
  let execute = |id: &str, script: &str| {
    let cli = Cli::try_parse_from([
      "stitch",
      "--data",
      data.to_str().unwrap(),
      "storage",
      "run",
      id,
      "--owner",
      &owner,
      "--foreground-only",
      "--",
      "/bin/sh",
      "-c",
      script,
    ])
    .unwrap();
    let Some(crate::Command::Storage { action }) = &cli.command else {
      panic!()
    };
    run(&cli, action)
  };
  let ledger = || {
    serde_json::from_slice::<serde_json::Value>(
      &std::fs::read(data.join("storage-v1.json")).unwrap(),
    )
    .unwrap()
  };
  execute("one", r#"echo data > "$STITCH_STORAGE_DIR/file""#).unwrap();
  let report = ledger();
  let a = &report["one"];
  assert!(a["activity"]["Idle"].is_u64());
  assert!(a["bytes"].as_u64().unwrap() > 0);
  assert!(a["managed"]["last_auto"].is_null());
  execute("one", r#"test -f "$STITCH_STORAGE_DIR/file""#).unwrap();
  assert!(execute("two", "sleep 2 </dev/null >/dev/null 2>&1 &").is_err());
  assert!(execute("three", r#"ln -s / "$STITCH_STORAGE_DIR/link""#).is_err());
  rt.block_on(node.stop()).unwrap();
  let node = rt.block_on(stitch_node::start(&data)).unwrap();
  for id in ["two", "three"] {
    assert_eq!(ledger()[id]["activity"], "Leased");
    assert!(execute(id, "true").is_err());
  }
  rt.block_on(node.stop()).unwrap();
}
