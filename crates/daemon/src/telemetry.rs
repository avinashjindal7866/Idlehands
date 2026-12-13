//! Load signals: CPU, memory pressure, battery, owner keyboard idle time.
//! OS-specific readers are thin; the parsers are pure and unit-tested.

use idlehands_proto::Telemetry;
use std::process::Command;
use sysinfo::System;

pub struct Sampler {
    sys: System,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        let mut sys = System::new();
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        Self { sys }
    }

    /// Take a sample. CPU usage is measured since the previous call, so call
    /// this on a steady interval (the daemon does every 2 s).
    pub fn sample(&mut self, paused: bool) -> Telemetry {
        // Test hook: IDLEHANDS_FAKE_TELEMETRY=<file with Telemetry JSON> replaces the readings.
        if let Some(t) = std::env::var_os("IDLEHANDS_FAKE_TELEMETRY")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Telemetry>(&s).ok())
        {
            return Telemetry { paused: paused || t.paused, ..t };
        }
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        let cpu_pct = self.sys.global_cpu_usage().clamp(0.0, 100.0);
        let mem_pct = memory_pressure_pct().unwrap_or_else(|| {
            let total = self.sys.total_memory().max(1) as f64;
            (self.sys.used_memory() as f64 / total * 100.0) as f32
        });
        let (on_battery, battery_pct) = battery().unwrap_or((false, None));
        Telemetry { cpu_pct, mem_pct, on_battery, battery_pct, owner_idle_secs: owner_idle_secs(), paused, jobs_cpu_pct: 0.0 }
    }
}

/// Share of the whole machine's CPU (0..=100) used by the given process groups.
pub fn group_cpu_pct(pgids: &[u32]) -> f32 {
    let Some(out) = run("ps", &["-A", "-o", "pgid=,pcpu="]) else { return 0.0 };
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f32;
    (sum_group_cpu(&out, pgids) / cores).clamp(0.0, 100.0)
}

/// Sum `ps -o pgid=,pcpu=` lines whose group is in `pgids` (per-core percent).
pub fn sum_group_cpu(ps_out: &str, pgids: &[u32]) -> f32 {
    ps_out
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let g: u32 = it.next()?.parse().ok()?;
            let c: f32 = it.next()?.parse().ok()?;
            pgids.contains(&g).then_some(c)
        })
        .sum()
}

