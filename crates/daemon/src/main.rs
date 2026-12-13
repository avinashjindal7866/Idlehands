use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use idlehands::client::Client;
use idlehands::config::{self, Config, Sharing};
use idlehands::submit::{self, AgentJob, CommandJob};
use idlehands::{capacity, hook, mcp, sandbox, secrets, telemetry, worker, workspace};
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
    Daemon,
    /// Run a heavy command on a free teammate machine; output streams back.
    Run {
        #[arg(long, default_value_t = 3600)]
        wait_secs: u64,
        #[arg(long)]
        machine: Option<String>,
        #[arg(long = "secret")]
        secrets: Vec<String>,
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
    /// Team machines and their load.
    Machines,
    /// Jobs and cost per person, login option and lending machine.
    Usage,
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

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("idlehands: {e:#}");
        std::process::exit(1);
    }
}

async fn real_main() -> Result<()> {
    let cli = Cli::parse();
    // Hooks must stay silent and fast; everything else logs to stderr.
    if !matches!(cli.cmd, Cmd::Hook { .. } | Cmd::GuardHook | Cmd::Mcp) {
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "idlehands=info".into()))
            .init();
    }
    match cli.cmd {
        Cmd::Pair { server, code, name, level } => {
            let level = parse_level(&level)?;
            let (sk, pk) = secrets::generate_keypair();
            let name = name.unwrap_or_else(|| {
                std::process::Command::new("hostname").arg("-s").output().ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "machine".into())
            });
            let v: Value = Client::new(&server, None).post("/v1/pair", &json!({ "code": code, "device_name": name, "public_key": pk })).await?;
            let cfg = Config {
                server: server.trim_end_matches('/').to_string(),
                device_id: v["device_id"].as_str().unwrap_or_default().into(),
                user: v["user"].as_str().unwrap_or_default().into(),
                token: v["token"].as_str().unwrap_or_default().into(),
                secret_key: sk,
                public_key: pk,
                sharing: Sharing { level, ..Sharing::default() },
                auto_offload: true,
                default_login: idlehands_proto::LoginMode::ByoApiKey,
            };
            cfg.save()?;
            println!("Paired as {} on device {} (access level {:?}).", cfg.user, cfg.device_id, level);
            println!("Config: {}", config::config_path().display());
            println!("Next: `idlehands daemon` to start lending and receiving results, `idlehands install-claude` for Claude Code.");
            if level == AccessLevel::L2 && !sandbox::l2_user_exists(&cfg.sharing.l2_user) {
                println!("L2 needs a hidden user on this machine first: run `idlehands setup-l2`.");
            }
        }
        Cmd::Daemon => worker::run(Config::load()?).await?,
        Cmd::Run { wait_secs, machine, secrets, command } => {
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
                apps: vec![],
            })
            .await?;
            eprintln!("idlehands: {id} submitted; waiting for a free machine…");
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
        Cmd::Delegate { prompt, cli: agent, login, repo, branch, no_tree, apps, secrets, machine, priority, follow } => {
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
        Cmd::Confirm { id, proceed, cancel } => {
            if proceed == cancel {
                bail!("say --proceed or --cancel");
            }
            let _: Value = client(&Config::load()?).post(&format!("/v1/jobs/{id}/confirm"), &json!({ "proceed": proceed })).await?;
            println!("{id}: {}", if proceed { "will continue" } else { "cancelled" });
        }
        Cmd::Apply { id } => {
            let c = client(&Config::load()?);
            let j: Value = c.get(&format!("/v1/jobs/{id}")).await?;
            let blob = j["resume_ref"].as_str().and_then(|r| r.strip_prefix("blob:")).context("this job has no saved result files")?;
            let bytes = c.get_blob(blob).await?;
            let root = workspace::repo_root(&std::env::current_dir()?).context("run this inside the repo the job came from")?;
            let tmp = tempdir_in(&config::home())?;
            workspace::extract(&bytes, &tmp)?;
            let n = copy_tree(&tmp, &root, &tmp)?;
            let _ = std::fs::remove_dir_all(&tmp);
            println!("Applied {n} file(s) from {id} into {}. Review with `git diff`.", root.display());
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
        Cmd::Usage => print_json(&client(&Config::load()?).get::<Value>("/v1/usage").await?),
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
            let owner = std::env::var("USER").unwrap_or_else(|_| "owner".into());
            println!("Run these once (they need your admin password) to create the hidden '{}' user:\n", cfg.sharing.l2_user);
            for c in sandbox::l2_setup_commands(&cfg.sharing.l2_user, &worker::work_root(&cfg), &owner) {
                println!("  {c}");
            }
            println!("\nThen restart `idlehands daemon`. Jobs will run as that user and cannot read your home folder or keychain.");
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
    let exe = std::env::current_exe()?;
    let exe_s = exe.display().to_string();
    let status = std::process::Command::new("claude")
        .args(["mcp", "add", "idlehands", "-s", "user", "--", &exe_s, "mcp"])
        .status();
    match status {
        Ok(s) if s.success() => println!("✓ registered MCP server 'idlehands'"),
        _ => println!("! could not run `claude mcp add`; add it yourself: claude mcp add idlehands -s user -- {exe_s} mcp"),
    }
    let home = std::env::var("HOME").context("HOME not set")?;
    let path = PathBuf::from(home).join(".claude/settings.json");
    let mut s: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| json!({}));
    let hooks = s.as_object_mut().context("settings.json is not an object")?.entry("hooks").or_insert_with(|| json!({}));
    for (event, mode, matcher) in [("PreToolUse", "pre", Some("*")), ("PostToolUse", "post", Some("*")), ("UserPromptSubmit", "prompt", None)] {
        let list = hooks.as_object_mut().context("hooks")?.entry(event).or_insert_with(|| json!([]));
        let arr = list.as_array_mut().context("hook list")?;
        arr.retain(|g| !g["hooks"].as_array().is_some_and(|h| h.iter().any(|x| x["command"].as_str().is_some_and(|c| c.contains("idlehands") && c.contains(" hook ")))));
        let mut group = json!({ "hooks": [{ "type": "command", "command": format!("'{exe_s}' hook {mode}"), "timeout": 5 }] });
        if let Some(m) = matcher {
            group["matcher"] = json!(m);
        }
        arr.push(group);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&s)? + "\n")?;
    println!("✓ hooks added to {} (your other settings are unchanged). Restart Claude Code.", path.display());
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
    let clis = worker::detect_clis();
    if clis.is_empty() {
        println!("! no agent CLI found (claude, codex, gemini, cursor-agent): this machine can still run commands");
    }
    for c in clis {
        println!("✓ {} {}", c.name, c.version.unwrap_or_default());
    }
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
