//! deploy/node/self-update.sh against a git repository of its own (Stitch
//! with an origin; Otter and engram as its Cargo.lock pins them), a
//! `stitch` and a `just` that only say what they are asked: it builds only
//! what origin's branch has (not a main ahead or diverged, not while `just
//! dev-link` is active), remembers a failed build, promotes the exact
//! commit once healthy, and tries TestFlight again until it uploaded. And
//! the move from three checkouts (Stitch, ../otter, ../engram): the script
//! installed before it runs once more, and hands over to this one. The app
//! in its own checkout (STITCH_APP): held to the same rules, promoted with
//! Stitch, its justfile run by path for TestFlight.

use std::path::{Path, PathBuf};
use std::process::Command;

struct World {
  root: PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> String {
  let out = Command::new("git")
    .arg("-C")
    .arg(dir)
    .args(args)
    .env("GIT_AUTHOR_NAME", "t")
    .env("GIT_AUTHOR_EMAIL", "t@t")
    .env("GIT_COMMITTER_NAME", "t")
    .env("GIT_COMMITTER_EMAIL", "t@t")
    .output()
    .unwrap();
  assert!(
    out.status.success(),
    "git {args:?}: {}",
    String::from_utf8_lossy(&out.stderr)
  );
  String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write(p: &Path, text: &str, exec: bool) {
  std::fs::create_dir_all(p.parent().unwrap()).unwrap();
  std::fs::write(p, text).unwrap();
  if exec {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
  }
}

const STITCH: &str = r#"#!/bin/sh
[ "$1" = --version ] && { echo "stitch 0.1.0 (@LABEL@)"; exit 0; }
p=
for a in "$@"; do
  # $HOME/healthy: the seconds healthy (empty: forever).
  if [ "$p" = --healthy-for ]; then
    [ -f "$HOME/healthy" ] || exit 1
    s=$(cat "$HOME/healthy")
    [ -z "$s" ] || [ "$s" -ge "$a" ]
    exit $?
  fi
  p=$a
  [ "$a" = notify ] && { echo "$*" >> "$HOME/notify.log"; exit 0; }
done
exit 0
"#;

const INSTALL: &str = r#"#!/bin/sh
# The build: fails when asked to, else a `stitch` that says its label, as
# the real build does (build.rs, tools/build-label.sh).
[ -f "$HOME/fail-build" ] && { echo "build failed"; exit 1; }
l="$(tools/build-label.sh .)"
mkdir -p "$HOME/.cargo/bin"
sed "s/@LABEL@/$l/" "$HOME/stitch.in" > "$HOME/.cargo/bin/stitch"
chmod +x "$HOME/.cargo/bin/stitch"
echo "built $l"
"#;

const JUST: &str = r#"#!/bin/sh
echo "$* (STITCH_DIR=$STITCH_DIR)" >> "$HOME/just.log"
for a in "$@"; do
  [ "$a" = testflight ] && [ -f "$HOME/tf-fail" ] && exit 1
done
exit 0
"#;

/// A Cargo.lock that pins Otter and engram, as the real one does.
fn lock(otter: &str, engram: &str) -> String {
  format!(
    "version = 4\n\n[[package]]\nname = \"engram\"\nversion = \"0.1.0\"\nsource = \"git+https://github.com/sinkingsugar/engram#{engram}\"\n\n[[package]]\nname = \"otter-core\"\nversion = \"0.1.0\"\nsource = \"git+https://github.com/sinkingsugar/otter#{otter}\"\n"
  )
}

const OTTER_PIN: &str = "b3d75c341bdf7e0777241113072a3ebeefacc287";
const ENGRAM_PIN: &str = "a0087077e7c77abd6e503c5b746e398444a5f417";

impl World {
  /// Stitch alone, as it is now.
  fn new(name: &str) -> World {
    World::with(name, &["stitch"])
  }

  /// The repositories named, each with an origin; Stitch's with the real
  /// tools/build-label.sh and a Cargo.lock pinning Otter and engram.
  fn with(name: &str, repos: &[&str]) -> World {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
      .join(format!("stitch-selfupdate-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    write(&home.join("stitch.in"), STITCH, false);
    write(&home.join(".local/bin/just"), JUST, true);
    let w = World { root };
    for &name in repos {
      let origin = w.root.join(format!("origin/{name}.git"));
      std::fs::create_dir_all(&origin).unwrap();
      git(&origin, &["init", "--bare", "-q", "-b", "main"]);
      let dir = w.dir(name);
      std::fs::create_dir_all(&dir).unwrap();
      git(&dir, &["init", "-q", "-b", "main"]);
      git(&dir, &["remote", "add", "origin", origin.to_str().unwrap()]);
      write(&dir.join("README"), name, false);
      if name == "stitch" {
        write(&dir.join("deploy/node/install.sh"), INSTALL, true);
        let label = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/build-label.sh");
        write(
          &dir.join("tools/build-label.sh"),
          &std::fs::read_to_string(label).unwrap(),
          true,
        );
        write(&dir.join("Cargo.lock"), &lock(OTTER_PIN, ENGRAM_PIN), false);
      }
      git(&dir, &["add", "-A"]);
      git(&dir, &["commit", "-q", "-m", "start"]);
      git(&dir, &["push", "-q", "origin", "main"]);
    }
    w
  }

  fn dir(&self, name: &str) -> PathBuf {
    self.root.join("devel").join(name)
  }

  fn home(&self) -> PathBuf {
    self.root.join("home")
  }

  /// A commit on origin's main (through a clone of its own).
  fn upstream(&self, name: &str, file: &str, message: &str) -> String {
    let clone = self.root.join(format!("upstream-{name}"));
    if !clone.exists() {
      let origin = self.root.join(format!("origin/{name}.git"));
      git(
        &self.root,
        &[
          "clone",
          "-q",
          origin.to_str().unwrap(),
          clone.to_str().unwrap(),
        ],
      );
    }
    git(&clone, &["pull", "-q", "origin", "main"]);
    write(&clone.join(file), message, false);
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "-q", "-m", message]);
    git(&clone, &["push", "-q", "origin", "main"]);
    git(&clone, &["rev-parse", "HEAD"])
  }

  fn run(&self, env: &[(&str, &str)], args: &[&str]) -> String {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/node/self-update.sh");
    self.run_script(&script, env, args)
  }

  fn run_script(&self, script: &Path, env: &[(&str, &str)], args: &[&str]) -> String {
    let out = Command::new("bash")
      .arg(script)
      .args(args)
      .env("HOME", self.home())
      .env("CARGO_HOME", self.home().join(".cargo"))
      .env("STITCH_CHECKOUT", self.dir("stitch"))
      .env("STITCH_DATA", self.root.join("data"))
      .env("STITCH_UPDATE_SETTLE", "0")
      .env("GIT_AUTHOR_NAME", "t")
      .env("GIT_AUTHOR_EMAIL", "t@t")
      .env("GIT_COMMITTER_NAME", "t")
      .env("GIT_COMMITTER_EMAIL", "t@t")
      .envs(env.iter().copied())
      .output()
      .unwrap();
    format!(
      "{}{}",
      String::from_utf8_lossy(&out.stdout),
      String::from_utf8_lossy(&out.stderr)
    )
  }

  fn installed(&self) -> String {
    std::fs::read_to_string(self.home().join(".cargo/bin/stitch")).unwrap_or_default()
  }

  /// The trial began `secs` ago (the time the script reads it by: `at=`,
  /// or the older format's line of digits).
  fn age_trial(&self, secs: u64) {
    let path = self.home().join(".cache/stitch-self-update.trial");
    let text = std::fs::read_to_string(&path).unwrap();
    let then = std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .unwrap()
      .as_secs()
      - secs;
    let text: Vec<String> = text
      .lines()
      .map(|l| {
        if l.starts_with("at=") {
          format!("at={then}")
        } else if !l.is_empty() && l.chars().all(|c| c.is_ascii_digit()) {
          then.to_string()
        } else {
          l.to_owned()
        }
      })
      .collect();
    std::fs::write(&path, text.join("\n") + "\n").unwrap();
  }

  fn trial(&self) -> String {
    std::fs::read_to_string(self.home().join(".cache/stitch-self-update.trial")).unwrap_or_default()
  }

  fn branch(&self, name: &str, branch: &str) -> Option<String> {
    let origin = self.root.join(format!("origin/{name}.git"));
    Command::new("git")
      .arg("-C")
      .arg(origin)
      .args(["rev-parse", "--verify", "--quiet", branch])
      .output()
      .ok()
      .filter(|o| o.status.success())
      .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
  }
}

impl Drop for World {
  fn drop(&mut self) {
    let _ = std::fs::remove_dir_all(&self.root);
  }
}

#[test]
fn self_update_builds_only_origin_and_promotes_what_ran_healthy() {
  let w = World::with("rollout", &["stitch", "app"]);
  let promote = [("STITCH_PROMOTE", "fleet")];

  // A first run: built and installed.
  let out = w.run(&promote, &[]);
  assert!(out.contains("installed: none"), "{out}");
  let out = w.run(&promote, &[]);
  assert!(out.contains("not promoting yet"), "{out}");
  let head = git(&w.dir("stitch"), &["rev-parse", "--short=12", "HEAD"]);
  assert!(w.installed().contains(&head), "{out}");
  assert_eq!(w.branch("stitch", "fleet"), None);

  // The label: Stitch's commit, Otter's and engram's pins.
  assert!(
    w.installed().contains(&format!(
      "{head} otter {} engram {}",
      &OTTER_PIN[..12],
      &ENGRAM_PIN[..12]
    )),
    "{}",
    w.installed()
  );

  // Healthy for its trial: the exact commit promoted.
  write(&w.home().join("healthy"), "", false);
  w.age_trial(2000);
  let out = w.run(&promote, &[]);
  assert!(out.contains("up to date"), "{out}");
  assert_eq!(
    w.branch("stitch", "fleet"),
    Some(git(&w.dir("stitch"), &["rev-parse", "HEAD"])),
    "{out}"
  );

  // A pin moved on origin (`just bump-otter`): built, and its label says so.
  w.upstream(
    "stitch",
    "Cargo.lock",
    &lock("1111111111112222222222223333333333334444", ENGRAM_PIN),
  );
  let out = w.run(&[], &[]);
  assert!(out.contains("built "), "{out}");
  assert!(
    w.installed().contains("otter 111111111111 engram"),
    "{}",
    w.installed()
  );
  let out = w.run(&[], &[]);
  assert!(out.contains("up to date"), "{out}");

  // `just dev-link` active: not built, said.
  write(
    &w.dir("stitch").join(".cargo/dev-link.toml"),
    "# link otter /x\n",
    false,
  );
  w.upstream("stitch", "README", "while linked");
  let before = w.installed();
  let out = w.run(&[], &[]);
  assert!(out.contains("dev-link is active"), "{out}");
  assert_eq!(w.installed(), before);
  std::fs::remove_file(w.dir("stitch").join(".cargo/dev-link.toml")).unwrap();
  let out = w.run(&[], &[]);
  assert!(out.contains("built "), "{out}");

  // A main ahead of origin (a commit of its own) is not built.
  write(&w.dir("stitch").join("local"), "mine", false);
  git(&w.dir("stitch"), &["add", "-A"]);
  git(&w.dir("stitch"), &["commit", "-q", "-m", "local work"]);
  let before = w.installed();
  let out = w.run(&[], &[]);
  assert!(out.contains("has commits origin/main has not"), "{out}");
  assert_eq!(w.installed(), before);
  // Diverged: said, nothing built.
  w.upstream("stitch", "up", "upstream work");
  let out = w.run(&[], &[]);
  assert!(out.contains("have diverged"), "{out}");
  assert_eq!(w.installed(), before);
  git(&w.dir("stitch"), &["reset", "-q", "--hard", "origin/main"]);

  // A build that fails is not tried again until a commit moves.
  write(&w.home().join("fail-build"), "", false);
  let out = w.run(&[], &[]);
  assert!(out.contains("failed"), "{out}");
  let out = w.run(&[], &[]);
  assert!(
    out.contains("not tried again until a commit moves"),
    "{out}"
  );
  std::fs::remove_file(w.home().join("fail-build")).unwrap();
  let out = w.run(&[], &["--force"]);
  assert!(out.contains("built "), "{out}");

  // Whatever origin's main holds is installed (what lands there was
  // approved there): a change to deploy/ included.
  w.upstream("stitch", "deploy/node/extra.sh", "landed");
  let out = w.run(&[], &[]);
  assert!(out.contains("built "), "{out}");

  // TestFlight: tried until it uploaded this commit, 3 times at most; the
  // app checkout's justfile, by path, against this checkout.
  let app = w.dir("app");
  let app = app.to_str().unwrap();
  let tf = [
    ("STITCH_TESTFLIGHT", "1"),
    ("STITCH_TESTFLIGHT_BACKOFF", "0"),
    ("STITCH_APP", app),
  ];
  let _ = w.run(&[], &[]);
  write(&w.home().join("tf-fail"), "", false);
  let out = w.run(&tf, &[]);
  assert!(out.contains("testflight failed (1 of 3)"), "{out}");
  std::fs::remove_file(w.home().join("tf-fail")).unwrap();
  let out = w.run(&tf, &[]);
  assert!(!out.contains("testflight failed"), "{out}");
  let log = std::fs::read_to_string(w.home().join("just.log")).unwrap();
  let core = w.dir("stitch");
  assert!(
    log.contains(&format!(
      "-f {app}/justfile testflight (STITCH_DIR={})",
      core.display()
    )),
    "{log}"
  );
  let uploads = log.matches("testflight").count();
  let _ = w.run(&tf, &[]);
  let log = std::fs::read_to_string(w.home().join("just.log")).unwrap();
  assert_eq!(log.matches("testflight").count(), uploads, "{log}");
  // A commit that never uploads: 3 tries, then the user is told.
  w.upstream("stitch", "README", "next");
  let _ = w.run(&[], &[]);
  write(&w.home().join("tf-fail"), "", false);
  for _ in 0..5 {
    let _ = w.run(&tf, &[]);
  }
  let log = std::fs::read_to_string(w.home().join("just.log")).unwrap();
  assert_eq!(log.matches("testflight").count(), uploads + 3, "{log}");
  let told = std::fs::read_to_string(w.home().join(".cache/stitch-self-update.notified")).unwrap();
  assert!(told.contains("testflight"), "{told}");

  // The app moved alone: a new pair, uploaded (no build of Stitch).
  std::fs::remove_file(w.home().join("tf-fail")).unwrap();
  let before = std::fs::read_to_string(w.home().join("just.log"))
    .unwrap()
    .matches("testflight")
    .count();
  w.upstream("app", "README", "app change");
  let out = w.run(&tf, &[]);
  assert!(out.contains("up to date"), "{out}");
  let log = std::fs::read_to_string(w.home().join("just.log")).unwrap();
  assert_eq!(
    log.matches("testflight").count(),
    before + 1,
    "{out}\n{log}"
  );
  assert_eq!(
    git(app.as_ref(), &["rev-parse", "HEAD"]),
    w.branch("app", "main").unwrap()
  );

  // Promoted with Stitch, the app's exact commit too, once its trial (begun
  // when it moved alone) passed.
  let out = w.run(&[("STITCH_PROMOTE", "fleet"), ("STITCH_APP", app)], &[]);
  assert!(out.contains("not promoting yet"), "{out}");
  assert_eq!(w.branch("app", "fleet"), None, "{out}");
  w.age_trial(2000);
  let out = w.run(&[("STITCH_PROMOTE", "fleet"), ("STITCH_APP", app)], &[]);
  assert_eq!(
    w.branch("app", "fleet"),
    Some(git(app.as_ref(), &["rev-parse", "HEAD"])),
    "{out}"
  );
  // The next node follows `fleet`: the app's checkout follows its `fleet`
  // too (promoted with the core, docs/self-improve.md §6).
  let out = w.run(&[("STITCH_FOLLOW", "fleet"), ("STITCH_APP", app)], &[]);
  assert!(
    out.contains(&format!(
      "following origin/fleet (app: {app}, origin/fleet)"
    )),
    "{out}"
  );
}

#[test]
fn a_plain_testflight_without_an_app_checkout_says_there_is_none() {
  // Installed with `--testflight` alone (STITCH_TESTFLIGHT=1, no
  // STITCH_APP): no directory is guessed, even with an app checkout beside
  // this one; told, nothing run.
  let w = World::with("tf-none", &["stitch", "app"]);
  write(&w.home().join("healthy"), "", false);
  let tf = [
    ("STITCH_TESTFLIGHT", "1"),
    ("STITCH_TESTFLIGHT_BACKOFF", "0"),
  ];
  let _ = w.run(&tf, &[]);
  let out = w.run(&tf, &[]);
  assert!(out.contains("TestFlight: no app checkout"), "{out}");
  assert!(!w.home().join("just.log").exists(), "{out}");
}

#[test]
fn self_update_tells_once_when_a_worked_in_checkout_holds_it_back() {
  let w = World::new("stuck");
  let stuck = [("STITCH_STUCK_AFTER", "0")];
  let notices = || std::fs::read_to_string(w.home().join("notify.log")).unwrap_or_default();
  let _ = w.run(&[], &[]);
  assert!(!w.installed().is_empty());

  // The installed script follows the one origin has.
  let script = w.home().join(".local/bin/stitch-self-update");
  write(&script, "old", true);
  w.upstream("stitch", "deploy/node/self-update.sh", "new");
  let out = w.run(&[], &[]);
  assert!(out.contains("self-update script refreshed"), "{out}");
  assert_eq!(std::fs::read_to_string(&script).unwrap(), "new");

  // On a branch while origin/main has nothing new: said, nobody told.
  git(&w.dir("stitch"), &["checkout", "-q", "-b", "feature"]);
  let out = w.run(&stuck, &[]);
  assert!(out.contains("not main: not updating"), "{out}");
  assert_eq!(notices(), "");

  // origin/main moves on: told, once.
  w.upstream("stitch", "up", "upstream work");
  let out = w.run(&stuck, &[]);
  assert!(out.contains("stuck: told the user"), "{out}");
  let _ = w.run(&stuck, &[]);
  assert_eq!(notices().matches("notify").count(), 1, "{}", notices());
  assert!(notices().contains("is on feature"), "{}", notices());

  // Back on main: updated, and a later stall is told again.
  git(&w.dir("stitch"), &["checkout", "-q", "main"]);
  let out = w.run(&stuck, &[]);
  assert!(out.contains("built "), "{out}");
  assert!(!w.home().join(".cache/stitch-self-update.skipping").exists());
  write(&w.dir("stitch").join("local"), "mine", false);
  git(&w.dir("stitch"), &["add", "-A"]);
  git(&w.dir("stitch"), &["commit", "-q", "-m", "local work"]);
  w.upstream("stitch", "up2", "more upstream work");
  let out = w.run(&stuck, &[]);
  assert!(out.contains("have diverged"), "{out}");
  assert_eq!(notices().matches("notify").count(), 2, "{}", notices());
}

/// The move from three checkouts: a node's installed script is the one
/// that followed Stitch, ../otter and ../engram (and labelled builds with
/// their HEADs). Its next run sees the new commit on origin: it refreshes
/// itself to this script, builds once (the new install.sh, Cargo.lock's
/// pins), and from then on this script is the one that runs, with no
/// second build, whether or not the checkouts beside it are at the pins.
#[test]
fn the_three_checkout_script_hands_over_once() {
  for at_pins in [true, false] {
    let w = World::with(
      if at_pins {
        "handover-pins"
      } else {
        "handover-moved"
      },
      &["stitch", "otter", "engram"],
    );
    let promote = [("STITCH_PROMOTE", "fleet")];
    // As it was: installed by the old script, labelled with the HEADs of
    // the checkouts beside Stitch.
    let otter = git(&w.dir("otter"), &["rev-parse", "HEAD"]);
    let engram = git(&w.dir("engram"), &["rev-parse", "HEAD"]);
    let old_label = format!(
      "{} otter {} engram {}",
      git(&w.dir("stitch"), &["rev-parse", "--short=12", "HEAD"]),
      &otter[..12],
      &engram[..12]
    );
    write(
      &w.home().join(".cargo/bin/stitch"),
      &STITCH.replace("@LABEL@", &old_label),
      true,
    );
    let old =
      Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/self-update-three-checkouts.sh");
    let installed_script = w.home().join(".local/bin/stitch-self-update");
    write(
      &installed_script,
      &std::fs::read_to_string(&old).unwrap(),
      true,
    );

    // What lands: this script, and a Cargo.lock pinning Otter and engram
    // (at the checkouts' HEADs, or elsewhere).
    let new = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/node/self-update.sh");
    let new = std::fs::read_to_string(new).unwrap();
    w.upstream("stitch", "deploy/node/self-update.sh", &new);
    let pins = if at_pins {
      lock(&otter, &engram)
    } else {
      lock(
        "5555555555556666666666667777777777778888",
        "9999999999990000000000001111111111112222",
      )
    };
    let head = w.upstream("stitch", "Cargo.lock", &pins);

    // The old script's last run: refreshed, built, installed.
    let out = w.run_script(&installed_script, &promote, &[]);
    assert!(out.contains("self-update script refreshed"), "{out}");
    assert!(out.contains("built "), "{out}");
    assert_eq!(std::fs::read_to_string(&installed_script).unwrap(), new);
    assert!(w.installed().contains(&head[..12]), "{}", w.installed());

    // This script from then on: up to date, nothing built again, and a
    // promotion of Stitch's commit alone.
    let out = w.run_script(&installed_script, &promote, &[]);
    assert!(out.contains("up to date"), "{out}");
    assert!(!out.contains("built "), "{out}");
    write(&w.home().join("healthy"), "", false);
    let out = w.run_script(&installed_script, &promote, &[]);
    assert!(out.contains("up to date"), "{out}");
    assert_eq!(w.branch("stitch", "fleet"), Some(head.clone()), "{out}");
    assert_eq!(w.branch("otter", "fleet"), None, "{out}");

    // The checkouts beside it no longer count: one on a branch of its own
    // holds nothing back.
    git(&w.dir("otter"), &["checkout", "-q", "-b", "mine"]);
    w.upstream("stitch", "README", "after");
    let out = w.run_script(&installed_script, &[], &[]);
    assert!(out.contains("built "), "{out}");
  }
}

/// tools/build-label.sh (the shell's builds, the self-update) says what
/// build.rs says: the same pins, from the same Cargo.lock.
#[test]
fn build_label_script_agrees_with_build_rs() {
  if std::env::var_os("STITCH_BUILD").is_some() {
    return; // the label was given, not computed
  }
  let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
  let out = Command::new("bash")
    .arg(root.join("tools/build-label.sh"))
    .arg(&root)
    .output()
    .unwrap();
  assert!(out.status.success());
  let script = String::from_utf8_lossy(&out.stdout).trim().to_owned();
  // Stitch's own commit may have moved since this was built; the rest not.
  let rest = |l: &str| {
    l.split_once(' ')
      .map(|(_, r)| r.to_owned())
      .unwrap_or_default()
  };
  let built = env!("STITCH_BUILD");
  assert_eq!(
    rest(&script),
    rest(built),
    "script: {script}; build.rs: {built}"
  );
  assert!(rest(built).starts_with("otter "), "{built}");
  assert!(rest(built).contains(" engram "), "{built}");
}

/// A node following `fleet` whose main is ahead of origin/fleet only by
/// commits origin/main already has (a `git pull origin main`, a fast-forward
/// that was pushed) is put back on origin/fleet, the old head kept in
/// refs/stitch-update/main-before; commits origin has nowhere still stop it.
#[test]
fn a_followers_main_with_only_published_commits_is_put_back_on_its_branch() {
  let w = World::new("follow-published");
  let fleet = [("STITCH_FOLLOW", "fleet")];
  let stitch = w.dir("stitch");
  git(&stitch, &["push", "-q", "origin", "main:fleet"]);
  let on_fleet = git(&stitch, &["rev-parse", "HEAD"]);
  let ahead = w.upstream("stitch", "README", "main moved");
  git(&stitch, &["fetch", "-q", "origin"]);
  git(&stitch, &["reset", "-q", "--hard", "origin/main"]);
  assert_eq!(git(&stitch, &["rev-parse", "HEAD"]), ahead);

  let out = w.run(&fleet, &[]);
  assert!(out.contains("put main back on origin/fleet"), "{out}");
  assert!(w.installed().contains(&on_fleet[..12]), "{out}");
  assert_eq!(git(&stitch, &["rev-parse", "HEAD"]), on_fleet, "{out}");
  assert_eq!(
    git(&stitch, &["rev-parse", "refs/stitch-update/main-before"]),
    ahead
  );

  // A commit that is nowhere on origin: not touched, not built.
  git(&stitch, &["merge", "-q", "--ff-only", &ahead]);
  write(&stitch.join("local"), "mine", false);
  git(&stitch, &["add", "-A"]);
  git(&stitch, &["commit", "-q", "-m", "local work"]);
  let mine = git(&stitch, &["rev-parse", "HEAD"]);
  let before = w.installed();
  let out = w.run(&fleet, &["--force"]);
  assert!(out.contains("has commits origin/fleet has not"), "{out}");
  assert_eq!(w.installed(), before, "{out}");
  assert_eq!(git(&stitch, &["rev-parse", "HEAD"]), mine);
}

/// The canary's trial restarts with every main commit it installs, and the
/// next run comes after ~30 minutes, by when main has moved: a build in its
/// trial is finished (and promoted) before a newer main is taken.
#[test]
fn the_canary_finishes_a_trial_before_taking_a_newer_main() {
  let w = World::new("trial");
  let promote = [("STITCH_PROMOTE", "fleet")];
  let _ = w.run(&promote, &[]);
  let old = git(&w.dir("stitch"), &["rev-parse", "HEAD"]);
  let before = w.installed();
  assert!(before.contains(&old[..12]), "{before}");

  // Healthy, short of the trial; main moves: held, nothing promoted.
  write(&w.home().join("healthy"), "100", false);
  let new = w.upstream("stitch", "README", "main moved");
  let out = w.run(&promote, &[]);
  assert!(out.contains("holding "), "{out}");
  assert_eq!(w.installed(), before, "{out}");
  assert_eq!(w.branch("stitch", "fleet"), None, "{out}");

  // Past the trial: the old build is promoted, then the new main installed.
  write(&w.home().join("healthy"), "2000", false);
  w.age_trial(2000);
  let out = w.run(&promote, &[]);
  assert_eq!(w.branch("stitch", "fleet"), Some(old), "{out}");
  assert!(w.installed().contains(&new[..12]), "{out}");

  // Not healthy at all: nothing to finish, the new main is installed.
  std::fs::remove_file(w.home().join("healthy")).unwrap();
  let newer = w.upstream("stitch", "README", "again");
  let out = w.run(&promote, &[]);
  assert!(!out.contains("holding "), "{out}");
  assert!(w.installed().contains(&newer[..12]), "{out}");

  // A build that keeps restarting cannot hold main back for ever.
  write(&w.home().join("healthy"), "100", false);
  let last = w.upstream("stitch", "README", "and again");
  let out = w.run(
    &[("STITCH_PROMOTE", "fleet"), ("STITCH_TRIAL_HOLD", "0")],
    &[],
  );
  assert!(!out.contains("holding "), "{out}");
  assert!(w.installed().contains(&last[..12]), "{out}");
}

/// The app checkout rides along with the core (STITCH_APP). A commit landed
/// in the app alone is pulled with no build of the core (the app runs in no
/// node's build), begins a trial of its own, and is promoted once that
/// passed; the core moving alone, or both, as before. A trial file of the
/// older format, with lines of other output before it, is still read.
#[test]
fn an_app_commit_alone_has_a_trial_and_is_promoted() {
  let w = World::with("app-trial", &["stitch", "app"]);
  let app = w.dir("app");
  let env = [
    ("STITCH_PROMOTE", "fleet"),
    ("STITCH_APP", app.to_str().unwrap()),
  ];
  let fleet = |name: &str| w.branch(name, "fleet");
  write(&w.home().join("healthy"), "", false);

  let out = w.run(&env, &[]);
  assert!(out.contains("built "), "{out}");
  let c1 = w.branch("stitch", "main").unwrap();
  let a1 = w.branch("app", "main").unwrap();
  assert!(
    w.trial().contains(&format!("core={c1}\napp={a1}\n")),
    "{}",
    w.trial()
  );
  w.age_trial(2000);
  let out = w.run(&env, &[]);
  assert_eq!(
    (fleet("stitch"), fleet("app")),
    (Some(c1.clone()), Some(a1.clone())),
    "{out}"
  );
  // Nothing new: nothing pushed again.
  let out = w.run(&env, &[]);
  assert!(out.contains("promoted already"), "{out}");
  assert!(!out.contains(" to fleet"), "{out}");

  // The app alone: no build, a trial of its own, not promoted before it passed.
  let a2 = w.upstream("app", "README", "app 2");
  let out = w.run(&env, &[]);
  assert!(out.contains("up to date"), "{out}");
  assert!(!out.contains("built "), "{out}");
  assert!(out.contains("the app moved alone"), "{out}");
  assert!(w.trial().contains(&format!("app={a2}\n")), "{}", w.trial());
  let out = w.run(&env, &[]);
  assert!(out.contains("not promoting yet: the trial began"), "{out}");
  assert_eq!(fleet("app"), Some(a1.clone()), "{out}");
  // The app moves again during that trial: held until it is promoted.
  write(&w.home().join("healthy"), "100000", false);
  let a3 = w.upstream("app", "README", "app 3");
  w.age_trial(100);
  let out = w.run(&env, &[]);
  assert!(out.contains("holding the app's"), "{out}");
  assert!(w.trial().contains(&format!("app={a2}\n")), "{}", w.trial());
  // Passed: the app's trial commit promoted (the core's unchanged), and the
  // next one's trial begins.
  w.age_trial(2000);
  let out = w.run(&env, &[]);
  assert_eq!(
    (fleet("stitch"), fleet("app")),
    (Some(c1.clone()), Some(a2.clone())),
    "{out}"
  );
  assert!(
    w.trial().contains(&format!("app={a3}\n")),
    "{out}\n{}",
    w.trial()
  );
  w.age_trial(2000);
  let out = w.run(&env, &[]);
  assert_eq!(fleet("app"), Some(a3.clone()), "{out}");

  // The core alone: built, its trial, the core promoted after it.
  let c2 = w.upstream("stitch", "README", "core 2");
  let out = w.run(&env, &[]);
  assert!(out.contains("built "), "{out}");
  assert!(
    w.trial().contains(&format!("core={c2}\napp={a3}\n")),
    "{}",
    w.trial()
  );
  let _ = w.run(&env, &[]);
  assert_eq!(fleet("stitch"), Some(c1.clone()));
  w.age_trial(2000);
  let out = w.run(&env, &[]);
  assert_eq!(
    (fleet("stitch"), fleet("app")),
    (Some(c2.clone()), Some(a3.clone())),
    "{out}"
  );

  // Both: one build, one trial, both promoted.
  let c3 = w.upstream("stitch", "README", "core 3");
  let a4 = w.upstream("app", "README", "app 4");
  let out = w.run(&env, &[]);
  assert!(out.contains("built "), "{out}");
  assert!(!out.contains("the app moved alone"), "{out}");
  w.age_trial(2000);
  let out = w.run(&env, &[]);
  assert_eq!(
    (fleet("stitch"), fleet("app")),
    (Some(c3.clone()), Some(a4.clone())),
    "{out}"
  );

  // A trial file of the older format (label, time, the commits by line),
  // with four lines of other output before it, as one was found: read, its
  // trial finished and its commits promoted.
  let label = w
    .trial()
    .lines()
    .find_map(|l| l.strip_prefix("label=").map(str::to_owned))
    .unwrap();
  let a5 = w.upstream("app", "README", "app 5");
  git(&app, &["pull", "-q", "--ff-only", "origin", "main"]);
  write(
    &w.home().join(".cache/stitch-self-update.trial"),
    &format!(
      "node n (1d7c)\nbuild: {label}\nrepositories: home\npeers: a, b\n{label}\n1\n{c3}\n{a5}\n"
    ),
    false,
  );
  w.age_trial(100);
  let out = w.run(&env, &[]);
  assert!(out.contains("not promoting yet: the trial began"), "{out}");
  assert!(
    !out.contains("built ") && !out.contains("the app moved alone"),
    "{out}"
  );
  w.age_trial(2000);
  let out = w.run(&env, &[]);
  assert_eq!(
    (fleet("stitch"), fleet("app")),
    (Some(c3.clone()), Some(a5.clone())),
    "{out}"
  );
}

/// A submodule moved to another repository (llama.cpp to a fork whose
/// pinned commit upstream does not have): the checkout's .git/config keeps
/// the URL of its first init, so the script syncs the URLs before updating,
/// and fetches the superproject without git's on-demand submodule fetch
/// (which would use the old URL and fail the fetch). Built at the first run.
#[test]
fn a_submodule_moved_to_a_fork_is_followed() {
  let w = World::new("fork");
  let file = ["-c", "protocol.file.allow=always"];
  let up = w.root.join("llama-upstream");
  std::fs::create_dir_all(&up).unwrap();
  git(&up, &["init", "-q", "-b", "master"]);
  write(&up.join("f"), "upstream", false);
  git(&up, &["add", "-A"]);
  git(&up, &["commit", "-q", "-m", "upstream"]);
  let fork = w.root.join("llama-fork");
  git(
    &w.root,
    &["clone", "-q", up.to_str().unwrap(), fork.to_str().unwrap()],
  );
  write(&fork.join("f"), "upstream + a patch", false);
  git(&fork, &["commit", "-q", "-am", "a patch"]);
  let patched = git(&fork, &["rev-parse", "HEAD"]);

  // Stitch with the submodule from upstream, as a node first had it.
  w.upstream("stitch", "README", "with a submodule");
  let clone = w.root.join("upstream-stitch");
  let add = [
    &file[..],
    &[
      "submodule",
      "add",
      "-q",
      "--name",
      "llama",
      up.to_str().unwrap(),
      "sub",
    ],
  ]
  .concat();
  git(&clone, &add);
  git(&clone, &["commit", "-q", "-m", "submodule"]);
  git(&clone, &["push", "-q", "origin", "main"]);
  let env = [
    ("GIT_CONFIG_COUNT", "1"),
    ("GIT_CONFIG_KEY_0", "protocol.file.allow"),
    ("GIT_CONFIG_VALUE_0", "always"),
  ];
  let out = w.run(&env, &[]);
  assert!(out.contains("built "), "{out}");
  let config_url = |w: &World| git(&w.dir("stitch"), &["config", "submodule.llama.url"]);
  assert_eq!(config_url(&w), up.to_str().unwrap());

  // The flip: .gitmodules names the fork, the pin is the fork's commit.
  git(
    &clone,
    &[
      "config",
      "-f",
      ".gitmodules",
      "submodule.llama.url",
      fork.to_str().unwrap(),
    ],
  );
  git(&clone, &["submodule", "sync", "-q"]);
  git(
    &clone.join("sub"),
    &[&file[..], &["fetch", "-q", fork.to_str().unwrap()]].concat(),
  );
  git(&clone.join("sub"), &["checkout", "-q", &patched]);
  git(&clone, &["commit", "-q", "-am", "llama.cpp from the fork"]);
  git(&clone, &["push", "-q", "origin", "main"]);
  let head = git(&clone, &["rev-parse", "--short=12", "HEAD"]);
  let out = w.run(&env, &[]);
  assert!(
    out.contains("built ") && w.installed().contains(&head),
    "{out}"
  );
  assert_eq!(
    git(&w.dir("stitch").join("sub"), &["rev-parse", "HEAD"]),
    patched
  );
  assert_eq!(config_url(&w), fork.to_str().unwrap());
}

/// p7iu: a `git fetch` that never answers (the best-effort fallback fetch
/// of origin/main, with a follow branch other than main) must not hold the
/// updater: it is cut at STITCH_UPDATE_FETCH_TIMEOUT, its descendants
/// terminated, the timeout logged. Isolated: a fake `git` first in the
/// script's PATH (the script puts $HOME/.local/bin first), a local origin,
/// no network, nothing installed for real; an outer guard kills the whole
/// process group so the test itself can never hang.
#[test]
fn self_update_cuts_a_hanging_fetch_and_its_descendants() {
  use std::os::unix::process::CommandExt;
  use std::time::{Duration, Instant};

  let w = World::new("hangfetch");
  // origin has a `fleet` branch, so the follow fetch succeeds and only the
  // fallback `fetch origin main` hangs.
  git(&w.dir("stitch"), &["push", "-q", "origin", "main:fleet"]);
  let marker = w.root.join("hung-child.pid");
  let fake = format!(
    "#!/bin/sh\nfor a in \"$@\"; do last=$a; done\ncase \" $* \" in\n  *\" fetch \"*) if [ \"$last\" = main ]; then\n    sleep 300 &\n    echo $! > '{}'\n    wait\n    exit 1\n  fi;;\nesac\nexec /usr/bin/git \"$@\"\n",
    marker.display()
  );
  write(&w.home().join(".local/bin/git"), &fake, true);
  // The installed `stitch`, which only records its notices.
  write(
    &w.home().join(".cargo/bin/stitch"),
    &STITCH.replace("@LABEL@", "old"),
    true,
  );

  let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/node/self-update.sh");
  let run_once = || {
    let mut child = Command::new("bash")
      .arg(&script)
      .env("HOME", w.home())
      .env("CARGO_HOME", w.home().join(".cargo"))
      .env("STITCH_CHECKOUT", w.dir("stitch"))
      .env("STITCH_DATA", w.root.join("data"))
      .env("STITCH_UPDATE_SETTLE", "0")
      .env("STITCH_FOLLOW", "fleet")
      .env("STITCH_UPDATE_FETCH_TIMEOUT", "2")
      .env("GIT_AUTHOR_NAME", "t")
      .env("GIT_AUTHOR_EMAIL", "t@t")
      .env("GIT_COMMITTER_NAME", "t")
      .env("GIT_COMMITTER_EMAIL", "t@t")
      .stdout(std::fs::File::create(w.root.join("out.log")).unwrap())
      .stderr(std::fs::File::create(w.root.join("err.log")).unwrap())
      .process_group(0)
      .spawn()
      .unwrap();
    let pgid = child.id() as i32;

    // Outer guard: 2s deadline + generous slack.
    let start = Instant::now();
    let mut finished = false;
    while start.elapsed() < Duration::from_secs(20) {
      if child.try_wait().unwrap().is_some() {
        finished = true;
        break;
      }
      std::thread::sleep(Duration::from_millis(100));
    }
    if !finished {
      let _ = Command::new("kill")
        .args(["-KILL", &format!("-{pgid}")])
        .status();
    }
    let code = child.wait().unwrap().code();
    let log = format!(
      "{}{}",
      std::fs::read_to_string(w.root.join("out.log")).unwrap_or_default(),
      std::fs::read_to_string(w.root.join("err.log")).unwrap_or_default()
    );
    (finished, code, log)
  };
  let notices = || {
    std::fs::read_to_string(w.home().join("notify.log"))
      .unwrap_or_default()
      .matches("fetch timed out")
      .count()
  };
  let mark = w.home().join(".cache/stitch-self-update.fetch-timeout");

  // The follow fetch succeeded before the best-effort one hung: that must
  // not hide the timeout. Nonzero, logged, descendants gone, told once.
  let (finished, code, log) = run_once();
  let pid = std::fs::read_to_string(&marker)
    .unwrap_or_default()
    .trim()
    .to_owned();
  let alive = !pid.is_empty()
    && Command::new("kill")
      .args(["-0", &pid])
      .output()
      .map(|o| o.status.success())
      .unwrap_or(false);
  if alive {
    let _ = Command::new("kill").args(["-KILL", &pid]).status();
  }
  assert!(
    finished,
    "updater still hung after the 20s guard (fetch has no timeout):\n{log}"
  );
  assert!(!alive, "the hung fetch's descendant {pid} survived:\n{log}");
  assert!(
    log.contains("fetch timed out"),
    "timeout not logged:\n{log}"
  );
  assert!(
    matches!(code, Some(c) if c != 0),
    "timed out run exited {code:?}:\n{log}"
  );
  assert!(mark.exists(), "no marker:\n{log}");
  assert_eq!(notices(), 1, "{log}");

  // Again while it still hangs: nonzero again, not told again.
  let (finished, code, log) = run_once();
  assert!(
    finished && matches!(code, Some(c) if c != 0),
    "{code:?}\n{log}"
  );
  assert_eq!(notices(), 1, "told twice:\n{log}");

  // Recovered: a run without a timeout exits 0 and ends the notice, so the
  // next timeout is told again.
  std::fs::remove_file(w.home().join(".local/bin/git")).unwrap();
  let (finished, code, log) = run_once();
  assert!(finished && code == Some(0), "{code:?}\n{log}");
  assert!(!mark.exists(), "marker kept after a good run:\n{log}");
}

/// p7iu: a missing branch is still "nothing to follow": exit 0, no timeout.
#[test]
fn self_update_a_missing_branch_is_not_a_timeout() {
  let w = World::new("nobranch");
  let out = w.run(&[("STITCH_FOLLOW", "nope")], &[]);
  assert!(out.contains("no origin/nope yet"), "{out}");
  assert!(!out.contains("timed out"), "{out}");
}
