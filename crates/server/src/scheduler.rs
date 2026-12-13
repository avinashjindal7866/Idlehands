//! Placement and fairness. Pure functions: no I/O, fully unit-tested.

use idlehands_proto::{JobKind, JobSpec, LoginMode, Manifest, Telemetry, WorkspaceSource};
use std::collections::HashMap;

/// Most jobs one machine runs at once (protects the owner).
pub const MAX_JOBS_PER_MACHINE: usize = 2;

#[derive(Debug, Clone)]
pub struct MachineView {
    pub id: String,
    pub user: String,
    pub manifest: Option<Manifest>,
    pub telemetry: Telemetry,
    pub available: bool,
    pub online: bool,
    pub running_jobs: usize,
    /// Host-account jobs already run today on this machine.
    pub host_jobs_today: u32,
}

#[derive(Debug, Clone)]
pub struct QueuedJob {
    pub id: String,
    pub requester: String,
    pub origin_device: Option<String>,
    pub spec: JobSpec,
    pub created_ms: u64,
    /// Machine that last held this job (avoid bouncing straight back).
    pub previous_machine: Option<String>,
    /// Machines whose owner moved this job off them: never placed there again.
    pub avoid: Vec<String>,
}

/// Why a machine cannot take a job. `None` from [`ineligible`] means it can.
pub fn ineligible(job: &QueuedJob, m: &MachineView) -> Option<&'static str> {
    let Some(man) = m.manifest.as_ref() else {
        return Some("machine has not reported its setup yet");
    };
    if !m.online {
        return Some("offline");
    }
    if !m.available || m.telemetry.paused {
        return Some("not sharing right now");
    }
    if m.running_jobs >= MAX_JOBS_PER_MACHINE {
        return Some("busy");
    }
    if job.origin_device.as_deref() == Some(m.id.as_str()) {
        return Some("this is the machine the job came from");
    }
    if man.personal && m.user != job.requester {
        return Some("that machine only runs its owner's jobs");
    }
    if job.avoid.contains(&m.id) {
        return Some("its owner moved it off that machine");
    }
    let needs = &job.spec.needs;
    if let Some(only) = &needs.machine {
        if only != &m.id && only != &m.user {
            return Some("job pinned to another machine");
        }
    }
    if let Some(min) = needs.min_level {
        if man.level < min {
            return Some("access level too low");
        }
    }
    if needs.apps.iter().any(|a| !man.apps.iter().any(|b| b.eq_ignore_ascii_case(a))) {
        return Some("missing a required app");
    }
    if needs.install_packages && !man.install_packages {
        return Some("package installs not allowed");
    }
    if let JobKind::Agent { cli, .. } = &job.spec.kind {
        if man.level == idlehands_proto::AccessLevel::L1 {
            return Some("agent jobs need access level L2 or L3");
        }
        let Some(c) = man.clis.iter().find(|c| &c.name == cli) else { return Some("agent CLI not installed") };
        // Using the lender's own account needs that CLI signed in there.
        if job.spec.login == LoginMode::HostAccount && !c.logged_in {
            return Some("agent CLI is not signed in on that machine");
        }
    }
    let own_machine = m.user == job.requester;
    let login_ok = match job.spec.login {
        LoginMode::ByoApiKey => true,
        LoginMode::OrgKey => man.org_key,
        LoginMode::RequesterLogin => own_machine || man.requester_profiles.contains(&job.requester),
        LoginMode::HostAccount => {
            own_machine
                || (man.host_account.enabled
                    && man.host_account.allowed_users.contains(&job.requester)
                    && m.host_jobs_today < man.host_account.daily_limit)
        }
    };
    if !login_ok {
        return Some("login option not available on this machine");
    }
    None
}

fn repo_key(ws: &WorkspaceSource) -> Option<&str> {
    match ws {
        WorkspaceSource::Git { url, .. } => Some(url.as_str()),
        WorkspaceSource::Snapshot { repo_name, .. } => Some(repo_name.as_str()),
        WorkspaceSource::Empty => None,
    }
}

