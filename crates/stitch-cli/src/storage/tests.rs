//! Invoke CLI in process: spawning it as a node child correctly denies user standing.
use super::*;
use clap::Parser;
use serde_json::Value;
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
  execute(
    "three",
    r#"cd "$STITCH_STORAGE_DIR"; echo foo > file; ln file second; ln -s / link"#,
  )
  .unwrap();
  assert!(ledger()["three"]["managed"]["measured"].is_u64());
  execute("special", r#"mkfifo "$STITCH_STORAGE_DIR/pipe""#).unwrap();
  assert!(ledger()["special"]["activity"]["Idle"].is_u64());
  assert!(ledger()["special"]["managed"]["measured"].is_null());
  let op = |action: Action| {
    run(
      &Cli::parse_from([
        "stitch",
        "--data",
        data.to_str().unwrap(),
        "storage",
        "plan",
      ]),
      &action,
    )
  };
  let archive = || {
    op(Action::Archive {
      id: "one".into(),
      root: base.clone(),
    })
  };
  archive().unwrap();
  let report = ledger();
  let receipt = &report["one"]["managed"]["receipt"];
  let snap = std::path::Path::new(receipt["path"].as_str().unwrap());
  assert_eq!(std::fs::read(snap.join("file")).unwrap(), b"data\n");
  let restore = |name: &str| {
    op(Action::Restore {
      id: "one".into(),
      to: base.join(name),
    })
  };
  restore("new").unwrap();
  assert!(restore("new").is_err());
  assert_eq!(std::fs::read(base.join("new/file")).unwrap(), b"data\n");
  std::fs::write(snap.join("file"), b"changed").unwrap();
  assert!(restore("bad").is_err());
  assert!(!base.join("bad").exists());
  archive().unwrap();
  execute("one", r#"test -f "$STITCH_STORAGE_DIR/file""#).unwrap();
  assert!(restore("stale").is_err());
  rt.block_on(node.stop()).unwrap();
  let mut interrupted = ledger();
  interrupted["one"]["managed"]["operation"] = Value::from("archive-aborted");
  std::fs::write(
    data.join("storage-v1.json"),
    serde_json::to_vec(&interrupted).unwrap(),
  )
  .unwrap();
  let node = rt.block_on(stitch_node::start(&data)).unwrap();
  assert_eq!(ledger()["two"]["activity"], "Leased");
  assert!(execute("two", "true").is_err());
  assert!(execute("one", "true").is_err());
  assert!(archive().is_err());
  let recover = |revision| {
    op(Action::Recover {
      id: "one".into(),
      revision,
      attest_idle: true,
    })
  };
  assert!(recover(0).is_err());
  recover(interrupted["one"]["revision"].as_u64().unwrap()).unwrap();
  execute("one", "true").unwrap();
  let folder = data.join(interrupted["one"]["managed"]["name"].as_str().unwrap());
  archive().unwrap();
  rt.block_on(async {
    let mut c = Client::connect(&data).await.unwrap();
    let request = |v: Value| Request::Storage {
      input: v.to_string(),
    };
    let preview = request(serde_json::json!({"action":"reclaim","id":"one"}));
    let confirm = |answer: Value| request(serde_json::json!({"action":"confirm","answer":answer}));
    let Reply::Lines(lines) = c
      .request(&request(
        serde_json::json!({"action":"plan","pressure_bytes":1}),
      ))
      .await
      .unwrap()
    else {
      panic!()
    };
    assert!(
      !lines[0].contains("marker")
        && !lines[0].contains("snapshot-")
        && !lines[0].contains("nonce")
    );
    assert!(c.request(&confirm(Value::from("release"))).await.is_err());
    for changed in [true, false] {
      let Reply::Lines(lines) = c.request(&preview).await.unwrap() else {
        panic!()
      };
      let value: Value = serde_json::from_str(&lines[0]).unwrap();
      let response = confirm(value["challenge"].clone());
      let file = folder.join("payload/file");
      if changed {
        std::fs::write(&file, b"changed").unwrap();
        assert!(c.request(&response).await.is_err());
        assert!(file.exists());
        std::fs::write(&file, b"data\n").unwrap();
      } else {
        c.request(&response).await.unwrap();
        assert!(!file.exists());
        assert!(c.request(&response).await.is_err());
      }
    }
  });
  restore("after-reclaim").unwrap();
  assert_eq!(
    std::fs::read(base.join("after-reclaim/file")).unwrap(),
    b"data\n"
  );
  std::fs::write(folder.join("identity"), "tampered").unwrap();
  assert!(archive().is_err());
  rt.block_on(node.stop()).unwrap();
}
