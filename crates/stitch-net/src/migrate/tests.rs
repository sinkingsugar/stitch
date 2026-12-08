//! `stitch/migrate/2` on scratch nodes over real iroh connections on
//! localhost (design §2.6, *Zero-touch migration*): an already-paired v1
//! fleet moves to v2 in place, the seed and the desktops live, a phone
//! offline during it later; a phone suspended mid-migration at both
//! points; the designated seed only; conflicts pause; nothing but a live
//! frozen peer with the hybrid exchange is admitted.

use std::path::Path;
use std::sync::Arc;

use stitch_records::{Author, Draft, NodeName};

use super::*;
use crate::auth::tests::{
  Opts, T, Who, auth_to, home_repo, id_dir, node_of, note, spawn, trust_of,
};
use crate::link::PeerKey;

type Events = Arc<std::sync::Mutex<Vec<String>>>;

/// The v1 peers of `me` among `all`.
fn v1<'a>(all: &[&'a Who], me: &Who) -> Vec<&'a Who> {
  all.iter().copied().filter(|w| w.name != me.name).collect()
}

/// A node of `all`, unpinned (as before v2), its v1 list the others.
async fn v1_node(d: &Path, who: &Who, all: &[&Who]) -> T {
  spawn(
    d,
    who,
    Opts {
      peers: v1(all, who),
      ..Opts::default()
    },
  )
  .await
}

/// The designated seed's own part, live in its running process: the
/// genesis (the legacy list frozen first), v2 activated without a
/// restart, `stitch/migrate/2` served.
async fn seed_live(d: &Path, t: &T, who: &Who) {
  let st = t.state().clone();
  let (dir, ep) = (id_dir(d, who), t.key.public());
  tokio::task::spawn_blocking(move || {
    crate::fleet::genesis(&st, &dir, ep, false).unwrap();
    assert!(st.activate_identity().unwrap(), "activated live");
    st.set_migration_seed(true);
  })
  .await
  .unwrap();
}

/// The registrations a v1 phone made before: its push key (`device`) and
/// its sealing key (`seal-key`), unsigned.
fn register_keys(t: &T) -> (String, String) {
  let name: NodeName = t.state().node.clone();
  let push = data_encoding::BASE64.encode(&[7u8; 32]);
  let seal = data_encoding::BASE64.encode(&[8u8; 32]);
  let home = t.home();
  home
    .publish(
      &name,
      Draft::new("device", Author::node(name.clone()))
        .unwrap()
        .field("token", "abcd1234")
        .unwrap()
        .field("env", "sandbox")
        .unwrap()
        .field("key", push.as_str())
        .unwrap(),
    )
    .unwrap();
  home
    .publish(
      &name,
      Draft::new("seal-key", Author::node(name.clone()))
        .unwrap()
        .field("node", name.as_str())
        .unwrap()
        .field("key", seal.as_str())
        .unwrap(),
    )
    .unwrap();
  t.state().index.lock().unwrap().refresh(&t.home()).unwrap();
  (push, seal)
}

/// Whether `on` would push to (or seal for) `who`'s latest key of `kind`,
/// as its records there say (`NodeState::device_key_ok`).
async fn key_ok(on: &T, who: &str, kind: &'static str) -> bool {
  let st = on.state().clone();
  let who = who.to_owned();
  tokio::task::spawn_blocking(move || {
    st.forget_trusted();
    let latest = {
      let mut index = st.index.lock().unwrap();
      index.refresh(&st.home().unwrap()).unwrap();
      let mut rs: Vec<_> = index
        .records(Some(kind))
        .unwrap()
        .into_iter()
        .filter(|r| r.node == who)
        .collect();
      rs.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
      rs.pop()
    };
    let Some(r) = latest else { return false };
    let key = r.fields["key"].as_str().unwrap().to_owned();
    let statement = r.fields.get("statement").and_then(|v| v.as_str());
    st.device_key_ok(&who, &key, statement)
  })
  .await
  .unwrap()
}

/// Whether `on` lets `who`'s endpoint in on `/1`.
fn on_v1(on: &T, who: &Who) -> bool {
  match on.state().legacy() {
    None => true,
    Some(l) => l.allows_v1(&who.key.public().to_string()).is_some(),
  }
}

fn held(d: &Path, seed: &Who, who: &Who) -> Option<Signed> {
  load_held(&id_dir(d, seed), &who.key.public())
    .unwrap()
    .map(|h| h.admission)
}

async fn migrate(t: &T, seed: &T, name: &str) -> Outcome {
  t.net.migrate(name, Some(seed.addr())).await.unwrap()
}

fn tasks(t: &T) -> usize {
  let mut index = t.state().index.lock().unwrap();
  index.refresh(&t.home()).unwrap();
  index.records(Some("task")).unwrap().len()
}

