use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use crate::client::Client;
use crate::config::{self, Config};
use crate::submit::{self, AgentJob, CommandJob};
use crate::{capacity, hook, mcp, sandbox, setup, telemetry, tunnel, worker, workspace};
use idlehands_proto::{AccessLevel, InboxMessage, Priority};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "idlehands", version, about = "Borrow your team's idle machines for your AI agents")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Connect this machine to a coordinator with a one-time code.
    Pair {
        server: String,
        code: String,
        #[arg(long)]
        name: Option<String>,
        /// Access level jobs get here: L1 (container), L2 (separate user), L3 (as you).
        #[arg(long, default_value = "L2")]
        level: String,
    },
    /// Run the background daemon (lends this machine, runs jobs, reports results).
    Daemon {
        /// Take PATH and other settings from the login shell (for launchd/systemd, which start with almost none).
        #[arg(long)]
        login_env: bool,
    },
    /// Run a heavy command on a free teammate machine; output streams back.
    Run {
        #[arg(long, default_value_t = 3600)]
        wait_secs: u64,
        #[arg(long)]
        machine: Option<String>,
        #[arg(long = "secret")]
        secrets: Vec<String>,
        /// Also bring back these files (globs inside the project), e.g. 'app/build/outputs/**/*.apk'.
        #[arg(long = "get")]
        get: Vec<String>,
        /// Send no files (the code is already on that machine); pair with --machine.
        #[arg(long)]
        no_files: bool,
        /// Reach a port the command serves from this laptop: 3000, or LOCAL:REMOTE like 8080:3000.
        #[arg(long = "port")]
        port: Vec<String>,
        /// Only run where this is installed, e.g. android-emulator, xcode, docker (see `idlehands doctor`).
        #[arg(long = "app")]
        apps: Vec<String>,
        /// The command (put it after --).
        #[arg(trailing_var_arg = true, required = true)]
        command: Vec<String>,
    },
    /// Hand a whole task to an agent on a free machine.
    Delegate {
        prompt: String,
        #[arg(long, default_value = "claude")]
        cli: String,
        #[arg(long)]
        login: Option<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        /// Don't send the current working tree.
        #[arg(long)]
        no_tree: bool,
        #[arg(long = "app")]
        apps: Vec<String>,
        #[arg(long = "secret")]
        secrets: Vec<String>,
        #[arg(long)]
        machine: Option<String>,
        #[arg(long, default_value = "normal")]
        priority: String,
        /// Also bring back these files (globs inside the project).
        #[arg(long = "get")]
        get: Vec<String>,
        #[arg(long)]
        follow: bool,
    },
    /// Your recent jobs.
    Jobs,
    /// One job's status and result.
    Job { id: String },
    /// A job's steps and output.
    Logs {
        id: String,
        #[arg(long, short)]
        follow: bool,
    },
    Cancel { id: String },
    /// Move a teammate's job off this machine (it continues elsewhere with its progress).
    Evict { id: String },
    /// Answer a job paused before an interrupted once-only action.
    Confirm {
        id: String,
        #[arg(long, conflicts_with = "cancel")]
        proceed: bool,
        #[arg(long)]
        cancel: bool,
    },
    /// Copy a finished snapshot job's changed files into the current repo.
    Apply { id: String },
    /// Save a job's result files (logs, outputs, --get files) into a folder.
    Results {
        id: String,
        /// Where to put them (default: ./<job>-results).
        #[arg(long)]
        to: Option<PathBuf>,
    },
    /// Teams announced on this network (to join without typing an address).
    Discover,
    /// Run the daemon as a login service (macOS LaunchAgent, Linux systemd --user).
    Service {
        /// install, uninstall or status
        action: String,
    },
    /// Team machines and their load.
    Machines,
    /// Open the team's read-only web dashboard in a browser (link valid 12 hours).
    Dashboard {
        /// Only print the link.
        #[arg(long)]
        print: bool,
    },
    /// Team audit log (admins): joins, invites, secrets sent, jobs moved, cancels.
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Jobs and cost per person, login option and lending machine.
    Usage {
        /// A month like 2026-12 (default: all time).
        #[arg(long)]
        month: Option<String>,
    },
    /// This machine's load and whether it is lending right now.
    Status,
    /// Stop lending this machine (running borrowed jobs hand off).
    Pause,
    /// Resume lending.
    Resume,
    /// Team messages.
    Inbox,
    Send { to: String, text: String },
    /// Team task board.
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// MCP server for coding agents (stdio).
    Mcp,
    /// Claude Code hook entry point (pre | post | prompt).
    Hook { mode: String },
    /// Guard hook used inside jobs on borrowed machines.
    GuardHook,
    /// Print the commands that create the hidden L2 user on this machine.
    SetupL2,
    /// Log a teammate into their own agent account on this machine (separate profile).
    ProfileLogin {
        user: String,
        #[arg(long, default_value = "claude")]
        cli: String,
    },
    /// Register the MCP server and hooks with Claude Code.
    InstallClaude,
    /// Check this machine's setup.
    Doctor,
}

