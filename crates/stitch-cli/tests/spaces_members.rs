//! Who is in a space, changed (docs/spaces.md §0), between real nodes: a
//! member removed while away, a second admin who lets people in alone, an
//! admin removed without those they let in, and leaving.

#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stitch_node::api::{Reply, Request, SpaceChange, SpaceOp};
use stitch_node::client::Client;
use stitch_node::config::{AppsSettings, Config};
use stitch_node::spaces::{
  ChangePreview, Changed, Hit, Invited, JoinRequest, JoinState, Joining, MemberLine, Preview,
  Published, SpaceInfo, SpaceLine, Synced,
};
use stitch_space_net::SpaceInvite;

const SPACE: &str = "Night race";
/// Long enough for what is not to come to have come.
const A_WHILE: Duration = Duration::from_secs(3);

struct World {
  dir: PathBuf,
  data: PathBuf,
}

impl World {
  async fn new(name: &str) -> (World, Client) {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
      .join(format!("stitch-members-{name}-{}", std::process::id()));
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
    let c = w.start().await;
    (w, c)
  }

  fn stitch(&self, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_stitch"))
      .arg("--data")
      .arg(&self.data)
      .args(args)
      .current_dir(&self.dir)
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

  async fn stop(&self) {
    let _ = self.stitch(&["node", "stop"]);
    let start = Instant::now();
    while Client::connect(&self.data).await.is_ok() {
      assert!(start.elapsed() < Duration::from_secs(30), "not stopped");
      tokio::time::sleep(Duration::from_millis(100)).await;
    }
  }

  async fn start(&self) -> Client {
    let _ = self.stitch(&["jobs"]);
    Client::connect(&self.data).await.unwrap()
  }

  fn spaces(&self) -> Vec<PathBuf> {
    let dir = std::fs::read_dir(self.data.join("spaces"));
    let index = std::fs::read_dir(self.data.join("spaces-index"));
    let all = dir.into_iter().chain(index).flatten().flatten();
    all.map(|e| e.path()).collect()
  }

  /// On one machine with no discovery a node started again is found by its
  /// new address: that of `of` (up), written down here (stopped).
  async fn knows(&self, of: &mut Client) {
    let t = invite(of).await;
    let ticket: SpaceInvite = t.ticket.parse().unwrap();
    let id = &t.space.id;
    std::fs::write(
      self.data.join("spaces").join(id).join("local/hints.json"),
      serde_json::to_vec(&ticket.endpoints).unwrap(),
    )
    .unwrap();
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
    Ok(Reply::Error(e)) => Err(e),
    Ok(other) => panic!("{other:?}"),
    Err(e) => Err(e.to_string()),
  }
}

fn space() -> String {
  SPACE.into()
}

async fn invite(c: &mut Client) -> Invited {
  let op = SpaceOp::Invite {
    space: space(),
    machine: false,
  };
  ask(c, op).await.unwrap()
}

async fn found(c: &mut Client) {
  let op = SpaceOp::Create {
    name: space(),
    as_name: "ada".into(),
  };
  let _: Value = ask(c, op).await.unwrap();
}

/// `by` lets `who` in.
async fn admit(by: &mut Client, who: &mut Client, name: &str) {
  let t = invite(by).await;
  let op = SpaceOp::Join {
    ticket: t.ticket,
    name: None,
    as_name: name.into(),
  };
  let j: JoinState = ask(who, op).await.unwrap();
  let start = Instant::now();
  let request = loop {
    let r: Vec<JoinRequest> = ask(by, SpaceOp::Requests { space: None }).await.unwrap();
    if let [one] = &r[..] {
      break one.request.clone();
    }
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", j.state);
    tokio::time::sleep(Duration::from_millis(100)).await;
  };
  let op = SpaceOp::Admit {
    request,
    yes: true,
    can_act: false,
  };
  let () = ask(by, op).await.unwrap();
  let j: JoinState = ask(who, SpaceOp::Joined { join: j.join }).await.unwrap();
  assert!(matches!(j.state, Joining::Joined(_)), "{j:?}");
}

async fn publish(c: &mut Client, text: &str) -> Result<String, String> {
  let op = SpaceOp::Draft {
    space: space(),
    text: text.into(),
    title: None,
    reply_to: None,
    attempt: false,
    commit: None,
  };
  let p: Preview = ask(c, op).await?;
  let op = SpaceOp::Publish {
    draft: p.draft,
    confirm: p.confirm,
  };
  ask::<Published>(c, op).await.map(|p| p.record)
}

async fn has(c: &mut Client, word: &str) -> bool {
  let op = SpaceOp::Search {
    space: space(),
    query: word.into(),
    limit: 10,
  };
  !ask::<Vec<Hit>>(c, op).await.unwrap().is_empty()
}

async fn sync(c: &mut Client) -> Vec<Synced> {
  ask(c, SpaceOp::Sync { space: space() }).await.unwrap()
}

/// Waits until `c` has `word`, asking the others.
async fn gets(c: &mut Client, word: &str) {
  let start = Instant::now();
  while !has(c, word).await {
    assert!(start.elapsed() < Duration::from_secs(20), "no `{word}`");
    let _ = sync(c).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
}

async fn show(c: &mut Client) -> SpaceInfo {
  ask(c, SpaceOp::Show { space: space() }).await.unwrap()
}

fn names(l: &[MemberLine]) -> Vec<&str> {
  let mut l: Vec<&str> = l.iter().map(|m| m.name.as_str()).collect();
  l.sort();
  l
}

fn admins(s: &SpaceInfo) -> Vec<&str> {
  let of = s.members.iter().filter(|m| s.admins.contains(&m.id));
  let mut l: Vec<&str> = of.map(|m| m.name.as_str()).collect();
  l.sort();
  l
}

/// Waits until `c`'s space is as `f` says.
async fn sees(c: &mut Client, f: impl Fn(&SpaceInfo) -> bool) -> SpaceInfo {
  let start = Instant::now();
  loop {
    let s = show(c).await;
    if f(&s) {
      return s;
    }
    assert!(start.elapsed() < Duration::from_secs(20), "{s:?}");
    let _ = sync(c).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
}

async fn look(c: &mut Client, change: &SpaceChange) -> Result<ChangePreview, String> {
  let op = SpaceOp::Change {
    space: space(),
    change: change.clone(),
  };
  ask(c, op).await
}

async fn make(c: &mut Client, change: &SpaceChange, confirm: &str) -> Result<Changed, String> {
  let op = SpaceOp::Make {
    space: space(),
    change: change.clone(),
    confirm: confirm.into(),
  };
  ask(c, op).await
}

/// Looked at, and done as shown.
async fn does(c: &mut Client, change: SpaceChange) -> (ChangePreview, Changed) {
  let p = look(c, &change).await.unwrap();
  let done = make(c, &change, &p.confirm).await.unwrap();
  (p, done)
}

fn remove(who: &str) -> SpaceChange {
  SpaceChange::Remove { member: who.into() }
}

fn add(who: &str) -> SpaceChange {
  SpaceChange::AdminAdd { member: who.into() }
}

fn drop_admin(who: &str) -> SpaceChange {
  SpaceChange::AdminDrop { member: who.into() }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_removed_while_away_gets_nothing_new_and_the_rest_keep_what_they_wrote() {
  if stitch_node::sandbox::confined_here() {
    // The node would refuse this process as a thread's command.
    return;
  }
  let (one, mut ada) = World::new("rm1").await;
  let (two, mut bea) = World::new("rm2").await;
  let (three, mut cyd) = World::new("rm3").await;
  found(&mut ada).await;
  admit(&mut ada, &mut bea, "bea").await;
  admit(&mut ada, &mut cyd, "cyd").await;
  // Bea publishes what she previewed: were cyd's admission to reach her
  // between the two, the node would rightly ask her to preview again.
  sees(&mut bea, |s| s.members.len() == 3).await;
  publish(&mut bea, "The timer dangles, says bea")
    .await
    .unwrap();
  gets(&mut ada, "dangles").await;
  gets(&mut cyd, "dangles").await;
  two.stop().await;

  // An admin's, and approved as shown.
  let e = look(&mut cyd, &remove("bea")).await.unwrap_err();
  assert!(e.contains("only an admin"), "{e}");
  let e = look(&mut ada, &remove("ada")).await.unwrap_err();
  assert!(e.contains("leave"), "{e}");
  // Who cannot be asked for what they have of hers is said.
  three.stop().await;
  let p = look(&mut ada, &remove("bea")).await.unwrap();
  assert_eq!(names(&p.unasked), ["cyd"]);
  let mut cyd = three.start().await;
  while sync(&mut cyd).await.iter().all(|s| s.error.is_some()) {
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
  let p = look(&mut ada, &remove("bea")).await.unwrap();
  assert_eq!((p.who.name.as_str(), p.stays, p.cut), ("bea", 1, 0));
  assert!(p.unasked.is_empty(), "{:?}", p.unasked);
  let said = p.notice.join(" ");
  assert!(said.contains("They keep what they already have"), "{said}");
  let e = make(&mut ada, &remove("bea"), "00").await.unwrap_err();
  assert!(e.contains("look at it again"), "{e}");
  let e = make(&mut ada, &remove("cyd"), &p.confirm)
    .await
    .unwrap_err();
  assert!(e.contains("not asked"), "{e}");
  // In a terminal only.
  let said = one.stitch(&["space", "remove", SPACE, "bea"]);
  assert!(said.contains("asks a person"), "{said}");
  assert_eq!(show(&mut ada).await.members.len(), 3);
  let done = make(&mut ada, &remove("bea"), &p.confirm).await.unwrap();
  assert_eq!(names(&done.told), ["cyd"], "{done:?}");

  // Cyd heard at once; what bea wrote stands.
  let s = show(&mut cyd).await;
  assert_eq!(names(&s.members), ["ada", "cyd"]);
  assert!(s.gone.len() == 1 && s.gone[0].removed && s.gone[0].member.name == "bea");
  assert!(has(&mut ada, "dangles").await && has(&mut cyd, "dangles").await);

  // Bea comes back, not knowing: nothing goes to her or comes from her.
  let mut bea = two.start().await;
  publish(&mut ada, "Said without her").await.unwrap();
  gets(&mut cyd, "without").await;
  publish(&mut bea, "Said to nobody").await.unwrap();
  for s in sync(&mut bea).await {
    assert!(s.error.is_some(), "{s:?}");
  }
  tokio::time::sleep(A_WHILE).await;
  assert!(!has(&mut bea, "without").await);
  assert!(has(&mut bea, "dangles").await, "she keeps what she has");
  assert!(!has(&mut ada, "nobody").await && !has(&mut cyd, "nobody").await);

  // So it stays, over restarts of who removed her and who heard.
  one.stop().await;
  three.stop().await;
  let mut ada = one.start().await;
  three.knows(&mut ada).await;
  let mut cyd = three.start().await;
  publish(&mut ada, "After the restart").await.unwrap();
  gets(&mut cyd, "restart").await;
  for c in [&mut ada, &mut cyd] {
    assert_eq!(names(&show(c).await.members), ["ada", "cyd"]);
    assert!(has(c, "dangles").await && !has(c, "nobody").await);
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_admin_lets_people_in_alone_and_they_outlast_that_admin() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (one, mut ada) = World::new("adm1").await;
  let (two, mut bea) = World::new("adm2").await;
  let (three, mut cyd) = World::new("adm3").await;
  found(&mut ada).await;
  admit(&mut ada, &mut bea, "bea").await;
  let s = show(&mut ada).await;
  assert_eq!(admins(&s), ["ada"]);
  assert!(s.notes.iter().any(|n| n.contains("second one")), "{s:?}");
  let op = SpaceOp::Invite {
    space: space(),
    machine: false,
  };
  let e = ask::<Invited>(&mut bea, op).await.unwrap_err();
  assert!(e.contains("admin"), "{e}");
  let e = look(&mut ada, &drop_admin("ada")).await.unwrap_err();
  assert!(e.contains("make another one first"), "{e}");

  let (p, done) = does(&mut ada, add("bea")).await;
  assert_eq!(names(&p.admins), ["ada", "bea"]);
  assert_eq!(names(&done.told), ["bea"], "{done:?}");
  let s = show(&mut bea).await;
  assert_eq!(admins(&s), ["ada", "bea"]);
  assert!(!s.notes.iter().any(|n| n.contains("second one")), "{s:?}");
  let said = two.stitch(&["space", "show", SPACE]);
  assert!(said.matches(", admin").count() == 2, "{said}");
  let e = look(&mut ada, &add("bea")).await.unwrap_err();
  assert!(e.contains("already"), "{e}");

  // The founder is off; the second admin, started again, lets cyd in.
  one.stop().await;
  two.stop().await;
  let mut bea = two.start().await;
  admit(&mut bea, &mut cyd, "cyd").await;
  publish(&mut cyd, "Hello from cyd").await.unwrap();
  gets(&mut bea, "Hello").await;

  // The founder comes back, hears of cyd, and removes who let them in.
  one.knows(&mut bea).await;
  let mut ada = one.start().await;
  sees(&mut ada, |s| s.members.len() == 3).await;
  gets(&mut ada, "Hello").await;
  let (p, _) = does(&mut ada, remove("bea")).await;
  assert_eq!(names(&p.carried), ["cyd"]);
  assert_eq!(names(&p.admins), ["ada"]);
  let s = show(&mut ada).await;
  assert_eq!(
    (names(&s.members), admins(&s)),
    (vec!["ada", "cyd"], vec!["ada"])
  );
  assert!(!s.notes.iter().any(|n| n.contains("Cut off")), "{s:?}");
  let e = look(&mut bea, &remove("cyd")).await;
  assert!(
    sync(&mut bea).await.iter().any(|s| s.error.is_some()),
    "{e:?}"
  );

  // Cyd, who never met the founder, still works with them.
  three.stop().await;
  three.knows(&mut ada).await;
  let mut cyd = three.start().await;
  let s = sees(&mut cyd, |s| s.gone.iter().any(|g| g.removed)).await;
  assert_eq!(names(&s.members), ["ada", "cyd"]);
  publish(&mut cyd, "Still working").await.unwrap();
  gets(&mut ada, "Still").await;
  publish(&mut ada, "And so do I").await.unwrap();
  gets(&mut cyd, "And").await;
  one.stop().await;
  let mut ada = one.start().await;
  assert_eq!(names(&show(&mut ada).await.members), ["ada", "cyd"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn who_leaves_is_seen_to_have_and_nothing_is_left_on_their_node() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (one, mut ada) = World::new("lv1").await;
  let (two, mut bea) = World::new("lv2").await;
  let (three, mut cyd) = World::new("lv3").await;
  found(&mut ada).await;
  admit(&mut ada, &mut bea, "bea").await;
  admit(&mut ada, &mut cyd, "cyd").await;
  publish(&mut cyd, "Written by cyd").await.unwrap();

  // The only admin does not go, told or not.
  for change in [SpaceChange::Leave, SpaceChange::Forget] {
    let e = look(&mut ada, &change).await.unwrap_err();
    assert!(e.contains("make another one first"), "{e}");
  }
  let said = three.stitch(&["space", "leave", SPACE]);
  assert!(said.contains("asks a person"), "{said}");

  let (p, done) = does(&mut cyd, SpaceChange::Leave).await;
  assert!(p.notice.join(" ").contains("stays with the space"), "{p:?}");
  assert!(done.gone && !done.waits, "{done:?}");
  assert_eq!(names(&done.told), ["ada"]);
  let l: Vec<SpaceLine> = ask(&mut cyd, SpaceOp::List).await.unwrap();
  assert!(l.is_empty(), "{l:?}");
  assert!(three.spaces().is_empty(), "{:?}", three.spaces());
  let s = sees(&mut ada, |s| s.members.len() == 2).await;
  assert!(s.gone.len() == 1 && !s.gone[0].removed, "{s:?}");
  gets(&mut ada, "Written").await;
  sees(&mut bea, |s| s.members.len() == 2).await;
  three.stop().await;
  let mut cyd = three.start().await;
  let l: Vec<SpaceLine> = ask(&mut cyd, SpaceOp::List).await.unwrap();
  assert!(l.is_empty() && three.spaces().is_empty());

  // The founder, whose admissions others hang on: another admin takes
  // them over first.
  does(&mut ada, add("bea")).await;
  let e = look(&mut ada, &SpaceChange::Leave).await.unwrap_err();
  assert!(e.contains("admin drop \"Night race\" ada"), "{e}");
  let (p, _) = does(&mut bea, drop_admin("ada")).await;
  assert_eq!(names(&p.carried), ["ada", "bea"]);
  sees(&mut ada, |s| s.admins.len() == 1).await;
  let (_, done) = does(&mut ada, SpaceChange::Leave).await;
  assert!(done.gone && names(&done.told) == ["bea"], "{done:?}");
  let s = sees(&mut bea, |s| s.members.len() == 1).await;
  assert_eq!(s.gone.len(), 2);
  assert!(has(&mut bea, "Written").await);

  // Alone, it is deleted.
  two.stop().await;
  let mut bea = two.start().await;
  let (p, done) = does(&mut bea, SpaceChange::Leave).await;
  assert!(p.notice[0].contains("deleted"), "{p:?}");
  assert!(done.gone && two.spaces().is_empty());
  // And one can be made again.
  found(&mut ada).await;
  assert_eq!(one.spaces().len(), 2);
  assert!(publish(&mut ada, "Anew").await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn leaving_waits_for_someone_to_be_told() {
  if stitch_node::sandbox::confined_here() {
    return;
  }
  let (one, mut ada) = World::new("wait1").await;
  let (two, mut bea) = World::new("wait2").await;
  found(&mut ada).await;
  admit(&mut ada, &mut bea, "bea").await;
  one.stop().await;
  publish(&mut bea, "Only bea has this").await.unwrap();
  let (_, done) = does(&mut bea, SpaceChange::Leave).await;
  assert!(done.waits && !done.gone, "{done:?}");
  assert_eq!(done.untold.len(), 1);
  let s = show(&mut bea).await;
  assert!(s.leaving && has(&mut bea, "Only").await, "{s:?}");
  let e = publish(&mut bea, "More").await.unwrap_err();
  assert!(e.contains("leaving"), "{e}");

  // Ada is back; bea's node, started again, finishes by itself, and what
  // only it had was given first.
  two.stop().await;
  let mut ada = one.start().await;
  two.knows(&mut ada).await;
  let mut bea = two.start().await;
  let start = Instant::now();
  while !two.spaces().is_empty() {
    assert!(start.elapsed() < Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(200)).await;
  }
  let l: Vec<SpaceLine> = ask(&mut bea, SpaceOp::List).await.unwrap();
  assert!(l.is_empty());
  let s = show(&mut ada).await;
  assert!(s.gone.len() == 1 && !s.gone[0].removed, "{s:?}");
  assert!(has(&mut ada, "Only").await);

  // Told, then stopped before it was deleted: deleted at the next start.
  one.stop().await;
  let space = one
    .spaces()
    .into_iter()
    .find(|p| p.parent().unwrap().ends_with("spaces"));
  std::fs::write(
    space.unwrap().join("local/leaving.json"),
    json!({"sent": [], "told": true}).to_string(),
  )
  .unwrap();
  let mut ada = one.start().await;
  let start = Instant::now();
  while !one.spaces().is_empty() {
    assert!(start.elapsed() < Duration::from_secs(20));
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  let l: Vec<SpaceLine> = ask(&mut ada, SpaceOp::List).await.unwrap();
  assert!(l.is_empty());
}
