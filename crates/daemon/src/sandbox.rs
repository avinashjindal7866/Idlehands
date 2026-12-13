//! Access levels: how a job's process is launched on a borrowed machine.
//!   L1  container (docker/podman), job folder mounted at /work
//!   L2  hidden OS user via `sudo -n -u <user>` with a clean environment
//!   L3  as the owner (only for the requester's own machines)

use idlehands_proto::AccessLevel;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// HOME for the job (L2); defaults to `<cwd>/.home`.
    pub home: Option<PathBuf>,
    /// L3 keeps the owner's environment; L1/L2 start from a clean one.
    pub inherit_env: bool,
    /// Where the runner records the job's session id, so everything the job
    /// started can be found and stopped later (even after a crash).
    pub session_file: Option<PathBuf>,
    /// Windows Safe mode: start the process as this account.
    pub run_as: Option<RunAs>,
}

/// An account to start a process as (Windows Safe mode). Never printed.
#[derive(Clone, PartialEq)]
pub struct RunAs {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for RunAs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RunAs({}, <password>)", self.user)
    }
}

#[derive(Debug, Clone)]
pub struct SandboxOpts {
    pub l2_user: String,
    pub l1_runtime: Option<String>,
    pub l1_image: String,
    pub network: bool,
    /// Container name for L1 (removed when the job ends) and the label that
    /// marks this worker's containers (removed after a crash).
    pub container_name: Option<String>,
    pub worker_label: Option<String>,
    /// Extra folders mounted into the container (host path, container path), e.g. caches.
    pub mounts: Vec<(PathBuf, String)>,
    /// Windows Safe mode: the hidden account's password (decrypted for the owner).
    pub l2_password: Option<String>,
}

const SAFE_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
/// Borrowed jobs run at low CPU priority so the owner's apps always win.
pub const NICE: &str = "15";

pub fn wrap(level: AccessLevel, inner: Launch, o: &SandboxOpts) -> Launch {
    match level {
        // Windows: low priority is set when the process starts (platform::ProcessGroup).
        AccessLevel::L3 if cfg!(windows) => Launch { inherit_env: true, ..inner },
        AccessLevel::L3 => {
            let mut args = vec!["-n".to_string(), NICE.to_string(), inner.program.clone()];
            args.extend(inner.args.iter().cloned());
            Launch { program: "nice".into(), args, inherit_env: true, ..inner }
        }
        // Windows Safe mode: the same clean start, as the hidden account (winsafe.rs).
        AccessLevel::L2 if cfg!(windows) => {
            let home = inner.home.clone().unwrap_or_else(|| inner.cwd.join(".home"));
            let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let mut path = vec![format!(r"{sys}\System32"), sys.clone(), format!(r"{sys}\System32\WindowsPowerShell\v1.0")];
            // The shell's own tools (Git Bash: sh, sed, …) and git itself.
            if let Some(dir) = Path::new(&inner.program).parent() {
                path.insert(0, dir.display().to_string());
                if let Some(root) = dir.parent() {
                    path.insert(1, root.join("usr").join("bin").display().to_string());
                    path.insert(2, root.join("cmd").display().to_string());
                }
            }
            for extra in ["ProgramFiles", "ProgramFiles(x86)"] {
                if let Ok(pf) = std::env::var(extra) {
                    path.push(format!(r"{pf}\nodejs"));
                }
            }
            let mut env: Vec<(String, String)> = vec![
                ("SystemRoot".into(), sys.clone()),
                ("SystemDrive".into(), std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())),
                ("ComSpec".into(), format!(r"{sys}\System32\cmd.exe")),
                ("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD".into()),
                ("PATH".into(), path.join(";")),
                ("HOME".into(), home.display().to_string()),
                ("USERPROFILE".into(), home.display().to_string()),
                ("TEMP".into(), home.join("tmp").display().to_string()),
                ("TMP".into(), home.join("tmp").display().to_string()),
            ];
            // Windows checks certificate revocation by contacting the issuer directly,
            // which the job firewall blocks; HTTPS goes through the proxy instead and the
            // certificate itself is still verified. curl reads .curlrc; git, these variables.
            env.extend([
                ("CURL_HOME".to_string(), home.display().to_string()),
                ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
                ("GIT_CONFIG_KEY_0".to_string(), "http.schannelCheckRevoke".to_string()),
                ("GIT_CONFIG_VALUE_0".to_string(), "false".to_string()),
            ]);
            env.extend(inner.env.iter().cloned());
            let _ = std::fs::create_dir_all(home.join("tmp"));
            let _ = std::fs::write(home.join(".curlrc"), "ssl-no-revoke\n");
            let _ = std::fs::write(home.join("_curlrc"), "ssl-no-revoke\n");
            let run_as = o.l2_password.clone().map(|password| RunAs { user: o.l2_user.clone(), password });
            Launch { env, home: Some(home), inherit_env: false, run_as, ..inner }
        }
        AccessLevel::L2 => {
            let home = inner.home.clone().unwrap_or_else(|| inner.cwd.join(".home"));
            let mut args = vec!["-n".into(), "-u".into(), o.l2_user.clone(), "--".into(), "/usr/bin/env".into(), "-i".into()];
            args.push(format!("HOME={}", home.display()));
            args.push(format!("PATH={SAFE_PATH}"));
            args.push("LANG=en_US.UTF-8".into());
            for (k, v) in &inner.env {
                args.push(format!("{k}={v}"));
            }
            args.push("/bin/sh".into());
            args.push("-c".into());
            args.push(format!("umask 000; mkdir -p \"$HOME\" && cd \"$0\" && exec nice -n {NICE} \"$@\""));
            args.push(inner.cwd.display().to_string());
            args.push(inner.program.clone());
            args.extend(inner.args.iter().cloned());
            Launch { program: "sudo".into(), args, env: vec![], cwd: inner.cwd, home: Some(home), inherit_env: false, session_file: inner.session_file, run_as: None }
        }
        AccessLevel::L1 => {
            let rt = o.l1_runtime.clone().unwrap_or_else(|| "docker".into());
            let mut args = vec![
                "run".into(),
                "--rm".into(),
                "-i".into(),
                "--network".into(),
                if o.network { "bridge".into() } else { "none".into() },
                "--cap-drop".into(),
                "ALL".into(),
                "--security-opt".into(),
                "no-new-privileges".into(),
                "--cpu-shares".into(),
                "256".into(),
                "--init".into(),
                "-v".into(),
                format!("{}:/work", inner.cwd.display()),
                "-w".into(),
                "/work".into(),
            ];
            for (host, inside) in &o.mounts {
                args.push("-v".into());
                args.push(format!("{}:{inside}", host.display()));
            }
            if let Some(n) = &o.container_name {
                args.push("--name".into());
                args.push(n.clone());
            }
            if let Some(l) = &o.worker_label {
                args.push("--label".into());
                args.push(format!("idlehands.worker={l}"));
            }
            for (k, v) in &inner.env {
                args.push("-e".into());
                args.push(format!("{k}={v}"));
            }
            args.push(o.l1_image.clone());
            args.push(inner.program.clone());
            args.extend(inner.args.iter().cloned());
            Launch { program: rt, args, env: vec![], cwd: inner.cwd, home: None, inherit_env: false, session_file: inner.session_file, run_as: None }
        }
    }
}

