//! Protocol v4's write gate and recovery checks end to end, against an in-process
//! service (tests/support): writers paused between sealing, uploading and committing
//! while the membership changes, the client's own pre-seal refusal while a rotation is
//! due, hedged-signature retries, and recovery against a colluding service
//! (docs/vault-protocol.md, "Integration tests required before v4 lands").
mod support;

use std::path::PathBuf;
use stitch_vault::{
  Change, Client, Credential, Device, Error, Kind, Kit, Known, Manifest, Membership, Packer,
  RecoverOptions, Role, Signer, VERSION, keyring,
};
use tokio::io::AsyncWriteExt;

type R<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Fixture {
  svc: support::Service,
  kit: Kit,
  admin: Device,
  admin_client: Client,
  writers: Vec<(Device, Client, Known)>,
}
impl Fixture {
  fn vault(&self) -> &str {
    self.kit.vault()
  }
  async fn statements(&self) -> R<Vec<stitch_vault::Statement>> {
    Ok(self.admin_client.statements().await?)
  }
  /// Revoke writer `i` as the admin (at once, with the rotation).
  async fn revoke(&self, i: usize) -> R<()> {
    let id = self.writers[i].0.id();
    self
      .admin_client
      .revoke(&Signer::Device(&self.admin), None, self.vault(), &id, 0)
      .await?;
    Ok(())
  }
  async fn epoch(&self) -> R<(u32, bool)> {
    let m = Membership::verify(self.vault(), &self.statements().await?).0;
    Ok((m.epoch, m.rotation_due))
  }
  async fn recover(&self) -> R<stitch_vault::Recovered> {
    let staging = staging();
    let client = Client::signed(&self.svc.endpoint, self.vault(), self.kit.request_signer()?)?;
    let r = client
      .recover(
        &Credential::Kit(&self.kit),
        &RecoverOptions::default(),
        &staging,
      )
      .await?;
    Ok(r)
  }
}
fn staging() -> PathBuf {
  static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
  let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
  let p = std::env::temp_dir().join(format!("stitch-vault-v4-test-{}-{n}", std::process::id()));
  let _ = std::fs::remove_dir_all(&p);
  p
}
fn change(name: &str, text: &str) -> Vec<Change> {
  vec![(name.into(), Some((Kind::Record, text.as_bytes().to_vec())))]
}
/// A vault on a fresh service: genesis, an admin admitted by the kit, `n` writers.
async fn fixture(n: usize, collude: bool) -> R<Fixture> {
  let kit = Kit::generate()?;
  let svc = support::start(kit.vault()).await;
  svc.state.lock().unwrap().collude = collude;
  let boot = Client::signed(&svc.endpoint, kit.vault(), kit.request_signer()?)?;
  let (genesis, ring) = Membership::genesis(&kit)?;
  boot.post_statement(&genesis).await?;
  let admin = Device::generate()?;
  boot
    .propose(kit.vault(), |m| {
      m.add(
        &Signer::Kit(&kit),
        &ring,
        &admin.public(),
        &admin.seal_public(),
        Role::Admin,
      )
    })
    .await?;
  let admin_client = Client::signed(&svc.endpoint, kit.vault(), admin.request_signer()?)?;
  let mut writers = vec![];
  for _ in 0..n {
    let d = Device::generate()?;
    admin_client
      .propose(kit.vault(), |m| {
        m.add(
          &Signer::Device(&admin),
          &ring,
          &d.public(),
          &d.seal_public(),
          Role::Writer,
        )
      })
      .await?;
    let c = Client::signed(&svc.endpoint, kit.vault(), d.request_signer()?)?;
    writers.push((d, c, Known::new()));
  }
  Ok(Fixture {
    svc,
    kit,
    admin,
    admin_client,
    writers,
  })
}

