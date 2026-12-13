//! HTTP API (axum). Thin: authenticate, lock the store, call it, return JSON.

use crate::store::{ApiErr, Device, Store};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State, ws::WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use idlehands_proto::{HeartbeatRequest, JobEvent, JobSpec, JobStatus, now_ms};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub struct AppState {
    pub store: Mutex<Store>,
    pub blob_dir: PathBuf,
    pub tunnels: crate::tunnel::Tunnels,
}

pub type Shared = Arc<AppState>;

pub struct ApiError(ApiErr);

impl From<ApiErr> for ApiError {
    fn from(e: ApiErr) -> Self {
        ApiError(e)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let code = StatusCode::from_u16(self.0.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (code, Json(json!({ "error": self.0.msg }))).into_response()
    }
}

type Res<T> = Result<Json<T>, ApiError>;

fn store(s: &Shared) -> std::sync::MutexGuard<'_, Store> {
    s.store.lock().unwrap_or_else(|p| p.into_inner())
}

/// For read-only routes: a device token, or a web dashboard token (which can only read).
fn auth_read(s: &Shared, h: &HeaderMap) -> Result<Device, ApiError> {
    let token = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| ApiErr::new(401, "missing bearer token"))?;
    let st = store(s);
    if let Some(d) = st.auth(token)? {
        return Ok(d);
    }
    match st.auth_web(token, now_ms())? {
        Some(user) => Ok(Device { id: "web".into(), user, name: "web dashboard".into() }),
        None => Err(ApiErr::new(401, "unknown device token (or an expired dashboard link)").into()),
    }
}

fn auth(s: &Shared, h: &HeaderMap) -> Result<Device, ApiError> {
    let token = h
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| ApiErr::new(401, "missing bearer token"))?;
    store(s).auth(token)?.ok_or_else(|| ApiErr::new(401, "unknown device token").into())
}

pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({ "ok": true, "service": "idlehands" })) }))
        .route("/dashboard", get(dashboard))
        .route("/v1/web-tokens", post(web_token))
        .route("/v1/pair", post(pair))
        .route("/v1/me", get(me))
        .route("/v1/team", get(team))
        .route("/v1/invites", post(invite))
        .route("/v1/heartbeat", post(heartbeat))
        .route("/v1/machines", get(machines))
        .route("/v1/jobs", post(submit).get(my_jobs))
        .route("/v1/jobs/{id}", get(job))
        .route("/v1/jobs/{id}/events", get(events).post(post_events))
        .route("/v1/jobs/{id}/release", post(release))
        .route("/v1/jobs/{id}/cancel", post(cancel))
        .route("/v1/jobs/{id}/evict", post(evict))
        .route("/v1/jobs/{id}/tunnel/control", get(tunnel_control))
        .route("/v1/jobs/{id}/tunnel/connect", get(tunnel_connect))
        .route("/v1/tunnel/{conn}/accept", get(tunnel_accept))
        .route("/v1/jobs/{id}/confirm", post(confirm))
        .route("/v1/jobs/{id}/secret-request", post(secret_request))
        .route("/v1/jobs/{id}/secret-delivery", post(secret_delivery))
        .route("/v1/messages", post(send_message))
        .route("/v1/inbox", get(inbox))
        .route("/v1/tasks", get(tasks).post(task_create))
        .route("/v1/tasks/{id}/{action}", post(task_action))
        .route("/v1/findings", get(findings).post(finding_add))
        .route("/v1/blobs", post(blob_put).layer(DefaultBodyLimit::max(512 * 1024 * 1024)))
        .route("/v1/blobs/{id}", get(blob_get))
        .route("/v1/usage", get(usage))
        .route("/v1/audit", get(audit))
        .with_state(state)
}

#[derive(Deserialize)]
struct PairReq {
    code: String,
    device_name: String,
    public_key: String,
}

async fn pair(State(s): State<Shared>, Json(b): Json<PairReq>) -> Res<Value> {
    let p = store(&s).pair(&b.code, &b.device_name, &b.public_key, now_ms())?;
    Ok(Json(serde_json::to_value(p).unwrap_or_default()))
}

async fn me(State(s): State<Shared>, h: HeaderMap) -> Res<Device> {
    Ok(Json(auth(&s, &h)?))
}

const DASHBOARD: &str = include_str!("dashboard.html");

async fn dashboard() -> Response {
    (
        [
            ("content-type", "text/html; charset=utf-8"),
            ("content-security-policy", "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:; frame-ancestors 'none'; base-uri 'none'"),
            ("referrer-policy", "no-referrer"),
            ("x-content-type-options", "nosniff"),
            ("cache-control", "no-store"),
        ],
        DASHBOARD,
    )
        .into_response()
}

