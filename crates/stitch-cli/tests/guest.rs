//! `stitch guest` (design §2.32): the plugin installed from a directory
//! of its pinned files (`just guest-assets`' output:
//! `STITCH_GUEST_ASSETS`, else `~/.cache/stitch/guest`), its status, and
//! removed; no node running. Skipped (passing) without those files.

mod support;

use std::path::PathBuf;
use std::process::Stdio;

fn assets() -> Option<PathBuf> {
  let dir = std::env::var_os("STITCH_GUEST_ASSETS")
    .map(PathBuf::from)
    .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/stitch/guest")))?;
  // The pinned downloads, as the manifest names them.
  let pinned = std::fs::read_dir(&dir)
    .ok()?
    .flatten()
    .filter(|e| {
      let n = e.file_name().to_string_lossy().into_owned();
      n.ends_with(".tgz") || n.ends_with(".erofs.gz")
    })
    .count();
  (pinned >= 2).then_some(dir)
}

fn stitch(data: &std::path::Path, args: &[&str]) -> (bool, String) {
  let out = support::stitch(env!("CARGO_BIN_EXE_stitch"))
    .arg("--data")
    .arg(data)
    .args(args)
    .stdin(Stdio::null())
    .output()
    .unwrap();
  let text = format!(
    "{}{}",
    String::from_utf8_lossy(&out.stdout),
    String::from_utf8_lossy(&out.stderr)
  );
  eprintln!("stitch {}:\n{text}", args.join(" "));
  (out.status.success(), text)
}

#[test]
fn the_guest_installs_from_its_pinned_files_says_its_state_and_goes() {
  let Some(from) = assets() else {
    eprintln!("no pinned Linux guest files (run `just guest-assets`): skipped");
    return;
  };
  let data = tempfile::tempdir().unwrap();
  let from = from.to_string_lossy().into_owned();
  let (ok, out) = stitch(data.path(), &["guest", "status"]);
  assert!(ok && out.contains("plugin: not installed"), "{out}");
  // It says what it is, then asks: nobody answers here, so nothing.
  let (ok, out) = stitch(data.path(), &["guest", "install", "--from", &from]);
  assert!(!ok, "{out}");
  for want in ["unkernel", "GPL-2.0-only", "MIT", "Alpine Linux", "--yes"] {
    assert!(out.contains(want), "{want}: {out}");
  }
  assert!(!data.path().join("plugins/linux-guest").exists());
  let (ok, out) = stitch(data.path(), &["guest", "install", "--yes", "--from", &from]);
  assert!(ok && out.contains("installed"), "{out}");
  let (ok, out) = stitch(data.path(), &["guest", "status"]);
  assert!(
    ok && out.contains("installed") && out.contains("host:"),
    "{out}"
  );
  assert!(out.contains("disk: 8 GiB"), "{out}");
  let (ok, out) = stitch(data.path(), &["guest", "reset"]);
  assert!(ok && out.contains("made again"), "{out}");
  let (ok, out) = stitch(data.path(), &["guest", "remove"]);
  assert!(ok && out.contains("removed"), "{out}");
  let (ok, out) = stitch(data.path(), &["guest", "status"]);
  assert!(ok && out.contains("not installed"), "{out}");
}
