//! Tool and skill sets (design §2.14): what a thread has, as ordered
//! entries that turn things on (`+x`, or `x`) or off (`-x`), the last entry
//! matching an item deciding.
//!
//! - **Tools:** a built-in group (`shell`, `web`, `viewer`, `files`, `weave`, `apps`,
//!   `memory`, `browser`, `calendar`, `maps`), an MCP server (`github`: all it offers), or a pattern over
//!   namespaced MCP tool names (`github__get_*`), or one built-in tool
//!   (`notify`). A bare name is a group when it names one (`spawn` names
//!   all of `weave`), else a built-in tool, else a server; `<name>__*`
//!   always means the server. A pattern matches groups and servers, never
//!   single built-in tools.
//! - **Skills:** a skill's name, or a pattern.
//!
//! Layers, in order: the built-in default (groups on, MCP tools off,
//! skills on), the node's `[mcp]` enable lists, the place's settings, then
//! the thread's own changes: `toolset` records in its repository, folded in
//! the order written, so changes made on two nodes offline both count.
//!
//! **Ceilings:** a thread another one started never gets more than that one
//! was allowed. What the parent's entries turn off explicitly (what is
//! merely not turned on restricts nothing) is kept with the child as
//! [`Ceilings`]: lists an item must pass too, whatever the child's own
//! entries say. Only what is written for the child later (the user's
//! `stitch thread tools`) comes after them and wins.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use stitch_records::{Author, Draft, NodeName, RecordId, Ref, kinds};
use stitch_store::{Index, RecordRoot};

use crate::mcp::glob;
use crate::{Error, Result};

/// The built-in tool groups and their tools.
pub const GROUPS: &[(&str, &[&str])] = &[
  (
    "shell",
    &[
      "shell_run",
      "shell_send",
      "shell_watch",
      "shell_wait",
      "watch_file",
      "unwatch",
      "jobs",
      "job_stop",
      "job_output",
      "shell_view",
      "shell_close",
    ],
  ),
  ("web", &["browse_web", "web_eval", "search_web"]),
  ("viewer", &["view_file", "zoom_image", "read_video"]),
  ("files", &["write_file", "edit_file", "commit_push"]),
  (
    "weave",
    &[
      "spawn",
      "send",
      "wait",
      "threads",
      "cancel",
      "models",
      "read_thread",
      "schedule",
      "wake_at",
      "subscribe",
      "event_reply",
      "notify",
      "call_user",
      "suggest_replies",
      "offer_actions",
      "report_issue",
      "transfer",
    ],
  ),
  // Off unless turned on (`OFF_BY_DEFAULT`): it starts fixers that change
  // Stitch's own code and spend money.
  ("self_improve", &["self_improve"]),
  ("memory", &["recall"]),
  ("images", &["generate_image"]),
  ("sound", &["generate_audio", "get_audio_result"]),
  // Closed questions over a text, answered by the decision model (design
  // §2.29): priced to the thread.
  ("decide", &["decide"]),
  ("apps", &["show_app"]),
  ("browser", crate::browser::engine::TOOLS),
  ("desktop", crate::desktop::tools::TOOLS),
  ("phone", crate::phone::TOOLS),
  ("calendar", crate::personal::CALENDAR_TOOLS),
  ("maps", crate::personal::MAPS_TOOLS),
];

/// Groups no thread has unless something turns them on: the user (`stitch
/// toolset`, a place's settings) or the node for its own threads (the
/// harness-issues schedule's). An agent cannot hand them on (`spawn`).
pub const OFF_BY_DEFAULT: &[&str] = &["self_improve"];

/// Whether `entries` turn on a group that is off by default.
pub fn enables_guarded(entries: &[Entry]) -> Option<&'static str> {
  OFF_BY_DEFAULT
    .iter()
    .copied()
    .find(|g| entries.iter().any(|e| e.on && e.pattern == *g))
}

/// The group a built-in tool belongs to.
pub fn group_of(tool: &str) -> Option<&'static str> {
  GROUPS
    .iter()
    .find(|(_, tools)| tools.contains(&tool))
    .map(|(g, _)| *g)
}