async fn web_token(State(s): State<Shared>, h: HeaderMap) -> Res<Value> {
    let d = auth(&s, &h)?; // only a real device can mint one
    const TTL: u64 = 12 * 3600 * 1000;
    let now = now_ms();
    let token = store(&s).create_web_token(&d.user, TTL, now)?;
    Ok(Json(json!({ "token": token, "expires_ms": now + TTL })))
}

async fn team(State(s): State<Shared>, h: HeaderMap) -> Res<Value> {
    let d = auth_read(&s, &h)?;
    let st = store(&s);
    let t = st.team()?;
    Ok(Json(json!({ "id": t.id, "name": t.name, "me": d.user, "admin": st.is_admin(&d.user)?, "members": st.members(now_ms())? })))
}

#[derive(Deserialize)]
struct InviteBody {
    user: String,
}

async fn invite(State(s): State<Shared>, h: HeaderMap, Json(b): Json<InviteBody>) -> Res<Value> {
    let d = auth(&s, &h)?;
    const DAY: u64 = 24 * 3600 * 1000;
    let now = now_ms();
    let code = store(&s).invite_by(&d.user, b.user.trim(), DAY, now)?;
    Ok(Json(json!({ "user": b.user.trim(), "code": code, "expires_ms": now + DAY })))
}