/// 1. Planned removal while a writer is paused after sealing: its stale upload is
/// refused, it seals again under the new root, and nothing new lands under the old one.
#[tokio::test]
async fn a_writer_paused_after_sealing_reseals_after_a_removal() -> R<()> {
  let mut f = fixture(2, false).await?;
  let (w, c, known) = &mut f.writers[0];
  let view = c.write_view(w).await?;
  let prepared = c.prepare(&view, known, &change("note", "sealed before the removal"))?;
  assert_eq!(prepared.epoch, 1);
  f.revoke(1).await?;
  assert_eq!(
    f.epoch().await?,
    (2, false),
    "removal and the new root at once"
  );
  let (w, c, known) = &mut f.writers[0];
  assert!(matches!(c.upload(&prepared).await, Err(Error::Status(409))));
  drop(prepared);
  let (_, commit) = c
    .commit(w, known, &change("note", "after the removal"))
    .await?;
  assert_eq!(commit.epoch, 2);
  {
    let st = f.svc.state.lock().unwrap();
    assert!(st.commits.iter().all(|c| c.epoch == 2));
    assert!(
      st.objects.values().all(|(e, _)| *e == 2),
      "no epoch-1 pack indexed"
    );
  }
  // The removed device holds epoch 1 only: the new commit is unreadable to it.
  let log = f.statements().await?;
  let lost = &f.writers[1].0;
  let ring = keyring(
    &log,
    &Credential::Device {
      device: lost,
      vault: f.vault(),
    },
  )?
  .0;
  assert_eq!(ring.epochs(), vec![1]);
  let r = f.recover().await?;
  assert!(r.report().complete(), "{:?}", r.report());
  assert_eq!(r.read("note")?, b"after the removal");
  Ok(())
}

/// 2. Paused after uploading, before committing: the commit is refused, the chain
/// stays where it was, and the next commit goes through under the new epoch.
#[tokio::test]
async fn a_writer_paused_before_committing_is_refused_after_a_removal() -> R<()> {
  let mut f = fixture(2, false).await?;
  let (w, c, known) = &mut f.writers[0];
  let view = c.write_view(w).await?;
  let prepared = c.prepare(&view, known, &change("a", "uploaded before"))?;
  c.upload(&prepared).await?;
  f.revoke(1).await?;
  let (w, c, known) = &mut f.writers[0];
  let head = w.head().0;
  let refused = c.finish(w, known, prepared, &mut |_| Ok(())).await;
  assert!(matches!(refused, Err(Error::Status(409))));
  assert_eq!(
    w.head().0,
    head,
    "the chain continues from the previous head"
  );
  let (_, commit) = c.commit(w, known, &change("a", "committed after")).await?;
  assert_eq!((commit.epoch, commit.sequence), (2, 1));
  assert!(
    f.svc
      .state
      .lock()
      .unwrap()
      .commits
      .iter()
      .all(|c| c.epoch == 2)
  );
  Ok(())
}

/// 3. Paused mid-stream: the upload's body is still coming when the removal lands;
/// finishing it is refused and nothing is indexed.
#[tokio::test]
async fn an_upload_in_flight_is_refused_when_it_finishes() -> R<()> {
  let mut f = fixture(2, false).await?;
  let (w, c, known) = &mut f.writers[0];
  let view = c.write_view(w).await?;
  let prepared = c.prepare(&view, known, &change("big", &"x".repeat(1 << 20)))?;
  let pack = &prepared.packs[0];
  let path = format!(
    "/objects/{}?epoch={}",
    pack.reference.id, pack.reference.epoch
  );
  let digest = stitch_vault::sha256(&pack.bytes);
  let auth = w
    .request_signer()?
    .header(f.kit.vault(), "PUT", &path, &digest)?;
  let addr = f.svc.endpoint.trim_start_matches("http://").to_string();
  let mut stream = tokio::net::TcpStream::connect(&addr).await?;
  let head = format!(
    "PUT /v1/vaults/{}{path} HTTP/1.1\r\nhost: {addr}\r\nx-vault-auth: {auth}\r\nx-content-sha256: {digest}\r\ncontent-length: {}\r\n\r\n",
    f.kit.vault(),
    pack.bytes.len()
  );
  stream.write_all(head.as_bytes()).await?;
  let half = pack.bytes.len() / 2;
  stream.write_all(&pack.bytes[..half]).await?;
  stream.flush().await?;
  tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  f.revoke(1).await?;
  stream.write_all(&pack.bytes[half..]).await?;
  let mut reply = vec![];
  tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut reply).await?;
  let reply = String::from_utf8_lossy(&reply);
  assert!(reply.starts_with("HTTP/1.1 409"), "{reply}");
  assert!(f.svc.state.lock().unwrap().objects.is_empty());
  Ok(())
}

