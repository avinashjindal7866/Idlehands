//! The daemon loop: heartbeat → run assigned jobs → journal every step →
//! flush to the coordinator → hand off when the owner needs the machine.

use crate::capacity::{self, Policy};
use crate::client::{Client, status_of};
use crate::config::{self, Config};
use crate::envsetup;
use crate::executor::{self, AgentEvent, OutputMode};
use crate::guard::{self, Verdict};
use crate::journal::Journal;
use crate::proxy;
use crate::sandbox::{self, Launch, SandboxOpts};
use crate::secrets;
use crate::telemetry::Sampler;
use crate::workspace;
use anyhow::{Context, Result, bail};
use idlehands_proto::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    /// Lease taken away (cancelled, stale): stop, don't report back.
    Revoked(String),
    /// Owner needs the machine / shutdown: checkpoint, report progress, release.
    Handoff(String),
}

struct RunningJob {
    epoch: u64,
    stop: watch::Sender<Option<StopReason>>,
    handle: tokio::task::JoinHandle<()>,
}

/// Everything a job task needs, shared with the loop.
#[derive(Clone)]
pub struct Ctx {
    pub cfg: Config,
    pub client: Client,
    pub journal: Arc<Mutex<Journal>>,
    pub secrets_in: Arc<Mutex<HashMap<String, String>>>,
    pub proxy_port: Option<u16>,
    pub exe: PathBuf,
    pub work_root: PathBuf,
    pub runtime: Option<String>,
    pub job_pids: JobPids,
}

impl Ctx {
    fn emit(&self, job: &str, epoch: u64, kind: EventKind) {
        let j = self.journal.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = j.append(job, epoch, &kind) {
            tracing::error!("journal write failed: {e}");
        }
    }
}

const CHECKPOINT_EVERY_SECS: u64 = 60;

pub fn work_root(cfg: &Config) -> PathBuf {
    if let Some(p) = &cfg.sharing.work_root {
        return p.clone();
    }
    if cfg.sharing.level == AccessLevel::L2 {
        if cfg!(windows) {
            let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
            PathBuf::from(pd).join("Idlehands").join("work")
        } else if cfg!(target_os = "macos") {
            PathBuf::from("/Users/Shared/idlehands")
        } else {
            PathBuf::from("/var/lib/idlehands")
        }
    } else {
        config::work_dir()
    }
}

/// Send unsent journal entries. Returns job ids the server says are fenced.
pub async fn flush(ctx: &Ctx) -> Vec<String> {
    let groups = {
        let j = ctx.journal.lock().unwrap_or_else(|p| p.into_inner());
        j.unsent(500).unwrap_or_default()
    };
    let mut fenced = Vec::new();
    for (job, epoch, events) in groups {
        let last = events.last().map(|e| e.seq).unwrap_or(0);
        let r: Result<EventsResponse> =
            ctx.client.post(&format!("/v1/jobs/{job}/events"), &json!({ "epoch": epoch, "events": events })).await;
        match r {
            Ok(resp) => {
                let j = ctx.journal.lock().unwrap_or_else(|p| p.into_inner());
                let _ = j.mark_sent(&job, epoch, last);
                if resp.fenced {
                    fenced.push(job);
                }
            }
            Err(e) if status_of(&e) == Some(404) => {
                // Job deleted on the server: nothing to deliver.
                let j = ctx.journal.lock().unwrap_or_else(|p| p.into_inner());
                let _ = j.mark_sent(&job, epoch, last);
            }
            Err(e) => {
                tracing::debug!("flush deferred: {e}");
                break;
            }
        }
    }
    fenced
}

pub fn detect_clis() -> Vec<CliInfo> {
    ["claude", "codex", "gemini", "cursor-agent"]
        .iter()
        .filter(|c| sandbox::which(c).is_some())
        .map(|c| {
            let version = run_briefly(c, &["--version"]).filter(|(ok, _)| *ok).map(|(_, out)| out.trim().lines().next().unwrap_or("").to_string());
            let probe = match *c {
                "claude" => run_briefly(c, &["auth", "status"]),
                "codex" => run_briefly(c, &["login", "status"]),
                "cursor-agent" => run_briefly(c, &["status"]),
                _ => None,
            };
            let gemini_creds = home_dir().join(".gemini/oauth_creds.json").exists() || std::env::var_os("GEMINI_API_KEY").is_some();
            CliInfo { name: c.to_string(), logged_in: version.is_some() && logged_in(c, probe.as_ref(), gemini_creds), version }
        })
        .collect()
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Run a quick CLI probe with a time limit: (exit ok, stdout + stderr).
fn run_briefly(program: &str, args: &[&str]) -> Option<(bool, String)> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    Some((out.status.success(), text))
}

/// Whether an agent CLI is signed in, from its own status command.
pub fn logged_in(cli: &str, probe: Option<&(bool, String)>, gemini_creds: bool) -> bool {
    let plain = |t: &str| t.replace('\u{1b}', "").to_lowercase();
    match (cli, probe) {
        ("claude", Some((_, out))) => serde_json::from_str::<Value>(out.trim()).ok().and_then(|v| v["loggedIn"].as_bool()).unwrap_or(false),
        ("codex", Some((ok, out))) => *ok && plain(out).contains("logged in") && !plain(out).contains("not logged in"),
        ("cursor-agent", Some((ok, out))) => *ok && plain(out).contains("logged in") && !plain(out).contains("not logged in"),
        ("gemini", _) => gemini_creds,
        _ => false,
    }
}

