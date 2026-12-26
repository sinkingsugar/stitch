//! Multi-node Gmail synced account tests:
//! - Two nodes adding different Gmail accounts concurrently merge cleanly
//!   without clobbering each other (one synced managed secret per account).
//! - Refresh tokens and client secrets stay sealed (never cleartext in records).
//! - Generic `SecretOp::Set/Get/Remove` refuse managed `gmail.*` secrets.
//! - Logout on one node while the other is offline removes that account on
//!   sync without touching the other account.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use stitch_net::{BlobPolicy, Discovery, Net, NodeState, Peers, Policy, Ticket, bind};
use stitch_node::api::{GmailAccountInfo, GmailOp, Reply, Request, SecretOp};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config, ProviderConfig, ShellSettings};
use stitch_node::gmail::account_secret_name;
use stitch_node::keys::{self, Store};
use stitch_store::{BlobStore, Index, RecordRoot, Role};

fn free_port() -> u16 {
  std::net::UdpSocket::bind("127.0.0.1:0")
    .unwrap()
    .local_addr()
    .unwrap()
    .port()
}

fn config(data: &Path, name: &str, port: u16) {
  let mut c = Config {
    node: Some(name.into()),
    discovery: Some("local".into()),
    sync_interval_secs: Some(0),
    threads: Some(stitch_node::config::ThreadSettings {
      titles: Some(false),
      ..Default::default()
    }),
    shell: Some(ShellSettings {
      approval: Some("off".into()),
      ..Default::default()
    }),
    apps: Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    }),
    port: Some(port),
    ..Config::default()
  };
  c.providers.insert(
    "anthropic".into(),
    ProviderConfig {
      kind: "anthropic".into(),
      base_url: Some("http://127.0.0.1:1".into()),
      ..ProviderConfig::default()
    },
  );
  c.save(data).unwrap();
  // `credentials.toml` keeps test secrets out of the OS login keychain.
  keys::set(data, "anthropic", "sk-test-placeholder", Store::File).unwrap();
}

fn home(data: &Path, dir: &Path) {
  let root = RecordRoot::init(dir, "home".parse().unwrap(), Role::Home).unwrap();
  Index::open(&data.join("index.sqlite"))
    .unwrap()
    .refresh(&root)
    .unwrap();
}

async fn join(data: &Path, name: &str, port: u16, ticket: &Ticket) {
  let key = stitch_net::load_or_create_key(&data.join("node.key")).unwrap();
  let peers_path = data.join("peers.toml");
  let index = || Index::open(&data.join("index.sqlite")).unwrap();
  let state = |roots| {
    NodeState::new(
      name.parse().unwrap(),
      roots,
      index(),
      BlobStore::open(&data.join("blobs")).unwrap(),
      Peers::load(&peers_path).unwrap(),
      Some(peers_path.clone()),
      Policy {
        blobs: BlobPolicy::Lazy,
      },
    )
  };
  let endpoint = bind(key.clone(), Discovery::Local, Some(port))
    .await
    .unwrap();
  let net = Net::spawn(endpoint, Arc::new(state(Default::default())));
  let joined = net.join(ticket).await.unwrap();
  net.shutdown().await.unwrap();
  let repo = joined.home.expect("inviter holds home workspace");
  let root = RecordRoot::init(&data.join("home"), repo.parse().unwrap(), Role::Home).unwrap();
  index().refresh(&root).unwrap();
  let roots = [(root.repo().clone(), root.clone())].into_iter().collect();
  let endpoint = bind(key, Discovery::Local, Some(port)).await.unwrap();
  let net = Net::spawn(endpoint, Arc::new(state(roots)));
  net
    .sync_with(joined.inviter.addr().unwrap(), root.repo())
    .await
    .unwrap();
  net.shutdown().await.unwrap();
}

