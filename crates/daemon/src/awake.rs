//! Keep this computer awake while it works, like Caffeine or Amphetamine.
//!
//! A sleeping lender stops its teammates' jobs (they move elsewhere and start
//! over), and a sleeping requester stops its own agents. While at least one
//! [`Hold`] exists the system won't idle-sleep; the display may still turn off.
//! macOS: `caffeinate`; Linux: `systemd-inhibit`; Windows: `SetThreadExecutionState`.

use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// When to keep this computer awake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum KeepAwake {
    /// Let the computer sleep as usual.
    Off,
    /// While a job runs on this computer (the default).
    #[default]
    Jobs,
    /// Whenever Idlehands is running.
    Always,
}

struct State {
    holders: usize,
    inhibitor: Option<Inhibitor>,
}

static STATE: Mutex<State> = Mutex::new(State { holders: 0, inhibitor: None });

/// While this exists, the computer stays awake. Drop it to allow sleep again.
#[must_use = "the computer may sleep as soon as the hold is dropped"]
pub struct Hold(());

/// Keep the computer awake until the returned hold is dropped.
pub fn hold() -> Hold {
    let mut s = STATE.lock().unwrap_or_else(|p| p.into_inner());
    s.holders += 1;
    if s.inhibitor.is_none() {
        s.inhibitor = Inhibitor::start();
        if s.inhibitor.is_some() {
            tracing::info!("keeping this computer awake");
        }
    }
    Hold(())
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut s = STATE.lock().unwrap_or_else(|p| p.into_inner());
        s.holders = s.holders.saturating_sub(1);
        if s.holders == 0 && s.inhibitor.take().is_some() {
            tracing::info!("this computer may sleep again");
        }
    }
}

/// Whether something currently keeps this computer awake.
pub fn active() -> bool {
    let s = STATE.lock().unwrap_or_else(|p| p.into_inner());
    s.inhibitor.is_some()
}

#[cfg(unix)]
struct Inhibitor(std::process::Child);

#[cfg(unix)]
impl Inhibitor {
    fn start() -> Option<Self> {
        use std::process::{Command, Stdio};
        #[cfg(target_os = "macos")]
        let mut cmd = {
            // -i: no idle sleep; -m: no disk sleep; -s: no system sleep on AC power.
            // -w: ends by itself if Idlehands dies.
            let mut c = Command::new("/usr/bin/caffeinate");
            c.args(["-i", "-m", "-s", "-w", &std::process::id().to_string()]);
            c
        };
        #[cfg(not(target_os = "macos"))]
        let mut cmd = {
            let mut c = Command::new("systemd-inhibit");
            c.args(["--what=idle:sleep", "--who=Idlehands", "--why=Running a job", "--mode=block", "sleep", "infinity"]);
            c
        };
        match cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(child) => Some(Inhibitor(child)),
            Err(e) => {
                tracing::warn!("cannot keep this computer awake: {e}");
                None
            }
        }
    }
}

#[cfg(unix)]
impl Drop for Inhibitor {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Windows ties the request to a thread: a dedicated one holds it until told to stop.
#[cfg(windows)]
struct Inhibitor(Option<std::sync::mpsc::Sender<()>>, Option<std::thread::JoinHandle<()>>);

#[cfg(windows)]
impl Inhibitor {
    fn start() -> Option<Self> {
        use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || {
                unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
                let _ = rx.recv();
                unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
            })
            .ok()?;
        Some(Inhibitor(Some(tx), Some(t)))
    }
}

#[cfg(windows)]
impl Drop for Inhibitor {
    fn drop(&mut self) {
        drop(self.0.take());
        if let Some(t) = self.1.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_names_and_default() {
        assert_eq!(KeepAwake::default(), KeepAwake::Jobs);
        assert_eq!(serde_json::to_string(&KeepAwake::Always).unwrap(), "\"always\"");
        assert_eq!(serde_json::from_str::<KeepAwake>("\"off\"").unwrap(), KeepAwake::Off);
    }

    /// One test: the holds share one process-wide state.
    #[test]
    fn awake_while_any_hold_exists() {
        let a = hold();
        let b = hold();
        let has_inhibitor = cfg!(not(target_os = "linux")) || active();
        assert!(active() || !has_inhibitor);
        #[cfg(target_os = "macos")]
        {
            let mut seen = false;
            for _ in 0..30 {
                let out = std::process::Command::new("pmset").args(["-g", "assertions"]).output().unwrap();
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                if text.lines().any(|l| l.contains("caffeinate") && l.contains("PreventUserIdleSystemSleep")) {
                    seen = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            assert!(seen, "pmset lists caffeinate's no-idle-sleep assertion");
        }
        drop(a);
        assert_eq!(active(), has_inhibitor, "still held by the second");
        drop(b);
        assert!(!active(), "released with the last hold");
    }
}
