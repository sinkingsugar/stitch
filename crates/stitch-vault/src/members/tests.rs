//! The membership state machine (docs/vault-protocol.md, "The state machine"), one
//! test per row or rule, plus the review findings carried over from v3.
use super::*;

fn state(v: &str, log: &[Statement]) -> Membership {
  let (m, refused) = Membership::verify(v, log);
  assert_eq!(refused, None, "the log verifies");
  m
}
fn refused(v: &str, log: &[Statement], extra: Statement) -> String {
  let mut l = log.to_vec();
  l.push(extra);
  Membership::verify(v, &l).1.expect("refused")
}
fn resign(s: &mut Statement, by: &Signer) -> Result<()> {
  s.signature = by.sign(&s.signing_bytes()?)?;
  Ok(())
}
fn device_ring(log: &[Statement], who: &Device, v: &str) -> Result<Keyring> {
  keyring(
    log,
    &Credential::Device {
      device: who,
      vault: v,
    },
  )
  .map(|r| r.0)
}
fn kit_ring(log: &[Statement], kit: &Kit) -> Result<Keyring> {
  keyring(log, &Credential::Kit(kit)).map(|r| r.0)
}
fn add(m: &Membership, by: &Signer, ring: &Keyring, d: &Device, role: Role) -> Result<Statement> {
  m.add(by, ring, &d.public(), &d.seal_public(), role)
}
/// A vault: the kit, its genesis, an admin added by the kit, and `writers` writers.
struct Vault {
  kit: Kit,
  v: String,
  log: Vec<Statement>,
  ring: Keyring,
  admin: Device,
}
fn vault(writers: &[&Device]) -> Result<Vault> {
  let kit = Kit::generate()?;
  let (genesis, ring) = Membership::genesis(&kit)?;
  let v = kit.vault().to_string();
  let mut log = vec![genesis];
  let admin = Device::generate()?;
  log.push(add(
    &state(&v, &log),
    &Signer::Kit(&kit),
    &ring,
    &admin,
    Role::Admin,
  )?);
  for w in writers {
    log.push(add(
      &state(&v, &log),
      &Signer::Device(&admin),
      &ring,
      w,
      Role::Writer,
    )?);
  }
  Ok(Vault {
    kit,
    v,
    log,
    ring,
    admin,
  })
}

#[test]
fn kit_text_round_trips_and_checks() -> Result<()> {
  let kit = Kit::generate()?;
  assert!(kit.is_genesis());
  assert_eq!(kit.text().len(), 150);
  assert!(kit.text().starts_with("sv4:"));
  let again = Kit::parse(&kit.text())?;
  assert_eq!(again.anchor_public(), kit.anchor_public());
  assert_eq!(again.vault(), kit.vault());
  assert_eq!(vault_of(&kit.anchor_public())?, kit.vault());
  let mut bad = kit.text().to_string();
  bad.replace_range(70..71, if &bad[70..71] == "0" { "1" } else { "0" });
  assert!(Kit::parse(&bad).is_err());
  let replacement = Kit::replacement(kit.vault())?;
  let parsed = Kit::parse(&replacement.text())?;
  assert_eq!(parsed.vault(), kit.vault());
  assert!(!parsed.is_genesis());
  assert!(Membership::genesis(&replacement).is_err());
  let d = Device::generate()?;
  let back = Device::from_secret_text(&d.secret_text())?;
  assert_eq!((back.id(), back.seal_public()), (d.id(), d.seal_public()));
  let mut text = d.secret_text().to_string();
  text.replace_range(10..11, if &text[10..11] == "a" { "b" } else { "a" });
  assert!(Device::from_secret_text(&text).is_err());
  Ok(())
}

