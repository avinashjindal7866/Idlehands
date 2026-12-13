//! Run the daemon as a login service: a LaunchAgent on macOS, a user systemd
//! unit on Linux. Starts at login, restarts after a crash; a normal stop (which
//! sends SIGTERM) hands borrowed jobs off first and is not restarted.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

pub const LABEL: &str = "dev.idlehands.daemon";

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The LaunchAgent for `exe` (macOS).
pub fn launch_agent(exe: &Path, idlehands_home: Option<&Path>, log: &Path) -> String {
    let env = idlehands_home
        .map(|h| format!("  <key>EnvironmentVariables</key>\n  <dict><key>IDLEHANDS_HOME</key><string>{}</string></dict>\n", xml_escape(&h.display().to_string())))
        .unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>{LABEL}</string>\n  <key>ProgramArguments</key>\n  <array><string>{}</string><string>daemon</string><string>--login-env</string></array>\n{env}  <key>RunAtLoad</key><true/>\n  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n  <key>ProcessType</key><string>Background</string>\n  <key>StandardErrorPath</key><string>{}</string>\n  <key>StandardOutPath</key><string>{}</string>\n</dict>\n</plist>\n",
        xml_escape(&exe.display().to_string()),
        xml_escape(&log.display().to_string()),
        xml_escape(&log.display().to_string()),
    )
}

/// The user systemd unit for `exe` (Linux).
pub fn systemd_unit(exe: &Path, idlehands_home: Option<&Path>) -> String {
    let q = |p: &Path| format!("\"{}\"", p.display().to_string().replace('\\', "\\\\").replace('"', "\\\""));
    let env = idlehands_home.map(|h| format!("Environment=IDLEHANDS_HOME={}\n", q(h))).unwrap_or_default();
    format!(
        "[Unit]\nDescription=Idlehands daemon (lends spare power, runs your team's jobs)\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nExecStart={} daemon --login-env\n{env}Restart=on-failure\nRestartSec=5\nKillSignal=SIGTERM\nTimeoutStopSec=30\n\n[Install]\nWantedBy=default.target\n",
        q(exe)
    )
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub fn agent_path() -> PathBuf {
    home().join(format!("Library/LaunchAgents/{LABEL}.plist"))
}

pub fn unit_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("systemd/user/idlehands.service")
}

fn run(program: &str, args: &[&str]) -> Result<std::process::Output> {
    std::process::Command::new(program).args(args).output().with_context(|| format!("cannot run {program}"))
}

#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

/// Task Scheduler entry that starts the daemon at logon (Windows).
pub const TASK: &str = "Idlehands daemon";

/// The command the logon task runs (Windows).
pub fn task_command(exe: &Path, idlehands_home: Option<&Path>) -> String {
    match idlehands_home {
        Some(h) => format!("cmd /C \"set \"IDLEHANDS_HOME={}\" && \"{}\" daemon\"", h.display(), exe.display()),
        None => format!("\"{}\" daemon", exe.display()),
    }
}

