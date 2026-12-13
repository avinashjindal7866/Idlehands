//! Wire types shared by the Idlehands coordinator (server) and the daemon.
//! Everything here is plain data + small pure helpers so both sides agree.

use serde::{Deserialize, Serialize};

/// How a job authenticates to its AI vendor on the machine that runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginMode {
    /// Requester's own API key, sealed to the worker for this run only.
    ByoApiKey,
    /// Company key configured on the worker by an admin.
    OrgKey,
    /// Requester logged in once on that machine, in a profile only for them.
    RequesterLogin,
    /// The machine owner's own account, only if the owner opted in.
    HostAccount,
}

/// Access level a machine offers. Ordered: L1 < L2 < L3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AccessLevel {
    /// Container / VM sandbox.
    L1,
    /// Separate hidden OS user.
    L2,
    /// Runs as the owner.
    L3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Background,
    #[default]
    Normal,
    Urgent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliInfo {
    pub name: String,
    pub version: Option<String>,
    pub logged_in: bool,
}

/// Host-account sharing settings the owner controls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HostAccountPolicy {
    pub enabled: bool,
    pub allowed_users: Vec<String>,
    pub daily_limit: u32,
}

/// What a machine advertises about itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub os: String,
    pub arch: String,
    pub level: AccessLevel,
    pub apps: Vec<String>,
    pub clis: Vec<CliInfo>,
    pub install_packages: bool,
    pub warm_repos: Vec<String>,
    pub org_key: bool,
    pub requester_profiles: Vec<String>,
    pub host_account: HostAccountPolicy,
    /// Runs only its owner's jobs (a personal machine), never teammates'.
    #[serde(default)]
    pub personal: bool,
}

/// Live load signals, sampled every few seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Telemetry {
    /// 0..=100, whole machine.
    pub cpu_pct: f32,
    /// 0..=100, memory in use / under pressure.
    pub mem_pct: f32,
    pub on_battery: bool,
    pub battery_pct: Option<f32>,
    pub owner_idle_secs: u64,
    pub paused: bool,
    /// 0..=100, CPU used by borrowed jobs (so the owner's own share is cpu_pct - jobs_cpu_pct).
    #[serde(default)]
    pub jobs_cpu_pct: f32,
}

/// Where a job's files come from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkspaceSource {
    Empty,
    Git { url: String, branch: Option<String> },
    /// A tarball of the requester's working tree uploaded to the coordinator.
    Snapshot { blob: String, repo_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum JobKind {
    /// Mode B: a whole agent task.
    Agent { cli: String, prompt: String },
    /// Mode A: one heavy command; output streams back.
    Command { command: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Needs {
    pub min_level: Option<AccessLevel>,
    #[serde(default)]
    pub apps: Vec<String>,
    #[serde(default)]
    pub install_packages: bool,
    /// Only run on this machine.
    pub machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub kind: JobKind,
    pub workspace: WorkspaceSource,
    #[serde(default)]
    pub needs: Needs,
    pub login: LoginMode,
    #[serde(default)]
    pub priority: Priority,
    /// Names of secrets the job needs; values are sealed per worker at run time.
    #[serde(default)]
    pub secret_names: Vec<String>,
    /// Kill the job after this many minutes.
    #[serde(default = "default_max_minutes")]
    pub max_minutes: u32,
    /// Extra files to bring back with the result even if .gitignore skips them
    /// (build outputs such as `app/build/outputs/**/*.apk`). Relative globs.
    #[serde(default)]
    pub collect: Vec<String>,
    /// Ports the job serves (a dev server…) that the requester reaches through
    /// the team server, e.g. `localhost:3000` on their laptop.
    #[serde(default)]
    pub ports: Vec<u16>,
}

/// A port-forwarding request from the team server to the machine running a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TunnelOpen {
    pub conn: String,
    pub port: u16,
}

/// A `collect` pattern must stay inside the job's folder.
pub fn valid_collect_pattern(p: &str) -> bool {
    let p = p.trim();
    !p.is_empty() && p.len() <= 200 && !p.starts_with('/') && !p.starts_with('~') && !p.contains('\\') && !p.split('/').any(|c| c == "..")
}

fn default_max_minutes() -> u32 {
    30
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    WaitingConfirm,
    Done,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::WaitingConfirm => "waiting_confirm",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => JobStatus::Queued,
            "running" => JobStatus::Running,
            "waiting_confirm" => JobStatus::WaitingConfirm,
            "done" => JobStatus::Done,
            "failed" => JobStatus::Failed,
            "cancelled" => JobStatus::Cancelled,
            _ => return None,
        })
    }
    pub fn is_final(&self) -> bool {
        matches!(self, JobStatus::Done | JobStatus::Failed | JobStatus::Cancelled)
    }
}