#[derive(Subcommand)]
enum TaskCmd {
    List,
    Create {
        title: String,
        #[arg(long)]
        id: Option<String>,
    },
    Claim { id: String },
    Stop {
        id: String,
        #[arg(long)]
        reason: Option<String>,
    },
    Done {
        id: String,
        #[arg(long)]
        summary: Option<String>,
    },
    Release {
        id: String,
        #[arg(long)]
        note: Option<String>,
    },
}

fn client(cfg: &Config) -> Client {
    Client::new(&cfg.server, Some(&cfg.token))
}

/// "2026-12-13 15:04 UTC" from seconds since 1970.
fn fmt_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let (h, m) = ((secs % 86_400) / 3600, (secs % 3600) / 60);
    // civil_from_days (Howard Hinnant)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(mo <= 2);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02} UTC")
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn parse_level(s: &str) -> Result<AccessLevel> {
    Ok(match s.to_uppercase().as_str() {
        "L1" => AccessLevel::L1,
        "L2" => AccessLevel::L2,
        "L3" => AccessLevel::L3,
        _ => bail!("level must be L1, L2 or L3"),
    })
}

/// Subcommands the desktop app forwards here when it is started as `idlehands <cmd>`
/// (Claude Code's MCP server, hooks and the in-job guard all call the app binary).
pub const COMMANDS: &[&str] = &[
    "pair", "daemon", "run", "delegate", "jobs", "job", "logs", "cancel", "evict", "confirm", "apply", "machines", "usage",
    "status", "pause", "resume", "inbox", "send", "task", "mcp", "hook", "guard-hook", "setup-l2", "profile-login", "results",
    "install-claude", "doctor", "discover", "audit", "service", "dashboard", "help", "--help", "-h", "--version", "-V",
];

/// Run the command line with `args` (args[0] is the program name). Returns the exit code.
pub async fn run(args: Vec<String>) -> i32 {
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return e.exit_code();
        }
    };
    // `idlehands machines | head` etc.: a reader that stops early ends the command
    // quietly (default SIGPIPE), like other CLI tools. Long-running modes keep
    // ignoring it, so a dropped socket never kills them.
    #[cfg(unix)]
    if !matches!(cli.cmd, Cmd::Daemon { .. } | Cmd::Mcp | Cmd::Hook { .. } | Cmd::GuardHook | Cmd::Run { .. }) {
        // SAFETY: restoring the default disposition of one signal.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    match real_main(cli).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("idlehands: {e:#}");
            1
        }
    }
}

