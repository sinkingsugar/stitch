//! What `stitch id`, `stitch identity`, `stitch peer ls` and `stitch fleet
//! status` print, as lines. The running node answers them
//! (`Request::Trust`), so they work from a shell whose sandbox masks the
//! node's keys (design §2.3, masking): the command reads no key itself.
//! With no node running, the command makes the same lines from the data
//! directory, as it always did.

use std::path::Path;

use stitch_net::NodeState;

use crate::Result;

/// What to show (`Request::Trust`'s `what`).
pub const ID: &str = "id";
pub const IDENTITY: &str = "identity";
pub const PEERS: &str = "peers";
pub const FLEET: &str = "fleet";
/// Where the migration to Peer identity v2 stands (`stitch fleet
/// migrate`): its journal is in `identity/`.
pub const MIGRATE: &str = "migrate";

/// The lines of `what` for the running node: its `state`, its data
/// directory `data` and its endpoint ID (none: no network, read from
/// `node.key`).
pub(crate) fn lines(
  what: &str,
  state: &NodeState,
  data: &Path,
  endpoint: Option<String>,
) -> Result<Vec<String>> {
  let endpoint = |data: &Path| match endpoint {
    Some(e) => Ok(e),
    None => self::endpoint(data),
  };
  match what {
    ID => Ok(vec![endpoint(data)?]),
    IDENTITY => identity(data, &endpoint(data)?),
    PEERS => peers(state),
    FLEET => fleet(state),
    MIGRATE => Ok(migrate(data)),
    other => Err(crate::Error::Config(format!(
      "`{other}` is no view of the node's trust ({ID}, {IDENTITY}, {PEERS}, {FLEET}, {MIGRATE})"
    ))),
  }
}

/// The node's endpoint ID, from its key in `data` (made on first use).
pub fn endpoint(data: &Path) -> Result<String> {
  Ok(
    stitch_net::load_or_create_key(&data.join("node.key"))?
      .public()
      .to_string(),
  )
}

/// `stitch fleet migrate`: where the migration stands.
pub fn migrate(data: &Path) -> Vec<String> {
  crate::fleet_migrate::status(data)
    .lines()
    .map(str::to_owned)
    .collect()
}

/// `stitch fleet status`.
pub fn fleet(state: &NodeState) -> Result<Vec<String>> {
  if state.identity().is_none() {
    return Err(crate::Error::Config(
      "no fleet pinned here (`stitch fleet genesis` on the seed, `stitch join STITCH2…` elsewhere)"
        .into(),
    ));
  }
  Ok(status(&state.fleet_status()?))
}

/// `stitch identity`: the node's v2 identity (made on first use), its
/// endpoint, and the fleet it pinned.
pub fn identity(data: &Path, endpoint: &str) -> Result<Vec<String>> {
  let local = stitch_net::fleet::Local::load_or_create(&data.join("identity"))?;
  let mut out = vec![
    format!("node ID:      {}", local.node),
    format!("fingerprint:  {}", local.fingerprint()),
    format!("endpoint:     {endpoint} (a routing hint only)"),
  ];
  out.push(
    match stitch_net::trust::FleetPin::load(&data.join("identity/fleet.toml"))? {
      Some(pin) => format!(
        "fleet:        {} (genesis {})",
        pin.fleet,
        pin.genesis.fingerprint()
      ),
      None => "fleet:        none pinned (v1 only, as before)".into(),
    },
  );
  Ok(out)
}

