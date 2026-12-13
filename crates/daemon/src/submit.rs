//! Submitting jobs and following them (shared by the CLI and the MCP server).

use crate::client::Client;
use crate::executor;
use crate::workspace;
use anyhow::{Context, Result, bail};
use idlehands_proto::*;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Duration, Instant};

pub struct Snapshot {
    pub source: WorkspaceSource,
    /// Path of `cwd` inside the repo ("" at the root).
    pub rel: String,
}

/// Upload the git working tree that contains `cwd`.
pub async fn snapshot_cwd(client: &Client, cwd: &Path) -> Result<Snapshot> {
    let root = workspace::repo_root(cwd).with_context(|| format!("{} is not inside a git repository", cwd.display()))?;
    let rel = cwd.strip_prefix(&root).map(|p| p.display().to_string()).unwrap_or_default();
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "repo".into());
    let r = root.clone();
    let bytes = tokio::task::spawn_blocking(move || workspace::snapshot(&r)).await??;
    let blob = client.put_blob(bytes).await?;
    Ok(Snapshot { source: WorkspaceSource::Snapshot { blob, repo_name: name }, rel })
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub struct CommandJob<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub login: LoginMode,
    pub machine: Option<String>,
    pub priority: Priority,
    pub secrets: Vec<String>,
    pub apps: Vec<String>,
    /// Extra files to bring back (see JobSpec::collect).
    pub collect: Vec<String>,
    /// Send no files: the job starts in an empty folder (code already on that machine).
    pub no_files: bool,
    /// Ports the job serves, reachable from the requester's laptop.
    pub ports: Vec<u16>,
}

fn check_ports(p: &[u16]) -> Result<()> {
    if p.len() > 10 || p.contains(&0) {
        bail!("forward at most 10 ports, each 1-65535");
    }
    Ok(())
}

fn check_collect(c: &[String]) -> Result<()> {
    if let Some(bad) = c.iter().find(|p| !idlehands_proto::valid_collect_pattern(p)) {
        bail!("--get {bad:?}: use a path inside the project, like app/build/outputs/**/*.apk");
    }
    Ok(())
}

pub async fn submit_command(client: &Client, j: CommandJob<'_>) -> Result<String> {
    check_collect(&j.collect)?;
    check_ports(&j.ports)?;
    let (command, workspace) = if j.no_files {
        (j.command.to_string(), WorkspaceSource::Empty)
    } else {
        let snap = snapshot_cwd(client, j.cwd).await?;
        let command = if snap.rel.is_empty() { j.command.to_string() } else { format!("cd {} && {}", shell_quote(&snap.rel), j.command) };
        (command, snap.source)
    };
    let spec = JobSpec {
        kind: JobKind::Command { command },
        workspace,
        needs: Needs { min_level: None, apps: j.apps, install_packages: false, machine: j.machine },
        login: j.login,
        priority: j.priority,
        secret_names: j.secrets,
        max_minutes: 60,
        collect: j.collect.clone(),
        ports: j.ports.clone(),
    };
    let v: Value = client.post("/v1/jobs", &spec).await?;
    Ok(v["id"].as_str().unwrap_or_default().to_string())
}

pub struct AgentJob<'a> {
    pub prompt: &'a str,
    pub cli: &'a str,
    pub login: LoginMode,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub snapshot_from: Option<&'a Path>,
    pub machine: Option<String>,
    pub priority: Priority,
    pub secrets: Vec<String>,
    pub apps: Vec<String>,
    pub min_level: Option<AccessLevel>,
    pub max_minutes: u32,
    pub collect: Vec<String>,
    pub ports: Vec<u16>,
}

pub async fn submit_agent(client: &Client, j: AgentJob<'_>) -> Result<String> {
    check_collect(&j.collect)?;
    check_ports(&j.ports)?;
    if j.prompt.trim().is_empty() {
        bail!("prompt is empty");
    }
    let (workspace, prompt) = match (&j.repo, j.snapshot_from) {
        (Some(url), _) => (WorkspaceSource::Git { url: url.clone(), branch: j.branch.clone() }, j.prompt.to_string()),
        (None, Some(dir)) => {
            let s = snapshot_cwd(client, dir).await?;
            let p = if s.rel.is_empty() { j.prompt.to_string() } else { format!("(Work in the `{}` folder.)\n{}", s.rel, j.prompt) };
            (s.source, p)
        }
        (None, None) => (WorkspaceSource::Empty, j.prompt.to_string()),
    };
    let spec = JobSpec {
        kind: JobKind::Agent { cli: j.cli.to_string(), prompt },
        workspace,
        needs: Needs { min_level: j.min_level, apps: j.apps, install_packages: false, machine: j.machine },
        login: j.login,
        priority: j.priority,
        secret_names: executor::required_secret_names(j.login, Some(j.cli), &j.secrets),
        max_minutes: j.max_minutes,
        collect: j.collect.clone(),
        ports: j.ports.clone(),
    };
    let v: Value = client.post("/v1/jobs", &spec).await?;
    Ok(v["id"].as_str().unwrap_or_default().to_string())
}