pub fn install(exe: &Path) -> Result<String> {
    let ih_home = std::env::var_os("IDLEHANDS_HOME").map(PathBuf::from);
    if cfg!(windows) {
        let tr = task_command(exe, ih_home.as_deref());
        let out = run("schtasks", &["/Create", "/F", "/SC", "ONLOGON", "/RL", "LIMITED", "/TN", TASK, "/TR", &tr])?;
        if !out.status.success() {
            bail!("schtasks failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let _ = run("schtasks", &["/Run", "/TN", TASK]);
        return Ok(format!("Installed the logon task \"{TASK}\" and started it."));
    }
    if cfg!(target_os = "macos") {
        let log = crate::config::home().join("logs/daemon.log");
        std::fs::create_dir_all(log.parent().context("log dir")?)?;
        let path = agent_path();
        std::fs::create_dir_all(path.parent().context("LaunchAgents")?)?;
        std::fs::write(&path, launch_agent(exe, ih_home.as_deref(), &log))?;
        let domain = format!("gui/{}", uid());
        let _ = run("launchctl", &["bootout", &format!("{domain}/{LABEL}")]);
        let out = run("launchctl", &["bootstrap", &domain, &path.display().to_string()])?;
        if !out.status.success() {
            bail!("launchctl bootstrap failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(format!("Installed {} and started it; logs in {}", path.display(), log.display()))
    } else {
        let path = unit_path();
        std::fs::create_dir_all(path.parent().context("systemd dir")?)?;
        std::fs::write(&path, systemd_unit(exe, ih_home.as_deref()))?;
        let reload = run("systemctl", &["--user", "daemon-reload"])?;
        if !reload.status.success() {
            bail!("systemctl --user is not available here ({}); run `idlehands daemon` another way", String::from_utf8_lossy(&reload.stderr).trim());
        }
        let out = run("systemctl", &["--user", "enable", "--now", "idlehands.service"])?;
        if !out.status.success() {
            bail!("systemctl enable failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(format!(
            "Installed {} and started it; logs with `journalctl --user -u idlehands`.\nTo keep lending while logged out: sudo loginctl enable-linger {}",
            path.display(),
            std::env::var("USER").unwrap_or_default()
        ))
    }
}

pub fn uninstall() -> Result<String> {
    if cfg!(windows) {
        let _ = run("schtasks", &["/End", "/TN", TASK]);
        let _ = run("schtasks", &["/Delete", "/F", "/TN", TASK]);
        return Ok("Stopped and removed the logon task.".into());
    }
    if cfg!(target_os = "macos") {
        let _ = run("launchctl", &["bootout", &format!("gui/{}/{LABEL}", uid())]);
        let _ = std::fs::remove_file(agent_path());
        Ok("Stopped (borrowed jobs were handed off) and removed the login service.".into())
    } else {
        let _ = run("systemctl", &["--user", "disable", "--now", "idlehands.service"]);
        let _ = std::fs::remove_file(unit_path());
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        Ok("Stopped (borrowed jobs were handed off) and removed the login service.".into())
    }
}

pub fn status() -> Result<bool> {
    Ok(if cfg!(windows) {
        let out = run("schtasks", &["/Query", "/TN", TASK, "/FO", "LIST"])?;
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("Running")
    } else if cfg!(target_os = "macos") {
        run("launchctl", &["print", &format!("gui/{}/{LABEL}", uid())])?.status.success()
    } else {
        run("systemctl", &["--user", "is-active", "--quiet", "idlehands.service"])?.status.success()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn launch_agent_is_valid_and_escaped() {
        let p = launch_agent(Path::new("/Apps/Idle & hands.app/idlehands"), Some(Path::new("/Users/a/.ih<x>")), Path::new("/tmp/d.log"));
        assert!(p.contains("<string>/Apps/Idle &amp; hands.app/idlehands</string><string>daemon</string><string>--login-env</string>"));
        assert!(p.contains("<key>IDLEHANDS_HOME</key><string>/Users/a/.ih&lt;x&gt;</string>"));
        assert!(p.contains("<key>SuccessfulExit</key><false/>"), "a normal stop is not restarted; a crash is");
        if cfg!(target_os = "macos") {
            let d = tempfile::tempdir().unwrap();
            let f = d.path().join("a.plist");
            std::fs::write(&f, &p).unwrap();
            assert!(std::process::Command::new("plutil").arg("-lint").arg(&f).status().unwrap().success(), "plutil accepts it");
        }
    }

    #[test]
    fn windows_logon_task_quotes_paths() {
        assert_eq!(task_command(Path::new(r"C:\Program Files\Idlehands\idlehands.exe"), None), r#""C:\Program Files\Idlehands\idlehands.exe" daemon"#);
        assert!(task_command(Path::new("x.exe"), Some(Path::new(r"C:\ih"))).contains(r#"set "IDLEHANDS_HOME=C:\ih""#));
    }

    #[cfg(unix)]
    #[test]
    fn systemd_unit_runs_the_daemon_with_login_env() {
        let u = systemd_unit(Path::new("/opt/idle hands/idlehands"), None);
        assert!(u.contains("ExecStart=\"/opt/idle hands/idlehands\" daemon --login-env"));
        assert!(u.contains("Restart=on-failure"));
        assert!(!u.contains("IDLEHANDS_HOME"));
        assert!(systemd_unit(Path::new("/x"), Some(Path::new("/h"))).contains("Environment=IDLEHANDS_HOME=\"/h\""));
    }
}