#[test]
fn genesis_needs_the_dual_anchor_the_vault_id_names() -> Result<()> {
  let kit = Kit::generate()?;
  let v = kit.vault().to_string();
  let (genesis, _) = Membership::genesis(&kit)?;
  state(&v, std::slice::from_ref(&genesis));
  // Another anchor's genesis under this vault ID: refused.
  let other = Kit::generate()?;
  let (mut fake, _) = Membership::genesis(&other)?;
  fake.vault = v.clone();
  resign(&mut fake, &Signer::Kit(&other))?;
  let (m, why) = Membership::verify(&v, &[fake]);
  assert_eq!(m.seq, 0);
  assert!(why.is_some());
  // The real anchor's public key with only one valid half: refused. Ed25519 of the
  // real anchor, ML-DSA of another key (a break of one algorithm is not enough).
  let mut half = genesis.clone();
  let real = unb64(&genesis.signature, SIGNATURE)?;
  let text = genesis.signing_bytes()?;
  let foreign = unb64(&other.sign_keys().sign(&text)?, SIGNATURE)?;
  half.signature = b64(&[&real[..64], &foreign[64..]].concat());
  assert!(Membership::verify(&v, &[half.clone()]).1.is_some());
  half.signature = b64(&[&foreign[..64], &real[64..]].concat());
  assert!(Membership::verify(&v, &[half.clone()]).1.is_some());
  half.signature = b64(&real[..64]);
  assert!(Membership::verify(&v, &[half]).1.is_some(), "Ed25519 only");
  Ok(())
}

#[test]
fn only_the_anchor_or_admins_sign_and_admins_wait() -> Result<()> {
  let w = Device::generate()?;
  let Vault {
    kit,
    v,
    mut log,
    ring,
    admin,
  } = vault(&[&w])?;
  let st = |log: &[Statement]| state(&v, log);
  // An ordinary writer cannot sign membership.
  let forged = add(
    &st(&log),
    &Signer::Device(&w),
    &ring,
    &Device::generate()?,
    Role::Admin,
  )?;
  assert!(refused(&v, &log, forged).contains("not the anchor or an admin"));
  // An admin device alone: a writer at once, an admin only at its time.
  let c = Device::generate()?;
  log.push(add(
    &st(&log),
    &Signer::Device(&admin),
    &ring,
    &c,
    Role::Admin,
  )?);
  let now = st(&log);
  assert_eq!(now.devices[&c.id()].role, "writer");
  assert!(!now.admin_ok(&c.id()));
  let later = now_ms() + DELAY_MS + 1000;
  assert!(Membership::verify_at(&v, &log, later).0.admin_ok(&c.id()));
  // The same key cannot be introduced twice (nor the anchor's as a device).
  let again = add(&st(&log), &Signer::Device(&admin), &ring, &c, Role::Reader)?;
  assert!(refused(&v, &log, again).contains("add"));
  let mut as_device = add(&st(&log), &Signer::Kit(&kit), &ring, &w, Role::Reader)?;
  as_device.device = kit.anchor_id();
  as_device.public = kit.anchor_public();
  as_device.envelopes[0].to = kit.anchor_id();
  resign(&mut as_device, &Signer::Kit(&kit))?;
  assert!(refused(&v, &log, as_device).contains("introduced key"));
  // A device ID that is not its key's hash: refused.
  let mut lying = add(
    &st(&log),
    &Signer::Kit(&kit),
    &ring,
    &Device::generate()?,
    Role::Reader,
  )?;
  lying.public = Device::generate()?.public();
  resign(&mut lying, &Signer::Kit(&kit))?;
  assert!(refused(&v, &log, lying).contains("introduced key"));
  Ok(())
}

