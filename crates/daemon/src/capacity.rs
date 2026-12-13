//! Owner-first sharing rules: when this machine accepts work, and when a running
//! job must hand off because the owner needs the power back.

use idlehands_proto::Telemetry;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    /// Share of CPU and memory always kept free for the owner (percent).
    pub owner_reserve_pct: f32,
    /// No jobs on battery below this charge (percent). `None` = no limit.
    pub battery_floor_pct: Option<f32>,
    /// Sustained-overload window before a running job hands off (samples).
    pub preempt_samples: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self { owner_reserve_pct: 40.0, battery_floor_pct: Some(30.0), preempt_samples: 15 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub available: bool,
    pub reason: String,
}

fn battery_low(t: &Telemetry, p: &Policy) -> bool {
    match (t.on_battery, t.battery_pct, p.battery_floor_pct) {
        (true, Some(pct), Some(floor)) => pct < floor,
        _ => false,
    }
}

/// Can this machine take a new job right now?
pub fn decide(t: &Telemetry, p: &Policy) -> Decision {
    let limit = 100.0 - p.owner_reserve_pct;
    let no = |r: &str| Decision { available: false, reason: r.to_string() };
    if t.paused {
        return no("owner paused sharing");
    }
    if battery_low(t, p) {
        return no("battery below the owner's floor");
    }
    if t.cpu_pct > limit {
        return no("CPU is inside the owner's reserve");
    }
    if t.mem_pct > limit {
        return no("memory is inside the owner's reserve");
    }
    Decision { available: true, reason: "spare capacity".into() }
}

/// Should running borrowed jobs hand off? Looks at the recent samples
/// (newest last). Pause and low battery act at once; load must be sustained,
/// and CPU load only counts while the owner is actually using the machine.
pub fn should_preempt(history: &[Telemetry], p: &Policy) -> Option<String> {
    let last = history.last()?;
    if last.paused {
        return Some("owner paused sharing".into());
    }
    if battery_low(last, p) {
        return Some("battery below the owner's floor".into());
    }
    if history.len() < p.preempt_samples {
        return None;
    }
    let window = &history[history.len() - p.preempt_samples..];
    if window.iter().all(|t| t.mem_pct > 92.0) {
        return Some("memory nearly full".into());
    }
    // The owner needs the power back when the machine is saturated AND the
    // owner (not the borrowed job) is using a big share of it.
    let owner_cpu = |t: &Telemetry| (t.cpu_pct - t.jobs_cpu_pct).max(0.0);
    if window.iter().all(|t| t.owner_idle_secs < 60 && t.cpu_pct > 90.0 && owner_cpu(t) >= p.owner_reserve_pct * 0.75) {
        return Some("owner needs the power back".into());
    }
    None
}

/// Is the local machine overloaded (used to suggest offloading heavy commands)?
pub fn is_overloaded(t: &Telemetry) -> bool {
    t.cpu_pct > 80.0 || t.mem_pct > 85.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(cpu: f32, mem: f32) -> Telemetry {
        Telemetry { cpu_pct: cpu, mem_pct: mem, ..Default::default() }
    }

    #[test]
    fn shares_spare_capacity_while_owner_works() {
        let mut busy_owner = t(30.0, 50.0);
        busy_owner.owner_idle_secs = 2;
        assert!(decide(&busy_owner, &Policy::default()).available);
    }

    #[test]
    fn respects_reserve_pause_and_battery() {
        let p = Policy::default();
        assert!(!decide(&t(70.0, 20.0), &p).available);
        assert!(!decide(&t(20.0, 70.0), &p).available);
        let mut paused = t(1.0, 1.0);
        paused.paused = true;
        assert_eq!(decide(&paused, &p).reason, "owner paused sharing");
        let mut batt = t(1.0, 1.0);
        batt.on_battery = true;
        batt.battery_pct = Some(20.0);
        assert!(!decide(&batt, &p).available);
        batt.battery_pct = Some(80.0);
        assert!(decide(&batt, &p).available);
        let no_floor = Policy { battery_floor_pct: None, ..p };
        batt.battery_pct = Some(5.0);
        assert!(decide(&batt, &no_floor).available);
    }

    #[test]
    fn preempts_immediately_on_pause() {
        let mut x = t(1.0, 1.0);
        x.paused = true;
        assert!(should_preempt(&[x], &Policy::default()).is_some());
    }

    #[test]
    fn short_spikes_do_not_preempt() {
        let p = Policy { preempt_samples: 3, ..Default::default() };
        let mut spike = t(95.0, 40.0);
        spike.owner_idle_secs = 1;
        let calm = t(20.0, 40.0);
        assert!(should_preempt(&[calm, spike, spike], &p).is_none());
        assert!(should_preempt(&[spike, spike, spike], &p).is_some());
    }

    #[test]
    fn high_cpu_with_idle_owner_is_the_jobs_own_load() {
        let p = Policy { preempt_samples: 3, ..Default::default() };
        let mut x = t(95.0, 40.0);
        x.owner_idle_secs = 900;
        assert!(should_preempt(&[x, x, x], &p).is_none());
    }

    #[test]
    fn busy_job_with_lightly_active_owner_keeps_running() {
        let p = Policy { preempt_samples: 3, ..Default::default() };
        let mut x = t(95.0, 40.0);
        x.owner_idle_secs = 1;
        x.jobs_cpu_pct = 88.0; // the job itself is using the CPU; owner only ~7%
        assert!(should_preempt(&[x, x, x], &p).is_none());
        x.jobs_cpu_pct = 40.0; // owner now uses ~55%
        assert!(should_preempt(&[x, x, x], &p).is_some());
    }

    #[test]
    fn sustained_memory_pressure_preempts() {
        let p = Policy { preempt_samples: 2, ..Default::default() };
        let mut x = t(10.0, 95.0);
        x.owner_idle_secs = 900;
        assert_eq!(should_preempt(&[x, x], &p).as_deref(), Some("memory nearly full"));
    }

    #[test]
    fn overload_detection() {
        assert!(is_overloaded(&t(85.0, 10.0)));
        assert!(is_overloaded(&t(10.0, 90.0)));
        assert!(!is_overloaded(&t(50.0, 50.0)));
    }
}
