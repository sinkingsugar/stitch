//! End-to-end iroh QUIC integration tests for `stitch-space-net`:
//! - `stitch/space-join/1` (tickets, PQ exporter-bound HMAC, human approval, backlog tips)
//! - `stitch/space/1` (dialer-first auth, zero membership oracle, trust-first sync,
//!   reverse headers, payloads, space-scoped blobs, pre-removal `Tips` sweep,
//!   offline revocation cutoff, newcomer backlog vs. flood allowance, endpoint rotation).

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

#[tokio::test]
async fn join_sync_blobs_and_hide_erase_restore() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let blob_data = b"hello space attachment bytes";
  let p1 = alice.publish_post(
    &space,
    Some("Founding brief"),
    "Don't pool enemy objects yet; timer dangles on restart.",
    vec![("repro.txt", blob_data)],
  );

  // Create ticket carrying only Alice's spaces endpoint, round-trip through Display/FromStr.
  let saw = Arc::new(AtomicBool::new(false));
  let ticket = create_invite(
    &alice.manager,
    space,
    "Night race".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(true, saw.clone()),
  )
  .expect("invite");
  let ticket_str = ticket.to_string();
  assert!(ticket_str.starts_with("STITCHSPACE1"));

  // Bob joins over stitch/space-join/1.
  let (bob_space, _, _) = bob.join_by_ticket(&ticket_str, "Bob").await;
  assert_eq!(bob_space, space);
  assert!(saw.load(Ordering::SeqCst));

  // Bob syncs over stitch/space/1 and receives Alice's post + blob.
  let rep = bob
    .ep
    .sync_peer(space, alice.ep.addr(), &default_allowance())
    .await
    .expect("bob sync");
  assert_eq!(rep.headers_in, 1);
  assert_eq!(rep.payloads_in, 1);
  assert_eq!(rep.blobs_in, 1);

  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    let hits = g.store.search("restart", 10).unwrap();
    assert_eq!(hits, vec![p1]);
    let blob_hash = *blake3::hash(blob_data).as_bytes();
    assert_eq!(
      g.store.blob_for_peer(&blob_hash).unwrap().as_deref(),
      Some(blob_data.as_slice())
    );
  }

  // Bob publishes a reply; Alice syncs and sees it.
  let p2 = bob.publish_post(
    &space,
    None,
    "Cancel timer before returning to pool.",
    vec![],
  );
  let rep_a = alice
    .ep
    .sync_peer(space, bob.ep.addr(), &default_allowance())
    .await
    .expect("alice sync");
  assert_eq!(rep_a.headers_in, 1);
  assert_eq!(rep_a.payloads_in, 1);

  // Bob withdraws p2 -> Alice syncs -> p2 is hidden (withdrawn), bytes still kept;
  // then Alice (admin != Bob) erases p2 -> Bob syncs -> p2 is erased on both.
  bob.publish_act(&space, kind::WITHDRAW, p2);
  alice
    .ep
    .sync_peer(space, bob.ep.addr(), &default_allowance())
    .await
    .expect("alice sync withdraw");
  {
    let entry = alice.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(
      g.store.read(&p2).unwrap(),
      Some(Reading::Withdrawn { .. })
    ));
  }

  alice.publish_act(&space, kind::ERASE, p2);
  bob
    .ep
    .sync_peer(space, alice.ep.addr(), &default_allowance())
    .await
    .expect("bob sync erase");
  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(
      g.store.read(&p2).unwrap(),
      Some(Reading::Erased { .. })
    ));
  }

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn unknown_space_and_unauthorized_peer_return_identical_opaque_refusal() {
  let alice = TestNode::new().await;
  let stranger = TestNode::new().await;

  let (real_space, _, _) = alice.create_space("Alice");
  let (fake_space, _, _) = stranger.create_space("Stranger");

  // Stranger dials Alice claiming fake_space (unknown to Alice).
  let err_unknown = stranger
    .ep
    .connect_space(fake_space, alice.ep.addr())
    .await
    .unwrap_err();

  // Stranger creates a bogus local entry for real_space and dials Alice.
  let bogus_key = SecretBundle::generate();
  let bogus_device = SecretBundle::generate();
  let mut log_bytes = [0u8; 16];
  rand::fill(&mut log_bytes);
  let bogus_log = LogId(log_bytes);
  let bogus_member = MemberId::derive(&real_space, bogus_key.public());
  let bogus_store = Store::join(
    &stranger._dir.path().join("spaces/bogus"),
    real_space,
    Caps::default(),
  )
  .unwrap();
  stranger.manager.register(SpaceEntry {
    store: bogus_store,
    member: bogus_member,
    log: bogus_log,
    device_key: bogus_device,
    member_key: Some(bogus_key),
  });
  let err_unauth = stranger
    .ep
    .connect_space(real_space, alice.ep.addr())
    .await
    .unwrap_err();

  // Both errors must be indistinguishable opaque refusals (zero membership oracle).
  assert_eq!(err_unknown.to_string(), err_unauth.to_string());

  alice.ep.shutdown().await;
  stranger.ep.shutdown().await;
}

