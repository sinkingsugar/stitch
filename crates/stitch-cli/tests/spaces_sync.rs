//! Two real nodes and a space between them (docs/spaces.md): one invites,
//! a person lets the other in, and what each publishes, hides, erases and
//! restores reaches the other.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use stitch_node::api::{Reply, Request, SpaceAct, SpaceOp};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config};
use stitch_node::spaces::{
  ActPreview, Hit, Invited, JoinRequest, JoinState, Joining, Preview, Published, Record, SpaceInfo,
  Synced,
};

const SPACE: &str = "Night race";

struct World {
  dir: PathBuf,
  data: PathBuf,
}

impl World {
  fn new(name: &str) -> World {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
      .join(format!("stitch-spaces-sync-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let w = World {
      data: dir.join("data"),
      dir,
    };
    let setup = w.stitch(&["setup", "--name", name, "--local"]);
    assert!(setup.contains(&format!("node {name}")), "{setup}");
    let mut config = Config::load(&w.data).unwrap();
    config.apps = Some(AppsSettings {
      port: Some(0),
      ..Default::default()
    });
    config.save(&w.data).unwrap();
    let _ = w.stitch(&["jobs"]);
    w
  }

  fn stitch(&self, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_stitch"))
      .arg("--data")
      .arg(&self.data)
      .args(args)
      .env("HOME", self.dir.join("home"))
      .env_remove("STITCH_SUPERVISED")
      .env_remove("INVOCATION_ID")
      .env_remove("STITCH_THREAD")
      .stdin(std::process::Stdio::null())
      .output()
      .unwrap();
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    )
  }

  async fn client(&self) -> Client {
    Client::connect(&self.data).await.unwrap()
  }

