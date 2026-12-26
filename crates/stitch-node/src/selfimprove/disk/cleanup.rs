//! Linux only. Keep the reservation lock across the last liveness check
//! and deletion. All potentially slow filesystem work runs off the runtime.
use super::*;
use crate::mirror;
#[cfg(test)]
mod tests;
use rustix::fs::{self as at, AtFlags, Mode, OFlags, ResolveFlags};
use std::{fs, io, os::unix::fs::MetadataExt, path::PathBuf, process::Command};

fn identity(p: &Path) -> Option<(u64, u64)> {
  let m = p.symlink_metadata().ok()?;
  (m.is_dir() && p.canonicalize().ok()? == p).then(|| (m.dev(), m.ino()))
}

fn receipt(data: &Path, issue: &str, main: &Path, wt: &Path) -> Option<(PathBuf, Vec<u8>)> {
  let id = identity(wt)?;
  let meta = wt.symlink_metadata().ok()?;
  if !private(&meta)? {
    return None;
  }
  let birth = meta.created().ok()?;
  let repo = identity(main)?;
  let file = data
    .join("self-improve/created")
    .join(format!("{}-{}", id.0, id.1));
  Some((
    file,
    serde_json::to_vec(&(issue, main, repo, wt, id, birth)).ok()?,
  ))
}

fn private(m: &fs::Metadata) -> Option<bool> {
  Some(m.uid() == fs::metadata("/proc/self").ok()?.uid() && m.mode() & 0o7777 == 0o700)
}
const CACHE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

pub(crate) fn created(data: &Path, issue: &str, main: &Path, wt: &Path) {
  // Only called on mkdir success, before granting the sandbox access.
  if let Some((file, bytes)) = receipt(data, issue, main, wt)
    && fs::create_dir_all(file.parent().unwrap()).is_ok()
  {
    use io::Write;
    let _ = fs::File::create_new(file).and_then(|mut f| f.write_all(&bytes));
  }
}

fn owned(data: &Path, issue: &str, main: &Path) -> Option<PathBuf> {
  let branch = mirror::branch_prefix(issue);
  if branch.len() == 4 || !branch[4..].bytes().all(|c| c.is_ascii_alphanumeric()) {
    return None;
  }
  let wt = main.with_file_name(format!("{}-{branch}", main.file_name()?.to_str()?));
  let (file, bytes) = receipt(data, issue, main, &wt)?;
  (fs::read(file).ok()? == bytes).then_some(wt)
}

fn regular(p: &Path) -> Option<Vec<u8>> {
  if !p.symlink_metadata().ok()?.is_file() || p.canonicalize().ok()? != p {
    return None;
  }
  fs::read(p).ok()
}
fn line(p: &Path) -> Option<String> {
  Some(
    String::from_utf8(regular(p)?)
      .ok()?
      .trim_end_matches('\n')
      .to_owned(),
  )
}

// Never discover a repository in the checkout. Use a private gitdir and
// index, with neither system nor user config, no helpers, hooks or fetch.
// Compare the staged entries separately, then check files using the fresh
// index (not the worktree's cached stat, skip-worktree or assume-unchanged).
fn clean(wt: &Path, admin: &Path, objects: &Path, head: &str, depth: u8) -> Option<()> {
  if depth > 4 {
    return None;
  }
  let tmp = tempfile::tempdir().ok()?;
  let dir = tmp.path();
  fs::create_dir(dir.join("refs")).ok()?;
  fs::write(dir.join("HEAD"), format!("{head}\n")).ok()?;
  let git = |args: &[&str]| {
    let out = Command::new("git")
      .env_clear()
      .env("PATH", "/usr/bin:/bin")
      .env("GIT_CONFIG_NOSYSTEM", "1")
      .env("GIT_CONFIG_GLOBAL", "/dev/null")
      .env("GIT_DIR", dir)
      .env("GIT_WORK_TREE", wt)
      .env("GIT_OBJECT_DIRECTORY", objects)
      .env("GIT_ALLOW_PROTOCOL", "")
      .current_dir(dir)
      .args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "--no-replace-objects",
      ])
      .args(args)
      .output()
      .ok()?;
    (out.status.success() && out.stderr.is_empty()).then_some(out.stdout)
  };
  let index = dir.join("index");
  fs::write(&index, regular(&admin.join("index"))?).ok()?;
  let staged = git(&["ls-files", "--stage", "-z"])?;
  fs::remove_file(index).ok()?;
  git(&["read-tree", head])?;
  git(&["update-index", "--ignore-submodules", "--refresh"])?;
  if staged != git(&["ls-files", "--stage", "-z"])?
    || !git(&[
      "ls-files",
      "--others",
      "--exclude-per-directory=.gitignore",
      "-z",
    ])?
    .is_empty()
  {
    return None;
  }
  git(&[
    "diff-index",
    "--quiet",
    "--no-ext-diff",
    "--ignore-submodules=all",
    head,
    "--",
  ])?;
  for entry in staged.split(|b| *b == 0).filter(|e| !e.is_empty()) {
    let (mode, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
    if path == "target" || path.starts_with("target/") {
      return None;
    }
    if mode.starts_with("160000 ") {
      let sha = mode.split_ascii_whitespace().nth(1)?;
      let sub = wt.join(path);
      identity(&sub)?;
      // The submodule name need not match its path (e.g. after a move).
      let link = line(&sub.join(".git"))?;
      let module = sub
        .join(link.strip_prefix("gitdir: ")?)
        .canonicalize()
        .ok()?;
      if !module.starts_with(admin.join("modules")) || line(&module.join("HEAD"))? != sha {
        return None;
      }
      clean(&sub, &module, &module.join("objects"), sha, depth + 1)?;
    }
  }
  Some(())
}