/// The group an entry's pattern names exactly (`spawn` names `weave`).
pub fn group_named(pattern: &str) -> Option<&'static str> {
  let pattern = if pattern == "spawn" { "weave" } else { pattern };
  GROUPS.iter().find(|(g, _)| *g == pattern).map(|(g, _)| *g)
}

/// The single built-in tool an entry's pattern names exactly, when it
/// names no group.
pub fn tool_named(pattern: &str) -> Option<&'static str> {
  if group_named(pattern).is_some() {
    return None;
  }
  GROUPS
    .iter()
    .flat_map(|(_, tools)| tools.iter().copied())
    .find(|t| *t == pattern)
}

/// Whether a bare name is Stitch's own (a group or a tool), so never an
/// MCP server's: that one is `<name>__*`.
pub fn built_in_name(pattern: &str) -> bool {
  group_named(pattern).is_some() || tool_named(pattern).is_some()
}

/// Refuses entries that name nothing: neither a group, a built-in tool nor
/// one of `servers` (every MCP server some node of the user's has). For
/// entries being written; stored ones are read whatever they name.
pub fn check_known(entries: &[Entry], servers: &[String]) -> Result<()> {
  for e in entries {
    let p = e.pattern.as_str();
    let known = p == "*"
      || match p.split_once("__") {
        Some((server, _)) => servers.iter().any(|s| glob(server, s)),
        None => {
          built_in_name(p)
            || servers.iter().any(|s| glob(p, s))
            || (p.contains('*') && GROUPS.iter().any(|(g, _)| glob(p, g)))
        }
      };
    if known {
      continue;
    }
    let skills = p.starts_with("otter_") || p == "read_skill";
    return Err(Error::Config(if skills {
      format!(
        "`{e}`: {p} is not in the tool set: the otter_* tools and read_skill follow the \
         thread's skills (turn skills on or off instead, as `-otter`)"
      )
    } else {
      let groups: Vec<&str> = GROUPS.iter().map(|(g, _)| *g).collect();
      format!(
        "`{e}` names no tool: give a group ({}), one built-in tool (`notify`), an MCP server \
         ({}), or a pattern matching a group, a server or a server's tools (`github__get_*`)",
        groups.join(", "),
        if servers.is_empty() {
          "none is configured".to_owned()
        } else {
          servers.join(", ")
        }
      )
    }));
  }
  Ok(())
}

/// One change: something turned on or off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
  pub on: bool,
  pub pattern: String,
}

impl Entry {
  /// `+x` or `x` (on), `-x` (off).
  pub fn parse(s: &str) -> Result<Entry> {
    let s = s.trim();
    let (on, pattern) = match s.strip_prefix('-') {
      Some(p) => (false, p),
      None => (true, s.strip_prefix('+').unwrap_or(s)),
    };
    let ok = !pattern.is_empty()
      && pattern.len() <= 128
      && !pattern.starts_with(['+', '-'])
      && pattern
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*'));
    if !ok {
      return Err(Error::Config(format!(
        "`{s}`: name a tool group, an MCP server, a pattern such as github__get_* or a \
         skill, with + to turn it on or - to turn it off"
      )));
    }
    Ok(Entry {
      on,
      pattern: pattern.to_owned(),
    })
  }

  pub fn on(pattern: &str) -> Entry {
    Entry {
      on: true,
      pattern: pattern.to_owned(),
    }
  }

  pub fn off(pattern: &str) -> Entry {
    Entry {
      on: false,
      pattern: pattern.to_owned(),
    }
  }
}

/// `+x` or `x` (on), `-x` (off), unchecked: for entries written in code.
impl From<&str> for Entry {
  fn from(s: &str) -> Entry {
    match s.strip_prefix('-') {
      Some(p) => Entry::off(p),
      None => Entry::on(s.strip_prefix('+').unwrap_or(s)),
    }
  }
}

impl PartialEq<&str> for Entry {
  fn eq(&self, other: &&str) -> bool {
    let (on, pattern) = match other.strip_prefix('-') {
      Some(p) => (false, p),
      None => (true, other.strip_prefix('+').unwrap_or(other)),
    };
    self.on == on && self.pattern == pattern
  }
}