/// Row: `revoke` that applies at once rotates in the same statement.
#[test]
fn an_immediate_revocation_rotates_atomically() -> Result<()> {
  let (w, lost) = (Device::generate()?, Device::generate()?);
  let Vault {
    kit,
    v,
    mut log,
    mut ring,
    admin,
  } = vault(&[&w, &lost])?;
  let sa = Signer::Device(&admin);
  // Without the rotation: refused.
  let mut spare = device_ring(&log, &admin, &v)?;
  let mut bare = st_revoke(&v, &log, &sa, &mut spare, &lost)?;
  bare.epoch -= 1;
  bare.commitment.clear();
  bare.link.clear();
  bare.envelopes.clear();
  resign(&mut bare, &sa)?;
  assert!(refused(&v, &log, bare).contains("with a rotation"));
  // A rotation that also seals to the revoked device: refused.
  let leaky = {
    let m = state(&v, &log);
    let holders = m.holders();
    let mut s = m.next(&sa, Action::Revoke, |s| {
      s.device = lost.id();
      m.payload(s, &mut device_ring(&log, &admin, &v)?, &holders)
    })?;
    resign(&mut s, &sa)?;
    s
  };
  assert!(refused(&v, &log, leaky).contains("rotation"));
  // The builder: revoked and epoch 2 at the same seq.
  log.push(st_revoke(&v, &log, &sa, &mut ring, &lost)?);
  let m = state(&v, &log);
  let seq = m.seq;
  assert_eq!((m.epoch, m.rotation_due), (2, false));
  assert_eq!(m.devices[&lost.id()].through, Some(0));
  let snap = m.snapshot(seq).unwrap();
  assert_eq!((snap.epoch, snap.rotation_due), (2, false));
  assert_eq!(m.snapshot(seq - 1).unwrap().epoch, 1);
  assert!(m.writer_at(&lost.id(), seq - 1) && !m.writer_at(&lost.id(), seq));
  assert_eq!(device_ring(&log, &lost, &v)?.epochs(), vec![1]);
  assert_eq!(device_ring(&log, &w, &v)?.epochs(), vec![1, 2]);
  assert_eq!(kit_ring(&log, &kit)?.epochs(), vec![1, 2]);
  assert_eq!(
    device_ring(&log, &w, &v)?.get(2)?.root_bytes(),
    ring.get(2)?.root_bytes()
  );
  // Epoch 2 content is unreadable with epoch 1's key.
  let k2 = ring.get(2)?;
  let id = k2.chunk_id(b"after rotation")?;
  let sealed = k2.seal_chunk(&id, b"after rotation")?;
  assert!(ring.get(1)?.open_chunk(2, &id, &sealed).is_err());
  Ok(())
}
fn st_revoke(
  v: &str,
  log: &[Statement],
  by: &Signer,
  ring: &mut Keyring,
  d: &Device,
) -> Result<Statement> {
  state(v, log).revoke(by, None, ring, &d.id(), 0)
}

/// Rows: `freeze` with or without a payload; `epoch` clears `rotation_due`.
#[test]
fn a_freeze_without_rotation_blocks_writes_until_one() -> Result<()> {
  let (w, x) = (Device::generate()?, Device::generate()?);
  let Vault {
    v,
    mut log,
    mut ring,
    admin,
    ..
  } = vault(&[&w, &x])?;
  let sa = Signer::Device(&admin);
  log.push(state(&v, &log).freeze(&sa, &x.id(), 0)?);
  let m = state(&v, &log);
  assert!(m.rotation_due && m.epoch == 1);
  assert!(m.snapshot(m.seq).unwrap().rotation_due);
  // Adding a device meanwhile is allowed (it gets the current root); writes are not.
  let late = Device::generate()?;
  log.push(add(&m, &sa, &ring, &late, Role::Writer)?);
  assert!(state(&v, &log).rotation_due);
  // An epoch statement without a payload is refused; with one, the flag clears.
  let mut empty_epoch = state(&v, &log).rotate(&sa, &mut device_ring(&log, &admin, &v)?)?;
  empty_epoch.epoch -= 1;
  empty_epoch.commitment.clear();
  empty_epoch.link.clear();
  empty_epoch.envelopes.clear();
  resign(&mut empty_epoch, &sa)?;
  assert!(refused(&v, &log, empty_epoch).contains("no rotation payload"));
  log.push(state(&v, &log).rotate(&sa, &mut ring)?);
  let m = state(&v, &log);
  assert_eq!((m.epoch, m.rotation_due), (2, false));
  assert_eq!(
    device_ring(&log, &x, &v)?.epochs(),
    vec![1],
    "frozen: left out"
  );
  assert_eq!(device_ring(&log, &late, &v)?.epochs(), vec![1, 2]);
  // Unfreezing seals it the current root; the links give it the rest.
  log.push(state(&v, &log).unfreeze(&sa, &ring, &x.id())?);
  assert_eq!(device_ring(&log, &x, &v)?.epochs(), vec![1, 2]);
  // Freeze with a payload: atomic, no flag.
  log.push(state(&v, &log).freeze_rotating(&sa, &mut ring, &w.id(), 0)?);
  let m = state(&v, &log);
  assert_eq!((m.epoch, m.rotation_due), (3, false));
  assert_eq!(device_ring(&log, &w, &v)?.epochs(), vec![1, 2]);
  // A frozen device that no longer holds the current epoch is revoked without one.
  log.push(state(&v, &log).revoke(&sa, None, &mut ring, &w.id(), 0)?);
  let m = state(&v, &log);
  assert_eq!((m.epoch, m.rotation_due), (3, false));
  assert!(log.last().unwrap().commitment.is_empty());
  Ok(())
}