pub fn build_manifest(cfg: &Config, clis: &[CliInfo], apps: &[String]) -> Manifest {
    let profiles = std::fs::read_dir(config::profiles_dir())
        .map(|rd| rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    Manifest {
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        level: cfg.sharing.level,
        apps: crate::apps::merge(apps, &cfg.sharing.apps),
        clis: clis.to_vec(),
        install_packages: cfg.sharing.install_packages,
        warm_repos: cfg.sharing.warm_repos.clone(),
        org_key: !config::read_env_file("org.env").is_empty(),
        requester_profiles: profiles,
        host_account: cfg.sharing.host_account.clone(),
        personal: cfg.sharing.personal,
    }
}

/// Is the configured access level actually usable on this machine?
pub fn level_ready(cfg: &Config, runtime: &Option<String>) -> Result<(), String> {
    if cfg!(windows) && cfg.sharing.level == AccessLevel::L2 {
        if !sandbox::l2_user_exists(&cfg.sharing.l2_user) || crate::winsafe::stored_password().is_none() {
            return Err("Safe mode needs a one-time setup on this PC (an admin prompt): run `idlehands setup-l2` or use Settings → Set up".into());
        }
        return Ok(());
    }
    match cfg.sharing.level {
        AccessLevel::L3 => Ok(()),
        AccessLevel::L2 if sandbox::l2_user_exists(&cfg.sharing.l2_user) => {
            if sandbox::l2_user_in_staff(&cfg.sharing.l2_user) {
                Err(format!("the hidden user {} is in the staff group and could read your files; run Safe mode setup again", cfg.sharing.l2_user))
            } else {
                Ok(())
            }
        }
        AccessLevel::L2 => Err(format!("L2 user '{}' does not exist yet: run `idlehands setup-l2`", cfg.sharing.l2_user)),
        AccessLevel::L1 if runtime.is_some() => Ok(()),
        AccessLevel::L1 => Err("L1 needs docker or podman installed".into()),
    }
}

/// Only one daemon per machine (the desktop app or `idlehands daemon`): two would
/// heartbeat as the same device and fight over its jobs.
pub struct DaemonLock(#[allow(dead_code)] std::fs::File);

pub fn lock_daemon() -> Result<DaemonLock> {
    std::fs::create_dir_all(config::home())?;
    lock_file(&config::home().join("daemon.lock"))
}

fn lock_file(path: &Path) -> Result<DaemonLock> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    // A process being started holds a copy of our files for a moment (between
    // fork and exec), so a lock just released can look taken: retry briefly.
    let deadline = Instant::now() + Duration::from_millis(1500);
    while !crate::platform::try_lock(&f) {
        if Instant::now() >= deadline {
            anyhow::bail!("Idlehands is already running on this machine (the app or `idlehands daemon`). Quit the other one first.");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(DaemonLock(f))
}

pub async fn run(mut cfg: Config) -> Result<()> {
    let _lock = lock_daemon()?;
    let _awake = (cfg.sharing.keep_awake == crate::awake::KeepAwake::Always).then(crate::awake::hold);
    let home = config::home();
    std::fs::create_dir_all(&home)?;
    let journal = Arc::new(Mutex::new(Journal::open(&home.join("journal.db"))?));
    let client = Client::new(&cfg.server, Some(&cfg.token));
    let runtime = sandbox::detect_runtime();
    let work_root = work_root(&cfg);
    // Not being able to lend must not stop this machine from requesting work.
    let work_ready: Result<(), String> =
        std::fs::create_dir_all(&work_root).map_err(|e| format!("cannot create {}: {e}", work_root.display()));

    // Filtering proxy for sandboxed jobs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let proxy_port = listener.local_addr()?.port();
    let stats = Arc::new(proxy::ProxyStats { blocked: AtomicU64::new(0), allowed: AtomicU64::new(0) });
    tokio::spawn(proxy::serve(listener, Arc::new(cfg.sharing.network_allowlist.clone()), stats));

    let ctx = Ctx {
        cfg: cfg.clone(),
        client: client.clone(),
        journal: journal.clone(),
        secrets_in: Arc::new(Mutex::new(HashMap::new())),
        proxy_port: Some(proxy_port),
        exe: std::env::current_exe()?,
        work_root,
        runtime: runtime.clone(),
        job_pids: Arc::new(Mutex::new(Default::default())),
    };

    // Recover from a crash / power loss: report leases we lost and replay the journal.
    let orphans = journal.lock().unwrap_or_else(|p| p.into_inner()).orphaned_leases()?;
    flush(&ctx).await;
    for o in orphans {
        let note = o.last_note.clone();
        let r: Result<Value> = client
            .post(
                &format!("/v1/jobs/{}/release", o.job_id),
                &json!({ "epoch": o.epoch, "reason": "the machine restarted (crash or power loss)", "note": note }),
            )
            .await;
        tracing::info!("recovered lease {} #{}: {}", o.job_id, o.epoch, if r.is_ok() { "handed back" } else { "already moved on" });
        let _ = std::fs::remove_dir_all(JobDirs::new(&ctx.work_root, &o.job_id).root);
        journal.lock().unwrap_or_else(|p| p.into_inner()).lease_end(&o.job_id)?;
    }

    // No job is running yet: anything left from jobs before a crash or power
    // loss (processes, containers, folders) is debris.
    {
        let (c, rt, root) = (cfg.clone(), runtime.clone(), ctx.work_root.clone());
        let _ = tokio::task::spawn_blocking(move || cleanup_after_crash(&c, &rt, &root)).await;
    }

    let mut sampler = Sampler::new();
    let mut history: Vec<Telemetry> = Vec::new();
    let mut jobs: HashMap<String, RunningJob> = HashMap::new();
    let mut clis = detect_clis();
    let mut apps = crate::apps::detect(&crate::apps::Probe::current());
    tracing::info!("this machine has: {}", if apps.is_empty() { "no detected apps".to_string() } else { apps.join(", ") });
    let mut clis_at = Instant::now();
    let mut warned_level = false;
    let mut failing_since: Option<Instant> = None;
    let mut last_search: Option<Instant> = None;
    let mut team_id_checked = false;
    let policy = Policy {
        owner_reserve_pct: cfg.sharing.owner_reserve_pct,
        battery_floor_pct: cfg.sharing.battery_floor_pct,
        preempt_samples: (cfg.sharing.preempt_after_secs / 2).max(1) as usize,
    };
    tracing::info!("idlehands daemon for {} ({}) → {}", cfg.user, cfg.device_id, cfg.server);

    let mut tick = tokio::time::interval(Duration::from_secs(2));
    let mut shutdown = Box::pin(shutdown_signal());
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = &mut shutdown => {
                tracing::info!("shutting down: handing off {} job(s)", jobs.len());
                for j in jobs.values() {
                    let _ = j.stop.send(Some(StopReason::Handoff("the machine is shutting down".into())));
                }
                let deadline = Instant::now() + Duration::from_secs(10);
                while jobs.values().any(|j| !j.handle.is_finished()) && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                flush(&ctx).await;
                return Ok(());
            }
        }

        jobs.retain(|_, j| !j.handle.is_finished());
        if clis_at.elapsed() > Duration::from_secs(600) {
            clis = detect_clis();
            apps = crate::apps::detect(&crate::apps::Probe::current());
            clis_at = Instant::now();
        }

        let mut t = sampler.sample(config::is_paused());
        let pgids: Vec<u32> = ctx.job_pids.lock().unwrap_or_else(|p| p.into_inner()).iter().copied().collect();
        if !pgids.is_empty() && t.jobs_cpu_pct == 0.0 {
            t.jobs_cpu_pct = crate::telemetry::group_cpu_pct(&pgids);
        }
        history.push(t);
        if history.len() > 60 {
            history.remove(0);
        }
        let decision = capacity::decide(&t, &policy);
        let ready = level_ready(&cfg, &runtime).and(work_ready.clone());
        if let Err(why) = &ready {
            if !warned_level {
                tracing::warn!("not lending this machine: {why}");
                warned_level = true;
            }
        }
        let available = cfg.sharing.enabled && decision.available && ready.is_ok();
        let running: Vec<LeaseRef> = jobs.iter().map(|(id, j)| LeaseRef { job_id: id.clone(), epoch: j.epoch }).collect();
        let req = HeartbeatRequest { telemetry: t, manifest: Some(build_manifest(&cfg, &clis, &apps)), available, running };

        match client.post::<_, HeartbeatResponse>("/v1/heartbeat", &req).await {
            Ok(resp) => {
                failing_since = None;
                if cfg.team_id.is_none() && !team_id_checked {
                    // Configs from before team ids: learn it once so the team can be found again.
                    team_id_checked = true;
                    if let Ok(t) = client.get::<Value>("/v1/team").await {
                        if let (Some(id), Ok(mut saved)) = (t["id"].as_str(), Config::load()) {
                            saved.team_id = Some(id.to_string());
                            let _ = saved.save();
                            cfg.team_id = saved.team_id;
                        }
                    }
                }
                for r in resp.revoke {
                    if let Some(j) = jobs.get(&r.job_id) {
                        tracing::info!("lease {} revoked: {}", r.job_id, r.reason);
                        let _ = j.stop.send(Some(StopReason::Revoked(r.reason)));
                    }
                }
                for h in resp.handoff {
                    if let Some(j) = jobs.get(&h.job_id) {
                        tracing::info!("moving {} elsewhere: {}", h.job_id, h.reason);
                        let _ = j.stop.send(Some(StopReason::Handoff(h.reason)));
                    }
                }
                for sr in resp.secret_requests {
                    answer_secret_request(&ctx, sr).await;
                }
                {
                    let mut m = ctx.secrets_in.lock().unwrap_or_else(|p| p.into_inner());
                    for d in resp.secret_deliveries {
                        m.insert(d.job_id, d.sealed);
                    }
                }
                for a in resp.assignments {
                    tracing::info!("job {} (lease #{}) from {}", a.job_id, a.epoch, a.requester);
                    let (tx, rx) = watch::channel(None);
                    let id = a.job_id.clone();
                    let epoch = a.epoch;
                    let c = ctx.clone();
                    let handle = tokio::spawn(async move { run_job(c, a, rx).await });
                    jobs.insert(id, RunningJob { epoch, stop: tx, handle });
                }
            }
            Err(e) => {
                tracing::debug!("heartbeat failed: {e}");
                // The team server may have a new address (DHCP, another Wi-Fi):
                // look for the same team on the network and follow it.
                let since = *failing_since.get_or_insert_with(Instant::now);
                let due = last_search.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(30));
                if since.elapsed() >= Duration::from_secs(15) && due {
                    last_search = Some(Instant::now());
                    if let Some(team) = cfg.team_id.clone() {
                        let current = client.base();
                        let found = tokio::task::spawn_blocking(move || {
                            idlehands_discovery::browse(Duration::from_secs(3)).ok().and_then(|f| idlehands_discovery::moved_to(&f, &team, &current))
                        })
                        .await
                        .ok()
                        .flatten();
                        if let Some(url) = found {
                            tracing::info!("the team moved to {url}; following it");
                            client.set_base(&url);
                            if let Ok(mut saved) = Config::load() {
                                if saved.device_id == cfg.device_id {
                                    saved.server = url;
                                    let _ = saved.save();
                                }
                            }
                        }
                    }
                }
            }
        }

        if !jobs.is_empty() {
            if let Some(reason) = capacity::should_preempt(&history, &policy) {
                tracing::info!("handing off {} job(s): {reason}", jobs.len());
                for j in jobs.values() {
                    let _ = j.stop.send(Some(StopReason::Handoff(reason.clone())));
                }
                history.clear();
            }
        }

        for id in flush(&ctx).await {
            if let Some(j) = jobs.get(&id) {
                let _ = j.stop.send(Some(StopReason::Revoked("stale lease".into())));
            }
        }
    }
}

/// Ask a running engine (in this process) to hand its jobs off and stop, as a
/// SIGTERM would; used by the desktop app on every OS.
pub fn request_shutdown() {
    SHUTDOWN.notify_waiters();
    SHUTDOWN.notify_one();
}

static SHUTDOWN: tokio::sync::Notify = tokio::sync::Notify::const_new();

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = SHUTDOWN.notified() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = SHUTDOWN.notified() => {}
        }
    }
}

