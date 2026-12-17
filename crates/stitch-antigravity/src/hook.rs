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
//! `read_file` also passes for the media agy offloads from tool results
//! (images the model could not otherwise see):
//! `$HOME/.gemini/antigravity-cli/brain/<conversation>/.system_generated/steps/<n>/media_*`.
//! The MCP server adds a note after a result's images saying so (issue esnc).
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

/// Whether `path` is a media file agy offloaded from a tool result:
/// `<brain>/<conversation>/.system_generated/steps/<n>/media_*`, a regular
/// file, symbolic links and `..` resolved.
fn a_media(path: &str, brain: &Path) -> bool {
  let (Ok(file), Ok(brain)) = (std::fs::canonicalize(path), std::fs::canonicalize(brain)) else {
    return false;
  };
  let Ok(rest) = file.strip_prefix(&brain) else {
    return false;
  };
  let parts: Vec<_> = rest.components().map(|c| c.as_os_str()).collect();
  parts.len() == 5
    && parts[1] == ".system_generated"
    && parts[2] == "steps"
    && parts[4].to_string_lossy().starts_with("media_")
    && file.is_file()
}

/// The decision for a hook input (`{"toolCall": {"name": …, "args": …},
/// …}`); `home`: agy's `$HOME`, which scopes the files it may read.
pub fn decision(input: &Value, home: Option<&Path>) -> Value {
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
    "read_file" => match (arg("Path").or_else(|| arg("AbsolutePath")), home) {
      (Some(p), Some(home)) => {
        a_schema(p, &schema_dir(home)) || a_media(p, &home.join(".gemini/antigravity-cli/brain"))
      }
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

/// Environment variable set on headless `agy -p` image-generation runs:
/// holds the scratch root directory. When set, the hook allows only the
/// `image-generator` subagent, `generate_image`, `send_message`, and
/// reading files confined to that scratch directory.
pub const IMAGE_DIR_ENV: &str = "STITCH_AGY_IMAGE_DIR";

/// Whether `path` resolves to a regular file inside the allowed image-run
/// subtrees (`work/` or `home/.gemini/antigravity-cli/brain/`), preventing
/// access to outside files and to the isolated config/OAuth token under `home/`.
fn inside_root(path: &str, root: &Path) -> bool {
  let Ok(file) = std::fs::canonicalize(path) else {
    return false;
  };
  if !file.is_file() {
    return false;
  }
  let allowed = [
    root.join("work"),
    root.join("home/.gemini/antigravity-cli/brain"),
  ];
  allowed
    .iter()
    .any(|dir| std::fs::canonicalize(dir).is_ok_and(|d| file.starts_with(&d)))
}

/// The decision for a headless image-generation run confined to `root`.
pub fn image_decision(input: &Value, root: &Path) -> Value {
  let name = input
    .pointer("/toolCall/name")
    .and_then(Value::as_str)
    .unwrap_or("");
  let args = input.pointer("/toolCall/args");
  let arg = |k: &str| args.and_then(|a| a.get(k)).and_then(Value::as_str);
  let pass = match name {
    "invoke_subagent" => arg("TypeName") == Some("image-generator"),
    "send_message" => true,
    "generate_image" => match args.and_then(|a| a.get("ImagePaths")) {
      None | Some(Value::Null) => true,
      Some(Value::Array(paths)) => paths
        .iter()
        .all(|v| v.as_str().is_some_and(|p| inside_root(p, root))),
      Some(Value::String(p)) => inside_root(p, root),
      _ => false,
    },
    "read_file" | "view_file" => arg("Path")
      .or_else(|| arg("AbsolutePath"))
      .is_some_and(|p| inside_root(p, root)),
    _ => false,
  };
  if pass {
    json!({"decision": "auto_approve"})
  } else {
    let name = if name.is_empty() { "this tool" } else { name };
    json!({
      "decision": "deny",
      "reason": format!("{name} is not available during image generation"),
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
  let out = match std::env::var_os(IMAGE_DIR_ENV).filter(|v| !v.is_empty()) {
    Some(dir) => image_decision(&input, Path::new(&dir)),
    None => {
      let home = std::env::var_os("HOME").map(PathBuf::from);
      decision(&input, home.as_deref())
    }
  };
  println!("{out}");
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
    let d = |n: &str, args: Value| decision(&call(n, args), Some(home))["decision"].clone();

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

  /// Media agy offloads from tool results (issue 2026-12-10T064948Z-kqnf):
  /// readable only as `brain/<conv>/.system_generated/steps/<n>/media_*`.
  #[test]
  fn offloaded_tool_media_is_readable_and_nothing_else_in_brain() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let brain = home.join(".gemini/antigravity-cli/brain");
    let step = brain.join("conv/.system_generated/steps/3");
    std::fs::create_dir_all(&step).unwrap();
    std::fs::write(step.join("media_0.jpg"), "x").unwrap();
    std::fs::write(step.join("output.txt"), "x").unwrap();
    std::fs::write(brain.join("conv/notes.md"), "x").unwrap();
    std::fs::write(brain.join("media_1.jpg"), "x").unwrap();
    std::fs::write(home.join("media_2.jpg"), "x").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(home.join("media_2.jpg"), step.join("media_9.jpg")).unwrap();
    let d = |args: Value| decision(&call("read_file", args), Some(home))["decision"].clone();
    let read = |p: PathBuf| json!({"Path": p.to_string_lossy()});
    assert_eq!(d(read(step.join("media_0.jpg"))), "auto_approve");
    assert_eq!(
      d(json!({"AbsolutePath": step.join("media_0.jpg").to_string_lossy()})),
      "auto_approve"
    );
    for refused in [
      step.join("output.txt"),
      brain.join("conv/notes.md"),
      brain.join("media_1.jpg"),
      home.join("media_2.jpg"),
      step.join("media_9.jpg"),
      step.join("../../../../../../media_2.jpg"),
      step.join("media_missing.jpg"),
    ] {
      assert_eq!(d(read(refused.clone())), "deny", "{refused:?}");
    }
  }

  #[test]
  fn image_mode_allows_only_image_generator_and_scoped_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("run");
    let work = root.join("work");
    let cli = root.join("home/.gemini/antigravity-cli");
    let brain_conv = cli.join("brain/conv1");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&brain_conv).unwrap();
    let input = work.join("input_1.png");
    let output = brain_conv.join("out.png");
    let token = cli.join("antigravity-oauth-token");
    let outside = dir.path().join("secret.png");
    std::fs::write(&input, b"png").unwrap();
    std::fs::write(&output, b"png").unwrap();
    std::fs::write(&token, b"oauth-secret").unwrap();
    std::fs::write(&outside, b"secret").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, work.join("link.png")).unwrap();

    let d = |n: &str, args: Value| image_decision(&call(n, args), &root)["decision"].clone();
    assert_eq!(
      d("invoke_subagent", json!({"TypeName": "image-generator"})),
      "auto_approve"
    );
    assert_eq!(
      d("invoke_subagent", json!({"TypeName": "research"})),
      "deny"
    );
    assert_eq!(
      d("send_message", json!({"Message": "done"})),
      "auto_approve"
    );
    assert_eq!(
      d("generate_image", json!({"Prompt": "cat"})),
      "auto_approve"
    );
    assert_eq!(
      d(
        "generate_image",
        json!({"Prompt": "edit", "ImagePaths": [input.to_string_lossy()]})
      ),
      "auto_approve"
    );
    assert_eq!(
      d(
        "generate_image",
        json!({"Prompt": "edit", "ImagePaths": [outside.to_string_lossy()]})
      ),
      "deny"
    );
    assert_eq!(
      d("read_file", json!({"Path": input.to_string_lossy()})),
      "auto_approve"
    );
    assert_eq!(
      d(
        "view_file",
        json!({"AbsolutePath": input.to_string_lossy()})
      ),
      "auto_approve"
    );
    assert_eq!(
      d("read_file", json!({"Path": output.to_string_lossy()})),
      "auto_approve"
    );
    assert_eq!(
      d("read_file", json!({"Path": token.to_string_lossy()})),
      "deny"
    );
    assert_eq!(
      d("read_file", json!({"Path": outside.to_string_lossy()})),
      "deny"
    );
    #[cfg(unix)]
    assert_eq!(
      d(
        "read_file",
        json!({"Path": work.join("link.png").to_string_lossy()})
      ),
      "deny"
    );
    for refused in [
      "run_command",
      "write_file",
      "edit_file",
      "search_web",
      "define_subagent",
      "call_mcp_tool",
    ] {
      assert_eq!(d(refused, json!({})), "deny", "{refused}");
    }
  }
}
