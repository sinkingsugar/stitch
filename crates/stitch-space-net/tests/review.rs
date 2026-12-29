//! Opus's review of the network layer, 2026-12-29: what must hold and does
//! not yet. Each is ignored until it does.

#![allow(dead_code, unused_imports)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use stitch_sig::SecretBundle;
use stitch_space::content::{Attachment, Post};
use stitch_space::envelope::kind;
use stitch_space::statement::RemovalReason;
use stitch_space::write::{self, Signer};
use stitch_space::{Allowance, Caps, LogId, MemberId, Payload, Reading, SpaceId, Store, found};
use stitch_space_net::sync::fetch_space_blob;
use stitch_space_net::wire::MAX_SYNC_FRAME;
use stitch_space_net::{
  DEFAULT_INVITE_TTL, Discovery, JoinApprover, JoinCandidate, JoinDecision, SpaceEntry,
  SpaceInvite, SpaceManager, SpacesEndpoint, create_invite, default_allowance,
};
use tempfile::TempDir;

struct TestNode {
  _dir: TempDir,
  ep: SpacesEndpoint,
  manager: Arc<SpaceManager>,
}

impl TestNode {
  async fn new() -> Self {
    let dir = TempDir::new().expect("tempdir");
    let manager = SpaceManager::new();
    let ep = SpacesEndpoint::bind(
      dir.path().join("identity/spaces-endpoint.key"),
      Discovery::Local,
      manager.clone(),
    )
    .await
    .expect("bind spaces endpoint");
    Self {
      _dir: dir,
      ep,
      manager,
    }
  }

  fn create_space(&self, name: &str) -> (SpaceId, MemberId, LogId) {
    let member_key = SecretBundle::generate();
    let device_key = SecretBundle::generate();
    let mut salt = [0u8; 32];
    rand::fill(&mut salt);
    let genesis = found(&member_key, name, salt, 1_700_000_000);
    let space = SpaceId::of_genesis(genesis.hash());
    let member = MemberId::derive(&space, member_key.public());
    let mut log_bytes = [0u8; 16];
    rand::fill(&mut log_bytes);
    let log = LogId(log_bytes);

    let mut store = Store::create(
      &self._dir.path().join(format!("spaces/{space}")),
      &genesis,
      Caps::default(),
    )
    .expect("create store");
    let signer = Signer::new(space, &member_key, 1_700_000_001);
    let del = signer.sign(&signer.delegation(log, device_key.public()));
    let route = write::route(space, member, log, &device_key, *self.ep.id().as_bytes(), 1);
    store
      .ingest_statements(&[del, route])
      .expect("ingest del+route");

    self.manager.register(SpaceEntry {
      store,
      member,
      log,
      device_key,
      member_key: Some(member_key),
    });
    (space, member, log)
  }

  async fn join_by_ticket(&self, ticket_str: &str, name: &str) -> (SpaceId, MemberId, LogId) {
    let invite: SpaceInvite = ticket_str.parse().expect("parse ticket");
    let joined = self
      .ep
      .join(&invite, name.to_string())
      .await
      .expect("join space");
    let mut store = Store::join(
      &self._dir.path().join(format!("spaces/{}", joined.space)),
      joined.space,
      Caps::default(),
    )
    .expect("join store");
    store
      .ingest_statements(&joined.statements)
      .expect("ingest welcome statements");
    store
      .set_backlog(&joined.backlog_tips)
      .expect("set backlog");
    let space = joined.space;
    let member = joined.member;
    let log = joined.log;
    self.manager.register(SpaceEntry {
      store,
      member,
      log,
      device_key: joined.device_key,
      member_key: Some(joined.member_key),
    });
    (space, member, log)
  }

  fn publish_post(
    &self,
    space: &SpaceId,
    title: Option<&str>,
    body: &str,
    blobs: Vec<(&str, &[u8])>,
  ) -> stitch_space::RecordHash {
    let entry = self.manager.space_entry(space).expect("entry");
    let mut g = entry.lock().expect("lock");
    let mut attachments = Vec::new();
    let mut raw_blobs: Vec<&[u8]> = Vec::new();
    for (name, data) in blobs {
      let hash = *blake3::hash(data).as_bytes();
      attachments.push(Attachment {
        name: name.to_string(),
        media: "text/plain".to_string(),
        hash,
        len: data.len() as u64,
      });
      raw_blobs.push(data);
    }
    let mut post = Post::text(body);
    post.title = title.map(|s| s.to_string());
    post.claimed_at = Some(1_700_000_010);
    post.attachments = attachments;
    let mut salt = [0u8; 32];
    rand::fill(&mut salt);
    let payload = Payload {
      salt,
      bytes: post.encode(),
    };
    let member = g.member;
    let log = g.log;
    let entry_ref = &mut *g;
    let hash = entry_ref
      .store
      .write(member, log, kind::POST, &payload, &raw_blobs)
      .expect("write post");
    entry_ref
      .store
      .seal(member, log, &entry_ref.device_key)
      .expect("seal");
    hash
  }