/// `stitch peer ls`: the peers, what the running node last knew of each
/// (`peers-seen.toml`), and with a fleet pinned, its status.
pub fn peers(state: &NodeState) -> Result<Vec<String>> {
  let seen = state
    .seen_path()
    .map(|p| stitch_net::SeenPeers::load(&p))
    .unwrap_or_default();
  let mut out = Vec::new();
  for p in state.known_peers()? {
    let addrs: Vec<String> = p.addrs.iter().map(ToString::to_string).collect();
    out.push(format!("{:<12} {}  {}", p.name, p.id, addrs.join(" ")));
    if let Some(s) = seen.peer.get(&p.name) {
      out.push(format!("{:<12} {}", "", seen_line(s)));
    }
  }
  // Peer identity v2: who has access, the admins, the legacy list.
  if state.identity().is_some() {
    out.push(String::new());
    out.extend(status(&state.fleet_status()?));
  }
  Ok(out)
}

/// A peer's reachability: `reached 2m ago, direct 192.168.0.20:4433, 3 ms;
/// last sync 0.81s`, then the failure since, if any.
fn seen_line(s: &stitch_net::Seen) -> String {
  let mut parts = Vec::new();
  match s.reached {
    Some(at) => {
      let mut p = format!("reached {}", stitch_net::ago(at));
      match s.path {
        Some(stitch_net::PathKind::Direct) => {
          p.push_str(", direct");
          if let Some(a) = &s.addr {
            p.push_str(&format!(" {a}"));
          }
        }
        Some(stitch_net::PathKind::Relay) => p.push_str(", relay"),
        None => {}
      }
      if let Some(ms) = s.rtt_ms {
        p.push_str(&format!(", {ms} ms"));
      }
      parts.push(p);
    }
    None => parts.push("never reached".into()),
  }
  if let Some(ms) = s.sync_ms {
    parts.push(format!("last sync {:.2}s", ms as f64 / 1000.0));
  }
  if let (Some(at), Some(e)) = (s.failed, &s.error) {
    parts.push(format!("failed {}: {e}", stitch_net::ago(at)));
  }
  parts.join("; ")
}

/// A fleet's status.
fn status(st: &stitch_net::fleet::Status) -> Vec<String> {
  let mut out = vec![
    format!(
      "fleet {} (genesis {})",
      st.pin.fleet,
      st.pin.genesis.fingerprint()
    ),
    format!(
      "this node: {} {}{}",
      st.node,
      st.fingerprint,
      if st.admin { " (admin)" } else { "" }
    ),
  ];
  if let Some(o) = &st.overflow {
    out.push(format!("ROSTER REFUSED: {o}: nobody is let in on /2"));
  }
  if st.foreign_bundle {
    out.push("WARNING: an admission of this node's ID binds a bundle not its own".into());
  }
  if st.heads > 1 {
    out.push(format!(
      "WARNING: the authority chain is forked ({} heads): merge it",
      st.heads
    ));
  }
  out.push("admins (A*):".into());
  for (name, fp) in &st.admins {
    out.push(format!("  {name:<12} {fp}"));
  }
  out.push("nodes with access:".into());
  for (name, node, fp, seq, admin) in &st.members {
    let a = if *admin { " admin" } else { "" };
    out.push(format!("  {name:<12} {node} {fp} seq {seq}{a}"));
  }
  for n in &st.conflicts {
    out.push(format!(
      "  CONFLICT: {n} has conflicting admissions (denied until resolved)"
    ));
  }
  for n in &st.name_clashes {
    out.push(format!(
      "  NAME CLASH: `{n}` names more than one node: rename one"
    ));
  }
  let l = &st.legacy;
  out.push(format!(
    "legacy (v1) list{}:",
    if l.disabled {
      " (disabled: /1 off)"
    } else {
      ""
    }
  ));
  for p in &l.peers {
    let state = match (&p.upgraded, p.removed) {
      (Some(n), _) => format!("upgraded ({n}): /1 refused"),
      (None, true) => "removed: /1 refused".into(),
      (None, false) if l.disabled => "/1 off".into(),
      (None, false) => "still on /1".into(),
    };
    out.push(format!("  {:<12} {}  {state}", p.name, p.endpoint));
  }
  out.push(format!("verified statements kept: {}", st.verified));
  out
}