/// Gpt's scenario: desktops and a phone paired on v1, the phone with
/// threads, a push key and a sealing key; the phone goes offline. The seed
/// makes the genesis live (no restart: the same running node, its own
/// operations going on), the other desktop migrates live, the phone stays
/// on `/1` everywhere meanwhile. The phone comes back on the new build:
/// it migrates by itself (no ticket, no prompt), keeps its records, and
/// its push and sealing keys count at once on both desktops (signed by its
/// bundle in the migration itself, nothing registered again); sync and
/// screen run on a verified `/2`. The seed tells each admission and, once
/// every frozen peer synced on `/2`, the end; `/1` is never turned off by
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn an_offline_phone_migrates_by_itself_and_keeps_its_pushes() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, dk, p) = (Who::new("s"), Who::new("dk"), Who::new("p"));
  let all = [&s, &dk, &p];
  let events: Events = Arc::default();
  let ts = spawn(
    d,
    &s,
    Opts {
      peers: v1(&all, &s),
      events: Some(events.clone()),
      ..Opts::default()
    },
  )
  .await;
  let td = v1_node(d, &dk, &all).await;
  let tp = v1_node(d, &p, &all).await;
  // The phone's life on v1: a thread's records, its keys, synced.
  for i in 0..3 {
    note(&tp, &format!("phone thread {i}"));
  }
  let (push, _) = register_keys(&tp);
  tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  tp.net.sync_with(td.addr(), &home_repo()).await.unwrap();
  assert!(key_ok(&ts, "p", "device").await);
  // The phone goes offline.
  tp.net.shutdown().await.unwrap();

  // An operation of the seed's own runs throughout (a turn writing its
  // steps, here): never interrupted, the node never restarted.
  let busy = {
    let st = ts.state().clone();
    tokio::spawn(async move {
      for i in 0..40 {
        let st = st.clone();
        tokio::task::spawn_blocking(move || {
          let name: NodeName = st.node.clone();
          let home = st.home().unwrap();
          home
            .publish(
              &name,
              Draft::new("task", Author::user(name.clone()))
                .unwrap()
                .body(format!("step {i}")),
            )
            .unwrap();
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
      }
    })
  };
  let before = Arc::as_ptr(ts.state());
  seed_live(d, &ts, &s).await;
  assert_eq!(Arc::as_ptr(ts.state()), before, "the same running node");
  assert!(ts.state().identity().is_some(), "pinned live");
  // The desktop migrates live, by itself.
  let out = migrate(&td, &ts, "s").await;
  assert!(matches!(out, Outcome::Migrated { .. }), "{out:?}");
  assert!(td.state().identity().is_some());
  busy.await.expect("the seed's operation was never cut");
  // Its `/2` link to the seed is a verified one.
  note(&td, "dk on /2");
  td.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  assert!(td.pooled(&PeerKey::Node(node_of(d, &s))));
  // The phone, offline, is still a frozen peer on `/1` for both.
  assert!(on_v1(&ts, &p) && on_v1(&td, &p));
  assert!(!on_v1(&ts, &dk), "dk upgraded on the seed: /1 cut");
  // Before it moved, a migrated desktop still pushes to the phone's
  // unsigned key (a frozen peer not upgraded).
  assert!(key_ok(&td, "p", "device").await);

  // The phone comes back on the new build: no ticket, no prompt.
  let tp = v1_node(d, &p, &all).await;
  assert_eq!(tasks(&tp), 3);
  let out = migrate(&tp, &ts, "s").await;
  let Outcome::Migrated { pin, node } = out else {
    panic!("{out:?}")
  };
  assert_eq!(pin, ts.state().identity().unwrap().pin);
  assert_eq!(node, node_of(d, &p));
  // Same records (its threads), same push key, now signed.
  assert!(tasks(&tp) >= 3);
  let roster = trust_of(&ts).await;
  let m = &roster.roster.as_ref().unwrap().access[&node];
  assert_eq!(m.name, "p");
  assert_eq!(m.legacy_endpoint, Some(*p.key.public().as_bytes()));
  // Pushes and sealing work at once on the seed: the signed records
  // reached it before the admission was published.
  assert!(key_ok(&ts, "p", "device").await, "push key counts at once");
  assert!(
    key_ok(&ts, "p", "seal-key").await,
    "sealing key counts at once"
  );
  // And on the other desktop, once the admission reaches it.
  td.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  td.state().forget_trusted();
  let _ = trust_of(&td).await;
  assert!(!on_v1(&td, &p), "the phone upgraded on dk: /1 cut");
  assert!(key_ok(&td, "p", "device").await);
  assert!(key_ok(&td, "p", "seal-key").await);
  // The key is the phone's own, as registered: not re-registered.
  {
    let st = td.state();
    let index = st.index.lock().unwrap();
    let keys: Vec<String> = index
      .records(Some("device"))
      .unwrap()
      .into_iter()
      .filter(|r| r.node == "p")
      .map(|r| r.fields["key"].as_str().unwrap().to_owned())
      .collect();
    assert!(keys.iter().all(|k| *k == push), "{keys:?}");
  }
  // Sync and screen between the phone and the desktop on a verified `/2`.
  note(&tp, "p to dk");
  let rep = tp.net.sync_with(td.addr(), &home_repo()).await.unwrap();
  assert_eq!(rep.version, 3);
  assert!(tp.pooled(&PeerKey::Node(node_of(d, &dk))));
  assert!(!tp.pooled(&PeerKey::Endpoint(dk.key.public())));
  td.state().set_screen_handler(Box::new(|peer, mut s| {
    Box::pin(async move {
      let _ = s.recv_client().await;
      let _ = s
        .send_server(&crate::ScreenServerMsg::Notice { message: peer })
        .await;
      s.finish().await;
    })
  }));
  let mut screen = tp.net.open_screen(td.addr()).await.unwrap();
  assert_eq!(screen.version(), crate::SCREEN_VERSION_2);
  screen
    .send_client(&crate::ScreenClientMsg::Bye)
    .await
    .unwrap();
  match screen.recv_server().await.unwrap() {
    crate::ScreenServerMsg::Notice { message } => assert_eq!(message, "p"),
    m => panic!("{m:?}"),
  }
  auth_to(&tp, &td, node_of(d, &dk), crate::NODE_ALPN_2)
    .await
    .unwrap();
  // The seed told each admission, then the end; `/1` still registered
  // (nobody turned it off), only cut per peer.
  let said = events.lock().unwrap().clone();
  assert!(
    said.iter().any(|l| l.starts_with("migrated dk ")),
    "{said:?}"
  );
  let fp = m.key.fingerprint();
  assert!(
    said.contains(&format!("migrated p {fp} remaining []")),
    "{said:?}"
  );
  assert!(
    said
      .iter()
      .any(|l| l == "complete [dk,p]" || l == "complete [p,dk]"),
    "{said:?}"
  );
  assert!(!ts.state().legacy().unwrap().disabled);
  // Done: a later attempt does nothing.
  assert_eq!(migrate(&tp, &ts, "s").await, Outcome::Done);
}

/// A phone suspended mid-migration: after the seed held its admission and
/// (a) before `fleet.toml` is written, (b) after it, before the commit.
/// Meanwhile `/1` stays open for it everywhere and nothing is published;
/// reopened, it carries on by itself with the same admission (the same
/// seq), its records and its keys working.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_suspended_mid_migration_resumes_at_both_points() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, dk, pa, pb) = (
    Who::new("s"),
    Who::new("dk"),
    Who::new("pa"),
    Who::new("pb"),
  );
  let all = [&s, &dk, &pa, &pb];
  let ts = v1_node(d, &s, &all).await;
  let td = v1_node(d, &dk, &all).await;
  seed_live(d, &ts, &s).await;
  for (who, crash) in [(&pa, Crash::BeforePin), (&pb, Crash::AfterPin)] {
    let tp = v1_node(d, who, &all).await;
    note(&tp, "a thread");
    register_keys(&tp);
    tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
    *tp.state().migration.crash.lock().unwrap() = Some(crash);
    let err = tp.net.migrate("s", Some(ts.addr())).await.unwrap_err();
    assert!(err.to_string().contains("suspended"), "{err}");
    let first = held(d, &s, who).expect("the seed holds its admission");
    let j = Journal::load(&id_dir(d, who)).unwrap();
    match crash {
      Crash::BeforePin => {
        assert_eq!(j.state.as_deref(), Some("prepared"));
        assert!(!id_dir(d, who).join("fleet.toml").exists());
      }
      Crash::AfterPin => {
        assert_eq!(j.state.as_deref(), Some("pinned"));
        assert!(id_dir(d, who).join("fleet.toml").exists());
      }
      _ => unreachable!(),
    }
    // The phone suspended: nothing published, `/1` open for it.
    tp.net.shutdown().await.unwrap();
    ts.state().forget_trusted();
    let r = trust_of(&ts).await;
    assert!(
      !r.roster
        .as_ref()
        .unwrap()
        .access
        .values()
        .any(|m| m.name == who.name),
      "not published before the commit"
    );
    assert!(on_v1(&ts, who) && on_v1(&td, who));
    // An unpinned peer (dk) still syncs with it the v1 way once back.
    // Reopened: it carries on by itself.
    let tp = spawn(
      d,
      who,
      Opts {
        peers: v1(&all, who),
        ..Opts::default()
      },
    )
    .await;
    assert_eq!(
      tp.state().identity().is_some(),
      crash == Crash::AfterPin,
      "pinned at start only past the pin"
    );
    if crash == Crash::BeforePin {
      // Still on `/1` with the seed until it migrates.
      note(&tp, "on /1 meanwhile");
      tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
    }
    tp.state()
      .peers
      .lock()
      .unwrap()
      .peers
      .iter_mut()
      .find(|p| p.id == ts.addr().id.to_string())
      .unwrap()
      .addrs = ts.addr().ip_addrs().copied().collect();
    let out = tp.net.discover_migration().await.unwrap();
    assert!(matches!(out, Outcome::Migrated { .. }), "{out:?}");
    assert!(held(d, &s, who).is_none(), "committed: no longer held");
    // The admission published is the one first held: one seq, never two.
    let r = trust_of(&ts).await;
    let roster = r.roster.as_ref().unwrap();
    let node = node_of(d, who);
    let m = &roster.access[&node];
    let a: Admission = first.decode().unwrap();
    assert_eq!(
      (m.seq, m.authority, m.key),
      (a.seq, a.authority, a.bundle.key_id())
    );
    assert_eq!(m.seq, 1);
    assert!(!on_v1(&ts, who));
    assert!(key_ok(&ts, who.name, "device").await);
    assert!(key_ok(&ts, who.name, "seal-key").await);
    note(&tp, "after");
    tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
    assert!(tp.pooled(&PeerKey::Node(node_of(d, &s))));
    tp.net.shutdown().await.unwrap();
  }
  let _ = td;
}

