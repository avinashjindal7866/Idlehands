//! One-time setup shared by the CLI and the desktop app: pairing a machine and
//! connecting Claude Code.

use crate::client::Client;
use crate::config::{Config, Sharing};
use crate::secrets;
use anyhow::{Context, Result};
use idlehands_proto::{AccessLevel, LoginMode};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// This machine's short name ("Avinashs-MacBook-Air").
pub fn hostname() -> String {
    std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "machine".into())
}

/// Trade a one-time code for this machine's own token and save the config.
pub async fn pair(server: &str, code: &str, name: Option<&str>, level: AccessLevel) -> Result<Config> {
    let (sk, pk) = secrets::generate_keypair();
    let name = name.map(str::to_string).unwrap_or_else(hostname);
    let server = server.trim().trim_end_matches('/').to_string();
    let v: Value = Client::new(&server, None).post("/v1/pair", &json!({ "code": code, "device_name": name, "public_key": pk })).await?;
    let cfg = Config {
        server,
        device_id: v["device_id"].as_str().unwrap_or_default().into(),
        user: v["user"].as_str().unwrap_or_default().into(),
        token: v["token"].as_str().unwrap_or_default().into(),
        secret_key: sk,
        public_key: pk,
        sharing: Sharing { level, ..Sharing::default() },
        auto_offload: true,
        default_login: LoginMode::ByoApiKey,
    };
    cfg.save()?;
    Ok(cfg)
}

fn claude_settings_path() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var("HOME").context("HOME not set")?).join(".claude/settings.json"))
}

fn is_our_hook(group: &Value) -> bool {
    group["hooks"].as_array().is_some_and(|h| {
        h.iter().any(|x| x["command"].as_str().is_some_and(|c| c.contains("idlehands") && c.contains(" hook ")) || x["command"].as_str().is_some_and(|c| c.contains("Idlehands") && c.contains(" hook ")))
    })
}

/// Rewrite Claude Code settings JSON so it carries exactly one set of our hooks
/// pointing at `exe` (or none when `exe` is None). Other settings are untouched.
pub fn with_hooks(mut s: Value, exe: Option<&str>) -> Result<Value> {
    if !s.is_object() {
        s = json!({});
    }
    let obj = s.as_object_mut().context("settings")?;
    let hooks = obj.entry("hooks").or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    let map = hooks.as_object_mut().context("hooks")?;
    for (event, mode, matcher) in [("PreToolUse", "pre", Some("*")), ("PostToolUse", "post", Some("*")), ("UserPromptSubmit", "prompt", None)] {
        let list = map.entry(event).or_insert_with(|| json!([]));
        if !list.is_array() {
            *list = json!([]);
        }
        let arr = list.as_array_mut().context("hook list")?;
        arr.retain(|g| !is_our_hook(g));
        if let Some(exe) = exe {
            let mut group = json!({ "hooks": [{ "type": "command", "command": format!("'{exe}' hook {mode}"), "timeout": 5 }] });
            if let Some(m) = matcher {
                group["matcher"] = json!(m);
            }
            arr.push(group);
        }
    }
    map.retain(|_, v| !v.as_array().is_some_and(|a| a.is_empty()));
    if map.is_empty() {
        obj.remove("hooks");
    }
    Ok(s)
}

fn write_settings(exe: Option<&str>) -> Result<PathBuf> {
    let path = claude_settings_path()?;
    let current: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    let next = with_hooks(current, exe)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&next)? + "\n")?;
    Ok(path)
}

/// Register the MCP server and hooks with Claude Code. Returns progress lines.
pub fn install_claude(exe: &Path) -> Result<Vec<String>> {
    let exe_s = exe.display().to_string();
    let mut out = vec![];
    let _ = std::process::Command::new("claude").args(["mcp", "remove", "idlehands", "-s", "user"]).output();
    match std::process::Command::new("claude").args(["mcp", "add", "idlehands", "-s", "user", "--", &exe_s, "mcp"]).output() {
        Ok(o) if o.status.success() => out.push("✓ registered MCP server 'idlehands'".to_string()),
        _ => out.push(format!("! could not run `claude mcp add`; add it yourself: claude mcp add idlehands -s user -- {exe_s} mcp")),
    }
    let path = write_settings(Some(&exe_s))?;
    out.push(format!("✓ hooks added to {} (your other settings are unchanged)", path.display()));
    Ok(out)
}

/// Remove our MCP server and hooks from Claude Code.
pub fn uninstall_claude() -> Result<()> {
    let _ = std::process::Command::new("claude").args(["mcp", "remove", "idlehands", "-s", "user"]).output();
    write_settings(None)?;
    Ok(())
}

/// Whether Claude Code currently has our hooks installed.
pub fn claude_connected() -> bool {
    let Ok(path) = claude_settings_path() else { return false };
    let Some(s) = std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return false };
    s["hooks"]["PreToolUse"].as_array().is_some_and(|a| a.iter().any(is_our_hook))
}

/// Whether the `claude` CLI is installed.
pub fn claude_installed() -> bool {
    std::process::Command::new("claude").arg("--version").output().is_ok_and(|o| o.status.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_install_once_keep_other_settings_and_uninstall_cleanly() {
        let start = json!({ "model": "opus", "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "other-tool" }] }] } });
        let once = with_hooks(start.clone(), Some("/Apps/Idlehands.app/Contents/MacOS/idlehands")).unwrap();
        let twice = with_hooks(once.clone(), Some("/Apps/Idlehands.app/Contents/MacOS/idlehands")).unwrap();
        assert_eq!(once, twice, "installing again does not duplicate");
        assert_eq!(twice["model"], "opus");
        assert_eq!(twice["hooks"]["PreToolUse"].as_array().unwrap().len(), 2, "other hook kept, ours added");
        let removed = with_hooks(twice, None).unwrap();
        assert_eq!(removed, start, "uninstall restores the original settings");
    }

    #[test]
    fn hooks_from_an_old_cli_path_are_replaced() {
        let old = with_hooks(json!({}), Some("/Users/a/.cargo/bin/idlehands")).unwrap();
        let new = with_hooks(old, Some("/Applications/Idlehands.app/Contents/MacOS/Idlehands")).unwrap();
        let pre = new["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1);
        assert!(pre[0]["hooks"][0]["command"].as_str().unwrap().contains("Idlehands.app"));
        assert_eq!(with_hooks(json!({}), None).unwrap(), json!({}));
    }
}
