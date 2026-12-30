//! A space's records must not be mistakable for the node's own, and the
//! store enforces it (docs/spaces.md §2.3, store-authority-airlock.md
//! §1.2): the node's index and record types are not reachable from this
//! crate. This fails when a dependency, direct or not, makes them so.

use std::collections::{BTreeSet, HashMap};
use std::process::Command;

/// The node's records, its index, and what holds them.
const FORBIDDEN: [&str; 4] = [
  "stitch-store",
  "stitch-records",
  "stitch-net",
  "stitch-node",
];

#[test]
fn the_node_s_store_is_not_reachable_from_this_crate() {
  let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
  let out = Command::new(cargo)
    .args(["metadata", "--format-version", "1", "--locked", "--offline"])
    .current_dir(env!("CARGO_MANIFEST_DIR"))
    .output()
    .expect("cargo metadata runs");
  assert!(
    out.status.success(),
    "cargo metadata: {}",
    String::from_utf8_lossy(&out.stderr)
  );
  let meta: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
  let name_of: HashMap<&str, &str> = meta["packages"]
    .as_array()
    .expect("packages")
    .iter()
    .map(|p| (p["id"].as_str().unwrap(), p["name"].as_str().unwrap()))
    .collect();
  // What each package links: its normal and build dependencies (a test's
  // own are not part of the crate).
  let mut links: HashMap<&str, Vec<&str>> = HashMap::new();
  for node in meta["resolve"]["nodes"].as_array().expect("nodes") {
    let deps = node["deps"]
      .as_array()
      .expect("deps")
      .iter()
      .filter(|d| {
        d["dep_kinds"]
          .as_array()
          .expect("dep_kinds")
          .iter()
          .any(|k| k["kind"].as_str() != Some("dev"))
      })
      .map(|d| d["pkg"].as_str().unwrap())
      .collect();
    links.insert(node["id"].as_str().unwrap(), deps);
  }
  let root = name_of
    .iter()
    .find(|(_, n)| **n == "stitch-space")
    .map(|(id, _)| *id)
    .expect("this crate");
  let mut seen = BTreeSet::from([root]);
  let mut todo = vec![root];
  while let Some(id) = todo.pop() {
    for d in &links[id] {
      if seen.insert(d) {
        todo.push(d);
      }
    }
  }
  let names: BTreeSet<&str> = seen.iter().map(|id| name_of[id]).collect();
  assert!(names.contains("stitch-sig"), "the walk sees dependencies");
  for f in FORBIDDEN {
    assert!(!names.contains(f), "{f} is reachable from stitch-space");
  }
  // And nothing of Stitch's but the signature primitives.
  let ours: Vec<&&str> = names.iter().filter(|n| n.starts_with("stitch-")).collect();
  assert_eq!(ours, [&"stitch-sig", &"stitch-space"]);
}