/// Only the designated seed: a node that is not one refuses
/// `stitch/migrate/2`; a joiner dials nothing but its configured seed's
/// v1 endpoint; an offline seed leaves it on `/1`, tried again later; a
/// seed offering another genesis than the one prepared pauses migration
/// instead of guessing.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_designated_seed_and_conflicts_pause() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, x, p, q) = (Who::new("s"), Who::new("x"), Who::new("p"), Who::new("q"));
  let all = [&s, &x, &p, &q];
  let ts = v1_node(d, &s, &all).await;
  let tx = v1_node(d, &x, &all).await;
  let tp = v1_node(d, &p, &all).await;
  // x, another trusted peer, makes a fleet of its own and serves
  // `stitch/migrate/2` (misconfigured as a seed itself).
  seed_live(d, &tx, &x).await;
  // A node that is not a seed (p) refuses it.
  let xl = crate::fleet::Local::load_or_create(&id_dir(d, &x)).unwrap();
  let said = probe_prepare(&tx.net, tp.addr(), &xl).await;
  assert!(said.contains("not a migration seed"), "{said}");
  // p's seed is s, offline (not a seed yet): p stays on `/1`.
  let out = migrate(&tp, &ts, "s").await;
  assert!(
    matches!(out, Outcome::Later(_) | Outcome::Refused(_)),
    "{out:?}"
  );
  assert!(tp.state().identity().is_none());
  note(&tp, "still v1");
  tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  let s_addr = ts.addr();
  ts.net.shutdown().await.unwrap();
  let out = tp.net.migrate("s", Some(s_addr)).await.unwrap();
  assert!(matches!(out, Outcome::Later(_)), "{out:?}");
  assert!(tp.state().identity().is_none());
  // x's address given as the seed's: not the designated endpoint.
  let out = tp.net.migrate("s", Some(tx.addr())).await.unwrap();
  assert!(matches!(out, Outcome::Refused(_)), "{out:?}");
  // A seed named that is no peer of p's.
  let out = tp.net.migrate("nobody", None).await.unwrap();
  assert!(matches!(out, Outcome::Refused(_)), "{out:?}");
  // s back, the seed now: p migrates to s's fleet, never to x's.
  let ts = v1_node(d, &s, &all).await;
  seed_live(d, &ts, &s).await;
  let out = migrate(&tp, &ts, "s").await;
  let Outcome::Migrated { pin, .. } = out else {
    panic!("{out:?}")
  };
  assert_eq!(pin, ts.state().identity().unwrap().pin);
  assert_ne!(pin, tx.state().identity().unwrap().pin);

  // q prepares with s, and is suspended before its pin.
  let tq = v1_node(d, &q, &all).await;
  *tq.state().migration.crash.lock().unwrap() = Some(Crash::BeforePin);
  assert!(tq.net.migrate("s", Some(ts.addr())).await.is_err());
  tq.net.shutdown().await.unwrap();
  // s makes a new genesis meanwhile (`--replace`) and restarts.
  let st = ts.state().clone();
  let (sd, ep) = (id_dir(d, &s), ts.key.public());
  tokio::task::spawn_blocking(move || crate::fleet::genesis(&st, &sd, ep, true).unwrap())
    .await
    .unwrap();
  ts.net.shutdown().await.unwrap();
  let ts = v1_node(d, &s, &all).await;
  ts.state().set_migration_seed(true);
  // q back: another genesis than the one it prepared. Paused, not
  // guessed; it stays as it was, on `/1`.
  let tq = v1_node(d, &q, &all).await;
  let out = migrate(&tq, &ts, "s").await;
  let Outcome::Paused(why) = out else {
    panic!("{out:?}")
  };
  assert!(why.contains("genesis"), "{why}");
  assert!(tq.state().identity().is_none());
  assert!(Journal::load(&id_dir(d, &q)).unwrap().paused.is_some());
  assert!(matches!(migrate(&tq, &ts, "s").await, Outcome::Paused(_)));
  note(&tq, "q still v1");
  tq.net.sync_with(tx.addr(), &home_repo()).await.unwrap();
}

