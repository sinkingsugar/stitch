use super::*;
use std::os::unix::fs::symlink;

fn git(dir: &Path, args: &[&str]) -> String {
  let out = Command::new("git")
    .current_dir(dir)
    .args([
      "-c",
      "user.name=Test",
      "-c",
      "user.email=test@example.org",
      "-c",
      "commit.gpgSign=false",
      "-c",
      "core.hooksPath=/dev/null",
    ])
    .args(args)
    .output()
    .unwrap();
  assert!(
    out.status.success(),
    "{}",
    String::from_utf8_lossy(&out.stderr)
  );
  String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

#[test]
fn process_exception() {
  let group = "0::/user.slice/init.scope";
  let mut e = Evidence {
    denied: true,
    ..Default::default()
  };
  assert!(e.blocker(group, 10, 11).is_none());
  for bad in [
    "",
    "invalid",
    "0::/../bad",
    "0::/user/stitch.service",
    "0::/user/stitch-sh-42.scope",
  ] {
    assert!(e.blocker(bad, 10, 11).is_some());
  }
  for start in [0, 11, 12] {
    assert!(e.blocker(group, start, 11).is_some());
  }
  e.maps_error = true;
  assert!(e.blocker(group, 10, 11).is_none());
  e.used = true;
  assert!(e.blocker(group, 10, 11).is_some());
  e.used = false;
  e.denied = false;
  assert!(e.blocker(group, 10, 11).is_some());
  assert!(start_bound(b"invalid", 100).is_none());
}
#[test]
fn recursive_age() {
  let temp = tempfile::tempdir().unwrap();
  let sub = temp.path().join("child");
  fs::create_dir(&sub).unwrap();
  let file = fs::File::create(sub.join("file")).unwrap();
  let dir = fs::File::open(temp.path()).unwrap();
  let cutoff = SystemTime::now() - QUIET;
  assert!(quiet(&dir, cutoff, 0).is_none());
  dir.set_modified(cutoff).unwrap();
  let child = fs::File::open(sub).unwrap();
  file.set_modified(cutoff).unwrap();
  assert!(quiet(&dir, cutoff, 0).is_none());
  child.set_modified(cutoff).unwrap();
  assert!(quiet(&dir, cutoff, 0).is_some());
  file.set_modified(SystemTime::now()).unwrap();
  assert!(quiet(&dir, cutoff, 0).is_none());
}
#[test]
fn only_the_registered_landed_clean_idle_build() {
  let tmp = tempfile::tempdir().unwrap();
  let root = tmp.path().canonicalize().unwrap();
  let main = root.join("repo");
  let wt = root.join("repo-fix-abcd");
  let data = root.join("data");
  let issue = "issue-abcd";
  fs::create_dir(&main).unwrap();
  git(&main, &["init", "-b", "main"]);
  fs::write(main.join(".gitignore"), "/target/\n").unwrap();
  git(&main, &["add", ".gitignore"]);
  git(&main, &["commit", "-m", "initial"]);
  let base = git(&main, &["rev-parse", "HEAD"]);
  let sub = root.join("lib");
  fs::create_dir(&sub).unwrap();
  git(&sub, &["init", "-b", "main"]);
  fs::write(sub.join("file"), "ok").unwrap();
  git(&sub, &["add", "file"]);
  git(&sub, &["commit", "-m", "lib"]);
  git(
    &main,
    &[
      "-c",
      "protocol.file.allow=always",
      "submodule",
      "add",
      "--name",
      "old-name",
      sub.to_str().unwrap(),
      "lib",
    ],
  );
  git(&main, &["commit", "-m", "add lib"]);
  let sha = git(&main, &["rev-parse", "HEAD"]);
  let mirror = mirror::dir(&data, "repo");
  fs::create_dir_all(&mirror).unwrap();
  git(&mirror, &["init", "--bare"]);
  git(
    &mirror,
    &[
      "fetch",
      main.to_str().unwrap(),
      "main:refs/remotes/origin/main",
    ],
  );
  let c = Candidate {
    data: data.clone(),
    issue: issue.into(),
    repo: Repo::one("repo", &main),
    sha,
  };
  fs::create_dir(&wt).unwrap();
  assert!(owned(&data, issue, &main).is_none());
  use std::os::unix::fs::PermissionsExt;
  fs::set_permissions(&wt, fs::Permissions::from_mode(0o700)).unwrap();
  created(&data, issue, &main, &wt);
  assert!(owned(&data, "other-abcd", &main).is_none());
  fs::rename(&wt, root.join("old")).unwrap();
  fs::create_dir(&wt).unwrap();
  assert!(owned(&data, issue, &main).is_none());
  fs::remove_dir(&wt).unwrap();
  fs::rename(root.join("old"), &wt).unwrap();
  git(
    &main,
    &["worktree", "add", "-b", "fix-abcd", wt.to_str().unwrap()],
  );
  let proc = root.join("proc");
  let pid = proc.join("1");
  fs::create_dir_all(pid.join("fd")).unwrap();
  fs::write(pid.join("maps"), "").unwrap();
  for name in ["cwd", "exe"] {
    symlink(&main, pid.join(name)).unwrap();
  }
  let target = wt.join("target");
  symlink(&main, &target).unwrap();
  assert!(
    c.reclaim_at(
      &proc,
      SystemTime::now() + QUIET + Duration::from_secs(2),
      || true
    )
    .is_none()
  );
  fs::remove_file(&target).unwrap();
  fs::create_dir_all(target.join("debug")).unwrap();
  symlink(&main, target.join("debug/link")).unwrap();
  let refuse = || {
    assert!(
      c.reclaim_at(
        &proc,
        SystemTime::now() + QUIET + Duration::from_secs(2),
        || true
      )
      .is_none()
    );
    assert!(target.exists());
  };
  git(
    &wt,
    &[
      "-c",
      "protocol.file.allow=always",
      "submodule",
      "update",
      "--init",
    ],
  );
  fs::write(proc.join("stat"), "btime 100\n").unwrap();
  fs::write(pid.join("cgroup"), "0::/user.slice/init.scope\n").unwrap();
  fs::write(
    pid.join("stat"),
    format!("1 (task) S {}100", "0 ".repeat(18)),
  )
  .unwrap();
  refuse();
  fs::write(target.join("CACHEDIR.TAG"), CACHE).unwrap();
  fs::set_permissions(&wt, fs::Permissions::from_mode(0o755)).unwrap();
  refuse();
  fs::set_permissions(&wt, fs::Permissions::from_mode(0o700)).unwrap();
  git(&mirror, &["update-ref", "refs/remotes/origin/main", &base]);
  refuse();
  git(&mirror, &["update-ref", "refs/remotes/origin/main", &c.sha]);
  let backlink = main.join(".git/worktrees/repo-fix-abcd/gitdir");
  let saved = fs::read(&backlink).unwrap();
  fs::write(&backlink, "wrong").unwrap();
  refuse();
  fs::write(backlink, saved).unwrap();
  let zombie = proc.join("2");
  fs::create_dir(&zombie).unwrap();
  fs::write(zombie.join("stat"), "2 (task) S").unwrap();
  refuse();
  fs::write(zombie.join("stat"), "2 (task) Z").unwrap();
  fs::write(wt.join("untracked"), "keep").unwrap();
  refuse();
  fs::remove_file(wt.join("untracked")).unwrap();
  fs::write(wt.join(".gitignore"), "/target/\n#dirty").unwrap();
  refuse();
  fs::write(wt.join(".gitignore"), "/target/\n").unwrap();
  symlink(&target, pid.join("fd/4")).unwrap();
  refuse();
  fs::remove_file(pid.join("fd/4")).unwrap();
  fs::write(pid.join("maps"), format!("123 r--p {}\n", target.display())).unwrap();
  refuse();
  fs::write(pid.join("maps"), "").unwrap();
  assert!(
    c.reclaim_at(
      &proc,
      SystemTime::now() + QUIET + Duration::from_secs(2),
      || false
    )
    .is_none()
  );
  git(
    &main,
    &[
      "config",
      "core.fsmonitor",
      &format!("touch {}/ran", root.display()),
    ],
  );
  c.reclaim_at(
    &proc,
    SystemTime::now() + QUIET + Duration::from_secs(2),
    || true,
  )
  .expect("eligible");
  assert!(!root.join("ran").exists());
  assert!(!target.exists());
  assert!(main.join(".gitignore").exists() && wt.join(".gitignore").exists());
}
