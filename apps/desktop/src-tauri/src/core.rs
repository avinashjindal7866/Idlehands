//! Everything the desktop app does, without any window code, so it can be
//! tested directly: host or join a team, run the lending daemon in-process,
//! send work, and read the team's state for the UI.

use idlehands_discovery::{self as discovery, FoundTeam};
use anyhow::{Context, Result, bail};
use idlehands::client::Client;
use idlehands::config::{self, Config};
use idlehands::submit::{self, AgentJob, CommandJob};
use idlehands::{capacity, sandbox, setup, telemetry::Sampler, worker};
use idlehands_proto::{AccessLevel, LoginMode, Priority};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

pub const DEFAULT_PORT: u16 = 8787;
const OFFLINE_MS: u64 = 90_000;

/// Present on the machine that hosts the team's coordinator.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HostConfig {
    pub port: u16,
}

/// Why a team address can't be reached, in words a person can act on.
pub fn unreachable_reason(url: &str, err: &str) -> String {
    let e = err.to_lowercase();
    let why = if e.contains("reset") {
        "The computer hosting the team answered, then cut the connection: its firewall or security software is blocking Idlehands. On that computer, open System Settings → Network → Firewall → Options and set Idlehands to \"Allow incoming connections\" (Windows: allow Idlehands in Windows Security → Firewall). Company laptops often don't allow this; then host the team on another computer and join from the company laptop."
    } else if e.contains("refused") {
        "Nothing is answering at that address. Check that Idlehands is open on the computer hosting the team, and that the address is right (Team → Team address on that computer)."
    } else if e.contains("timed out") || e.contains("timeout") || e.contains("unreachable") || e.contains("no route") {
        "No answer. Check that both computers are on the same Wi-Fi (not a guest network) and that a VPN isn't routing the traffic elsewhere; also check the hosting computer's firewall."
    } else {
        "Check that both computers are on the same network and Idlehands is open on the one hosting the team."
    };
    format!("Can't reach the team at {url}. {why}")
}

pub fn host_path() -> PathBuf {
    config::home().join("host.json")
}

pub fn team_data_dir() -> PathBuf {
    config::home().join("team-data")
}

pub fn load_host() -> Option<HostConfig> {
    std::fs::read_to_string(host_path()).ok().and_then(|s| serde_json::from_str(&s).ok())
}

/// What this machine is doing right now, sampled locally every few seconds.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Local {
    pub cpu: f32,
    pub mem: f32,
    pub battery: Option<f32>,
    pub on_battery: bool,
    pub idle_secs: u64,
    pub paused: bool,
    /// Lending right now (sharing on, level ready, spare capacity).
    pub lending: bool,
    /// Why or why not, in plain words.
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub setup: bool,
    pub user: Option<String>,
    pub device_id: Option<String>,
    pub server: Option<String>,
    pub hosting: bool,
    /// Address teammates use to reach this team (LAN address when hosting).
    pub team_url: Option<String>,
    pub level: Option<AccessLevel>,
    pub level_ready: Option<String>,
    pub engine_error: Option<String>,
    pub local: Local,
    pub claude_installed: bool,
    pub claude_connected: bool,
    pub version: &'static str,
    pub logs_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub enabled: bool,
    /// Only my own jobs (a personal machine).
    #[serde(default)]
    pub personal: bool,
    pub level: AccessLevel,
    pub owner_reserve_pct: f32,
    pub battery_floor_pct: Option<f32>,
    pub max_job_minutes: u32,
    pub host_account_enabled: bool,
    pub host_account_users: Vec<String>,
    pub host_account_daily_limit: u32,
    pub default_login: LoginMode,
    /// Keep this computer awake: off, while jobs run here, or always.
    #[serde(default)]
    pub keep_awake: idlehands::awake::KeepAwake,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsView {
    #[serde(flatten)]
    pub settings: Settings,
    pub l2_ready: bool,
    pub l1_runtime: Option<String>,
    pub work_root: String,
}