  async fn restart(&self) -> Client {
    let _ = self.stitch(&["node", "stop"]);
    let start = Instant::now();
    while Client::connect(&self.data).await.is_ok() {
      assert!(start.elapsed() < Duration::from_secs(30), "not stopped");
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = self.stitch(&["jobs"]);
    self.client().await
  }
}

impl Drop for World {
  fn drop(&mut self) {
    // What the node said, for a failure that does not come twice.
    if std::thread::panicking() {
      let log = std::fs::read_to_string(self.data.join("node.log")).unwrap_or_default();
      eprintln!("--- {}\n{log}", self.data.display());
    }
    let _ = self.stitch(&["node", "stop"]);
    let _ = std::fs::remove_dir_all(&self.dir);
  }
}

async fn ask<T: DeserializeOwned>(c: &mut Client, op: SpaceOp) -> Result<T, String> {
  match c.request(&Request::Space { op }).await {
    Ok(Reply::Lines(l)) => Ok(serde_json::from_str(&l[0]).unwrap()),
    Ok(other) => panic!("{other:?}"),
    Err(e) => Err(e.to_string()),
  }
}

async fn publish(c: &mut Client, text: &str) -> String {
  let p: Preview = ask(
    c,
    SpaceOp::Draft {
      space: SPACE.into(),
      text: text.into(),
      title: None,
      reply_to: None,
      attempt: false,
      commit: None,
    },
  )
  .await
  .unwrap();
  let done: Published = ask(
    c,
    SpaceOp::Publish {
      draft: p.draft,
      confirm: p.confirm,
    },
  )
  .await
  .unwrap();
  done.record
}

async fn search(c: &mut Client, query: &str) -> Vec<Hit> {
  ask(
    c,
    SpaceOp::Search {
      space: SPACE.into(),
      query: query.into(),
      limit: 10,
    },
  )
  .await
  .unwrap()
}

/// Nobody asks for a sync: what is published goes by itself.
async fn until(c: &mut Client, query: &str, found: bool) {
  let start = Instant::now();
  while search(c, query).await.is_empty() == found {
    assert!(
      start.elapsed() < Duration::from_secs(30),
      "`{query}` found: {}",
      !found
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
}

async fn act(c: &mut Client, act: SpaceAct, record: &str) -> Result<Hit, String> {
  let p: ActPreview = ask(
    c,
    SpaceOp::Act {
      space: SPACE.into(),
      act,
      record: record.into(),
    },
  )
  .await?;
  ask(
    c,
    SpaceOp::Apply {
      space: SPACE.into(),
      act,
      record: record.into(),
      confirm: p.confirm,
    },
  )
  .await
}

async fn invite(c: &mut Client, machine: bool) -> Invited {
  ask(
    c,
    SpaceOp::Invite {
      space: SPACE.into(),
      machine,
    },
  )
  .await
  .unwrap()
}

/// Asks to join; the inviter's node is not told what to answer yet.
async fn knock(ada: &mut Client, bea: &mut Client, ticket: &str) -> (JoinState, JoinRequest) {
  let j: JoinState = ask(
    bea,
    SpaceOp::Join {
      ticket: ticket.into(),
      name: None,
      as_name: "bea".into(),
    },
  )
  .await
  .unwrap();
  let start = Instant::now();
  loop {
    let r: Vec<JoinRequest> = ask(ada, SpaceOp::Requests { space: None }).await.unwrap();
    if let [one] = &r[..] {
      return (j, one.clone());
    }
    assert!(start.elapsed() < Duration::from_secs(20), "{r:?}");
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
}

async fn admit(c: &mut Client, request: &str, yes: bool) {
  let () = ask(
    c,
    SpaceOp::Admit {
      request: request.into(),
      yes,
      can_act: false,
    },
  )
  .await
  .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_nodes_share_a_space() {
  if stitch_node::sandbox::confined_here() {
    // The node would refuse this process as a thread's command.
    return;
  }
  let (one, two) = (World::new("one"), World::new("two"));
  let (mut ada, mut bea) = (one.client().await, two.client().await);
  let _: SpaceInfo = ask(
    &mut ada,
    SpaceOp::Create {
      name: SPACE.into(),
      as_name: "ada".into(),
    },
  )
  .await
  .unwrap();
  let before = publish(
    &mut ada,
    "The restart timer dangles when enemies are pooled",
  )
  .await;

  // A person says no: the ticket is spent, and nothing was given.
  let t = invite(&mut ada, false).await;
  let (j, r) = knock(&mut ada, &mut bea, &t.ticket).await;
  let Joining::Waiting { inviter, words } = &j.state else {
    panic!("{j:?}");
  };
  assert_eq!((inviter.as_str(), words), ("ada", &r.words));
  assert_eq!(r.who.name, "bea");
  admit(&mut ada, &r.request, false).await;
  let j: JoinState = ask(&mut bea, SpaceOp::Joined { join: j.join })
    .await
    .unwrap();
  assert!(matches!(j.state, Joining::Failed(_)), "{j:?}");
  let e = ask::<SpaceInfo>(
    &mut bea,
    SpaceOp::Show {
      space: SPACE.into(),
    },
  )
  .await
  .unwrap_err();
  assert!(e.contains("no space"), "{e}");

  // A machine's ticket is not a person's.
  let m = invite(&mut ada, true).await;
  let e = ask::<JoinState>(
    &mut bea,
    SpaceOp::Join {
      ticket: m.ticket,
      name: None,
      as_name: "bea".into(),
    },
  )
  .await
  .unwrap_err();
  assert!(e.contains("for a machine"), "{e}");

  // Let in: what was there before comes, without asking for it.
  let t = invite(&mut ada, false).await;
  let (j, r) = knock(&mut ada, &mut bea, &t.ticket).await;
  admit(&mut ada, &r.request, true).await;
  let j: JoinState = ask(&mut bea, SpaceOp::Joined { join: j.join })
    .await
    .unwrap();
  assert!(matches!(j.state, Joining::Joined(_)), "{j:?}");
  until(&mut bea, "dangles", true).await;
  let info: SpaceInfo = ask(
    &mut bea,
    SpaceOp::Show {
      space: SPACE.into(),
    },
  )
  .await
  .unwrap();
  assert_eq!(info.members.len(), 2);

  // And back.
  let hers = publish(
    &mut bea,
    "Pooling works once the timer is owned by the wave",
  )
  .await;
  until(&mut ada, "wave", true).await;

  // Ada may not hide what Bea wrote; Bea does, and Ada sees it go.
  let e = act(&mut ada, SpaceAct::Hide, &hers).await.unwrap_err();
  assert!(e.contains("only its author"), "{e}");
  act(&mut bea, SpaceAct::Hide, &hers).await.unwrap();
  assert!(search(&mut bea, "wave").await.is_empty());
  until(&mut ada, "wave", false).await;
  // Bea cannot have it erased alone; Ada shows it again, then it is hidden
  // and erased for good.
  assert!(act(&mut bea, SpaceAct::Erase, &hers).await.is_err());
  let waiting: Vec<Hit> = ask(
    &mut ada,
    SpaceOp::Hidden {
      space: SPACE.into(),
    },
  )
  .await
  .unwrap();
  assert_eq!(waiting.len(), 1);
  act(&mut ada, SpaceAct::Restore, &hers).await.unwrap();
  until(&mut bea, "wave", true).await;
  act(&mut bea, SpaceAct::Hide, &hers).await.unwrap();
  until(&mut ada, "wave", false).await;
  act(&mut ada, SpaceAct::Erase, &hers).await.unwrap();
  let start = Instant::now();
  loop {
    let r: Record = ask(
      &mut bea,
      SpaceOp::Read {
        space: SPACE.into(),
        record: hers.clone(),
      },
    )
    .await
    .unwrap();
    if r.state == "erased" {
      assert!(r.text.is_none());
      break;
    }
    assert!(start.elapsed() < Duration::from_secs(30), "{r:?}");
    tokio::time::sleep(Duration::from_millis(200)).await;
  }

  // Asked for, a sync says whom it reached.
  let with: Vec<Synced> = ask(
    &mut bea,
    SpaceOp::Sync {
      space: SPACE.into(),
    },
  )
  .await
  .unwrap();
  assert_eq!(with.len(), 1, "{with:?}");
  assert!(with[0].error.is_none() && with[0].complete, "{with:?}");

  // Started again, a node still has it all.
  let mut ada = one.restart().await;
  assert_eq!(search(&mut ada, "dangles").await[0].record, before);
}