async fn real_main(cli: Cli) -> Result<()> {
    // Hooks must stay silent and fast; everything else logs to stderr.
    if !matches!(cli.cmd, Cmd::Hook { .. } | Cmd::GuardHook | Cmd::Mcp) {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "idlehands=info".into()))
            .try_init()
            .ok();
    }
    match cli.cmd {
        Cmd::Pair { server, code, name, level } => {
            let level = parse_level(&level)?;
            let cfg = setup::pair(&server, &code, name.as_deref(), level).await?;
            println!("Paired as {} on device {} (access level {:?}).", cfg.user, cfg.device_id, level);
            println!("Config: {}", config::config_path().display());
            println!("Next: `idlehands daemon` to start lending and receiving results, `idlehands install-claude` for Claude Code.");
            if level == AccessLevel::L2 && !sandbox::l2_user_exists(&cfg.sharing.l2_user) {
                println!("L2 needs a hidden user on this machine first: run `idlehands setup-l2`.");
            }
        }
        Cmd::Daemon { login_env } => {
            if login_env && !setup::adopt_login_env() {
                tracing::warn!("could not read the login shell's environment; using the service's");
            }
            worker::run(Config::load()?).await?
        }
        Cmd::Run { wait_secs, machine, secrets, get, no_files, port, apps, command } => {
            let forwards = port.iter().map(|p| tunnel::parse_forward(p)).collect::<Result<Vec<_>>>()?;
            // Take the local ports first, so a busy port fails before anything is sent.
            let mut listeners = vec![];
            for (local, remote) in &forwards {
                let l = tokio::net::TcpListener::bind(("127.0.0.1", *local)).await.with_context(|| format!("port {local} is already in use on this laptop"))?;
                listeners.push((l, *local, *remote));
            }
            let cfg = Config::load()?;
            let c = client(&cfg);
            let cmd = command.join(" ");
            let cwd = std::env::current_dir()?;
            let id = submit::submit_command(&c, CommandJob {
                command: &cmd,
                cwd: &cwd,
                login: cfg.default_login,
                machine,
                priority: Priority::Normal,
                secrets,
                apps,
                collect: get,
                no_files,
                ports: forwards.iter().map(|f| f.1).collect(),
            })
            .await?;
            eprintln!("idlehands: {id} submitted; waiting for a free machine…");
            for (l, local, remote) in listeners {
                eprintln!("idlehands: http://localhost:{local} → port {remote} of the job (works once it is running)");
                tokio::spawn(tunnel::forward_local(c.clone(), id.clone(), l, remote));
            }
            let done = submit::follow(&c, &id, Duration::from_secs(wait_secs), |e| {
                let k = submit::event_kind(e);
                if k["type"] == "output" {
                    use std::io::Write;
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(k["data"].as_str().unwrap_or("").as_bytes());
                    let _ = out.flush();
                } else if let Some(l) = submit::describe_event(e) {
                    eprintln!("{l}");
                }
            })
            .await?;
            match done {
                Some(j) => {
                    eprintln!("idlehands: {id} {} on {}", j["status"].as_str().unwrap_or("?"), j["machine_name"].as_str().unwrap_or("?"));
                    let code = j["exit_code"].as_i64().unwrap_or(if j["status"] == "done" { 0 } else { 1 });
                    std::process::exit(code as i32);
                }
                None => {
                    eprintln!("idlehands: still running; follow with `idlehands logs -f {id}`");
                    std::process::exit(124);
                }
            }
        }
        Cmd::Delegate { prompt, cli: agent, login, repo, branch, no_tree, apps, secrets, machine, priority, get, follow } => {
            let cfg = Config::load()?;
            let c = client(&cfg);
            let cwd = std::env::current_dir()?;
            let login = match login { Some(l) => submit::login_from_str(&l)?, None => cfg.default_login };
            let send_tree = !no_tree && repo.is_none() && workspace::is_git_repo(&cwd);
            let pr = match priority.as_str() { "urgent" => Priority::Urgent, "background" => Priority::Background, _ => Priority::Normal };
            let id = submit::submit_agent(&c, AgentJob {
                prompt: &prompt,
                cli: &agent,
                login,
                repo,
                branch,
                snapshot_from: send_tree.then_some(cwd.as_path()),
                machine,
                priority: pr,
                secrets,
                apps,
                min_level: None,
                max_minutes: 60,
                collect: get,
                ports: vec![],
            })
            .await?;
            println!("{id} submitted");
            if follow {
                if let Some(j) = submit::follow(&c, &id, Duration::from_secs(3600), |e| {
                    if let Some(l) = submit::describe_event(e) { println!("{l}"); }
                }).await? {
                    println!("{}", submit::summarize_job(&j));
                }
            }
        }
        Cmd::Jobs => {
            let jobs: Vec<Value> = client(&Config::load()?).get("/v1/jobs").await?;
            for j in jobs {
                println!("{}", submit::summarize_job(&j).lines().next().unwrap_or(""));
            }
        }
        Cmd::Job { id } => {
            let j: Value = client(&Config::load()?).get(&format!("/v1/jobs/{id}")).await?;
            println!("{}", submit::summarize_job(&j));
        }
        Cmd::Logs { id, follow } => {
            let c = client(&Config::load()?);
            let wait = if follow { Duration::from_secs(24 * 3600) } else { Duration::ZERO };
            submit::follow(&c, &id, wait, |e| {
                if let Some(l) = submit::describe_event(e) { println!("{l}"); }
            }).await?;
        }
        Cmd::Cancel { id } => {
            let _: Value = client(&Config::load()?).post(&format!("/v1/jobs/{id}/cancel"), &json!({})).await?;
            println!("{id} cancelled");
        }
        Cmd::Evict { id } => {
            client(&Config::load()?).post::<_, Value>(&format!("/v1/jobs/{id}/evict"), &json!({})).await?;
            println!("{id} will hand off within a few seconds and continue on another machine.");
        }
        Cmd::Confirm { id, proceed, cancel } => {
            if proceed == cancel {
                bail!("say --proceed or --cancel");
            }
            let _: Value = client(&Config::load()?).post(&format!("/v1/jobs/{id}/confirm"), &json!({ "proceed": proceed })).await?;
            println!("{id}: {}", if proceed { "will continue" } else { "cancelled" });
        }
        Cmd::Results { id, to } => {
            let dest = to.unwrap_or_else(|| PathBuf::from(format!("{id}-results")));
            let n = save_results(&client(&Config::load()?), &id, &dest).await?;
            println!("Saved {n} file(s) from {id} into {}", dest.display());
        }
        Cmd::Apply { id } => {
            let (n, root) = apply_job(&client(&Config::load()?), &id, &std::env::current_dir()?).await?;
            println!("Applied {n} file(s) from {id} into {}. Review with `git diff`.", root.display());
        }
        Cmd::Service { action } => match action.as_str() {
            "install" => println!("{}", crate::service::install(&std::env::current_exe()?)?),
            "uninstall" => println!("{}", crate::service::uninstall()?),
            "status" => println!("{}", if crate::service::status()? { "running as a login service" } else { "not installed or not running" }),
            other => bail!("unknown action {other:?}: use install, uninstall or status"),
        },
        Cmd::Discover => {
            let found = tokio::task::spawn_blocking(|| idlehands_discovery::browse(Duration::from_secs(3))).await??;
            if found.is_empty() {
                println!("No team found on this network.");
            }
            for t in found {
                println!("{}  {}  (on {}, team id {})", t.name, t.url, t.host, t.id);
            }
        }
        Cmd::Machines => {
            let ms: Vec<Value> = client(&Config::load()?).get("/v1/machines").await?;
            for m in ms {
                let t = &m["telemetry"];
                let state = if !m["online"].as_bool().unwrap_or(false) { "offline" }
                    else if t["paused"].as_bool().unwrap_or(false) { "paused" }
                    else if m["available"].as_bool().unwrap_or(false) { "sharing" } else { "busy" };
                let clis: Vec<&str> = m["manifest"]["clis"].as_array().map(|a| a.iter().filter_map(|c| c["name"].as_str()).collect()).unwrap_or_default();
                println!(
                    "{:<24} {:<10} {:<8} cpu {:>3.0}%  mem {:>3.0}%  level {}  clis [{}]  jobs {}",
                    m["name"].as_str().unwrap_or("?"), m["user"].as_str().unwrap_or("?"), state,
                    t["cpu_pct"].as_f64().unwrap_or(0.0), t["mem_pct"].as_f64().unwrap_or(0.0),
                    m["manifest"]["level"].as_str().unwrap_or("?"), clis.join(","),
                    m["running_jobs"].as_array().map(|a| a.len()).unwrap_or(0)
                );
            }
        }
        Cmd::Dashboard { print } => {
            let cfg = Config::load()?;
            let v: Value = client(&cfg).post("/v1/web-tokens", &json!({})).await?;
            let url = format!("{}/dashboard#t={}", cfg.server.trim_end_matches('/'), v["token"].as_str().unwrap_or(""));
            println!("{url}\n(read-only; works for 12 hours; anyone with the link can see the team, so share it carefully)");
            if !print {
                let _ = crate::platform::open(&url);
            }
        }
        Cmd::Audit { limit } => {
            let log: Vec<Value> = client(&Config::load()?).get(&format!("/v1/audit?limit={limit}")).await?;
            for e in log.iter().rev() {
                let secs = e["at_ms"].as_u64().unwrap_or(0) / 1000;
                println!(
                    "{}  {:<10} {:<20} {:<24} {}",
                    fmt_utc(secs),
                    e["actor"].as_str().unwrap_or(""),
                    e["action"].as_str().unwrap_or(""),
                    e["target"].as_str().unwrap_or(""),
                    e["detail"].as_str().unwrap_or("")
                );
            }
        }
        Cmd::Usage { month } => {
            let path = match &month { Some(m) => format!("/v1/usage?month={m}"), None => "/v1/usage".into() };
            let u: Value = client(&Config::load()?).get(&path).await?;
            println!("{:<16} {:>9} {:>10} {:>7} {:>10} {:>9}", "person", "borrowed", "hours", "lent", "hours", "AI cost");
            for p in u["people"].as_array().into_iter().flatten() {
                println!(
                    "{:<16} {:>9} {:>10.1} {:>7} {:>10.1} {:>9}",
                    p["name"].as_str().unwrap_or("?"),
                    p["borrowed_jobs"].as_i64().unwrap_or(0),
                    p["borrowed_minutes"].as_f64().unwrap_or(0.0) / 60.0,
                    p["lent_jobs"].as_i64().unwrap_or(0),
                    p["lent_minutes"].as_f64().unwrap_or(0.0) / 60.0,
                    format!("${:.2}", p["cost_usd"].as_f64().unwrap_or(0.0))
                );
            }
            println!("\n{}", serde_json::to_string_pretty(&json!({ "by_login": u["by_login"], "lent_by_machine": u["lent_by_machine"] }))?);
        }
        Cmd::Status => {
            let cfg = Config::load()?;
            let mut s = telemetry::Sampler::new();
            tokio::time::sleep(Duration::from_millis(500)).await;
            let t = s.sample(config::is_paused());
            let p = capacity::Policy { owner_reserve_pct: cfg.sharing.owner_reserve_pct, battery_floor_pct: cfg.sharing.battery_floor_pct, ..Default::default() };
            let d = capacity::decide(&t, &p);
            println!("{} on {} (level {:?})", cfg.user, cfg.device_id, cfg.sharing.level);
            println!("cpu {:.0}%  memory {:.0}%  battery {}  owner idle {}s", t.cpu_pct, t.mem_pct,
                t.battery_pct.map(|b| format!("{b:.0}%{}", if t.on_battery { " (on battery)" } else { "" })).unwrap_or_else(|| "n/a".into()),
                t.owner_idle_secs);
            println!("lending: {} ({})", if d.available && cfg.sharing.enabled { "yes" } else { "no" }, d.reason);
            if let Err(e) = worker::level_ready(&cfg, &sandbox::detect_runtime()) { println!("warning: {e}"); }
            if let Ok(ms) = client(&cfg).get::<Vec<Value>>("/v1/machines").await {
                for r in ms.iter().filter(|m| m["id"] == cfg.device_id.as_str()).flat_map(|m| m["running"].as_array().cloned().unwrap_or_default()) {
                    println!("running here: {} for {}: {}  (move it with `idlehands evict {}`)", r["id"].as_str().unwrap_or("?"), r["requester"].as_str().unwrap_or("?"), r["title"].as_str().unwrap_or(""), r["id"].as_str().unwrap_or("?"));
                }
            }
        }
        Cmd::Pause => {
            std::fs::create_dir_all(config::home())?;
            std::fs::write(config::paused_flag(), "paused")?;
            println!("Sharing paused. Borrowed jobs will hand off within a few seconds.");
        }
        Cmd::Resume => {
            let _ = std::fs::remove_file(config::paused_flag());
            println!("Sharing resumed.");
        }
        Cmd::Inbox => {
            let msgs: Vec<InboxMessage> = client(&Config::load()?).get("/v1/inbox?since=0&limit=500").await?;
            let recent: Vec<InboxMessage> = msgs.into_iter().rev().take(30).rev().collect();
            println!("{}", hook::format_messages(&recent));
        }
        Cmd::Send { to, text } => {
            let _: Value = client(&Config::load()?).post("/v1/messages", &json!({ "to": to, "text": text })).await?;
            println!("sent");
        }
        Cmd::Task { cmd } => {
            let c = client(&Config::load()?);
            let v: Value = match cmd {
                TaskCmd::List => c.get("/v1/tasks").await?,
                TaskCmd::Create { title, id } => c.post("/v1/tasks", &json!({ "title": title, "id": id })).await?,
                TaskCmd::Claim { id } => c.post(&format!("/v1/tasks/{id}/claim"), &json!({})).await?,
                TaskCmd::Stop { id, reason } => c.post(&format!("/v1/tasks/{id}/stop"), &json!({ "reason": reason })).await?,
                TaskCmd::Done { id, summary } => c.post(&format!("/v1/tasks/{id}/done"), &json!({ "summary": summary })).await?,
                TaskCmd::Release { id, note } => c.post(&format!("/v1/tasks/{id}/release"), &json!({ "note": note })).await?,
            };
            print_json(&v);
        }
        Cmd::Mcp => mcp::serve().await?,
        Cmd::Hook { mode } => hook::run(&mode).await,
        Cmd::GuardHook => hook::guard_hook(),
        Cmd::SetupL2 => {
            let cfg = Config::load()?;
            let owner = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "owner".into());
            let mut l2 = cfg.clone();
            l2.sharing.level = AccessLevel::L2;
            #[cfg(windows)]
            {
                let script = crate::winsafe::setup_script(&cfg.sharing.l2_user, &worker::work_root(&l2), &owner, &crate::winsafe::secret_path());
                println!("Setting up Safe mode: Windows asks for permission once…");
                crate::winsafe::run_setup(&script)?;
                println!("Done. Restart `idlehands daemon`; jobs will run as the hidden account '{}'.", cfg.sharing.l2_user);
            }
            #[cfg(not(windows))]
            {
                println!("Run these once (they need your admin password) to create the hidden '{}' user:\n", cfg.sharing.l2_user);
                for c in sandbox::l2_setup_commands(&cfg.sharing.l2_user, &worker::work_root(&l2), &owner) {
                    println!("  {c}");
                }
                println!("\nThen restart `idlehands daemon`. Jobs will run as that user and cannot read your home folder or keychain.");
            }
        }
        Cmd::ProfileLogin { user, cli } => {
            let dir = config::profiles_dir().join(&user).join(&cli);
            std::fs::create_dir_all(&dir)?;
            let var = if cli == "codex" { "CODEX_HOME" } else { "CLAUDE_CONFIG_DIR" };
            println!("Starting {cli} with a separate profile for {user} ({}).\n{user} should log in with their own account, then exit.", dir.display());
            let status = std::process::Command::new(&cli).env(var, &dir).status().with_context(|| format!("cannot run {cli}"))?;
            println!("{cli} exited ({status}). Jobs from {user} with login=requester-login will use this profile.");
        }
        Cmd::InstallClaude => install_claude()?,
        Cmd::Doctor => doctor().await?,
    }
    Ok(())
}