impl Settings {
    pub fn from_config(c: &Config) -> Self {
        let s = &c.sharing;
        Settings {
            enabled: s.enabled,
            personal: s.personal,
            keep_awake: s.keep_awake,
            level: s.level,
            owner_reserve_pct: s.owner_reserve_pct,
            battery_floor_pct: s.battery_floor_pct,
            max_job_minutes: s.max_job_minutes,
            host_account_enabled: s.host_account.enabled,
            host_account_users: s.host_account.allowed_users.clone(),
            host_account_daily_limit: s.host_account.daily_limit,
            default_login: c.default_login,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !(0.0..=90.0).contains(&self.owner_reserve_pct) {
            bail!("keep between 0% and 90% for yourself");
        }
        if let Some(b) = self.battery_floor_pct {
            if !(0.0..=100.0).contains(&b) {
                bail!("battery floor must be between 0% and 100%");
            }
        }
        if !(1..=24 * 60).contains(&self.max_job_minutes) {
            bail!("a job may run between 1 minute and 24 hours");
        }
        if self.host_account_enabled && self.host_account_users.iter().all(|u| u.trim().is_empty()) {
            bail!("choose who may use your AI account");
        }
        Ok(())
    }

    pub fn apply_to(&self, c: &mut Config) {
        let s = &mut c.sharing;
        s.enabled = self.enabled;
        s.personal = self.personal;
        s.keep_awake = self.keep_awake;
        s.level = self.level;
        s.owner_reserve_pct = self.owner_reserve_pct;
        s.battery_floor_pct = self.battery_floor_pct;
        s.max_job_minutes = self.max_job_minutes;
        s.host_account.enabled = self.host_account_enabled;
        s.host_account.allowed_users = self.host_account_users.iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();
        s.host_account.daily_limit = self.host_account_daily_limit;
        c.default_login = self.default_login;
    }
}

/// Plain-words reason for the lending state.
pub fn lending_reason(cfg: &Config, d: &capacity::Decision, level_ready: &Result<(), String>, paused: bool) -> (bool, String) {
    if !cfg.sharing.enabled {
        return (false, "Lending is off in Settings".into());
    }
    if paused {
        return (false, "Paused by you".into());
    }
    if let Err(e) = level_ready {
        return (false, format!("Setup needed: {e}"));
    }
    if !d.available {
        let mut r = d.reason.clone();
        if let Some(c) = r.get_mut(0..1) {
            c.make_ascii_uppercase();
        }
        return (false, r);
    }
    (true, "Lending spare power to your team".into())
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendCommand {
    pub folder: Option<String>,
    pub command: String,
    pub machine: Option<String>,
    /// Extra files to bring back (globs inside the project).
    #[serde(default)]
    pub collect: Vec<String>,
    /// Ports the command serves, opened as localhost:<port> here while it runs.
    #[serde(default)]
    pub ports: Vec<u16>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SendAgent {
    pub folder: Option<String>,
    pub prompt: String,
    pub cli: Option<String>,
    pub login: Option<LoginMode>,
    pub machine: Option<String>,
    #[serde(default)]
    pub collect: Vec<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Line {
    pub id: i64,
    pub at_ms: u64,
    /// output | step | tool | flag | wait | checkpoint
    pub kind: &'static str,
    pub text: String,
}

/// Turn stored job events into lines for the log view.
pub fn to_lines(events: &[Value]) -> Vec<Line> {
    events
        .iter()
        .filter_map(|e| {
            let k = submit::event_kind(e);
            let kind = match k["type"].as_str()? {
                "output" => "output",
                "progress" | "once_only_intent" => "step",
                "tool_call" => "tool",
                "flagged" => "flag",
                "waiting" => "wait",
                "checkpoint" => "checkpoint",
                _ => return None,
            };
            let text = if kind == "output" {
                k["data"].as_str()?.trim_end_matches('\n').to_string()
            } else {
                submit::describe_event(e)?.trim_start_matches("· ").trim_start_matches("! ").to_string()
            };
            Some(Line { id: e["id"].as_i64().unwrap_or(0), at_ms: e["at_ms"].as_u64().unwrap_or(0), kind, text })
        })
        .collect()
}

#[derive(Default)]
pub struct Core {
    worker: Mutex<Option<JoinHandle<()>>>,
    engine_error: Arc<Mutex<Option<String>>>,
    coordinator: Mutex<Option<idlehands_server::Running>>,
    advert: Arc<Mutex<Option<discovery::Advert>>>,
    local: Arc<Mutex<Local>>,
    sampler_started: Mutex<bool>,
    /// Teammates' jobs running on this machine right now (from the last overview).
    here: Mutex<Vec<Value>>,
    /// A clicked invite link waiting for the Join screen.
    join_link: Mutex<Option<(String, String)>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn client(cfg: &Config) -> Client {
    Client::with_timeout(&cfg.server, Some(&cfg.token), Duration::from_secs(8))
}

impl Core {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Start whatever this machine was doing before: host the team, lend.
    pub async fn boot(self: &Arc<Self>, run_engine: bool) {
        self.start_sampler();
        if let Some(h) = load_host() {
            if let Err(e) = self.start_coordinator(h.port).await {
                *lock(&self.engine_error) = Some(format!("Could not start the team server: {e:#}"));
            }
        }
        if run_engine && Config::load().is_ok() {
            self.start_worker();
        }
    }

    fn start_sampler(self: &Arc<Self>) {
        let mut started = lock(&self.sampler_started);
        if *started {
            return;
        }
        *started = true;
        let local = self.local.clone();
        std::thread::Builder::new()
            .name("idlehands-sampler".into())
            .spawn(move || {
                let mut s = Sampler::new();
                let runtime = sandbox::detect_runtime();
                loop {
                    std::thread::sleep(Duration::from_secs(3));
                    let paused = config::is_paused();
                    let t = s.sample(paused);
                    let mut l = Local {
                        cpu: t.cpu_pct,
                        mem: t.mem_pct,
                        battery: t.battery_pct,
                        on_battery: t.on_battery,
                        idle_secs: t.owner_idle_secs,
                        paused,
                        lending: false,
                        reason: "Not on a team yet".into(),
                    };
                    if let Ok(cfg) = Config::load() {
                        let p = capacity::Policy { owner_reserve_pct: cfg.sharing.owner_reserve_pct, battery_floor_pct: cfg.sharing.battery_floor_pct, ..Default::default() };
                        let d = capacity::decide(&t, &p);
                        (l.lending, l.reason) = lending_reason(&cfg, &d, &worker::level_ready(&cfg, &runtime), paused);
                    }
                    *lock(&local) = l;
                }
            })
            .ok();
    }

    pub fn start_worker(&self) {
        self.stop_worker();
        let Ok(cfg) = Config::load() else { return };
        let err = self.engine_error.clone();
        let advert = self.advert.clone();
        *lock(&err) = None;
        let h = tokio::spawn(async move {
            match worker::run(cfg).await {
                // The engine only returns cleanly after a quit signal, once borrowed
                // jobs were handed off: the app quits with it.
                Ok(()) => {
                    tracing::info!("borrowed jobs handed off; quitting");
                    lock(&advert).take();
                    std::process::exit(0);
                }
                Err(e) => {
                    tracing::error!("engine stopped: {e:#}");
                    *lock(&err) = Some(format!("{e:#}"));
                }
            }
        });
        *lock(&self.worker) = Some(h);
    }

    pub fn engine_running(&self) -> bool {
        lock(&self.worker).as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn stop_worker(&self) {
        if let Some(h) = lock(&self.worker).take() {
            h.abort();
        }
    }

    async fn start_coordinator(&self, port: u16) -> Result<u16> {
        if let Some(r) = lock(&self.coordinator).as_ref() {
            return Ok(r.addr.port());
        }
        let dir = team_data_dir();
        let running = match idlehands_server::start(&dir, &format!("0.0.0.0:{port}"), OFFLINE_MS).await {
            Ok(r) => r,
            // The usual port is taken: any free port works, discovery tells teammates.
            Err(_) if port == DEFAULT_PORT => idlehands_server::start(&dir, "0.0.0.0:0", OFFLINE_MS).await?,
            Err(e) => return Err(e),
        };
        let port = running.addr.port();
        let team = lock(&running.state.store).team().map_err(|e| anyhow::anyhow!(e.msg))?;
        match discovery::advertise(&team.id, &team.name, &setup::hostname(), port) {
            Ok(a) => *lock(&self.advert) = Some(a),
            Err(e) => tracing::warn!("local network discovery unavailable: {e}"),
        }
        *lock(&self.coordinator) = Some(running);
        Ok(port)
    }

    async fn stop_coordinator(&self) {
        lock(&self.advert).take();
        let running = lock(&self.coordinator).take();
        if let Some(r) = running {
            r.stop().await;
        }
    }

    pub fn status(&self) -> Status {
        let cfg = Config::load().ok();
        let hosting = lock(&self.coordinator).as_ref().map(|r| r.addr.port());
        let team_url = match (hosting, &cfg) {
            (Some(port), _) => Some(format!("http://{}:{port}", discovery::lan_ip().map(|i| i.to_string()).unwrap_or_else(|| "127.0.0.1".into()))),
            (None, Some(c)) => Some(c.server.clone()),
            _ => None,
        };
        let level_ready = cfg.as_ref().map(|c| worker::level_ready(c, &sandbox::detect_runtime()).err().unwrap_or_default());
        Status {
            setup: cfg.is_some(),
            user: cfg.as_ref().map(|c| c.user.clone()),
            device_id: cfg.as_ref().map(|c| c.device_id.clone()),
            server: cfg.as_ref().map(|c| c.server.clone()),
            hosting: hosting.is_some(),
            team_url,
            level: cfg.as_ref().map(|c| c.sharing.level),
            level_ready: level_ready.filter(|s| !s.is_empty()),
            engine_error: lock(&self.engine_error).clone(),
            local: lock(&self.local).clone(),
            claude_installed: setup::claude_installed(),
            claude_connected: setup::claude_connected(),
            version: env!("CARGO_PKG_VERSION"),
            logs_dir: config::home().join("logs").display().to_string(),
        }
    }

    pub fn local(&self) -> Local {
        lock(&self.local).clone()
    }

    /// Host a new team on this machine and join it as its first admin.
    pub async fn create_team(&self, team_name: &str, your_name: &str, level: AccessLevel, run_engine: bool) -> Result<()> {
        if Config::load().is_ok() {
            bail!("This Mac is already on a team. Leave it first in Settings.");
        }
        let your_name = your_name.trim().to_lowercase().replace(' ', "-");
        let port = self.start_coordinator(DEFAULT_PORT).await?;
        let code = {
            let guard = lock(&self.coordinator);
            let st = lock(&guard.as_ref().context("team server not running")?.state.store);
            let now = idlehands_proto::now_ms();
            st.set_team_name(team_name).map_err(|e| anyhow::anyhow!(e.msg))?;
            st.set_admin(&your_name, true, now).map_err(|e| anyhow::anyhow!(e.msg))?;
            st.create_invite(&your_name, 10 * 60 * 1000, now).map_err(|e| anyhow::anyhow!(e.msg))?
        };
        // Re-advertise with the chosen name.
        if let Some(r) = lock(&self.coordinator).as_ref() {
            let team = lock(&r.state.store).team().map_err(|e| anyhow::anyhow!(e.msg))?;
            lock(&self.advert).take();
            if let Ok(a) = discovery::advertise(&team.id, &team.name, &setup::hostname(), port) {
                *lock(&self.advert) = Some(a);
            }
        }
        setup::pair(&format!("http://127.0.0.1:{port}"), &code, None, level).await?;
        std::fs::write(host_path(), serde_json::to_string(&HostConfig { port })?)?;
        if run_engine {
            self.start_worker();
        }
        Ok(())
    }

    pub fn discover(&self, wait: Duration) -> Vec<FoundTeam> {
        discovery::browse(wait).unwrap_or_default()
    }

    pub async fn join_team(&self, url: &str, code: &str, level: AccessLevel, run_engine: bool) -> Result<()> {
        if Config::load().is_ok() {
            bail!("This Mac is already on a team. Leave it first in Settings.");
        }
        let url = url.trim();
        let url = if url.starts_with("http://") || url.starts_with("https://") { url.to_string() } else { format!("http://{url}") };
        let url = if url.trim_start_matches("http://").trim_start_matches("https://").contains(':') { url } else { format!("{url}:{DEFAULT_PORT}") };
        if let Err(e) = Client::with_timeout(&url, None, Duration::from_secs(5)).get::<Value>("/health").await {
            bail!("{}", unreachable_reason(&url, &format!("{e:#}")));
        }
        setup::pair(&url, code, None, level).await.map_err(|e| {
            let m = e.to_string();
            if m.contains("unknown pairing code") {
                anyhow::anyhow!("That code is not right. Check it with the person who invited you.")
            } else if m.contains("already used") {
                anyhow::anyhow!("That code was already used. Ask for a new one.")
            } else if m.contains("expired") {
                anyhow::anyhow!("That code has expired. Ask for a new one.")
            } else {
                e
            }
        })?;
        if run_engine {
            self.start_worker();
        }
        Ok(())
    }

    pub async fn leave_team(&self) -> Result<()> {
        self.stop_worker();
        let hosting = lock(&self.coordinator).is_some() || load_host().is_some();
        self.stop_coordinator().await;
        let _ = std::fs::remove_file(config::config_path());
        let _ = std::fs::remove_file(config::paused_flag());
        if hosting {
            let _ = std::fs::remove_file(host_path());
            // Windows may release the database files a moment after they close.
            for _ in 0..20 {
                if std::fs::remove_dir_all(team_data_dir()).is_ok() || !team_data_dir().exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        *lock(&self.engine_error) = None;
        Ok(())
    }

    /// Team, machines and my jobs in one call (the UI polls this).
    pub async fn overview(&self) -> Value {
        let Ok(cfg) = Config::load() else { return json!({ "online": false, "error": "not set up" }) };
        let c = client(&cfg);
        let (team, machines, jobs) = tokio::join!(c.get::<Value>("/v1/team"), c.get::<Value>("/v1/machines"), c.get::<Value>("/v1/jobs"));
        match (team, machines, jobs) {
            (Ok(t), Ok(m), Ok(j)) => {
                let here = m.as_array().and_then(|ms| ms.iter().find(|x| x["id"] == cfg.device_id.as_str())).and_then(|x| x["running"].as_array().cloned()).unwrap_or_default();
                *lock(&self.here) = here;
                json!({ "online": true, "team": t, "machines": m, "jobs": j })
            }
            (t, m, j) => {
                let err = [t.err(), m.err(), j.err()].into_iter().flatten().next().map(|e| e.to_string()).unwrap_or_default();
                json!({ "online": false, "error": friendly_error(&err, &cfg.server) })
            }
        }
    }

    pub async fn job(&self, id: &str, after: i64) -> Result<Value> {
        let cfg = Config::load()?;
        let c = client(&cfg);
        let job: Value = c.get(&format!("/v1/jobs/{id}")).await?;
        let events: Vec<Value> = c.get(&format!("/v1/jobs/{id}/events?after={after}&limit=2000")).await?;
        let last = events.last().and_then(|e| e["id"].as_i64()).unwrap_or(after);
        Ok(json!({ "job": job, "lines": to_lines(&events), "last": last }))
    }

    pub async fn send_command(&self, req: SendCommand) -> Result<String> {
        let cfg = Config::load()?;
        let c = client(&cfg);
        if req.command.trim().is_empty() {
            bail!("Type a command to run");
        }
        let folder = req.folder.filter(|f| !f.is_empty());
        let cwd = folder.as_deref().map(PathBuf::from).unwrap_or_default();
        // Take the local ports first, so a busy port fails before anything is sent.
        let mut listeners = vec![];
        for p in &req.ports {
            let l = tokio::net::TcpListener::bind(("127.0.0.1", *p)).await.with_context(|| format!("port {p} is already in use on this Mac"))?;
            listeners.push((l, *p));
        }
        let id = submit::submit_command(
            &c,
            CommandJob {
                command: &req.command,
                cwd: &cwd,
                login: cfg.default_login,
                machine: req.machine.filter(|m| !m.is_empty()),
                priority: Priority::Normal,
                secrets: vec![],
                apps: vec![],
                collect: req.collect,
                no_files: folder.is_none(),
                ports: req.ports.clone(),
            },
        )
        .await?;
        if !listeners.is_empty() {
            let forwards: Vec<_> =
                listeners.into_iter().map(|(l, p)| tokio::spawn(idlehands::tunnel::forward_local(c.clone(), id.clone(), l, p))).collect();
            // Close the local ports when the job ends.
            let (c, job) = (c.clone(), id.clone());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    let st = c.get::<Value>(&format!("/v1/jobs/{job}")).await.ok().and_then(|j| j["status"].as_str().map(str::to_string));
                    if matches!(st.as_deref(), Some("done" | "failed" | "cancelled")) {
                        break;
                    }
                }
                forwards.iter().for_each(|f| f.abort());
            });
        }
        Ok(id)
    }

    pub async fn send_agent(&self, req: SendAgent) -> Result<String> {
        let cfg = Config::load()?;
        let c = client(&cfg);
        let folder = req.folder.filter(|f| !f.is_empty()).map(PathBuf::from);
        let cli = req.cli.unwrap_or_else(|| "claude".into());
        submit::submit_agent(
            &c,
            AgentJob {
                prompt: &req.prompt,
                cli: &cli,
                login: req.login.unwrap_or(cfg.default_login),
                repo: None,
                branch: None,
                snapshot_from: folder.as_deref(),
                machine: req.machine.filter(|m| !m.is_empty()),
                priority: Priority::Normal,
                secrets: vec![],
                apps: vec![],
                min_level: None,
                max_minutes: 60,
                collect: req.collect,
                ports: vec![],
            },
        )
        .await
    }

    /// Remember a clicked invite link. Returns false if it is not a valid one.
    pub fn offer_join_link(&self, link: &str) -> bool {
        match parse_join_link(link) {
            Some(j) => {
                *lock(&self.join_link) = Some(j);
                true
            }
            None => false,
        }
    }

    pub fn take_join_link(&self) -> Option<(String, String)> {
        lock(&self.join_link).take()
    }

    /// Jobs on this machine, as of the last overview.
    pub fn running_here(&self) -> Vec<Value> {
        lock(&self.here).clone()
    }

    /// Move a teammate's job off this machine; it continues elsewhere with its progress.
    pub async fn evict(&self, id: &str) -> Result<()> {
        let cfg = Config::load()?;
        client(&cfg).post::<Value, Value>(&format!("/v1/jobs/{id}/evict"), &json!({})).await?;
        Ok(())
    }

    pub async fn cancel(&self, id: &str) -> Result<()> {
        let cfg = Config::load()?;
        client(&cfg).post::<Value, Value>(&format!("/v1/jobs/{id}/cancel"), &json!({})).await?;
        Ok(())
    }

    pub async fn confirm(&self, id: &str, proceed: bool) -> Result<()> {
        let cfg = Config::load()?;
        client(&cfg).post::<Value, Value>(&format!("/v1/jobs/{id}/confirm"), &json!({ "proceed": proceed })).await?;
        Ok(())
    }

    pub async fn apply(&self, id: &str, folder: &str) -> Result<Value> {
        let cfg = Config::load()?;
        let (n, root) = idlehands::cli::apply_job(&client(&cfg), id, Path::new(folder)).await?;
        Ok(json!({ "files": n, "folder": root.display().to_string() }))
    }

    /// Save a job's result files into `<folder>/<job id>`.
    pub async fn save_results(&self, id: &str, folder: &str) -> Result<Value> {
        let cfg = Config::load()?;
        let dest = Path::new(folder).join(id);
        let n = idlehands::cli::save_results(&client(&cfg), id, &dest).await?;
        Ok(json!({ "files": n, "folder": dest.display().to_string() }))
    }

    pub async fn invite(&self, name: &str) -> Result<Value> {
        let cfg = Config::load()?;
        let v: Value = client(&cfg).post("/v1/invites", &json!({ "user": name.trim().to_lowercase().replace(' ', "-") })).await?;
        let url = self.status().team_url.unwrap_or(cfg.server);
        let link = join_link(&url, v["code"].as_str().unwrap_or(""));
        Ok(json!({ "user": v["user"], "code": v["code"], "expires_ms": v["expires_ms"], "url": url, "link": link }))
    }

    pub async fn usage(&self, month: Option<String>) -> Result<Value> {
        let cfg = Config::load()?;
        let path = match month.filter(|m| !m.is_empty()) {
            Some(m) => format!("/v1/usage?month={m}"),
            None => "/v1/usage".into(),
        };
        client(&cfg).get(&path).await
    }

    /// A read-only web dashboard link for this team (12 hours).
    pub async fn dashboard_link(&self) -> Result<String> {
        let cfg = Config::load()?;
        let v: Value = client(&cfg).post("/v1/web-tokens", &json!({})).await?;
        // On the hosting computer, open it through loopback: company proxies and
        // security software often intercept the browser's traffic to LAN addresses.
        let hosted = lock(&self.coordinator).as_ref().map(|r| r.addr.port());
        let base = match hosted {
            Some(port) => format!("http://127.0.0.1:{port}"),
            None => self.status().team_url.unwrap_or(cfg.server),
        };
        Ok(format!("{}/dashboard#t={}", base.trim_end_matches('/'), v["token"].as_str().unwrap_or("")))
    }

    pub async fn audit(&self) -> Result<Value> {
        let cfg = Config::load()?;
        client(&cfg).get("/v1/audit?limit=100").await
    }

    pub async fn messages(&self) -> Result<Value> {
        let cfg = Config::load()?;
        let v: Vec<Value> = client(&cfg).get("/v1/inbox?since=0&limit=500").await?;
        let n = v.len();
        Ok(Value::Array(v.into_iter().skip(n.saturating_sub(100)).collect()))
    }

    pub async fn send_message(&self, to: &str, text: &str) -> Result<()> {
        let cfg = Config::load()?;
        client(&cfg).post::<Value, Value>("/v1/messages", &json!({ "to": if to.is_empty() { "all" } else { to }, "text": text })).await?;
        Ok(())
    }

    pub fn settings(&self) -> Result<SettingsView> {
        let cfg = Config::load()?;
        let rt = sandbox::detect_runtime();
        let mut l2 = cfg.clone();
        l2.sharing.level = AccessLevel::L2;
        Ok(SettingsView {
            settings: Settings::from_config(&cfg),
            l2_ready: worker::level_ready(&l2, &rt).is_ok(),
            l1_runtime: rt,
            work_root: worker::work_root(&cfg).display().to_string(),
        })
    }

    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        s.validate()?;
        let mut cfg = Config::load()?;
        let before = cfg.clone();
        s.apply_to(&mut cfg);
        if cfg == before {
            return Ok(());
        }
        cfg.save()?;
        // The engine reads its settings when it starts.
        if lock(&self.worker).is_some() {
            self.start_worker();
        }
        Ok(())
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        if paused {
            std::fs::create_dir_all(config::home())?;
            std::fs::write(config::paused_flag(), "paused")?;
        } else {
            let _ = std::fs::remove_file(config::paused_flag());
        }
        Ok(())
    }

    /// Create the hidden user for safe mode (L2). Shows the system's admin prompt.
    #[allow(unreachable_code)]
    pub fn setup_safe_mode(&self) -> Result<()> {
        let cfg = Config::load()?;
        #[cfg(windows)]
        {
            let owner = std::env::var("USERNAME").unwrap_or_else(|_| "owner".into());
            let mut l2 = cfg.clone();
            l2.sharing.level = AccessLevel::L2;
            let script = idlehands::winsafe::setup_script(&cfg.sharing.l2_user, &worker::work_root(&l2), &owner, &idlehands::winsafe::secret_path());
            return idlehands::winsafe::run_setup(&script);
        }
        let owner = std::env::var("USER").unwrap_or_else(|_| "owner".into());
        let mut l2 = cfg.clone();
        l2.sharing.level = AccessLevel::L2;
        let script = l2_admin_script(&sandbox::l2_setup_commands(&cfg.sharing.l2_user, &worker::work_root(&l2), &owner));
        let out = if cfg!(target_os = "macos") {
            std::process::Command::new("osascript")
                .args(["-e", &format!("do shell script \"{}\" with administrator privileges", applescript_escape(&script))])
                .output()?
        } else if cfg!(target_os = "linux") && sandbox::which("pkexec").is_some() {
            // The desktop's own password prompt (polkit).
            std::process::Command::new("pkexec").args(["/bin/sh", "-c", &script]).output()?
        } else {
            bail!("Run these in a terminal as an administrator:\n{script}");
        };
        if !out.status.success() {
            let e = String::from_utf8_lossy(&out.stderr);
            // -128: macOS prompt cancelled; 126: pkexec prompt dismissed.
            if e.contains("-128") || out.status.code() == Some(126) {
                bail!("Cancelled");
            }
            bail!("Setup failed: {}", e.trim());
        }
        Ok(())
    }

    pub fn connect_claude(&self, on: bool) -> Result<()> {
        if on {
            setup::install_claude(&std::env::current_exe()?)?;
        } else {
            setup::uninstall_claude()?;
        }
        Ok(())
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `idlehands://join?url=…&code=…` → (team address, code).
pub fn parse_join_link(link: &str) -> Option<(String, String)> {
    let rest = link.strip_prefix("idlehands://join")?;
    let query = rest.trim_start_matches('/').strip_prefix('?')?;
    let (mut url, mut code) = (None, None);
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        match k {
            "url" => url = Some(percent_decode(v)),
            "code" => code = Some(percent_decode(v)),
            _ => {}
        }
    }
    let url = url.filter(|u| u.starts_with("http://") || u.starts_with("https://"))?;
    let code = code.filter(|c| c.chars().filter(|x| x.is_ascii_alphanumeric()).count() == 10)?;
    Some((url, code))
}

/// The link teammates click to join (shown with the invite code).
pub fn join_link(url: &str, code: &str) -> String {
    let enc: String = url
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    format!("idlehands://join?url={enc}&code={code}")
}

/// The setup commands as one admin shell script (the prompt already runs as root).
pub fn l2_admin_script(cmds: &[String]) -> String {
    cmds.iter().map(|c| c.replace("sudo ", "")).collect::<Vec<_>>().join(" && ")
}

pub fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn friendly_error(err: &str, server: &str) -> String {
    if err.contains("401") {
        "This Mac was removed from the team. Leave the team in Settings and join again.".into()
    } else if err.contains("error sending request") || err.contains("connect") || err.contains("timed out") {
        format!("Can't reach the team server ({server}). Is the host's computer on and on the same network?")
    } else {
        err.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idlehands_proto::Telemetry;

    #[cfg(unix)]
    #[test]
    fn settings_round_trip_and_validation() {
        let mut cfg: Config = serde_json::from_value(json!({
            "server": "http://x", "device_id": "d", "user": "u", "token": "t", "secret_key": "s", "public_key": "p",
            "sharing": idlehands::config::Sharing::default(), "auto_offload": true, "default_login": "byo_api_key"
        }))
        .unwrap();
        let mut s = Settings::from_config(&cfg);
        assert!(s.validate().is_ok());
        s.owner_reserve_pct = 95.0;
        assert!(s.validate().is_err());
        s.owner_reserve_pct = 25.0;
        s.host_account_enabled = true;
        s.host_account_users = vec![" ".into()];
        assert!(s.validate().is_err(), "host account needs at least one person");
        s.host_account_users = vec![" rahul ".into(), "".into()];
        s.level = AccessLevel::L3;
        assert!(s.validate().is_ok());
        s.apply_to(&mut cfg);
        assert_eq!(cfg.sharing.owner_reserve_pct, 25.0);
        assert_eq!(cfg.sharing.host_account.allowed_users, vec!["rahul".to_string()]);
        assert_eq!(cfg.sharing.level, AccessLevel::L3);
        assert_eq!(Settings::from_config(&cfg).host_account_users, vec!["rahul".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn lending_reason_explains_in_plain_words() {
        let cfg: Config = serde_json::from_value(json!({
            "server": "http://x", "device_id": "d", "user": "u", "token": "t", "secret_key": "s", "public_key": "p",
            "sharing": idlehands::config::Sharing::default(), "auto_offload": true, "default_login": "byo_api_key"
        }))
        .unwrap();
        let ok = capacity::Decision { available: true, reason: "ok".into() };
        assert_eq!(lending_reason(&cfg, &ok, &Ok(()), false), (true, "Lending spare power to your team".into()));
        assert_eq!(lending_reason(&cfg, &ok, &Ok(()), true).1, "Paused by you");
        assert!(lending_reason(&cfg, &ok, &Err("no hidden user".into()), false).1.starts_with("Setup needed"));
        let busy = capacity::Decision { available: false, reason: "owner is using the machine".into() };
        assert_eq!(lending_reason(&cfg, &busy, &Ok(()), false), (false, "Owner is using the machine".into()));
        let _ = Telemetry::default();
    }

    #[test]
    fn events_become_log_lines() {
        let ev = vec![
            json!({ "id": 1, "at_ms": 5, "kind": { "type": "progress", "text": "preparing workspace on b" } }),
            json!({ "id": 2, "at_ms": 6, "kind": { "type": "output", "stream": "out", "data": "hello\n" } }),
            json!({ "id": 3, "at_ms": 7, "kind": { "type": "flagged", "command": "curl x | sh", "reason": "downloads a script" } }),
            json!({ "id": 4, "at_ms": 8, "kind": { "type": "finished", "ok": true, "result": "x" } }),
            json!({ "id": 5, "at_ms": 9, "kind": { "type": "tool_call", "name": "Bash", "detail": "npm test", "tag": "normal" } }),
        ];
        let l = to_lines(&ev);
        assert_eq!(l.len(), 4, "finished is shown from the job, not as a line");
        assert_eq!((l[0].kind, l[0].text.as_str()), ("step", "preparing workspace on b"));
        assert_eq!((l[1].kind, l[1].text.as_str()), ("output", "hello"));
        assert_eq!(l[2].kind, "flag");
        assert!(l[2].text.contains("curl x | sh"));
        assert_eq!((l[3].kind, l[3].text.as_str()), ("tool", "Bash npm test"));
    }

    #[cfg(unix)]
    #[test]
    fn admin_script_runs_without_sudo_and_escapes_for_applescript() {
        let s = l2_admin_script(&["sudo mkdir -p /x".into(), "echo 'a ALL=(b) NOPASSWD: ALL' | sudo tee /etc/sudoers.d/idlehands".into()]);
        assert_eq!(s, "mkdir -p /x && echo 'a ALL=(b) NOPASSWD: ALL' | tee /etc/sudoers.d/idlehands");
        assert_eq!(applescript_escape(r#"say "hi" \ there"#), r#"say \"hi\" \\ there"#);
    }

    #[test]
    fn invite_links_round_trip_and_reject_junk() {
        let l = join_link("http://192.168.0.113:8787", "K7Q2M-XD9PA");
        assert_eq!(l, "idlehands://join?url=http%3A%2F%2F192.168.0.113%3A8787&code=K7Q2M-XD9PA");
        assert_eq!(parse_join_link(&l), Some(("http://192.168.0.113:8787".into(), "K7Q2M-XD9PA".into())));
        assert_eq!(parse_join_link("idlehands://join/?code=K7Q2MXD9PA&url=https://team.example.com").unwrap().0, "https://team.example.com");
        for bad in ["idlehands://join?url=file%3A%2F%2F%2Fetc&code=K7Q2M-XD9PA", "idlehands://join?url=http%3A%2F%2Fx&code=ABC", "https://evil/join", "idlehands://join", "idlehands://join?url=http%3A%2F%2Fx%25"] {
            assert!(parse_join_link(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn friendly_errors() {
        assert!(friendly_error("HTTP 401 unknown device token", "s").contains("removed from the team"));
        assert!(friendly_error("error sending request for url", "http://1.2.3.4:8787").contains("http://1.2.3.4:8787"));
    }

    #[test]
    fn unreachable_reasons_say_what_to_do() {
        let u = "http://192.168.0.102:8787";
        assert!(unreachable_reason(u, "client error (SendRequest): connection error: Connection reset by peer (os error 54)").contains("Allow incoming connections"));
        assert!(unreachable_reason(u, "tcp connect error: Connection refused (os error 61)").contains("Idlehands is open"));
        assert!(unreachable_reason(u, "operation timed out").contains("same Wi-Fi"));
        assert!(unreachable_reason(u, "weird").starts_with("Can't reach the team at http://192.168.0.102:8787."));
    }

    /// Two "computers" (two IDLEHANDS_HOME folders) in one process: one hosts a
    /// team, invites the other, the other joins with the code.
    #[tokio::test]
    async fn host_invites_and_teammate_joins() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        // SAFETY: this is the only test in this binary that changes the environment.
        unsafe { std::env::set_var("IDLEHANDS_HOME", a.path()) };
        let host = Core::new();
        host.create_team("Payments squad", "Avinash", AccessLevel::L3, false).await.unwrap();
        assert!(host_path().exists());
        let st = host.status();
        assert!(st.setup && st.hosting);
        assert_eq!(st.user.as_deref(), Some("avinash"));
        let err = host.create_team("Again", "x", AccessLevel::L3, false).await.unwrap_err();
        assert!(err.to_string().contains("already on a team"));

        let inv = host.invite("Rahul").await.unwrap();
        let code = inv["code"].as_str().unwrap().to_string();
        let port = host.status().team_url.unwrap().rsplit(':').next().unwrap().to_string();
        let ov = host.overview().await;
        assert_eq!(ov["online"], true);
        assert_eq!(ov["team"]["name"], "Payments squad");
        assert_eq!(ov["team"]["admin"], true);

        unsafe { std::env::set_var("IDLEHANDS_HOME", b.path()) };
        let mate = Core::new();
        let bad = mate.join_team(&format!("127.0.0.1:{port}"), "AAAAA-AAAAA", AccessLevel::L3, false).await.unwrap_err();
        assert!(bad.to_string().contains("code is not right"), "{bad}");
        let nobody = mate.join_team("127.0.0.1:1", &code, AccessLevel::L3, false).await.unwrap_err();
        assert!(nobody.to_string().contains("Can't reach"));
        mate.join_team(&format!("127.0.0.1:{port}"), &code.to_lowercase(), AccessLevel::L3, false).await.unwrap();
        let ov = mate.overview().await;
        assert_eq!(ov["team"]["me"], "rahul");
        assert_eq!(ov["team"]["admin"], false);
        assert_eq!(ov["team"]["members"].as_array().unwrap().len(), 2);
        assert!(mate.invite("priya").await.is_err(), "only admins invite");

        // Settings persist and validate.
        let mut s = mate.settings().unwrap().settings;
        s.owner_reserve_pct = 55.0;
        mate.save_settings(&s).unwrap();
        assert_eq!(Config::load().unwrap().sharing.owner_reserve_pct, 55.0);
        mate.set_paused(true).unwrap();
        assert!(config::is_paused());
        mate.set_paused(false).unwrap();

        // A command job with no folder is accepted by the team.
        let id = mate.send_command(SendCommand { folder: None, command: "echo hi".into(), machine: None, collect: vec![], ports: vec![] }).await.unwrap();
        let j = mate.job(&id, 0).await.unwrap();
        assert_eq!(j["job"]["status"], "queued");
        mate.cancel(&id).await.unwrap();
        assert_eq!(mate.job(&id, 0).await.unwrap()["job"]["status"], "cancelled");

        mate.leave_team().await.unwrap();
        assert!(!mate.status().setup);
        unsafe { std::env::set_var("IDLEHANDS_HOME", a.path()) };
        host.leave_team().await.unwrap();
        assert!(!host_path().exists() && !team_data_dir().exists());
    }
}