fn registered(main: &Path, wt: &Path, branch: &str, sha: &str) -> Option<PathBuf> {
  let common = main.join(".git");
  let admin = common.join("worktrees").join(wt.file_name()?);
  if line(&wt.join(".git"))? != format!("gitdir: {}", admin.display())
    || line(&admin.join("gitdir"))? != wt.join(".git").to_str()?
    || line(&admin.join("commondir"))? != "../.."
    || line(&admin.join("HEAD"))? != format!("ref: refs/heads/{branch}")
    || line(&common.join("refs/heads").join(branch))? != sha
    || admin.join("index.lock").try_exists().ok()?
    || admin.join("locked").try_exists().ok()?
  {
    return None;
  }
  Some(admin)
}

use std::time::{Duration, SystemTime, UNIX_EPOCH};

// Only a permission denial on a link permits the narrow exception. Don't
// short circuit an unreadable link: another link or mapping may prove use.
#[derive(Default)]
struct Evidence {
  used: bool,
  denied: bool,
  maps_error: bool,
}
impl Evidence {
  fn link(&mut self, link: io::Result<PathBuf>, wt: &Path) -> io::Result<()> {
    match link {
      Ok(p) => self.used |= p.starts_with(wt),
      Err(e) if e.kind() == io::ErrorKind::PermissionDenied => self.denied = true,
      Err(e) => return Err(e),
    }
    Ok(())
  }
  fn blocker(&self, group: &str, start: u64, birth: u64) -> Option<&'static str> {
    if self.used {
      return Some("worktree in use");
    }
    if start == 0 {
      return Some("invalid start time");
    }
    let Some(path) = group.trim_end_matches('\n').strip_prefix("0::/") else {
      return Some("missing unified cgroup");
    };
    if path.is_empty()
      || path.contains(['\n', '\r'])
      || path.split('/').any(|p| matches!(p, "" | "." | ".."))
    {
      return Some("invalid cgroup");
    }
    if self.denied {
      if start >= birth {
        return Some("unreadable links, not proven older");
      }
      if path
        .split('/')
        .any(|p| p == "stitch.service" || (p.starts_with("stitch-sh-") && p.ends_with(".scope")))
      {
        return Some("unreadable Stitch process");
      }
    } else if self.maps_error {
      return Some("unreadable maps");
    }
    None
  }
}
fn evidence(proc: &Path, wt: &Path) -> io::Result<Evidence> {
  let mut e = Evidence::default();
  for name in ["cwd", "exe"] {
    e.link(fs::read_link(proc.join(name)), wt)?;
  }
  match fs::read_dir(proc.join("fd")) {
    Ok(fds) => {
      for fd in fds {
        let link = fs::read_link(fd?.path());
        if !matches!(&link,Err(err) if err.kind()==io::ErrorKind::NotFound) {
          e.link(link, wt)?;
        }
      }
    }
    Err(err) if err.kind() == io::ErrorKind::PermissionDenied => e.denied = true,
    Err(err) => return Err(err),
  }
  match fs::read_to_string(proc.join("maps")) {
    Ok(maps) => {
      e.used |= maps
        .lines()
        .filter_map(|l| l.find('/').map(|i| &l[i..]))
        .any(|p| Path::new(p.trim_end_matches(" (deleted)")).starts_with(wt))
    }
    Err(err) if err.kind() == io::ErrorKind::PermissionDenied => e.maps_error = true,
    Err(err) => return Err(err),
  }
  Ok(e)
}