/// The job, if `d` is the machine running it right now.
fn running_on(s: &Shared, d: &Device, id: &str) -> Result<crate::store::JobRow, ApiError> {
    let j = store(s).job(id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
    if j.status != JobStatus::Running || j.machine.as_deref() != Some(d.id.as_str()) {
        return Err(ApiErr::new(403, "only the machine running this job can do that").into());
    }
    Ok(j)
}

async fn tunnel_control(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, ws: WebSocketUpgrade) -> Result<Response, ApiError> {
    let d = auth(&s, &h)?;
    running_on(&s, &d, &id)?;
    Ok(ws.on_upgrade(move |sock| async move { s.tunnels.run_control(id, sock).await }))
}

#[derive(Deserialize)]
struct PortQ {
    port: u16,
}

async fn tunnel_connect(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, Query(q): Query<PortQ>, ws: WebSocketUpgrade) -> Result<Response, ApiError> {
    let d = auth(&s, &h)?;
    let j = store(&s).job(&id)?.ok_or_else(|| ApiErr::new(404, "no such job"))?;
    if j.requester != d.user {
        return Err(ApiErr::new(403, "only the person who sent the job can reach its ports").into());
    }
    if !j.spec.ports.contains(&q.port) {
        return Err(ApiErr::new(403, format!("port {} is not forwarded for this job", q.port)).into());
    }
    if j.status != JobStatus::Running || !s.tunnels.has_control(&id) {
        return Err(ApiErr::new(409, "the job is not running on a machine yet").into());
    }
    Ok(ws.on_upgrade(move |sock| async move { s.tunnels.connect(id, q.port, sock).await }))
}

async fn tunnel_accept(State(s): State<Shared>, h: HeaderMap, Path(conn): Path<String>, ws: WebSocketUpgrade) -> Result<Response, ApiError> {
    let d = auth(&s, &h)?;
    let job = s.tunnels.pending_job(&conn).ok_or_else(|| ApiErr::new(404, "no such connection"))?;
    running_on(&s, &d, &job)?;
    Ok(ws.on_upgrade(move |sock| async move { s.tunnels.accept(&conn, sock) }))
}

async fn evict(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> Res<Value> {
    let d = auth(&s, &h)?;
    store(&s).evict(&d, &id, now_ms())?;
    Ok(Json(json!({ "ok": true })))
}

async fn heartbeat(State(s): State<Shared>, h: HeaderMap, Json(b): Json<HeartbeatRequest>) -> Res<Value> {
    let d = auth(&s, &h)?;
    let r = store(&s).heartbeat(&d, &b, now_ms())?;
    Ok(Json(serde_json::to_value(r).unwrap_or_default()))
}

async fn machines(State(s): State<Shared>, h: HeaderMap) -> Res<Value> {
    auth_read(&s, &h)?;
    Ok(Json(serde_json::to_value(store(&s).machines(now_ms())?).unwrap_or_default()))
}

async fn submit(State(s): State<Shared>, h: HeaderMap, Json(spec): Json<JobSpec>) -> Res<Value> {
    let d = auth(&s, &h)?;
    let id = store(&s).submit(&d, spec, now_ms())?;
    Ok(Json(json!({ "id": id })))
}

async fn my_jobs(State(s): State<Shared>, h: HeaderMap) -> Res<Value> {
    let d = auth_read(&s, &h)?;
    Ok(Json(serde_json::to_value(store(&s).jobs_for(&d.user, 50)?).unwrap_or_default()))
}

async fn job(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> Res<Value> {
    let d = auth_read(&s, &h)?;
    let st = store(&s);
    if !st.can_view_job(&d, &id)? {
        return Err(ApiErr::new(404, "no such job").into());
    }
    Ok(Json(serde_json::to_value(st.job(&id)?).unwrap_or_default()))
}

#[derive(Deserialize)]
struct AfterQ {
    after: Option<i64>,
    limit: Option<usize>,
}

async fn events(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, Query(q): Query<AfterQ>) -> Res<Value> {
    let d = auth_read(&s, &h)?;
    let st = store(&s);
    if !st.can_view_job(&d, &id)? {
        return Err(ApiErr::new(404, "no such job").into());
    }
    let ev = st.events_after(&id, q.after.unwrap_or(0), q.limit.unwrap_or(500).min(2000))?;
    Ok(Json(serde_json::to_value(ev).unwrap_or_default()))
}

#[derive(Deserialize)]
struct EventsReq {
    epoch: u64,
    events: Vec<JobEvent>,
}

async fn post_events(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, Json(b): Json<EventsReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    let r = store(&s).post_events(&d, &id, b.epoch, &b.events, now_ms())?;
    Ok(Json(serde_json::to_value(r).unwrap_or_default()))
}

#[derive(Deserialize)]
struct ReleaseReq {
    epoch: u64,
    reason: String,
    note: Option<String>,
}

async fn release(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, Json(b): Json<ReleaseReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    store(&s).release(&d, &id, b.epoch, &b.reason, b.note.as_deref(), now_ms())?;
    Ok(Json(json!({ "ok": true })))
}

async fn cancel(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> Res<Value> {
    let d = auth(&s, &h)?;
    store(&s).cancel(&d.user, &id, now_ms())?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ConfirmReq {
    proceed: bool,
}

async fn confirm(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, Json(b): Json<ConfirmReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    store(&s).confirm(&d.user, &id, b.proceed, now_ms())?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SecretReq {
    epoch: u64,
    public_key: String,
}

async fn secret_request(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, Json(b): Json<SecretReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    store(&s).secret_request(&d, &id, b.epoch, &b.public_key)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SealedReq {
    sealed: String,
}

async fn secret_delivery(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>, Json(b): Json<SealedReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    store(&s).secret_delivery(&d, &id, &b.sealed)?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct MsgReq {
    to: Option<String>,
    text: String,
    kind: Option<String>,
    job_id: Option<String>,
}

async fn send_message(State(s): State<Shared>, h: HeaderMap, Json(b): Json<MsgReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    if b.text.trim().is_empty() {
        return Err(ApiErr::new(400, "text required").into());
    }
    let kind = b.kind.as_deref().unwrap_or("chat");
    if kind == "stop" || kind == "job" {
        return Err(ApiErr::new(400, "that message kind is reserved").into());
    }
    let id = store(&s).post_message(&d.user, b.to.as_deref().unwrap_or("all"), kind, &b.text, b.job_id.as_deref(), now_ms())?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct InboxQ {
    since: Option<i64>,
    limit: Option<usize>,
}

async fn inbox(State(s): State<Shared>, h: HeaderMap, Query(q): Query<InboxQ>) -> Res<Value> {
    let d = auth(&s, &h)?;
    let msgs = store(&s).inbox(&d.user, q.since.unwrap_or(0), q.limit.unwrap_or(50).min(500))?;
    Ok(Json(serde_json::to_value(msgs).unwrap_or_default()))
}

async fn tasks(State(s): State<Shared>, h: HeaderMap) -> Res<Value> {
    auth(&s, &h)?;
    Ok(Json(serde_json::to_value(store(&s).tasks()?).unwrap_or_default()))
}

#[derive(Deserialize)]
struct TaskReq {
    title: String,
    id: Option<String>,
}

async fn task_create(State(s): State<Shared>, h: HeaderMap, Json(b): Json<TaskReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    let t = store(&s).task_create(&d.user, &b.title, b.id.as_deref(), now_ms())?;
    Ok(Json(serde_json::to_value(t).unwrap_or_default()))
}

#[derive(Deserialize, Default)]
struct TaskActionReq {
    note: Option<String>,
    summary: Option<String>,
    reason: Option<String>,
}

async fn task_action(
    State(s): State<Shared>,
    h: HeaderMap,
    Path((id, action)): Path<(String, String)>,
    body: Option<Json<TaskActionReq>>,
) -> Res<Value> {
    let d = auth(&s, &h)?;
    let b = body.map(|Json(b)| b).unwrap_or_default();
    let st = store(&s);
    let now = now_ms();
    let v = match action.as_str() {
        "claim" => serde_json::to_value(st.task_claim(&d.user, &id, now)?),
        "release" => serde_json::to_value(st.task_release(&d.user, &id, b.note.as_deref(), now)?),
        "done" => serde_json::to_value(st.task_done(&d.user, &id, b.summary.as_deref(), now)?),
        "stop" => {
            let (t, stopped) = st.task_stop(&d.user, &id, b.reason.as_deref(), now)?;
            Ok(json!({ "task": t, "stopped": stopped }))
        }
        _ => return Err(ApiErr::new(404, "unknown task action").into()),
    };
    Ok(Json(v.unwrap_or_default()))
}

#[derive(Deserialize)]
struct FindingReq {
    topic: Option<String>,
    text: String,
}

async fn finding_add(State(s): State<Shared>, h: HeaderMap, Json(b): Json<FindingReq>) -> Res<Value> {
    let d = auth(&s, &h)?;
    let id = store(&s).finding_add(&d.user, b.topic.as_deref().unwrap_or(""), &b.text, now_ms())?;
    Ok(Json(json!({ "id": id })))
}

#[derive(Deserialize)]
struct FindQ {
    q: Option<String>,
}

async fn findings(State(s): State<Shared>, h: HeaderMap, Query(q): Query<FindQ>) -> Res<Value> {
    auth(&s, &h)?;
    Ok(Json(serde_json::to_value(store(&s).findings_search(q.q.as_deref().unwrap_or(""))?).unwrap_or_default()))
}

fn valid_blob_id(id: &str) -> bool {
    id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit())
}

async fn blob_put(State(s): State<Shared>, h: HeaderMap, body: Bytes) -> Res<Value> {
    let d = auth(&s, &h)?;
    let id = hex::encode(Sha256::digest(&body));
    let path = s.blob_dir.join(&id);
    if !path.exists() {
        let tmp = s.blob_dir.join(format!("{id}.tmp"));
        tokio::fs::write(&tmp, &body).await.map_err(|e| ApiErr::new(500, e.to_string()))?;
        tokio::fs::rename(&tmp, &path).await.map_err(|e| ApiErr::new(500, e.to_string()))?;
    }
    store(&s).blob_record(&id, body.len() as u64, &d.user, now_ms())?;
    Ok(Json(json!({ "id": id, "size": body.len() })))
}

async fn blob_get(State(s): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> Result<Response, ApiError> {
    let d = auth(&s, &h)?;
    if !valid_blob_id(&id) || !store(&s).blob_access(&d, &id)? {
        return Err(ApiErr::new(404, "no such blob").into());
    }
    let bytes = tokio::fs::read(s.blob_dir.join(&id)).await.map_err(|_| ApiErr::new(404, "no such blob"))?;
    Ok(([("content-type", "application/octet-stream")], bytes).into_response())
}

#[derive(Deserialize)]
struct AuditQ {
    limit: Option<usize>,
    before: Option<i64>,
}

async fn audit(State(s): State<Shared>, h: HeaderMap, Query(q): Query<AuditQ>) -> Res<Value> {
    let d = auth_read(&s, &h)?;
    let st = store(&s);
    if !st.is_admin(&d.user)? {
        return Err(ApiErr::new(403, "only team admins can read the audit log").into());
    }
    Ok(Json(serde_json::to_value(st.audit_log(q.limit.unwrap_or(200), q.before)?).unwrap_or_default()))
}

#[derive(Deserialize)]
struct MonthQ {
    month: Option<String>,
}

async fn usage(State(s): State<Shared>, h: HeaderMap, Query(q): Query<MonthQ>) -> Res<Value> {
    auth_read(&s, &h)?;
    Ok(Json(serde_json::to_value(store(&s).usage(q.month.as_deref())?).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::valid_blob_id;

    #[test]
    fn blob_ids_must_be_sha256_hex() {
        assert!(valid_blob_id(&"a".repeat(64)));
        assert!(!valid_blob_id("../etc/passwd"));
        assert!(!valid_blob_id(&"z".repeat(64)));
    }
}