impl std::fmt::Display for Entry {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "{}{}", if self.on { '+' } else { '-' }, self.pattern)
  }
}

/// Entries as written (`+x`, `x`, `-x`).
pub fn parse_all(list: &[String]) -> Result<Vec<Entry>> {
  list
    .iter()
    .filter(|s| !s.trim().is_empty())
    .map(|s| Entry::parse(s))
    .collect()
}

/// Whether `pattern` matches built-in group `group`.
pub fn matches_group(pattern: &str, group: &str) -> bool {
  if pattern.contains("__") {
    return false;
  }
  match group_named(pattern) {
    Some(g) => g == group,
    None => pattern.contains('*') && glob(pattern, group),
  }
}

/// Whether `pattern` matches built-in tool `tool`: its name, or its
/// group's.
pub fn matches_builtin(pattern: &str, tool: &str) -> bool {
  match tool_named(pattern) {
    Some(t) => t == tool,
    None => group_of(tool).is_some_and(|g| matches_group(pattern, g)),
  }
}

/// Whether `pattern` matches MCP tool `name` (namespaced) of `server`.
pub fn matches_tool(pattern: &str, server: &str, name: &str) -> bool {
  if pattern.contains("__") {
    glob(pattern, name)
  } else if built_in_name(pattern) {
    false
  } else {
    glob(pattern, server)
  }
}

/// Whether `pattern` could match some tool of `server`.
pub fn may_match_server(pattern: &str, server: &str) -> bool {
  match pattern.split_once("__") {
    Some((s, _)) => glob(s, server),
    None => !built_in_name(pattern) && glob(pattern, server),
  }
}

/// What a thread may not go past, from whoever started it: lists of
/// entries, each of which an item must pass (on unless the last entry
/// matching it turns it off), on top of the thread's own entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ceilings {
  pub tools: Vec<Vec<Entry>>,
  pub skills: Vec<Vec<Entry>>,
}

impl Ceilings {
  pub fn is_empty(&self) -> bool {
    self.tools.is_empty() && self.skills.is_empty()
  }

  /// These and `more`, each list once; one that turns nothing off holds
  /// nothing and is left out.
  pub fn and(mut self, more: Ceilings) -> Ceilings {
    let add = |to: &mut Vec<Vec<Entry>>, lists: Vec<Vec<Entry>>| {
      for l in lists {
        if l.iter().any(|e| !e.on) && !to.contains(&l) {
          to.push(l);
        }
      }
    };
    add(&mut self.tools, more.tools);
    add(&mut self.skills, more.skills);
    self
  }

  /// Whether they let built-in tool `tool` be on.
  pub fn allow_builtin(&self, tool: &str) -> bool {
    self
      .tools
      .iter()
      .all(|c| decide(c, true, |p| matches_builtin(p, tool)))
  }

  /// As a record's lists of entry lists.
  pub fn to_toml(lists: &[Vec<Entry>]) -> toml::Value {
    toml::Value::Array(lists.iter().map(|l| entries_toml(l)).collect())
  }

  /// A record's `key`. A list this build cannot read turns everything
  /// off: a ceiling is never lost.
  pub fn read(fields: &serde_json::Map<String, Value>, key: &str) -> Vec<Vec<Entry>> {
    let closed = || vec![Entry::off("*")];
    match fields.get(key) {
      None | Some(Value::Null) => Vec::new(),
      Some(Value::Array(lists)) => lists
        .iter()
        .map(|l| {
          l.as_array()
            .and_then(|l| {
              l.iter()
                .map(|e| e.as_str().and_then(|e| Entry::parse(e).ok()))
                .collect::<Option<Vec<Entry>>>()
            })
            .unwrap_or_else(closed)
        })
        .collect(),
      Some(_) => vec![closed()],
    }
  }
}

/// Changes to a thread's sets: entries, and the ceilings under them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
  pub tools: Vec<Entry>,
  pub skills: Vec<Entry>,
  pub ceilings: Ceilings,
}

impl Changes {
  pub fn is_empty(&self) -> bool {
    self.tools.is_empty() && self.skills.is_empty() && self.ceilings.is_empty()
  }

