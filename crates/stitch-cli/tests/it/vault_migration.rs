//! The vault's migration gates (docs/vault-protocol.md, "Migration from v3"), run with
//! real `stitch` binaries against an in-process vault service, in scratch data
//! directories only (never the user's: every run passes `--data` and clears the
//! `STITCH_*` environment).
//!
//! - Gate 1, v3 continuity across a binary upgrade: a scratch node creates a v3 vault
//!   and backs up record 1 with the *old* binary (`STITCH_GATE_OLD_BIN`, a build of the
//!   main branch before v4; without it, this build plays both parts), then only the
//!   binary changes to this build, which backs up record 2 with the same profile and no
//!   new flags; a fresh node restores both with the v3 kit alone.
//! - Gate 2, v4 opt-in and recoverability, on the same node while v3 stays active: a
//!   v4 creation interrupted after its first remote write resumes with the same vault
//!   and kit; creating again in an occupied profile (v4, and v3) sends no request at
//!   all; the v3 profile's files are byte-identical before and after.
//!
//! `STITCH_GATE_FIXTURE=<path>` also writes the v3 profile and service state after
//! record 1 (the frozen fixture `stitch-vault`'s `v3_fixture` test replays).
#[path = "../../../stitch-vault/tests/support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn run(bin: &Path, data: &Path, args: &[&str], stdin: Option<&str>) -> (bool, String) {
  let mut cmd = Command::new(bin);
  for (k, _) in std::env::vars() {
    if k.starts_with("STITCH_") {
      cmd.env_remove(k);
    }
  }
  let mut child = cmd
    .arg("--data")
    .arg(data)
    .args(args)
    .env("HOME", data)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
  if let Some(text) = stdin {
    child
      .stdin
      .take()
      .unwrap()
      .write_all(format!("{text}\n").as_bytes())
      .unwrap();
  }
  drop(child.stdin.take());
  let out = child.wait_with_output().unwrap();
  let text = format!(
    "{}{}",
    String::from_utf8_lossy(&out.stdout),
    String::from_utf8_lossy(&out.stderr)
  );
  (out.status.success(), text)
}
async fn stitch(bin: &Path, data: &Path, args: &[&str], stdin: Option<&str>) -> (bool, String) {
  let (bin, data) = (bin.to_path_buf(), data.to_path_buf());
  let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
  let stdin = stdin.map(String::from);
  tokio::task::spawn_blocking(move || {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    run(&bin, &data, &a, stdin.as_deref())
  })
  .await
  .unwrap()
}
async fn ok(bin: &Path, data: &Path, args: &[&str], stdin: Option<&str>) -> String {
  let (success, out) = stitch(bin, data, args, stdin).await;
  assert!(success, "stitch {args:?} failed:\n{out}");
  out
}
/// Every file under `dir`, relative path → contents.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
  let mut out = BTreeMap::new();
  let mut stack = vec![dir.to_path_buf()];
  while let Some(d) = stack.pop() {
    for e in std::fs::read_dir(&d).unwrap() {
      let p = e.unwrap().path();
      if p.is_dir() {
        stack.push(p);
      } else {
        let rel = p.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
        out.insert(rel, std::fs::read(&p).unwrap());
      }
    }
  }
  out
}
fn digest(dir: &Path) -> String {
  let all: Vec<u8> = files(dir)
    .into_iter()
    .flat_map(|(k, v)| [k.into_bytes(), b"\0".to_vec(), v, b"\0".to_vec()].concat())
    .collect();
  stitch_vault::sha256(&all)
}
fn preview_text(dir: &Path) -> String {
  files(dir)
    .into_values()
    .map(|v| String::from_utf8_lossy(&v).into_owned())
    .collect::<Vec<_>>()
    .join("\n")
}
fn kit_of(out: &str, prefix: &str) -> String {
  out
    .lines()
    .find(|l| l.starts_with(prefix))
    .unwrap_or_else(|| panic!("no kit in:\n{out}"))
    .trim()
    .to_string()
}
fn scratch(name: &str) -> PathBuf {
  let p = std::env::temp_dir().join(format!("stitch-vault-gate-{}-{name}", std::process::id()));
  let _ = std::fs::remove_dir_all(&p);
  std::fs::create_dir_all(&p).unwrap();
  p
}
macro_rules! proof {
  ($($t:tt)*) => { println!("GATE {}", format!($($t)*)) };
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_migration_gates() {
  let new_bin = PathBuf::from(env!("CARGO_BIN_EXE_stitch"));
  let old_bin = std::env::var_os("STITCH_GATE_OLD_BIN")
    .map(PathBuf::from)
    .unwrap_or_else(|| new_bin.clone());
  let old_label = if old_bin == new_bin {
    "this build (STITCH_GATE_OLD_BIN not set)"
  } else {
    "the old binary"
  };
  let node = scratch("node");
  let v3 = support::start("").await;

  // ---- Gate 1: v3 continuity across the binary upgrade.
  ok(
    &old_bin,
    &node,
    &["setup", "--name", "gatenode", "--local"],
    None,
  )
  .await;
  ok(
    &old_bin,
    &node,
    &["new", "note", "--title", "gate record one"],
    None,
  )
  .await;
  let created = ok(
    &old_bin,
    &node,
    &["vault", "create", "--endpoint", &v3.endpoint],
    None,
  )
  .await;
  let kit3 = kit_of(&created, "sv2:");
  ok(&old_bin, &node, &["vault", "backup"], None).await;
  let profile = node.join("vault");
  let config_before = std::fs::read(profile.join("config.json")).unwrap();
  let commits_after_one = v3.state.lock().unwrap().commits3.len();
  proof!("1.a {old_label}: v3 vault created, record 1 backed up ({commits_after_one} commit)");
  if let Some(path) = std::env::var_os("STITCH_GATE_FIXTURE") {
    let st = v3.state.lock().unwrap();
    let profile_files: BTreeMap<String, String> = files(&profile)
      .into_iter()
      .map(|(k, v)| (k, String::from_utf8(v).unwrap()))
      .collect();
    let objects: BTreeMap<&String, String> =
      st.objects.iter().map(|(k, (_, v))| (k, hex(v))).collect();
    let fixture = serde_json::json!({
      "about": "a v3 node's vault profile and its service's state after one backup, made by a build before v4 (crates/stitch-cli/tests/vault_migration.rs); throwaway keys",
      "endpoint": v3.endpoint,
      "kit": kit3,
      "profile": profile_files,
      "log": st.log3,
      "commits": st.commits3,
      "objects": objects,
    });
    std::fs::write(path, serde_json::to_string_pretty(&fixture).unwrap() + "\n").unwrap();
  }
  // Only the binary changes: the same data directory, profile and command.
  ok(
    &new_bin,
    &node,
    &["new", "note", "--title", "gate record two"],
    None,
  )
  .await;
  let out = ok(&new_bin, &node, &["vault", "backup"], None).await;
  let commits = v3.state.lock().unwrap().commits3.clone();
  assert!(commits.len() > commits_after_one, "{out}");
  assert!(
    commits.iter().all(|c| c["version"] == 3),
    "still protocol v3"
  );
  assert_eq!(
    std::fs::read(profile.join("config.json")).unwrap(),
    config_before,
    "the v3 config is unchanged"
  );
  let device = &commits[0]["device"];
  let seqs: Vec<&serde_json::Value> = commits.iter().map(|c| &c["sequence"]).collect();
  assert!(commits.iter().all(|c| &c["device"] == device));
  proof!(
    "1.b this build, same profile, no flags: record 2 backed up as v3, one device chain {seqs:?}, config.json byte-identical"
  );
  let fresh = scratch("restore");
  ok(
    &new_bin,
    &fresh,
    &["setup", "--name", "restorer", "--local"],
    None,
  )
  .await;
  let preview = fresh.join("preview");
  let out = ok(
    &new_bin,
    &fresh,
    &[
      "vault",
      "recover",
      "--kit",
      "--endpoint",
      &v3.endpoint,
      "--preview",
      preview.to_str().unwrap(),
    ],
    Some(&kit3),
  )
  .await;
  assert!(out.contains("(complete)"), "{out}");
  let text = preview_text(&preview);
  assert!(text.contains("gate record one") && text.contains("gate record two"));
  proof!(
    "1.c a fresh node with only the v3 kit restored both records: {}",
    out.lines().next().unwrap_or_default()
  );
  if old_bin != new_bin {
    let older = scratch("restore-old");
    ok(
      &old_bin,
      &older,
      &["setup", "--name", "restorer", "--local"],
      None,
    )
    .await;
    let p = older.join("preview");
    let out = ok(
      &old_bin,
      &older,
      &[
        "vault",
        "recover",
        "--kit",
        "--endpoint",
        &v3.endpoint,
        "--preview",
        p.to_str().unwrap(),
      ],
      Some(&kit3),
    )
    .await;
    assert!(out.contains("(complete)"));
    let text = preview_text(&p);
    assert!(text.contains("gate record one") && text.contains("gate record two"));
    proof!("1.d the old binary restores both records too (the new build's commit is plain v3)");
  }

  // ---- Gate 2: v4 opt-in, in its own profile, on the same node.
  let v3_digest = digest(&profile);
  let v4 = support::start("").await;
  v4.state.lock().unwrap().fail_member_posts_after = Some(1);
  let (success, out) = stitch(
    &new_bin,
    &node,
    &["vault", "--v4", "create", "--endpoint", &v4.endpoint],
    None,
  )
  .await;
  assert!(!success, "{out}");
  assert!(
    !out.contains("sv4:"),
    "no kit shown for an unfinished vault"
  );
  let (log_len, vault4) = {
    let st = v4.state.lock().unwrap();
    (st.log.len(), st.vault.clone())
  };
  assert_eq!(
    log_len, 1,
    "interrupted after its first remote write (the genesis)"
  );
  let v4dir = node.join("vault-v4");
  assert!(v4dir.join("creating.json").exists() && !v4dir.join("config.json").exists());
  proof!(
    "2.a v4 creation interrupted after the genesis (log 1 statement, vault {}…): exit failure, creating.json kept, no config",
    &vault4[..12]
  );
  v4.state.lock().unwrap().fail_member_posts_after = None;
  let out = ok(
    &new_bin,
    &node,
    &["vault", "--v4", "create", "--endpoint", &v4.endpoint],
    None,
  )
  .await;
  let kit4 = kit_of(&out, "sv4:");
  assert!(kit4.contains(&vault4), "the same vault, its kit");
  assert_eq!(v4.state.lock().unwrap().log.len(), 2);
  assert!(
    !v4dir.join("creating.json").exists(),
    "the kit left the disk once shown"
  );
  assert!(v4dir.join("config.json").exists());
  proof!(
    "2.b resumed: the same vault {}… and kit, first admin admitted (log 2), creating.json removed after the kit was shown",
    &vault4[..12]
  );
  for (args, svc, label) in [
    (
      vec![
        "vault",
        "--v4",
        "create",
        "--endpoint",
        v4.endpoint.as_str(),
      ],
      &v4,
      "v4",
    ),
    (
      vec!["vault", "create", "--endpoint", v3.endpoint.as_str()],
      &v3,
      "v3",
    ),
  ] {
    let before = svc.state.lock().unwrap().requests;
    let (success, out) = stitch(&new_bin, &node, &args, None).await;
    let after = svc.state.lock().unwrap().requests;
    assert!(!success && out.contains("already set up"), "{out}");
    assert_eq!(after, before, "no request at all");
    proof!(
      "2.c {label} create in an occupied profile: refused, HTTP requests {before} -> {after} (0 sent)"
    );
  }
  ok(
    &new_bin,
    &node,
    &["new", "note", "--title", "gate record three"],
    None,
  )
  .await;
  ok(&new_bin, &node, &["vault", "--v4", "backup"], None).await;
  let status = ok(&new_bin, &node, &["vault", "--v4", "status"], None).await;
  assert!(status.contains(&vault4), "{status}");
  let fresh4 = scratch("restore-v4");
  ok(
    &new_bin,
    &fresh4,
    &["setup", "--name", "restorer", "--local"],
    None,
  )
  .await;
  let p4 = fresh4.join("preview");
  let out = ok(
    &new_bin,
    &fresh4,
    &[
      "vault",
      "--v4",
      "recover",
      "--kit",
      "--endpoint",
      &v4.endpoint,
      "--preview",
      p4.to_str().unwrap(),
    ],
    Some(&kit4),
  )
  .await;
  assert!(out.contains("(complete)"), "{out}");
  assert!(preview_text(&p4).contains("gate record three"));
  proof!(
    "2.d v4 backup from the same node, restored on a fresh node with the v4 kit: {}",
    out.lines().next().unwrap_or_default()
  );
  assert_eq!(digest(&profile), v3_digest, "the v3 profile is untouched");
  let v3_status = ok(&new_bin, &node, &["vault", "status"], None).await;
  let vault3 = v3.state.lock().unwrap().vault.clone();
  assert!(v3_status.contains(&vault3), "{v3_status}");
  proof!(
    "2.e the v3 profile's files are byte-identical through gate 2 (sha256 {}…), `stitch vault status` still opens it",
    &v3_digest[..12]
  );
  for d in [&node, &fresh, &fresh4] {
    let _ = std::fs::remove_dir_all(d);
  }
}
fn hex(b: &[u8]) -> String {
  b.iter().map(|x| format!("{x:02x}")).collect()
}