/// Find a container runtime for L1.
pub fn detect_runtime() -> Option<String> {
    ["docker", "podman"].iter().find(|r| which(r).is_some()).map(|s| s.to_string())
}

pub fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    crate::platform::find_in(&std::env::split_paths(&path).collect::<Vec<_>>(), bin)
}

/// Is `prog` available to jobs at this level? (L2 runs with a fixed PATH; a
/// container's contents are unknown here.)
pub fn job_has(level: AccessLevel, prog: &str) -> bool {
    match level {
        AccessLevel::L3 => which(prog).is_some(),
        AccessLevel::L2 => SAFE_PATH.split(':').any(|d| Path::new(d).join(prog).is_file()),
        AccessLevel::L1 => false,
    }
}

/// Does the firewall stop the hidden user from connecting out directly? (Tries a
/// direct connection as that user; a failure to connect means blocked.)
pub fn l2_firewall_blocks(user: &str) -> bool {
    if cfg!(windows) {
        // The per-account outbound rule Safe mode setup creates.
        return std::process::Command::new("powershell")
            .env_remove("PSModulePath")
            .args(["-NoProfile", "-Command", "if (Get-NetFirewallRule -DisplayName 'Idlehands jobs: no direct internet' -ErrorAction SilentlyContinue | Where-Object Enabled -eq 'True') { exit 0 } else { exit 1 }"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
            && !user.is_empty();
    }
    // The same check as a job would make: a direct HTTPS request that ignores the proxy.
    let probe = "curl -s -m 5 --noproxy '*' -o /dev/null https://example.com && echo open || echo blocked";
    let out = std::process::Command::new("sudo").args(["-n", "-u", user, "--", "/bin/sh", "-c", probe]).current_dir("/").output();
    out.map(|o| {
        let t = String::from_utf8_lossy(&o.stdout);
        t.contains("blocked") && !t.contains("open")
    })
    .unwrap_or(false)
}

/// On macOS, is the hidden user (wrongly) in `staff`, which can read home folders?
pub fn l2_user_in_staff(user: &str) -> bool {
    cfg!(target_os = "macos")
        && std::process::Command::new("dsmemberutil")
            .args(["checkmembership", "-U", user, "-G", "staff"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("is a member"))
            .unwrap_or(false)
}

/// Does the hidden L2 user exist on this machine?
pub fn l2_user_exists(user: &str) -> bool {
    if cfg!(windows) {
        return std::process::Command::new("net").args(["user", user]).output().map(|o| o.status.success()).unwrap_or(false);
    }
    std::process::Command::new("id").arg(user).output().map(|o| o.status.success()).unwrap_or(false)
}

/// Commands an admin runs once to create the hidden L2 user (printed by `idlehands setup-l2`).
pub fn l2_setup_commands(user: &str, work_root: &Path, owner: &str) -> Vec<String> {
    let w = work_root.display();
    if cfg!(windows) {
        return vec![];
    }
    if cfg!(target_os = "macos") {
        vec![
            // Its own group, not `staff`: home folders are readable by staff, and the
            // hidden user must not be able to read the owner's files.
            format!("sudo dseditgroup -o create -r 'Idlehands jobs' {user}"),
            format!("sudo sysadminctl -addUser {user} -fullName 'Idlehands jobs' -shell /usr/bin/false -home /var/empty"),
            format!("sudo dscl . -create /Users/{user} PrimaryGroupID \"$(dscl . -read /Groups/{user} PrimaryGroupID | awk '{{print $2}}')\""),
            format!("sudo dscl . -create /Users/{user} IsHidden 1"),
            format!("sudo mkdir -p {w} && sudo chown {owner}:staff {w} && sudo chmod 1777 {w}"),
            format!("echo '{owner} ALL=({user}) NOPASSWD: ALL' | sudo tee /etc/sudoers.d/idlehands && sudo chmod 440 /etc/sudoers.d/idlehands"),
            // Firewall: the hidden user reaches only this machine (where the allowlist proxy
            // listens). Loaded into Apple's own anchor slot, so /etc/pf.conf is not edited.
            format!("printf 'pass out quick on lo0 user {user}\\nblock drop out quick user {user}\\n' | sudo tee /etc/pf.anchors/idlehands >/dev/null"),
            "sudo pfctl -a com.apple/idlehands -f /etc/pf.anchors/idlehands && sudo pfctl -E 2>/dev/null; true".to_string(),
            format!("printf '{}' | sudo tee /Library/LaunchDaemons/dev.idlehands.firewall.plist >/dev/null", MAC_FIREWALL_PLIST.replace('\n', "\\n")),
        ]
    } else {
        vec![
            format!("sudo useradd --system --no-create-home --shell /usr/sbin/nologin {user}"),
            format!("sudo mkdir -p {w} && sudo chown {owner} {w} && sudo chmod 1777 {w}"),
            format!("echo '{owner} ALL=({user}) NOPASSWD: ALL' | sudo tee /etc/sudoers.d/idlehands && sudo chmod 440 /etc/sudoers.d/idlehands"),
            // Firewall: the hidden user reaches only this machine (the allowlist proxy).
            format!("printf 'table inet idlehands {{\\n chain out {{\\n  type filter hook output priority 0; policy accept;\\n  meta skuid \"{user}\" oif \"lo\" accept\\n  meta skuid \"{user}\" drop\\n }}\\n}}\\n' | sudo tee /etc/idlehands-firewall.nft >/dev/null"),
            "(sudo nft delete table inet idlehands 2>/dev/null || true) && sudo nft -f /etc/idlehands-firewall.nft".to_string(),
            format!("printf '{}' | sudo tee /etc/systemd/system/idlehands-firewall.service >/dev/null && (sudo systemctl enable idlehands-firewall.service 2>/dev/null || true)", LINUX_FIREWALL_UNIT.replace('\n', "\\n")),
        ]
    }
}

/// Re-applies the job firewall at boot (macOS).
const MAC_FIREWALL_PLIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>dev.idlehands.firewall</string><key>ProgramArguments</key><array><string>/bin/sh</string><string>-c</string><string>/sbin/pfctl -a com.apple/idlehands -f /etc/pf.anchors/idlehands; /sbin/pfctl -E</string></array><key>RunAtLoad</key><true/></dict></plist>\n";

/// Re-applies the job firewall at boot (Linux).
const LINUX_FIREWALL_UNIT: &str = "[Unit]\nDescription=Idlehands job firewall\nAfter=network.target\n[Service]\nType=oneshot\nExecStart=/bin/sh -c 'nft delete table inet idlehands 2>/dev/null; nft -f /etc/idlehands-firewall.nft'\n[Install]\nWantedBy=multi-user.target\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn inner() -> Launch {
        Launch {
            program: "npm".into(),
            args: vec!["test".into()],
            env: vec![("A".into(), "1".into())],
            cwd: PathBuf::from("/work/job-1"),
            home: Some(PathBuf::from("/work/meta/home")),
            inherit_env: false,
            session_file: None,
            run_as: None,
        }
    }

    fn opts() -> SandboxOpts {
        SandboxOpts {
            l2_user: "idlehands".into(),
            l1_runtime: Some("podman".into()),
            l1_image: "node:22".into(),
            network: false,
            container_name: Some("idlehands-job-x".into()),
            worker_label: Some("dev-1".into()),
            mounts: vec![(PathBuf::from("/w/cache/rahul"), "/idlehands-cache".into())],
            l2_password: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn l3_runs_directly_with_owner_env() {
        let l = wrap(AccessLevel::L3, inner(), &opts());
        assert_eq!(l.program, "nice");
        assert_eq!(l.args, vec!["-n", "15", "npm", "test"]);
        assert!(l.inherit_env);
        assert_eq!(l.env, vec![("A".to_string(), "1".to_string())], "job env kept");
    }

    #[cfg(windows)]
    #[test]
    fn windows_l3_keeps_the_program_and_l2_runs_as_the_hidden_account() {
        let l = wrap(AccessLevel::L3, inner(), &opts());
        assert_eq!(l.program, "npm", "priority is set at start, no wrapper");
        assert!(l.inherit_env && l.run_as.is_none());
        let mut o = opts();
        o.l2_password = Some("pw".into());
        let l = wrap(AccessLevel::L2, inner(), &o);
        assert_eq!(l.program, "npm");
        assert_eq!(l.run_as, Some(RunAs { user: "idlehands".into(), password: "pw".into() }));
        assert!(!l.inherit_env, "a clean environment");
        assert!(l.env.iter().any(|(k, _)| k == "SystemRoot"));
        assert!(l.env.contains(&("A".into(), "1".into())), "job variables kept");
        assert!(format!("{:?}", l.run_as).contains("<password>") && !format!("{:?}", l.run_as).contains("pw\""), "never printed");
    }

    #[cfg(unix)]
    #[test]
    fn l2_switches_user_with_clean_env() {
        let l = wrap(AccessLevel::L2, inner(), &opts());
        assert_eq!(l.program, "sudo");
        assert_eq!(&l.args[..4], &["-n", "-u", "idlehands", "--"]);
        assert!(l.args.contains(&"-i".to_string()), "env -i clears the owner's environment");
        assert!(l.args.contains(&"A=1".to_string()));
        assert!(l.args.contains(&"HOME=/work/meta/home".to_string()), "HOME is outside the workspace");
        assert!(l.args.iter().any(|a| a.contains("nice -n 15")), "low priority");
        assert_eq!(l.args.last().unwrap(), "test");
        assert!(!l.inherit_env);
    }

    #[cfg(unix)]
    #[test]
    fn l1_uses_container_with_no_network_and_dropped_caps() {
        let l = wrap(AccessLevel::L1, inner(), &opts());
        assert_eq!(l.program, "podman");
        let joined = l.args.join(" ");
        assert!(joined.contains("--network none"));
        assert!(joined.contains("--cap-drop ALL"));
        assert!(joined.contains("-v /work/job-1:/work"));
        assert!(joined.contains("-e A=1"));
        assert!(joined.contains("--cpu-shares 256"));
        assert!(joined.contains("--name idlehands-job-x"), "named so it can be removed when the job ends");
        assert!(joined.contains("--label idlehands.worker=dev-1"), "labelled so a crash leaves nothing behind");
        assert!(joined.contains("--init"), "a real init reaps and forwards signals");
        assert!(joined.contains("-v /w/cache/rahul:/idlehands-cache"), "the requester's caches are mounted");
        assert!(joined.ends_with("node:22 npm test"));
    }

    #[test]
    fn l1_network_can_be_enabled() {
        let mut o = opts();
        o.network = true;
        assert!(wrap(AccessLevel::L1, inner(), &o).args.join(" ").contains("--network bridge"));
    }

    #[cfg(unix)]
    #[test]
    fn setup_commands_mention_user() {
        let cmds = l2_setup_commands("idlehands", Path::new("/Users/Shared/idlehands"), "avinash");
        assert!(cmds.iter().any(|c| c.contains("idlehands")));
        assert!(cmds.iter().any(|c| c.contains("sudoers.d")));
        let fw = if cfg!(target_os = "macos") { "pfctl -a com.apple/idlehands" } else { "nft -f /etc/idlehands-firewall.nft" };
        assert!(cmds.iter().any(|c| c.contains(fw)), "the job firewall is set up");
        assert!(cmds.iter().any(|c| c.contains("dev.idlehands.firewall") || c.contains("idlehands-firewall.service")), "and comes back after a reboot");
        if cfg!(target_os = "macos") {
            assert!(cmds.iter().any(|c| c.contains("dseditgroup -o create")), "its own group");
            assert!(cmds.iter().any(|c| c.contains("PrimaryGroupID")), "not staff");
        }
    }
}