  /// A record's own (a `toolset`, a `schedule` whose tool entries are
  /// `tools_key`).
  pub fn read(fields: &serde_json::Map<String, Value>, tools_key: &str) -> Changes {
    let list = |key: &str| -> Vec<Entry> {
      fields
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
          a.iter()
            .filter_map(Value::as_str)
            .filter_map(|s| Entry::parse(s).ok())
            .collect()
        })
        .unwrap_or_default()
    };
    Changes {
      tools: list(tools_key),
      skills: list("skills"),
      ceilings: Ceilings {
        tools: Ceilings::read(fields, "tool_ceilings"),
        skills: Ceilings::read(fields, "skill_ceilings"),
      },
    }
  }

  /// Written on `draft`, what is empty left out.
  pub fn write(&self, mut draft: Draft, tools_key: &str) -> Result<Draft> {
    if !self.tools.is_empty() {
      draft = draft.field(tools_key, entries_toml(&self.tools))?;
    }
    if !self.skills.is_empty() {
      draft = draft.field("skills", entries_toml(&self.skills))?;
    }
    if !self.ceilings.tools.is_empty() {
      draft = draft.field("tool_ceilings", Ceilings::to_toml(&self.ceilings.tools))?;
    }
    if !self.ceilings.skills.is_empty() {
      draft = draft.field("skill_ceilings", Ceilings::to_toml(&self.ceilings.skills))?;
    }
    Ok(draft)
  }

  /// With `later`, written after these: its entries win over these
  /// ceilings too, its own ceilings over neither.
  fn then(&mut self, later: Changes) {
    for c in &mut self.ceilings.tools {
      c.extend(later.tools.iter().cloned());
    }
    for c in &mut self.ceilings.skills {
      c.extend(later.skills.iter().cloned());
    }
    self.tools.extend(later.tools);
    self.skills.extend(later.skills);
    self.ceilings.tools.extend(later.ceilings.tools);
    self.ceilings.skills.extend(later.ceilings.skills);
  }
}

fn entries_toml(l: &[Entry]) -> toml::Value {
  toml::Value::Array(l.iter().map(|e| e.to_string().into()).collect())
}

/// The last entry matching, or `default`.
pub fn decide(entries: &[Entry], default: bool, matches: impl Fn(&str) -> bool) -> bool {
  entries
    .iter()
    .rev()
    .find(|e| matches(&e.pattern))
    .map_or(default, |e| e.on)
}

/// A thread's tool and skill entries, every layer in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Selection {
  pub tools: Vec<Entry>,
  pub skills: Vec<Entry>,
  /// What whoever started the thread was not allowed.
  pub ceilings: Ceilings,
  /// The skills it has whose files are another node's: `read_skill`
  /// returns their text.
  pub remote_skills: Vec<RemoteSkill>,
  /// The thread's mode as the user last switched it (`true`: read-only),
  /// told to the model with its instructions; `None`: never switched.
  pub read_only_switch: Option<bool>,
  /// An app's thread (design §2.22): only these skills, the ones its
  /// grant binds that are still what was granted.
  pub bound: Option<Bound>,
  /// The capability profiles of the schedule that started the turn
  /// (docs/events.md): a ceiling on its tools and Otter shards, on top of
  /// its thread's taint (read at each call, `crate::profile::Ceiling`).
  pub profiles: Vec<crate::profile::Profile>,
  /// The turn is the user's own (his message, his press): its thread's
  /// taint does not hold it until an untrusted ask is woven into it
  /// (`crate::profile::UserTurn`, docs/events.md).
  pub user: Option<crate::profile::UserTurn>,
}

/// The skills an app's grant binds, as they stand: their SKILL.md files
/// here, and Stitch's own by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bound {
  pub files: Vec<std::path::PathBuf>,
  pub built_in: Vec<String>,
}

/// A skill that is not a file here, read with `read_skill`: a place's as
/// its record carries it (design §2.14), or one of Stitch's own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteSkill {
  pub name: String,
  /// The node whose files it was read from (`stitch`: built in).
  pub node: String,
  pub text: String,
  /// The files next to its SKILL.md (a built-in's: references, templates),
  /// by path.
  pub files: Vec<(String, String)>,
}