async fn until(what: &str, mut ok: impl AsyncFnMut() -> bool) {
  for _ in 0..200 {
    if ok().await {
      return;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  panic!("timed out waiting for {what}");
}

async fn sync(c: &mut Client) {
  let _ = c.request(&Request::Sync { peer: None }).await;
}

async fn list_gmail(c: &mut Client) -> Vec<GmailAccountInfo> {
  match c
    .request(&Request::Gmail { op: GmailOp::List })
    .await
    .unwrap()
  {
    Reply::GmailAccounts(v) => v,
    other => panic!("unexpected reply: {other:?}"),
  }
}

fn contains_plaintext_in_dir(dir: &Path, needle: &str) -> bool {
  for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
    if entry.file_type().is_file()
      && let Ok(bytes) = std::fs::read(entry.path())
      && String::from_utf8_lossy(&bytes).contains(needle)
    {
      return true;
    }
  }
  false
}

#[tokio::test]
async fn concurrent_multi_node_accounts_and_offline_logout_sync() {
  let dir = tempfile::tempdir().unwrap();
  let d = std::fs::canonicalize(dir.path()).unwrap();
  let (phone, mac) = (d.join("phone"), d.join("mac"));
  let (phone_port, mac_port) = (free_port(), free_port());
  config(&phone, "phone", phone_port);
  config(&mac, "mac", mac_port);
  home(&phone, &d.join("phone-home"));

  let phone_node = stitch_node::start(&phone).await.unwrap();
  let mut p = Client::connect(&phone).await.unwrap();
  let Reply::Ticket(ticket) = p.request(&Request::Invite { ttl_secs: 60 }).await.unwrap() else {
    panic!()
  };
  join(&mac, "mac", mac_port, &ticket.parse().unwrap()).await;
  let mac_node = stitch_node::start(&mac).await.unwrap();
  let mut m = Client::connect(&mac).await.unwrap();

  // First sync so both nodes have exchanged sealing keys.
  until("both nodes have sealing keys", async || {
    sync(&mut p).await;
    sync(&mut m).await;
    let _ = p
      .request(&Request::Gmail {
        op: GmailOp::SetClient {
          client_id: "cid-shared".into(),
          client_secret: Some("csec-shared-secret".into()),
          file: true,
        },
      })
      .await;
    sync(&mut p).await;
    sync(&mut m).await;
    matches!(
      m.request(&Request::Gmail { op: GmailOp::GetClient }).await,
      Ok(Reply::Lines(l)) if !l.is_empty()
    )
  })
  .await;

  // Concurrent additions: phone adds alice@example.com, mac adds bob@example.com.
  let rt_alice = "1//alice-refresh-token-secret";
  let rt_bob = "1//bob-refresh-token-secret";
  let r1 = p
    .request(&Request::Gmail {
      op: GmailOp::SaveAccount {
        email: "alice@example.com".into(),
        alias: Some("personal".into()),
        client_id: "cid-shared".into(),
        client_secret: Some("csec-shared-secret".into()),
        refresh_token: rt_alice.into(),
        access_token: None,
        expires_at: None,
        file: true,
      },
    })
    .await
    .unwrap();
  assert!(matches!(r1, Reply::Lines(_)));

  let r2 = m
    .request(&Request::Gmail {
      op: GmailOp::SaveAccount {
        email: "bob@example.com".into(),
        alias: Some("work".into()),
        client_id: "cid-shared".into(),
        client_secret: Some("csec-shared-secret".into()),
        refresh_token: rt_bob.into(),
        access_token: None,
        expires_at: None,
        file: true,
      },
    })
    .await
    .unwrap();
  assert!(matches!(r2, Reply::Lines(_)));

  // Both nodes converge to having BOTH accounts (neither clobbers the other).
  until("both nodes see both Gmail accounts", async || {
    sync(&mut p).await;
    sync(&mut m).await;
    let pl = list_gmail(&mut p).await;
    let ml = list_gmail(&mut m).await;
    pl.len() == 2 && ml.len() == 2
  })
  .await;

  let mac_accts = list_gmail(&mut m).await;
  let emails: Vec<&str> = mac_accts.iter().map(|a| a.email.as_str()).collect();
  assert_eq!(emails, ["alice@example.com", "bob@example.com"]);

  // Secrets stay sealed in the home record roots: no cleartext tokens.
  assert!(!contains_plaintext_in_dir(&d.join("phone-home"), rt_alice));
  assert!(!contains_plaintext_in_dir(&d.join("phone-home"), rt_bob));
  assert!(!contains_plaintext_in_dir(&mac.join("home"), rt_alice));
  assert!(!contains_plaintext_in_dir(&mac.join("home"), rt_bob));

  // Generic SecretOp refuses managed `gmail.*` names.
  let alice_secret = account_secret_name("alice@example.com");
  assert!(
    m.request(&Request::Secret {
      op: SecretOp::Get {
        name: alice_secret.clone(),
        scope: "global".into(),
      },
      cwd: None,
    })
    .await
    .is_err()
  );
  assert!(
    m.request(&Request::Secret {
      op: SecretOp::Set {
        name: alice_secret.clone(),
        scope: "global".into(),
        value: Some("hijack".into()),
        device_only: None,
        file: true,
      },
      cwd: None,
    })
    .await
    .is_err()
  );
  assert!(
    m.request(&Request::Secret {
      op: SecretOp::Remove {
        name: alice_secret,
        scope: "global".into(),
      },
      cwd: None,
    })
    .await
    .is_err()
  );

  // Offline logout: stop phone, remove alice@example.com on mac, restart phone.
  drop(p);
  phone_node.stop().await.unwrap();

  m.request(&Request::Gmail {
    op: GmailOp::RemoveAccount {
      account: Some("alice@example.com".into()),
      revoke: false,
    },
  })
  .await
  .unwrap();
  assert_eq!(list_gmail(&mut m).await.len(), 1);

  let phone_node2 = stitch_node::start(&phone).await.unwrap();
  let mut p2 = Client::connect(&phone).await.unwrap();
  until(
    "phone removes alice@example.com after syncing",
    async || {
      sync(&mut m).await;
      sync(&mut p2).await;
      let pl = list_gmail(&mut p2).await;
      pl.len() == 1 && pl[0].email == "bob@example.com"
    },
  )
  .await;

  drop(p2);
  drop(m);
  phone_node2.stop().await.unwrap();
  mac_node.stop().await.unwrap();
}