/// 4 and 8. An emergency freeze (no rotation): the writer's client refuses to seal
/// before any request, even when the service would accept everything; uploads and
/// commits are refused by an honest service; reads go on; a rotation lifts it.
#[tokio::test]
async fn rotation_due_blocks_sealing_client_side_even_with_a_colluding_service() -> R<()> {
  for collude in [false, true] {
    let mut f = fixture(2, collude).await?;
    let (w, c, known) = &mut f.writers[0];
    let view = c.write_view(w).await?;
    let early = c.prepare(&view, known, &change("x", "sealed before the freeze"))?;
    let lost = f.writers[1].0.id();
    f.admin_client
      .propose(f.vault(), |m| m.freeze(&Signer::Device(&f.admin), &lost, 0))
      .await?;
    assert_eq!(f.epoch().await?, (1, true));
    let puts = f.svc.state.lock().unwrap().puts;
    let (w, c, known) = &mut f.writers[0];
    let blocked = c.commit(w, known, &change("x", "during the freeze")).await;
    assert!(matches!(blocked, Err(Error::RotationDue)), "{blocked:?}");
    assert!(matches!(c.write_view(w).await, Err(Error::RotationDue)));
    assert_eq!(f.svc.state.lock().unwrap().puts, puts, "nothing was sent");
    if !collude {
      // The honest service refuses an upload sealed earlier, of any epoch.
      assert!(matches!(c.upload(&early).await, Err(Error::Status(423))));
    }
    assert!(!c.statements().await?.is_empty(), "reads go on");
    assert!(
      f.admin_client
        .rotate_if_due(&Signer::Device(&f.admin), f.vault())
        .await?
    );
    assert_eq!(f.epoch().await?, (2, false));
    let (w, c, known) = &mut f.writers[0];
    let (_, commit) = c
      .commit(w, known, &change("x", "after the rotation"))
      .await?;
    assert_eq!(commit.epoch, 2, "sealed under the new root, never the old");
  }
  Ok(())
}

/// 6. Retries: the originally signed bytes, and a re-signed copy of the same text
/// (another hedged ML-DSA half), are the same commit; another text at the same
/// sequence is a fork.
#[tokio::test]
async fn hedged_retries_are_the_same_commit_and_forks_are_refused() -> R<()> {
  let mut f = fixture(1, false).await?;
  let (w, c, known) = &mut f.writers[0];
  let (cursor, commit) = c.commit(w, known, &change("r", "once")).await?;
  assert_eq!(c.publish(&commit).await?, cursor, "the same bytes again");
  w.resume(commit.sequence - 1, &commit.previous)?;
  let again = w.commit(
    &commit.vault,
    &commit.manifest,
    commit.packs.clone(),
    commit.uses.clone(),
    commit.members,
    &commit.members_head,
  )?;
  assert_eq!(again.hash()?, commit.hash()?);
  assert_ne!(again.signature, commit.signature, "hedged");
  assert_eq!(
    c.publish(&again).await?,
    cursor,
    "re-signed: the same commit"
  );
  w.resume(commit.sequence - 1, &commit.previous)?;
  let fork = w.commit(
    &commit.vault,
    &"ab".repeat(32),
    commit.packs.clone(),
    vec![],
    commit.members,
    &commit.members_head,
  )?;
  assert!(matches!(c.publish(&fork).await, Err(Error::Status(409))));
  Ok(())
}

