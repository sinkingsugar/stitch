use super::*;

fn sample() -> Allocation {
  Allocation {
    owner: "owner".into(),
    bytes: 10,
    revision: 1,
    activity: Activity::Idle(100),
    decision: Decision::Pending,
    review: None,
    managed: None,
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
  assert_eq!(
    plan(&entries, 200000, 0, |x| Some(x.into()))["allocations"][0]["id"],
    "old"
  );
  assert_eq!(
    plan(&entries, 200000, 20, |x| Some(x.into()))["allocations"][0]["id"],
    "large"
  );
  a.activity = Activity::Unknown;
  assert_eq!(a.status(true, 200000, 20), "unknown-activity");
}
#[test]
fn lease_invalidates_release_and_archive_survives_racing_use() {
  let mut a = sample();
  let r = a.begin(101, 1).unwrap();
  a.set_activity(Activity::Leased, None).unwrap();
  let token = a.revision;
  assert_eq!(a.status(true, 999999, 10), "leased");
  assert!(a.set_activity(Activity::Leased, None).is_err());
  assert!(
    a.set_activity(Activity::Idle(150), Some(token - 1))
      .is_err()
  );
  assert!(a.finish(&r, &json!({"action":"release"}), 150).is_err());
  assert!(a.finish(&r, &json!({"action":"archive"}), 150).is_err());
  a.set_activity(Activity::Idle(160), Some(token)).unwrap();
  let r = a.begin(161, 1).unwrap();
  a.finish(&r, &json!({"action":"archive"}), 162).unwrap();
  assert_eq!(a.status(true, 999999, 10), "preserve-unverified-archive");
}
#[test]
fn no_stale_release_after_reuse_or_timeout() {
  let mut a = sample();
  let r = a.begin(101, 1).unwrap();
  a.set_activity(Activity::Leased, None).unwrap();
  a.set_activity(Activity::Idle(103), Some(a.revision))
    .unwrap();
  assert!(a.finish(&r, &json!({"action":"release"}), 105).is_err());
  assert!(a.review.is_none());
  assert!(a.finish(&r, &json!({"action":"release"}), 191).is_err());
  let next = a.begin(191, 1).unwrap();
  assert_ne!(r.nonce, next.nonce);
  assert!(a.finish(&r, &json!({"action":"release"}), 192).is_err());
  assert!(
    a.finish(&next, &json!({"action":"retain","hours":169}), 192)
      .is_err()
  );
  a.finish(&next, &json!({"action":"retain","hours":1}), 192)
    .unwrap();
  assert_eq!(a.status(true, 3791, 1), "retained");
  assert_eq!(a.status(true, 3792, 1), "ask-owner");
}
#[test]
fn interrupted_write_does_not_wedge_leases_or_lose_pending_review() -> Result<()> {
  let tmp = tempfile::tempdir()?;
  let dir = tmp.path();
  assert!(read(dir)?.is_empty());
  assert_eq!(fs::read_dir(dir)?.count(), 0);
  fs::write(dir.join("storage-v1.next"), "abandoned")?;
  let r = transaction(dir, |db| {
    db.entry("a".into()).or_insert_with(sample).begin(110, 1)
  })?;
  assert!(
    replace(dir, |_| Err(
      std::io::Error::from(std::io::ErrorKind::StorageFull).into()
    ))
    .is_err()
  );
  let mut db = read(dir)?;
  let a = db.get_mut("a").unwrap();
  assert_eq!(a.review.as_ref(), Some(&r));
  assert!(a.begin(120, 1).is_err());
  transaction(dir, |db| {
    db.get_mut("a")
      .unwrap()
      .set_activity(Activity::Leased, None)
  })?;
  assert_eq!(read(dir)?["a"].activity, Activity::Leased);
  fs::write(dir.join("storage-v1.json"), "broken")?;
  assert!(transaction(dir, |_| Ok(())).is_err());
  Ok(())
}