// btime is rounded down to seconds, starttime to clock ticks. Compare
// an upper bound, never rounding a borderline process into the exception.
#[allow(unsafe_code)]
fn start_bound(stat: &[u8], boot: u64) -> Option<u64> {
  let tail = std::str::from_utf8(stat.rsplit(|c| *c == b')').next()?).ok()?;
  let ticks = tail.split_ascii_whitespace().nth(19)?.parse::<u64>().ok()?;
  // SAFETY: sysconf has no pointer arguments.
  let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
  if ticks == 0 || boot == 0 {
    return None;
  }
  boot.checked_add(ticks.checked_div(hz)?)?.checked_add(2)
}
fn idle(root: &Path, wt: &Path) -> Option<()> {
  let boot = fs::read_to_string(root.join("stat"))
    .ok()?
    .lines()
    .find_map(|l| l.strip_prefix("btime ")?.parse().ok())?;
  let birth = wt
    .metadata()
    .ok()?
    .created()
    .ok()?
    .duration_since(UNIX_EPOCH)
    .ok()?
    .as_secs();
  let mut seen = false;
  for p in fs::read_dir(root).ok()? {
    let p = p.ok()?;
    if p.file_name().to_str()?.parse::<u32>().is_err() {
      continue;
    }
    let path = p.path();
    let uid = fs::metadata("/proc/self").ok()?.uid();
    let mut inspect = || -> io::Result<bool> {
      if path.metadata()?.uid() != uid {
        return Ok(false);
      }
      seen = true;
      let status = fs::read(path.join("stat"))?;
      let state = status
        .rsplit(|c| *c == b')')
        .next()
        .and_then(|s| s.get(1))
        .ok_or(io::ErrorKind::InvalidData)?;
      if *state == b'Z' {
        return Ok(false);
      }
      let group = fs::read_to_string(path.join("cgroup"))?;
      let start = start_bound(&status, boot).unwrap_or_default();
      let e = evidence(&path, wt)?;
      if let Some(reason) = e.blocker(&group, start, birth) {
        return Err(io::Error::other(reason));
      }
      if start_bound(&fs::read(path.join("stat"))?, boot) != Some(start)
        || fs::read_to_string(path.join("cgroup"))? != group
      {
        return Err(io::Error::other("process changed"));
      }
      Ok(false)
    };
    match inspect() {
      Ok(_) => {}
      Err(_) if !path.try_exists().ok()? => {}
      Err(e) => {
        eprintln!(
          "fixer cleanup blocked by PID {}: {e}",
          p.file_name().to_string_lossy()
        );
        return None;
      }
    }
  }
  seen.then_some(())
}

// Walk relative to pinned directories. Neither a swapped symlink nor a
// bind mount under target may redirect the walk outside the build tree.
const QUIET: Duration = Duration::from_secs(6 * 3600);
fn quiet(dir: &fs::File, cutoff: SystemTime, depth: u16) -> Option<()> {
  if depth > 256 || dir.metadata().ok()?.modified().ok()? > cutoff {
    return None;
  }
  for entry in at::Dir::read_from(dir).ok()? {
    let entry = entry.ok()?;
    let name = entry.file_name();
    if name == c"." || name == c".." {
      continue;
    }
    let child = fs::File::from(
      at::openat2(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_XDEV,
      )
      .ok()?,
    );
    let m = child.metadata().ok()?;
    if m.modified().ok()? > cutoff {
      return None;
    }
    if m.is_dir() {
      let sub = fs::File::from(
        at::openat(
          &child,
          c".",
          OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
          Mode::empty(),
        )
        .ok()?,
      );
      quiet(&sub, cutoff, depth + 1)?;
    }
  }
  Some(())
}
fn remove(
  parent: &fs::File,
  name: &std::ffi::CStr,
  expected: Option<(u64, u64)>,
  depth: u16,
) -> Option<()> {
  if depth > 256 {
    return None;
  }
  let dir = fs::File::from(
    at::openat2(
      parent,
      name,
      OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
      Mode::empty(),
      ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )
    .ok()?,
  );
  let m = dir.metadata().ok()?;
  if expected.is_some_and(|id| id != (m.dev(), m.ino())) {
    return None;
  }
  for e in at::Dir::read_from(&dir).ok()? {
    let e = e.ok()?;
    let child = e.file_name();
    if child == c"." || child == c".." {
      continue;
    }
    if e.file_type() == at::FileType::Directory {
      remove(&dir, child, None, depth + 1)?;
    } else {
      at::unlinkat(&dir, child, AtFlags::empty()).ok()?;
    }
  }
  let now = at::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
  if (now.st_dev, now.st_ino) != (m.dev(), m.ino()) {
    return None;
  }
  at::unlinkat(parent, name, AtFlags::REMOVEDIR).ok()
}