/// Safety tag for a tool call or action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTag {
    Safe,
    Repeatable,
    OnceOnly,
}

/// Something that happened inside a running job. Written to the local
/// journal first, then sent to the coordinator with the lease epoch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    Progress { text: String },
    Output { stream: String, data: String },
    ToolCall { name: String, detail: String, tag: ToolTag },
    Checkpoint { git_ref: Option<String>, note: String },
    OnceOnlyIntent { action: String },
    OnceOnlyDone { action: String },
    Flagged { command: String, reason: String },
    Finished { ok: bool, result: String, exit_code: Option<i32>, cost_usd: Option<f64> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobEvent {
    pub job_id: String,
    pub epoch: u64,
    /// Per-job, per-epoch sequence assigned by the worker.
    pub seq: u64,
    pub at_ms: u64,
    pub kind: EventKind,
}

/// A job handed to a worker under a numbered lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Assignment {
    pub job_id: String,
    pub epoch: u64,
    pub requester: String,
    pub spec: JobSpec,
    /// Last checkpoint note from a previous lease, if this is a resume.
    pub resume_note: Option<String>,
    pub resume_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Revoke {
    pub job_id: String,
    pub epoch: u64,
    pub reason: String,
}

/// Worker asks the requester for secrets; the requester seals them to the worker key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretRequest {
    pub job_id: String,
    pub worker_public_key: String,
    pub names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretDelivery {
    pub job_id: String,
    /// base64 sealed box of a JSON map name -> value.
    pub sealed: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub telemetry: Telemetry,
    pub manifest: Option<Manifest>,
    /// Whether this machine accepts new jobs right now (capacity + owner rules).
    pub available: bool,
    /// Jobs this machine believes it is running.
    pub running: Vec<LeaseRef>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseRef {
    pub job_id: String,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct HeartbeatResponse {
    pub assignments: Vec<Assignment>,
    pub revoke: Vec<Revoke>,
    /// Jobs this machine's owner moved elsewhere: hand off with progress, like a pause.
    #[serde(default)]
    pub handoff: Vec<Revoke>,
    pub secret_requests: Vec<SecretRequest>,
    pub secret_deliveries: Vec<SecretDelivery>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventsResponse {
    pub accepted: usize,
    /// True when the lease epoch is stale: stop working on this job.
    pub fenced: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InboxMessage {
    pub id: i64,
    pub at_ms: u64,
    pub from: String,
    pub to: String,
    pub kind: String,
    pub text: String,
    pub job_id: Option<String>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_levels_are_ordered() {
        assert!(AccessLevel::L1 < AccessLevel::L2);
        assert!(AccessLevel::L2 < AccessLevel::L3);
    }

    #[test]
    fn priorities_are_ordered() {
        assert!(Priority::Urgent > Priority::Normal);
        assert!(Priority::Normal > Priority::Background);
    }

    #[test]
    fn job_status_round_trips() {
        for s in [
            JobStatus::Queued,
            JobStatus::Running,
            JobStatus::WaitingConfirm,
            JobStatus::Done,
            JobStatus::Failed,
            JobStatus::Cancelled,
        ] {
            assert_eq!(JobStatus::parse(s.as_str()), Some(s));
        }
        assert!(JobStatus::parse("nope").is_none());
        assert!(JobStatus::Done.is_final());
        assert!(!JobStatus::Running.is_final());
    }

    #[test]
    fn job_spec_json_defaults() {
        let spec: JobSpec = serde_json::from_str(
            r#"{"kind":{"type":"command","command":"npm test"},
                "workspace":{"type":"empty"},"login":"org_key"}"#,
        )
        .unwrap();
        assert_eq!(spec.priority, Priority::Normal);
        assert_eq!(spec.max_minutes, 30);
        assert!(spec.collect.is_empty(), "older clients send no collect list");
        assert!(valid_collect_pattern("app/build/outputs/**/*.apk"));
        for bad in ["/etc/passwd", "../x", "a/../../b", "~/.ssh/id_rsa", ""] {
            assert!(!valid_collect_pattern(bad), "{bad}");
        }
        assert!(spec.secret_names.is_empty());
        assert_eq!(spec.needs, Needs::default());
    }

    #[test]
    fn event_kind_is_tagged() {
        let e = EventKind::Progress { text: "hi".into() };
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["type"], "progress");
    }
}
