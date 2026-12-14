//! Local configuration and paths (~/.idlehands, or $IDLEHANDS_HOME).

use anyhow::{Context, Result};
use idlehands_proto::{AccessLevel, HostAccountPolicy};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub fn home() -> PathBuf {
    std::env::var_os("IDLEHANDS_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs_home().join(".idlehands"))
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    home().join("config.json")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Sharing {
    /// Lend this machine to the team at all.
    pub enabled: bool,
    pub level: AccessLevel,
    pub apps: Vec<String>,
    pub install_packages: bool,
    pub owner_reserve_pct: f32,
    pub battery_floor_pct: Option<f32>,
    pub host_account: HostAccountPolicy,
    /// Tools agent jobs may use here (Bash is still checked by the guard hook).
    pub allowed_tools: Vec<String>,
    /// Hosts jobs may reach through the filtering proxy (L1/L2).
    pub network_allowlist: Vec<String>,
    pub l2_user: String,
    pub l1_image: String,
    /// Repos kept cloned here (advertised so jobs prefer this machine).
    pub warm_repos: Vec<String>,
    /// Upper bound on any job's run time on this machine.
    pub max_job_minutes: u32,
    /// How long the owner must need the power before borrowed jobs hand off.
    #[serde(default = "default_preempt_secs")]
    pub preempt_after_secs: u64,
    /// Lend only to my own jobs (a personal machine), never teammates'.
    #[serde(default)]
    pub personal: bool,
    /// Where job folders live (default: /Users/Shared/idlehands for L2, ~/.idlehands/work otherwise).
    #[serde(default)]
    pub work_root: Option<PathBuf>,
    /// Keep this computer awake while it works (default: while a job runs here).
    #[serde(default)]
    pub keep_awake: crate::awake::KeepAwake,
}

fn default_preempt_secs() -> u64 {
    30
}

impl Default for Sharing {
    fn default() -> Self {
        Self {
            enabled: true,
            level: AccessLevel::L2,
            apps: vec![],
            install_packages: true,
            owner_reserve_pct: 40.0,
            battery_floor_pct: Some(30.0),
            host_account: HostAccountPolicy::default(),
            allowed_tools: ["Read", "Grep", "Glob", "Edit", "Write", "Bash", "WebSearch", "WebFetch"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            network_allowlist: [
                "registry.npmjs.org", "registry.yarnpkg.com", "pypi.org", "files.pythonhosted.org", "crates.io",
                "static.crates.io", "index.crates.io", "github.com", "codeload.github.com", "objects.githubusercontent.com",
                "gitlab.com", "bitbucket.org", "api.anthropic.com", "api.openai.com", "generativelanguage.googleapis.com",
                "dl.google.com", "maven.google.com", "repo.maven.apache.org", "services.gradle.org", "plugins.gradle.org",
                "proxy.golang.org", "rubygems.org", "cdn.cocoapods.org",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            l2_user: "idlehands".into(),
            l1_image: "node:22-bookworm".into(),
            warm_repos: vec![],
            personal: false,
            max_job_minutes: 120,
            preempt_after_secs: 30,
            work_root: None,
            keep_awake: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    pub server: String,
    pub device_id: String,
    pub user: String,
    pub token: String,
    pub secret_key: String,
    pub public_key: String,
    #[serde(default)]
    pub sharing: Sharing,
    /// Suggest offloading heavy commands when this laptop is overloaded.
    #[serde(default = "yes")]
    pub auto_offload: bool,
    /// Login option used when a job doesn't say.
    #[serde(default = "default_login")]
    pub default_login: idlehands_proto::LoginMode,
    /// The team's id, used to find it again on the network if its address changes.
    #[serde(default)]
    pub team_id: Option<String>,
}

fn default_login() -> idlehands_proto::LoginMode {
    idlehands_proto::LoginMode::ByoApiKey
}

fn yes() -> bool {
    true
}

impl Config {
    pub fn load() -> Result<Self> {
        let p = config_path();
        let text = std::fs::read_to_string(&p).with_context(|| format!("not paired yet ({} missing). Run `idlehands pair <server> <code>`", p.display()))?;
        Ok(serde_json::from_str(&text)?)
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(home())?;
        let p = config_path();
        std::fs::write(&p, serde_json::to_string_pretty(self)?)?;
        restrict(&p);
        Ok(())
    }
}

/// chmod 600 on unix.
pub fn restrict(p: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
    // Windows: files under the user's profile are private to that user already.
    #[cfg(not(unix))]
    let _ = p;
}

pub fn paused_flag() -> PathBuf {
    home().join("paused")
}

pub fn is_paused() -> bool {
    paused_flag().exists()
}

pub fn work_dir() -> PathBuf {
    home().join("work")
}

pub fn profiles_dir() -> PathBuf {
    home().join("profiles")
}

pub fn read_env_file(name: &str) -> std::collections::BTreeMap<String, String> {
    std::fs::read_to_string(home().join(name)).map(|t| crate::secrets::parse_env(&t)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_owner_safe() {
        let s = Sharing::default();
        assert_eq!(s.level, AccessLevel::L2);
        assert_eq!(s.owner_reserve_pct, 40.0);
        assert!(!s.host_account.enabled, "host account sharing is opt-in");
        assert!(s.network_allowlist.iter().any(|h| h == "registry.npmjs.org"));
    }

    #[test]
    fn config_round_trips_with_defaults() {
        let c: Config = serde_json::from_str(
            r#"{"server":"http://x","device_id":"d","user":"u","token":"t","secret_key":"s","public_key":"p"}"#,
        )
        .unwrap();
        assert!(c.auto_offload);
        assert_eq!(c.sharing, Sharing::default());
    }
}