/// Save a job's latest result files into `dest` (created; must be empty or new).
pub async fn save_results(c: &Client, id: &str, dest: &std::path::Path) -> Result<usize> {
    let j: Value = c.get(&format!("/v1/jobs/{id}")).await?;
    let blob = j["resume_ref"].as_str().and_then(|r| r.strip_prefix("blob:")).context("this job has no result files yet")?;
    let bytes = c.get_blob(blob).await?;
    if dest.exists() && std::fs::read_dir(dest)?.next().is_some() {
        bail!("{} already has files in it; choose an empty folder", dest.display());
    }
    workspace::extract(&bytes, dest)?;
    Ok(count_files(dest))
}

fn count_files(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| if e.path().is_dir() { count_files(&e.path()) } else { 1 }).sum())
        .unwrap_or(0)
}

/// Copy a finished snapshot job's result files into the repo that contains `dir`.
/// Returns how many files changed and the repo root.
pub async fn apply_job(c: &Client, id: &str, dir: &std::path::Path) -> Result<(usize, PathBuf)> {
    let j: Value = c.get(&format!("/v1/jobs/{id}")).await?;
    let blob = j["resume_ref"].as_str().and_then(|r| r.strip_prefix("blob:")).context("this job has no saved result files")?;
    let bytes = c.get_blob(blob).await?;
    let root = workspace::repo_root(dir).context("choose the project folder the job came from")?;
    let tmp = tempdir_in(&config::home())?;
    let res = workspace::extract(&bytes, &tmp).and_then(|_| copy_tree(&tmp, &root, &tmp));
    let _ = std::fs::remove_dir_all(&tmp);
    Ok((res?, root))
}