impl Selection {
  /// Whether built-in tool `tool` is on (on unless an entry turns it, or
  /// its group, off).
  pub fn builtin_on(&self, tool: &str) -> bool {
    let Some(group) = group_of(tool) else {
      return false;
    };
    // A group off by default is turned on by its name only, never by a
    // pattern (`+*` turns the others on again, not it).
    let on = if OFF_BY_DEFAULT.contains(&group) {
      decide(&self.tools, false, |p| p == group)
    } else {
      decide(&self.tools, true, |p| matches_builtin(p, tool))
    };
    on && self.ceilings.allow_builtin(tool)
  }

  /// The tools of `group` that are on.
  pub fn group_tools(&self, group: &str) -> Vec<&'static str> {
    GROUPS
      .iter()
      .filter(|(g, _)| *g == group)
      .flat_map(|(_, tools)| tools.iter().copied())
      .filter(|t| self.builtin_on(t))
      .collect()
  }

  /// Whether some tool of `group` is on.
  pub fn group_on(&self, group: &str) -> bool {
    !self.group_tools(group).is_empty()
  }

  /// Whether MCP tool `name` of `server` is on (off until listed).
  pub fn tool_on(&self, server: &str, name: &str) -> bool {
    self.mcp_on(|p| matches_tool(p, server, name))
  }

  /// Whether what `matches` of the MCP tools is on.
  pub fn mcp_on(&self, matches: impl Fn(&str) -> bool) -> bool {
    decide(&self.tools, false, &matches)
      && self
        .ceilings
        .tools
        .iter()
        .all(|c| decide(c, true, &matches))
  }

  /// Whether skill `name` is on (on unless turned off).
  pub fn skill_on(&self, name: &str) -> bool {
    decide(&self.skills, true, |p| glob(p, name))
      && self
        .ceilings
        .skills
        .iter()
        .all(|c| decide(c, true, |p| glob(p, name)))
  }

  /// The tool entries that turn MCP tools on or off, for `McpTools`.
  pub fn mcp(&self) -> Vec<Entry> {
    self
      .tools
      .iter()
      .filter(|e| e.pattern.contains("__") || !built_in_name(&e.pattern))
      .cloned()
      .collect()
  }

  /// What a thread started by this one may not go past: its own entries
  /// (every layer) and what it may not go past itself. None of a list
  /// that turns nothing off.
  pub fn for_children(&self) -> Ceilings {
    Ceilings::default()
      .and(Ceilings {
        tools: vec![self.tools.clone()],
        skills: vec![self.skills.clone()],
      })
      .and(self.ceilings.clone())
  }
}

/// A thread's own changes, folded in the order written; of those written in
/// the same millisecond, the ones with ceilings first, so that a change
/// lifting them counts. None recorded is no change; an index that cannot be
/// read is an error, never "nothing holds it".
pub fn changes(index: &Index, thread: &RecordId) -> Result<Changes> {
  Ok(fold(
    index
      .sources(kinds::TOOLSET, "thread", thread, None)?
      .into_iter()
      .filter_map(|r| {
        let read = Changes::read(r.fields.as_object()?, "tools");
        Some((r.created, r.id, read))
      })
      .collect(),
  ))
}

fn fold(mut records: Vec<(jiff::Timestamp, RecordId, Changes)>) -> Changes {
  records.sort_by(|(at, a, x), (bt, b, y)| {
    (at, x.ceilings.is_empty(), a).cmp(&(bt, y.ceilings.is_empty(), b))
  });
  let mut out = Changes::default();
  for (_, _, c) in records {
    out.then(c);
  }
  out
}

/// `changes`, for the thread's own turn: what cannot be read lets it have
/// nothing.
pub fn changes_or_closed(index: &Index, thread: &RecordId) -> Changes {
  changes(index, thread).unwrap_or_else(|e| {
    eprintln!("thread {thread}: its tool set cannot be read, so everything is off: {e}");
    Changes {
      ceilings: Ceilings {
        tools: vec![vec![Entry::off("*")]],
        skills: vec![vec![Entry::off("*")]],
      },
      ..Changes::default()
    }
  })
}