/// 7. Recovery against a colluding service that accepted what an honest one refuses:
/// an older epoch after a newer one, a commit made while a rotation was due, and one
/// whose epoch is not its membership state's are rejected; the rest is recovered.
#[tokio::test]
async fn recovery_rejects_what_a_colluding_service_accepted() -> R<()> {
  let mut f = fixture(3, true).await?;
  let vault = f.vault().to_string();
  // A view (and packs) at epoch 1, kept for later.
  let (w, c, known) = &mut f.writers[0];
  c.commit(w, known, &change("good1", "epoch 1")).await?;
  let stale_view = c.write_view(w).await?;
  let stale = c.prepare(
    &stale_view,
    known,
    &change("stale", "an epoch-1 write after epoch 2"),
  )?;
  f.revoke(2).await?;
  let (w, c, known) = &mut f.writers[0];
  c.commit(w, known, &change("good2", "epoch 2")).await?;
  // (a) The stale epoch-1 batch, committed after an epoch-2 commit: the colluding
  // service takes it.
  c.upload(&stale).await?;
  c.finish(w, known, stale, &mut |_| Ok(())).await?;
  // (b) A commit made against a rotation-due state (an emergency freeze), sealed by
  // hand since the client refuses to.
  let frozen = f.writers[1].0.id();
  f.admin_client
    .propose(&vault, |m| m.freeze(&Signer::Device(&f.admin), &frozen, 0))
    .await?;
  let (w, c, known) = &mut f.writers[0];
  let log = c.statements().await?;
  let (ring, m, _) = keyring(
    &log,
    &Credential::Device {
      device: w,
      vault: &vault,
    },
  )?;
  assert!(m.rotation_due);
  let mut seen = known.clone();
  let mut packer = Packer::new(ring.current()?, &mut seen);
  let item = packer.add(Kind::Record, b"while rotation was due")?;
  let (manifest, packs, uses) = packer.finish(&Manifest {
    version: VERSION,
    entries: vec![stitch_vault::Entry {
      name: "due".into(),
      item: Some(item),
    }],
  })?;
  for p in &packs {
    c.put_pack(p).await?;
  }
  let refs: Vec<_> = packs.iter().map(|p| p.reference.clone()).collect();
  let due = w.commit(&vault, &manifest, refs, uses.clone(), m.seq, &m.head)?;
  c.publish(&due).await?;
  // (c) A commit whose epoch is not its membership state's: epoch-2 packs, the
  // membership state of epoch 1.
  let early = m.snapshot(3).unwrap().head.clone();
  assert_eq!(m.snapshot(3).unwrap().epoch, 1);
  let refs: Vec<_> = packs.iter().map(|p| p.reference.clone()).collect();
  let mismatched = w.commit(&vault, &manifest, refs, uses, 3, &early)?;
  c.publish(&mismatched).await?;
  let r = f.recover().await?;
  let reasons: Vec<&str> = r
    .report()
    .rejected
    .iter()
    .map(|i| i.reason.as_str())
    .collect();
  assert!(
    reasons.contains(&"an older epoch after a newer one"),
    "{reasons:?}"
  );
  assert!(
    reasons.contains(&"made while a rotation was due"),
    "{reasons:?}"
  );
  // The chain broke at the rejected commits: the later ones are rejected too, whatever
  // else is wrong with them.
  assert_eq!(reasons.len(), 3, "{reasons:?}");
  assert_eq!(r.read("good1")?, b"epoch 1");
  assert_eq!(r.read("good2")?, b"epoch 2");
  assert!(r.read("stale").is_err() && r.read("due").is_err());
  Ok(())
}

/// The epoch-binding check on its own (a fresh chain, so no earlier break hides it).
#[tokio::test]
async fn recovery_rejects_a_commit_whose_epoch_is_not_its_membership_states() -> R<()> {
  let mut f = fixture(2, true).await?;
  let vault = f.vault().to_string();
  let early_head = Membership::verify(&vault, &f.statements().await?).0;
  f.revoke(1).await?;
  let (w, c, known) = &mut f.writers[0];
  let view = c.write_view(w).await?;
  let prepared = c.prepare(&view, known, &change("m", "epoch 2 under an epoch-1 state"))?;
  c.upload(&prepared).await?;
  let refs: Vec<_> = prepared.packs.iter().map(|p| p.reference.clone()).collect();
  let bad = w.commit(
    &vault,
    &prepared.manifest,
    refs,
    prepared.uses.clone(),
    early_head.seq,
    &early_head.head,
  )?;
  c.publish(&bad).await?;
  let r = f.recover().await?;
  let reasons: Vec<&str> = r
    .report()
    .rejected
    .iter()
    .map(|i| i.reason.as_str())
    .collect();
  assert_eq!(reasons, vec!["epoch is not its membership state's"]);
  Ok(())
}