fn run(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// macOS: `kern.memorystatus_level` is the percent of memory still available.
/// Pressure = 100 - that. More honest than "used", which counts file cache.
fn memory_pressure_pct() -> Option<f32> {
    if cfg!(target_os = "macos") {
        parse_memorystatus_level(&run("sysctl", &["-n", "kern.memorystatus_level"])?)
    } else if cfg!(target_os = "linux") {
        parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
    } else {
        None
    }
}

pub fn parse_memorystatus_level(s: &str) -> Option<f32> {
    let free: f32 = s.trim().parse().ok()?;
    Some((100.0 - free).clamp(0.0, 100.0))
}

/// Linux: pressure = 100 - MemAvailable/MemTotal.
pub fn parse_meminfo(s: &str) -> Option<f32> {
    let get = |k: &str| -> Option<f64> {
        s.lines().find(|l| l.starts_with(k))?.split_whitespace().nth(1)?.parse().ok()
    };
    let total = get("MemTotal:")?;
    let avail = get("MemAvailable:")?;
    (total > 0.0).then(|| (100.0 - avail / total * 100.0) as f32)
}

fn battery() -> Option<(bool, Option<f32>)> {
    #[cfg(windows)]
    {
        let (pct, on_battery) = crate::platform::battery();
        return pct.map(|p| (on_battery, Some(p)));
    }
    #[allow(unreachable_code)]
    if cfg!(target_os = "macos") {
        Some(parse_pmset_batt(&run("pmset", &["-g", "batt"])?))
    } else if cfg!(target_os = "linux") {
        let base = std::path::Path::new("/sys/class/power_supply/BAT0");
        let status = std::fs::read_to_string(base.join("status")).ok()?;
        let cap = std::fs::read_to_string(base.join("capacity")).ok().and_then(|c| c.trim().parse().ok());
        Some((status.trim() == "Discharging", cap))
    } else {
        None
    }
}

/// Parses `pmset -g batt`, e.g. "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=…)\t87%; discharging; …"
pub fn parse_pmset_batt(s: &str) -> (bool, Option<f32>) {
    let on_battery = s.contains("'Battery Power'");
    let pct = s
        .split(|c: char| c.is_whitespace() || c == ';')
        .find_map(|w| w.strip_suffix('%').and_then(|n| n.parse::<f32>().ok()));
    (on_battery, pct)
}

/// Seconds since the owner last touched keyboard or mouse.
/// Machines with no way to tell (servers) report a large value: no owner present.
pub fn owner_idle_secs() -> u64 {
    #[cfg(windows)]
    return crate::platform::idle_secs();
    #[allow(unreachable_code)]
    if cfg!(target_os = "macos") {
        run("ioreg", &["-c", "IOHIDSystem", "-d", "4"]).and_then(|s| parse_hid_idle(&s)).unwrap_or(0)
    } else {
        1_000_000
    }
}

pub fn parse_hid_idle(s: &str) -> Option<u64> {
    let line = s.lines().find(|l| l.contains("\"HIDIdleTime\""))?;
    let ns: u64 = line.rsplit('=').next()?.trim().parse().ok()?;
    Some(ns / 1_000_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pmset_on_battery() {
        let s = "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1234)\t87%; discharging; 5:12 remaining present: true\n";
        assert_eq!(parse_pmset_batt(s), (true, Some(87.0)));
    }

    #[test]
    fn parses_pmset_on_ac() {
        let s = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1234)\t100%; charged; 0:00 remaining present: true\n";
        assert_eq!(parse_pmset_batt(s), (false, Some(100.0)));
        assert_eq!(parse_pmset_batt("Now drawing from 'AC Power'\n"), (false, None));
    }

    #[test]
    fn parses_hid_idle() {
        let s = "    | |   \"HIDIdleTime\" = 125000000000\n";
        assert_eq!(parse_hid_idle(s), Some(125));
        assert_eq!(parse_hid_idle("nothing"), None);
    }

    #[test]
    fn parses_memory() {
        assert_eq!(parse_memorystatus_level("62\n"), Some(38.0));
        let mi = "MemTotal:       16000000 kB\nMemFree:  100 kB\nMemAvailable:    4000000 kB\n";
        assert_eq!(parse_meminfo(mi), Some(75.0));
        assert_eq!(parse_meminfo("garbage"), None);
    }

    #[test]
    fn sums_cpu_of_job_groups_only() {
        let ps = "  100  50.0\n  100  30.5\n  200  99.0\n garbage\n";
        assert_eq!(sum_group_cpu(ps, &[100]), 80.5);
        assert_eq!(sum_group_cpu(ps, &[300]), 0.0);
    }

    #[test]
    fn fake_telemetry_file_overrides_readings() {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), r#"{"cpu_pct":95,"owner_idle_secs":3}"#).unwrap();
        // SAFETY: tests in this module don't read this variable concurrently.
        unsafe { std::env::set_var("IDLEHANDS_FAKE_TELEMETRY", f.path()) };
        let t = Sampler::new().sample(true);
        unsafe { std::env::remove_var("IDLEHANDS_FAKE_TELEMETRY") };
        assert_eq!(t.cpu_pct, 95.0);
        assert_eq!(t.owner_idle_secs, 3);
        assert!(t.paused);
    }

    #[test]
    fn live_sample_is_in_range() {
        let mut s = Sampler::new();
        let t = s.sample(false);
        assert!((0.0..=100.0).contains(&t.cpu_pct));
        assert!((0.0..=100.0).contains(&t.mem_pct));
        assert!(!t.paused);
    }
}