/// Row: a delayed admin revocation taking effect.
#[test]
fn a_delayed_revocation_sets_rotation_due_if_the_admin_still_holds() -> Result<()> {
  let Vault {
    kit,
    v,
    mut log,
    mut ring,
    admin,
  } = vault(&[])?;
  let sa = Signer::Device(&admin);
  let sk = Signer::Kit(&kit);
  let [b, c] = std::array::from_fn(|_| Device::generate().unwrap());
  log.push(add(&state(&v, &log), &sk, &ring, &b, Role::Admin)?);
  log.push(add(&state(&v, &log), &sk, &ring, &c, Role::Admin)?);
  let later = || now_ms() + DELAY_MS + 1000;
  // b: revoked with a delay, never frozen: it holds the current epoch when it takes
  // effect.
  log.push(state(&v, &log).revoke(&sa, None, &mut ring, &b.id(), 0)?);
  assert!(
    log.last().unwrap().commitment.is_empty(),
    "a delayed one cannot rotate"
  );
  let m = state(&v, &log);
  assert!(!m.rotation_due && m.devices[&b.id()].through.is_none());
  let then = Membership::verify_at(&v, &log, later()).0;
  assert_eq!(then.devices[&b.id()].through, Some(0));
  assert!(then.rotation_due);
  // A delayed revocation carrying a rotation: refused.
  let mut rotating = state(&v, &log).rotate(&sa, &mut device_ring(&log, &admin, &v)?)?;
  rotating.action = Action::Revoke;
  rotating.device = c.id();
  resign(&mut rotating, &sa)?;
  assert!(refused(&v, &log, rotating).contains("cannot rotate"));
  // c: frozen with a rotation first (the client's flow): when its revocation takes
  // effect it holds nothing current, so no flag.
  log.push(state(&v, &log).cancel(&sa, state(&v, &log).pending[0].seq)?);
  log.push(state(&v, &log).freeze_rotating(&sa, &mut ring, &c.id(), 0)?);
  log.push(state(&v, &log).revoke(&sa, None, &mut ring, &c.id(), 0)?);
  let then = Membership::verify_at(&v, &log, later()).0;
  assert_eq!(then.devices[&c.id()].through, Some(0));
  assert!(!then.rotation_due);
  // Two admins under the two-admin setting: at once, with the rotation.
  log.push(state(&v, &log).settings(&sa, None, 30, true)?);
  let before = state(&v, &log).epoch;
  log.push(state(&v, &log).revoke(&sa, Some(&sk), &mut ring, &b.id(), 0)?);
  let m = state(&v, &log);
  assert_eq!((m.epoch, m.rotation_due), (before + 1, false));
  assert_eq!(m.devices[&b.id()].through, Some(0));
  Ok(())
}