/// The live-proof requirement: an unsigned `peer` record never makes
/// anyone admissible (only a live connection from the frozen list does),
/// a frozen peer claiming another name is refused, a dialer offering only
/// the classical key exchange is refused before anything is held, and a
/// node not made a seed by its configuration serves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn migrate_admits_only_a_live_frozen_peer_with_the_hybrid_exchange() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, p, c, a) = (Who::new("s"), Who::new("p"), Who::new("c"), Who::new("a"));
  let all = [&s, &p, &c];
  let ts = v1_node(d, &s, &all).await;
  // Pinned, but not configured as the seed: nothing served.
  let st = ts.state().clone();
  let (sd, ep) = (id_dir(d, &s), ts.key.public());
  tokio::task::spawn_blocking(move || {
    crate::fleet::genesis(&st, &sd, ep, false).unwrap();
    st.activate_identity().unwrap();
  })
  .await
  .unwrap();
  let tp = v1_node(d, &p, &all).await;
  let out = migrate(&tp, &ts, "s").await;
  assert!(
    matches!(&out, Outcome::Refused(r) | Outcome::Later(r) if r.contains("not a migration seed")),
    "{out:?}"
  );
  assert!(Journal::load(&id_dir(d, &p)).unwrap().state.is_none());
  tp.net.shutdown().await.unwrap();
  ts.state().set_migration_seed(true);
  // An unsigned `peer` record for an attacker, written after the freeze.
  {
    let name: NodeName = ts.state().node.clone();
    ts.home()
      .publish(
        &name,
        Draft::new("peer", Author::node(name.clone()))
          .unwrap()
          .field("name", "a")
          .unwrap()
          .field("endpoint", a.key.public().to_string().as_str())
          .unwrap(),
      )
      .unwrap();
    ts.state().forget_trusted();
  }
  let ta = spawn(d, &a, Opts::default()).await;
  let al = crate::fleet::Local::load_or_create(&id_dir(d, &a)).unwrap();
  let said = probe_prepare(&ta.net, ts.addr(), &al).await;
  assert!(said.contains("frozen legacy list"), "{said}");
  assert!(held(d, &s, &a).is_none());
  // A frozen peer under another name than the seed knows it by.
  let pl = crate::fleet::Local::load_or_create(&id_dir(d, &p)).unwrap();
  let renamed = spawn(
    d,
    &Who {
      name: "pp",
      key: p.key.clone(),
      node: NodeId::generate(),
      secret: trust::SecretBundle::generate(),
    },
    Opts::default(),
  )
  .await;
  let said = probe_prepare(&renamed.net, ts.addr(), &pl).await;
  assert!(said.contains("not `pp`"), "{said}");
  renamed.net.shutdown().await.unwrap();
  assert!(held(d, &s, &p).is_none());
  // A frozen peer offering only X25519: the seed closes it before
  // anything (the joiner's own check aside).
  let tc = spawn(
    d,
    &c,
    Opts {
      peers: v1(&all, &c),
      classical: true,
      ..Opts::default()
    },
  )
  .await;
  let said = probe_raw(&tc, &ts).await;
  assert!(said.contains("hybrid"), "{said}");
  let out = tc.net.migrate("s", Some(ts.addr())).await.unwrap();
  assert!(
    matches!(&out, Outcome::Later(r) if r.contains("hybrid")),
    "{out:?}"
  );
  assert!(
    held(d, &s, &c).is_none(),
    "nothing held for a classical dialer"
  );
  assert!(tc.state().identity().is_none());
  // The genuine frozen peer, with the hybrid exchange: admitted.
  let tp = v1_node(d, &p, &all).await;
  let out = migrate(&tp, &ts, "s").await;
  assert!(matches!(out, Outcome::Migrated { .. }), "{out:?}");
  // Nothing ever for the attacker.
  let r = trust_of(&ts).await;
  assert!(
    !r.roster
      .as_ref()
      .unwrap()
      .access
      .values()
      .any(|m| m.name == "a")
  );
}

