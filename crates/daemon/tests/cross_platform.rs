//! End-to-end on any OS (Windows, macOS, Linux): a team server, two machines
//! paired with the real `idlehands` binary, a lending daemon, and jobs.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_idlehands");

struct Team {
    url: String,
    state: idlehands_server::api::Shared,
    dir: tempfile::TempDir,
    daemons: Vec<Child>,
}

impl Drop for Team {
    fn drop(&mut self) {
        for d in &mut self.daemons {
            let _ = d.kill();
            let _ = d.wait();
        }
    }
}

fn home(t: &Team, who: &str) -> PathBuf {
    t.dir.path().join(who)
}

fn ih(t: &Team, who: &str, args: &[&str]) -> std::process::Output {
    Command::new(BIN).args(args).env("IDLEHANDS_HOME", home(t, who)).current_dir(t.dir.path()).stdin(Stdio::null()).output().unwrap()
}

fn text(o: &std::process::Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn wait_for(secs: u64, mut f: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    false
}

async fn team() -> Team {
    let dir = tempfile::tempdir().unwrap();
    let running = idlehands_server::start(&dir.path().join("server"), "127.0.0.1:0", 90_000).await.unwrap();
    let url = format!("http://{}", running.addr);
    Team { url, state: running.state, dir, daemons: vec![] }
}

fn pair(t: &Team, who: &str, device: &str) {
    let code = t.state.store.lock().unwrap().create_invite(who, 60_000, idlehands_proto::now_ms()).unwrap();
    let o = ih(t, who, &["pair", &t.url, &code, "--name", device, "--level", "L3"]);
    assert!(o.status.success(), "{}", text(&o));
    // Test machines can be busy: keep a tiny owner reserve and ignore the battery.
    let cfg = home(t, who).join("config.json");
    let mut c: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
    c["sharing"]["owner_reserve_pct"] = 2.into();
    c["sharing"]["battery_floor_pct"] = serde_json::Value::Null;
    std::fs::write(&cfg, c.to_string()).unwrap();
}

fn start_daemon(t: &mut Team, who: &str) {
    let log = std::fs::File::create(t.dir.path().join(format!("{who}.log"))).unwrap();
    // A calm machine, whatever else the test runner is doing: lending decisions
    // under real load are covered by the capacity tests.
    let tel = t.dir.path().join(format!("{who}.tel"));
    std::fs::write(&tel, r#"{"cpu_pct":5,"mem_pct":30,"on_battery":false,"owner_idle_secs":600,"paused":false}"#).unwrap();
    let child = Command::new(BIN)
        .arg("daemon")
        .env("IDLEHANDS_HOME", home(t, who))
        .env("IDLEHANDS_FAKE_TELEMETRY", &tel)
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .unwrap();
    t.daemons.push(child);
}

fn sharing(t: &Team, device: &str) -> bool {
    text(&ih(t, "me", &["machines"])).lines().any(|l| l.starts_with(device) && l.contains("sharing"))
}

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_run_on_a_teammates_machine_on_every_os() {
    let mut t = team().await;
    pair(&t, "me", "me-pc");
    pair(&t, "rahul", "rahul-pc");
    start_daemon(&mut t, "rahul");
    assert!(wait_for(40, || sharing(&t, "rahul-pc")), "the lender shares: {}", text(&ih(&t, "me", &["machines"])));

    // Output and exit code come back.
    let o = ih(&t, "me", &["run", "--no-files", "--wait-secs", "120", "--", "echo hello-from-the-job && exit 3"]);
    assert!(text(&o).contains("hello-from-the-job"), "{}", text(&o));
    assert_eq!(o.status.code(), Some(3), "{}", text(&o));

    // A second daemon for the same machine is refused.
    let o = ih(&t, "rahul", &["daemon"]);
    assert!(!o.status.success() && text(&o).contains("already running"), "{}", text(&o));

    // Something the job leaves running in the background stops with the job.
    let beat = t.dir.path().join("heartbeat.txt");
    let b = beat.display().to_string().replace('\\', "/");
    let cmd = format!("(while true; do echo x >> '{b}'; sleep 0.2; done) & sleep 1; echo started");
    let o = ih(&t, "me", &["run", "--no-files", "--wait-secs", "120", "--", &cmd]);
    assert!(text(&o).contains("started"), "{}", text(&o));
    std::thread::sleep(Duration::from_secs(5));
    let a = file_size(&beat);
    assert!(a > 0, "the background loop ran");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(file_size(&beat), a, "nothing the job started is still running");

    // Cancelling stops a running job.
    let marker = t.dir.path().join("never.txt");
    let m = marker.display().to_string().replace('\\', "/");
    let o = ih(&t, "me", &["run", "--no-files", "--wait-secs", "1", "--", &format!("sleep 6; echo late > '{m}'")]);
    let out = text(&o);
    let id = out.split_whitespace().find(|w| w.starts_with("job-")).unwrap().trim_end_matches(':').to_string();
    assert!(wait_for(30, || text(&ih(&t, "me", &["job", &id])).contains("running on")));
    assert!(ih(&t, "me", &["cancel", &id]).status.success());
    std::thread::sleep(Duration::from_secs(9));
    assert!(!marker.exists(), "the cancelled job was stopped");
}

/// Windows Safe mode for real: creates the hidden account and its firewall rule.
/// Runs on CI (administrator) with IDLEHANDS_ALLOW_SYSTEM_CHANGES=1 and --ignored.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "creates a Windows account and firewall rule"]
async fn windows_safe_mode_isolates_jobs() {
    if std::env::var("IDLEHANDS_ALLOW_SYSTEM_CHANGES").as_deref() != Ok("1") {
        return;
    }
    let mut t = team().await;
    pair(&t, "me", "me-pc");
    pair(&t, "rahul", "rahul-pc");
    let cfg = home(&t, "rahul").join("config.json");
    let mut c: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
    c["sharing"]["level"] = "L2".into();
    std::fs::write(&cfg, c.to_string()).unwrap();
    let o = ih(&t, "rahul", &["setup-l2"]);
    assert!(o.status.success(), "{}", text(&o));
    let d = ih(&t, "rahul", &["doctor"]);
    assert!(text(&d).contains("access level L2 ready"), "{}", text(&d));
    assert!(text(&d).contains("firewall on"), "{}", text(&d));
    start_daemon(&mut t, "rahul");
    assert!(wait_for(40, || sharing(&t, "rahul-pc")), "{}", text(&ih(&t, "me", &["machines"])));

    let o = ih(&t, "me", &["run", "--no-files", "--wait-secs", "180", "--", "whoami"]);
    assert!(text(&o).to_lowercase().contains("idlehands"), "runs as the hidden account: {}", text(&o));

    let secret = PathBuf::from(std::env::var("USERPROFILE").unwrap()).join("ih-owner-secret.txt");
    std::fs::write(&secret, "owner-private").unwrap();
    let p = secret.display().to_string().replace('\\', "/");
    let o = ih(&t, "me", &["run", "--no-files", "--wait-secs", "180", "--", &format!("cat '{p}' || echo denied")]);
    assert!(!text(&o).contains("owner-private") && text(&o).contains("denied"), "cannot read the owner's files: {}", text(&o));
    let _ = std::fs::remove_file(&secret);

    let o = ih(&t, "me", &["run", "--no-files", "--wait-secs", "180", "--", "curl -s -m 8 --noproxy '*' -o /dev/null https://example.com && echo direct-open || echo direct-blocked"]);
    assert!(text(&o).contains("direct-blocked"), "firewall: {}", text(&o));
    let o = ih(&t, "me", &["run", "--no-files", "--wait-secs", "180", "--", "curl -sS -m 20 -o /dev/null -w '%{http_code}' https://registry.npmjs.org/ 2>&1"]);
    assert!(text(&o).contains("200"), "allowlisted sites work through the proxy: {}", text(&o));
}
