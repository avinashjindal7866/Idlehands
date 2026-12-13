//! The daemon loop: heartbeat → run assigned jobs → journal every step →
//! flush to the coordinator → hand off when the owner needs the machine.

use crate::capacity::{self, Policy};
use crate::client::{Client, status_of};
use crate::config::{self, Config};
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
        if cfg!(target_os = "macos") { PathBuf::from("/Users/Shared/idlehands") } else { PathBuf::from("/var/lib/idlehands") }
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
            let version = std::process::Command::new(c)
                .arg("--version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().lines().next().unwrap_or("").to_string());
            CliInfo { name: c.to_string(), logged_in: version.is_some(), version }
        })
        .collect()
}

pub fn build_manifest(cfg: &Config, clis: &[CliInfo]) -> Manifest {
    let profiles = std::fs::read_dir(config::profiles_dir())
        .map(|rd| rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    Manifest {
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        level: cfg.sharing.level,
        apps: cfg.sharing.apps.clone(),
        clis: clis.to_vec(),
        install_packages: cfg.sharing.install_packages,
        warm_repos: cfg.sharing.warm_repos.clone(),
        org_key: !config::read_env_file("org.env").is_empty(),
        requester_profiles: profiles,
        host_account: cfg.sharing.host_account.clone(),
    }
}

/// Is the configured access level actually usable on this machine?
pub fn level_ready(cfg: &Config, runtime: &Option<String>) -> Result<(), String> {
    match cfg.sharing.level {
        AccessLevel::L3 => Ok(()),
        AccessLevel::L2 if sandbox::l2_user_exists(&cfg.sharing.l2_user) => Ok(()),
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
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a file descriptor we own; released when the File is dropped.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            anyhow::bail!("Idlehands is already running on this machine (the app or `idlehands daemon`). Quit the other one first.");
        }
    }
    Ok(DaemonLock(f))
}