/// Higher is better. Spare capacity dominates; warm repos and idle owners help.
pub fn score(job: &QueuedJob, m: &MachineView) -> f64 {
    let t = &m.telemetry;
    let mut s = (100.0 - t.cpu_pct as f64).max(0.0) * 0.5 + (100.0 - t.mem_pct as f64).max(0.0) * 0.5;
    if let (Some(man), Some(key)) = (&m.manifest, repo_key(&job.spec.workspace)) {
        if man.warm_repos.iter().any(|r| r == key) {
            s += 30.0;
        }
    }
    if t.on_battery {
        s -= 50.0;
    }
    if t.owner_idle_secs >= 600 {
        s += 10.0;
    }
    if job.previous_machine.as_deref() == Some(m.id.as_str()) {
        s -= 40.0;
    }
    s -= 15.0 * m.running_jobs as f64;
    s
}

/// Order the queue fairly: priority first, then whoever has the fewest jobs
/// running, then oldest. (Per-user limits are applied in [`plan`], when a job
/// is actually placed, so a job nothing can run never blocks the same
/// person's other jobs.)
pub fn fair_order<'a>(queue: &'a [QueuedJob], running_per_user: &HashMap<String, usize>) -> Vec<&'a QueuedJob> {
    let mut v: Vec<&QueuedJob> = queue.iter().collect();
    v.sort_by(|a, b| {
        let ra = running_per_user.get(&a.requester).copied().unwrap_or(0);
        let rb = running_per_user.get(&b.requester).copied().unwrap_or(0);
        b.spec.priority.cmp(&a.spec.priority).then(ra.cmp(&rb)).then(a.created_ms.cmp(&b.created_ms))
    });
    v
}

/// Plan assignments for the whole pool: (job_id, machine_id) pairs.
pub fn plan(
    queue: &[QueuedJob],
    machines: &[MachineView],
    running_per_user: &HashMap<String, usize>,
    limits: &HashMap<String, usize>,
    default_limit: usize,
) -> Vec<(String, String)> {
    let mut ms: Vec<MachineView> = machines.to_vec();
    let mut counts = running_per_user.clone();
    let mut out = Vec::new();
    for job in fair_order(queue, running_per_user) {
        let limit = limits.get(&job.requester).copied().unwrap_or(default_limit);
        if counts.get(&job.requester).copied().unwrap_or(0) >= limit {
            continue;
        }
        let best = ms
            .iter()
            .enumerate()
            .filter(|(_, m)| ineligible(job, m).is_none())
            .max_by(|(_, a), (_, b)| score(job, a).partial_cmp(&score(job, b)).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(i, _)| i);
        if let Some(i) = best {
            out.push((job.id.clone(), ms[i].id.clone()));
            *counts.entry(job.requester.clone()).or_insert(0) += 1;
            ms[i].running_jobs += 1;
            if job.spec.login == LoginMode::HostAccount && ms[i].user != job.requester {
                ms[i].host_jobs_today += 1;
            }
        }
    }
    out
}