/// A thread's own entries, in the order written: tools, then skills. What
/// they come to is `changes`', under its ceilings.
pub fn thread_changes(index: &Index, thread: &RecordId) -> (Vec<Entry>, Vec<Entry>) {
  let c = changes_or_closed(index, thread);
  (c.tools, c.skills)
}

/// The refusal of a group only the user turns on (`enables_guarded`).
pub fn not_handed_on(group: &str) -> Error {
  Error::Config(format!(
    "`{group}` cannot be handed on: only the user turns it on for a thread (`stitch thread tools`)"
  ))
}

/// Writes changes to a thread's sets as a `toolset` record in `root`, its
/// repository (the thread may not be written yet: a new one's changes
/// come before its first step).
pub fn write_changes(
  root: &RecordRoot,
  index: &std::sync::Mutex<Index>,
  node: &NodeName,
  thread: &RecordId,
  changes: &Changes,
) -> Result<()> {
  let mut changes = changes.clone();
  // A group off by default that the ceilings refuse is not even written
  // as asked for.
  changes.tools.retain(|e| {
    !(e.on
      && OFF_BY_DEFAULT.contains(&e.pattern.as_str())
      && !changes.ceilings.allow_builtin(&e.pattern))
  });
  if changes.is_empty() {
    return Ok(());
  }
  let mut said: Vec<String> = changes.tools.iter().map(Entry::to_string).collect();
  said.extend(changes.skills.iter().map(|e| format!("skill {e}")));
  if !changes.ceilings.is_empty() {
    said.push("(never more than what started it)".into());
  }
  let draft = Draft::new(kinds::TOOLSET, Author::user(node.clone()))?
    .reference("thread", Ref::to(thread.clone()))?
    .body(format!("# {}\n", said.join(" ")));
  root.publish(node, changes.write(draft, "tools")?)?;
  index.lock().expect("index lock").refresh(root)?;
  Ok(())
}