pub async fn run(cfg: Config) -> Result<()> {
    let _lock = lock_daemon()?;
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

    // No job is running yet, so any job folder left here is debris from a crash.
    if let Ok(rd) = std::fs::read_dir(&ctx.work_root) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("job-") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }

    let mut sampler = Sampler::new();
    let mut history: Vec<Telemetry> = Vec::new();
    let mut jobs: HashMap<String, RunningJob> = HashMap::new();
    let mut clis = detect_clis();
    let mut clis_at = Instant::now();
    let mut warned_level = false;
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
        let req = HeartbeatRequest { telemetry: t, manifest: Some(build_manifest(&cfg, &clis)), available, running };

        match client.post::<_, HeartbeatResponse>("/v1/heartbeat", &req).await {
            Ok(resp) => {
                for r in resp.revoke {
                    if let Some(j) = jobs.get(&r.job_id) {
                        tracing::info!("lease {} revoked: {}", r.job_id, r.reason);
                        let _ = j.stop.send(Some(StopReason::Revoked(r.reason)));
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
            Err(e) => tracing::debug!("heartbeat failed: {e}"),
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

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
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
fn kill_group(pid: u32) {
    let kill = move |sig: &str| {
        let _ = std::process::Command::new("kill")
            .args([sig, &format!("-{pid}")])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    };
    kill("-TERM");
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        kill("-KILL");
    });
}

enum Exit {
    Code(Option<i32>),
    Stopped(StopReason),
    TimedOut,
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

/// Run a process, feeding each output line to `on_line`; returns how it ended.
async fn run_process(
    l: &Launch,
    stop: &mut watch::Receiver<Option<StopReason>>,
    max: Duration,
    pids: &JobPids,
    mut on_line: impl FnMut(&str, String),
    mut on_tick: impl FnMut(),
) -> Result<Exit> {
    let mut cmd = tokio::process::Command::new(&l.program);
    cmd.args(&l.args).current_dir(&l.cwd).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    for (k, v) in &l.env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().with_context(|| format!("cannot start {}", l.program))?;
    let pid = child.id().unwrap_or(0);
    pids.lock().unwrap_or_else(|p| p.into_inner()).insert(pid);
    let _guard = PidGuard(pids.clone(), pid);
    let (tx, mut rx) = mpsc::channel::<(&'static str, String)>(1024);
    for (name, pipe) in [("stdout", child.stdout.take().map(|o| Box::new(o) as Box<dyn tokio::io::AsyncRead + Unpin + Send>)),
                         ("stderr", child.stderr.take().map(|e| Box::new(e) as Box<dyn tokio::io::AsyncRead + Unpin + Send>))] {
        if let Some(pipe) = pipe {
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
                kill_group(pid);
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
                    kill_group(pid);
                    let _ = child.wait().await;
                    return Ok(Exit::Stopped(r));
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                kill_group(pid);
                let _ = child.wait().await;
                return Ok(Exit::TimedOut);
            }
            status = child.wait(), if exited.is_none() => {
                exited = Some(status?.code());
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
}

async fn prepare_workspace(ctx: &Ctx, a: &Assignment, dirs: &JobDirs) -> Result<()> {
    if dirs.root.exists() {
        let _ = std::fs::remove_dir_all(&dirs.root);
    }
    std::fs::create_dir_all(&dirs.meta)?;
    std::fs::create_dir_all(&dirs.ws)?;
    let dir = dirs.ws.as_path();
    match &a.spec.workspace {
        WorkspaceSource::Empty => {}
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
        WorkspaceSource::Snapshot { blob, .. } => {
            let id = a.resume_ref.as_deref().and_then(|r| r.strip_prefix("blob:")).unwrap_or(blob);
            let bytes = ctx.client.get_blob(id).await?;
            let d = dir.to_path_buf();
            tokio::task::spawn_blocking(move || workspace::extract(&bytes, &d)).await??;
            // Snapshots carry no .git; make one so checkpoints and diffs work.
            let d = dir.to_path_buf();
            tokio::task::spawn_blocking(move || {
                let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&d).args(args).output();
                let _ = git(&["init", "-q"]);
                let _ = git(&["add", "-A"]);
                let _ = git(&["-c", "user.email=idlehands@localhost", "-c", "user.name=idlehands", "commit", "-qm", "snapshot"]);
            })
            .await?;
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
        WorkspaceSource::Snapshot { .. } => {
            let changed = tokio::task::spawn_blocking({
                let d = d.clone();
                let job = job.clone();
                move || workspace::checkpoint(&d, &job, n, false)
            })
            .await
            .ok()?
            .ok()?;
            changed?;
            let bytes = tokio::task::spawn_blocking(move || workspace::snapshot(&d)).await.ok()?.ok()?;
            ctx.client.put_blob(bytes).await.ok().map(|id| format!("blob:{id}"))
        }
        WorkspaceSource::Empty => None,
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

    let ih = dirs.meta.join("ih");
    std::fs::create_dir_all(&ih)?;
    let events_file = ih.join("events.jsonl");
    let mut env: Vec<(String, String)> = vec![
        ("IDLEHANDS_HOME".into(), ih.display().to_string()),
        ("IDLEHANDS_EVENTS_FILE".into(), events_file.display().to_string()),
        ("IDLEHANDS_JOB_STATE".into(), ih.join("untrusted").display().to_string()),
        ("IDLEHANDS_JOB_ID".into(), job.to_string()),
    ];
    if ctx.cfg.sharing.level != AccessLevel::L3 {
        if let Some(p) = ctx.proxy_port {
            let host = if ctx.cfg.sharing.level == AccessLevel::L1 { "host.docker.internal" } else { "127.0.0.1" };
            env.extend(proxy::proxy_env(p, host));
        }
    }
    let max = Duration::from_secs(60 * a.spec.max_minutes.min(ctx.cfg.sharing.max_job_minutes).max(1) as u64);
    let opts = SandboxOpts {
        l2_user: ctx.cfg.sharing.l2_user.clone(),
        l1_runtime: ctx.runtime.clone(),
        l1_image: ctx.cfg.sharing.l1_image.clone(),
        network: true,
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
            }
            ctx.emit(job, epoch, EventKind::Progress { text: format!("running: {command}") });
            let inner = Launch { program: "/bin/sh".into(), args: vec!["-c".into(), command.clone()], env, cwd: dir.clone(), home: Some(dirs.meta.join("home")), inherit_env: false };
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
                    ctx.emit(job, epoch, EventKind::Finished { ok, result: tail(&all, 3000), exit_code: code, cost_usd: None });
                    Ok(None)
                }
                Exit::Stopped(r) => {
                    if matches!(r, StopReason::Handoff(_)) && !all.trim().is_empty() {
                        ctx.emit(job, epoch, EventKind::Progress { text: format!("stopped mid-run; last output:\n{}", tail(all.trim_end(), 400)) });
                    }
                    Ok(Some(r))
                }
                Exit::TimedOut => {
                    ctx.emit(job, epoch, EventKind::Finished { ok: false, result: format!("timed out after {} min\n{}", max.as_secs() / 60, tail(&all, 2000)), exit_code: None, cost_usd: None });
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
            let inner = Launch { program, args, env, cwd: dir.clone(), home: Some(dirs.meta.join("home")), inherit_env: false };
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
                    ctx.emit(job, epoch, EventKind::Finished { ok: false, result: format!("timed out after {} min", max.as_secs() / 60), exit_code: None, cost_usd: None });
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
                    } else if ok && matches!(a.spec.workspace, WorkspaceSource::Snapshot { .. }) {
                        if let Some(r) = take_checkpoint(ctx, a, &dir, 999_999).await {
                            text.push_str(&format!("\n\nChanged files saved as {r} (apply with `idlehands apply {job}`)"));
                            ctx.emit(job, epoch, EventKind::Checkpoint { git_ref: Some(r), note: "final result".into() });
                        }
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

    fn launch(cmd: &str) -> Launch {
        Launch { program: "/bin/sh".into(), args: vec!["-c".into(), cmd.into()], env: vec![("X".into(), "42".into())], cwd: std::env::temp_dir(), home: None, inherit_env: true }
    }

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

    #[tokio::test]
    async fn run_process_times_out() {
        let (_tx, mut rx) = watch::channel(None);
        let exit = run_process(&launch("sleep 30"), &mut rx, Duration::from_millis(300), &pids(), |_, _| {}, || {}).await.unwrap();
        assert!(matches!(exit, Exit::TimedOut));
    }

    fn pids() -> JobPids {
        Arc::new(Mutex::new(Default::default()))
    }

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

    #[tokio::test]
    async fn closed_stop_channel_does_not_spin() {
        let (tx, mut rx) = watch::channel(None);
        drop(tx);
        let exit = run_process(&launch("sleep 1; echo ok"), &mut rx, Duration::from_secs(10), &pids(), |_, _| {}, || {}).await.unwrap();
        assert!(matches!(exit, Exit::Code(Some(0))));
    }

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
