//! MCP server (stdio JSON-RPC) exposing Idlehands to coding agents.

use crate::client::Client;
use crate::config::Config;
use crate::submit::{self, AgentJob, CommandJob};
use anyhow::{Result, anyhow};
use idlehands_proto::{InboxMessage, Priority};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

fn tool(name: &str, description: &str, props: Value, required: &[&str]) -> Value {
    json!({ "name": name, "description": description, "inputSchema": { "type": "object", "properties": props, "required": required } })
}

fn s(d: &str) -> Value {
    json!({ "type": "string", "description": d })
}

pub fn tools() -> Vec<Value> {
    vec![
        tool("idlehands_machines", "List team machines: online, sharing or not, load, access level, installed agent CLIs.", json!({}), &[]),
        tool(
            "idlehands_run",
            "Run a heavy shell command (tests, builds) on a teammate's free machine instead of this laptop. Uploads the \
             current git working tree (honouring .gitignore), runs the command there, and returns its output and exit code.",
            json!({ "command": s("Shell command, e.g. `npm test`"), "cwd": s("Folder to run in (default: current)"),
                    "wait_seconds": { "type": "number", "description": "How long to wait for the result (default 600)" },
                    "secrets": { "type": "array", "items": { "type": "string" }, "description": "Env var names from your ~/.idlehands/secrets.env the command needs" },
                    "get": { "type": "array", "items": { "type": "string" }, "description": "Extra files to bring back, globs inside the project, e.g. app/build/outputs/**/*.apk" },
                    "no_files": { "type": "boolean", "description": "Send no files (the code is already on that machine)" },
                    "machine": s("Only run on this machine") }),
            &["command"],
        ),
        tool(
            "idlehands_delegate",
            "Hand a self-contained task to an agent on a teammate's free machine. The result comes back to you as a message. \
             Write the prompt so it makes sense without this conversation. By default the current git working tree is sent along.",
            json!({ "prompt": s("Full, self-contained instructions"), "cli": s("claude (default), codex, gemini, cursor-agent"),
                    "login": s("byo-api-key, org-key, requester-login or host-account (default from config)"),
                    "repo": s("Git URL to clone instead of sending the working tree"), "branch": s("Branch for repo"),
                    "send_working_tree": { "type": "boolean", "description": "Send the current git working tree (default true)" },
                    "apps": { "type": "array", "items": { "type": "string" }, "description": "Apps the machine must have, e.g. android-studio" },
                    "get": { "type": "array", "items": { "type": "string" }, "description": "Extra files to bring back, globs inside the project, e.g. app/build/outputs/**/*.apk" },
                    "priority": s("urgent, normal or background"), "machine": s("Only run on this machine") }),
            &["prompt"],
        ),
        tool("idlehands_job", "Status, recent steps and result of one job.", json!({ "job_id": s("Job id") }), &["job_id"]),
        tool("idlehands_jobs", "Your recent jobs.", json!({}), &[]),
        tool("idlehands_cancel", "Cancel a job; the remote process is stopped within seconds.", json!({ "job_id": s("Job id") }), &["job_id"]),
        tool(
            "idlehands_confirm",
            "Answer a job that paused before a once-only action (deploy, push, migration) was interrupted.",
            json!({ "job_id": s("Job id"), "proceed": { "type": "boolean" } }),
            &["job_id", "proceed"],
        ),
        tool("idlehands_usage", "Jobs and cost per person, per login option and per lending machine.", json!({}), &[]),
        tool("team_list_tasks", "Team task board: who is working on what. Check before starting work.", json!({}), &[]),
        tool("team_create_task", "Add a task to the team board.", json!({ "title": s("What needs doing"), "id": s("Optional id like PROJ-12") }), &["title"]),
        tool("team_claim_task", "Claim a task before working on it. Fails if a teammate already has it: then don't do it.", json!({ "task_id": s("Task id") }), &["task_id"]),
        tool("team_stop_teammate", "Take over a task a teammate is working on; their agent gets an immediate STOP. Only when your human says so.", json!({ "task_id": s("Task id"), "reason": s("Why") }), &["task_id"]),
        tool("team_release_task", "Give a task back (e.g. you are stuck).", json!({ "task_id": s("Task id"), "note": s("Where you got to") }), &["task_id"]),
        tool("team_complete_task", "Mark a task done.", json!({ "task_id": s("Task id"), "summary": s("What was done") }), &["task_id"]),
        tool("team_send_message", "Message a teammate (by user name) or \"all\".", json!({ "to": s("User name or all"), "text": s("Message") }), &["text"]),
        tool("team_read_inbox", "Recent messages from teammates and job updates.", json!({ "limit": { "type": "number" } }), &[]),
        tool("team_share_finding", "Share something you learned so teammates' agents don't repeat the search.", json!({ "topic": s("Keywords"), "text": s("The finding") }), &["text"]),
        tool("team_search_findings", "Search what teammates already found before researching.", json!({ "query": s("Keywords") }), &[]),
    ]
}