/// A dialer that skips its own check of the key exchange: opens
/// `stitch/migrate/2` on `to` and says hello; how it ended.
async fn probe_raw(from: &T, to: &T) -> String {
  let conn = from
    .net
    .endpoint()
    .connect(to.addr(), MIGRATE_ALPN)
    .await
    .unwrap();
  let r = async {
    let (mut s, mut r) = conn.open_bi().await.map_err(Error::net)?;
    send(
      &mut s,
      &Msg::Hello {
        version: VERSION,
        op: Op::Prepare,
        name: from.state().node.to_string(),
        node: NodeId::generate(),
        bundle: trust::SecretBundle::generate().public().clone(),
      },
    )
    .await?;
    recv(&mut r, MAX_FRAME).await
  }
  .await;
  let _ = tokio::time::timeout(std::time::Duration::from_secs(2), conn.closed()).await;
  match conn.close_reason() {
    Some(iroh::endpoint::ConnectionError::ApplicationClosed(c)) => {
      String::from_utf8_lossy(&c.reason).into_owned()
    }
    other => format!("{r:?} / {other:?}"),
  }
}

/// Fable's note on steps 3 and 4: `genesis --replace` on a node whose
/// `legacy.toml` is gone starts with an empty legacy list, never a fresh
/// freeze (which would take in `peer` records written since).
#[tokio::test(flavor = "multi_thread")]
async fn genesis_replace_without_legacy_toml_starts_empty() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, p) = (Who::new("s"), Who::new("p"));
  let all = [&s, &p];
  let ts = v1_node(d, &s, &all).await;
  let st = ts.state().clone();
  let (sd, ep) = (id_dir(d, &s), ts.key.public());
  let path = crate::legacy::Legacy::path(&sd);
  tokio::task::spawn_blocking(move || {
    crate::fleet::genesis(&st, &sd, ep, false).unwrap();
    assert_eq!(
      crate::legacy::Legacy::load(&crate::legacy::Legacy::path(&sd))
        .unwrap()
        .unwrap()
        .peers
        .len(),
      1
    );
    std::fs::remove_file(crate::legacy::Legacy::path(&sd)).unwrap();
    crate::fleet::genesis(&st, &sd, ep, true).unwrap();
  })
  .await
  .unwrap();
  let l = crate::legacy::Legacy::load(&path).unwrap().unwrap();
  assert!(l.peers.is_empty(), "{l:?}");
}

