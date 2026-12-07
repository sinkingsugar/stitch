//! v4 profile setup (`local::Local::create` and `join`): an unfinished creation
//! occupies its profile, a resumed creation only ever returns its own vault's kit, and
//! the setup lock keeps two processes from both passing the preflight. Each refusal
//! happens before any request (docs/vault-protocol.md, "Migration from v3").
mod support;

use std::path::{Path, PathBuf};
use stitch_vault::local::{Local, SETUP_LOCK};
use stitch_vault::{Client, Credential, Kit, Role, keyring};

type R<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn scratch(name: &str) -> PathBuf {
  let p = std::env::temp_dir().join(format!(
    "stitch-vault-v4-setup-{}-{name}",
    std::process::id()
  ));
  let _ = std::fs::remove_dir_all(&p);
  std::fs::create_dir_all(&p).unwrap();
  p
}
fn requests(svc: &support::Service) -> u64 {
  svc.state.lock().unwrap().requests
}
fn profile(data: &Path) -> PathBuf {
  Local::dir_of(data)
}
/// A creation interrupted after its genesis: `creating.json` stays, no config.
async fn interrupted(data: &Path, svc: &support::Service) -> R<()> {
  svc.state.lock().unwrap().fail_member_posts_after = Some(1);
  assert!(Local::create(data, "node", &svc.endpoint).await.is_err());
  svc.state.lock().unwrap().fail_member_posts_after = None;
  assert!(profile(data).join("creating.json").exists());
  assert!(!profile(data).join("config.json").exists());
  Ok(())
}
fn err<T>(r: stitch_vault::Result<T>) -> String {
  match r {
    Ok(_) => panic!("expected a refusal"),
    Err(e) => e.to_string(),
  }
}

/// Interrupt create A, try to join B, resume A: the join sends nothing, and the kit
/// the resume returns opens the configured vault A.
#[tokio::test(flavor = "multi_thread")]
async fn an_unfinished_creation_occupies_its_profile_until_it_resumes() -> R<()> {
  let data = scratch("join-b");
  let a = support::start("").await;
  interrupted(&data, &a).await?;
  // Vault B exists elsewhere; its kit would admit this node at once.
  let b = support::start("").await;
  let elsewhere = scratch("b-owner");
  let (_, kit_b) = Local::create(&elsewhere, "owner", &b.endpoint).await?;
  let before = requests(&b);
  let refused = err(
    Local::join(
      &data,
      "node",
      &b.endpoint,
      kit_b.vault(),
      Some(&kit_b),
      Role::Writer,
    )
    .await,
  );
  assert_eq!(requests(&b), before, "join B sent no request");
  assert!(refused.contains("unfinished"), "{refused}");
  println!(
    "join B refused, HTTP requests {before} -> {} (0 sent): {refused}",
    requests(&b)
  );
  assert!(!profile(&data).join("config.json").exists());
  // Resume A: its own vault, and the kit opens it.
  let (local, kit) = Local::create(&data, "node", &a.endpoint).await?;
  assert_eq!(local.config.vault, kit.vault());
  assert_eq!(local.config.vault, a.state.lock().unwrap().vault);
  let client = Client::signed(&a.endpoint, kit.vault(), kit.request_signer()?)?;
  let log = client.statements().await?;
  let (ring, m, refused) = keyring(&log, &Credential::Kit(&kit))?;
  assert_eq!((refused, ring.epochs(), m.seq), (None, vec![1], 2));
  assert!(
    m.devices.contains_key(&local.config.device),
    "the configured device is A's admin"
  );
  Local::kit_shown(&data)?;
  assert!(!profile(&data).join("creating.json").exists());
  println!(
    "resume A: vault {}… configured, its kit opens it (epochs {:?})",
    &kit.vault()[..12],
    ring.epochs()
  );
  for d in [data, elsewhere] {
    std::fs::remove_dir_all(d)?;
  }
  Ok(())
}

