//! Hard crate-graph isolation for `stitch-space-net` (docs/spaces.md,
//! identity-protocol-memory.md §3.1): nothing of the personal node's store,
//! records, blobs, or node protocol may be reachable from the space network
//! layer.

use std::collections::{BTreeSet, HashMap};
use std::process::Command;

const FORBIDDEN: [&str; 4] = [
  "stitch-store",
  "stitch-records",
  "stitch-net",
  "stitch-node",
];

#[test]
fn personal_node_crates_are_not_reachable_from_space_net() {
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
    .find(|(_, n)| **n == "stitch-space-net")
    .map(|(id, _)| *id)
    .expect("this crate");

  let mut seen = BTreeSet::new();
  let mut stack = vec![root];
  while let Some(id) = stack.pop() {
    if !seen.insert(id) {
      continue;
    }
    if let Some(deps) = links.get(id) {
      stack.extend(deps.iter().copied());
    }
  }
  let bad: Vec<&str> = seen
    .iter()
    .filter_map(|id| name_of.get(id).copied())
    .filter(|n| FORBIDDEN.contains(n))
    .collect();
  assert!(
    bad.is_empty(),
    "forbidden personal-node crates reachable from stitch-space-net: {bad:?}"
  );
}