/// No `migration_seed`: nothing of this happens. A node never made a
/// seed refuses `stitch/migrate/2`, and an unpinned node that is never
/// asked to migrate writes nothing of v2 and speaks `/1` as before.
#[tokio::test(flavor = "multi_thread")]
async fn unconfigured_nodes_do_not_migrate() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, p) = (Who::new("s"), Who::new("p"));
  let all = [&s, &p];
  let ts = v1_node(d, &s, &all).await;
  let tp = v1_node(d, &p, &all).await;
  let pl = crate::fleet::Local::load_or_create(&tempfile::tempdir().unwrap().keep()).unwrap();
  let said = probe_prepare(&tp.net, ts.addr(), &pl).await;
  assert!(said.contains("not a migration seed"), "{said}");
  note(&tp, "v1");
  let rep = tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  assert_eq!(rep.version, 3);
  assert!(tp.pooled(&PeerKey::Endpoint(s.key.public())));
  for w in [&s, &p] {
    assert!(!id_dir(d, w).exists(), "{}: nothing of v2 on disk", w.name);
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn paired_v1_nodes_without_a_seed_probe_without_writing_v2_files() {
  let tmp = tempfile::tempdir().unwrap();
  let (a, b) = (Who::new("a"), Who::new("b"));
  let all = [&a, &b];
  let ta = v1_node(tmp.path(), &a, &all).await;
  let tb = v1_node(tmp.path(), &b, &all).await;
  for (local, remote) in [(&ta, &tb), (&tb, &ta)] {
    local.state().peers.lock().unwrap().peers[0].addrs =
      remote.addr().ip_addrs().copied().collect();
    assert_eq!(local.net.discover_migration().await.unwrap(), Outcome::Done);
  }
  for who in all {
    assert!(!id_dir(tmp.path(), who).exists());
  }
}

// --- Review of fdc5918 ---------------------------------------------------

/// Fable's review, 1: a `peer` record planted in the home workspace with
/// the seed's name (and another node's endpoint, one that would serve
/// `stitch/migrate/2`) is never dialed nor pinned from, whether the local
/// list names the seed first or not at all; a name matching several
/// endpoints of the local list pauses.
#[tokio::test(flavor = "multi_thread")]
async fn a_planted_peer_record_never_becomes_the_seed() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, x, p) = (Who::new("s"), Who::new("x"), Who::new("p"));
  let all = [&s, &x, &p];
  let ts = v1_node(d, &s, &all).await;
  let tx = v1_node(d, &x, &all).await;
  seed_live(d, &ts, &s).await;
  // x serves `stitch/migrate/2` too, with a fleet of its own, and has p on
  // its frozen list: dialing it would migrate p there.
  seed_live(d, &tx, &x).await;
  let tp = v1_node(d, &p, &all).await;
  plant_peer(&tp, "s", &x);
  // The local list names s first: the record is not the seed.
  let out = migrate(&tp, &tx, "s").await;
  assert!(matches!(out, Outcome::Refused(_)), "{out:?}");
  // The local list does not name s at all: only the record does. Refused,
  // by name, whatever address comes with it.
  tp.state()
    .peers
    .lock()
    .unwrap()
    .peers
    .retain(|q| q.name != "s");
  for addr in [Some(tx.addr()), None] {
    let out = tp.net.migrate("s", addr).await.unwrap();
    let Outcome::Refused(why) = &out else {
      panic!("{out:?}")
    };
    assert!(why.contains("peers.toml"), "{why}");
  }
  assert!(held(d, &x, &p).is_none(), "x was never asked");
  assert!(tp.state().identity().is_none(), "nothing pinned");
  // Named by its endpoint ID instead (one of its v1 peers): taken as it
  // is.
  tp.state().peers.lock().unwrap().peers.push(crate::Peer {
    name: "s".into(),
    id: s.key.public().to_string(),
    addrs: vec![],
  });
  let out = tp
    .net
    .migrate(&s.key.public().to_string(), Some(ts.addr()))
    .await
    .unwrap();
  let Outcome::Migrated { pin, .. } = out else {
    panic!("{out:?}")
  };
  assert_eq!(pin, ts.state().identity().unwrap().pin);
  assert!(held(d, &x, &p).is_none());
}

