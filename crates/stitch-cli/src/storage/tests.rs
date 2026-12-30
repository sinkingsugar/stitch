use super::*;

fn sample() -> Allocation {
  Allocation {
    owner: "owner".into(),
    bytes: 10,
    revision: 1,
    activity: Activity::Idle(100),
    decision: Decision::Pending,
  }
}
fn reply(answer: Value) -> EventState {
  EventState {
    id: "ev-test".into(),
    state: "answered".into(),
    matched: 1,
    by: Some("owner".into()),
    answer: Some(answer.to_string()),
    note: None,
  }
}

#[test]
fn pressure_changes_order_but_never_overrides_protection() {
  let mut a = sample();
  assert_eq!(a.status(false, 200000, 10), "unknown-owner");
  assert_eq!(a.status(true, 99, 10), "unknown-activity");
  assert_eq!(a.status(true, 200, 0), "recent");
  let mut b = a.clone();
  b.bytes = 20;
  b.activity = Activity::Idle(200);
  let entries = Ledger::from([("old".into(), a.clone()), ("large".into(), b)]);
  let known = HashSet::from([a.owner.clone()]);
  assert_eq!(
    plan(&entries, &known, 200000, 0)["allocations"][0]["id"],
    "old"
  );
  assert_eq!(
    plan(&entries, &known, 200000, 20)["allocations"][0]["id"],
    "large"
  );
  a.activity = Activity::Unknown;
  assert_eq!(a.status(true, 200000, 20), "unknown-activity");
}

#[test]
fn lease_invalidates_release_and_archive_survives_racing_use() {
  let mut a = sample();
  let release = reply(json!({"action":"release"}));
  apply(&mut a, &sample(), &release, 120).unwrap();
  assert_eq!(a.status(true, 120, 1), "would-release");
  a.set_activity(Activity::Leased, None).unwrap();
  let token = a.revision;
  assert_eq!(a.status(true, 999999, 10), "leased");
  assert!(a.set_activity(Activity::Leased, None).is_err());
  assert!(
    a.set_activity(Activity::Idle(150), Some(token - 1))
      .is_err()
  );
  assert!(apply(&mut a, &sample(), &release, 150).is_err());
  assert_eq!(a.decision, Decision::Pending);
  apply(&mut a, &sample(), &reply(json!({"action":"archive"})), 150).unwrap();
  a.set_activity(Activity::Idle(160), Some(token)).unwrap();
  assert_eq!(a.status(true, 999999, 10), "preserve-unverified-archive");
}

#[test]
fn only_valid_owner_reply_applies() {
  let mut a = sample();
  let mut wrong = reply(json!({"action":"release"}));
  wrong.by = Some("other".into());
  let mut expired = wrong.clone();
  expired.by = Some(a.owner.clone());
  expired.state = "expired".into();
  for bad in [
    wrong,
    expired,
    reply(json!({"action":"retain","hours":169})),
    reply(json!({"action":"release","archive":true})),
  ] {
    assert!(apply(&mut a, &sample(), &bad, 120).is_err());
    assert_eq!(a, sample());
  }
  apply(
    &mut a,
    &sample(),
    &reply(json!({"action":"retain","hours":1})),
    120,
  )
  .unwrap();
  assert_eq!(a.status(true, 3719, 10), "retained");
  assert_eq!(a.status(true, 3720, 10), "ask-owner");
}

fn live() -> Value {
  json!({"node":"test","subscriptions":[{"node":"test","on":"storage/review/owner","thread":"owner","answers":true,"subscription":true,"state":"active"}]})
}

#[test]
fn no_broadcast_to_other_subscribers() {
  for pattern in ["**", "storage/**", "storage/*/*", "storage/review/owner"] {
    let mut snapshot = live();
    snapshot["subscriptions"]
      .as_array_mut()
      .unwrap()
      .push(json!({"node":"test","on":pattern,"thread":"other"}));
    assert!(route(&snapshot, "owner", "storage/review/owner").is_err());
  }
}

#[tokio::test]
async fn socket_ask_and_restart() -> Result<()> {
  use stitch_node::api::{read, write};
  let tmp = tempfile::tempdir()?;
  let dir = tmp.path();
  let listener = tokio::net::UnixListener::bind(stitch_node::socket_path(dir)?)?;
  let server = async {
    let (mut socket, _) = listener.accept().await?;
    assert!(matches!(
      read::<Request, _>(&mut socket).await?,
      Some(Request::Hello { .. })
    ));
    write(
      &mut socket,
      &Reply::Hello {
        version: stitch_node::VERSION.into(),
        node: "test".into(),
        busy: vec![],
        restarting: false,
      },
    )
    .await?;
    assert!(
      matches!(read::<Request,_>(&mut socket).await?,Some(Request::Live{what,..}) if what=="events")
    );
    write(&mut socket, &Reply::Lines(vec![live().to_string()])).await?;
    assert!(
      matches!(read::<Request,_>(&mut socket).await?,Some(Request::Event{topic,wait:true,ask:Some(_),..}) if topic=="storage/review/owner")
    );
    write(
      &mut socket,
      &Reply::Event(reply(json!({"action":"release"}))),
    )
    .await?;
    Ok::<(), Box<dyn std::error::Error>>(())
  };
  let snapshot = transaction(dir, |db| {
    db.insert("a".into(), sample());
    Ok(db["a"].clone())
  })?;
  let (_, answer) = tokio::try_join!(server, ask(dir, "a", &snapshot, 10))?;
  transaction(dir, |db| {
    apply(db.get_mut("a").unwrap(), &snapshot, &answer, 200)
  })?;
  assert_eq!(
    transaction(dir, |db| Ok(db["a"].status(true, 200, 10)))?,
    "would-release"
  );
  fs::write(dir.join("storage-v1.json"), "broken")?;
  assert!(transaction(dir, |_| Ok(())).is_err());
  Ok(())
}