async fn answer_secret_request(ctx: &Ctx, sr: SecretRequest) {
    let all = config::read_env_file("secrets.env");
    let (found, missing) = secrets::select(&all, &sr.names);
    if !missing.is_empty() {
        tracing::warn!("job {} asked for secrets not in ~/.idlehands/secrets.env: {}", sr.job_id, missing.join(", "));
    }
    match secrets::seal(&found, &sr.worker_public_key) {
        Ok(sealed) => {
            let r: Result<Value> = ctx.client.post(&format!("/v1/jobs/{}/secret-delivery", sr.job_id), &json!({ "sealed": sealed })).await;
            if let Err(e) = r {
                tracing::warn!("secret delivery for {} failed: {e}", sr.job_id);
            }
        }
        Err(e) => tracing::warn!("cannot seal secrets for {}: {e}", sr.job_id),
    }
}

/// Kill a process group (the child and anything it started).
/// Pids whose environment holds exactly `marker` (e.g. `IDLEHANDS_JOB_ID=job-x`),
/// from `ps -E -ww -o pid=,command=` output (macOS) or one pid per line.
pub fn pids_with_marker(ps_output: &str, marker: &str) -> Vec<u32> {
    ps_output
        .lines()
        .filter(|l| l.split_whitespace().skip(1).any(|w| w == marker))
        .filter_map(|l| l.split_whitespace().next()?.parse().ok())
        .collect()
}

/// Run `program args` as the job user: ourselves, or the hidden L2 user.
fn as_job_user(cfg: &Config, program: &str, args: &[&str]) -> std::process::Command {
    let mut c;
    if cfg.sharing.level == AccessLevel::L2 {
        c = std::process::Command::new("sudo");
        c.args(["-n", "-u", &cfg.sharing.l2_user, "--", program]);
    } else {
        c = std::process::Command::new(program);
    }
    c.args(args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    c
}

/// Every process carrying `marker` in its environment, run as the job user.
fn marked_pids(cfg: &Config, marker: &str) -> Vec<u32> {
    if cfg!(windows) {
        return vec![];
    }
    let me = std::process::id();
    let out = if cfg!(target_os = "macos") {
        let user = if cfg.sharing.level == AccessLevel::L2 { cfg.sharing.l2_user.clone() } else { std::env::var("USER").unwrap_or_default() };
        as_job_user(cfg, "ps", &["-E", "-ww", "-o", "pid=,command=", "-U", &user]).output()
    } else {
        // Linux: read /proc/<pid>/environ (only our own user's are readable).
        let script = format!(
            "for f in /proc/[0-9]*/environ; do tr '\\0' '\\n' < \"$f\" 2>/dev/null | grep -qxF '{marker}' && p=${{f#/proc/}} && echo \"${{p%/environ}} {marker}\"; done"
        );
        as_job_user(cfg, "/bin/sh", &["-c", &script]).output()
    };
    let Ok(out) = out else { return vec![] };
    pids_with_marker(&String::from_utf8_lossy(&out.stdout), marker).into_iter().filter(|p| *p != me).collect()
}

/// Stop every process carrying `marker`: TERM, then KILL whatever is left.
pub fn kill_marked(cfg: &Config, marker: &str) -> usize {
    let pids = marked_pids(cfg, marker);
    if pids.is_empty() {
        return 0;
    }
    let list: Vec<String> = pids.iter().map(|p| p.to_string()).collect();
    let send = |sig: &str| {
        let mut args = vec![sig];
        args.extend(list.iter().map(String::as_str));
        let _ = as_job_user(cfg, "kill", &args).stdout(std::process::Stdio::null()).status();
    };
    send("-TERM");
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(100));
        if marked_pids(cfg, marker).is_empty() {
            return pids.len();
        }
    }
    send("-KILL");
    tracing::info!("stopped {} leftover process(es) of {marker}", pids.len());
    pids.len()
}

/// Every process (any user) whose session is one of `sids`.
fn session_members(sids: &[u32]) -> Vec<u32> {
    if sids.is_empty() {
        return vec![];
    }
    // Windows: a job's processes live in its Job Object instead (see platform.rs).
    #[cfg(not(unix))]
    return vec![];
    #[cfg(unix)]
    let Ok(out) = std::process::Command::new("ps").args(["-A", "-o", "pid="]).output() else { return vec![] };
    #[cfg(unix)]
    let me = std::process::id();
    #[cfg(unix)]
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|p| p.parse::<u32>().ok())
        .filter(|&p| p != me)
        // SAFETY: getsid only reads the session id of a pid.
        .filter(|&p| {
            let sid = unsafe { libc::getsid(p as libc::pid_t) };
            sid > 0 && sids.contains(&(sid as u32))
        })
        .collect()
}

fn signal_as_job_user(cfg: &Config, sig: &str, pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let mut args = vec![sig.to_string()];
    args.extend(pids.iter().map(|p| p.to_string()));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let _ = as_job_user(cfg, "kill", &refs).stdout(std::process::Stdio::null()).status();
}

/// Stop every process in the given sessions: TERM, then KILL what is left.
pub fn kill_sessions(cfg: &Config, sids: &[u32]) -> usize {
    let pids = session_members(sids);
    if pids.is_empty() {
        return 0;
    }
    signal_as_job_user(cfg, "-TERM", &pids);
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(100));
        if session_members(sids).is_empty() {
            return pids.len();
        }
    }
    signal_as_job_user(cfg, "-KILL", &session_members(sids));
    pids.len()
}

fn read_sessions(dirs: &JobDirs) -> Vec<u32> {
    std::fs::read_to_string(dirs.sessions_file()).unwrap_or_default().split_whitespace().filter_map(|l| l.parse().ok()).collect()
}

/// True only when the L2 user really is another, unprivileged account. Guards
/// `kill -1` (every process of that user): run as ourselves or root it would
/// take down the owner's session or the whole machine.
#[cfg(not(unix))]
fn l2_is_separate_user(_: &Config) -> bool {
    false
}

#[cfg(unix)]
fn l2_is_separate_user(cfg: &Config) -> bool {
    let Ok(out) = as_job_user(cfg, "/usr/bin/id", &["-u"]).output() else { return false };
    let Ok(uid) = String::from_utf8_lossy(&out.stdout).trim().parse::<u32>() else { return false };
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    uid != 0 && uid != me
}

fn kill_all_of_l2_user(cfg: &Config) {
    if cfg.sharing.level == AccessLevel::L2 && l2_is_separate_user(cfg) {
        let _ = as_job_user(cfg, "kill", &["-KILL", "-1"]).status();
    }
}

/// After a job: stop everything it started and remove its container.
pub fn cleanup_job(cfg: &Config, runtime: &Option<String>, job: &str, dirs: &JobDirs, others_running: bool) {
    let mut n = kill_sessions(cfg, &read_sessions(dirs));
    n += kill_marked(cfg, &format!("IDLEHANDS_JOB_ID={job}"));
    if !others_running {
        // The hidden user runs nothing but jobs: with none running, nothing of it may stay.
        kill_all_of_l2_user(cfg);
    }
    if cfg.sharing.level == AccessLevel::L1 {
        let rt = runtime.clone().unwrap_or_else(|| "docker".into());
        let _ = std::process::Command::new(rt).args(["rm", "-f", &container_name(job)]).output();
    }
    if n > 0 {
        tracing::info!("{job}: stopped {n} leftover process(es)");
    }
}

/// At startup: nothing of this worker's jobs may survive a crash or power loss.
pub fn cleanup_after_crash(cfg: &Config, runtime: &Option<String>, work_root: &Path) {
    if let Ok(rd) = std::fs::read_dir(work_root) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("job-") {
                let dirs = JobDirs::new(work_root, &name);
                kill_sessions(cfg, &read_sessions(&dirs));
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    kill_marked(cfg, &format!("IDLEHANDS_WORKER={}", cfg.device_id));
    kill_all_of_l2_user(cfg);
    if cfg.sharing.level == AccessLevel::L1 {
        let rt = runtime.clone().unwrap_or_else(|| "docker".into());
        let label = format!("label=idlehands.worker={}", cfg.device_id);
        if let Ok(out) = std::process::Command::new(&rt).args(["ps", "-aq", "--filter", &label]).output() {
            let ids: Vec<String> = String::from_utf8_lossy(&out.stdout).split_whitespace().map(str::to_string).collect();
            if !ids.is_empty() {
                let _ = std::process::Command::new(&rt).arg("rm").arg("-f").args(&ids).output();
            }
        }
    }
}


enum Exit {
    Code(Option<i32>),
    Stopped(StopReason),
    TimedOut,
}

/// Stops a background task when the job that owns it ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Process groups of running jobs (to measure their CPU apart from the owner's).
pub type JobPids = Arc<Mutex<std::collections::HashSet<u32>>>;

struct PidGuard(JobPids, u32);

impl Drop for PidGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.1);
    }
}

/// After the main process exits, how long to wait for output from leftover
/// background processes before killing them and finishing the job.
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);