/// A `peer` record in `t`'s home workspace: `name` at `who`'s endpoint.
fn plant_peer(t: &T, name: &str, who: &Who) {
  let me: NodeName = t.state().node.clone();
  t.home()
    .publish(
      &me,
      Draft::new("peer", Author::node(me.clone()))
        .unwrap()
        .field("name", name)
        .unwrap()
        .field("endpoint", who.key.public().to_string().as_str())
        .unwrap(),
    )
    .unwrap();
  t.state().forget_trusted();
}

/// Fable's review, 2: a paused joiner stays paused across restarts and
/// passes, is told once per pause, resumes after `--resume` once the
/// conflict is gone, and pauses again (told again) if it is not.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_migration_stays_paused_until_resumed() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, x, p) = (Who::new("s"), Who::new("x"), Who::new("p"));
  let all = [&s, &x, &p];
  let ts = v1_node(d, &s, &all).await;
  seed_live(d, &ts, &s).await;
  let pd = id_dir(d, &p);
  // The conflict: the local list names two endpoints `s` (a hand-edited
  // `peers.toml`).
  let twice = |t: &T| {
    t.state().peers.lock().unwrap().peers.push(crate::Peer {
      name: "s".into(),
      id: x.key.public().to_string(),
      addrs: vec![],
    })
  };
  let tp = v1_node(d, &p, &all).await;
  twice(&tp);
  let out = migrate(&tp, &ts, "s").await;
  let Outcome::Paused(why) = out else {
    panic!("{out:?}")
  };
  assert!(why.contains("2 endpoints"), "{why}");
  assert!(note_pause_told(&pd, &why).unwrap(), "told once");
  assert!(!note_pause_told(&pd, &why).unwrap(), "not twice");
  // Restarted, the conflict gone from memory: still paused, every pass.
  tp.net.shutdown().await.unwrap();
  let tp = v1_node(d, &p, &all).await;
  for _ in 0..2 {
    assert!(matches!(migrate(&tp, &ts, "s").await, Outcome::Paused(_)));
  }
  assert!(!note_pause_told(&pd, &why).unwrap(), "not told again");
  assert!(Journal::load(&pd).unwrap().describe().contains("PAUSED"));
  // Resumed with the conflict still there: paused again, told again.
  twice(&tp);
  assert!(resume(&pd).unwrap());
  assert!(!resume(&pd).unwrap(), "nothing left to resume");
  assert!(matches!(migrate(&tp, &ts, "s").await, Outcome::Paused(_)));
  assert!(note_pause_told(&pd, &why).unwrap());
  // The conflict gone, resumed: it migrates.
  tp.state()
    .peers
    .lock()
    .unwrap()
    .peers
    .retain(|q| q.id != x.key.public().to_string());
  assert!(resume(&pd).unwrap());
  let out = migrate(&tp, &ts, "s").await;
  assert!(matches!(out, Outcome::Migrated { .. }), "{out:?}");
  assert!(Journal::load(&pd).unwrap().paused.is_none());
}

/// Gpt's review: `/2` authenticates but the home workspace does not come
/// through. The joiner sends no commit (its check), and a commit sent
/// anyway is refused (the seed's check: the signed keys are not there);
/// meanwhile the admission stays unpublished, the seed still pushes to the
/// old registration and `/1` stays open. The next sync that goes through
/// commits, with nobody doing anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_home_transfer_publishes_nothing_and_the_next_sync_commits() {
  let dir = tempfile::tempdir().unwrap();
  let d = dir.path();
  let (s, p) = (Who::new("s"), Who::new("p"));
  let all = [&s, &p];
  let ts = v1_node(d, &s, &all).await;
  seed_live(d, &ts, &s).await;
  let tp = v1_node(d, &p, &all).await;
  register_keys(&tp);
  tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  let unpublished = async || {
    ts.state().forget_trusted();
    let r = trust_of(&ts).await;
    !r.roster
      .as_ref()
      .unwrap()
      .access
      .values()
      .any(|m| m.name == "p")
  };
  for (hook, said) in [
    (Crash::NoTransfer, "home workspace"),
    (Crash::CommitWithoutTransfer, "signed"),
  ] {
    *tp.state().migration.crash.lock().unwrap() = Some(hook);
    let out = migrate(&tp, &ts, "s").await;
    let why = match &out {
      Outcome::Later(w) | Outcome::Refused(w) => w.clone(),
      o => panic!("{o:?}"),
    };
    assert!(why.contains(said), "{hook:?}: {why}");
    assert!(unpublished().await, "{hook:?}: published");
    assert!(held(d, &s, &p).is_some(), "still held");
    assert!(on_v1(&ts, &p), "/1 open");
    assert!(key_ok(&ts, "p", "device").await, "the old registration");
  }
  // The next pass, its sync going through: committed.
  *tp.state().migration.crash.lock().unwrap() = None;
  let out = migrate(&tp, &ts, "s").await;
  assert!(matches!(out, Outcome::Migrated { .. }), "{out:?}");
  assert!(!unpublished().await);
  assert!(!on_v1(&ts, &p));
  assert!(key_ok(&ts, "p", "device").await);
  assert!(key_ok(&ts, "p", "seal-key").await);
}