fn tempdir_in(base: &std::path::Path) -> Result<PathBuf> {
    let p = base.join(format!("tmp-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&p)?;
    Ok(p)
}

/// Copy files from `src` into `dst`, skipping .git and .ih. Returns files copied.
fn copy_tree(src: &std::path::Path, dst: &std::path::Path, root: &std::path::Path) -> Result<usize> {
    let mut n = 0;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name();
        if name == ".git" || name == ".ih" {
            continue;
        }
        let rel = e.path().strip_prefix(root)?.to_path_buf();
        let target = dst.join(&rel);
        let ft = e.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            std::fs::create_dir_all(&target)?;
            n += copy_tree(&e.path(), dst, root)?;
        } else {
            let new = std::fs::read(e.path())?;
            if std::fs::read(&target).ok().as_deref() != Some(new.as_slice()) {
                std::fs::write(&target, new)?;
                n += 1;
            }
        }
    }
    Ok(n)
}

fn install_claude() -> Result<()> {
    for line in setup::install_claude(&std::env::current_exe()?)? {
        println!("{line}");
    }
    println!("Restart Claude Code.");
    Ok(())
}

async fn doctor() -> Result<()> {
    let cfg = Config::load()?;
    println!("user {} · device {} · server {}", cfg.user, cfg.device_id, cfg.server);
    match client(&cfg).get::<Value>("/v1/me").await {
        Ok(_) => println!("✓ coordinator reachable, token valid"),
        Err(e) => println!("✗ coordinator: {e}"),
    }
    match worker::level_ready(&cfg, &sandbox::detect_runtime()) {
        Ok(()) => println!("✓ access level {:?} ready", cfg.sharing.level),
        Err(e) => println!("✗ {e}"),
    }
    if cfg.sharing.level == AccessLevel::L2 && sandbox::l2_user_exists(&cfg.sharing.l2_user) {
        if sandbox::l2_firewall_blocks(&cfg.sharing.l2_user) {
            println!("✓ firewall on: Safe-mode jobs reach only allowlisted sites, through the proxy");
        } else {
            println!("✗ firewall off: Safe-mode jobs could connect around the allowlist; run `idlehands setup-l2` again");
        }
    }
    let clis = worker::detect_clis();
    if clis.is_empty() {
        println!("! no agent CLI found (claude, codex, gemini, cursor-agent): this machine can still run commands");
    }
    for c in clis {
        if c.logged_in {
            println!("✓ {} {} (signed in)", c.name, c.version.unwrap_or_default());
        } else {
            println!("! {} {} is installed but not signed in: run `{}` once to sign in", c.name, c.version.unwrap_or_default(), c.name);
        }
    }
    let apps = crate::apps::merge(&crate::apps::detect(&crate::apps::Probe::current()), &cfg.sharing.apps);
    println!("can run: {}", if apps.is_empty() { "nothing detected (jobs that need an app go elsewhere)".to_string() } else { apps.join(", ") });
    let s = config::read_env_file("secrets.env");
    println!("{} secrets in ~/.idlehands/secrets.env (sent only by name, sealed per job)", s.len());
    println!("org key: {}", if config::read_env_file("org.env").is_empty() { "not set" } else { "set" });
    println!("host-account sharing: {}", if cfg.sharing.host_account.enabled { "ON" } else { "off" });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_times() {
        assert_eq!(fmt_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(fmt_utc(1_797_163_440), "2026-12-13 12:04 UTC");
        assert_eq!(fmt_utc(951_782_400), "2000-02-29 00:00 UTC");
    }

    #[test]
    fn copy_tree_skips_git_and_counts_changes() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("a/.git")).unwrap();
        std::fs::create_dir_all(src.path().join(".git")).unwrap();
        std::fs::write(src.path().join(".git/HEAD"), "x").unwrap();
        std::fs::write(src.path().join("a/f.txt"), "new").unwrap();
        std::fs::write(src.path().join("same.txt"), "same").unwrap();
        std::fs::write(dst.path().join("same.txt"), "same").unwrap();
        assert_eq!(copy_tree(src.path(), dst.path(), src.path()).unwrap(), 1);
        assert!(!dst.path().join(".git").exists());
        assert_eq!(std::fs::read_to_string(dst.path().join("a/f.txt")).unwrap(), "new");
    }

    #[test]
    fn parses_levels() {
        assert_eq!(parse_level("l2").unwrap(), AccessLevel::L2);
        assert!(parse_level("L9").is_err());
    }
}