fn arr(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn priority(v: &Value) -> Priority {
    match v.as_str() {
        Some("urgent") => Priority::Urgent,
        Some("background") => Priority::Background,
        _ => Priority::Normal,
    }
}

/// Last `max` characters (never splits a multi-byte character).
pub fn tail_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max { s.to_string() } else { format!("…{}", s.chars().skip(n - max).collect::<String>()) }
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

pub async fn call(cfg: &Config, client: &Client, name: &str, a: &Value) -> Result<String> {
    let enc = |s: &str| s.replace('/', "%2F");
    let id = || a["job_id"].as_str().or(a["task_id"].as_str()).map(String::from).ok_or_else(|| anyhow!("id required"));
    let default_login = cfg.default_login;
    Ok(match name {
        "idlehands_machines" => pretty(&client.get::<Value>("/v1/machines").await?),
        "idlehands_run" => {
            let cwd = a["cwd"].as_str().map(PathBuf::from).unwrap_or(std::env::current_dir()?);
            let job = submit::submit_command(
                client,
                CommandJob {
                    command: a["command"].as_str().ok_or_else(|| anyhow!("command required"))?,
                    cwd: &cwd,
                    login: default_login,
                    machine: a["machine"].as_str().map(String::from),
                    priority: Priority::Normal,
                    secrets: arr(&a["secrets"]),
                    apps: vec![],
                    collect: arr(&a["get"]),
                    no_files: a["no_files"].as_bool().unwrap_or(false),
                    ports: vec![],
                },
            )
            .await?;
            let wait = Duration::from_secs(a["wait_seconds"].as_u64().unwrap_or(600));
            let mut out = String::new();
            let done = submit::follow(client, &job, wait, |e| {
                if let Some(l) = submit::describe_event(e) {
                    out.push_str(&l);
                    out.push('\n');
                }
            })
            .await?;
            let out = tail_chars(&out, 12_000);
            match done {
                Some(j) => format!(
                    "{job} {} on {} (exit code {})\n{out}",
                    j["status"].as_str().unwrap_or("?"),
                    j["machine_name"].as_str().unwrap_or("?"),
                    j["exit_code"].as_i64().map(|c| c.to_string()).unwrap_or_else(|| "none".into())
                ),
                None => format!("{job} still running after {}s; check later with idlehands_job.\n{out}", wait.as_secs()),
            }
        }
        "idlehands_delegate" => {
            let cwd = std::env::current_dir()?;
            let send_tree = a["send_working_tree"].as_bool().unwrap_or(true) && a["repo"].is_null();
            let login = match a["login"].as_str() {
                Some(l) => submit::login_from_str(l)?,
                None => default_login,
            };
            let job = submit::submit_agent(
                client,
                AgentJob {
                    prompt: a["prompt"].as_str().ok_or_else(|| anyhow!("prompt required"))?,
                    cli: a["cli"].as_str().unwrap_or("claude"),
                    login,
                    repo: a["repo"].as_str().map(String::from),
                    branch: a["branch"].as_str().map(String::from),
                    snapshot_from: send_tree.then_some(cwd.as_path()),
                    machine: a["machine"].as_str().map(String::from),
                    priority: priority(&a["priority"]),
                    secrets: vec![],
                    apps: arr(&a["apps"]),
                    min_level: None,
                    max_minutes: 60,
                    collect: arr(&a["get"]),
                    ports: vec![],
                },
            )
            .await?;
            format!("Submitted {job}. The result will arrive as a team message; check progress with idlehands_job.")
        }
        "idlehands_job" => {
            let jid = id()?;
            let job: Value = client.get(&format!("/v1/jobs/{}", enc(&jid))).await?;
            let events: Vec<Value> = client.get(&format!("/v1/jobs/{}/events", enc(&jid))).await?;
            let steps: Vec<String> = events.iter().rev().take(15).rev().filter_map(submit::describe_event).collect();
            format!("{}\n\nRecent steps:\n{}", submit::summarize_job(&job), steps.join("\n"))
        }
        "idlehands_jobs" => {
            let jobs: Vec<Value> = client.get("/v1/jobs").await?;
            jobs.iter().take(20).map(submit::summarize_job).map(|s| s.lines().next().unwrap_or("").to_string()).collect::<Vec<_>>().join("\n")
        }
        "idlehands_cancel" => pretty(&client.post::<_, Value>(&format!("/v1/jobs/{}/cancel", enc(&id()?)), &json!({})).await?),
        "idlehands_confirm" => pretty(
            &client.post::<_, Value>(&format!("/v1/jobs/{}/confirm", enc(&id()?)), &json!({ "proceed": a["proceed"].as_bool().unwrap_or(false) })).await?,
        ),
        "idlehands_usage" => pretty(&client.get::<Value>("/v1/usage").await?),
        "team_list_tasks" => pretty(&client.get::<Value>("/v1/tasks").await?),
        "team_create_task" => pretty(&client.post::<_, Value>("/v1/tasks", &json!({ "title": a["title"], "id": a["id"] })).await?),
        "team_claim_task" => pretty(&client.post::<_, Value>(&format!("/v1/tasks/{}/claim", enc(&id()?)), &json!({})).await?),
        "team_stop_teammate" => pretty(&client.post::<_, Value>(&format!("/v1/tasks/{}/stop", enc(&id()?)), &json!({ "reason": a["reason"] })).await?),
        "team_release_task" => pretty(&client.post::<_, Value>(&format!("/v1/tasks/{}/release", enc(&id()?)), &json!({ "note": a["note"] })).await?),
        "team_complete_task" => pretty(&client.post::<_, Value>(&format!("/v1/tasks/{}/done", enc(&id()?)), &json!({ "summary": a["summary"] })).await?),
        "team_send_message" => pretty(&client.post::<_, Value>("/v1/messages", &json!({ "to": a["to"].as_str().unwrap_or("all"), "text": a["text"] })).await?),
        "team_read_inbox" => {
            let msgs: Vec<InboxMessage> = client.get("/v1/inbox?since=0&limit=500").await?;
            let n = a["limit"].as_u64().unwrap_or(20) as usize;
            let recent: Vec<InboxMessage> = msgs.into_iter().rev().take(n).rev().collect();
            if recent.is_empty() { "(no messages)".into() } else { crate::hook::format_messages(&recent) }
        }
        "team_share_finding" => pretty(&client.post::<_, Value>("/v1/findings", &json!({ "topic": a["topic"], "text": a["text"] })).await?),
        "team_search_findings" => {
            let q = a["query"].as_str().unwrap_or("").replace(' ', "+");
            pretty(&client.get::<Value>(&format!("/v1/findings?q={q}")).await?)
        }
        other => return Err(anyhow!("unknown tool {other}")),
    })
}

pub async fn serve() -> Result<()> {
    let cfg = Config::load()?;
    let client = Client::new(&cfg.server, Some(&cfg.token));
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    let instructions = format!(
        "You are on a team using Idlehands. Your user is \"{}\". Before starting a task, check team_list_tasks and claim it. \
         Search team_search_findings before researching and share useful results. When this laptop is busy, run heavy \
         commands with idlehands_run and hand whole tasks to free machines with idlehands_delegate. If you receive a STOP \
         for a task, stop at once and tell your human.",
        cfg.user
    );
    while let Some(line) = lines.next_line().await? {
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = req.get("id").cloned() else { continue };
        let method = req["method"].as_str().unwrap_or("");
        let resp = match method {
            "initialize" => json!({ "jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": req["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "idlehands", "version": env!("CARGO_PKG_VERSION") },
                "instructions": instructions } }),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": tools() } }),
            "tools/call" => {
                let name = req["params"]["name"].as_str().unwrap_or("");
                let args = req["params"]["arguments"].clone();
                let (text, is_error) = match call(&cfg, &client, name, &args).await {
                    Ok(t) => (t, false),
                    Err(e) => (format!("idlehands error: {e:#}"), true),
                };
                json!({ "jsonrpc": "2.0", "id": id, "result": { "content": [{ "type": "text", "text": text }], "isError": is_error } })
            }
            _ => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("method not found: {method}") } }),
        };
        out.write_all(format!("{resp}\n").as_bytes()).await?;
        out.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use idlehands_proto::LoginMode;

    #[test]
    fn every_tool_has_schema_and_unique_name() {
        let t = tools();
        let mut names: Vec<&str> = t.iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert!(t.iter().all(|x| x["inputSchema"]["type"] == "object"));
        let n = names.len();
        names.sort();
        names.dedup();
        assert_eq!(n, names.len());
        assert!(names.contains(&"idlehands_run"));
        assert!(names.contains(&"team_stop_teammate"));
    }

    #[test]
    fn truncation_is_utf8_safe() {
        let s = "✓".repeat(20_000);
        let t = tail_chars(&s, 12_000);
        assert_eq!(t.chars().count(), 12_001);
        assert_eq!(tail_chars("short", 10), "short");
    }

    #[test]
    fn priority_parsing() {
        assert_eq!(priority(&json!("urgent")), Priority::Urgent);
        assert_eq!(priority(&Value::Null), Priority::Normal);
    }

    #[test]
    fn default_login_is_byo_key() {
        let c: Config = serde_json::from_str(r#"{"server":"x","device_id":"d","user":"u","token":"t","secret_key":"s","public_key":"p"}"#).unwrap();
        assert_eq!(c.default_login, LoginMode::ByoApiKey);
    }
}
