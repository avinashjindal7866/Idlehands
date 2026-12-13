//! One-time setup shared by the CLI and the desktop app: pairing a machine and
//! connecting Claude Code.

use crate::client::Client;
use crate::config::{Config, Sharing};
use crate::secrets;
use anyhow::{Context, Result};
use idlehands_proto::{AccessLevel, LoginMode};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Variables a login shell sets that describe that shell, not the user's setup.
const SHELL_ONLY: &[&str] = &["PWD", "OLDPWD", "SHLVL", "_", "PS1", "PS2", "PROMPT", "RPROMPT", "TERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "TERM_SESSION_ID", "COLUMNS", "LINES", "ZSH_EXECUTION_STRING"];

/// The environment a terminal would have: run `shell -l -i` (so ~/.zprofile,
/// ~/.zshrc, ~/.bash_profile… apply) and read its `env`. Apps opened at login or
/// from Finder get a bare environment otherwise: no Homebrew/nvm PATH, no
/// JAVA_HOME or ANDROID_HOME, no proxy or certificate settings.
pub fn login_shell_env(shell: &Path, timeout: std::time::Duration) -> Option<Vec<(String, String)>> {
    const START: &str = "__IDLEHANDS_ENV_START__";
    let script = format!("printf '\\n{START}\\n'; env -0");
    let mut cmd = std::process::Command::new(shell);
    cmd.args(["-l", "-i", "-c", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // An interactive shell tries to take over the terminal; started from a
    // background process it would be stopped for that (SIGTTOU/SIGTTIN) and hang.
    // In its own session it has no terminal to take.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and only affects the child.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = vec![];
        let _ = std::io::Read::read_to_end(&mut out, &mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let buf = reader.join().ok()?;
    let text = String::from_utf8_lossy(&buf);
    let body = &text[text.find(START)? + START.len()..];
    let vars: Vec<(String, String)> = body
        .trim_start_matches('\n')
        .split('\0')
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace) && !SHELL_ONLY.contains(k))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    vars.iter().any(|(k, _)| k == "PATH").then_some(vars)
}

/// Apply the login shell's environment to this process. Call before any thread starts.
pub fn adopt_login_env() -> bool {
    // Windows apps get the user's environment from the system already.
    if cfg!(windows) {
        return false;
    }
    let shell = std::env::var_os("SHELL").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" }));
    let Some(vars) = login_shell_env(&shell, std::time::Duration::from_secs(10)) else { return false };
    for (k, v) in vars {
        // SAFETY: called at startup before other threads exist.
        unsafe { std::env::set_var(k, v) };
    }
    true
}

/// This machine's short name ("Avinashs-MacBook-Air").
pub fn hostname() -> String {
    crate::platform::hostname()
}

/// Trade a one-time code for this machine's own token and save the config.
pub async fn pair(server: &str, code: &str, name: Option<&str>, level: AccessLevel) -> Result<Config> {
    let (sk, pk) = secrets::generate_keypair();
    let name = name.map(str::to_string).unwrap_or_else(hostname);
    let server = server.trim().trim_end_matches('/').to_string();
    let v: Value = Client::new(&server, None).post("/v1/pair", &json!({ "code": code, "device_name": name, "public_key": pk })).await?;
    let team_id = Client::with_timeout(&server, v["token"].as_str(), std::time::Duration::from_secs(5))
        .get::<Value>("/v1/team")
        .await
        .ok()
        .and_then(|t| t["id"].as_str().map(str::to_string));
    let cfg = Config {
        team_id,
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
            // Double quotes work in both cmd and bash (Windows); single quotes elsewhere.
            let command = if cfg!(windows) { format!("\"{exe}\" hook {mode}") } else { format!("'{exe}' hook {mode}") };
            let mut group = json!({ "hooks": [{ "type": "command", "command": command, "timeout": 5 }] });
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

    #[cfg(unix)]
    fn fake_shell(dir: &Path, body: &str) -> PathBuf {
        fake_shell_with(dir, body, true)
    }

    #[cfg(unix)]
    fn fake_shell_with(dir: &Path, body: &str, warm: bool) -> PathBuf {
        let p = dir.join("fakesh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // macOS scans a brand-new executable on its first run, which can take many
        // seconds; run it once here so the timed calls measure the loader, not the scan.
        if warm {
            let _ = std::process::Command::new(&p).args(["-c", "true"]).stdin(std::process::Stdio::null()).output();
        }
        p
    }

    #[cfg(unix)]
    #[test]
    fn reads_the_login_shell_environment() {
        let d = tempfile::tempdir().unwrap();
        // Like a real shell: prints noise from .zshrc first, then runs the -c script.
        let sh = fake_shell(d.path(), "echo 'welcome banner'\nexport PATH=/opt/homebrew/bin:/usr/bin JAVA_HOME=/jdk 'MULTI=a b'\nexport JAVA_TOOL_OPTIONS='-Djavax.net.ssl.trustStore=/corp.jks'\nexport SHLVL=3\nshift 3; eval \"$1\"");
        let env = login_shell_env(&sh, std::time::Duration::from_secs(10)).unwrap();
        let get = |k: &str| env.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
        assert_eq!(get("PATH").as_deref(), Some("/opt/homebrew/bin:/usr/bin"));
        assert_eq!(get("JAVA_HOME").as_deref(), Some("/jdk"));
        assert_eq!(get("JAVA_TOOL_OPTIONS").as_deref(), Some("-Djavax.net.ssl.trustStore=/corp.jks"), "certificate settings from .zshrc reach jobs");
        assert_eq!(get("MULTI").as_deref(), Some("a b"));
        assert!(get("SHLVL").is_none(), "shell bookkeeping is not copied");
    }

    /// This machine's real login shell: `cargo test -- --ignored real_login_shell --nocapture`.
    #[test]
    #[ignore = "reads the developer's own shell profile"]
    fn real_login_shell_gives_a_fuller_path() {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let env = login_shell_env(Path::new(&shell), std::time::Duration::from_secs(10)).expect("login shell readable");
        let path = env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone()).unwrap();
        println!("login PATH: {path}");
        assert!(path.split(':').count() > 4, "more than the bare /usr/bin:/bin:/usr/sbin:/sbin");
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_or_broken_shell_profile_does_not_block_startup() {
        let d = tempfile::tempdir().unwrap();
        let hang = fake_shell_with(d.path(), "sleep 30", false);
        let t = std::time::Instant::now();
        assert!(login_shell_env(&hang, std::time::Duration::from_millis(500)).is_none());
        assert!(t.elapsed() < std::time::Duration::from_secs(3));
        let broken = fake_shell(d.path(), "exit 1");
        assert!(login_shell_env(&broken, std::time::Duration::from_secs(2)).is_none());
        assert!(login_shell_env(Path::new("/nonexistent/shell"), std::time::Duration::from_secs(1)).is_none());
    }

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