/// Rows: `anchor` at once (rotates) and delayed (`rotation_due` when it takes effect).
#[test]
fn kit_replacement_rotates_or_sets_rotation_due() -> Result<()> {
  let Vault {
    kit,
    v,
    mut log,
    mut ring,
    admin,
  } = vault(&[])?;
  let sa = Signer::Device(&admin);
  // Delayed: the new kit gets the current root now; when it takes effect, the old kit
  // (which holds every root) leaves and writes stop until a rotation.
  let next = Kit::replacement(&v)?;
  log.push(state(&v, &log).replace_kit(&sa, None, &mut ring, &next)?);
  let now = state(&v, &log);
  assert_eq!(now.anchor, kit.anchor_id());
  assert!(!now.rotation_due);
  // Only one replacement at a time.
  let other = Kit::replacement(&v)?;
  let second = now.replace_kit(&sa, None, &mut device_ring(&log, &admin, &v)?, &other)?;
  assert!(refused(&v, &log, second).contains("one replacement"));
  // While it waits, rotations seal to the next kit too.
  log.push(state(&v, &log).rotate(&sa, &mut ring)?);
  assert!(
    log
      .last()
      .unwrap()
      .envelopes
      .iter()
      .any(|e| e.to == "nextkit")
  );
  assert_eq!(kit_ring(&log, &next)?.epochs(), vec![1, 2]);
  let later = now_ms() + DELAY_MS + 1000;
  let then = Membership::verify_at(&v, &log, later).0;
  assert_eq!(then.anchor, next.anchor_id());
  assert!(then.rotation_due);
  assert!(
    !then.admin_ok(&kit.anchor_id()),
    "the old anchor no longer signs"
  );
  // At once (two admins), with the rotation in the same statement.
  let b = Device::generate()?;
  log.push(add(
    &state(&v, &log),
    &Signer::Kit(&kit),
    &ring,
    &b,
    Role::Admin,
  )?);
  log.push(state(&v, &log).cancel(&sa, state(&v, &log).pending_anchor().unwrap().seq)?);
  log.push(state(&v, &log).settings(&sa, None, 30, true)?);
  let fresh = Kit::replacement(&v)?;
  let sb = Signer::Device(&b);
  let mut spare = device_ring(&log, &admin, &v)?;
  let mut bare = state(&v, &log).replace_kit(&sa, Some(&sb), &mut spare, &fresh)?;
  bare.epoch -= 1;
  bare.commitment.clear();
  bare.link.clear();
  bare.envelopes.retain(|e| e.to == "kit");
  bare.cosignature = sb.sign(&bare.signing_bytes()?)?;
  resign(&mut bare, &sa)?;
  assert!(refused(&v, &log, bare).contains("rotates"));
  log.push(state(&v, &log).replace_kit(&sa, Some(&sb), &mut ring, &fresh)?);
  let m = state(&v, &log);
  assert_eq!(
    (m.anchor.clone(), m.epoch, m.rotation_due),
    (fresh.anchor_id(), 3, false)
  );
  assert_eq!(kit_ring(&log, &fresh)?.epochs(), vec![1, 2, 3]);
  assert_eq!(
    kit_ring(&log, &kit)?.epochs(),
    vec![1, 2],
    "the old kit: nothing new"
  );
  Ok(())
}

/// Universal links: every holder of a root reads all earlier history.
#[test]
fn history_links_give_every_root_holder_all_earlier_epochs() -> Result<()> {
  let Vault {
    v,
    mut log,
    mut ring,
    admin,
    ..
  } = vault(&[])?;
  let sa = Signer::Device(&admin);
  for _ in 0..4 {
    log.push(state(&v, &log).rotate(&sa, &mut ring)?);
  }
  let newcomer = Device::generate()?;
  log.push(add(&state(&v, &log), &sa, &ring, &newcomer, Role::Reader)?);
  // The add envelope carries one root (epoch 5): the rest comes from the links.
  assert_eq!(log.last().unwrap().envelopes.len(), 1);
  let r = device_ring(&log, &newcomer, &v)?;
  assert_eq!(r.epochs(), vec![1, 2, 3, 4, 5]);
  for e in 1..=5 {
    assert_eq!(r.get(e)?.root_bytes(), ring.get(e)?.root_bytes());
  }
  // A link that lies: the walk stops there (and key_problems names it).
  let mut forged = log.clone();
  let s = forged
    .iter_mut()
    .find(|s| s.epoch == 3 && s.rotates())
    .unwrap();
  s.link = keys::seal_link(&v, 3, &ring.get(3)?.root_bytes(), &[7; 32])?;
  let seq = s.seq;
  resign(s, &sa)?;
  // Re-chain the statements after it (their `previous` changed).
  for i in seq as usize..forged.len() {
    forged[i].previous = forged[i - 1].hash()?;
    resign(&mut forged[i], &sa)?;
  }
  let r = device_ring(&forged, &newcomer, &v)?;
  assert_eq!(r.epochs(), vec![3, 4, 5]);
  assert_eq!(key_problems(&forged, &ring), vec![seq]);
  assert!(key_problems(&log, &ring).is_empty());
  Ok(())
}

