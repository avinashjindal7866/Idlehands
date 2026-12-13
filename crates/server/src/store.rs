//! Coordinator state and rules, on SQLite. Synchronous and transport-free so the
//! important behaviour (leases, fencing, requeue, fairness) is unit-testable.

use crate::scheduler::{self, MachineView, QueuedJob};
use idlehands_proto::*;
use rand::{Rng, distributions::Alphanumeric};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct ApiErr {
    pub status: u16,
    pub msg: String,
}

impl ApiErr {
    pub fn new(status: u16, msg: impl Into<String>) -> Self {
        Self { status, msg: msg.into() }
    }
}

impl From<rusqlite::Error> for ApiErr {
    fn from(e: rusqlite::Error) -> Self {
        ApiErr::new(500, format!("database error: {e}"))
    }
}

impl From<serde_json::Error> for ApiErr {
    fn from(e: serde_json::Error) -> Self {
        ApiErr::new(500, format!("json error: {e}"))
    }
}

pub type R<T> = Result<T, ApiErr>;

#[derive(Debug, Clone, Serialize)]
pub struct Device {
    pub id: String,
    pub user: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TeamInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Member {
    pub name: String,
    pub admin: bool,
    pub machines: usize,
    pub online: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Paired {
    pub device_id: String,
    pub token: String,
    pub user: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobRow {
    pub id: String,
    pub requester: String,
    pub origin_device: Option<String>,
    pub spec: JobSpec,
    pub status: JobStatus,
    pub machine: Option<String>,
    pub machine_name: Option<String>,
    pub epoch: u64,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    pub result: Option<String>,
    pub exit_code: Option<i32>,
    pub cost_usd: Option<f64>,
    pub resume_note: Option<String>,
    pub resume_ref: Option<String>,
    pub once_pending: Option<String>,
    pub waiting_reason: Option<String>,
}

/// A job running on a machine, as its owner and teammates see it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RunningHere {
    pub id: String,
    pub requester: String,
    pub title: String,
    pub started_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MachineInfo {
    pub id: String,
    pub name: String,
    pub user: String,
    pub online: bool,
    pub available: bool,
    pub last_seen_ms: u64,
    pub telemetry: Telemetry,
    pub manifest: Option<Manifest>,
    pub running_jobs: Vec<String>,
    /// Who is using this machine right now, and for what.
    pub running: Vec<RunningHere>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoredEvent {
    pub id: i64,
    pub recovered: bool,
    #[serde(flatten)]
    pub event: JobEvent,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub status: String,
    pub owner: Option<String>,
    pub created_by: String,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub id: i64,
    pub at_ms: u64,
    pub user: String,
    pub topic: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct UsageReport {
    /// "2026-12", or None for all time.
    pub month: Option<String>,
    pub by_requester: Vec<UsageRow>,
    pub by_login: Vec<UsageRow>,
    pub lent_by_machine: Vec<UsageRow>,
    /// Each person's give and take: what they borrowed, what their machines lent.
    pub people: Vec<PersonUsage>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AuditEntry {
    pub id: i64,
    pub at_ms: u64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PersonUsage {
    pub name: String,
    pub borrowed_jobs: i64,
    pub borrowed_minutes: f64,
    pub lent_jobs: i64,
    pub lent_minutes: f64,
    pub cost_usd: f64,
}

fn j_once_note(j: &Option<JobRow>) -> &str {
    j.as_ref().and_then(|j| j.once_pending.as_deref()).unwrap_or("")
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "2026-12" → [start, end) in ms, UTC.
pub fn month_range(month: &str) -> Option<(u64, u64)> {
    let (y, m) = month.split_once('-')?;
    let (y, m): (i64, i64) = (y.parse().ok()?, m.parse().ok()?);
    if !(1..=12).contains(&m) || !(1970..=9999).contains(&y) || month.len() != 7 {
        return None;
    }
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    Some(((days_from_civil(y, m, 1) * 86_400_000) as u64, (days_from_civil(ny, nm, 1) * 86_400_000) as u64))
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageRow {
    pub key: String,
    pub jobs: i64,
    pub cost_usd: f64,
}

pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn rand_token(n: usize) -> String {
    rand::thread_rng().sample_iter(&Alphanumeric).take(n).map(char::from).collect()
}

/// Pairing codes are read off one screen and typed on another, so they use no
/// look-alike characters (no 0/O, 1/I/L, U/V) and are shown as XXXXX-XXXXX.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTWXYZ23456789";

fn pairing_code() -> String {
    let mut rng = rand::thread_rng();
    let c: String = (0..10).map(|_| CODE_ALPHABET[rng.gen_range(0..CODE_ALPHABET.len())] as char).collect();
    format!("{}-{}", &c[..5], &c[5..])
}

/// What we hash: upper case, without the dash or spaces people may add.
fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_uppercase()
}

fn day_of(now: u64) -> i64 {
    (now / 86_400_000) as i64
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

const RESERVED_USERS: &[&str] = &["all", "idlehands", "system", "unknown"];

pub struct Store {
    conn: Connection,
    pub offline_ms: u64,
    pub default_limit: usize,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode=WAL;
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS users(
  name TEXT PRIMARY KEY, max_running INTEGER, created_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS invites(
  code_hash TEXT PRIMARY KEY, user TEXT NOT NULL, expires_ms INTEGER NOT NULL, used INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS devices(
  id TEXT PRIMARY KEY, user TEXT NOT NULL, name TEXT NOT NULL, token_hash TEXT NOT NULL UNIQUE,
  public_key TEXT NOT NULL, manifest_json TEXT, telemetry_json TEXT, available INTEGER NOT NULL DEFAULT 0,
  last_seen_ms INTEGER NOT NULL DEFAULT 0, created_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS jobs(
  id TEXT PRIMARY KEY, requester TEXT NOT NULL, origin_device TEXT, spec_json TEXT NOT NULL,
  status TEXT NOT NULL, priority INTEGER NOT NULL, login TEXT NOT NULL, machine TEXT, previous_machine TEXT,
  epoch INTEGER NOT NULL DEFAULT 0, created_ms INTEGER NOT NULL, started_ms INTEGER, finished_ms INTEGER,
  result TEXT, exit_code INTEGER, cost_usd REAL, resume_note TEXT, resume_ref TEXT, once_pending TEXT,
  waiting_reason TEXT, ran_on_user TEXT);
CREATE INDEX IF NOT EXISTS jobs_status ON jobs(status);
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY AUTOINCREMENT, job_id TEXT NOT NULL, epoch INTEGER NOT NULL, seq INTEGER NOT NULL,
  at_ms INTEGER NOT NULL, kind_json TEXT NOT NULL, recovered INTEGER NOT NULL DEFAULT 0,
  UNIQUE(job_id, epoch, seq));
CREATE TABLE IF NOT EXISTS messages(
  id INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL, from_user TEXT NOT NULL, to_user TEXT NOT NULL,
  kind TEXT NOT NULL, text TEXT NOT NULL, job_id TEXT);
CREATE TABLE IF NOT EXISTS tasks(
  id TEXT PRIMARY KEY, title TEXT NOT NULL, status TEXT NOT NULL, owner TEXT, created_by TEXT NOT NULL,
  summary TEXT, created_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS findings(
  id INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL, user TEXT NOT NULL, topic TEXT NOT NULL, text TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS secret_requests(
  job_id TEXT NOT NULL, epoch INTEGER NOT NULL, requester TEXT NOT NULL, worker_device TEXT NOT NULL,
  worker_public_key TEXT NOT NULL, names_json TEXT NOT NULL, sealed TEXT, fetched INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(job_id, epoch));
CREATE TABLE IF NOT EXISTS host_usage(
  device_id TEXT NOT NULL, day INTEGER NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(device_id, day));
CREATE TABLE IF NOT EXISTS team(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS audit(
  id INTEGER PRIMARY KEY AUTOINCREMENT, at_ms INTEGER NOT NULL, actor TEXT NOT NULL, action TEXT NOT NULL,
  target TEXT NOT NULL, detail TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS web_tokens(token_hash TEXT PRIMARY KEY, user TEXT NOT NULL, expires_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS evictions(
  job_id TEXT NOT NULL, device_id TEXT NOT NULL, by_user TEXT NOT NULL, at_ms INTEGER NOT NULL,
  delivered INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(job_id, device_id));
CREATE TABLE IF NOT EXISTS blobs(
  id TEXT PRIMARY KEY, size INTEGER NOT NULL, owner TEXT NOT NULL, created_ms INTEGER NOT NULL);
"#;

impl Store {
    pub fn open(path: &Path) -> R<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> R<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> R<Self> {
        conn.execute_batch(SCHEMA)?;
        // Older databases: users gained an `admin` flag.
        let has_admin: bool = conn.prepare("SELECT 1 FROM pragma_table_info('users') WHERE name='admin'")?.exists([])?;
        if !has_admin {
            conn.execute_batch("ALTER TABLE users ADD COLUMN admin INTEGER NOT NULL DEFAULT 0")?;
        }
        Ok(Self { conn, offline_ms: 90_000, default_limit: 3 })
    }

    // ---------- audit ----------

    /// Record something an admin may need to account for later. Never fails the action.
    fn audit(&self, now: u64, actor: &str, action: &str, target: &str, detail: &str) {
        let _ = self.conn.execute(
            "INSERT INTO audit(at_ms, actor, action, target, detail) VALUES (?1,?2,?3,?4,?5)",
            params![now as i64, actor, action, target, detail],
        );
    }

    /// Newest first. Admins only (checked by the caller).
    pub fn audit_log(&self, limit: usize, before: Option<i64>) -> R<Vec<AuditEntry>> {
        let mut st = self.conn.prepare(
            "SELECT id, at_ms, actor, action, target, detail FROM audit WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![before.unwrap_or(i64::MAX), limit.min(1000) as i64], |r| {
            Ok(AuditEntry { id: r.get(0)?, at_ms: r.get::<_, i64>(1)? as u64, actor: r.get(2)?, action: r.get(3)?, target: r.get(4)?, detail: r.get(5)? })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---------- team ----------

    /// The team's stable id and display name (the id is created on first use).
    pub fn team(&self) -> R<TeamInfo> {
        let get = |k: &str| -> R<Option<String>> {
            Ok(self.conn.query_row("SELECT value FROM team WHERE key=?1", params![k], |r| r.get(0)).optional()?)
        };
        let id = match get("id")? {
            Some(id) => id,
            None => {
                let id = format!("team-{}", rand_token(10).to_lowercase());
                self.conn.execute("INSERT OR IGNORE INTO team(key, value) VALUES ('id', ?1)", params![id])?;
                get("id")?.unwrap_or(id)
            }
        };
        Ok(TeamInfo { id, name: get("name")?.unwrap_or_else(|| "My team".into()) })
    }

    pub fn set_team_name(&self, name: &str) -> R<()> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 60 {
            return Err(ApiErr::new(400, "team name must be 1-60 characters"));
        }
        self.conn.execute("INSERT INTO team(key, value) VALUES ('name', ?1) ON CONFLICT(key) DO UPDATE SET value=?1", params![name])?;
        Ok(())
    }

    pub fn set_admin(&self, user: &str, admin: bool, now: u64) -> R<()> {
        self.ensure_user(user, now)?;
        self.conn.execute("UPDATE users SET admin=?2 WHERE name=?1", params![user, admin as i64])?;
        self.audit(now, "server", if admin { "made_admin" } else { "removed_admin" }, user, "");
        Ok(())
    }

    pub fn is_admin(&self, user: &str) -> R<bool> {
        Ok(self.conn.query_row("SELECT admin FROM users WHERE name=?1", params![user], |r| r.get::<_, i64>(0)).optional()?.unwrap_or(0) != 0)
    }

    /// People on the team with their machine counts.
    pub fn members(&self, now: u64) -> R<Vec<Member>> {
        let mut st = self.conn.prepare(
            "SELECT u.name, u.admin, COUNT(d.id), COALESCE(SUM(CASE WHEN d.last_seen_ms >= ?1 THEN 1 ELSE 0 END), 0)
             FROM users u LEFT JOIN devices d ON d.user = u.name GROUP BY u.name ORDER BY u.admin DESC, u.name",
        )?;
        let cutoff = now.saturating_sub(self.offline_ms) as i64;
        let rows = st.query_map(params![cutoff], |r| {
            Ok(Member { name: r.get(0)?, admin: r.get::<_, i64>(1)? != 0, machines: r.get::<_, i64>(2)? as usize, online: r.get::<_, i64>(3)? as usize })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// An admin invites someone (new or existing) to pair a machine.
    pub fn invite_by(&self, inviter: &str, user: &str, ttl_ms: u64, now: u64) -> R<String> {
        if !self.is_admin(inviter)? {
            return Err(ApiErr::new(403, "only team admins can invite people"));
        }
        let code = self.create_invite(user, ttl_ms, now)?;
        self.audit(now, inviter, "invited", user, "one-time code, 24 h");
        Ok(code)
    }

    /// After a coordinator restart, give every machine a fresh heartbeat window
    /// instead of treating them all as offline (which would move running jobs).
    pub fn startup_grace(&self, now: u64) -> R<usize> {
        Ok(self.conn.execute("UPDATE devices SET last_seen_ms=?1 WHERE last_seen_ms > 0", params![now as i64])?)
    }

    // ---------- users, invites, devices ----------

    pub fn ensure_user(&self, name: &str, now: u64) -> R<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO users(name, max_running, created_ms) VALUES (?1, NULL, ?2)",
            params![name, now as i64],
        )?;
        Ok(())
    }

    pub fn set_limit(&self, user: &str, max_running: usize, now: u64) -> R<()> {
        self.ensure_user(user, now)?;
        self.conn.execute("UPDATE users SET max_running=?2 WHERE name=?1", params![user, max_running as i64])?;
        Ok(())
    }

    pub fn create_invite(&self, user: &str, ttl_ms: u64, now: u64) -> R<String> {
        if user.trim().is_empty() || user.len() > 40 || !user.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err(ApiErr::new(400, "user names may contain letters, digits, - and _ (max 40)"));
        }
        if RESERVED_USERS.contains(&user.to_ascii_lowercase().as_str()) {
            return Err(ApiErr::new(400, format!("\"{user}\" is reserved")));
        }
        self.ensure_user(user, now)?;
        let code = pairing_code();
        self.conn.execute(
            "INSERT INTO invites(code_hash, user, expires_ms) VALUES (?1, ?2, ?3)",
            params![sha256_hex(&normalize_code(&code)), user, (now + ttl_ms) as i64],
        )?;
        Ok(code)
    }

    pub fn pair(&self, code: &str, device_name: &str, public_key: &str, now: u64) -> R<Paired> {
        let row: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT user, expires_ms, used FROM invites WHERE code_hash=?1",
                params![sha256_hex(&normalize_code(code))],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (user, expires, used) = row.ok_or_else(|| ApiErr::new(401, "unknown pairing code"))?;
        if used != 0 {
            return Err(ApiErr::new(401, "pairing code already used"));
        }
        if (expires as u64) < now {
            return Err(ApiErr::new(401, "pairing code expired"));
        }
        if public_key.len() < 40 {
            return Err(ApiErr::new(400, "public_key missing"));
        }
        self.conn.execute("UPDATE invites SET used=1 WHERE code_hash=?1", params![sha256_hex(&normalize_code(code))])?;
        let device_id = format!("{}-{}", sanitize(device_name), rand_token(4).to_lowercase());
        let token = rand_token(48);
        self.conn.execute(
            "INSERT INTO devices(id, user, name, token_hash, public_key, created_ms) VALUES (?1,?2,?3,?4,?5,?6)",
            params![device_id, user, device_name, sha256_hex(&token), public_key, now as i64],
        )?;
        self.audit(now, &user, "machine_joined", &device_id, device_name);
        Ok(Paired { device_id, token, user })
    }

    /// A read-only browser token for the web dashboard (expires; never sends work).
    pub fn create_web_token(&self, user: &str, ttl_ms: u64, now: u64) -> R<String> {
        self.conn.execute("DELETE FROM web_tokens WHERE expires_ms < ?1", params![now as i64])?;
        let token = format!("w_{}", rand_token(40));
        self.conn.execute("INSERT INTO web_tokens(token_hash, user, expires_ms) VALUES (?1,?2,?3)", params![sha256_hex(&token), user, (now + ttl_ms) as i64])?;
        Ok(token)
    }

    /// The user of a valid, unexpired web token.
    pub fn auth_web(&self, token: &str, now: u64) -> R<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT user FROM web_tokens WHERE token_hash=?1 AND expires_ms >= ?2", params![sha256_hex(token), now as i64], |r| r.get(0))
            .optional()?)
    }

    pub fn auth(&self, token: &str) -> R<Option<Device>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, user, name FROM devices WHERE token_hash=?1",
                params![sha256_hex(token)],
                |r| Ok(Device { id: r.get(0)?, user: r.get(1)?, name: r.get(2)? }),
            )
            .optional()?)
    }

    fn device_name(&self, id: &str) -> R<String> {
        Ok(self
            .conn
            .query_row("SELECT name FROM devices WHERE id=?1", params![id], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| id.to_string()))
    }

    fn device_user(&self, id: &str) -> R<Option<String>> {
        Ok(self.conn.query_row("SELECT user FROM devices WHERE id=?1", params![id], |r| r.get(0)).optional()?)
    }

    // ---------- machines ----------

    fn machine_views(&self, now: u64) -> R<Vec<MachineView>> {
        let mut running: HashMap<String, usize> = HashMap::new();
        {
            let mut st = self.conn.prepare("SELECT machine, COUNT(*) FROM jobs WHERE status='running' GROUP BY machine")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (m, c) = row?;
                if let Some(m) = m {
                    running.insert(m, c as usize);
                }
            }
        }
        let day = day_of(now);
        let mut st = self.conn.prepare(
            "SELECT d.id, d.user, d.manifest_json, d.telemetry_json, d.available, d.last_seen_ms,
                    COALESCE((SELECT count FROM host_usage h WHERE h.device_id=d.id AND h.day=?1), 0)
             FROM devices d",
        )?;
        let rows = st.query_map(params![day], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, user, man, tel, avail, seen, host) = row?;
            out.push(MachineView {
                running_jobs: running.get(&id).copied().unwrap_or(0),
                id,
                user,
                manifest: man.and_then(|s| serde_json::from_str(&s).ok()),
                telemetry: tel.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                available: avail != 0,
                online: now.saturating_sub(seen as u64) <= self.offline_ms,
                host_jobs_today: host as u32,
            });
        }
        Ok(out)
    }

    pub fn machines(&self, now: u64) -> R<Vec<MachineInfo>> {
        let mut st = self.conn.prepare(
            "SELECT id, name, user, available, last_seen_ms, telemetry_json, manifest_json FROM devices ORDER BY name",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, name, user, avail, seen, tel, man) = row?;
            let mut js = self.conn.prepare("SELECT id, requester, spec_json, started_ms FROM jobs WHERE status='running' AND machine=?1 ORDER BY started_ms")?;
            let running: Vec<RunningHere> = js
                .query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?)))?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .map(|(id, requester, spec, started)| {
                    let title = serde_json::from_str::<JobSpec>(&spec)
                        .map(|s| match s.kind {
                            JobKind::Command { command } => command,
                            JobKind::Agent { prompt, .. } => prompt,
                        })
                        .unwrap_or_default();
                    RunningHere { id, requester, title: truncate(title.lines().next().unwrap_or(""), 80), started_ms: started.map(|t| t as u64) }
                })
                .collect();
            let running_jobs = running.iter().map(|r| r.id.clone()).collect();
            out.push(MachineInfo {
                online: now.saturating_sub(seen as u64) <= self.offline_ms,
                id,
                name,
                user,
                available: avail != 0,
                last_seen_ms: seen as u64,
                telemetry: tel.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                manifest: man.and_then(|s| serde_json::from_str(&s).ok()),
                running_jobs,
                running,
            });
        }
        Ok(out)
    }

    pub fn heartbeat(&self, dev: &Device, req: &HeartbeatRequest, now: u64) -> R<HeartbeatResponse> {
        let tel = serde_json::to_string(&req.telemetry)?;
        match &req.manifest {
            Some(m) => self.conn.execute(
                "UPDATE devices SET telemetry_json=?2, manifest_json=?3, available=?4, last_seen_ms=?5 WHERE id=?1",
                params![dev.id, tel, serde_json::to_string(m)?, req.available as i64, now as i64],
            )?,
            None => self.conn.execute(
                "UPDATE devices SET telemetry_json=?2, available=?3, last_seen_ms=?4 WHERE id=?1",
                params![dev.id, tel, req.available as i64, now as i64],
            )?,
        };

        let mut resp = HeartbeatResponse::default();

        // Revoke leases this machine should no longer hold (fencing).
        for lr in &req.running {
            let reason = match self.job(&lr.job_id)? {
                None => Some("job no longer exists".to_string()),
                Some(j) if j.status == JobStatus::Cancelled => Some("cancelled by requester".into()),
                Some(j) if j.status.is_final() => Some("job already finished".into()),
                Some(j) if j.machine.as_deref() != Some(dev.id.as_str()) || j.epoch != lr.epoch => {
                    Some("job moved to another machine (stale lease)".into())
                }
                Some(_) => None,
            };
            if let Some(reason) = reason {
                resp.revoke.push(Revoke { job_id: lr.job_id.clone(), epoch: lr.epoch, reason });
            }
        }

        // Jobs this machine's owner asked to move elsewhere.
        {
            let mut st = self.conn.prepare(
                "SELECT e.job_id, j.epoch, e.by_user FROM evictions e JOIN jobs j ON j.id=e.job_id
                 WHERE e.device_id=?1 AND e.delivered=0 AND j.status='running' AND j.machine=?1",
            )?;
            let rows = st.query_map(params![dev.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?;
            for row in rows {
                let (job_id, epoch, by) = row?;
                resp.handoff.push(Revoke { job_id, epoch: epoch as u64, reason: format!("{by}, the owner of this machine, needs it") });
            }
            for h in &resp.handoff {
                self.conn.execute("UPDATE evictions SET delivered=1 WHERE job_id=?1 AND device_id=?2", params![h.job_id, dev.id])?;
            }
        }

        // Scheduling pass: assign only the pairs that land on this machine.
        let queue = self.queued_jobs()?;
        if !queue.is_empty() {
            let machines = self.machine_views(now)?;
            let running_per_user = self.running_per_user()?;
            let limits = self.limits()?;
            let plan = scheduler::plan(&queue, &machines, &running_per_user, &limits, self.default_limit);
            for (job_id, machine) in &plan {
                if machine == &dev.id {
                    resp.assignments.push(self.assign(job_id, dev, now)?);
                }
            }
            let planned: Vec<&String> = plan.iter().map(|(j, _)| j).collect();
            for q in queue.iter().filter(|q| !planned.contains(&&q.id)) {
                let reason = scheduler::waiting_reason(q, &machines);
                self.conn.execute("UPDATE jobs SET waiting_reason=?2 WHERE id=?1", params![q.id, reason])?;
            }
        }

        // Secrets this user's device should seal for workers.
        {
            let mut st = self.conn.prepare(
                "SELECT job_id, worker_public_key, names_json FROM secret_requests WHERE requester=?1 AND sealed IS NULL",
            )?;
            let rows = st.query_map(params![dev.user], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?;
            for row in rows {
                let (job_id, key, names) = row?;
                resp.secret_requests.push(SecretRequest {
                    job_id,
                    worker_public_key: key,
                    names: serde_json::from_str(&names).unwrap_or_default(),
                });
            }
        }
        // Sealed secrets waiting for this worker.
        {
            let mut st = self.conn.prepare(
                "SELECT s.job_id, s.sealed FROM secret_requests s JOIN jobs j ON j.id=s.job_id
                 WHERE s.worker_device=?1 AND s.sealed IS NOT NULL AND s.fetched=0 AND j.epoch=s.epoch",
            )?;
            let rows = st.query_map(params![dev.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (job_id, sealed) = row?;
                resp.secret_deliveries.push(SecretDelivery { job_id, sealed });
            }
            for d in &resp.secret_deliveries {
                self.conn.execute(
                    "UPDATE secret_requests SET fetched=1 WHERE job_id=?1 AND worker_device=?2",
                    params![d.job_id, dev.id],
                )?;
            }
        }
        Ok(resp)
    }

    fn assign(&self, job_id: &str, dev: &Device, now: u64) -> R<Assignment> {
        self.conn.execute(
            "UPDATE jobs SET status='running', machine=?2, epoch=epoch+1, started_ms=COALESCE(started_ms, ?3),
                    waiting_reason=NULL, ran_on_user=?4 WHERE id=?1",
            params![job_id, dev.id, now as i64, dev.user],
        )?;
        let j = self.job(job_id)?.ok_or_else(|| ApiErr::new(500, "job vanished"))?;
        if j.spec.login == LoginMode::HostAccount && dev.user != j.requester {
            self.conn.execute(
                "INSERT INTO host_usage(device_id, day, count) VALUES (?1, ?2, 1)
                 ON CONFLICT(device_id, day) DO UPDATE SET count=count+1",
                params![dev.id, day_of(now)],
            )?;
            self.audit(now, &j.requester, "used_host_account", &j.id, &format!("{}'s AI account on {}", dev.user, dev.name));
        }
        let verb = if j.epoch > 1 { "resumed" } else { "started" };
        self.post_message("idlehands", &j.requester, "job", &format!("{} {verb} on {}", j.id, dev.name), Some(&j.id), now)?;
        Ok(Assignment {
            job_id: j.id,
            epoch: j.epoch,
            requester: j.requester,
            spec: j.spec,
            resume_note: j.resume_note,
            resume_ref: j.resume_ref,
        })
    }

    fn avoided(&self, job_id: &str) -> R<Vec<String>> {
        let mut st = self.conn.prepare("SELECT device_id FROM evictions WHERE job_id=?1")?;
        Ok(st.query_map(params![job_id], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    fn queued_jobs(&self) -> R<Vec<QueuedJob>> {
        let mut st = self.conn.prepare(
            "SELECT id, requester, origin_device, spec_json, created_ms, previous_machine FROM jobs WHERE status='queued'",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut out: Vec<QueuedJob> = Vec::new();
        for row in rows {
            let (id, requester, origin_device, spec, created, prev) = row?;
            out.push(QueuedJob {
                id,
                requester,
                origin_device,
                spec: serde_json::from_str(&spec)?,
                created_ms: created as u64,
                previous_machine: prev,
                avoid: vec![],
            });
        }
        for q in out.iter_mut() {
            q.avoid = self.avoided(&q.id)?;
        }
        Ok(out)
    }

    fn running_per_user(&self) -> R<HashMap<String, usize>> {
        let mut st = self.conn.prepare("SELECT requester, COUNT(*) FROM jobs WHERE status='running' GROUP BY requester")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn limits(&self) -> R<HashMap<String, usize>> {
        let mut st = self.conn.prepare("SELECT name, max_running FROM users WHERE max_running IS NOT NULL")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---------- jobs ----------

    pub fn submit(&self, dev: &Device, spec: JobSpec, now: u64) -> R<String> {
        match &spec.kind {
            JobKind::Agent { prompt, .. } if prompt.trim().is_empty() => return Err(ApiErr::new(400, "prompt required")),
            JobKind::Command { command } if command.trim().is_empty() => return Err(ApiErr::new(400, "command required")),
            _ => {}
        }
        if let WorkspaceSource::Snapshot { blob, .. } = &spec.workspace {
            if !self.blob_exists(blob)? {
                return Err(ApiErr::new(400, "snapshot blob not found: upload it first"));
            }
        }
        let id = format!("job-{}", rand_token(8).to_lowercase());
        self.conn.execute(
            "INSERT INTO jobs(id, requester, origin_device, spec_json, status, priority, login, created_ms)
             VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6, ?7)",
            params![
                id,
                dev.user,
                dev.id,
                serde_json::to_string(&spec)?,
                spec.priority as i64,
                serde_json::to_value(spec.login)?.as_str().unwrap_or("").to_string(),
                now as i64
            ],
        )?;
        Ok(id)
    }

    pub fn job(&self, id: &str) -> R<Option<JobRow>> {
        let row = self
            .conn
            .query_row(
                "SELECT j.id, j.requester, j.origin_device, j.spec_json, j.status, j.machine, d.name, j.epoch, j.created_ms,
                        j.started_ms, j.finished_ms, j.result, j.exit_code, j.cost_usd, j.resume_note, j.resume_ref,
                        j.once_pending, j.waiting_reason
                 FROM jobs j LEFT JOIN devices d ON d.id=j.machine WHERE j.id=?1",
                params![id],
                row_to_job,
            )
            .optional()?;
        row.transpose()
    }

    pub fn jobs_for(&self, user: &str, limit: usize) -> R<Vec<JobRow>> {
        let mut st = self.conn.prepare(
            "SELECT j.id, j.requester, j.origin_device, j.spec_json, j.status, j.machine, d.name, j.epoch, j.created_ms,
                    j.started_ms, j.finished_ms, j.result, j.exit_code, j.cost_usd, j.resume_note, j.resume_ref,
                    j.once_pending, j.waiting_reason
             FROM jobs j LEFT JOIN devices d ON d.id=j.machine WHERE j.requester=?1 ORDER BY j.created_ms DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![user, limit as i64], row_to_job)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r??);
        }
        Ok(out)
    }

    /// Accept events from a worker. Current lease → applied. Stale lease →
    /// kept as "recovered" history only, and the worker is told it is fenced.
    pub fn post_events(&self, dev: &Device, job_id: &str, epoch: u64, events: &[JobEvent], now: u64) -> R<EventsResponse> {
        let j = self.job(job_id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
        let current = j.machine.as_deref() == Some(dev.id.as_str()) && j.epoch == epoch && j.status == JobStatus::Running;
        if !current {
            let mut n = 0;
            for e in events.iter().filter(|e| e.job_id == job_id) {
                n += self.conn.execute(
                    "INSERT OR IGNORE INTO events(job_id, epoch, seq, at_ms, kind_json, recovered) VALUES (?1,?2,?3,?4,?5,1)",
                    params![job_id, epoch as i64, e.seq as i64, e.at_ms as i64, serde_json::to_string(&e.kind)?],
                )?;
            }
            if n > 0 {
                self.post_message(
                    "idlehands",
                    &j.requester,
                    "job",
                    &format!("{job_id}: recovered {n} late step(s) from {} (it was offline; the job had already moved on)", dev.name),
                    Some(job_id),
                    now,
                )?;
            }
            return Ok(EventsResponse { accepted: n, fenced: true });
        }
        let mut accepted = 0;
        for e in events.iter().filter(|e| e.job_id == job_id) {
            let inserted = self.conn.execute(
                "INSERT OR IGNORE INTO events(job_id, epoch, seq, at_ms, kind_json) VALUES (?1,?2,?3,?4,?5)",
                params![job_id, epoch as i64, e.seq as i64, e.at_ms as i64, serde_json::to_string(&e.kind)?],
            )?;
            if inserted == 0 {
                continue; // duplicate resend from the journal
            }
            accepted += 1;
            self.apply_event(&j, dev, &e.kind, now)?;
        }
        Ok(EventsResponse { accepted, fenced: false })
    }

    fn apply_event(&self, j: &JobRow, dev: &Device, kind: &EventKind, now: u64) -> R<()> {
        match kind {
            EventKind::Checkpoint { git_ref, note } => {
                self.conn.execute(
                    "UPDATE jobs SET resume_note=?2, resume_ref=COALESCE(?3, resume_ref) WHERE id=?1",
                    params![j.id, note, git_ref],
                )?;
            }
            EventKind::OnceOnlyIntent { action } => {
                self.conn.execute("UPDATE jobs SET once_pending=?2 WHERE id=?1", params![j.id, action])?;
            }
            EventKind::OnceOnlyDone { .. } => {
                self.conn.execute("UPDATE jobs SET once_pending=NULL WHERE id=?1", params![j.id])?;
            }
            EventKind::Flagged { command, reason } => {
                self.post_message(
                    "idlehands",
                    &j.requester,
                    "job",
                    &format!("{}: blocked a risky command on {}: `{}` ({reason})", j.id, dev.name, truncate(command, 200)),
                    Some(&j.id),
                    now,
                )?;
            }
            EventKind::Finished { ok, result, exit_code, cost_usd } => {
                let status = if *ok { "done" } else { "failed" };
                self.conn.execute(
                    "UPDATE jobs SET status=?2, result=?3, exit_code=?4, cost_usd=?5, finished_ms=?6, once_pending=NULL WHERE id=?1",
                    params![j.id, status, result, exit_code, cost_usd, now as i64],
                )?;
                self.post_message(
                    "idlehands",
                    &j.requester,
                    "job",
                    &format!("{} {status} on {}.\nResult:\n{}", j.id, dev.name, truncate(result, 1500)),
                    Some(&j.id),
                    now,
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn events_after(&self, job_id: &str, after_id: i64, limit: usize) -> R<Vec<StoredEvent>> {
        let mut st = self.conn.prepare(
            "SELECT id, epoch, seq, at_ms, kind_json, recovered FROM events WHERE job_id=?1 AND id>?2 ORDER BY id LIMIT ?3",
        )?;
        let rows = st.query_map(params![job_id, after_id, limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, epoch, seq, at, kind, rec) = row?;
            out.push(StoredEvent {
                id,
                recovered: rec != 0,
                event: JobEvent {
                    job_id: job_id.to_string(),
                    epoch: epoch as u64,
                    seq: seq as u64,
                    at_ms: at as u64,
                    kind: serde_json::from_str(&kind)?,
                },
            });
        }
        Ok(out)
    }

    fn requeue(&self, j: &JobRow, from_device: &str, why: &str, note: Option<&str>, now: u64) -> R<()> {
        let status = if j.once_pending.is_some() { "waiting_confirm" } else { "queued" };
        self.conn.execute(
            "UPDATE jobs SET status=?2, machine=NULL, previous_machine=?3, resume_note=COALESCE(?4, resume_note) WHERE id=?1",
            params![j.id, status, from_device, note],
        )?;
        let name = self.device_name(from_device)?;
        let mut text = format!("{} paused on {name} ({why}).", j.id);
        if let Some(n) = note.or(j.resume_note.as_deref()) {
            text.push_str(&format!("\nProgress so far: {}", truncate(n, 800)));
        }
        if let Some(action) = &j.once_pending {
            text.push_str(&format!(
                "\nIt was about to do a once-only action ({action}) and may or may not have done it. \
                 Confirm before it continues: `idlehands confirm {} --proceed` or `--cancel`.",
                j.id
            ));
        } else {
            text.push_str(" It will continue on another machine from the last checkpoint.");
        }
        self.post_message("idlehands", &j.requester, "job", &text, Some(&j.id), now)?;
        Ok(())
    }

    pub fn release(&self, dev: &Device, job_id: &str, epoch: u64, reason: &str, note: Option<&str>, now: u64) -> R<()> {
        let j = self.job(job_id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
        if j.machine.as_deref() != Some(dev.id.as_str()) || j.epoch != epoch || j.status != JobStatus::Running {
            return Err(ApiErr::new(409, "stale lease"));
        }
        self.requeue(&j, &dev.id, reason, note, now)
    }

    /// Requeue jobs whose machine stopped sending heartbeats. Returns how many moved.
    pub fn sweep(&self, now: u64) -> R<usize> {
        let cutoff = now.saturating_sub(self.offline_ms) as i64;
        let ids: Vec<(String, String)> = {
            let mut st = self.conn.prepare(
                "SELECT j.id, j.machine FROM jobs j JOIN devices d ON d.id=j.machine
                 WHERE j.status='running' AND d.last_seen_ms < ?1",
            )?;
            st.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?
        };
        for (id, machine) in &ids {
            if let Some(j) = self.job(id)? {
                self.requeue(&j, machine, "machine went offline", None, now)?;
            }
        }
        Ok(ids.len())
    }

    /// The owner of the machine running `job_id` moves it elsewhere. `dev` may be
    /// that machine or another device of the same person.
    pub fn evict(&self, dev: &Device, job_id: &str, now: u64) -> R<()> {
        let j = self.job(job_id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
        if j.status != JobStatus::Running {
            return Err(ApiErr::new(409, format!("job is {}, not running", j.status.as_str())));
        }
        let machine = j.machine.clone().unwrap_or_default();
        let owner: Option<String> = self.conn.query_row("SELECT user FROM devices WHERE id=?1", params![machine], |r| r.get(0)).optional()?;
        if owner.as_deref() != Some(dev.user.as_str()) {
            return Err(ApiErr::new(403, "only the owner of the machine running a job can move it off"));
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO evictions(job_id, device_id, by_user, at_ms, delivered) VALUES (?1, ?2, ?3, ?4, 0)",
            params![job_id, machine, dev.user, now as i64],
        )?;
        self.audit(now, &dev.user, "moved_off", job_id, &self.device_name(&machine)?);
        Ok(())
    }

    pub fn cancel(&self, user: &str, job_id: &str, now: u64) -> R<()> {
        let j = self.job(job_id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
        if j.requester != user {
            return Err(ApiErr::new(403, "only the requester can cancel"));
        }
        if j.status.is_final() {
            return Err(ApiErr::new(409, format!("job already {}", j.status.as_str())));
        }
        self.conn.execute(
            "UPDATE jobs SET status='cancelled', finished_ms=?2 WHERE id=?1",
            params![job_id, now as i64],
        )?;
        self.audit(now, user, "cancelled", job_id, "");
        Ok(())
    }

    pub fn confirm(&self, user: &str, job_id: &str, proceed: bool, now: u64) -> R<()> {
        let j = self.job(job_id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
        if j.requester != user {
            return Err(ApiErr::new(403, "only the requester can confirm"));
        }
        if j.status != JobStatus::WaitingConfirm {
            return Err(ApiErr::new(409, "job is not waiting for confirmation"));
        }
        if proceed {
            let note = format!(
                "{}\n[Requester confirmed continuing. The once-only action \"{}\" was interrupted: check whether it \
                 already happened before doing it again.]",
                j.resume_note.clone().unwrap_or_default(),
                j.once_pending.clone().unwrap_or_default()
            );
            self.conn.execute(
                "UPDATE jobs SET status='queued', once_pending=NULL, resume_note=?2 WHERE id=?1",
                params![job_id, note],
            )?;
        } else {
            self.conn.execute(
                "UPDATE jobs SET status='cancelled', finished_ms=?2 WHERE id=?1",
                params![job_id, now as i64],
            )?;
        }
        self.audit(now, user, if proceed { "confirmed_once_only" } else { "declined_once_only" }, job_id, j_once_note(&self.job(job_id)?));
        Ok(())
    }

    // ---------- secrets ----------

    pub fn secret_request(&self, dev: &Device, job_id: &str, epoch: u64, public_key: &str) -> R<()> {
        let j = self.job(job_id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
        if j.machine.as_deref() != Some(dev.id.as_str()) || j.epoch != epoch {
            return Err(ApiErr::new(409, "stale lease"));
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO secret_requests(job_id, epoch, requester, worker_device, worker_public_key, names_json)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![job_id, epoch as i64, j.requester, dev.id, public_key, serde_json::to_string(&j.spec.secret_names)?],
        )?;
        Ok(())
    }

    pub fn secret_delivery(&self, dev: &Device, job_id: &str, sealed: &str) -> R<()> {
        let n = self.conn.execute(
            "UPDATE secret_requests SET sealed=?3 WHERE job_id=?1 AND requester=?2 AND sealed IS NULL",
            params![job_id, dev.user, sealed],
        )?;
        if n == 0 {
            return Err(ApiErr::new(404, "no pending secret request for this job"));
        }
        let (worker, names): (String, String) = self
            .conn
            .query_row("SELECT worker_device, names_json FROM secret_requests WHERE job_id=?1 AND requester=?2", params![job_id, dev.user], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap_or_default();
        let names: Vec<String> = serde_json::from_str(&names).unwrap_or_default();
        let worker = self.device_name(&worker)?;
        self.audit(now_ms(), &dev.user, "secrets_sent", job_id, &format!("{} sealed to {worker}", names.join(", ")));
        Ok(())
    }

    pub fn worker_public_key(&self, device_id: &str) -> R<Option<String>> {
        Ok(self.conn.query_row("SELECT public_key FROM devices WHERE id=?1", params![device_id], |r| r.get(0)).optional()?)
    }

    // ---------- messages (inbox) ----------

    pub fn post_message(&self, from: &str, to: &str, kind: &str, text: &str, job_id: Option<&str>, now: u64) -> R<i64> {
        self.conn.execute(
            "INSERT INTO messages(at_ms, from_user, to_user, kind, text, job_id) VALUES (?1,?2,?3,?4,?5,?6)",
            params![now as i64, from, to, kind, text, job_id],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn inbox(&self, user: &str, since: i64, limit: usize) -> R<Vec<InboxMessage>> {
        let mut st = self.conn.prepare(
            "SELECT id, at_ms, from_user, to_user, kind, text, job_id FROM messages
             WHERE id>?2 AND from_user != ?1 AND (to_user=?1 OR to_user='all') ORDER BY id LIMIT ?3",
        )?;
        let rows = st.query_map(params![user, since, limit as i64], |r| {
            Ok(InboxMessage {
                id: r.get(0)?,
                at_ms: r.get::<_, i64>(1)? as u64,
                from: r.get(2)?,
                to: r.get(3)?,
                kind: r.get(4)?,
                text: r.get(5)?,
                job_id: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---------- tasks (phase 0) ----------

    pub fn task_create(&self, user: &str, title: &str, id: Option<&str>, now: u64) -> R<Task> {
        if title.trim().is_empty() {
            return Err(ApiErr::new(400, "title required"));
        }
        let id = sanitize(id.unwrap_or(title));
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO tasks(id, title, status, created_by, created_ms) VALUES (?1,?2,'open',?3,?4)",
            params![id, title, user, now as i64],
        )?;
        if n == 0 {
            return Err(ApiErr::new(409, format!("task {id} exists")));
        }
        self.post_message(user, "all", "task", &format!("created task \"{title}\" ({id})"), None, now)?;
        self.task(&id)
    }

    pub fn task(&self, id: &str) -> R<Task> {
        self.conn
            .query_row(
                "SELECT id, title, status, owner, created_by, summary FROM tasks WHERE id=?1",
                params![id],
                |r| {
                    Ok(Task {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        status: r.get(2)?,
                        owner: r.get(3)?,
                        created_by: r.get(4)?,
                        summary: r.get(5)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| ApiErr::new(404, "no such task"))
    }

    pub fn tasks(&self) -> R<Vec<Task>> {
        let mut st = self.conn.prepare("SELECT id FROM tasks ORDER BY created_ms")?;
        let ids: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        ids.iter().map(|id| self.task(id)).collect()
    }

    pub fn task_claim(&self, user: &str, id: &str, now: u64) -> R<Task> {
        let t = self.task(id)?;
        if t.status == "done" {
            return Err(ApiErr::new(409, "task already done"));
        }
        if t.status == "in_progress" && t.owner.as_deref().is_some_and(|o| o != user) {
            return Err(ApiErr::new(409, format!("{} is already working on this", t.owner.unwrap_or_default())));
        }
        self.conn.execute("UPDATE tasks SET status='in_progress', owner=?2 WHERE id=?1", params![id, user])?;
        self.post_message(user, "all", "task", &format!("started working on \"{}\"", t.title), None, now)?;
        self.task(id)
    }

    pub fn task_release(&self, user: &str, id: &str, note: Option<&str>, now: u64) -> R<Task> {
        let t = self.task(id)?;
        self.conn.execute("UPDATE tasks SET status='open', owner=NULL WHERE id=?1", params![id])?;
        let suffix = note.map(|n| format!(": {n}")).unwrap_or_default();
        self.post_message(user, "all", "task", &format!("released \"{}\"{suffix}", t.title), None, now)?;
        self.task(id)
    }

    pub fn task_done(&self, user: &str, id: &str, summary: Option<&str>, now: u64) -> R<Task> {
        let t = self.task(id)?;
        self.conn.execute("UPDATE tasks SET status='done', summary=?2 WHERE id=?1", params![id, summary])?;
        let suffix = summary.map(|n| format!(": {n}")).unwrap_or_default();
        self.post_message(user, "all", "task", &format!("finished \"{}\"{suffix}", t.title), None, now)?;
        self.task(id)
    }

    /// Take a task over; the previous owner gets a STOP message.
    pub fn task_stop(&self, user: &str, id: &str, reason: Option<&str>, now: u64) -> R<(Task, Option<String>)> {
        let t = self.task(id)?;
        let previous = t.owner.clone().filter(|o| o != user);
        self.conn.execute("UPDATE tasks SET status='in_progress', owner=?2 WHERE id=?1", params![id, user])?;
        if let Some(p) = &previous {
            let why = reason.map(|r| format!(" Reason: {r}")).unwrap_or_default();
            self.post_message(
                user,
                p,
                "stop",
                &format!("STOP working on \"{}\" ({id}). {user} is taking it over.{why}", t.title),
                None,
                now,
            )?;
        }
        Ok((self.task(id)?, previous))
    }

    // ---------- findings (phase 0) ----------

    pub fn finding_add(&self, user: &str, topic: &str, text: &str, now: u64) -> R<i64> {
        if text.trim().is_empty() {
            return Err(ApiErr::new(400, "text required"));
        }
        self.conn.execute(
            "INSERT INTO findings(at_ms, user, topic, text) VALUES (?1,?2,?3,?4)",
            params![now as i64, user, topic, text],
        )?;
        let id = self.conn.last_insert_rowid();
        let on = if topic.is_empty() { String::new() } else { format!(" on \"{topic}\"") };
        self.post_message(user, "all", "finding", &format!("shared a finding{on}: {text}"), None, now)?;
        Ok(id)
    }

    pub fn findings_search(&self, query: &str) -> R<Vec<Finding>> {
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
        let mut st = self.conn.prepare("SELECT id, at_ms, user, topic, text FROM findings ORDER BY id DESC LIMIT 500")?;
        let rows = st.query_map([], |r| {
            Ok(Finding {
                id: r.get(0)?,
                at_ms: r.get::<_, i64>(1)? as u64,
                user: r.get(2)?,
                topic: r.get(3)?,
                text: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for f in rows {
            let f = f?;
            let hay = format!("{} {}", f.topic, f.text).to_lowercase();
            if words.iter().all(|w| hay.contains(w)) {
                out.push(f);
            }
            if out.len() >= 30 {
                break;
            }
        }
        Ok(out)
    }

    // ---------- blobs ----------

    pub fn blob_record(&self, id: &str, size: u64, owner: &str, now: u64) -> R<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO blobs(id, size, owner, created_ms) VALUES (?1,?2,?3,?4)",
            params![id, size as i64, owner, now as i64],
        )?;
        Ok(())
    }

    /// A device may read a blob it (its user) uploaded, or one used by a job it
    /// requested or ran.
    pub fn blob_access(&self, dev: &Device, id: &str) -> R<bool> {
        let owner: Option<String> = self.conn.query_row("SELECT owner FROM blobs WHERE id=?1", params![id], |r| r.get(0)).optional()?;
        let Some(owner) = owner else { return Ok(false) };
        if owner == dev.user {
            return Ok(true);
        }
        let pattern = format!("%{id}%");
        let resume = format!("blob:{id}");
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE (spec_json LIKE ?1 OR resume_ref=?2)
               AND (requester=?3 OR machine=?4 OR previous_machine=?4)",
            params![pattern, resume, dev.user, dev.id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn blob_exists(&self, id: &str) -> R<bool> {
        Ok(self.conn.query_row("SELECT 1 FROM blobs WHERE id=?1", params![id], |_| Ok(())).optional()?.is_some())
    }

    // ---------- usage (phase 2) ----------

    pub fn usage(&self, month: Option<&str>) -> R<UsageReport> {
        let (from, to) = match month {
            Some(m) => month_range(m).ok_or_else(|| ApiErr::new(400, "month must look like 2026-12"))?,
            None => (0, u64::MAX / 2),
        };
        let (from, to) = (from as i64, to as i64);
        let q = |sql: &str| -> R<Vec<UsageRow>> {
            let mut st = self.conn.prepare(sql)?;
            let rows = st.query_map(params![from, to], |r| {
                Ok(UsageRow { key: r.get(0)?, jobs: r.get(1)?, cost_usd: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0) })
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        const IN: &str = "j.created_ms >= ?1 AND j.created_ms < ?2";
        let mins = "COALESCE(SUM(CASE WHEN j.started_ms IS NOT NULL AND j.finished_ms IS NOT NULL THEN (j.finished_ms - j.started_ms) / 60000.0 END), 0)";
        let mut people: Vec<PersonUsage> = vec![];
        {
            let mut st = self.conn.prepare(&format!(
                "SELECT u.name,
                   (SELECT COUNT(*) FROM jobs j WHERE j.requester=u.name AND {IN}),
                   (SELECT {mins} FROM jobs j WHERE j.requester=u.name AND {IN}),
                   (SELECT COUNT(*) FROM jobs j WHERE j.ran_on_user=u.name AND j.requester!=u.name AND {IN}),
                   (SELECT {mins} FROM jobs j WHERE j.ran_on_user=u.name AND j.requester!=u.name AND {IN}),
                   (SELECT COALESCE(SUM(j.cost_usd), 0) FROM jobs j WHERE j.requester=u.name AND {IN})
                 FROM users u ORDER BY u.name"
            ))?;
            let rows = st.query_map(params![from, to], |r| {
                Ok(PersonUsage {
                    name: r.get(0)?,
                    borrowed_jobs: r.get(1)?,
                    borrowed_minutes: r.get(2)?,
                    lent_jobs: r.get(3)?,
                    lent_minutes: r.get(4)?,
                    cost_usd: r.get(5)?,
                })
            })?;
            for p in rows {
                people.push(p?);
            }
        }
        Ok(UsageReport {
            month: month.map(str::to_string),
            by_requester: q(&format!("SELECT requester, COUNT(*), SUM(cost_usd) FROM jobs j WHERE {IN} GROUP BY requester ORDER BY 2 DESC"))?,
            by_login: q(&format!("SELECT login, COUNT(*), SUM(cost_usd) FROM jobs j WHERE {IN} GROUP BY login ORDER BY 2 DESC"))?,
            lent_by_machine: q(&format!(
                "SELECT COALESCE(d.name, j.previous_machine), COUNT(*), SUM(j.cost_usd) FROM jobs j
                 LEFT JOIN devices d ON d.id = COALESCE(j.machine, j.previous_machine)
                 WHERE j.ran_on_user IS NOT NULL AND j.ran_on_user != j.requester AND {IN} GROUP BY 1 ORDER BY 2 DESC"
            ))?,
            people,
        })
    }

    pub fn is_requester(&self, user: &str, job_id: &str) -> R<bool> {
        Ok(self.job(job_id)?.is_some_and(|j| j.requester == user))
    }

    pub fn can_view_job(&self, dev: &Device, job_id: &str) -> R<bool> {
        Ok(self.job(job_id)?.is_some_and(|j| j.requester == dev.user || j.machine.as_deref() == Some(dev.id.as_str())))
    }

    pub fn user_of_device(&self, id: &str) -> R<Option<String>> {
        self.device_user(id)
    }
}

fn row_to_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<R<JobRow>> {
    let spec: String = r.get(3)?;
    let status: String = r.get(4)?;
    let spec = match serde_json::from_str(&spec) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e.into())),
    };
    Ok(Ok(JobRow {
        id: r.get(0)?,
        requester: r.get(1)?,
        origin_device: r.get(2)?,
        spec,
        status: JobStatus::parse(&status).unwrap_or(JobStatus::Failed),
        machine: r.get(5)?,
        machine_name: r.get(6)?,
        epoch: r.get::<_, i64>(7)? as u64,
        created_ms: r.get::<_, i64>(8)? as u64,
        started_ms: r.get::<_, Option<i64>>(9)?.map(|v| v as u64),
        finished_ms: r.get::<_, Option<i64>>(10)?.map(|v| v as u64),
        result: r.get(11)?,
        exit_code: r.get(12)?,
        cost_usd: r.get(13)?,
        resume_note: r.get(14)?,
        resume_ref: r.get(15)?,
        once_pending: r.get(16)?,
        waiting_reason: r.get(17)?,
    }))
}

pub fn sanitize(s: &str) -> String {
    let mut out: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    let out = out.trim_matches('-').chars().take(40).collect::<String>();
    if out.is_empty() { "item".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn manifest(org_key: bool) -> Manifest {
        Manifest {
            os: "macos".into(),
            arch: "aarch64".into(),
            level: AccessLevel::L2,
            apps: vec![],
            clis: vec![CliInfo { name: "claude".into(), version: None, logged_in: true }],
            install_packages: true,
            warm_repos: vec![],
            org_key,
            requester_profiles: vec![],
            host_account: HostAccountPolicy::default(),
            personal: false,
        }
    }

    fn device(s: &Store, user: &str, name: &str) -> Device {
        let code = s.create_invite(user, 60_000, 0).unwrap();
        let p = s.pair(&code, name, KEY, 1).unwrap();
        s.auth(&p.token).unwrap().unwrap()
    }

    fn hb(s: &Store, d: &Device, now: u64, running: Vec<LeaseRef>) -> HeartbeatResponse {
        s.heartbeat(
            d,
            &HeartbeatRequest {
                telemetry: Telemetry { cpu_pct: 10.0, mem_pct: 30.0, ..Default::default() },
                manifest: Some(manifest(true)),
                available: true,
                running,
            },
            now,
        )
        .unwrap()
    }

    fn cmd_spec() -> JobSpec {
        JobSpec {
            kind: JobKind::Command { command: "echo hi".into() },
            workspace: WorkspaceSource::Empty,
            needs: Needs::default(),
            login: LoginMode::OrgKey,
            priority: Priority::Normal,
            secret_names: vec![],
            max_minutes: 5,
            collect: vec![],
            ports: vec![],
        }
    }

    fn ev(job: &str, epoch: u64, seq: u64, kind: EventKind) -> JobEvent {
        JobEvent { job_id: job.into(), epoch, seq, at_ms: 0, kind }
    }

    fn finished(ok: bool) -> EventKind {
        EventKind::Finished { ok, result: "all good".into(), exit_code: Some(0), cost_usd: Some(0.5) }
    }

    #[test]
    fn pairing_codes_have_no_look_alike_characters_and_forgive_formatting() {
        for _ in 0..200 {
            let c = pairing_code();
            assert_eq!(c.len(), 11);
            assert_eq!(&c[5..6], "-");
            assert!(!c.chars().any(|ch| "0O1ILUV".contains(ch)), "{c}");
        }
        let s = Store::open_in_memory().unwrap();
        let code = s.create_invite("avinash", 60_000, 0).unwrap();
        let typed = format!(" {} ", code.replace('-', " ").to_lowercase());
        assert!(s.pair(&typed, "mac", KEY, 1).is_ok(), "lower case, spaces instead of the dash");
    }

    #[test]
    fn the_lender_sees_who_runs_what_and_can_move_one_job_off() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "avinash-mac");
        let rahul = device(&s, "rahul", "rahul-mac");
        let rahul_laptop2 = device(&s, "rahul", "rahul-air");
        let priya = device(&s, "priya", "priya-mac");
        let mut spec = cmd_spec();
        spec.kind = JobKind::Command { command: "npm test -- --runInBand\nsecond line".into() };
        spec.needs.machine = Some(rahul.id.clone());
        let id = s.submit(&me, spec, 2).unwrap();
        assert_eq!(hb(&s, &rahul, 3, vec![]).assignments.len(), 1);
        let m = s.machines(4).unwrap().into_iter().find(|m| m.id == rahul.id).unwrap();
        assert_eq!(m.running.len(), 1);
        assert_eq!(m.running[0].requester, "avinash");
        assert_eq!(m.running[0].title, "npm test -- --runInBand", "first line only");

        assert_eq!(s.evict(&me, &id, 5).unwrap_err().status, 403, "the requester is not the lender");
        assert_eq!(s.evict(&priya, &id, 5).unwrap_err().status, 403, "another lender cannot either");
        s.evict(&rahul_laptop2, &id, 5).unwrap(); // the owner, from another of his devices
        let lease = || vec![LeaseRef { job_id: id.clone(), epoch: 1 }];
        let r = hb(&s, &rahul, 6, lease());
        assert_eq!(r.handoff.len(), 1, "the machine is told to hand the job off");
        assert!(r.handoff[0].reason.contains("owner of this machine"));
        assert!(hb(&s, &rahul, 7, lease()).handoff.is_empty(), "told once");
        s.release(&rahul, &id, 1, "owner needs it", Some("50% done"), 8).unwrap();
        // Requeued; it never goes back to the machine that moved it off.
        let q = s.queued_jobs().unwrap().into_iter().find(|q| q.id == id).unwrap();
        assert_eq!(q.avoid, vec![rahul.id.clone()]);
        assert_eq!(s.evict(&rahul, "job-none", 11).unwrap_err().status, 404);
    }

    #[test]
    fn team_has_stable_id_name_admins_and_members() {
        let s = Store::open_in_memory().unwrap();
        let t = s.team().unwrap();
        assert!(t.id.starts_with("team-"));
        assert_eq!(s.team().unwrap().id, t.id, "id is stable");
        assert_eq!(t.name, "My team");
        s.set_team_name("Payments squad").unwrap();
        assert_eq!(s.team().unwrap().name, "Payments squad");
        assert!(s.set_team_name("  ").is_err());

        s.set_admin("avinash", true, 0).unwrap();
        let code = s.invite_by("avinash", "rahul", 60_000, 0).unwrap();
        assert_eq!(s.invite_by("rahul", "priya", 60_000, 0).unwrap_err().status, 403, "members cannot invite");
        s.pair(&code, "rahul-mac", KEY, 1).unwrap();
        let m = s.members(1).unwrap();
        assert_eq!(m[0], Member { name: "avinash".into(), admin: true, machines: 0, online: 0 });
        assert_eq!(m[1].name, "rahul");
        assert_eq!(m[1].machines, 1);
    }

    #[test]
    fn old_databases_gain_the_admin_column() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE users(name TEXT PRIMARY KEY, max_running INTEGER, created_ms INTEGER NOT NULL); INSERT INTO users VALUES ('a', NULL, 0);").unwrap();
        let s = Store::init(conn).unwrap();
        assert!(!s.is_admin("a").unwrap());
        s.set_admin("a", true, 0).unwrap();
        assert!(s.is_admin("a").unwrap());
    }

    #[test]
    fn invite_codes_are_single_use_and_expire() {
        let s = Store::open_in_memory().unwrap();
        let code = s.create_invite("avinash", 1000, 0).unwrap();
        assert!(s.pair(&code, "mac", KEY, 1).is_ok());
        assert_eq!(s.pair(&code, "mac2", KEY, 2).unwrap_err().status, 401);
        let old = s.create_invite("avinash", 1000, 0).unwrap();
        assert_eq!(s.pair(&old, "mac3", KEY, 5000).unwrap_err().msg, "pairing code expired");
        assert!(s.create_invite("bad name!", 1000, 0).is_err());
    }

    #[test]
    fn tokens_are_per_device_and_stored_hashed() {
        let s = Store::open_in_memory().unwrap();
        let code = s.create_invite("avinash", 60_000, 0).unwrap();
        let p = s.pair(&code, "My Mac", KEY, 1).unwrap();
        assert_eq!(s.auth(&p.token).unwrap().unwrap().user, "avinash");
        assert!(s.auth("wrong").unwrap().is_none());
        let stored: String = s.conn.query_row("SELECT token_hash FROM devices", [], |r| r.get(0)).unwrap();
        assert_ne!(stored, p.token);
        assert!(p.device_id.starts_with("my-mac-"));
    }

    #[test]
    fn job_is_assigned_to_other_machine_with_lease_one() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let mate = device(&s, "rahul", "rahul-mac");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        assert!(hb(&s, &me, 20, vec![]).assignments.is_empty(), "never on the origin device");
        let r = hb(&s, &mate, 21, vec![]);
        assert_eq!(r.assignments.len(), 1);
        assert_eq!(r.assignments[0].job_id, id);
        assert_eq!(r.assignments[0].epoch, 1);
        let j = s.job(&id).unwrap().unwrap();
        assert_eq!(j.status, JobStatus::Running);
        assert_eq!(j.machine_name.as_deref(), Some("rahul-mac"));
    }

    #[test]
    fn finished_event_completes_job_and_messages_requester() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let mate = device(&s, "rahul", "rahul-mac");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &mate, 20, vec![]);
        let r = s
            .post_events(&mate, &id, 1, &[ev(&id, 1, 1, EventKind::Progress { text: "x".into() }), ev(&id, 1, 2, finished(true))], 30)
            .unwrap();
        assert_eq!(r, EventsResponse { accepted: 2, fenced: false });
        let j = s.job(&id).unwrap().unwrap();
        assert_eq!(j.status, JobStatus::Done);
        assert_eq!(j.cost_usd, Some(0.5));
        let inbox = s.inbox("avinash", 0, 50).unwrap();
        assert!(inbox.iter().any(|m| m.text.contains("done on rahul-mac") && m.text.contains("all good")));
    }

    #[test]
    fn duplicate_events_from_journal_resend_are_ignored() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let mate = device(&s, "rahul", "rm");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &mate, 20, vec![]);
        let e = ev(&id, 1, 1, EventKind::Progress { text: "x".into() });
        assert_eq!(s.post_events(&mate, &id, 1, std::slice::from_ref(&e), 30).unwrap().accepted, 1);
        assert_eq!(s.post_events(&mate, &id, 1, &[e], 31).unwrap().accepted, 0);
    }

    #[test]
    fn offline_machine_job_requeues_and_resumes_elsewhere_with_higher_lease() {
        let mut s = Store::open_in_memory().unwrap();
        s.offline_ms = 1000;
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rahul-mac");
        let b = device(&s, "priya", "priya-mac");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        // Only rahul is online at first.
        hb(&s, &a, 100, vec![]);
        s.post_events(&a, &id, 1, &[ev(&id, 1, 1, EventKind::Checkpoint { git_ref: Some("refs/idlehands/x/1".into()), note: "half done".into() })], 150).unwrap();
        // Rahul goes silent; sweeper moves the job.
        assert_eq!(s.sweep(5000).unwrap(), 1);
        let j = s.job(&id).unwrap().unwrap();
        assert_eq!(j.status, JobStatus::Queued);
        assert_eq!(j.resume_note.as_deref(), Some("half done"));
        let r = hb(&s, &b, 5001, vec![]);
        assert_eq!(r.assignments.len(), 1);
        assert_eq!(r.assignments[0].epoch, 2);
        assert_eq!(r.assignments[0].resume_ref.as_deref(), Some("refs/idlehands/x/1"));
        assert!(s.inbox("avinash", 0, 50).unwrap().iter().any(|m| m.text.contains("machine went offline")));
    }

    #[test]
    fn stale_lease_is_fenced_revoked_and_late_steps_recovered() {
        let mut s = Store::open_in_memory().unwrap();
        s.offline_ms = 1000;
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rahul-mac");
        let b = device(&s, "priya", "priya-mac");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &a, 100, vec![]);
        s.sweep(5000).unwrap();
        hb(&s, &b, 5001, vec![]); // lease 2 on priya
        // Rahul wakes up and still thinks it holds lease 1.
        let r = hb(&s, &a, 6000, vec![LeaseRef { job_id: id.clone(), epoch: 1 }]);
        assert_eq!(r.revoke.len(), 1);
        assert!(r.revoke[0].reason.contains("stale lease"));
        // Its late events are kept as history but do not change the job.
        let resp = s.post_events(&a, &id, 1, &[ev(&id, 1, 7, finished(true))], 6001).unwrap();
        assert!(resp.fenced);
        assert_eq!(s.job(&id).unwrap().unwrap().status, JobStatus::Running);
        let events = s.events_after(&id, 0, 100).unwrap();
        assert!(events.iter().any(|e| e.recovered));
        assert!(s.inbox("avinash", 0, 50).unwrap().iter().any(|m| m.text.contains("recovered 1 late step")));
        // Rahul cannot release priya's lease either.
        assert_eq!(s.release(&a, &id, 1, "x", None, 6002).unwrap_err().status, 409);
    }

    #[test]
    fn release_requeues_with_progress_report() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rahul-mac");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &a, 20, vec![]);
        s.release(&a, &id, 1, "owner needs the power back", Some("tests 40/100 passed"), 30).unwrap();
        let j = s.job(&id).unwrap().unwrap();
        assert_eq!(j.status, JobStatus::Queued);
        let msg = s.inbox("avinash", 0, 50).unwrap().into_iter().next_back().unwrap();
        assert!(msg.text.contains("owner needs the power back"));
        assert!(msg.text.contains("tests 40/100 passed"));
        // Not handed straight back to the same machine while a better one exists.
        let b = device(&s, "priya", "priya-mac");
        hb(&s, &b, 31, vec![]);
        assert_eq!(s.job(&id).unwrap().unwrap().machine_name.as_deref(), Some("priya-mac"));
    }

    #[test]
    fn interrupted_once_only_action_waits_for_confirmation() {
        let mut s = Store::open_in_memory().unwrap();
        s.offline_ms = 1000;
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rm");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &a, 100, vec![]);
        s.post_events(&a, &id, 1, &[ev(&id, 1, 1, EventKind::OnceOnlyIntent { action: "deploy to prod".into() })], 110).unwrap();
        s.sweep(5000).unwrap();
        let j = s.job(&id).unwrap().unwrap();
        assert_eq!(j.status, JobStatus::WaitingConfirm);
        assert!(hb(&s, &a, 5001, vec![]).assignments.is_empty(), "not rescheduled until confirmed");
        assert!(s.inbox("avinash", 0, 50).unwrap().iter().any(|m| m.text.contains("once-only")));
        assert_eq!(s.confirm("rahul", &id, true, 5002).unwrap_err().status, 403);
        s.confirm("avinash", &id, true, 5003).unwrap();
        let j = s.job(&id).unwrap().unwrap();
        assert_eq!(j.status, JobStatus::Queued);
        assert!(j.resume_note.unwrap().contains("check whether it already happened"));
    }

    #[test]
    fn once_only_done_clears_pending() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rm");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &a, 20, vec![]);
        s.post_events(
            &a,
            &id,
            1,
            &[
                ev(&id, 1, 1, EventKind::OnceOnlyIntent { action: "push".into() }),
                ev(&id, 1, 2, EventKind::OnceOnlyDone { action: "push".into() }),
            ],
            30,
        )
        .unwrap();
        assert!(s.job(&id).unwrap().unwrap().once_pending.is_none());
    }

    #[test]
    fn cancel_revokes_on_next_heartbeat() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rm");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &a, 20, vec![]);
        assert_eq!(s.cancel("rahul", &id, 21).unwrap_err().status, 403);
        s.cancel("avinash", &id, 22).unwrap();
        let r = hb(&s, &a, 23, vec![LeaseRef { job_id: id.clone(), epoch: 1 }]);
        assert_eq!(r.revoke[0].reason, "cancelled by requester");
        assert_eq!(s.cancel("avinash", &id, 24).unwrap_err().status, 409);
    }

    #[test]
    fn per_user_limit_enforced_by_store() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        s.set_limit("avinash", 1, 0).unwrap();
        let a = device(&s, "rahul", "rm");
        let b = device(&s, "priya", "pm");
        s.submit(&me, cmd_spec(), 10).unwrap();
        s.submit(&me, cmd_spec(), 11).unwrap();
        let n = hb(&s, &a, 20, vec![]).assignments.len() + hb(&s, &b, 21, vec![]).assignments.len();
        assert_eq!(n, 1);
        let waiting: Vec<_> = s.jobs_for("avinash", 10).unwrap().into_iter().filter(|j| j.status == JobStatus::Queued).collect();
        assert_eq!(waiting.len(), 1);
    }

    #[test]
    fn host_account_usage_counts_against_daily_limit() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rm");
        let mut man = manifest(false);
        man.host_account = HostAccountPolicy { enabled: true, allowed_users: vec!["avinash".into()], daily_limit: 1 };
        let mut spec = cmd_spec();
        spec.login = LoginMode::HostAccount;
        s.submit(&me, spec.clone(), 10).unwrap();
        s.submit(&me, spec, 11).unwrap();
        let req = HeartbeatRequest { telemetry: Telemetry::default(), manifest: Some(man), available: true, running: vec![] };
        let n1 = s.heartbeat(&a, &req, 20).unwrap().assignments.len();
        let n2 = s.heartbeat(&a, &req, 21).unwrap().assignments.len();
        assert_eq!(n1 + n2, 1);
    }

    #[test]
    fn secrets_flow_requester_seals_for_worker() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rm");
        let mut spec = cmd_spec();
        spec.secret_names = vec!["DATABASE_URL".into()];
        let id = s.submit(&me, spec, 10).unwrap();
        hb(&s, &a, 20, vec![]);
        s.secret_request(&a, &id, 1, "WORKERKEY").unwrap();
        let r = hb(&s, &me, 21, vec![]);
        assert_eq!(r.secret_requests[0].names, vec!["DATABASE_URL".to_string()]);
        assert_eq!(r.secret_requests[0].worker_public_key, "WORKERKEY");
        assert_eq!(s.secret_delivery(&a, &id, "x").unwrap_err().status, 404, "only the requester can deliver");
        s.secret_delivery(&me, &id, "SEALED").unwrap();
        let w = hb(&s, &a, 22, vec![LeaseRef { job_id: id.clone(), epoch: 1 }]);
        assert_eq!(w.secret_deliveries[0].sealed, "SEALED");
        let w2 = hb(&s, &a, 23, vec![LeaseRef { job_id: id, epoch: 1 }]);
        assert!(w2.secret_deliveries.is_empty(), "delivered once");
    }

    #[test]
    fn waiting_reason_is_recorded() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rm");
        let mut spec = cmd_spec();
        spec.needs.apps = vec!["xcode".into()];
        let id = s.submit(&me, spec, 10).unwrap();
        hb(&s, &a, 20, vec![]);
        assert!(s.job(&id).unwrap().unwrap().waiting_reason.unwrap().contains("no xcode"));
    }

    #[test]
    fn tasks_claim_conflict_and_stop_message() {
        let s = Store::open_in_memory().unwrap();
        s.task_create("rahul", "Fix login bug", Some("LOGIN-1"), 0).unwrap();
        s.task_claim("rahul", "login-1", 1).unwrap();
        assert_eq!(s.task_claim("avinash", "login-1", 2).unwrap_err().status, 409);
        let (t, prev) = s.task_stop("avinash", "login-1", Some("doing it myself"), 3).unwrap();
        assert_eq!(t.owner.as_deref(), Some("avinash"));
        assert_eq!(prev.as_deref(), Some("rahul"));
        let stop = s.inbox("rahul", 0, 50).unwrap().into_iter().find(|m| m.kind == "stop").unwrap();
        assert!(stop.text.contains("doing it myself"));
        assert!(s.inbox("avinash", 0, 50).unwrap().iter().all(|m| m.kind != "stop"));
        s.task_done("avinash", "login-1", Some("fixed"), 4).unwrap();
        assert_eq!(s.task_claim("rahul", "login-1", 5).unwrap_err().status, 409);
    }

    #[test]
    fn findings_search_matches_all_words() {
        let s = Store::open_in_memory().unwrap();
        s.finding_add("avinash", "login cookie", "session cookie missing SameSite=None", 0).unwrap();
        s.finding_add("rahul", "ci", "flaky test in auth suite", 1).unwrap();
        assert_eq!(s.findings_search("cookie samesite").unwrap().len(), 1);
        assert_eq!(s.findings_search("").unwrap().len(), 2);
        assert!(s.findings_search("nothing").unwrap().is_empty());
    }

    #[test]
    fn usage_reports_cost_per_requester_and_lent_machine() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rahul-mac");
        let id = s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &a, 20, vec![]);
        s.post_events(&a, &id, 1, &[ev(&id, 1, 1, finished(true))], 30).unwrap();
        let u = s.usage(None).unwrap();
        assert_eq!(u.by_requester[0].key, "avinash");
        assert_eq!(u.by_requester[0].cost_usd, 0.5);
        assert_eq!(u.by_login[0].key, "org_key");
        assert_eq!(u.lent_by_machine[0].key, "rahul-mac");
        let me_row = u.people.iter().find(|p| p.name == "avinash").unwrap();
        let rahul = u.people.iter().find(|p| p.name == "rahul").unwrap();
        assert_eq!((me_row.borrowed_jobs, me_row.lent_jobs, me_row.cost_usd), (1, 0, 0.5));
        assert_eq!((rahul.borrowed_jobs, rahul.lent_jobs), (0, 1), "rahul's machine lent it");
        assert!(rahul.lent_minutes >= 0.0);
    }

    #[test]
    fn audit_log_records_what_admins_account_for() {
        let s = Store::open_in_memory().unwrap();
        s.set_admin("avinash", true, 1).unwrap();
        let me = device(&s, "avinash", "mine");
        let code = s.invite_by("avinash", "rahul", 60_000, 2).unwrap();
        let rahul = s.auth(&s.pair(&code, "rahul-mac", KEY, 3).unwrap().token).unwrap().unwrap();
        let mut spec = cmd_spec();
        spec.secret_names = vec!["DB_URL".into()];
        spec.needs.machine = Some(rahul.id.clone());
        let id = s.submit(&me, spec, 4).unwrap();
        hb(&s, &rahul, 5, vec![]);
        s.secret_request(&rahul, &id, 1, KEY).unwrap();
        s.secret_delivery(&me, &id, "sealed-bytes").unwrap();
        s.evict(&rahul, &id, 7).unwrap();
        let id2 = s.submit(&me, cmd_spec(), 8).unwrap();
        s.cancel("avinash", &id2, 9).unwrap();
        let log = s.audit_log(50, None).unwrap();
        let actions: Vec<&str> = log.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, vec!["cancelled", "moved_off", "secrets_sent", "machine_joined", "invited", "machine_joined", "made_admin"]);
        let secrets = log.iter().find(|e| e.action == "secrets_sent").unwrap();
        assert_eq!((secrets.actor.as_str(), secrets.target.as_str()), ("avinash", id.as_str()));
        assert_eq!(secrets.detail, "DB_URL sealed to rahul-mac", "which secret, to which machine; never its value");
        assert!(!log.iter().any(|e| e.detail.contains("sealed-bytes")));
        assert_eq!(s.audit_log(2, None).unwrap().len(), 2);
        assert_eq!(s.audit_log(50, Some(log[1].id)).unwrap()[0].id, log[2].id, "paging");
    }

    #[test]
    fn usage_by_month() {
        assert_eq!(month_range("1970-01"), Some((0, 31 * 86_400_000)));
        assert_eq!(month_range("2024-02").map(|(a, b)| (b - a) / 86_400_000), Some(29), "leap year");
        assert_eq!(month_range("2026-12").unwrap().1, month_range("2027-01").unwrap().0);
        for bad in ["2026-13", "2026-1", "26-12", "x", "2026-00"] {
            assert!(month_range(bad).is_none(), "{bad}");
        }
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let (dec, _) = month_range("2026-12").unwrap();
        s.submit(&me, cmd_spec(), dec + 1000).unwrap();
        s.submit(&me, cmd_spec(), dec - 1000).unwrap(); // November
        assert_eq!(s.usage(Some("2026-12")).unwrap().people.iter().find(|p| p.name == "avinash").unwrap().borrowed_jobs, 1);
        assert_eq!(s.usage(None).unwrap().people.iter().find(|p| p.name == "avinash").unwrap().borrowed_jobs, 2);
        assert_eq!(s.usage(Some("nope")).unwrap_err().status, 400);
    }

    #[test]
    fn reserved_user_names_refused() {
        let s = Store::open_in_memory().unwrap();
        for bad in ["all", "ALL", "idlehands", "system"] {
            assert_eq!(s.create_invite(bad, 1000, 0).unwrap_err().status, 400, "{bad}");
        }
        assert!(s.create_invite(&"a".repeat(41), 1000, 0).is_err());
    }

    #[test]
    fn snapshot_jobs_need_an_uploaded_blob() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let mut spec = cmd_spec();
        spec.workspace = WorkspaceSource::Snapshot { blob: "f".repeat(64), repo_name: "r".into() };
        assert_eq!(s.submit(&me, spec.clone(), 1).unwrap_err().status, 400);
        s.blob_record(&"f".repeat(64), 10, "avinash", 1).unwrap();
        assert!(s.submit(&me, spec, 2).is_ok());
    }

    #[test]
    fn blob_access_limited_to_owner_requester_and_worker() {
        let s = Store::open_in_memory().unwrap();
        let me = device(&s, "avinash", "mine");
        let worker = device(&s, "rahul", "rm");
        let other = device(&s, "eve", "em");
        let blob = "a".repeat(64);
        s.blob_record(&blob, 10, "avinash", 0).unwrap();
        assert!(s.blob_access(&me, &blob).unwrap());
        assert!(!s.blob_access(&worker, &blob).unwrap(), "not involved yet");
        let mut spec = cmd_spec();
        spec.workspace = WorkspaceSource::Snapshot { blob: blob.clone(), repo_name: "r".into() };
        s.submit(&me, spec, 1).unwrap();
        hb(&s, &worker, 2, vec![]);
        assert!(s.blob_access(&worker, &blob).unwrap(), "assigned worker can fetch it");
        assert!(!s.blob_access(&other, &blob).unwrap(), "uninvolved teammate cannot");
        assert!(!s.blob_access(&me, &"b".repeat(64)).unwrap(), "unknown blob");
    }

    #[test]
    fn startup_grace_keeps_running_jobs_in_place() {
        let mut s = Store::open_in_memory().unwrap();
        s.offline_ms = 1000;
        let me = device(&s, "avinash", "mine");
        let a = device(&s, "rahul", "rm");
        s.submit(&me, cmd_spec(), 10).unwrap();
        hb(&s, &a, 100, vec![]);
        // Coordinator was down for a long time, then restarts at t=50_000.
        s.startup_grace(50_000).unwrap();
        assert_eq!(s.sweep(50_500).unwrap(), 0, "machines get a fresh window after restart");
        assert_eq!(s.sweep(52_000).unwrap(), 1, "but a machine that stays silent still loses its job");
    }

    #[test]
    fn sanitize_makes_safe_ids() {
        assert_eq!(sanitize("Fix Login Bug!!"), "fix-login-bug");
        assert_eq!(sanitize("???"), "item");
    }
}
