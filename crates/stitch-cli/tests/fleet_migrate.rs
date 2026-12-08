//! `stitch fleet migrate --start` / `--stop` / `--resume` CLI checks.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

use stitch_net::{BlobPolicy, NodeState, Peers, Policy};
use stitch_store::{BlobStore, Index, RecordRoot, Role};

fn stitch(data: &Path, args: &[&str], thread_env: bool) -> (bool, String) {
  let mut cmd = Command::new(env!("CARGO_BIN_EXE_stitch"));
  cmd.arg("--data").arg(data).args(args).stdin(Stdio::null());
  if thread_env {
    cmd.env("STITCH_THREAD", "2026-12-08T000000Z-test-aaaa");
  } else {
    cmd.env_remove("STITCH_THREAD");
  }
  let out = cmd.output().unwrap();
  let text = format!(
    "{}{}",
    String::from_utf8_lossy(&out.stdout),
    String::from_utf8_lossy(&out.stderr)
  );
  (out.status.success(), text)
}

fn init_node_dir(data: &Path, name: &str) -> NodeState {
  std::fs::create_dir_all(data).unwrap();
  std::fs::write(data.join("config.toml"), format!("node = \"{name}\"\n")).unwrap();
  let home = RecordRoot::init(&data.join("home"), "home".parse().unwrap(), Role::Home).unwrap();
  let mut index = Index::open(&data.join("index.sqlite")).unwrap();
  index.refresh(&home).unwrap();
  let mut roots = BTreeMap::new();
  roots.insert(home.repo().clone(), home);
  NodeState::new(
    name.parse().unwrap(),
    roots,
    index,
    BlobStore::open(&data.join("blobs")).unwrap(),
    Peers::default(),
    None,
    Policy {
      blobs: BlobPolicy::Lazy,
    },
  )
  .with_identity(&data.join("identity"))
  .unwrap()
}

#[test]
fn cli_migrate_start_stop_mutual_exclusion_and_user_only() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("mac");
  let _ = init_node_dir(&data, "mac");

  // Default status: automatic discovery, creates nothing under identity/.
  let (ok, out) = stitch(&data, &["fleet", "migrate"], false);
  assert!(ok, "{out}");
  assert!(out.contains("automatic discovery"), "{out}");
  assert!(!data.join("identity").exists());

  // Mutual exclusion of --start / --stop / --resume.
  for pair in [
    &["fleet", "migrate", "--start", "--stop"][..],
    &["fleet", "migrate", "--start", "--resume"][..],
    &["fleet", "migrate", "--stop", "--resume"][..],
  ] {
    let (ok, out) = stitch(&data, pair, false);
    assert!(!ok, "expected clap conflict for {pair:?}: {out}");
  }

  // Thread processes are refused.
  for flag in ["--start", "--stop"] {
    let (ok, out) = stitch(&data, &["fleet", "migrate", flag], true);
    assert!(!ok, "expected thread refusal for {flag}: {out}");
    assert!(out.contains("user's alone"), "{out}");
  }

  // --start writes the durable marker and prints confirmation + status.
  let (ok, out) = stitch(&data, &["fleet", "migrate", "--start"], false);
  assert!(ok, "{out}");
  assert!(
    out.contains("paired devices will migrate automatically"),
    "{out}"
  );
  assert!(stitch_net::migrate_seed_marked(&data.join("identity")));

  // --stop removes the durable marker.
  let (ok, out) = stitch(&data, &["fleet", "migrate", "--stop"], false);
  assert!(ok, "{out}");
  assert!(out.contains("migration seed stopped"), "{out}");
  assert!(!stitch_net::migrate_seed_marked(&data.join("identity")));
}

#[test]
fn cli_migrate_start_refuses_pinned_non_admin_and_allows_admin() {
  let dir = tempfile::tempdir().unwrap();
  let admin_data = dir.path().join("admin");
  let member_data = dir.path().join("member");
  let admin_state = init_node_dir(&admin_data, "admin");
  let member_state = init_node_dir(&member_data, "member");

  let admin_ep = stitch_net::load_or_create_key(&admin_data.join("node.key"))
    .unwrap()
    .public();
  let pin = stitch_net::fleet::genesis(&admin_state, &admin_data.join("identity"), admin_ep, false)
    .unwrap();
  admin_state.activate_identity().unwrap();

  let member_ep = stitch_net::load_or_create_key(&member_data.join("node.key"))
    .unwrap()
    .public();
  let member_id = member_data.join("identity");
  let member_local = stitch_net::fleet::Local::load_or_create(&member_id).unwrap();
  let req = stitch_net::fleet::Request::new("member", &member_local, Some(member_ep));
  let welcome = admin_state
    .fleet_admit_request(
      &req,
      &member_local.fingerprint(),
      stitch_net::trust::Reason::Lost,
    )
    .unwrap();
  stitch_net::fleet::pin_welcome(&member_id, &member_local, &welcome, pin.genesis, &[]).unwrap();
  drop((admin_state, member_state));

  // Pinned non-admin: refused, marker not written.
  let (ok, out) = stitch(&member_data, &["fleet", "migrate", "--start"], false);
  assert!(!ok, "{out}");
  assert!(out.contains("not an admin"), "{out}");
  assert!(!stitch_net::migrate_seed_marked(&member_id));

  // Pinned admin: allowed, marker written.
  let (ok, out) = stitch(&admin_data, &["fleet", "migrate", "--start"], false);
  assert!(ok, "{out}");
  assert!(stitch_net::migrate_seed_marked(
    &admin_data.join("identity")
  ));
}