type Output = (&'static str, Box<dyn tokio::io::AsyncRead + Unpin + Send>);

/// A started job process, however it was started.
enum Running {
    /// Started directly, in its own session / Job Object.
    Normal(Box<tokio::process::Child>, crate::platform::ProcessGroup),
    /// Windows Safe mode: started as the hidden account (winsafe.rs).
    #[cfg(windows)]
    AsUser(Arc<crate::winsafe::AsUser>, tokio::sync::oneshot::Receiver<Option<i32>>, Option<Option<i32>>),
}

impl Running {
    fn start(l: &Launch) -> Result<(Self, Vec<Output>)> {
        #[cfg(windows)]
        if let Some(ra) = &l.run_as {
            let (child, out, err) = crate::winsafe::spawn(&ra.user, &ra.password, &l.program, &l.args, &l.env, &l.cwd)
                .with_context(|| format!("cannot start {} as {}", l.program, ra.user))?;
            let child = Arc::new(child);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let c = child.clone();
            tokio::task::spawn_blocking(move || {
                let _ = tx.send(c.wait_blocking());
            });
            let outs: Vec<Output> = vec![("stdout", Box::new(tokio::fs::File::from_std(out))), ("stderr", Box::new(tokio::fs::File::from_std(err)))];
            return Ok((Running::AsUser(child, rx, None), outs));
        }
        let mut cmd = tokio::process::Command::new(&l.program);
        cmd.args(&l.args).current_dir(&l.cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        for (k, v) in &l.env {
            cmd.env(k, v);
        }
        // Its own group (a session on Unix, a Job Object on Windows): everything the
        // job starts stays in it, even after re-parenting, so it can all be stopped.
        crate::platform::ProcessGroup::prepare(&mut cmd);
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().with_context(|| format!("cannot start {}", l.program))?;
        let group = crate::platform::ProcessGroup::adopt(&child);
        let mut outs: Vec<Output> = vec![];
        if let Some(o) = child.stdout.take() {
            outs.push(("stdout", Box::new(o)));
        }
        if let Some(e) = child.stderr.take() {
            outs.push(("stderr", Box::new(e)));
        }
        Ok((Running::Normal(Box::new(child), group), outs))
    }

    fn pid(&self) -> u32 {
        match self {
            Running::Normal(_, g) => g.pid,
            #[cfg(windows)]
            Running::AsUser(c, _, _) => c.pid,
        }
    }

    /// Stop the process and everything it started.
    fn kill(&self) {
        match self {
            Running::Normal(_, g) => g.kill(),
            #[cfg(windows)]
            Running::AsUser(c, _, _) => c.kill(),
        }
    }

    /// The exit code once it ends (cancel-safe).
    async fn wait(&mut self) -> Option<i32> {
        match self {
            Running::Normal(c, _) => c.wait().await.ok().and_then(|s| s.code()),
            #[cfg(windows)]
            Running::AsUser(_, rx, done) => {
                if let Some(code) = done {
                    return *code;
                }
                let code = rx.await.ok().flatten();
                *done = Some(code);
                code
            }
        }
    }
}

/// Run a process, feeding each output line to `on_line`; returns how it ended.
async fn run_process(
    l: &Launch,
    stop: &mut watch::Receiver<Option<StopReason>>,
    max: Duration,
    pids: &JobPids,
    mut on_line: impl FnMut(&str, String),
    mut on_tick: impl FnMut(),
) -> Result<Exit> {
    let (mut proc, outs) = Running::start(l)?;
    let pid = proc.pid();
    if let Some(f) = &l.session_file {
        if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
            let _ = std::io::Write::write_all(&mut fh, format!("{pid}\n").as_bytes());
        }
    }
    pids.lock().unwrap_or_else(|p| p.into_inner()).insert(pid);
    let _guard = PidGuard(pids.clone(), pid);
    let (tx, mut rx) = mpsc::channel::<(&'static str, String)>(1024);
    for (name, pipe) in outs {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send((name, line)).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    let deadline = tokio::time::Instant::now() + max;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut outputs_open = true;
    let mut stop_open = true;
    let mut exited: Option<Option<i32>> = None;
    let mut drain_until = tokio::time::Instant::now();
    loop {
        if let Some(code) = exited {
            if !outputs_open || tokio::time::Instant::now() >= drain_until {
                // Main process is done; clean up anything it left running.
                proc.kill();
                return Ok(Exit::Code(code));
            }
        }
        tokio::select! {
            line = rx.recv(), if outputs_open => match line {
                Some((s, l)) => on_line(s, l),
                None => outputs_open = false,
            },
            _ = tick.tick() => on_tick(),
            changed = stop.changed(), if stop_open => {
                if changed.is_err() {
                    stop_open = false; // sender gone: nobody can stop us any more
                    continue;
                }
                let reason = stop.borrow().clone();
                if let Some(r) = reason {
                    proc.kill();
                    let _ = proc.wait().await;
                    return Ok(Exit::Stopped(r));
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                proc.kill();
                let _ = proc.wait().await;
                return Ok(Exit::TimedOut);
            }
            code = proc.wait(), if exited.is_none() => {
                exited = Some(code);
                drain_until = tokio::time::Instant::now() + DRAIN_AFTER_EXIT;
            }
        }
    }
}

/// Folders for one job: `ws` is the workspace the job sees and that gets
/// checkpointed; `meta` holds private state (login config, guard state, HOME)
/// that must never be uploaded or copied back to the requester.
pub struct JobDirs {
    pub root: PathBuf,
    pub ws: PathBuf,
    pub meta: PathBuf,
}

impl JobDirs {
    pub fn new(work_root: &Path, job: &str) -> Self {
        let root = work_root.join(job);
        Self { ws: root.join("ws"), meta: root.join("meta"), root }
    }

    /// Session ids of the job's processes (one per line).
    pub fn sessions_file(&self) -> PathBuf {
        self.meta.join("sessions")
    }
}

pub fn container_name(job: &str) -> String {
    format!("idlehands-{job}")
}

async fn prepare_workspace(ctx: &Ctx, a: &Assignment, dirs: &JobDirs) -> Result<()> {
    if dirs.root.exists() {
        let _ = std::fs::remove_dir_all(&dirs.root);
    }
    std::fs::create_dir_all(&dirs.meta)?;
    std::fs::create_dir_all(&dirs.ws)?;
    let dir = dirs.ws.as_path();
    match &a.spec.workspace {
        WorkspaceSource::Git { url, branch } => {
            let (url, branch, dir2, resume) = (url.clone(), branch.clone(), dir.to_path_buf(), a.resume_ref.clone());
            std::fs::remove_dir(dir).ok();
            tokio::task::spawn_blocking(move || -> Result<()> {
                workspace::clone(&url, branch.as_deref(), &dir2)?;
                if let Some(r) = resume.filter(|r| r.starts_with("refs/")) {
                    workspace::restore_checkpoint(&dir2, &r)?;
                }
                Ok(())
            })
            .await??;
        }
        // Snapshot and empty jobs: start from the files (or the last checkpoint
        // after a move), then track the folder so results contain what the job made.
        WorkspaceSource::Snapshot { .. } | WorkspaceSource::Empty => {
            let resume = a.resume_ref.as_deref().and_then(|r| r.strip_prefix("blob:"));
            let start = match (&a.spec.workspace, resume) {
                (_, Some(id)) => Some(id.to_string()),
                (WorkspaceSource::Snapshot { blob, .. }, None) => Some(blob.clone()),
                _ => None,
            };
            if let Some(id) = start {
                let bytes = ctx.client.get_blob(&id).await?;
                let d = dir.to_path_buf();
                tokio::task::spawn_blocking(move || workspace::extract(&bytes, &d)).await??;
            }
            let d = dir.to_path_buf();
            tokio::task::spawn_blocking(move || workspace::track(&d)).await??;
        }
    }
    #[cfg(unix)]
    if ctx.cfg.sharing.level == AccessLevel::L2 {
        // The hidden L2 user must be able to edit the job's files.
        let root = dirs.root.clone();
        tokio::task::spawn_blocking(move || std::process::Command::new("chmod").args(["-R", "a+rwX"]).arg(&root).status()).await??;
    }
    Ok(())
}

async fn wait_for_secrets(ctx: &Ctx, a: &Assignment, stop: &mut watch::Receiver<Option<StopReason>>) -> Result<BTreeMap<String, String>> {
    if a.spec.secret_names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let r: Result<Value> = ctx
        .client
        .post(&format!("/v1/jobs/{}/secret-request", a.job_id), &json!({ "epoch": a.epoch, "public_key": ctx.cfg.public_key }))
        .await;
    r.context("could not request secrets")?;
    let wait = std::env::var("IDLEHANDS_SECRET_WAIT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
    let deadline = Instant::now() + Duration::from_secs(wait);
    loop {
        if let Some(sealed) = ctx.secrets_in.lock().unwrap_or_else(|p| p.into_inner()).remove(&a.job_id) {
            return secrets::open(&sealed, &ctx.cfg.secret_key);
        }
        if stop.borrow().is_some() {
            bail!("stopped while waiting for secrets");
        }
        if Instant::now() > deadline {
            bail!("the requester's machine did not send the secrets within {wait}s (is their daemon running?)");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Checkpoint the job folder: a git ref for git jobs, a new snapshot blob otherwise.
async fn take_checkpoint(ctx: &Ctx, a: &Assignment, dir: &Path, n: u64) -> Option<String> {
    let d = dir.to_path_buf();
    let job = a.job_id.clone();
    match &a.spec.workspace {
        WorkspaceSource::Git { .. } => tokio::task::spawn_blocking(move || workspace::checkpoint(&d, &job, n, true)).await.ok()?.ok()?,
        WorkspaceSource::Snapshot { .. } | WorkspaceSource::Empty => {
            let collect = a.spec.collect.clone();
            let changed = tokio::task::spawn_blocking({
                let (d, job, collect) = (d.clone(), job.clone(), collect.clone());
                move || {
                    let tracked = workspace::checkpoint(&d, &job, n, false).ok().flatten().is_some();
                    // Asked-for build outputs are usually ignored by git: they count too.
                    tracked || !workspace::collect_matches(&d, &collect).is_empty()
                }
            })
            .await
            .ok()?;
            if !changed {
                return None;
            }
            let (bytes, skipped) = tokio::task::spawn_blocking(move || workspace::snapshot_with(&d, &collect)).await.ok()?.ok()?;
            if !skipped.is_empty() {
                let mb = workspace::MAX_FILE_BYTES / (1024 * 1024);
                ctx.emit(&a.job_id, a.epoch, EventKind::Progress { text: format!("left out of the results (over {mb} MB): {}", skipped.join(", ")) });
            }
            ctx.client.put_blob(bytes).await.ok().map(|id| format!("blob:{id}"))
        }
    }
}

/// Save a finished job's files (logs, outputs, changes) so the requester can get them.
async fn final_results(ctx: &Ctx, a: &Assignment, dir: &Path, text: &mut String) {
    if matches!(a.spec.workspace, WorkspaceSource::Git { .. }) {
        return;
    }
    if let Some(r) = take_checkpoint(ctx, a, dir, 999_999).await {
        let how = if matches!(a.spec.workspace, WorkspaceSource::Snapshot { .. }) { "apply them with `idlehands apply" } else { "save them with `idlehands results" };
        text.push_str(&format!("\n\nResult files saved ({how} {}`).", a.job_id));
        ctx.emit(&a.job_id, a.epoch, EventKind::Checkpoint { git_ref: Some(r), note: "final result".into() });
    }
}

/// Wait until every event of `job` reached the team server. Returns a stop
/// reason instead if the job was stopped or moved meanwhile.
async fn deliver_before_acting(ctx: &Ctx, job: &str, stop: &watch::Receiver<Option<StopReason>>) -> Option<StopReason> {
    loop {
        if flush(ctx).await.iter().any(|f| f == job) {
            return Some(StopReason::Revoked("the job moved to another machine".into()));
        }
        let pending = ctx.journal.lock().unwrap_or_else(|p| p.into_inner()).has_unsent(job).unwrap_or(true);
        if !pending {
            return None;
        }
        if let Some(r) = stop.borrow().clone() {
            return Some(r);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Read guard-hook findings appended to the job's events file since `pos`.
fn drain_guard_events(ctx: &Ctx, job: &str, epoch: u64, file: &Path, pos: &mut u64) {
    let Ok(all) = std::fs::read_to_string(file) else { return };
    let len = all.len() as u64;
    if len <= *pos {
        return;
    }
    // Only consume complete lines; a line being written is read next time.
    let chunk = &all[*pos as usize..];
    let complete = chunk.rfind('\n').map(|i| i + 1).unwrap_or(0);
    for l in chunk[..complete].lines() {
        if let Ok(kind) = serde_json::from_str::<EventKind>(l) {
            ctx.emit(job, epoch, kind);
        }
    }
    *pos += complete as u64;
}

fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max { s.to_string() } else { format!("…{}", s.chars().skip(n - max).collect::<String>()) }
}

pub async fn run_job(ctx: Ctx, a: Assignment, mut stop: watch::Receiver<Option<StopReason>>) {
    let (job, epoch) = (a.job_id.clone(), a.epoch);
    // Sleeping would stop the job and send it elsewhere to start over.
    let _awake = (ctx.cfg.sharing.keep_awake != crate::awake::KeepAwake::Off).then(crate::awake::hold);
    {
        let j = ctx.journal.lock().unwrap_or_else(|p| p.into_inner());
        let _ = j.lease_start(&job, epoch);
    }
    let outcome = match run_job_inner(&ctx, &a, &mut stop).await {
        // An error caused by being stopped (e.g. while waiting for secrets) is a stop, not a failure.
        Err(_) if stop.borrow().is_some() => Ok(stop.borrow().clone()),
        other => other,
    };
    match outcome {
        Ok(None) => {}
        Ok(Some(StopReason::Revoked(reason))) => {
            ctx.emit(&job, epoch, EventKind::Progress { text: format!("stopped: {reason}") });
        }
        Ok(Some(StopReason::Handoff(reason))) => {
            let note = ctx.journal.lock().unwrap_or_else(|p| p.into_inner()).last_note(&job).ok().flatten();
            // The checkpoint must reach the coordinator before the job is requeued.
            for _ in 0..20 {
                flush(&ctx).await;
                if !ctx.journal.lock().unwrap_or_else(|p| p.into_inner()).has_unsent(&job).unwrap_or(false) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let r: Result<Value> =
                ctx.client.post(&format!("/v1/jobs/{job}/release"), &json!({ "epoch": epoch, "reason": reason, "note": note })).await;
            if let Err(e) = r {
                tracing::warn!("release of {job} failed: {e} (the coordinator will requeue it when this lease expires)");
            }
        }
        Err(e) => {
            ctx.emit(&job, epoch, EventKind::Finished { ok: false, result: format!("worker error: {e:#}"), exit_code: None, cost_usd: None });
        }
    }
    flush(&ctx).await;
    {
        let j = ctx.journal.lock().unwrap_or_else(|p| p.into_inner());
        let _ = j.lease_end(&job);
    }
    // Anything the job started in the background (an emulator, a dev server,
    // a Gradle daemon) goes with it, even outside its process group.
    let (cfg, rt, j) = (ctx.cfg.clone(), ctx.runtime.clone(), job.clone());
    let dirs = JobDirs::new(&ctx.work_root, &job);
    let others_running = !ctx.job_pids.lock().unwrap_or_else(|p| p.into_inner()).is_empty();
    let _ = tokio::task::spawn_blocking(move || cleanup_job(&cfg, &rt, &j, &dirs, others_running)).await;
    // The workspace was checkpointed / reported; don't leave a teammate's code on this machine.
    let root = JobDirs::new(&ctx.work_root, &job).root;
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(root)).await;
}

async fn run_job_inner(ctx: &Ctx, a: &Assignment, stop: &mut watch::Receiver<Option<StopReason>>) -> Result<Option<StopReason>> {
    let (job, epoch) = (a.job_id.as_str(), a.epoch);
    let dirs = JobDirs::new(&ctx.work_root, job);
    let dir = dirs.ws.clone();
    let resumed = if a.resume_note.is_some() { " (resuming)" } else { "" };
    ctx.emit(job, epoch, EventKind::Progress { text: format!("preparing workspace on {}{resumed}", ctx.cfg.device_id) });
    prepare_workspace(ctx, a, &dirs).await.context("workspace setup failed")?;
    let delivered = wait_for_secrets(ctx, a, stop).await?;
    // Ports the requester reaches from their laptop, open while the job runs.
    let _ports = if a.spec.ports.is_empty() {
        None
    } else if ctx.cfg.sharing.level == AccessLevel::L1 {
        ctx.emit(job, epoch, EventKind::Progress { text: "port forwarding needs Safe or Full access on the lending machine; ports are not reachable".into() });
        None
    } else {
        Some(AbortOnDrop(tokio::spawn(crate::tunnel::serve_job_ports(ctx.client.clone(), job.to_string(), a.spec.ports.clone()))))
    };

    let ih = dirs.meta.join("ih");
    std::fs::create_dir_all(&ih)?;
    let events_file = ih.join("events.jsonl");
    let mut env: Vec<(String, String)> = vec![
        ("IDLEHANDS_HOME".into(), ih.display().to_string()),
        ("IDLEHANDS_EVENTS_FILE".into(), events_file.display().to_string()),
        ("IDLEHANDS_JOB_STATE".into(), ih.join("untrusted").display().to_string()),
        ("IDLEHANDS_JOB_ID".into(), job.to_string()),
        ("IDLEHANDS_WORKER".into(), ctx.cfg.device_id.clone()),
    ];
    if ctx.cfg.sharing.level != AccessLevel::L3 {
        if let Some(p) = ctx.proxy_port {
            let host = if ctx.cfg.sharing.level == AccessLevel::L1 { "host.docker.internal" } else { "127.0.0.1" };
            env.extend(proxy::proxy_env(p, host));
        }
    }
    let max = Duration::from_secs(60 * a.spec.max_minutes.min(ctx.cfg.sharing.max_job_minutes).max(1) as u64);
    // Get the project ready on this machine: dependencies the snapshot left out,
    // the project's tool versions, its devcontainer (L1), and warm caches.
    let level = ctx.cfg.sharing.level;
    let sub = match &a.spec.kind {
        JobKind::Command { command } => envsetup::split_cd(command).0,
        _ => None,
    };
    let run_dir = sub.map(|s| dir.join(s)).unwrap_or_else(|| dir.clone());
    let setup = envsetup::plan(&run_dir, &|p| sandbox::job_has(level, p), ctx.cfg.sharing.install_packages, level == AccessLevel::L1);
    for n in &setup.notes {
        ctx.emit(job, epoch, EventKind::Progress { text: n.clone() });
    }
    let mut mounts = vec![];
    if level != AccessLevel::L3 {
        // The owner's own caches serve L3; borrowed jobs get one set per requester.
        let cache = envsetup::cache_dir(&ctx.work_root, &a.requester);
        if std::fs::create_dir_all(&cache).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(ctx.work_root.join("cache"), std::fs::Permissions::from_mode(0o1777));
                let _ = std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o777));
            }
            if level == AccessLevel::L1 {
                mounts.push((cache, "/idlehands-cache".to_string()));
                env.extend(envsetup::cache_env(Path::new("/idlehands-cache")));
            } else {
                env.extend(envsetup::cache_env(&cache));
            }
        }
    }
    let opts = SandboxOpts {
        l2_user: ctx.cfg.sharing.l2_user.clone(),
        l1_runtime: ctx.runtime.clone(),
        l1_image: setup.image.clone().unwrap_or_else(|| ctx.cfg.sharing.l1_image.clone()),
        network: true,
        container_name: Some(container_name(job)),
        worker_label: Some(ctx.cfg.device_id.clone()),
        mounts,
        l2_password: if cfg!(windows) && level == AccessLevel::L2 { crate::winsafe::stored_password() } else { None },
    };

    match &a.spec.kind {
        JobKind::Command { command } => {
            for (k, v) in &delivered {
                env.push((k.clone(), v.clone()));
            }
            if let Verdict::Block(reason) = guard::check_command(command, false) {
                ctx.emit(job, epoch, EventKind::Flagged { command: command.clone(), reason: reason.clone() });
                ctx.emit(job, epoch, EventKind::Finished { ok: false, result: format!("blocked: {reason}"), exit_code: None, cost_usd: None });
                return Ok(None);
            }
            let once = guard::tag_command(command) == ToolTag::OnceOnly;
            if once {
                ctx.emit(job, epoch, EventKind::OnceOnlyIntent { action: command.clone() });
                // Declare, then act: a once-only command starts only after the team server
                // holds its intent. Otherwise a crash in the gap would let the job run again
                // elsewhere and the deploy/publish/push would happen twice.
                if let Some(r) = deliver_before_acting(ctx, job, stop).await {
                    return Ok(Some(r));
                }
            }
            ctx.emit(job, epoch, EventKind::Progress { text: format!("running: {command}") });
            let prepared = match envsetup::split_cd(command) {
                (Some(sub), rest) => format!("cd '{}' && {}", sub.replace('\'', r"'\''"), envsetup::wrap_command(&setup, rest)),
                (None, rest) => envsetup::wrap_command(&setup, rest),
            };
            let (sh, flag) = crate::platform::shell();
            let inner = Launch {
                program: sh,
                args: vec![flag.into(), prepared],
                env,
                cwd: dir.clone(),
                home: Some(dirs.meta.join("home")),
                inherit_env: false,
                session_file: Some(dirs.sessions_file()),
                run_as: None,
            };
            let launch = sandbox::wrap(ctx.cfg.sharing.level, inner, &opts);
            let all = Arc::new(Mutex::new(String::new()));
            let batch = Arc::new(Mutex::new(String::new()));
            let flush_batch = |b: &Arc<Mutex<String>>| {
                let data = std::mem::take(&mut *b.lock().unwrap_or_else(|p| p.into_inner()));
                if !data.is_empty() {
                    ctx.emit(job, epoch, EventKind::Output { stream: "out".into(), data });
                }
            };
            let exit = run_process(
                &launch,
                stop,
                max,
                &ctx.job_pids,
                |_, line| {
                    {
                        let mut a = all.lock().unwrap_or_else(|p| p.into_inner());
                        a.push_str(&line);
                        a.push('\n');
                        if a.len() > 200_000 {
                            *a = tail(&a, 100_000);
                        }
                    }
                    let full = {
                        let mut b = batch.lock().unwrap_or_else(|p| p.into_inner());
                        b.push_str(&line);
                        b.push('\n');
                        b.len() > 8_000
                    };
                    if full {
                        flush_batch(&batch);
                    }
                },
                || flush_batch(&batch),
            )
            .await?;
            flush_batch(&batch);
            let all = all.lock().unwrap_or_else(|p| p.into_inner()).clone();
            match exit {
                Exit::Code(code) => {
                    let ok = code == Some(0);
                    if once && ok {
                        ctx.emit(job, epoch, EventKind::OnceOnlyDone { action: command.clone() });
                    }
                    let mut text = tail(&all, 3000);
                    final_results(ctx, a, &dir, &mut text).await;
                    ctx.emit(job, epoch, EventKind::Finished { ok, result: text, exit_code: code, cost_usd: None });
                    Ok(None)
                }
                Exit::Stopped(r) => {
                    if matches!(r, StopReason::Handoff(_)) && !all.trim().is_empty() {
                        ctx.emit(job, epoch, EventKind::Progress { text: format!("stopped mid-run; last output:\n{}", tail(all.trim_end(), 400)) });
                    }
                    Ok(Some(r))
                }
                Exit::TimedOut => {
                    let mut text = format!("timed out after {} min\n{}", max.as_secs() / 60, tail(&all, 2000));
                    final_results(ctx, a, &dir, &mut text).await;
                    ctx.emit(job, epoch, EventKind::Finished { ok: false, result: text, exit_code: None, cost_usd: None });
                    Ok(None)
                }
            }
        }
        JobKind::Agent { cli, prompt } => {
            let login = executor::login_env(
                a.spec.login,
                &a.requester,
                &dirs.meta,
                &config::profiles_dir(),
                &config::read_env_file("org.env"),
                &delivered,
            )?;
            env.extend(login);
            for (k, v) in delivered.iter().filter(|(k, _)| !k.ends_with("_API_KEY")) {
                env.push((k.clone(), v.clone()));
            }
            let mut full = prompt.clone();
            if let Some(note) = &a.resume_note {
                full.push_str(&format!(
                    "\n\n---\nThis task was started on another machine and moved here. Progress so far:\n{note}\n\
                     The files in this folder already contain that work. Continue from there."
                ));
            }
            let settings = executor::guard_settings(&ctx.exe);
            let (program, args, mode) = executor::agent_command(cli, &full, &settings, &ctx.cfg.sharing.allowed_tools)?;
            if !setup.steps.is_empty() {
                let steps = envsetup::Plan { steps: setup.steps.clone(), ..Default::default() };
                let (sh, flag) = crate::platform::shell();
                let prep = Launch {
                    program: sh,
                    args: vec![flag.into(), envsetup::wrap_command(&steps, "true")],
                    env: env.clone(),
                    cwd: dir.clone(),
                    home: Some(dirs.meta.join("home")),
                    inherit_env: false,
                    session_file: Some(dirs.sessions_file()),
                    run_as: None,
                };
                let prep = sandbox::wrap(level, prep, &opts);
                let exit = run_process(&prep, stop, Duration::from_secs(1800), &ctx.job_pids, |_, line| {
                    ctx.emit(job, epoch, EventKind::Output { stream: "out".into(), data: format!("{line}\n") })
                }, || {})
                .await?;
                match exit {
                    Exit::Code(Some(0)) => {}
                    Exit::Stopped(r) => return Ok(Some(r)),
                    _ => ctx.emit(job, epoch, EventKind::Progress { text: "project setup failed; the agent starts anyway and can fix it".into() }),
                }
            }
            // The agent starts inside the project's tool environment, so its commands get the right versions.
            let (program, args) = match &setup.wrap {
                Some(w) => envsetup::wrap_launch(w, &program, &args),
                None => (program, args),
            };
            let inner = Launch { program, args, env, cwd: dir.clone(), home: Some(dirs.meta.join("home")), inherit_env: false, session_file: Some(dirs.sessions_file()), run_as: None };
            let launch = sandbox::wrap(ctx.cfg.sharing.level, inner, &opts);

            let mut result: Option<(String, Option<f64>, bool)> = None;
            let mut text_out = String::new();
            let mut tool_calls = 0u64;
            let mut events_pos = 0u64;
            let started = Instant::now();
            let mut last_cp = Instant::now();
            let cp_counter = Arc::new(AtomicU64::new(epoch * 1000));
            let cp_lock = Arc::new(tokio::sync::Mutex::new(()));
            let exit = run_process(
                &launch,
                stop,
                max,
                &ctx.job_pids,
                |_, line| match mode {
                    OutputMode::ClaudeStream => {
                        for ev in executor::parse_claude_line(&line) {
                            match ev {
                                AgentEvent::Tool { name, detail, command } => {
                                    tool_calls += 1;
                                    let tag = guard::tag_tool(&name, command.as_deref());
                                    ctx.emit(job, epoch, EventKind::ToolCall { name, detail, tag });
                                }
                                AgentEvent::Text(t) => {
                                    ctx.emit(job, epoch, EventKind::Progress { text: tail(&t, 600) });
                                }
                                AgentEvent::Result { text, cost_usd, is_error } => result = Some((text, cost_usd, is_error)),
                            }
                        }
                    }
                    OutputMode::Text => {
                        text_out.push_str(&line);
                        text_out.push('\n');
                    }
                },
                || {
                    // Guard-hook findings from inside the agent.
                    drain_guard_events(ctx, job, epoch, &events_file, &mut events_pos);
                    if last_cp.elapsed() > Duration::from_secs(CHECKPOINT_EVERY_SECS) {
                        last_cp = Instant::now();
                        let (c, a2, d) = (ctx.clone(), a.clone(), dir.clone());
                        let (counter, lock) = (cp_counter.clone(), cp_lock.clone());
                        tokio::spawn(async move {
                            let _g = lock.lock().await;
                            let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            if let Some(r) = take_checkpoint(&c, &a2, &d, n).await {
                                let note = c.journal.lock().unwrap_or_else(|p| p.into_inner()).last_note(&a2.job_id).ok().flatten().unwrap_or_default();
                                c.emit(&a2.job_id, a2.epoch, EventKind::Checkpoint { git_ref: Some(r), note });
                            }
                        });
                    }
                },
            )
            .await;
            let exit = exit?;
            // Findings written just before the agent exited.
            drain_guard_events(ctx, job, epoch, &events_file, &mut events_pos);
            let _g = cp_lock.lock().await;
            match exit {
                Exit::Stopped(StopReason::Handoff(r)) => {
                    let n = cp_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let cp = take_checkpoint(ctx, a, &dir, n).await;
                    let note = format!(
                        "{} tool calls over {} min on {}. {}",
                        tool_calls,
                        started.elapsed().as_secs() / 60,
                        ctx.cfg.device_id,
                        ctx.journal.lock().unwrap_or_else(|p| p.into_inner()).last_note(job).ok().flatten().unwrap_or_default()
                    );
                    ctx.emit(job, epoch, EventKind::Checkpoint { git_ref: cp, note });
                    Ok(Some(StopReason::Handoff(r)))
                }
                Exit::Stopped(r) => Ok(Some(r)),
                Exit::TimedOut => {
                    let mut text = format!("timed out after {} min", max.as_secs() / 60);
                    final_results(ctx, a, &dir, &mut text).await;
                    ctx.emit(job, epoch, EventKind::Finished { ok: false, result: text, exit_code: None, cost_usd: None });
                    Ok(None)
                }
                Exit::Code(code) => {
                    let (mut text, cost, is_error) = result.unwrap_or_else(|| (tail(&text_out, 4000), None, code != Some(0)));
                    let ok = !is_error && code == Some(0);
                    if ok && matches!(a.spec.workspace, WorkspaceSource::Git { .. }) {
                        let d = dir.clone();
                        let msg = format!("{job}: {}\n\nDelegated by {}, run on {} via Idlehands.", tail(prompt, 60), a.requester, ctx.cfg.device_id);
                        let j = job.to_string();
                        match tokio::task::spawn_blocking(move || workspace::push_result_branch(&d, &j, &msg)).await? {
                            Ok(Some(b)) => text.push_str(&format!("\n\nPushed branch: {b}")),
                            Ok(None) => {}
                            Err(e) => text.push_str(&format!("\n\n(push failed: {e})")),
                        }
                    } else {
                        // Failed runs too: their logs are what the requester needs.
                        final_results(ctx, a, &dir, &mut text).await;
                    }
                    ctx.emit(job, epoch, EventKind::Finished { ok, result: text, exit_code: code, cost_usd: cost });
                    Ok(None)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn once_only_never_starts_while_the_team_server_cannot_hear_about_it() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let ctx = Ctx {
                cfg: test_cfg(),
                // Nothing listens on port 1: every delivery fails.
                client: Client::with_timeout("http://127.0.0.1:1", Some("t"), Duration::from_millis(300)),
                journal: Arc::new(Mutex::new(Journal::open_in_memory().unwrap())),
                secrets_in: Default::default(),
                proxy_port: None,
                exe: PathBuf::from("idlehands"),
                work_root: std::env::temp_dir(),
                runtime: None,
                job_pids: Default::default(),
            };
            ctx.emit("job-1", 1, EventKind::OnceOnlyIntent { action: "npm publish".into() });
            let (tx, rx) = watch::channel(None);
            let started = Instant::now();
            let waiter = deliver_before_acting(&ctx, "job-1", &rx);
            tokio::pin!(waiter);
            // Still waiting after 2.5 s: the command has not been allowed to start.
            assert!(tokio::time::timeout(Duration::from_millis(2500), &mut waiter).await.is_err());
            tx.send(Some(StopReason::Revoked("cancelled".into()))).unwrap();
            let r = tokio::time::timeout(Duration::from_secs(5), waiter).await.expect("stops when cancelled");
            assert!(matches!(r, Some(StopReason::Revoked(_))));
            assert!(started.elapsed() >= Duration::from_millis(2500));
        });
    }


    #[test]
    fn reads_each_cli_login_state() {
        let ok = |t: &str| Some((true, t.to_string()));
        assert!(logged_in("claude", ok(r#"{ "loggedIn": true, "authMethod": "claude.ai" }"#).as_ref(), false));
        assert!(!logged_in("claude", ok(r#"{ "loggedIn": false }"#).as_ref(), false));
        assert!(!logged_in("claude", ok("not json").as_ref(), false));
        assert!(!logged_in("claude", None, false), "a hanging probe means unknown, shown as not signed in");
        assert!(logged_in("cursor-agent", ok("\u{1b}[32m✓ Logged in as someone\u{1b}[0m").as_ref(), false));
        assert!(!logged_in("cursor-agent", ok("Not logged in").as_ref(), false));
        assert!(logged_in("codex", ok("Logged in using ChatGPT").as_ref(), false));
        assert!(!logged_in("codex", Some((false, "Not logged in".into())).as_ref(), false));
        assert!(logged_in("gemini", None, true));
        assert!(!logged_in("gemini", None, false));
    }


    #[cfg(unix)]
    #[test]
    fn never_kills_everything_when_the_l2_user_is_really_us() {
        // A sudo that runs commands as ourselves (like the test mock) must not
        // turn "stop every process of the hidden user" into "stop all of mine".
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("sudo");
        std::fs::write(&fake, "#!/bin/sh\nshift 4; exec \"$@\"\n").unwrap();
        std::os::unix::fs::PermissionsExt::set_mode(&mut std::fs::metadata(&fake).unwrap().permissions(), 0o755);
        std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let mut cfg = test_cfg();
        cfg.sharing.level = AccessLevel::L2;
        let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default());
        // as_job_user resolves `sudo` through PATH; run the check in a child with our PATH.
        let out = std::process::Command::new("sh").args(["-c", "sudo -n -u idlehands -- /usr/bin/id -u"]).env("PATH", &path).output().unwrap();
        let uid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        assert_eq!(uid, unsafe { libc::getuid() }, "the fake sudo really runs as us");
        // With PATH pointing at the fake sudo for this process:
        let old = std::env::var("PATH").unwrap_or_default();
        // SAFETY: tests in this module do not read PATH concurrently except through this guard.
        unsafe { std::env::set_var("PATH", &path) };
        let separate = l2_is_separate_user(&cfg);
        unsafe { std::env::set_var("PATH", old) };
        assert!(!separate, "kill -1 is refused when the L2 user is ourselves");
    }


    fn test_cfg() -> Config {
        Config {
            server: "http://x".into(),
            device_id: "d".into(),
            user: "u".into(),
            token: "t".into(),
            secret_key: "s".into(),
            public_key: "p".into(),
            sharing: crate::config::Sharing { level: AccessLevel::L3, ..Default::default() },
            auto_offload: true,
            default_login: idlehands_proto::LoginMode::ByoApiKey,
            team_id: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn finds_marked_pids_by_exact_token() {
        let ps = "  101 sleep 60 PATH=/bin IDLEHANDS_JOB_ID=job-abc HOME=/x\n  102 sleep 60 IDLEHANDS_JOB_ID=job-abcd\n  103 vim notes IDLEHANDS_JOB_ID=job-abc\n bad line\n";
        assert_eq!(pids_with_marker(ps, "IDLEHANDS_JOB_ID=job-abc"), vec![101, 103]);
        assert!(pids_with_marker("", "IDLEHANDS_JOB_ID=job-abc").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn processes_a_job_left_behind_are_stopped_by_session() {
        use std::os::unix::process::CommandExt;
        let cfg = test_cfg();
        // A job (own session) starts a background program in yet another
        // process group, ignoring hangups, then exits: like an agent starting an emulator.
        let mut job = std::process::Command::new("/bin/sh");
        job.args(["-c", "(trap '' HUP; exec sleep 120) & sleep 0.3; exit 0"]);
        unsafe {
            job.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut child = job.spawn().unwrap();
        let sid = child.id();
        child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let left = session_members(&[sid]);
        assert_eq!(left.len(), 1, "the background sleep outlived the job: {left:?}");
        assert_eq!(kill_sessions(&cfg, &[sid]), 1);
        assert!(session_members(&[sid]).is_empty(), "nothing of the job is left");
        assert_eq!(kill_sessions(&cfg, &[]), 0);
    }

    #[cfg(target_os = "linux")]
    #[cfg(unix)]
    #[test]
    fn processes_that_left_the_session_are_found_by_job_marker() {
        let cfg = test_cfg();
        let marker = format!("IDLEHANDS_JOB_ID=job-m{}", std::process::id());
        let mut c = std::process::Command::new("setsid");
        c.args(["sleep", "120"]).env("IDLEHANDS_JOB_ID", marker.trim_start_matches("IDLEHANDS_JOB_ID="));
        let mut child = c.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(kill_marked(&cfg, &marker), 1);
        let _ = child.wait();
        assert!(marked_pids(&cfg, &marker).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn job_processes_do_not_inherit_the_daemon_lock() {
        // If a job outlived a crashed daemon and held its lock, the daemon could not restart.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("daemon.lock");
        let lock = lock_file(&p).unwrap();
        let mut std_child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (_tx, mut rx) = watch::channel(None);
        let l = Launch { session_file: None, ..launch("sleep 5 & sleep 0.2; exit 0") };
        let pids: JobPids = Default::default();
        rt.block_on(run_process(&l, &mut rx, Duration::from_secs(10), &pids, |_, _| {}, || {})).unwrap();
        drop(lock);
        assert!(lock_file(&p).is_ok(), "children spawned while the lock was held do not keep it");
        let _ = std_child.kill();
        let _ = std_child.wait();
    }

    #[cfg(unix)]
    #[test]
    fn only_one_daemon_can_hold_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("daemon.lock");
        let first = lock_file(&p).unwrap();
        let err = lock_file(&p).err().expect("second daemon refused");
        assert!(err.to_string().contains("already running"));
        drop(first);
        assert!(lock_file(&p).is_ok(), "lock is released when the daemon stops");
    }

    use super::*;

    #[cfg(unix)]
    fn launch(cmd: &str) -> Launch {
        Launch { program: "/bin/sh".into(), args: vec!["-c".into(), cmd.into()], env: vec![("X".into(), "42".into())], cwd: std::env::temp_dir(), home: None, inherit_env: true, session_file: None, run_as: None }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_process_streams_lines_and_exit_code() {
        let (_tx, mut rx) = watch::channel(None);
        let mut lines = vec![];
        let exit = run_process(&launch("echo a; echo $X; echo err >&2; exit 3"), &mut rx, Duration::from_secs(10), &pids(), |s, l| lines.push((s.to_string(), l)), || {})
            .await
            .unwrap();
        assert!(matches!(exit, Exit::Code(Some(3))));
        assert!(lines.contains(&("stdout".to_string(), "a".to_string())));
        assert!(lines.contains(&("stdout".to_string(), "42".to_string())));
        assert!(lines.contains(&("stderr".to_string(), "err".to_string())));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_process_stops_on_signal_and_kills_children() {
        let (tx, mut rx) = watch::channel(None);
        let marker = std::env::temp_dir().join(format!("ih-kill-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let cmd = format!("(sleep 3; touch {}) & sleep 30", marker.display());
        let t = tokio::spawn(async move { run_process(&launch(&cmd), &mut rx, Duration::from_secs(60), &pids(), |_, _| {}, || {}).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        tx.send(Some(StopReason::Handoff("owner back".into()))).unwrap();
        let exit = t.await.unwrap().unwrap();
        assert!(matches!(exit, Exit::Stopped(StopReason::Handoff(_))));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!marker.exists(), "background child was killed with the process group");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_process_times_out() {
        let (_tx, mut rx) = watch::channel(None);
        let exit = run_process(&launch("sleep 30"), &mut rx, Duration::from_millis(300), &pids(), |_, _| {}, || {}).await.unwrap();
        assert!(matches!(exit, Exit::TimedOut));
    }

    fn pids() -> JobPids {
        Arc::new(Mutex::new(Default::default()))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_process_does_not_keep_the_job_alive() {
        let (_tx, mut rx) = watch::channel(None);
        let started = Instant::now();
        let mut lines = vec![];
        let exit = run_process(&launch("sleep 30 & echo started; exit 0"), &mut rx, Duration::from_secs(60), &pids(), |_, l| lines.push(l), || {})
            .await
            .unwrap();
        assert!(matches!(exit, Exit::Code(Some(0))));
        assert!(started.elapsed() < Duration::from_secs(6), "finished in {:?}", started.elapsed());
        assert_eq!(lines, vec!["started".to_string()]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_stop_channel_does_not_spin() {
        let (tx, mut rx) = watch::channel(None);
        drop(tx);
        let exit = run_process(&launch("sleep 1; echo ok"), &mut rx, Duration::from_secs(10), &pids(), |_, _| {}, || {}).await.unwrap();
        assert!(matches!(exit, Exit::Code(Some(0))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn job_pids_tracked_while_running() {
        let (_tx, mut rx) = watch::channel(None);
        let p = pids();
        let p2 = p.clone();
        let t = tokio::spawn(async move { run_process(&launch("sleep 1"), &mut rx, Duration::from_secs(10), &p2, |_, _| {}, || {}).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(p.lock().unwrap().len(), 1);
        t.await.unwrap().unwrap();
        assert!(p.lock().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn job_dirs_keep_private_state_outside_the_workspace() {
        let d = JobDirs::new(Path::new("/w"), "job-1");
        assert_eq!(d.ws, PathBuf::from("/w/job-1/ws"));
        assert_eq!(d.meta, PathBuf::from("/w/job-1/meta"));
        assert!(!d.meta.starts_with(&d.ws));
    }

    #[test]
    fn guard_events_read_complete_lines_only() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = test_ctx(dir.path());
        let f = dir.path().join("events.jsonl");
        let ev = serde_json::to_string(&EventKind::Flagged { command: "x".into(), reason: "y".into() }).unwrap();
        std::fs::write(&f, format!("{ev}\n{}", &ev[..10])).unwrap();
        let mut pos = 0;
        drain_guard_events(&ctx, "job-1", 1, &f, &mut pos);
        assert_eq!(pos as usize, ev.len() + 1, "partial second line left for later");
        std::fs::write(&f, format!("{ev}\n{ev}\n")).unwrap();
        drain_guard_events(&ctx, "job-1", 1, &f, &mut pos);
        let unsent = ctx.journal.lock().unwrap().unsent(10).unwrap();
        assert_eq!(unsent[0].2.len(), 2, "each finding journaled exactly once");
    }

    fn test_ctx(dir: &Path) -> Ctx {
        let cfg: Config = serde_json::from_str(
            r#"{"server":"http://127.0.0.1:9","device_id":"d","user":"u","token":"t","secret_key":"s","public_key":"p"}"#,
        )
        .unwrap();
        Ctx {
            client: Client::new(&cfg.server, Some(&cfg.token)),
            cfg,
            journal: Arc::new(Mutex::new(Journal::open_in_memory().unwrap())),
            secrets_in: Arc::new(Mutex::new(HashMap::new())),
            proxy_port: None,
            exe: PathBuf::from("/bin/true"),
            work_root: dir.to_path_buf(),
            runtime: None,
            job_pids: pids(),
        }
    }

    #[test]
    fn tail_keeps_the_end() {
        assert_eq!(tail("abcdef", 3), "…def");
        assert_eq!(tail("ab", 3), "ab");
    }

    #[cfg(unix)]
    #[test]
    fn level_readiness() {
        let mut cfg: Config = serde_json::from_str(
            r#"{"server":"http://x","device_id":"d","user":"u","token":"t","secret_key":"s","public_key":"p"}"#,
        )
        .unwrap();
        cfg.sharing.level = AccessLevel::L3;
        assert!(level_ready(&cfg, &None).is_ok());
        cfg.sharing.level = AccessLevel::L1;
        assert!(level_ready(&cfg, &None).is_err());
        assert!(level_ready(&cfg, &Some("docker".into())).is_ok());
        cfg.sharing.level = AccessLevel::L2;
        cfg.sharing.l2_user = "no-such-user-idlehands-test".into();
        assert!(level_ready(&cfg, &None).unwrap_err().contains("setup-l2"));
    }
}
