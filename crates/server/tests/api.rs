//! HTTP-level tests: a real coordinator on a random port, driven with reqwest.
//! Covers authentication, authorization between teammates, input validation
//! and the full job lifecycle over the wire.

use idlehands_proto::*;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

struct Srv {
    url: String,
    state: idlehands_server::api::Shared,
    _dir: tempfile::TempDir,
}

async fn start() -> Srv {
    let dir = tempfile::tempdir().unwrap();
    let state = idlehands_server::open_state(dir.path(), 90_000).unwrap();
    let app = idlehands_server::api::router(state.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Srv { url, state, _dir: dir }
}

const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

async fn pair(s: &Srv, user: &str, name: &str) -> (String, String) {
    let code = s.state.store.lock().unwrap().create_invite(user, 60_000, now_ms()).unwrap();
    let v: Value = Client::new()
        .post(format!("{}/v1/pair", s.url))
        .json(&json!({ "code": code, "device_name": name, "public_key": KEY }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (v["token"].as_str().unwrap().to_string(), v["device_id"].as_str().unwrap().to_string())
}

fn manifest() -> Manifest {
    Manifest {
        os: "macos".into(),
        arch: "aarch64".into(),
        level: AccessLevel::L3,
        apps: vec![],
        clis: vec![],
        install_packages: true,
        warm_repos: vec![],
        org_key: true,
        requester_profiles: vec![],
        host_account: HostAccountPolicy::default(),
        personal: false,
    }
}

async fn get(s: &Srv, tok: &str, path: &str) -> (StatusCode, Value) {
    let r = Client::new().get(format!("{}{path}", s.url)).bearer_auth(tok).send().await.unwrap();
    let st = r.status();
    (st, r.json().await.unwrap_or(Value::Null))
}

async fn post(s: &Srv, tok: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let r = Client::new().post(format!("{}{path}", s.url)).bearer_auth(tok).json(&body).send().await.unwrap();
    let st = r.status();
    (st, r.json().await.unwrap_or(Value::Null))
}

fn cmd_job() -> Value {
    json!({ "kind": { "type": "command", "command": "echo hi" }, "workspace": { "type": "empty" }, "login": "org_key" })
}

#[tokio::test]
async fn health_needs_no_auth_but_everything_else_does() {
    let s = start().await;
    let r = Client::new().get(format!("{}/health", s.url)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    for path in ["/v1/me", "/v1/jobs", "/v1/machines", "/v1/inbox", "/v1/tasks", "/v1/usage"] {
        let r = Client::new().get(format!("{}{path}", s.url)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path} without token");
        let (st, _) = get(&s, "bogus-token", path).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{path} with bad token");
    }
}

#[tokio::test]
async fn pairing_errors_are_clear() {
    let s = start().await;
    let r = Client::new()
        .post(format!("{}/v1/pair", s.url))
        .json(&json!({ "code": "NOPE", "device_name": "x", "public_key": KEY }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["error"], "unknown pairing code");
    let r = Client::new().post(format!("{}/v1/pair", s.url)).body("not json").header("content-type", "application/json").send().await.unwrap();
    assert!(r.status().is_client_error());
}

#[tokio::test]
async fn full_job_lifecycle_over_http() {
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "mine").await;
    let (w, _) = pair(&s, "rahul", "rahul-mac").await;
    let (st, v) = post(&s, &me, "/v1/jobs", cmd_job()).await;
    assert_eq!(st, StatusCode::OK);
    let id = v["id"].as_str().unwrap().to_string();

    let hb = json!({ "telemetry": {}, "manifest": manifest(), "available": true, "running": [] });
    let (_, r) = post(&s, &w, "/v1/heartbeat", hb).await;
    let a: Vec<Assignment> = serde_json::from_value(r["assignments"].clone()).unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].epoch, 1);

    let ev = |seq: u64, kind: Value| json!({ "job_id": id, "epoch": 1, "seq": seq, "at_ms": 0, "kind": kind });
    let (st, r) = post(&s, &w, &format!("/v1/jobs/{id}/events"), json!({ "epoch": 1, "events": [
        ev(1, json!({ "type": "output", "stream": "out", "data": "hi\n" })),
        ev(2, json!({ "type": "finished", "ok": true, "result": "hi", "exit_code": 0, "cost_usd": null })),
    ]}))
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r["accepted"], 2);
    assert_eq!(r["fenced"], false);

    let (_, job) = get(&s, &me, &format!("/v1/jobs/{id}")).await;
    assert_eq!(job["status"], "done");
    assert_eq!(job["machine_name"], "rahul-mac");
    let (_, events) = get(&s, &me, &format!("/v1/jobs/{id}/events?after=0")).await;
    assert_eq!(events.as_array().unwrap().len(), 2);
    assert_eq!(events[0]["kind"]["type"], "output");
    let (_, after) = get(&s, &me, &format!("/v1/jobs/{id}/events?after={}", events[0]["id"])).await;
    assert_eq!(after.as_array().unwrap().len(), 1, "after= pages correctly");
}

#[tokio::test]
async fn teammates_cannot_see_or_control_each_others_jobs() {
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "mine").await;
    let (eve, _) = pair(&s, "eve", "eve-mac").await;
    let (_, v) = post(&s, &me, "/v1/jobs", cmd_job()).await;
    let id = v["id"].as_str().unwrap();
    assert_eq!(get(&s, &eve, &format!("/v1/jobs/{id}")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&s, &eve, &format!("/v1/jobs/{id}/events")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(post(&s, &eve, &format!("/v1/jobs/{id}/cancel"), json!({})).await.0, StatusCode::FORBIDDEN);
    assert_eq!(post(&s, &eve, &format!("/v1/jobs/{id}/confirm"), json!({ "proceed": true })).await.0, StatusCode::FORBIDDEN);
    let fake = json!({ "epoch": 1, "events": [{ "job_id": id, "epoch": 1, "seq": 1, "at_ms": 0,
        "kind": { "type": "finished", "ok": true, "result": "forged", "exit_code": 0, "cost_usd": null } }] });
    let (_, r) = post(&s, &eve, &format!("/v1/jobs/{id}/events"), fake).await;
    assert_eq!(r["fenced"], true, "a device that does not hold the lease cannot finish the job");
    let (_, job) = get(&s, &me, &format!("/v1/jobs/{id}")).await;
    assert_eq!(job["status"], "queued");
    assert_eq!((get(&s, &eve, "/v1/jobs").await.1).as_array().unwrap().len(), 0, "job list is per requester");
}

#[tokio::test]
async fn reserved_message_kinds_cannot_be_forged() {
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "mine").await;
    for kind in ["stop", "job"] {
        let (st, _) = post(&s, &me, "/v1/messages", json!({ "to": "rahul", "text": "STOP", "kind": kind })).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{kind}");
    }
    assert_eq!(post(&s, &me, "/v1/messages", json!({ "to": "rahul", "text": "  " })).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(post(&s, &me, "/v1/messages", json!({ "to": "rahul", "text": "hi" })).await.0, StatusCode::OK);
}

#[tokio::test]
async fn blobs_round_trip_and_are_private() {
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "mine").await;
    let (eve, _) = pair(&s, "eve", "eve-mac").await;
    let data = b"snapshot bytes \x00\x01\x02".to_vec();
    let r = Client::new().post(format!("{}/v1/blobs", s.url)).bearer_auth(&me).body(data.clone()).send().await.unwrap();
    let id = r.json::<Value>().await.unwrap()["id"].as_str().unwrap().to_string();
    let got = Client::new().get(format!("{}/v1/blobs/{id}", s.url)).bearer_auth(&me).send().await.unwrap();
    assert_eq!(got.bytes().await.unwrap().to_vec(), data);
    let other = Client::new().get(format!("{}/v1/blobs/{id}", s.url)).bearer_auth(&eve).send().await.unwrap();
    assert_eq!(other.status(), StatusCode::NOT_FOUND);
    let trav = Client::new().get(format!("{}/v1/blobs/..%2F..%2Fetc%2Fpasswd", s.url)).bearer_auth(&me).send().await.unwrap();
    assert_eq!(trav.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn validation_errors() {
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "mine").await;
    let empty = json!({ "kind": { "type": "command", "command": " " }, "workspace": { "type": "empty" }, "login": "org_key" });
    assert_eq!(post(&s, &me, "/v1/jobs", empty).await.0, StatusCode::BAD_REQUEST);
    let r = Client::new().post(format!("{}/v1/jobs", s.url)).bearer_auth(&me).json(&json!({ "kind": "nonsense" })).send().await.unwrap();
    assert!(r.status().is_client_error());
    let missing_blob = json!({ "kind": { "type": "command", "command": "ls" },
        "workspace": { "type": "snapshot", "blob": "f".repeat(64), "repo_name": "r" }, "login": "org_key" });
    assert_eq!(post(&s, &me, "/v1/jobs", missing_blob).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(post(&s, &me, "/v1/tasks/x/explode", json!({})).await.0, StatusCode::NOT_FOUND);
    assert_eq!(get(&s, &me, "/v1/jobs/job-nope").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn concurrent_heartbeats_never_double_assign() {
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "mine").await;
    for _ in 0..20 {
        post(&s, &me, "/v1/jobs", cmd_job()).await;
    }
    s.state.store.lock().unwrap().set_limit("avinash", 100, now_ms()).unwrap();
    let mut workers = vec![];
    for i in 0..10 {
        workers.push(pair(&s, &format!("w{i}"), &format!("w{i}-mac")).await.0);
    }
    let mut handles = vec![];
    for w in workers {
        let url = s.url.clone();
        handles.push(tokio::spawn(async move {
            let mut ids = vec![];
            for _ in 0..3 {
                let r: Value = Client::new()
                    .post(format!("{url}/v1/heartbeat"))
                    .bearer_auth(&w)
                    .json(&json!({ "telemetry": {}, "manifest": manifest(), "available": true, "running": [] }))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                for a in r["assignments"].as_array().unwrap() {
                    ids.push(a["job_id"].as_str().unwrap().to_string());
                }
            }
            ids
        }));
    }
    let mut all = vec![];
    for h in handles {
        all.extend(h.await.unwrap());
    }
    let n = all.len();
    all.sort();
    all.dedup();
    assert_eq!(n, all.len(), "a job was handed to two machines");
    assert_eq!(n, 20, "10 machines × 2 slots take all 20 jobs");
}

#[tokio::test]
async fn admins_invite_teammates_over_http_and_members_cannot() {
    let s = start().await;
    let (admin, _) = pair(&s, "avinash", "avinash-mac").await;
    s.state.store.lock().unwrap().set_admin("avinash", true, now_ms()).unwrap();
    s.state.store.lock().unwrap().set_team_name("Payments squad").unwrap();

    let (st, team) = get(&s, &admin, "/v1/team").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(team["name"], "Payments squad");
    assert_eq!(team["me"], "avinash");
    assert_eq!(team["admin"], true);

    let (st, inv) = post(&s, &admin, "/v1/invites", json!({ "user": "rahul" })).await;
    assert_eq!(st, StatusCode::OK);
    let code = inv["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 11, "XXXXX-XXXXX");

    // The invited teammate pairs with the code, typed in lower case.
    let v: Value = Client::new()
        .post(format!("{}/v1/pair", s.url))
        .json(&json!({ "code": code.to_lowercase(), "device_name": "rahul-mac", "public_key": KEY }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rahul = v["token"].as_str().unwrap().to_string();
    let (_, team) = get(&s, &rahul, "/v1/team").await;
    assert_eq!(team["admin"], false);
    assert_eq!(team["members"].as_array().unwrap().len(), 2);

    let (st, _) = post(&s, &rahul, "/v1/invites", json!({ "user": "priya" })).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "members cannot invite");
    let (st, log) = get(&s, &admin, "/v1/audit").await;
    assert_eq!(st, StatusCode::OK);
    assert!(log.as_array().unwrap().iter().any(|e| e["action"] == "invited" && e["target"] == "rahul"));
    let (st, _) = get(&s, &rahul, "/v1/audit").await;
    assert_eq!(st, StatusCode::FORBIDDEN, "members cannot read the audit log");
    let (st, _) = post(&s, &admin, "/v1/invites", json!({ "user": "bad name!" })).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = get(&s, "nope", "/v1/team").await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

async fn ws(s: &Srv, tok: &str, path: &str) -> Result<tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>, u16> {
    use tokio_tungstenite::tungstenite::{Error, client::IntoClientRequest};
    let mut req = format!("{}{path}", s.url.replace("http://", "ws://")).into_client_request().unwrap();
    req.headers_mut().insert("authorization", format!("Bearer {tok}").parse().unwrap());
    match tokio_tungstenite::connect_async(req).await {
        Ok((w, _)) => Ok(w),
        Err(Error::Http(r)) => Err(r.status().as_u16()),
        Err(e) => panic!("{e}"),
    }
}

#[tokio::test]
async fn port_forwarding_only_for_the_requester_and_declared_ports() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "avinash-mac").await;
    let (rahul, _) = pair(&s, "rahul", "rahul-mac").await;
    let (priya, _) = pair(&s, "priya", "priya-mac").await;
    let mut spec = cmd_job();
    spec["ports"] = json!([3000]);
    let (_, v) = post(&s, &me, "/v1/jobs", spec).await;
    let id = v["id"].as_str().unwrap().to_string();

    let connect = format!("/v1/jobs/{id}/tunnel/connect?port=3000");
    assert_eq!(ws(&s, &me, &connect).await.err(), Some(409), "not running anywhere yet");
    let hb = json!({ "telemetry": { "cpu_pct": 5.0, "mem_pct": 20.0, "on_battery": false, "owner_idle_secs": 0, "paused": false },
                     "manifest": manifest(), "available": true, "running": [] });
    let (_, r) = post(&s, &rahul, "/v1/heartbeat", hb.clone()).await;
    assert_eq!(r["assignments"].as_array().unwrap().len(), 1);

    assert_eq!(ws(&s, &priya, &format!("/v1/jobs/{id}/tunnel/control")).await.err(), Some(403), "only the machine running it");
    let mut control = ws(&s, &rahul, &format!("/v1/jobs/{id}/tunnel/control")).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(ws(&s, &priya, &connect).await.err(), Some(403), "only the person who sent the job");
    assert_eq!(ws(&s, &me, &format!("/v1/jobs/{id}/tunnel/connect?port=22")).await.err(), Some(403), "only declared ports");

    let mut client = ws(&s, &me, &connect).await.unwrap();
    let open: TunnelOpen = match control.next().await.unwrap().unwrap() {
        Message::Text(t) => serde_json::from_str(&t).unwrap(),
        m => panic!("{m:?}"),
    };
    assert_eq!(open.port, 3000);
    assert_eq!(ws(&s, &priya, &format!("/v1/tunnel/{}/accept", open.conn)).await.err(), Some(403), "another machine cannot take the connection");
    let mut worker = ws(&s, &rahul, &format!("/v1/tunnel/{}/accept", open.conn)).await.unwrap();
    client.send(Message::Binary(b"GET / HTTP/1.0\r\n\r\n".to_vec().into())).await.unwrap();
    assert_eq!(worker.next().await.unwrap().unwrap(), Message::Binary(b"GET / HTTP/1.0\r\n\r\n".to_vec().into()));
    worker.send(Message::Binary(b"HTTP/1.0 200 OK\r\n\r\nhi".to_vec().into())).await.unwrap();
    assert_eq!(client.next().await.unwrap().unwrap(), Message::Binary(b"HTTP/1.0 200 OK\r\n\r\nhi".to_vec().into()));
    assert_eq!(ws(&s, &rahul, &format!("/v1/tunnel/{}/accept", open.conn)).await.err(), Some(404), "a connection is taken once");
}

#[tokio::test]
async fn web_dashboard_with_a_read_only_expiring_token() {
    let s = start().await;
    let (me, _) = pair(&s, "avinash", "avinash-mac").await;
    // The page itself, with strict headers.
    let r = Client::new().get(format!("{}/dashboard", s.url)).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let csp = r.headers()["content-security-policy"].to_str().unwrap().to_string();
    assert!(csp.contains("connect-src 'self'") && csp.contains("frame-ancestors 'none'"));
    assert!(r.text().await.unwrap().contains("Read-only dashboard"));
    // A token only a device can mint.
    let (st, _) = post(&s, "nope", "/v1/web-tokens", json!({})).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (st, v) = post(&s, &me, "/v1/web-tokens", json!({})).await;
    assert_eq!(st, StatusCode::OK);
    let web = v["token"].as_str().unwrap().to_string();
    // It reads…
    for p in ["/v1/team", "/v1/machines", "/v1/jobs", "/v1/usage"] {
        assert_eq!(get(&s, &web, p).await.0, StatusCode::OK, "{p}");
    }
    // …and can do nothing else.
    assert_eq!(post(&s, &web, "/v1/jobs", cmd_job()).await.0, StatusCode::UNAUTHORIZED, "cannot send work");
    assert_eq!(post(&s, &web, "/v1/invites", json!({ "user": "x" })).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(post(&s, &web, "/v1/messages", json!({ "text": "hi" })).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(post(&s, &web, "/v1/web-tokens", json!({})).await.0, StatusCode::UNAUTHORIZED, "cannot mint more");
    assert_eq!(get(&s, &web, "/v1/inbox").await.0, StatusCode::UNAUTHORIZED, "no private messages");
    // Expired tokens stop working.
    let old = s.state.store.lock().unwrap().create_web_token("avinash", 1, now_ms() - 10_000).unwrap();
    assert_eq!(get(&s, &old, "/v1/team").await.0, StatusCode::UNAUTHORIZED);
}