#[test]
fn cli_migrate_start_and_stop_respect_explicit_config_override() {
  let dir = tempfile::tempdir().unwrap();
  let data = dir.path().join("mac");
  let _ = init_node_dir(&data, "mac");

  // Explicit override naming another node: --start errors before writing marker.
  std::fs::write(
    data.join("config.toml"),
    "node = \"mac\"\n[fleet]\nmigration_seed = \"other\"\n",
  )
  .unwrap();
  let (ok, out) = stitch(&data, &["fleet", "migrate", "--start"], false);
  assert!(!ok, "{out}");
  assert!(out.contains("names another node"), "{out}");
  assert!(!stitch_net::migrate_seed_marked(&data.join("identity")));

  // Explicit override naming self: --stop refuses to claim stopped.
  std::fs::write(
    data.join("config.toml"),
    "node = \"mac\"\n[fleet]\nmigration_seed = \"mac\"\n",
  )
  .unwrap();
  let (ok, out) = stitch(&data, &["fleet", "migrate", "--stop"], false);
  assert!(!ok, "{out}");
  assert!(out.contains("config.toml"), "{out}");
  assert!(!out.contains("migration seed stopped"), "{out}");

  // Invalid config.toml fails closed before writing marker.
  std::fs::write(
    data.join("config.toml"),
    "node = \"mac\"\n[fleet\nbroken = ",
  )
  .unwrap();
  let (ok, out) = stitch(&data, &["fleet", "migrate", "--start"], false);
  assert!(!ok, "{out}");
  assert!(!stitch_net::migrate_seed_marked(&data.join("identity")));
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_migrate_start_and_stop_toggle_migrate_alpn_on_wire() {
  use std::time::{Duration, Instant};

  stitch_node::fleet_migrate::set_pass_interval(Duration::from_millis(200));
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let data = d.join("seed");
  std::fs::create_dir_all(&data).unwrap();
  let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
  let port = sock.local_addr().unwrap().port();
  drop(sock);
  std::fs::write(
    data.join("config.toml"),
    format!("node = \"seed\"\ndiscovery = \"local\"\nport = {port}\n"),
  )
  .unwrap();
  let home = RecordRoot::init(&d.join("seed-home"), "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&home)
    .unwrap();

  let node = stitch_node::start(&data).await.unwrap();
  let probe_ep = stitch_net::bind(
    stitch_net::load_or_create_key(&d.join("probe.key")).unwrap(),
    stitch_net::Discovery::Local,
    None,
  )
  .await
  .unwrap();
  let seed_id = stitch_net::load_or_create_key(&data.join("node.key"))
    .unwrap()
    .public();
  let seed_addr = iroh::EndpointAddr::from_parts(
    seed_id,
    [iroh::TransportAddr::Ip(std::net::SocketAddr::new(
      std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
      port,
    ))],
  );
  let close_reason = async |ep: &iroh::Endpoint, addr: iroh::EndpointAddr| -> String {
    match ep.connect(addr, stitch_net::MIGRATE_ALPN).await {
      Ok(conn) => {
        if let Ok((mut s, _r)) = conn.open_bi().await {
          let _ = s.finish();
        }
        match conn.closed().await {
          iroh::endpoint::ConnectionError::ApplicationClosed(a) => {
            String::from_utf8_lossy(&a.reason).into_owned()
          }
          other => format!("{other:?}"),
        }
      }
      Err(e) => format!("{e:?}"),
    }
  };

  // Before `--start`: not serving `stitch/migrate/2` and no identity/ created.
  assert_eq!(
    close_reason(&probe_ep, seed_addr.clone()).await,
    "not a migration seed"
  );
  assert!(!data.join("identity").exists());

  // Cross-process CLI `--start`: running node activates genesis and serves on wire.
  let (ok, out) = stitch(&data, &["fleet", "migrate", "--start"], false);
  assert!(ok, "{out}");
  assert!(out.contains("migration seed started"), "{out}");

  let deadline = Instant::now() + Duration::from_secs(10);
  loop {
    if data.join("identity").join("fleet.toml").is_file()
      && close_reason(&probe_ep, seed_addr.clone()).await != "not a migration seed"
    {
      break;
    }
    assert!(
      Instant::now() < deadline,
      "running node did not start serving stitch/migrate/2 after CLI --start"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
  }

  // Cross-process CLI `--stop`: running node stops serving `stitch/migrate/2` on wire.
  let (ok, out) = stitch(&data, &["fleet", "migrate", "--stop"], false);
  assert!(ok, "{out}");
  assert!(out.contains("migration seed stopped"), "{out}");
  assert!(!stitch_net::migrate_seed_marked(&data.join("identity")));

  let deadline = Instant::now() + Duration::from_secs(10);
  loop {
    let r = close_reason(&probe_ep, seed_addr.clone()).await;
    if r == "not a migration seed" {
      break;
    }
    assert!(
      Instant::now() < deadline,
      "running node kept serving stitch/migrate/2 after CLI --stop (last close: {r})"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
  }

  probe_ep.close().await;
  node.stop().await.unwrap();
}