/// Explain why nothing can run a job (shown to the requester while it waits).
pub fn waiting_reason(job: &QueuedJob, machines: &[MachineView]) -> String {
    if machines.is_empty() {
        return "no machines are connected".into();
    }
    let mut reasons: Vec<String> = machines
        .iter()
        .filter_map(|m| {
            let r = ineligible(job, m)?;
            if r != "missing a required app" {
                return Some(r.to_string());
            }
            // Name exactly what that machine lacks.
            let have: &[String] = m.manifest.as_ref().map(|x| x.apps.as_slice()).unwrap_or(&[]);
            let missing: Vec<&str> = job.spec.needs.apps.iter().filter(|a| !have.iter().any(|h| h.eq_ignore_ascii_case(a))).map(String::as_str).collect();
            Some(format!("no {}", missing.join(" or ")))
        })
        .collect();
    reasons.sort();
    reasons.dedup();
    if reasons.is_empty() {
        "waiting for a free slot".into()
    } else {
        format!("no machine fits: {}", reasons.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idlehands_proto::{AccessLevel, CliInfo, HostAccountPolicy, Needs, Priority};

    fn manifest() -> Manifest {
        Manifest {
            os: "macos".into(),
            arch: "aarch64".into(),
            level: AccessLevel::L2,
            apps: vec!["android-studio".into()],
            clis: vec![CliInfo { name: "claude".into(), version: None, logged_in: true }],
            install_packages: true,
            warm_repos: vec![],
            org_key: false,
            requester_profiles: vec![],
            host_account: HostAccountPolicy::default(),
            personal: false,
        }
    }

    fn machine(id: &str, user: &str) -> MachineView {
        MachineView {
            id: id.into(),
            user: user.into(),
            manifest: Some(manifest()),
            telemetry: Telemetry { cpu_pct: 20.0, mem_pct: 40.0, ..Default::default() },
            available: true,
            online: true,
            running_jobs: 0,
            host_jobs_today: 0,
        }
    }

    fn job(id: &str, requester: &str, login: LoginMode) -> QueuedJob {
        QueuedJob {
            id: id.into(),
            requester: requester.into(),
            origin_device: Some("origin".into()),
            spec: JobSpec {
                kind: JobKind::Command { command: "npm test".into() },
                workspace: WorkspaceSource::Empty,
                needs: Needs::default(),
                login,
                priority: Priority::Normal,
                secret_names: vec![],
                max_minutes: 30,
                collect: vec![],
                ports: vec![],
            },
            created_ms: 0,
            previous_machine: None,
            avoid: vec![],
        }
    }

    #[test]
    fn machine_without_manifest_is_not_eligible() {
        let mut m = machine("m", "r");
        m.manifest = None;
        assert!(ineligible(&job("j", "a", LoginMode::ByoApiKey), &m).is_some());
    }

    #[test]
    fn byo_key_job_runs_on_teammate_machine() {
        assert_eq!(ineligible(&job("j", "avinash", LoginMode::ByoApiKey), &machine("m", "rahul")), None);
    }

    #[test]
    fn never_runs_on_origin_device() {
        let mut j = job("j", "avinash", LoginMode::ByoApiKey);
        j.origin_device = Some("m".into());
        assert!(ineligible(&j, &machine("m", "avinash")).is_some());
    }

    #[test]
    fn offline_paused_and_busy_machines_are_skipped() {
        let j = job("j", "a", LoginMode::ByoApiKey);
        let mut m = machine("m", "r");
        m.online = false;
        assert_eq!(ineligible(&j, &m), Some("offline"));
        let mut m = machine("m", "r");
        m.telemetry.paused = true;
        assert_eq!(ineligible(&j, &m), Some("not sharing right now"));
        let mut m = machine("m", "r");
        m.running_jobs = MAX_JOBS_PER_MACHINE;
        assert_eq!(ineligible(&j, &m), Some("busy"));
    }

    #[test]
    fn needs_are_matched() {
        let mut j = job("j", "a", LoginMode::ByoApiKey);
        j.spec.needs.apps = vec!["Android-Studio".into()];
        assert_eq!(ineligible(&j, &machine("m", "r")), None);
        j.spec.needs.apps = vec!["xcode".into()];
        assert_eq!(ineligible(&j, &machine("m", "r")), Some("missing a required app"));
        j.spec.needs.apps.clear();
        j.spec.needs.min_level = Some(AccessLevel::L3);
        assert_eq!(ineligible(&j, &machine("m", "r")), Some("access level too low"));
    }

    #[test]
    fn agent_job_needs_its_cli() {
        let mut j = job("j", "a", LoginMode::ByoApiKey);
        j.spec.kind = JobKind::Agent { cli: "codex".into(), prompt: "x".into() };
        assert_eq!(ineligible(&j, &machine("m", "r")), Some("agent CLI not installed"));
    }

    #[test]
    fn personal_machines_run_only_their_owners_jobs() {
        let mut m = machine("m", "rahul");
        m.manifest.as_mut().unwrap().personal = true;
        assert_eq!(ineligible(&job("j", "avinash", LoginMode::ByoApiKey), &m), Some("that machine only runs its owner's jobs"));
        let mut own = job("j", "rahul", LoginMode::ByoApiKey);
        own.origin_device = Some("rahul-laptop".into());
        assert_eq!(ineligible(&own, &m), None, "the owner's other devices may use it");
    }

    #[test]
    fn a_job_its_lender_moved_off_never_returns_there() {
        let mut j = job("j", "a", LoginMode::ByoApiKey);
        j.avoid = vec!["m".into()];
        assert_eq!(ineligible(&j, &machine("m", "r")), Some("its owner moved it off that machine"));
        assert_eq!(ineligible(&j, &machine("m2", "r")), None, "other machines still fine");
    }

    #[test]
    fn host_account_job_needs_the_cli_signed_in_there() {
        let mut j = job("j", "a", LoginMode::HostAccount);
        j.spec.kind = JobKind::Agent { cli: "claude".into(), prompt: "x".into() };
        let mut m = machine("m", "r");
        let man = m.manifest.as_mut().unwrap();
        man.host_account = HostAccountPolicy { enabled: true, allowed_users: vec!["a".into()], daily_limit: 5 };
        man.clis[0].logged_in = false;
        assert_eq!(ineligible(&j, &m), Some("agent CLI is not signed in on that machine"));
        m.manifest.as_mut().unwrap().clis[0].logged_in = true;
        assert_eq!(ineligible(&j, &m), None);
        // A job bringing its own key does not care about the lender's login.
        j.spec.login = LoginMode::ByoApiKey;
        m.manifest.as_mut().unwrap().clis[0].logged_in = false;
        assert_eq!(ineligible(&j, &m), None);
    }

    #[test]
    fn org_key_needs_configured_machine() {
        let j = job("j", "a", LoginMode::OrgKey);
        let mut m = machine("m", "r");
        assert!(ineligible(&j, &m).is_some());
        m.manifest.as_mut().unwrap().org_key = true;
        assert_eq!(ineligible(&j, &m), None);
    }

    #[test]
    fn requester_login_needs_profile_or_own_machine() {
        let j = job("j", "avinash", LoginMode::RequesterLogin);
        let mut m = machine("m", "rahul");
        assert!(ineligible(&j, &m).is_some());
        m.manifest.as_mut().unwrap().requester_profiles.push("avinash".into());
        assert_eq!(ineligible(&j, &m), None);
        assert_eq!(ineligible(&j, &machine("m2", "avinash")), None);
    }

    #[test]
    fn host_account_requires_opt_in_allowlist_and_daily_limit() {
        let j = job("j", "avinash", LoginMode::HostAccount);
        let mut m = machine("m", "rahul");
        assert!(ineligible(&j, &m).is_some(), "off by default");
        m.manifest.as_mut().unwrap().host_account =
            HostAccountPolicy { enabled: true, allowed_users: vec!["avinash".into()], daily_limit: 2 };
        assert_eq!(ineligible(&j, &m), None);
        m.host_jobs_today = 2;
        assert!(ineligible(&j, &m).is_some(), "daily limit reached");
        let other = job("j", "priya", LoginMode::HostAccount);
        m.host_jobs_today = 0;
        assert!(ineligible(&other, &m).is_some(), "not on allowlist");
    }

    #[test]
    fn score_prefers_spare_capacity_warm_repo_and_power() {
        let j = job("j", "a", LoginMode::ByoApiKey);
        let idle = machine("idle", "r");
        let mut busy = machine("busy", "r");
        busy.telemetry.cpu_pct = 90.0;
        assert!(score(&j, &idle) > score(&j, &busy));

        let mut on_batt = machine("b", "r");
        on_batt.telemetry.on_battery = true;
        assert!(score(&j, &idle) > score(&j, &on_batt));

        let mut jw = j.clone();
        jw.spec.workspace = WorkspaceSource::Git { url: "git@x:repo".into(), branch: None };
        let mut warm = machine("w", "r");
        warm.manifest.as_mut().unwrap().warm_repos.push("git@x:repo".into());
        assert!(score(&jw, &warm) > score(&jw, &idle));

        let mut back = j.clone();
        back.previous_machine = Some("idle".into());
        assert!(score(&back, &idle) < score(&j, &idle));
    }

    #[test]
    fn fair_order_priority_then_fewest_running_then_oldest() {
        let mut a1 = job("a1", "a", LoginMode::ByoApiKey);
        a1.created_ms = 1;
        let mut b1 = job("b1", "b", LoginMode::ByoApiKey);
        b1.created_ms = 2;
        let mut c1 = job("c1", "c", LoginMode::ByoApiKey);
        c1.created_ms = 3;
        c1.spec.priority = Priority::Urgent;
        let queue = vec![a1, b1, c1];
        let running = HashMap::from([("a".to_string(), 2usize)]);
        let order: Vec<&str> = fair_order(&queue, &running).iter().map(|j| j.id.as_str()).collect();
        assert_eq!(order, vec!["c1", "b1", "a1"]);
    }

    #[test]
    fn per_user_limit_stops_hogging() {
        let queue: Vec<QueuedJob> = (0..5)
            .map(|i| {
                let mut j = job(&format!("a{i}"), "a", LoginMode::ByoApiKey);
                j.created_ms = i;
                j
            })
            .collect();
        let machines: Vec<MachineView> = (0..5).map(|i| machine(&format!("m{i}"), "r")).collect();
        let p = plan(&queue, &machines, &HashMap::new(), &HashMap::from([("a".to_string(), 2)]), 3);
        assert_eq!(p.len(), 2);
    }

    #[test]
    fn unplaceable_job_does_not_use_up_the_limit() {
        // a's first job needs xcode (no machine has it); a's second job must still run.
        let mut stuck = job("a1", "a", LoginMode::ByoApiKey);
        stuck.created_ms = 1;
        stuck.spec.needs.apps = vec!["xcode".into()];
        let mut ok = job("a2", "a", LoginMode::ByoApiKey);
        ok.created_ms = 2;
        let p = plan(&[stuck, ok], &[machine("m", "r")], &HashMap::new(), &HashMap::from([("a".to_string(), 1)]), 3);
        assert_eq!(p, vec![("a2".to_string(), "m".to_string())]);
    }

    #[test]
    fn agent_jobs_never_go_to_l1() {
        let mut j = job("j", "a", LoginMode::ByoApiKey);
        j.spec.kind = JobKind::Agent { cli: "claude".into(), prompt: "x".into() };
        let mut m = machine("m", "r");
        m.manifest.as_mut().unwrap().level = AccessLevel::L1;
        assert_eq!(ineligible(&j, &m), Some("agent jobs need access level L2 or L3"));
        let mut c = job("c", "a", LoginMode::ByoApiKey);
        c.spec.kind = JobKind::Command { command: "npm test".into() };
        assert_eq!(ineligible(&c, &m), None, "commands are fine in a container");
    }

    #[test]
    fn plan_spreads_jobs_and_respects_machine_slots() {
        let queue: Vec<QueuedJob> = (0..6)
            .map(|i| {
                let mut j = job(&format!("j{i}"), &format!("u{i}"), LoginMode::ByoApiKey);
                j.created_ms = i;
                j
            })
            .collect();
        let machines = vec![machine("m1", "r"), machine("m2", "s")];
        let p = plan(&queue, &machines, &HashMap::new(), &HashMap::new(), 3);
        assert_eq!(p.len(), 2 * MAX_JOBS_PER_MACHINE);
        let on_m1 = p.iter().filter(|(_, m)| m == "m1").count();
        assert_eq!(on_m1, MAX_JOBS_PER_MACHINE);
    }

    #[test]
    fn plan_counts_host_account_usage_within_one_pass() {
        let mut m = machine("m", "rahul");
        m.manifest.as_mut().unwrap().host_account =
            HostAccountPolicy { enabled: true, allowed_users: vec!["avinash".into()], daily_limit: 1 };
        let queue = vec![job("j1", "avinash", LoginMode::HostAccount), job("j2", "avinash", LoginMode::HostAccount)];
        let p = plan(&queue, &[m], &HashMap::new(), &HashMap::new(), 5);
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn waiting_reason_explains() {
        let mut j = job("j", "a", LoginMode::ByoApiKey);
        j.spec.needs.apps = vec!["xcode".into()];
        assert!(waiting_reason(&j, &[machine("m", "r")]).contains("no xcode"), "names the missing app");
        assert_eq!(waiting_reason(&j, &[]), "no machines are connected");
    }
}
