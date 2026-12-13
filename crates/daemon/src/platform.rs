//! What differs between macOS/Linux and Windows, in one place: the shell jobs
//! run in, how a job's processes are grouped and stopped, the one-daemon lock,
//! and a few system facts.

use std::path::PathBuf;

/// The shell a job's command runs in, and its "run this string" flag.
/// Windows uses Git Bash (Git for Windows ships it, and jobs need git anyway),
/// so `cd 'app' && npm test` means the same thing on every machine.
pub fn shell() -> (String, &'static str) {
    #[cfg(windows)]
    {
        if let Some(b) = git_bash() {
            return (b.display().to_string(), "-c");
        }
        ("cmd".into(), "/C")
    }
    #[cfg(not(windows))]
    {
        ("/bin/sh".into(), "-c")
    }
}

/// Git Bash on Windows: next to git.exe, or in the usual install folders.
#[cfg(windows)]
pub fn git_bash() -> Option<PathBuf> {
    use std::path::Path;
    let mut candidates: Vec<PathBuf> = vec![];
    if let Some(git) = crate::sandbox::which("git") {
        // ...\Git\cmd\git.exe → ...\Git\bin\bash.exe
        if let Some(root) = git.parent().and_then(Path::parent) {
            candidates.push(root.join("bin").join("bash.exe"));
        }
    }
    for base in ["ProgramFiles", "ProgramW6432", "LOCALAPPDATA"] {
        if let Some(b) = std::env::var_os(base) {
            candidates.push(PathBuf::from(&b).join("Git").join("bin").join("bash.exe"));
            candidates.push(PathBuf::from(b).join("Programs").join("Git").join("bin").join("bash.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// This machine's short name.
pub fn hostname() -> String {
    #[cfg(windows)]
    {
        if let Ok(n) = std::env::var("COMPUTERNAME") {
            if !n.is_empty() {
                return n.to_lowercase();
            }
        }
    }
    std::process::Command::new("hostname")
        .args(if cfg!(windows) { &[][..] } else { &["-s"][..] })
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "machine".into())
}

/// Open a URL or folder with the desktop's default app.
pub fn open(target: &str) -> std::io::Result<std::process::Child> {
    if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(target).spawn()
    } else if cfg!(windows) {
        // `start` treats the first quoted argument as a window title.
        std::process::Command::new("cmd").args(["/C", "start", "", target]).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(target).spawn()
    }
}

/// Exclusive, non-blocking lock on an open file (released when it is closed).
pub fn try_lock(f: &std::fs::File) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: flock on a descriptor we own.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx};
        use windows_sys::Win32::System::IO::OVERLAPPED;
        // SAFETY: locking one byte of a handle we own; the OVERLAPPED is zeroed and outlives the call.
        unsafe {
            let mut ov: OVERLAPPED = std::mem::zeroed();
            LockFileEx(f.as_raw_handle() as _, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut ov) != 0
        }
    }
}

/// Every process a job starts, kept together so all of it can be stopped:
/// a session/process group on Unix, a Job Object on Windows (closing it ends
/// every process in it, however deep).
pub struct ProcessGroup {
    pub pid: u32,
    #[cfg(windows)]
    job: isize,
}

impl ProcessGroup {
    /// Prepare a command so its process starts a new group (and runs at low priority on Windows).
    pub fn prepare(cmd: &mut tokio::process::Command) {
        #[cfg(unix)]
        // SAFETY: setsid is async-signal-safe and only affects the child.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW);
        }
    }

    /// Take ownership of a started child's group.
    #[allow(unused_variables, clippy::needless_return)]
    pub fn adopt(child: &tokio::process::Child) -> Self {
        let pid = child.id().unwrap_or(0);
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::JobObjects::*;
            // SAFETY: creating and configuring a job object we own, then adding our child to it.
            let job = unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if !job.is_null() {
                    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                    SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as _, std::mem::size_of_val(&info) as u32);
                    if let Some(h) = child.raw_handle() {
                        AssignProcessToJobObject(job, h as _);
                    }
                }
                job as isize
            };
            return ProcessGroup { pid, job };
        }
        #[cfg(not(windows))]
        ProcessGroup { pid }
    }

    /// Stop everything in the group: TERM then KILL on Unix, the whole Job Object on Windows.
    pub fn kill(&self) {
        #[cfg(unix)]
        {
            let pid = self.pid;
            let kill = move |sig: &str| {
                let _ = std::process::Command::new("kill")
                    .args([sig, &format!("-{pid}")])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            };
            kill("-TERM");
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(3));
                kill("-KILL");
            });
        }
        #[cfg(windows)]
        // SAFETY: terminating a job object we own.
        unsafe {
            if self.job != 0 {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(self.job as _, 1);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Closing the last handle ends every process left in the job (KILL_ON_JOB_CLOSE).
        if self.job != 0 {
            // SAFETY: closing a handle we own, once.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.job as _);
            }
        }
    }
}

/// Battery percentage and whether on battery (Windows); None where unknown.
#[cfg(windows)]
pub fn battery() -> (Option<f32>, bool) {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: GetSystemPowerStatus fills a struct we own.
    unsafe {
        let mut s: SYSTEM_POWER_STATUS = std::mem::zeroed();
        if GetSystemPowerStatus(&mut s) == 0 || s.BatteryFlag == 128 || s.BatteryLifePercent == 255 {
            return (None, false);
        }
        (Some(s.BatteryLifePercent as f32), s.ACLineStatus == 0)
    }
}

/// Seconds since the owner last touched keyboard or mouse (Windows).
#[cfg(windows)]
pub fn idle_secs() -> u64 {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    // SAFETY: GetLastInputInfo fills a struct we own, with its size set.
    unsafe {
        let mut li = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if GetLastInputInfo(&mut li) == 0 {
            return 0;
        }
        (GetTickCount().wrapping_sub(li.dwTime) / 1000) as u64
    }
}

/// `which` that also finds `name.exe` / `.cmd` / `.bat` on Windows.
pub fn find_in(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &["", ".exe", ".cmd", ".bat"] } else { &[""] };
    dirs.iter().flat_map(|d| exts.iter().map(move |e| d.join(format!("{name}{e}")))).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shell_is_available() {
        let (sh, flag) = shell();
        let out = std::process::Command::new(&sh).args([flag, "echo ok"]).output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("ok"));
    }

    #[test]
    fn lock_is_exclusive() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l");
        let a = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).unwrap();
        let b = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&p).unwrap();
        assert!(try_lock(&a));
        assert!(!try_lock(&b));
        drop(a);
        // A process being started elsewhere in the test run can hold a copy of the
        // file for a moment (fork → exec), as the daemon's own lock retry allows for.
        let end = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while !try_lock(&b) {
            assert!(std::time::Instant::now() < end, "the lock is free once its holder closes it");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[test]
    fn finds_programs_with_windows_extensions() {
        let d = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "tool.exe" } else { "tool" };
        std::fs::write(d.path().join(name), "").unwrap();
        assert_eq!(find_in(&[d.path().to_path_buf()], "tool"), Some(d.path().join(name)));
        assert!(find_in(&[d.path().to_path_buf()], "missing").is_none());
    }

    #[test]
    fn has_a_hostname() {
        assert!(!hostname().is_empty());
    }
}