/// Findings of the v3 review, kept: refused statements change nothing, roots are
/// committed, and garbled kit envelopes are noticed.
#[test]
fn refused_statements_change_nothing_and_roots_are_committed() -> Result<()> {
  let d = Device::generate()?;
  let Vault {
    kit,
    v,
    mut log,
    mut ring,
    admin: a,
  } = vault(&[&d])?;
  let sa = Signer::Device(&a);
  let x = Device::generate()?;
  log.push(add(&state(&v, &log), &sa, &ring, &x, Role::Admin)?);
  assert_eq!(state(&v, &log).devices[&x.id()].role, "writer");
  // A statement far in the future, by a stranger or by a real admin: refused, and the
  // pending promotion stays pending.
  let stranger = Device::generate()?;
  for by in [Signer::Device(&stranger), Signer::Device(&a)] {
    let mut junk = state(&v, &log).settings(&by, None, 30, false)?;
    junk.at = u64::MAX / 2;
    resign(&mut junk, &by)?;
    let mut forged = log.clone();
    forged.push(junk);
    let (m, why) = Membership::verify(&v, &forged);
    assert!(why.is_some());
    assert_eq!(m.devices[&x.id()].role, "writer");
    assert_eq!(m.pending.len(), 1);
  }
  // A cosignature without a cosigner, and a freeze carrying an anchor, are refused.
  let mut odd = state(&v, &log).delete(&sa, None)?;
  odd.cosignature = odd.signature.clone();
  assert!(odd.signing_bytes().is_err());
  let mut f = state(&v, &log).freeze(&sa, &d.id(), 0)?;
  f.anchor = "ab".repeat(32);
  resign(&mut f, &sa)?;
  assert!(
    Membership::verify(&v, &[log.clone(), vec![f]].concat())
      .1
      .is_some()
  );
  // A rotation whose commitment does not match the root it seals: nobody takes it.
  let mut lying = state(&v, &log).rotate(&sa, &mut device_ring(&log, &a, &v)?)?;
  lying.commitment = "cd".repeat(32);
  resign(&mut lying, &sa)?;
  let forged = [log.clone(), vec![lying]].concat();
  assert_eq!(device_ring(&forged, &d, &v)?.epochs(), vec![1]);
  // An honest rotation checks out; a garbled kit envelope is noticed by a device that
  // holds the roots.
  log.push(state(&v, &log).rotate(&sa, &mut ring)?);
  assert!(key_problems(&log, &device_ring(&log, &a, &v)?).is_empty());
  let mut garbled = log.clone();
  let last = garbled.last_mut().unwrap();
  let kit_env = last.envelopes.iter_mut().find(|e| e.to == "kit").unwrap();
  kit_env.sealed = seal_root(&v, "kit", last.seq, &kit.seal_public(), 2, &[3; 32])?;
  resign(last, &sa)?;
  let seq = last.seq;
  assert_eq!(
    key_problems(&garbled, &device_ring(&log, &a, &v)?),
    vec![seq]
  );
  // The kit opens nothing garbled: its keyring stops at epoch 1.
  assert_eq!(kit_ring(&garbled, &kit)?.epochs(), vec![1]);
  // The approvals setting applies at once even when the retention change waits.
  log.push(state(&v, &log).settings(&sa, None, 10, true)?);
  let m = state(&v, &log);
  assert_eq!((m.approvals, m.retention_days), (2, 30));
  Ok(())
}

