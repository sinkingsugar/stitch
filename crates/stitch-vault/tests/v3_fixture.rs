//! Gate 1's regression test: a v3 node's vault, frozen on disk as a build before v4
//! left it (`fixtures/v3-profile.json`: the profile, the service's log, commits and
//! packs after backing up record 1; written by the stitch CLI's `vault_migration`
//! test with `STITCH_GATE_FIXTURE`), keeps working with this crate: the profile opens
//! as it is (only the service's address differs), record 2 continues the same device
//! chain as v3, and the v3 kit alone restores both. The v4 profile never reads it.
mod support;

use serde_json::Value;
use std::collections::BTreeMap;
use stitch_records::{Author, Draft, NodeName, kinds};
use stitch_store::{BlobStore, Index, RecordRoot};
use stitch_vault::v3;

type R<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::test(flavor = "multi_thread")]
async fn a_v3_profile_from_before_v4_keeps_backing_up_and_restores_with_its_kit() -> R<()> {
  let f: Value = serde_json::from_str(include_str!("../fixtures/v3-profile.json"))?;
  let svc = support::start("").await;
  let old_endpoint = f["endpoint"].as_str().ok_or("endpoint")?;
  {
    let mut st = svc.state.lock().unwrap();
    st.log3 = f["log"].as_array().ok_or("log")?.clone();
    st.commits3 = f["commits"].as_array().ok_or("commits")?.clone();
    for (id, bytes) in f["objects"].as_object().ok_or("objects")? {
      st.objects
        .insert(id.clone(), (0, hex::decode(bytes.as_str().ok_or("hex")?)?));
    }
  }
  let dir = std::env::temp_dir().join(format!("stitch-vault-v3-fixture-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&dir);
  let data = dir.join("data");
  let profile = data.join("vault");
  std::fs::create_dir_all(&profile)?;
  for (name, text) in f["profile"].as_object().ok_or("profile")? {
    let text = text.as_str().ok_or("text")?;
    // The service runs elsewhere now: its address is the only change.
    let text = text.replace(old_endpoint, &svc.endpoint);
    std::fs::write(profile.join(name), text)?;
  }
  assert!(
    stitch_vault::local::Local::open(&data)?.is_none(),
    "the v4 profile is separate: it does not take the v3 one"
  );
  let mut local = v3::local::Local::open(&data)?.ok_or("the v3 profile opens")?;
  assert_eq!(local.config.version, 3);
  // Record 2, in a record root of this node.
  let node: NodeName = "gatenode".parse()?;
  let root = RecordRoot::init(
    &dir.join("root"),
    "second".parse()?,
    stitch_store::Role::Home,
  )?;
  root.publish(
    &node,
    Draft::new(kinds::THREAD, Author::user(node.clone()))?.body("# gate record two\n"),
  )?;
  let blobs = BlobStore::open(&dir.join("blobs"))?;
  let mut index = Index::open(&dir.join("index.sqlite"))?;
  index.refresh(&root)?;
  let summary = local.backup(&mut index, &[root], &blobs).await?;
  assert_eq!((summary.commits, summary.uploaded), (1, 1));
  let commits = svc.state.lock().unwrap().commits3.clone();
  assert_eq!(commits.len(), 2);
  assert_eq!(commits[1]["version"], 3);
  assert_eq!(commits[1]["device"], commits[0]["device"]);
  assert_eq!(commits[1]["sequence"], 2, "the same device chain continues");
  // The v3 kit alone restores both records.
  let kit = v3::Kit::parse(f["kit"].as_str().ok_or("kit")?)?;
  let (report, _) = v3::local::recover_with_kit(
    &svc.endpoint,
    &kit,
    "restorer",
    &dir.join("staging"),
    &dir.join("preview"),
    None,
    false,
    false,
  )
  .await?;
  assert!(report.complete(), "{report:?}");
  let mut text = BTreeMap::new();
  let mut stack = vec![dir.join("preview")];
  while let Some(d) = stack.pop() {
    for e in std::fs::read_dir(&d)? {
      let p = e?.path();
      if p.is_dir() {
        stack.push(p);
      } else {
        text.insert(
          p.clone(),
          String::from_utf8_lossy(&std::fs::read(&p)?).into_owned(),
        );
      }
    }
  }
  let all: String = text.into_values().collect();
  assert!(
    all.contains("gate record one"),
    "record 1, from the frozen fixture"
  );
  assert!(all.contains("gate record two"), "record 2, from this build");
  std::fs::remove_dir_all(&dir)?;
  Ok(())
}