/// What turning `name` on or off says when it is not.
pub fn how_to_change(thread: &RecordId, name: &str, on: bool) -> String {
  let sign = if on { '+' } else { '-' };
  format!("/tools in the TUI, or `stitch thread tools {thread} {sign}{name}`")
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  fn entries(list: &[&str]) -> Vec<Entry> {
    list.iter().map(|s| Entry::parse(s).unwrap()).collect()
  }

  #[test]
  fn the_last_matching_entry_decides() {
    let s = Selection {
      tools: entries(&[
        "github",
        "-web",
        "github__create_*",
        "-github__create_issue",
        "+*",
      ]),
      skills: entries(&["-*", "+mail"]),
      ..Selection::default()
    };
    // `+*` turns every group and server on again, but those off by
    // default.
    assert!(s.group_on("web"));
    assert!(!s.group_on("self_improve"));
    assert!(!Selection::default().group_on("self_improve"));
    let on = Selection {
      tools: entries(&["+self_improve"]),
      ..Selection::default()
    };
    assert!(on.group_on("self_improve"));
    assert_eq!(
      enables_guarded(&entries(&["+self_improve"])),
      Some("self_improve")
    );
    assert_eq!(enables_guarded(&entries(&["-self_improve", "+web"])), None);
    assert!(s.tool_on("github", "github__create_issue"));
    let s = Selection {
      tools: entries(&["github", "-web", "-github__create_*", "spawn"]),
      skills: entries(&["-*", "+mail"]),
      ..Selection::default()
    };
    assert!(!s.group_on("web"));
    assert!(s.group_on("shell"), "groups are on by default");
    assert!(s.group_on("weave"), "spawn names weave");
    assert!(s.tool_on("github", "github__get_issue"));
    assert!(!s.tool_on("github", "github__create_issue"));
    assert!(
      !s.tool_on("fetch", "fetch__fetch"),
      "MCP tools are off until listed"
    );
    assert!(s.skill_on("mail"));
    assert!(!s.skill_on("release"));
  }

  #[test]
  fn a_single_tool_is_named_between_groups_and_servers() {
    let s = Selection {
      tools: entries(&["-*", "+notify", "+self_improve"]),
      ..Selection::default()
    };
    assert_eq!(s.group_tools("weave"), ["notify"]);
    assert!(s.group_on("weave") && !s.group_on("shell"));
    // A server of that name is `notify__*`; a pattern names no tool.
    assert!(!s.tool_on("notify", "notify__push"));
    let s = Selection {
      tools: entries(&["-*", "+shell_*", "+notify__*"]),
      ..Selection::default()
    };
    assert!(!s.builtin_on("shell_run") && s.tool_on("notify", "notify__push"));
    // `spawn` is the group, both ways.
    let s = Selection {
      tools: entries(&["-spawn", "+send"]),
      ..Selection::default()
    };
    assert_eq!(s.group_tools("weave"), ["send"]);
  }

  #[test]
  fn a_ceiling_holds_what_was_turned_off_until_a_later_change() {
    let parent = Selection {
      tools: entries(&["+github", "-shell", "-github__create_*"]),
      skills: entries(&["-release"]),
      ..Selection::default()
    };
    // What is merely not on restricts nothing.
    assert!(Selection::default().for_children().is_empty());
    let plain = Selection {
      tools: entries(&["+github"]),
      ..Selection::default()
    };
    assert!(plain.for_children().is_empty());
    let mut own = Changes {
      tools: entries(&["+*", "+shell", "+shell_run", "+self_improve"]),
      skills: entries(&["+*"]),
      ceilings: parent.for_children(),
    };
    let sel = |c: &Changes| Selection {
      tools: c.tools.clone(),
      skills: c.skills.clone(),
      ceilings: c.ceilings.clone(),
      ..Selection::default()
    };
    let child = sel(&own);
    assert!(!child.builtin_on("shell_run") && child.builtin_on("spawn"));
    assert!(child.tool_on("github", "github__get_issue"));
    assert!(!child.tool_on("github", "github__create_issue"));
    assert!(child.tool_on("fetch", "fetch__fetch"), "never turned off");
    assert!(!child.skill_on("release") && child.skill_on("mail"));
    // Its own children: its entries turn nothing off, so only the same.
    assert_eq!(child.for_children(), parent.for_children());

    // Written and read again, then the user's change.
    let draft = Draft::new(kinds::TOOLSET, Author::user("a".parse().unwrap())).unwrap();
    let record = own.write(draft, "tools").unwrap().into_record(
      "2026-12-29T000000Z-a-aaaa".parse().unwrap(),
      jiff::Timestamp::now(),
    );
    let fields = serde_json::to_value(&record.fields).unwrap();
    assert_eq!(Changes::read(fields.as_object().unwrap(), "tools"), own);
    own.then(Changes {
      tools: entries(&["+shell"]),
      ..Changes::default()
    });
    assert!(sel(&own).builtin_on("shell_run"));
    assert!(!sel(&own).skill_on("release"));

    // One this build cannot read holds everything.
    let odd = json!({"tool_ceilings": [["-web", 3]]});
    let c = Changes::read(odd.as_object().unwrap(), "tools").ceilings;
    assert!(!c.allow_builtin("view_file"));
  }

  #[test]
  fn a_lift_in_the_same_millisecond_counts() {
    let at = jiff::Timestamp::now();
    let held = Changes {
      ceilings: Ceilings {
        tools: vec![entries(&["-shell"])],
        skills: Vec::new(),
      },
      ..Changes::default()
    };
    let lift = Changes {
      tools: entries(&["+shell"]),
      ..Changes::default()
    };
    // The lift's ID sorts first.
    let (a, b) = ("2026-12-29T000000Z-a-aaaa", "2026-12-29T000000Z-a-bbbb");
    let c = fold(vec![
      (at, a.parse().unwrap(), lift),
      (at, b.parse().unwrap(), held),
    ]);
    assert!(c.ceilings.allow_builtin("shell_run"));
  }

  /// A thread's sets written in two repositories: held where both are, in
  /// either order, until a change that lifts both.
  #[test]
  fn two_copies_of_a_threads_sets_hold_and_lift_as_one() {
    let at = jiff::Timestamp::now();
    let later = |s: i64| at + jiff::SignedDuration::from_secs(s);
    let id: RecordId = "2026-12-29T000000Z-a-aaaa".parse().unwrap();
    let sets = Changes {
      tools: entries(&["+*", "+shell"]),
      skills: entries(&["+*"]),
      ceilings: Ceilings {
        tools: vec![entries(&["-shell"])],
        skills: vec![entries(&["-release"])],
      },
    };
    let lift = Changes {
      tools: entries(&["+shell"]),
      skills: entries(&["+release"]),
      ..Changes::default()
    };
    let sel = |records: Vec<(jiff::Timestamp, RecordId, Changes)>| {
      let c = fold(records);
      Selection {
        tools: c.tools,
        skills: c.skills,
        ceilings: c.ceilings,
        ..Selection::default()
      }
    };
    // As `claim` copies it: what the first record folds to.
    let copy = fold(vec![(at, id.clone(), sets.clone())]);
    let one = (at, id.clone(), sets);
    // Its clock ahead of the first's, or behind.
    for when in [later(1), later(-1)] {
      let both = vec![one.clone(), (when, id.clone(), copy.clone())];
      let held = sel(both.clone());
      assert!(!held.builtin_on("shell_run") && !held.skill_on("release"));
      assert!(!held.for_children().allow_builtin("shell_run"));
      let mut lifted = both;
      lifted.push((later(2), id.clone(), lift.clone()));
      let lifted = sel(lifted);
      assert!(lifted.builtin_on("shell_run") && lifted.skill_on("release"));
    }
  }

  #[test]
  fn sets_that_cannot_be_read_turn_everything_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("index.sqlite");
    let index = Index::open(&path).unwrap();
    let t: RecordId = "2026-12-29T000000Z-a-aaaa".parse().unwrap();
    assert_eq!(changes(&index, &t).unwrap(), Changes::default());
    // Its tables gone under it.
    rusqlite::Connection::open(&path)
      .unwrap()
      .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE edges;")
      .unwrap();
    assert!(changes(&index, &t).is_err());
    let c = changes_or_closed(&index, &t).ceilings;
    assert!(!c.allow_builtin("shell_run") && !c.allow_builtin("notify"));
    assert!(!c.skills.is_empty());
  }

  #[test]
  fn an_entry_that_names_nothing_is_not_known() {
    let servers = ["github".to_owned()];
    let ok = [
      "*",
      "-*",
      "shell",
      "spawn",
      "-notify",
      "web*",
      "github",
      "git*",
      "github__get_*",
      "*__get",
    ];
    check_known(&entries(&ok), &servers).unwrap();
    for bad in [
      "-shel",
      "fetch",
      "fetch__x",
      "shell_*",
      "otter_run",
      "read_skill",
    ] {
      let e = check_known(&entries(&[bad]), &servers)
        .unwrap_err()
        .to_string();
      assert!(e.contains(bad), "{e}");
    }
  }

  #[test]
  fn a_bare_group_name_is_the_group_and_name_star_the_server() {
    let s = Selection {
      tools: entries(&["-memory", "memory__*"]),
      ..Selection::default()
    };
    assert!(!s.group_on("memory"));
    assert!(s.tool_on("memory", "memory__create_entities"));
    let s = Selection {
      tools: entries(&["memory"]),
      ..Selection::default()
    };
    assert!(!s.tool_on("memory", "memory__create_entities"));
    assert!(may_match_server("memory__*", "memory"));
    assert!(!may_match_server("memory", "memory"));
    assert!(may_match_server("git*", "github"));
    assert_eq!(s.mcp(), Vec::<Entry>::new());
  }

  #[test]
  fn entries_parse_with_their_sign() {
    assert_eq!(Entry::parse("+github").unwrap(), Entry::on("github"));
    assert_eq!(
      Entry::parse("github__get_*").unwrap(),
      Entry::on("github__get_*")
    );
    assert_eq!(Entry::parse(" -web ").unwrap(), Entry::off("web"));
    assert_eq!(Entry::off("web").to_string(), "-web");
    for bad in ["", "+", "-", "a b", "x/y", "+-x"] {
      assert!(Entry::parse(bad).is_err(), "{bad}");
    }
  }
}