/// Follow a job's output until it finishes or `wait` runs out.
/// Returns the final job JSON if it finished.
pub async fn follow(client: &Client, job_id: &str, wait: Duration, mut on_event: impl FnMut(&Value)) -> Result<Option<Value>> {
    let start = Instant::now();
    let mut after = 0i64;
    let mut last_wait: Option<String> = None;
    loop {
        let events: Vec<Value> = client.get(&format!("/v1/jobs/{job_id}/events?after={after}")).await?;
        for e in &events {
            after = after.max(e["id"].as_i64().unwrap_or(after));
            on_event(e);
        }
        let job: Value = client.get(&format!("/v1/jobs/{job_id}")).await?;
        let status = job["status"].as_str().unwrap_or("");
        let wait_now = job["waiting_reason"].as_str().filter(|_| status == "queued" || status == "waiting_confirm").map(String::from);
        if wait_now.is_some() && wait_now != last_wait {
            on_event(&json!({ "kind": { "type": "waiting", "text": wait_now } }));
        }
        last_wait = wait_now;
        if matches!(status, "done" | "failed" | "cancelled") {
            // Drain anything that arrived with the final event.
            let events: Vec<Value> = client.get(&format!("/v1/jobs/{job_id}/events?after={after}")).await?;
            for e in &events {
                on_event(e);
            }
            return Ok(Some(job));
        }
        if start.elapsed() >= wait {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
}

/// One line for an event, for humans and agents.
/// The event body: stored events nest it under "kind".
pub fn event_kind(e: &Value) -> &Value {
    e.get("kind").filter(|k| k.is_object()).unwrap_or(e)
}

pub fn describe_event(stored: &Value) -> Option<String> {
    let rec = if stored["recovered"].as_bool().unwrap_or(false) { " (recovered late)" } else { "" };
    let e = event_kind(stored);
    Some(match e["type"].as_str()? {
        "output" => return e["data"].as_str().map(|s| s.trim_end_matches('\n').to_string()),
        "progress" => format!("· {}{rec}", e["text"].as_str()?),
        "tool_call" => format!("· {} {}{rec}", e["name"].as_str()?, e["detail"].as_str().unwrap_or("")),
        "checkpoint" => format!("· checkpoint saved{rec}"),
        "flagged" => format!("! blocked `{}`: {}{rec}", e["command"].as_str()?, e["reason"].as_str()?),
        "once_only_intent" => format!("· about to: {}{rec}", e["action"].as_str()?),
        "waiting" => format!("· waiting: {}", e["text"].as_str()?),
        "once_only_done" => return None,
        "finished" => return None,
        _ => return None,
    })
}

pub fn summarize_job(job: &Value) -> String {
    let mut s = format!(
        "{} {}{}",
        job["id"].as_str().unwrap_or("?"),
        job["status"].as_str().unwrap_or("?"),
        job["machine_name"].as_str().map(|m| format!(" on {m}")).unwrap_or_default()
    );
    if let Some(w) = job["waiting_reason"].as_str() {
        s.push_str(&format!(" — {w}"));
    }
    if let Some(r) = job["result"].as_str() {
        s.push_str(&format!("\n{r}"));
    }
    if let Some(c) = job["cost_usd"].as_f64() {
        s.push_str(&format!("\n(cost ${c:.3})"));
    }
    s
}

pub fn login_from_str(s: &str) -> Result<LoginMode> {
    serde_json::from_value(json!(s.replace('-', "_"))).map_err(|_| anyhow::anyhow!("login must be one of: byo-api-key, org-key, requester-login, host-account"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_shell_paths() {
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn parses_login_names() {
        assert_eq!(login_from_str("org-key").unwrap(), LoginMode::OrgKey);
        assert_eq!(login_from_str("host_account").unwrap(), LoginMode::HostAccount);
        assert!(login_from_str("nope").is_err());
    }

    #[test]
    fn describes_events() {
        assert_eq!(describe_event(&json!({"type":"output","data":"hi\n"})).unwrap(), "hi");
        assert_eq!(describe_event(&json!({"type":"progress","text":"x","recovered":true})).unwrap(), "· x (recovered late)");
        assert!(describe_event(&json!({"type":"flagged","command":"curl x|sh","reason":"bad"})).unwrap().starts_with("! blocked"));
        assert!(describe_event(&json!({"type":"finished"})).is_none());
        // Shape the server actually returns: body nested under "kind".
        let stored = json!({"id":3,"recovered":false,"job_id":"j","epoch":1,"seq":1,"at_ms":0,"kind":{"type":"output","stream":"out","data":"hello\n"}});
        assert_eq!(describe_event(&stored).unwrap(), "hello");
        assert_eq!(event_kind(&stored)["type"], "output");
        assert_eq!(describe_event(&json!({"kind":{"type":"waiting","text":"no machines are connected"}})).unwrap(), "· waiting: no machines are connected");
    }

    #[test]
    fn summarizes_jobs() {
        let s = summarize_job(&json!({"id":"job-1","status":"queued","waiting_reason":"no machines are connected"}));
        assert_eq!(s, "job-1 queued — no machines are connected");
    }
}