#[test]
fn destructive_actions_wait_unless_two_admins_approve() -> Result<()> {
  let w = Device::generate()?;
  let Vault {
    kit,
    v,
    mut log,
    ring,
    admin: a,
  } = vault(&[&w])?;
  let b = Device::generate()?;
  log.push(add(
    &state(&v, &log),
    &Signer::Kit(&kit),
    &ring,
    &b,
    Role::Admin,
  )?);
  let (sa, sb) = (Signer::Device(&a), Signer::Device(&b));
  let at = |log: &[Statement], t: u64| Membership::verify_at(&v, log, t);
  let later = || now_ms() + DELAY_MS + 1000;
  // Shortening retention: pending until its time; lengthening is immediate.
  log.push(state(&v, &log).settings(&sa, None, 10, false)?);
  assert_eq!(
    (
      state(&v, &log).retention_days,
      state(&v, &log).pending.len()
    ),
    (30, 1)
  );
  assert_eq!(at(&log, later()).0.retention_days, 10);
  log.push(state(&v, &log).settings(&sa, None, 60, false)?);
  assert_eq!(state(&v, &log).retention_days, 60);
  // Delete: pending, then cancelled by the kit; it never applies.
  log.push(state(&v, &log).delete(&sa, None)?);
  let seq = state(&v, &log)
    .pending
    .iter()
    .find(|p| p.action == Action::Delete)
    .unwrap()
    .seq;
  log.push(state(&v, &log).cancel(&Signer::Kit(&kit), seq)?);
  assert!(!at(&log, later() + DELAY_MS).0.deleted);
  // A writer cannot schedule or cancel.
  let forged = state(&v, &log).delete(&Signer::Device(&w), None)?;
  assert!(refused(&v, &log, forged).contains("not the anchor or an admin"));
  // Co-signing changes nothing unless the vault requires two admins.
  let mut cosigned = log.clone();
  cosigned.push(state(&v, &log).delete(&sa, Some(&sb))?);
  assert!(!state(&v, &cosigned).deleted);
  log.push(state(&v, &log).settings(&sa, None, 60, true)?);
  let mut now = log.clone();
  now.push(state(&v, &log).delete(&sa, Some(&Signer::Kit(&kit)))?);
  assert!(state(&v, &now).deleted, "two admins (one the kit): at once");
  // A frozen admin cannot act; a kit freeze is lifted only by the kit.
  log.push(state(&v, &log).freeze(&Signer::Kit(&kit), &a.id(), 0)?);
  let by_a = state(&v, &log).delete(&sa, None)?;
  assert!(refused(&v, &log, by_a).contains("not the anchor or an admin"));
  let self_thaw = state(&v, &log).unfreeze(&sb, &ring, &a.id())?;
  assert!(refused(&v, &log, self_thaw).contains("unfreeze"));
  log.push(state(&v, &log).unfreeze(&Signer::Kit(&kit), &ring, &a.id())?);
  assert!(state(&v, &log).admin_ok(&a.id()));
  Ok(())
}

#[test]
fn statements_are_bounded_and_canonical() -> Result<()> {
  let Vault {
    v,
    log,
    ring,
    admin,
    ..
  } = vault(&[])?;
  let sa = Signer::Device(&admin);
  let mut s = add(
    &state(&v, &log),
    &sa,
    &ring,
    &Device::generate()?,
    Role::Writer,
  )?;
  s.envelopes[0].sealed.pop();
  assert!(s.signing_bytes().is_err(), "envelope length");
  let mut s = add(
    &state(&v, &log),
    &sa,
    &ring,
    &Device::generate()?,
    Role::Writer,
  )?;
  s.seal.push('A');
  assert!(s.signing_bytes().is_err(), "seal length");
  let mut s = add(
    &state(&v, &log),
    &sa,
    &ring,
    &Device::generate()?,
    Role::Writer,
  )?;
  s.envelopes[0].to = "someone".into();
  assert!(s.signing_bytes().is_err(), "recipient");
  // A sealing key with a low-order X25519 half is refused at admission.
  let d = Device::generate()?;
  let mut public = unb64(&d.seal_public(), SEAL_PUBLIC)?;
  public[SEAL_PUBLIC - 32..].copy_from_slice(&[0; 32]);
  let weak = state(&v, &log).add(&sa, &ring, &d.public(), &b64(&public), Role::Writer);
  assert!(weak.is_err(), "the builder refuses to seal to it");
  let mut s = add(&state(&v, &log), &sa, &ring, &d, Role::Writer)?;
  s.seal = b64(&public);
  resign(&mut s, &sa)?;
  assert!(refused(&v, &log, s).contains("sealing key"));
  Ok(())
}
