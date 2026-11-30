//! The PreToolUse hook that keeps agy to Stitch's tools: `agy acp`
//! ignores the permission rules of its settings, so every tool call goes
//! through this gate. Tools served over MCP (`mcp_<server>_<tool>`) run
//! without asking (Stitch's own rules and approvals apply when the call
//! reaches it); agy's own tools (files, commands, the web, subagents) are
//! refused, so nothing runs outside Stitch's records.
//!
//! Two of agy's own pass, for the tools Stitch configured lazy
//! (`EAGER_BUDGET`): `call_mcp_tool` naming the `stitch` server (the call
//! reaches Stitch's MCP endpoint as any other), and `read_file` of a file
//! in agy's schema directory of that server
//! (`$HOME/.gemini/antigravity-cli/mcp/stitch/<tool>.json`, where agy
//! writes each tool's schema for the model to read before calling it).
//!
//! The hook is a hidden `stitch` subcommand (`stitch antigravity-hook`):
//! agy runs it with the call as JSON on its input, and reads the
//! decision it prints.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// agy's schema directory of Stitch's server in `home` (agy's `$HOME`).
pub fn schema_dir(home: &Path) -> PathBuf {
  home
    .join(".gemini/antigravity-cli/mcp")
    .join(crate::mcp::SERVER)
}

/// Whether `path` is a schema file directly in `dir`, symbolic links and
/// `..` resolved.
fn a_schema(path: &str, dir: &Path) -> bool {
  let (Ok(file), Ok(dir)) = (std::fs::canonicalize(path), std::fs::canonicalize(dir)) else {
    return false;
  };
  file.parent() == Some(dir.as_path())
    && file.extension().is_some_and(|e| e == "json")
    && file.is_file()
}

/// The decision for a hook input (`{"toolCall": {"name": …, "args": …},
/// …}`); `schemas`: agy's schema directory of Stitch's server.
pub fn decision(input: &Value, schemas: Option<&Path>) -> Value {
  let name = input
    .pointer("/toolCall/name")
    .and_then(Value::as_str)
    .unwrap_or("");
  let arg = |k: &str| {
    input
      .pointer("/toolCall/args")
      .and_then(|a| a.get(k))
      .and_then(Value::as_str)
  };
  let pass = match name {
    n if n.starts_with("mcp_") => true,
    "call_mcp_tool" => arg("ServerName") == Some(crate::mcp::SERVER),
    "read_file" => match (arg("Path").or_else(|| arg("AbsolutePath")), schemas) {
      (Some(p), Some(dir)) => a_schema(p, dir),
      _ => false,
    },
    _ => false,
  };
  if pass {
    json!({"decision": "auto_approve"})
  } else {
    let name = if name.is_empty() { "this tool" } else { name };
    json!({
      "decision": "deny",
      "reason": format!("{name} is not available here; use the provided tools"),
    })
  }
}

/// Runs the hook: the call on standard input, the decision printed. An
/// input that does not parse is refused.
pub fn run() -> i32 {
  use std::io::Read as _;
  let mut text = String::new();
  let _ = std::io::stdin().read_to_string(&mut text);
  let input: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
  let schemas = std::env::var_os("HOME").map(|h| schema_dir(Path::new(&h)));
  println!("{}", decision(&input, schemas.as_deref()));
  0
}

#[cfg(test)]
mod tests {
  use super::*;

  fn call(name: &str, args: Value) -> Value {
    json!({"toolCall": {"name": name, "args": args, "id": "call_1"}, "conversationId": "c"})
  }

  #[test]
  fn only_mcp_tools_pass() {
    let d = |n: &str| decision(&call(n, json!({})), None);
    assert_eq!(
      d("mcp_stitch_shell_run"),
      json!({"decision": "auto_approve"})
    );
    for native in [
      "read_file",
      "run_command",
      "search_web",
      "call_mcp_tool",
      "browser_subagent",
    ] {
      let out = d(native);
      assert_eq!(out["decision"], "deny");
      assert_eq!(
        out["reason"],
        format!("{native} is not available here; use the provided tools")
      );
    }
    assert_eq!(decision(&Value::Null, None)["decision"], "deny");
  }

  /// Lazy tools: `call_mcp_tool` of Stitch's server only, and `read_file`
  /// of its schemas only (the shapes agy 1.5.20 sends).
  #[test]
  fn lazy_tools_are_called_and_read_through_stitchs_server_only() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let schemas = schema_dir(home);
    std::fs::create_dir_all(&schemas).unwrap();
    std::fs::write(schemas.join("schedule.json"), "{}").unwrap();
    std::fs::write(home.join(".gemini/antigravity-cli/secret.json"), "{}").unwrap();
    std::fs::write(schemas.join("notes.txt"), "").unwrap();
    std::fs::create_dir_all(home.join(".gemini/antigravity-cli/mcp/other")).unwrap();
    std::fs::write(home.join(".gemini/antigravity-cli/mcp/other/x.json"), "{}").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join("elsewhere.json"), schemas.join("link.json")).unwrap();
    std::fs::write(home.join("elsewhere.json"), "{}").unwrap();
    let d = |n: &str, args: Value| decision(&call(n, args), Some(&schemas))["decision"].clone();

    let mcp = |server: &str| json!({"ServerName": server, "ToolName": "schedule", "Arguments": {}});
    assert_eq!(d("call_mcp_tool", mcp("stitch")), "auto_approve");
    assert_eq!(d("call_mcp_tool", mcp("github")), "deny");
    assert_eq!(d("call_mcp_tool", json!({"ToolName": "schedule"})), "deny");

    let read = |p: PathBuf| json!({"Path": p.to_string_lossy()});
    assert_eq!(
      d("read_file", read(schemas.join("schedule.json"))),
      "auto_approve"
    );
    assert_eq!(
      d(
        "read_file",
        json!({"AbsolutePath": schemas.join("schedule.json").to_string_lossy()})
      ),
      "auto_approve"
    );
    for refused in [
      schemas.join("../../secret.json"),
      schemas.join("notes.txt"),
      schemas.join("missing.json"),
      schemas.join("link.json"),
      home.join(".gemini/antigravity-cli/mcp/other/x.json"),
      home.join("elsewhere.json"),
      PathBuf::from("schedule.json"),
    ] {
      assert_eq!(d("read_file", read(refused.clone())), "deny", "{refused:?}");
    }
    // Without a home to scope it, no file is read.
    assert_eq!(
      decision(
        &call("read_file", read(schemas.join("schedule.json"))),
        None
      )["decision"],
      "deny"
    );
  }
}