struct Candidate {
  data: PathBuf,
  issue: String,
  repo: Repo,
  sha: String,
}
impl Candidate {
  fn reclaim(&self, proc: &Path, still_idle: impl FnOnce() -> bool) -> Option<()> {
    self.reclaim_at(proc, SystemTime::now(), still_idle)
  }
  fn reclaim_at(
    &self,
    proc: &Path,
    now: SystemTime,
    still_idle: impl FnOnce() -> bool,
  ) -> Option<()> {
    let main = &self.repo.path;
    let wt = owned(&self.data, &self.issue, main)?;
    let id = identity(&wt)?;
    let target = identity(&wt.join("target"))?;
    let branch = mirror::branch_prefix(&self.issue);
    let admin = registered(main, &wt, &branch, &self.sha)?;
    let mirror = mirror::dir(&self.data, &self.repo.name);
    if self.sha.len() != 40
      || !self.sha.bytes().all(|c| c.is_ascii_hexdigit())
      || !mirror::is_ancestor(&mirror, &self.sha, "refs/remotes/origin/main")
    {
      return None;
    }
    idle(proc, &wt)?;
    clean(&wt, &admin, &mirror.join("objects"), &self.sha, 0)?;
    let build = fs::File::from(
      at::openat2(
        at::CWD,
        wt.join("target"),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
      )
      .ok()?,
    );
    let checked = build.metadata().ok()?;
    if (checked.dev(), checked.ino()) != target {
      return None;
    }
    quiet(&build, now.checked_sub(QUIET)?, 0)?;
    drop(build);
    idle(proc, &wt)?;
    if !still_idle() {
      return None;
    }
    registered(main, &wt, &branch, &self.sha)?;
    let fd = fs::File::from(
      at::openat2(
        at::CWD,
        &wt,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
      )
      .ok()?,
    );
    let m = fd.metadata().ok()?;
    if id != (m.dev(), m.ino())
      || !private(&m)?
      || owned(&self.data, &self.issue, main)? != wt
      || !regular(&wt.join("target/CACHEDIR.TAG"))?.starts_with(CACHE)
    {
      return None;
    }
    remove(&fd, c"target", Some(target), 0)
  }
}

fn family(s: &Arc<Shared>, issue: &crate::issues::Issue) -> Option<Vec<RecordId>> {
  let mut todo = vec![issue.fixer.as_ref()?.parse::<RecordId>().ok()?];
  todo.extend(
    reservations(s)
      .into_iter()
      .filter(|r| r.issue == issue.id.as_str())
      .map(|r| r.fixer),
  );
  let mut seen = HashSet::new();
  while let Some(t) = todo.pop() {
    if !seen.insert(t.clone()) {
      continue;
    }
    if thread_alive(s, &t) || crate::detached::resumes(s, &t) {
      return None;
    }
    todo.extend(crate::detached::chain_of(s, &t));
    let index = s.state().index.lock().ok()?;
    todo.extend(
      index
        .sources(kinds::THREAD, "spawned-by", &t, None)
        .ok()?
        .into_iter()
        .map(|c| c.id),
    );
  }
  Some(seen.into_iter().collect())
}

pub(super) async fn sweep(s: &Arc<Shared>, repos: &[Repo]) {
  let Ok(issues) = crate::issues::all(s) else {
    return;
  };
  let core = core_name(repos);
  for issue in issues
    .into_iter()
    .filter(|i| i.state == "fixed" && i.landed.is_some())
  {
    for landing in issue.landings(&core) {
      let Some(repo) = repos.iter().find(|r| r.name == landing.repo) else {
        continue;
      };
      if !repo
        .path
        .with_file_name(format!(
          "{}-{}",
          repo.path.file_name().unwrap_or_default().to_string_lossy(),
          mirror::branch_prefix(issue.id.as_str())
        ))
        .join("target")
        .is_dir()
      {
        continue;
      }
      let Ok(guard) = LOCK.try_lock() else { return };
      let Some(threads) = family(s, &issue) else {
        continue;
      };
      if s.shells.has_live_jobs(&threads).await {
        continue;
      }
      let c = Candidate {
        data: s.data.clone(),
        issue: issue.id.to_string(),
        repo: repo.clone(),
        sha: landing.to,
      };
      let shared = s.clone();
      let handle = tokio::runtime::Handle::current();
      let _ = tokio::task::spawn_blocking(move || {
        let _held = guard;
        c.reclaim(Path::new("/proc"), || {
          let Ok(now) = crate::issues::find(&shared, &c.issue) else {
            return false;
          };
          now.state == "fixed"
            && now
              .landings(&core_name(&places(&shared)))
              .iter()
              .any(|l| l.repo == c.repo.name && l.to == c.sha)
            && family(&shared, &now)
              .is_some_and(|ts| !handle.block_on(shared.shells.has_live_jobs(&ts)))
        })
      })
      .await;
    }
  }
}