#[tokio::test]
async fn pre_removal_tips_sweep_and_offline_revocation_cutoff() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;
  let charlie = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");

  // Invite & admit Bob and Charlie.
  let t_bob = create_invite(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  let (_, bob_id, _) = bob.join_by_ticket(&t_bob.to_string(), "Bob").await;

  let t_charlie = create_invite(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  charlie
    .join_by_ticket(&t_charlie.to_string(), "Charlie")
    .await;

  // Bob writes p_before and syncs it ONLY to Charlie (Alice hasn't seen it yet).
  let p_before = bob.publish_post(&space, None, "Honest post before removal", vec![]);
  charlie
    .ep
    .sync_peer(space, bob.ep.addr(), &default_allowance())
    .await
    .expect("charlie sync bob");

  // Alice sweeps tips for Bob from reachable Charlie before removing Bob!
  let pins = alice
    .ep
    .sweep_tips(space, charlie.ep.addr(), bob_id)
    .await
    .expect("alice sweep tips from charlie");
  assert_eq!(pins.len(), 1);
  assert_eq!(pins[0].1, p_before);

  // Alice signs MemberRemoval(Bob, pins) covering p_before.
  {
    let entry = alice.manager.space_entry(&space).unwrap();
    let mut g = entry.lock().unwrap();
    let head = *g.store.view().roster.heads.iter().next().unwrap();
    let mk = g.member_key.as_ref().unwrap();
    let signer = Signer::new(space, mk, 1_700_000_100);
    let mut rem = signer.removal(head, bob_id, pins);
    rem.reason = RemovalReason::Removed;
    let rem_signed = signer.sign(&rem);
    g.store.ingest_statements(&[rem_signed]).unwrap();
  }
  alice.manager.enforce_cutoffs(&space);

  // Bob writes p_after offline and syncs to still-offline Charlie before Charlie hears of removal.
  let p_after = bob.publish_post(&space, None, "Post after removal", vec![]);
  charlie
    .ep
    .sync_peer(space, bob.ep.addr(), &default_allowance())
    .await
    .expect("charlie sync bob before removal");
  {
    let entry = charlie.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(g.store.view().records.contains_key(&p_after));
  }

  // Charlie syncs with Alice -> learns of removal -> p_before stays, p_after is dropped!
  charlie
    .ep
    .sync_peer(space, alice.ep.addr(), &default_allowance())
    .await
    .expect("charlie sync alice");
  {
    let entry = charlie.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(g.store.view().records.contains_key(&p_before));
    assert!(!g.store.view().records.contains_key(&p_after));
  }

  // Bob can no longer connect to Alice or Charlie.
  assert!(bob.ep.connect_space(space, alice.ep.addr()).await.is_err());
  assert!(
    bob
      .ep
      .connect_space(space, charlie.ep.addr())
      .await
      .is_err()
  );

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
  charlie.ep.shutdown().await;
}

#[tokio::test]
async fn newcomer_backlog_bypasses_daily_new_limit_and_unknown_blob_is_refused() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let mut backlog_posts = Vec::new();
  for i in 0..6 {
    let body = format!("Backlog item #{i} with enough bytes to exceed a tiny new-entry budget.");
    backlog_posts.push(alice.publish_post(&space, None, &body, vec![]));
  }

  let ticket = create_invite(
    &alice.manager,
    space,
    "Mature".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  bob.join_by_ticket(&ticket.to_string(), "Bob").await;

  // Alice writes one NEW large post after Bob's admission.
  let big_new = "X".repeat(2048);
  let p_new = alice.publish_post(&space, None, &big_new, vec![]);

  // Bob syncs with a tiny new-entry allowance (128 bytes):
  // all 6 backlog posts MUST arrive immediately; p_new waits!
  let tiny = Allowance {
    new_bytes: 128,
    per_member: Default::default(),
  };
  let rep = bob
    .ep
    .sync_peer(space, alice.ep.addr(), &tiny)
    .await
    .expect("bob sync");
  assert_eq!(rep.payloads_in, 6);
  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    for h in &backlog_posts {
      assert!(matches!(g.store.read(h).unwrap(), Some(Reading::Here(_))));
    }
    assert!(matches!(
      g.store.read(&p_new).unwrap(),
      Some(Reading::NotFetched)
    ));
  }

  // Space-blob isolation: asking Alice for an unknown blob hash returns None.
  let (conn, _) = bob.ep.connect_space(space, alice.ep.addr()).await.unwrap();
  let (mut send, mut recv) = conn.open_bi().await.unwrap();
  let fake_hash = *blake3::hash(b"some private file outside this space").as_bytes();
  let got = fetch_space_blob(&mut send, &mut recv, fake_hash, 1024)
    .await
    .unwrap();
  assert!(got.is_none());
  let _ = stitch_space_net::wire::write_frame(
    &mut send,
    &stitch_space_net::wire::SyncFrame::Done,
    MAX_SYNC_FRAME,
  )
  .await;
  conn.close(0u32.into(), b"done");

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn spaces_endpoint_rotates_independently_and_reconnects() {
  let mut alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, alice_id, alice_log) = alice.create_space("Alice");
  let ticket = create_invite(
    &alice.manager,
    space,
    "Rotate".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    Duration::from_secs(300),
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  bob.join_by_ticket(&ticket.to_string(), "Bob").await;

  let old_ep_id = alice.ep.id();
  alice.ep = alice.ep.rotate().await.expect("rotate spaces endpoint");
  assert_ne!(alice.ep.id(), old_ep_id);

  // Publish new SpaceRoute with seq = 2 for Alice's rotated endpoint.
  {
    let entry = alice.manager.space_entry(&space).unwrap();
    let mut g = entry.lock().unwrap();
    let r = write::route(
      space,
      alice_id,
      alice_log,
      &g.device_key,
      *alice.ep.id().as_bytes(),
      2,
    );
    g.store.ingest_statements(&[r]).unwrap();
  }

  let p = alice.publish_post(&space, None, "After endpoint rotation", vec![]);
  let rep = bob
    .ep
    .sync_peer(space, alice.ep.addr(), &default_allowance())
    .await
    .expect("sync after rotation");
  assert_eq!(rep.headers_in, 1);
  assert_eq!(rep.payloads_in, 1);
  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(g.store.read(&p).unwrap(), Some(Reading::Here(_))));
  }

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn valid_invite_secret_never_auto_admits_when_human_denies() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let deny: JoinApprover = Arc::new(|_cand| Box::pin(async { JoinDecision::Deny }));
  let ticket = create_invite(
    &alice.manager,
    space,
    "Private".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    deny,
  )
  .unwrap();

  let err = bob
    .ep
    .join(&ticket, "Bob".into())
    .await
    .err()
    .expect("join must fail when human denies");
  assert!(err.to_string().contains("denied"));

  // Invite is consumed on denial: a retry also fails.
  assert!(bob.ep.join(&ticket, "Bob".into()).await.is_err());

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn failed_auth_still_ingests_known_admin_removal() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;
  let charlie = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");

  let t_bob = create_invite(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  let (_, bob_id, _) = bob.join_by_ticket(&t_bob.to_string(), "Bob").await;

  let t_charlie = create_invite(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  charlie
    .join_by_ticket(&t_charlie.to_string(), "Charlie")
    .await;

  // Alice removes Bob and Bob learns of the removal (without Charlie knowing yet).
  let rem_signed = {
    let entry = alice.manager.space_entry(&space).unwrap();
    let mut g = entry.lock().unwrap();
    let head = *g.store.view().roster.heads.iter().next().unwrap();
    let mk = g.member_key.as_ref().unwrap();
    let signer = Signer::new(space, mk, 1_700_000_200);
    let rem = signer.removal(head, bob_id, vec![]);
    let s = signer.sign(&rem);
    g.store.ingest_statements(std::slice::from_ref(&s)).unwrap();
    s
  };
  {
    let entry = bob.manager.space_entry(&space).unwrap();
    entry
      .lock()
      .unwrap()
      .store
      .ingest_statements(&[rem_signed])
      .unwrap();
  }

  // Removed Bob dials Charlie carrying Alice's signed removal in handshake statements:
  // Bob's auth MUST fail, AND Charlie MUST ingest Alice's known-admin removal!
  assert!(
    bob
      .ep
      .connect_space(space, charlie.ep.addr())
      .await
      .is_err()
  );
  {
    let entry = charlie.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(!g.store.view().roster.members[&bob_id].active);
  }

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
  charlie.ep.shutdown().await;
}

#[tokio::test]
async fn wrong_invite_secret_leaks_nothing_and_does_not_kill_real_invite() {
  let alice = TestNode::new().await;
  let attacker = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let real_ticket = create_invite(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();

  // Attacker knows SpaceId and Alice's spaces endpoint, but has a wrong secret.
  let mut forged_ticket = real_ticket.clone();
  forged_ticket.secret = [0xAA; 32];
  for _ in 0..6 {
    let err = attacker
      .ep
      .join(&forged_ticket, "Mallory".into())
      .await
      .err()
      .expect("forged secret must be refused");
    assert!(err.to_string().contains("invalid or expired"));
  }

  // Real invitation is completely intact: Bob joins cleanly!
  let (bob_space, _, _) = bob.join_by_ticket(&real_ticket.to_string(), "Bob").await;
  assert_eq!(bob_space, space);

  alice.ep.shutdown().await;
  attacker.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn multiple_concurrent_invites_and_matching_sas_for_both_sides() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;
  let carol = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let inviter_sas = Arc::new(std::sync::Mutex::new(String::new()));
  let inviter_sas_c = inviter_sas.clone();
  let approver_bob: JoinApprover = Arc::new(move |cand: JoinCandidate| {
    let s = inviter_sas_c.clone();
    Box::pin(async move {
      *s.lock().unwrap() = cand.sas;
      JoinDecision::Admit { can_act: false }
    })
  });

  // Open TWO invitations simultaneously before either friend connects (Finding 9).
  let t_bob = create_invite(
    &alice.manager,
    space,
    "Studio".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approver_bob,
  )
  .unwrap();
  let t_carol = create_invite(
    &alice.manager,
    space,
    "Studio".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();

  // Carol joins first, then Bob joins with joiner-side SAS confirmation (Finding 12).
  carol.join_by_ticket(&t_carol.to_string(), "Carol").await;

  let joiner_sas = Arc::new(std::sync::Mutex::new(String::new()));
  let joiner_sas_c = joiner_sas.clone();
  let confirmer: stitch_space_net::JoinConfirmer = Arc::new(move |info| {
    let s = joiner_sas_c.clone();
    Box::pin(async move {
      assert!(info.reads_existing_history);
      *s.lock().unwrap() = info.sas;
      true
    })
  });
  let joined_bob = bob
    .ep
    .join_with_confirm(&t_bob, "Bob".into(), Some(confirmer))
    .await
    .expect("bob join");

  assert!(!joined_bob.sas.is_empty());
  assert_eq!(*inviter_sas.lock().unwrap(), *joiner_sas.lock().unwrap());
  assert_eq!(*inviter_sas.lock().unwrap(), joined_bob.sas);

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
  carol.ep.shutdown().await;
}

#[tokio::test]
async fn headless_storage_replica_bridges_two_offline_laptops_and_preserves_solo_status() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;
  let replica_dir = TempDir::new().expect("replica tempdir");
  let replica = stitch_space_net::SpaceReplica::open(replica_dir.path(), Discovery::Local)
    .await
    .expect("open replica");

  let (space, _, _) = alice.create_space("Alice");

  // Invite the headless storage replica as a machine (storage=true, compute=false).
  let storage_kind = stitch_space::MemberKind::Node {
    storage: true,
    compute: false,
  };
  let saw_machine = Arc::new(AtomicBool::new(false));
  let saw_c = saw_machine.clone();
  let approver: JoinApprover = Arc::new(move |cand: JoinCandidate| {
    let flag = saw_c.clone();
    Box::pin(async move {
      assert_eq!(cand.kind, storage_kind);
      assert!(cand.reads_existing_history);
      assert!(!cand.is_second_member);
      flag.store(true, Ordering::SeqCst);
      JoinDecision::Admit { can_act: false }
    })
  });
  let t_replica = stitch_space_net::create_invite_for_kind(
    &alice.manager,
    space,
    "Game".into(),
    "Alice".into(),
    storage_kind,
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approver,
  )
  .unwrap();
  let joined_space = replica
    .join_space(&t_replica, "home-storage-box".into())
    .await
    .expect("replica join");
  assert_eq!(joined_space, space);
  assert!(saw_machine.load(Ordering::SeqCst));

  // Admitting a machine did NOT end Alice's solo status: Alice can still solo-erase a mistake!
  let mistake = alice.publish_post(&space, None, "accidental secret", vec![]);
  alice.publish_act(&space, kind::ERASE, mistake);
  {
    let entry = alice.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(
      g.store.read(&mistake).unwrap(),
      Some(Reading::Erased { .. })
    ));
  }

  // Now invite Bob (a person) and sync Alice's post to the replica, then Alice goes OFFLINE.
  let t_bob = create_invite(
    &alice.manager,
    space,
    "Game".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  bob.join_by_ticket(&t_bob.to_string(), "Bob").await;

  let p_alice = alice.publish_post(&space, None, "From Alice before closing laptop", vec![]);
  alice
    .ep
    .sync_peer(space, replica.addr(), &default_allowance())
    .await
    .expect("alice sync to replica");

  // Alice shuts down (completely offline); Bob syncs ONLY with the replica!
  let alice_dir = alice._dir;
  let alice_manager = alice.manager;
  alice.ep.shutdown().await;

  bob
    .ep
    .sync_peer(space, replica.addr(), &default_allowance())
    .await
    .expect("bob sync with replica while alice offline");
  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(
      g.store.read(&p_alice).unwrap(),
      Some(Reading::Here(_))
    ));
  }

  // Bob publishes a reply to the replica, then Bob goes OFFLINE too.
  let p_bob = bob.publish_post(&space, None, "From Bob while Alice asleep", vec![]);
  bob
    .ep
    .sync_peer(space, replica.addr(), &default_allowance())
    .await
    .expect("bob push to replica");
  bob.ep.shutdown().await;

  // Restart the replica from disk to prove persistence across reboots!
  replica.shutdown().await;
  let replica_restarted =
    stitch_space_net::SpaceReplica::open(replica_dir.path(), Discovery::Local)
      .await
      .expect("reopen replica from disk");

  // Alice comes back online and syncs ONLY with the restarted replica -> gets Bob's reply!
  let alice_ep2 = SpacesEndpoint::bind(
    alice_dir.path().join("identity/spaces-endpoint.key"),
    Discovery::Local,
    alice_manager.clone(),
  )
  .await
  .expect("rebind alice");
  alice_ep2
    .sync_peer(space, replica_restarted.addr(), &default_allowance())
    .await
    .expect("alice sync with restarted replica");
  {
    let entry = alice_manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(
      g.store.read(&p_bob).unwrap(),
      Some(Reading::Here(_))
    ));
  }

  alice_ep2.shutdown().await;
  replica_restarted.shutdown().await;
}