/// A `creating.json` next to a `config.json` it did not make (another vault, another
/// device, another endpoint): `create` (and `kit_shown`) refuse, and both files stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_resume_never_hands_out_a_kit_for_another_profile() -> R<()> {
  let a = support::start("").await;
  let b = support::start("").await;
  // A finished creation whose kit was not shown yet: the matching pair.
  let done = scratch("done-a");
  let (_, kit_a) = Local::create(&done, "node", &a.endpoint).await?;
  let creating = std::fs::read(profile(&done).join("creating.json"))?;
  let config_a = std::fs::read(profile(&done).join("config.json"))?;
  let key_a = std::fs::read(profile(&done).join("device.key"))?;
  // Another vault's profile.
  let other = scratch("done-b");
  Local::create(&other, "node", &b.endpoint).await?;
  let config_b = std::fs::read(profile(&other).join("config.json"))?;
  let key_b = std::fs::read(profile(&other).join("device.key"))?;
  let edit = |field: &str, value: &str| -> Vec<u8> {
    let mut v: serde_json::Value = serde_json::from_slice(&config_a).unwrap();
    v[field] = value.into();
    serde_json::to_vec_pretty(&v).unwrap()
  };
  let cases = [
    ("another vault", config_b.clone(), key_b.clone()),
    (
      "another device",
      edit("device", &"ab".repeat(32)),
      key_a.clone(),
    ),
    (
      "another endpoint",
      edit("endpoint", &b.endpoint),
      key_a.clone(),
    ),
  ];
  for (label, config, key) in cases {
    let data = scratch("mismatch");
    std::fs::create_dir_all(profile(&data))?;
    std::fs::write(profile(&data).join("creating.json"), &creating)?;
    std::fs::write(profile(&data).join("config.json"), &config)?;
    std::fs::write(profile(&data).join("device.key"), &key)?;
    let before = requests(&a) + requests(&b);
    let refused = err(Local::create(&data, "node", &a.endpoint).await);
    assert!(refused.contains("conflict"), "{label}: {refused}");
    let refused_shown = err(Local::kit_shown(&data));
    assert!(
      refused_shown.contains("conflict"),
      "{label}: {refused_shown}"
    );
    assert_eq!(
      std::fs::read(profile(&data).join("creating.json"))?,
      creating
    );
    assert_eq!(std::fs::read(profile(&data).join("config.json"))?, config);
    assert_eq!(requests(&a) + requests(&b), before, "{label}: nothing sent");
    println!(
      "{label}: create and kit_shown refused, both files byte-identical, 0 requests: {refused}"
    );
    std::fs::remove_dir_all(&data)?;
  }
  // The matching pair resumes to the same kit.
  let (local, kit) = Local::create(&done, "node", &a.endpoint).await?;
  assert_eq!(
    (kit.vault(), local.config.vault.as_str()),
    (kit_a.vault(), kit_a.vault())
  );
  for d in [done, other] {
    std::fs::remove_dir_all(d)?;
  }
  Ok(())
}

/// While another process holds the profile's setup lock, `create` and `join` refuse
/// at once, before any request; once it is released they go on.
#[tokio::test(flavor = "multi_thread")]
async fn the_setup_lock_serializes_create_and_join() -> R<()> {
  let data = scratch("lock");
  let svc = support::start("").await;
  std::fs::create_dir_all(profile(&data))?;
  let held = std::fs::OpenOptions::new()
    .create(true)
    .truncate(false)
    .write(true)
    .open(profile(&data).join(SETUP_LOCK))?;
  held.lock()?;
  let kit = Kit::generate()?;
  let before = requests(&svc);
  let a = err(Local::create(&data, "node", &svc.endpoint).await);
  let b = err(
    Local::join(
      &data,
      "node",
      &svc.endpoint,
      kit.vault(),
      Some(&kit),
      Role::Writer,
    )
    .await,
  );
  assert!(a.contains("another vault create or join") && b.contains("another vault create or join"));
  assert_eq!(requests(&svc), before, "nothing sent");
  assert!(
    !profile(&data).join("creating.json").exists(),
    "create did not start"
  );
  println!(
    "lock held: create and join refused, HTTP requests {before} -> {}: {a}",
    requests(&svc)
  );
  drop(held);
  let (local, _) = Local::create(&data, "node", &svc.endpoint).await?;
  assert!(requests(&svc) > before);
  println!(
    "lock released: create went on (vault {}…)",
    &local.config.vault[..12]
  );
  std::fs::remove_dir_all(&data)?;
  Ok(())
}