  fn publish_act(
    &self,
    space: &SpaceId,
    act_kind: u16,
    target: stitch_space::RecordHash,
  ) -> stitch_space::RecordHash {
    let entry = self.manager.space_entry(space).expect("entry");
    let mut g = entry.lock().expect("lock");
    let member = g.member;
    let log = g.log;
    let entry_ref = &mut *g;
    let hash = entry_ref
      .store
      .write_act(member, log, act_kind, target)
      .expect("write act");
    entry_ref
      .store
      .seal(member, log, &entry_ref.device_key)
      .expect("seal");
    hash
  }
}

fn approve_all(can_act: bool, saw_candidate: Arc<AtomicBool>) -> JoinApprover {
  Arc::new(move |cand: JoinCandidate| {
    let flag = saw_candidate.clone();
    Box::pin(async move {
      assert!(cand.reads_existing_history);
      assert!(!cand.sas.is_empty());
      flag.store(true, Ordering::SeqCst);
      JoinDecision::Admit { can_act }
    })
  })
}

async fn invite(host: &TestNode, space: SpaceId, guest: &TestNode, name: &str) -> MemberId {
  let ticket = create_invite(
    &host.manager,
    space,
    "Space".into(),
    "Alice".into(),
    vec![host.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .expect("invite");
  guest.join_by_ticket(&ticket.to_string(), name).await.1
}

fn holds(node: &TestNode, space: &SpaceId, record: &stitch_space::RecordHash) -> bool {
  let entry = node.manager.space_entry(space).expect("entry");
  let g = entry.lock().expect("lock");
  g.store.view().records.contains_key(record)
}

/// `n` more statements, by the space's admin.
fn delegate_many(node: &TestNode, space: SpaceId, n: usize) {
  let entry = node.manager.space_entry(&space).expect("entry");
  let mut g = entry.lock().expect("lock");
  let batch: Vec<_> = {
    let signer = Signer::new(space, g.member_key.as_ref().expect("key"), 1);
    let device = SecretBundle::generate();
    (0..n)
      .map(|i| {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&(i as u64).to_le_bytes());
        signer.sign(&signer.delegation(LogId(id), device.public()))
      })
      .collect()
  };
  g.store.ingest_statements(&batch).expect("ingest");
}

/// A device that only ever dials (a phone, a laptop behind a NAT) must get
/// its posts out, and an always-on replica that is only dialed must get them.
#[tokio::test]
#[ignore = "a sync only pulls: what the dialer wrote stays with it"]
async fn what_the_dialer_wrote_reaches_the_one_it_dials() {
  let (alice, bob) = (TestNode::new().await, TestNode::new().await);
  let (space, ..) = alice.create_space("Alice");
  invite(&alice, space, &bob, "Bob").await;
  let post = bob.publish_post(&space, None, "from the phone", vec![]);
  bob
    .ep
    .sync_peer(space, alice.ep.addr(), &default_allowance())
    .await
    .expect("sync");
  assert!(holds(&alice, &space, &post));
}

/// What the founder erased while alone stays erased however many join.
#[tokio::test]
#[ignore = "the third member's admission carries no solo_pins"]
async fn a_solo_erasure_survives_the_third_member() {
  let nodes = (
    TestNode::new().await,
    TestNode::new().await,
    TestNode::new().await,
  );
  let (alice, bob, carol) = &nodes;
  let (space, ..) = alice.create_space("Alice");
  let post = alice.publish_post(&space, None, "a key, by mistake", vec![]);
  alice.publish_act(&space, kind::ERASE, post);
  let erased = || {
    let entry = alice.manager.space_entry(&space).expect("entry");
    let g = entry.lock().expect("lock");
    matches!(
      g.store.view().marks[&post].content,
      stitch_space::Content::Erased { .. }
    )
  };
  assert!(erased(), "alone");
  invite(alice, space, bob, "Bob").await;
  assert!(erased(), "after the second member");
  invite(alice, space, carol, "Carol").await;
  assert!(erased(), "after the third member");
}

/// A newcomer reaches any member, not only the one who invited them.
#[tokio::test]
#[ignore = "the handshake carries the first 64 statements, not the dialer's own admission"]
async fn a_newcomer_can_dial_a_member_who_has_not_heard_of_them() {
  let nodes = (
    TestNode::new().await,
    TestNode::new().await,
    TestNode::new().await,
  );
  let (alice, bob, dave) = &nodes;
  let (space, ..) = alice.create_space("Alice");
  invite(alice, space, bob, "Bob").await;
  delegate_many(alice, space, 200);
  bob
    .ep
    .sync_peer(space, alice.ep.addr(), &default_allowance())
    .await
    .expect("bob sync");
  invite(alice, space, dave, "Dave").await;
  let got = dave
    .ep
    .sync_peer(space, bob.ep.addr(), &default_allowance())
    .await;
  assert!(got.is_ok(), "{:?}", got.err());
}

/// However many statements a peer lacks, it gets them.
#[tokio::test]
#[ignore = "all missing statements go in one frame of at most 4 MiB"]
async fn a_large_trust_plane_still_syncs() {
  let (alice, bob) = (TestNode::new().await, TestNode::new().await);
  let (space, ..) = alice.create_space("Alice");
  invite(&alice, space, &bob, "Bob").await;
  delegate_many(&alice, space, 1000);
  let got = bob
    .ep
    .sync_peer(space, alice.ep.addr(), &default_allowance())
    .await;
  assert!(got.is_ok(), "{:?}", got.err());
}