#[tokio::test]
async fn compute_only_machine_is_refused_content_sync_on_space_protocol() {
  let alice = TestNode::new().await;
  let gpu_box = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let compute_only = stitch_space::MemberKind::Node {
    storage: false,
    compute: true,
  };
  let approver: JoinApprover = Arc::new(move |cand: JoinCandidate| {
    Box::pin(async move {
      assert_eq!(cand.kind, compute_only);
      assert!(!cand.reads_existing_history);
      JoinDecision::Admit { can_act: false }
    })
  });
  let ticket = stitch_space_net::create_invite_for_kind(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    compute_only,
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approver,
  )
  .unwrap();

  let (_, gpu_id, _) = gpu_box
    .join_by_ticket(&ticket.to_string(), "gpu-worker")
    .await;
  {
    let entry = alice.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert_eq!(g.store.view().roster.members[&gpu_id].kind, compute_only);
  }

  // Compute-only node MUST be refused content sync on `stitch/space/1`.
  assert!(
    gpu_box
      .ep
      .connect_space(space, alice.ep.addr())
      .await
      .is_err()
  );

  alice.ep.shutdown().await;
  gpu_box.ep.shutdown().await;
}

#[tokio::test]
async fn daily_allowance_persists_spend_across_multiple_syncs() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, alice_id, _) = alice.create_space("Alice");
  let ticket = create_invite(
    &alice.manager,
    space,
    "Quota".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  bob.join_by_ticket(&ticket.to_string(), "Bob").await;

  // Give Bob a tight 2,500-byte/day allowance for new payloads.
  bob.manager.set_daily_bytes(space, 2_500);

  // Post #1 (~1,800 bytes): fits in today's 2,500-byte allowance.
  let p1 = alice.publish_post(&space, None, &"A".repeat(1_800), vec![]);
  let r1 = bob
    .ep
    .sync_peer_tracked(space, alice.ep.addr())
    .await
    .expect("sync 1");
  assert_eq!(r1.payloads_in, 1);
  assert!(r1.complete);

  // Post #2 (~1,800 bytes): only ~700 bytes remain today, so sync 2 MUST NOT fetch it!
  let p2 = alice.publish_post(&space, None, &"B".repeat(1_800), vec![]);
  let r2 = bob
    .ep
    .sync_peer_tracked(space, alice.ep.addr())
    .await
    .expect("sync 2");
  assert_eq!(r2.payloads_in, 0);
  assert!(!r2.complete);
  assert!(r2.limit_hits > 0);
  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(g.store.read(&p1).unwrap(), Some(Reading::Here(_))));
    assert!(matches!(
      g.store.read(&p2).unwrap(),
      Some(Reading::NotFetched)
    ));
  }

  // After a day passes, allowance accrues and sync 3 fetches Post #2 cleanly!
  bob
    .manager
    .rewind_allowance_for_test(&space, alice_id, Duration::from_secs(86_400));
  let r3 = bob
    .ep
    .sync_peer_tracked(space, alice.ep.addr())
    .await
    .expect("sync 3");
  assert_eq!(r3.payloads_in, 1);
  assert!(r3.complete);

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn outbound_connections_do_not_accumulate_and_live_connections_reuse() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let ticket = create_invite(
    &alice.manager,
    space,
    "Pool".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  bob.join_by_ticket(&ticket.to_string(), "Bob").await;

  for _ in 0..5 {
    let rep = bob
      .ep
      .sync_peer_tracked(space, alice.ep.addr())
      .await
      .expect("sync");
    assert!(rep.complete);
    assert_eq!(bob.manager.active_connection_count(&space), 0);
  }

  // Connecting twice while live reuses the same authenticated connection.
  let (c1, _) = bob.ep.connect_space(space, alice.ep.addr()).await.unwrap();
  let (c2, _) = bob.ep.connect_space(space, alice.ep.addr()).await.unwrap();
  assert_eq!(c1.stable_id(), c2.stable_id());
  assert_eq!(bob.manager.active_connection_count(&space), 1);
  c1.close(0u32.into(), b"done");
  assert_eq!(bob.manager.active_connection_count(&space), 0);

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn replica_open_refuses_missing_key_and_ignores_partial_join() {
  let alice = TestNode::new().await;
  let replica_dir = TempDir::new().expect("replica tempdir");
  let replica = stitch_space_net::SpaceReplica::open(replica_dir.path(), Discovery::Local)
    .await
    .expect("open empty replica");

  let (space, _, _) = alice.create_space("Alice");
  let storage_kind = stitch_space::MemberKind::Node {
    storage: true,
    compute: false,
  };
  let ticket = stitch_space_net::create_invite_for_kind(
    &alice.manager,
    space,
    "Crash".into(),
    "Alice".into(),
    storage_kind,
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    Arc::new(|_| Box::pin(async { JoinDecision::Admit { can_act: false } })),
  )
  .unwrap();
  replica
    .join_space(&ticket, "storage-1".into())
    .await
    .expect("replica join");
  replica.shutdown().await;

  // Create an uncommitted partial join directory (no replica.postcard):
  // open() must ignore it cleanly.
  std::fs::create_dir_all(replica_dir.path().join("spaces/partial-interrupted")).unwrap();
  let reopened = stitch_space_net::SpaceReplica::open(replica_dir.path(), Discovery::Local)
    .await
    .expect("open ignores partial join");
  assert!(reopened.manager().space_entry(&space).is_ok());
  reopened.shutdown().await;

  // Delete member.key of the committed space: open() MUST fail loudly instead
  // of silently generating a mismatched key!
  std::fs::remove_file(
    replica_dir
      .path()
      .join(format!("identity/spaces/{space}/member.key")),
  )
  .unwrap();
  let err = stitch_space_net::SpaceReplica::open(replica_dir.path(), Discovery::Local)
    .await
    .err()
    .expect("missing key must fail open()");
  assert!(err.to_string().contains("missing replica key"));

  alice.ep.shutdown().await;
}

#[tokio::test]
async fn known_member_fast_path_unaffected_when_unauth_eval_budget_is_exhausted() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let ticket = create_invite(
    &alice.manager,
    space,
    "Resilient".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  bob.join_by_ticket(&ticket.to_string(), "Bob").await;

  // Exhaust Alice's entire global unauthenticated evaluation budget (60/min)
  // as an attacker spamming junk connections with random endpoints would do!
  for _ in 0..stitch_space_net::auth::MAX_UNAUTH_EVALS_PER_MIN + 10 {
    alice.manager.auth_guard.take_unauth_eval_budget();
  }
  assert!(!alice.manager.auth_guard.take_unauth_eval_budget());

  // Known member Bob MUST STILL authenticate and sync immediately via fast path!
  let p = alice.publish_post(&space, None, "Still reachable under unauth flood", vec![]);
  let rep = bob
    .ep
    .sync_peer_tracked(space, alice.ep.addr())
    .await
    .expect("known member fast path must bypass exhausted unauth budget");
  assert!(rep.complete);
  assert_eq!(rep.payloads_in, 1);
  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert!(matches!(g.store.read(&p).unwrap(), Some(Reading::Here(_))));
  }

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn single_invite_raises_at_most_one_concurrent_approval_prompt() {
  let alice = TestNode::new().await;
  let bob1 = TestNode::new().await;
  let bob2 = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let prompt_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
  let prompt_count_c = prompt_count.clone();
  let gate = Arc::new(tokio::sync::Notify::new());
  let gate_c = gate.clone();
  let entered = Arc::new(tokio::sync::Notify::new());
  let entered_c = entered.clone();

  let slow_approver: JoinApprover = Arc::new(move |_cand| {
    let count = prompt_count_c.clone();
    let gate = gate_c.clone();
    let entered = entered_c.clone();
    Box::pin(async move {
      count.fetch_add(1, Ordering::SeqCst);
      entered.notify_one();
      gate.notified().await;
      JoinDecision::Admit { can_act: false }
    })
  });

  let ticket = create_invite(
    &alice.manager,
    space,
    "OnePrompt".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    slow_approver,
  )
  .unwrap();

  let t1 = ticket.clone();
  let j1 = tokio::spawn(async move { bob1.ep.join(&t1, "Bob1".into()).await.is_ok() });

  // Wait until Bob1 is actively sitting inside the approval prompt.
  entered.notified().await;

  // Bob2 tries to use the exact same invite while Bob1's prompt is open ->
  // must be refused immediately with an in-progress reason without triggering a second prompt!
  let err_in_flight = bob2
    .ep
    .join(&ticket, "Bob2".into())
    .await
    .err()
    .expect("in-flight invite must refuse second joiner");
  assert!(
    err_in_flight.to_string().contains("already in progress"),
    "expected in-progress refusal, got: {err_in_flight}"
  );
  assert_eq!(prompt_count.load(Ordering::SeqCst), 1);

  // Release Bob1's approval prompt; Bob1 succeeds cleanly.
  gate.notify_one();
  assert!(j1.await.unwrap());
  assert_eq!(prompt_count.load(Ordering::SeqCst), 1);

  alice.ep.shutdown().await;
  bob2.ep.shutdown().await;
}

#[tokio::test]
async fn kept_connection_sync_reuses_quic_and_recovers_after_peer_close() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;

  let (space, _, _) = alice.create_space("Alice");
  let ticket = create_invite(
    &alice.manager,
    space,
    "Live".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  bob.join_by_ticket(&ticket.to_string(), "Bob").await;

  // First sync opens and keeps one authenticated connection.
  let p1 = alice.publish_post(&space, None, "First live message", vec![]);
  let r1 = bob
    .ep
    .sync_peer_kept(space, alice.ep.addr())
    .await
    .expect("kept sync 1");
  assert!(r1.complete);
  assert_eq!(r1.payloads_in, 1);
  assert_eq!(bob.manager.active_connection_count(&space), 1);

  // Second sync reuses the exact same QUIC connection (1 RTT, no new handshake).
  let (c_before, _) = bob.ep.connect_space(space, alice.ep.addr()).await.unwrap();
  let p2 = alice.publish_post(&space, None, "Second live message", vec![]);
  let r2 = bob
    .ep
    .sync_peer_kept(space, alice.ep.addr())
    .await
    .expect("kept sync 2");
  assert!(r2.complete);
  assert_eq!(r2.payloads_in, 1);
  let (c_after, _) = bob.ep.connect_space(space, alice.ep.addr()).await.unwrap();
  assert_eq!(c_before.stable_id(), c_after.stable_id());

  // Simulate the remote peer dropping all connections; next kept sync recovers
  // transparently with a fresh dial!
  alice.manager.close_all_connections();
  let p3 = alice.publish_post(&space, None, "After drop", vec![]);
  let r3 = bob
    .ep
    .sync_peer_kept(space, alice.ep.addr())
    .await
    .expect("kept sync 3 recovers");
  assert!(r3.complete);
  assert_eq!(r3.payloads_in, 1);

  {
    let entry = bob.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    for h in [p1, p2, p3] {
      assert!(matches!(g.store.read(&h).unwrap(), Some(Reading::Here(_))));
    }
  }

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn cancelled_join_releases_invite_drops_pending_prompt_and_allows_retry() {
  use std::sync::atomic::AtomicUsize;
  use tokio::sync::Notify;

  struct DropGuard(Arc<Notify>);
  impl Drop for DropGuard {
    fn drop(&mut self) {
      self.0.notify_one();
    }
  }

  let alice = TestNode::new().await;
  let bob = TestNode::new().await;
  let (space, _, _) = alice.create_space("Alice");

  let prompt_entered = Arc::new(Notify::new());
  let prompt_dropped = Arc::new(Notify::new());
  let allow_admit = Arc::new(AtomicBool::new(false));
  let prompt_count = Arc::new(AtomicUsize::new(0));

  let pe = prompt_entered.clone();
  let pd = prompt_dropped.clone();
  let aa = allow_admit.clone();
  let pc = prompt_count.clone();
  let approver: JoinApprover = Arc::new(move |_cand: JoinCandidate| {
    let pe = pe.clone();
    let pd = pd.clone();
    let aa = aa.clone();
    let pc = pc.clone();
    Box::pin(async move {
      let _guard = DropGuard(pd);
      pc.fetch_add(1, Ordering::SeqCst);
      pe.notify_one();
      if aa.load(Ordering::SeqCst) {
        return JoinDecision::Admit { can_act: false };
      }
      // Stay pending until the joiner cancels (must be dropped by conn.closed() / send.stopped()).
      std::future::pending::<JoinDecision>().await
    })
  });

  let ticket = create_invite(
    &alice.manager,
    space,
    "Trial".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    approver,
  )
  .unwrap();

  // Attempt 1: Bob connects and reaches Alice's approval prompt, then cancels by dropping the join.
  {
    let join_fut = bob.ep.join(&ticket, "Bob".into());
    tokio::select! {
      res = join_fut => panic!(
        "first join should stay pending until approved, got err={:?}",
        res.err()
      ),
      wait = tokio::time::timeout(Duration::from_secs(10), prompt_entered.notified()) => {
        wait.expect("first join should reach approval prompt");
      }
    }
  }
  assert_eq!(prompt_count.load(Ordering::SeqCst), 1);

  // Alice's pending prompt must be dropped promptly and no phantom member admitted.
  tokio::time::timeout(Duration::from_secs(5), prompt_dropped.notified())
    .await
    .expect("cancelled join must drop pending approval prompt promptly");
  {
    let entry = alice.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert_eq!(
      g.store.roster().members.len(),
      1,
      "cancelled join must not admit anyone"
    );
  }

  // Attempt 2: Bob immediately retries the exact same ticket; Alice approves cleanly.
  allow_admit.store(true, Ordering::SeqCst);
  let joined = bob
    .ep
    .join(&ticket, "Bob".into())
    .await
    .expect("same ticket must remain usable after cancelled join");
  assert_eq!(joined.space, space);
  assert_eq!(prompt_count.load(Ordering::SeqCst), 2);
  {
    let entry = alice.manager.space_entry(&space).unwrap();
    let g = entry.lock().unwrap();
    assert_eq!(g.store.roster().members.len(), 2);
  }

  // Attempt 3: Once consumed, retrying the real ticket reports "already used".
  let err_used = bob
    .ep
    .join(&ticket, "BobAgain".into())
    .await
    .err()
    .expect("used invite must be refused");
  assert!(
    err_used.to_string().contains("already used"),
    "expected 'already used', got: {err_used}"
  );

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
}

#[tokio::test]
async fn invite_refusal_reasons_for_declined_expired_and_opaque_for_forged() {
  let alice = TestNode::new().await;
  let bob = TestNode::new().await;
  let stranger = TestNode::new().await;
  let (space, _, _) = alice.create_space("Alice");

  // 1. Declined invitation: real secret holder sees "declined"; forged secret stays opaque.
  let deny_approver: JoinApprover =
    Arc::new(|_cand: JoinCandidate| Box::pin(async { JoinDecision::Deny }));
  let t_deny = create_invite(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    DEFAULT_INVITE_TTL,
    deny_approver,
  )
  .unwrap();
  let err_first = bob
    .ep
    .join(&t_deny, "Bob".into())
    .await
    .err()
    .expect("denied join must fail");
  assert!(
    err_first.to_string().contains("denied"),
    "expected denial on first try, got: {err_first}"
  );
  let err_retry_denied = bob
    .ep
    .join(&t_deny, "Bob".into())
    .await
    .err()
    .expect("declined invite retry must fail");
  assert!(
    err_retry_denied.to_string().contains("declined"),
    "expected 'declined' on retry with real secret, got: {err_retry_denied}"
  );

  // 2. Expired invitation: real secret holder sees "invitation expired"; forged secret stays opaque.
  let t_exp = create_invite(
    &alice.manager,
    space,
    "Team".into(),
    "Alice".into(),
    vec![alice.ep.endpoint_hint()],
    Duration::from_millis(60),
    approve_all(false, Arc::new(AtomicBool::new(false))),
  )
  .unwrap();
  tokio::time::sleep(Duration::from_millis(120)).await;
  let err_expired = bob
    .ep
    .join(&t_exp, "Bob".into())
    .await
    .err()
    .expect("expired invite must fail");
  assert!(
    err_expired.to_string().contains("invitation expired"),
    "expected 'invitation expired', got: {err_expired}"
  );

  // 3. Forged secret against the same space stays strictly opaque ("invalid or expired invitation").
  let mut forged = t_exp.clone();
  forged.secret = [0x55; 32];
  let err_forged = stranger
    .ep
    .join(&forged, "Mallory".into())
    .await
    .err()
    .expect("forged secret must fail");
  assert!(
    err_forged
      .to_string()
      .contains("invalid or expired invitation"),
    "forged secret must remain opaque, got: {err_forged}"
  );

  alice.ep.shutdown().await;
  bob.ep.shutdown().await;
  stranger.ep.shutdown().await;
}