fn push_record(t: &T, voip: bool) {
  let name = &t.state().node;
  let key = data_encoding::BASE64.encode(&[7; 32]);
  let mut draft = Draft::new("device", Author::node(name.clone()))
    .unwrap()
    .field("token", "abcd1234")
    .unwrap()
    .field("key", key.as_str())
    .unwrap();
  if voip {
    draft = draft.field("voip", "deadbeef").unwrap();
  }
  let last = t
    .state()
    .key_records(name.as_str())
    .unwrap()
    .device
    .unwrap()
    .created;
  let at = last
    .checked_add(jiff::SignedDuration::from_millis(1))
    .unwrap()
    .max(jiff::Timestamp::now());
  t.home().publish_at(name, draft, at).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn voip_retired_before_prepare_does_not_block_commit() {
  let d = tempfile::tempdir().unwrap();
  let (s, p) = (Who::new("s"), Who::new("p"));
  let all = [&s, &p];
  let ts = v1_node(d.path(), &s, &all).await;
  seed_live(d.path(), &ts, &s).await;
  let tp = v1_node(d.path(), &p, &all).await;
  register_keys(&tp);
  push_record(&tp, true);
  push_record(&tp, false); // Supersedes the combined registration with push only.
  tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  let out = migrate(&tp, &ts, "s").await;
  assert!(matches!(out, Outcome::Migrated { .. }), "{out:?}");
  assert!(!on_v1(&ts, &p));
  assert!(key_ok(&ts, "p", "device").await);
  assert!(key_ok(&ts, "p", "seal-key").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn partial_signed_push_cannot_erase_voip_required_at_prepare() {
  let d = tempfile::tempdir().unwrap();
  let (s, p) = (Who::new("s"), Who::new("p"));
  let all = [&s, &p];
  let ts = v1_node(d.path(), &s, &all).await;
  seed_live(d.path(), &ts, &s).await;
  let tp = v1_node(d.path(), &p, &all).await;
  let (old_key, _) = register_keys(&tp);
  push_record(&tp, true);
  tp.net.sync_with(ts.addr(), &home_repo()).await.unwrap();
  *tp.state().migration.crash.lock().unwrap() = Some(Crash::BeforePin);
  let err = tp.net.migrate("s", Some(ts.addr())).await.unwrap_err();
  assert!(err.to_string().contains("suspended"), "{err}");
  let prepared = held(d.path(), &s, &p).unwrap();
  push_record(&tp, false);
  *tp.state().migration.crash.lock().unwrap() = None;
  let out = migrate(&tp, &ts, "s").await;
  assert!(
    matches!(&out, Outcome::Refused(r) if r.contains("signed voip not here")),
    "{out:?}"
  );
  assert_eq!(held(d.path(), &s, &p), Some(prepared));
  assert!(
    !trust_of(&ts)
      .await
      .roster
      .as_ref()
      .unwrap()
      .access
      .values()
      .any(|m| m.name == "p")
  );
  assert!(on_v1(&ts, &p));
  assert!(ts.state().device_key_ok("p", &old_key, None));
  push_record(&tp, true); // Re-signing must keep both tokens in the effective record.
  let out = migrate(&tp, &ts, "s").await;
  assert!(matches!(out, Outcome::Migrated { .. }), "{out:?}");
  assert!(held(d.path(), &s, &p).is_none());
  assert!(!on_v1(&ts, &p));
  assert!(key_ok(&ts, "p", "device").await);
  assert!(key_ok(&ts, "p", "seal-key").await);
}

#[test]
fn another_bundles_signature_is_not_a_replacement() {
  let secret = trust::SecretBundle::generate();
  let node = NodeId::generate();
  let fleet = trust::FleetId::generate();
  let x = [5u8; 32];
  let key = data_encoding::BASE64.encode(&x);
  let other = trust::SecretBundle::generate();
  let wrong = data_encoding::BASE64.encode(&fleet::device_key(fleet, node, &other, x).to_bytes());
  assert!(!statement_ok(
    Some(&wrong),
    Some(&key),
    &fleet,
    &node,
    secret.public()
  ));
}

/// The joiner's check of its sync: the home workspace found the same, or
/// synced without an error; nothing else.
#[test]
fn a_commit_needs_the_home_workspace_through() {
  let home: stitch_records::RepoId = "home".parse().unwrap();
  let mut r = crate::PeerReport::default();
  assert!(home_synced(&r, &home).is_err(), "left out");
  r.not_held.push(home.clone());
  assert!(home_synced(&r, &home).is_err(), "not held");
  r.not_held.clear();
  r.synced.push((home.clone(), Err(Error::Net("cut".into()))));
  assert!(home_synced(&r, &home).is_err(), "failed");
  r.synced = vec![(home.clone(), Ok(crate::SessionReport::default()))];
  assert!(home_synced(&r, &home).is_ok());
  let mut same = crate::PeerReport::default();
  same.same.push(home.clone());
  assert!(home_synced(&same, &home).is_ok());
}
