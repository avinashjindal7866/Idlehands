//! Safe mode (L2) on Windows: jobs run as a hidden local account, `idlehands`,
//! that cannot open the owner's profile, behind a firewall rule that lets it
//! reach only this machine (the allowlist proxy). Its random password is kept
//! encrypted for the owner with Windows' data protection (DPAPI).
//!
//! The pure parts (quoting, environment block, setup script) build and are
//! tested on every OS; starting processes as the account is Windows-only.

use std::path::{Path, PathBuf};

/// Where the encrypted password lives (readable by the owner only).
pub fn secret_path() -> PathBuf {
    crate::config::home().join("l2.secret")
}

/// Quote one argument the way Windows programs parse their command line
/// (CommandLineToArgvW rules: backslashes count only before a quote).
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return a.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// A full command line from a program and its arguments.
pub fn command_line(program: &str, args: &[String]) -> String {
    std::iter::once(program.to_string()).chain(args.iter().cloned()).map(|a| quote_arg(&a)).collect::<Vec<_>>().join(" ")
}

/// A UTF-16 environment block: `K=V\0…\0\0`, sorted case-insensitively as Windows expects.
pub fn env_block(vars: &[(String, String)]) -> Vec<u16> {
    let mut v: Vec<&(String, String)> = vars.iter().collect();
    v.sort_by_key(|(k, _)| k.to_uppercase());
    let mut out: Vec<u16> = vec![];
    for (k, val) in v {
        out.extend(format!("{k}={val}").encode_utf16());
        out.push(0);
    }
    if out.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Text from a file Windows PowerShell wrote: UTF-16LE (its default for `>`), or UTF-8.
pub fn decode_text(b: &[u8]) -> String {
    let utf16le = b.starts_with(&[0xFF, 0xFE]) || (b.len() >= 4 && b[1] == 0 && b[3] == 0);
    if utf16le {
        let body = if b.starts_with(&[0xFF, 0xFE]) { &b[2..] } else { b };
        let units: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(b.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(b)).into_owned()
}

/// A PowerShell command for `-EncodedCommand`: UTF-16LE, base64.
pub fn encode_ps(cmd: &str) -> String {
    use base64::Engine;
    let bytes: Vec<u8> = cmd.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The one-time admin PowerShell script that creates the account, its work
/// folder, its firewall rule, and stores its password encrypted for the owner.
pub fn setup_script(user: &str, work_root: &Path, owner: &str, secret: &Path) -> String {
    let (u, w, o, sp) = (ps_quote(user), ps_quote(&work_root.display().to_string()), ps_quote(owner), ps_quote(&secret.display().to_string()));
    format!(
        r#"$ErrorActionPreference = 'Stop'
$u = {u}; $work = {w}; $owner = {o}; $secretPath = {sp}
Add-Type -AssemblyName System.Security
$chars = [char[]]'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789'
$pw = (-join (1..28 | ForEach-Object {{ $chars[(Get-Random -Maximum $chars.Length)] }})) + 'aA1!'
$sec = ConvertTo-SecureString $pw -AsPlainText -Force
if (Get-LocalUser -Name $u -ErrorAction SilentlyContinue) {{ Set-LocalUser -Name $u -Password $sec }}
else {{ New-LocalUser -Name $u -Password $sec -FullName 'Idlehands jobs' -Description "Runs teammates' jobs (Idlehands)" -PasswordNeverExpires -UserMayNotChangePassword | Out-Null }}
Add-LocalGroupMember -Group (Get-LocalGroup -SID 'S-1-5-32-545').Name -Member $u -ErrorAction SilentlyContinue
$k = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon\SpecialAccounts\UserList'
New-Item -Path $k -Force | Out-Null
New-ItemProperty -Path $k -Name $u -Value 0 -PropertyType DWord -Force | Out-Null
New-Item -ItemType Directory -Force -Path $work | Out-Null
icacls $work /grant "${{u}}:(OI)(CI)M" "${{owner}}:(OI)(CI)F" /T /Q | Out-Null
$sid = (Get-LocalUser -Name $u).SID.Value
Remove-NetFirewallRule -DisplayName 'Idlehands jobs: no direct internet' -ErrorAction SilentlyContinue
New-NetFirewallRule -DisplayName 'Idlehands jobs: no direct internet' -Direction Outbound -Action Block -LocalUser "D:(A;;CC;;;$sid)" `
  -RemoteAddress @('0.0.0.0-126.255.255.255', '128.0.0.0-255.255.255.255', '::2-ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff') | Out-Null
$bytes = [Security.Cryptography.ProtectedData]::Protect([Text.Encoding]::UTF8.GetBytes($pw), $null, 'CurrentUser')
New-Item -ItemType Directory -Force -Path (Split-Path $secretPath) | Out-Null
Set-Content -Path $secretPath -Value ([Convert]::ToBase64String($bytes)) -NoNewline
icacls $secretPath /inheritance:r /grant:r "${{owner}}:F" /Q | Out-Null
Write-Output 'Safe mode is ready.'
"#
    )
}

#[cfg(windows)]
pub use imp::*;

/// The hidden account's password, if Safe mode is set up here (Windows only).
pub fn stored_password() -> Option<String> {
    #[cfg(windows)]
    return imp::load_password();
    #[cfg(not(windows))]
    None
}

#[cfg(windows)]
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::*;

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    /// The account's password, decrypted for the owner (None if Safe mode is not set up).
    pub fn load_password() -> Option<String> {
        use base64::Engine;
        let b64 = std::fs::read_to_string(super::secret_path()).ok()?;
        let mut bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()?;
        // SAFETY: CryptUnprotectData reads our buffer and allocates the output, which we free with LocalFree.
        unsafe {
            let input = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_mut_ptr() };
            let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
            if CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut out) == 0 {
                return None;
            }
            let pw = String::from_utf8_lossy(std::slice::from_raw_parts(out.pbData, out.cbData as usize)).into_owned();
            LocalFree(out.pbData as _);
            Some(pw)
        }
    }

    /// A process started as the hidden account, inside its own Job Object.
    pub struct AsUser {
        process: HANDLE,
        job: HANDLE,
        pub pid: u32,
    }

    unsafe impl Send for AsUser {}
    unsafe impl Sync for AsUser {}

    impl AsUser {
        /// Stop the process and everything it started.
        pub fn kill(&self) {
            // SAFETY: terminating a job object we own.
            unsafe {
                TerminateJobObject(self.job, 1);
            }
        }

        /// Wait for the exit code (blocking; call from a blocking thread).
        pub fn wait_blocking(&self) -> Option<i32> {
            // SAFETY: waiting on and querying a process handle we own.
            unsafe {
                WaitForSingleObject(self.process, INFINITE);
                let mut code: u32 = 0;
                (GetExitCodeProcess(self.process, &mut code) != 0).then_some(code as i32)
            }
        }
    }

    impl Drop for AsUser {
        fn drop(&mut self) {
            // SAFETY: closing handles we own, once; closing the job ends anything left in it.
            unsafe {
                CloseHandle(self.process);
                CloseHandle(self.job);
            }
        }
    }

    fn pipe() -> std::io::Result<(HANDLE, HANDLE)> {
        // SAFETY: CreatePipe fills two handles we then own; the read end is made non-inheritable.
        unsafe {
            let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: std::ptr::null_mut(), bInheritHandle: 1 };
            let (mut r, mut w) = (std::ptr::null_mut(), std::ptr::null_mut());
            if CreatePipe(&mut r, &mut w, &sa, 0) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            SetHandleInformation(r, HANDLE_FLAG_INHERIT, 0);
            Ok((r, w))
        }
    }

    /// Start `program args` as `user` with a clean environment, in `cwd`, low priority,
    /// inside a Job Object (every child included). Returns the process and its stdout/stderr.
    pub fn spawn(user: &str, password: &str, program: &str, args: &[String], env: &[(String, String)], cwd: &std::path::Path) -> std::io::Result<(AsUser, std::fs::File, std::fs::File)> {
        let (out_r, out_w) = pipe()?;
        let (err_r, err_w) = pipe()?;
        let mut cmdline = wide(&super::command_line(program, args));
        let block = super::env_block(env);
        let (u, d, p, dir) = (wide(user), wide("."), wide(password), wide(&cwd.display().to_string()));
        // SAFETY: all pointers refer to buffers alive for the call; handles are ours.
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.dwFlags = STARTF_USESTDHANDLES;
            si.hStdInput = std::ptr::null_mut();
            si.hStdOutput = out_w;
            si.hStdError = err_w;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let flags = CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS | CREATE_NEW_PROCESS_GROUP;
            let ok = CreateProcessWithLogonW(u.as_ptr(), d.as_ptr(), p.as_ptr(), LOGON_WITH_PROFILE, std::ptr::null(), cmdline.as_mut_ptr(), flags, block.as_ptr() as _, dir.as_ptr(), &si, &mut pi);
            CloseHandle(out_w);
            CloseHandle(err_w);
            if ok == 0 {
                let e = std::io::Error::last_os_error();
                CloseHandle(out_r);
                CloseHandle(err_r);
                return Err(e);
            }
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as _, std::mem::size_of_val(&info) as u32);
            AssignProcessToJobObject(job, pi.hProcess);
            ResumeThread(pi.hThread);
            CloseHandle(pi.hThread);
            let child = AsUser { process: pi.hProcess, job, pid: pi.dwProcessId };
            Ok((child, std::fs::File::from_raw_handle(out_r as RawHandle), std::fs::File::from_raw_handle(err_r as RawHandle)))
        }
    }

    /// Windows PowerShell 5.1, with its own module path: a PSModulePath inherited
    /// from PowerShell 7 makes its built-in modules (ConvertTo-SecureString…) fail to load.
    fn ps() -> std::process::Command {
        let mut c = std::process::Command::new("powershell");
        c.env_remove("PSModulePath");
        c
    }

    /// Run the admin setup script: directly when already elevated, otherwise
    /// through a UAC prompt. Its output is kept so a failure says why.
    pub fn run_setup(script: &str) -> anyhow::Result<()> {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("idlehands-setup-{}.ps1", std::process::id()));
        let log = dir.join(format!("idlehands-setup-{}.log", std::process::id()));
        std::fs::write(&path, script)?;
        let q = |p: &std::path::Path| p.display().to_string().replace('\'', "''");
        let (sp, lp) = (q(&path), q(&log));
        let inner = format!("try {{ & {{ . '{sp}' }} *> '{lp}' }} catch {{ ($_ | Out-String) | Out-File -Append -FilePath '{lp}'; exit 1 }}");
        // -EncodedCommand (UTF-16LE, base64) carries the command through every layer
        // of Windows command-line quoting untouched, including Start-Process.
        let encoded = super::encode_ps(&inner);
        let elevated = ps()
            .args(["-NoProfile", "-EncodedCommand", &super::encode_ps("if (([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { exit 0 } else { exit 1 }")])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        let status = if elevated {
            ps().args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded]).status()?
        } else {
            let outer = format!(
                "$p = Start-Process powershell -Verb RunAs -Wait -PassThru -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-EncodedCommand','{encoded}'); exit $p.ExitCode"
            );
            ps().args(["-NoProfile", "-EncodedCommand", &super::encode_ps(&outer)]).status()?
        };
        let output = super::decode_text(&std::fs::read(&log).unwrap_or_default());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&log);
        if !status.success() || !output.contains("Safe mode is ready.") {
            anyhow::bail!("Safe mode setup did not finish (cancelled, or it failed):\n{}", output.trim());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_arguments_like_windows_parses_them() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg("two words"), "\"two words\"");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#, "trailing backslashes doubled before the closing quote");
        assert_eq!(quote_arg(r"C:\no\space"), r"C:\no\space", "backslashes alone stay");
        assert_eq!(command_line(r"C:\Git\bin\bash.exe", &["-c".into(), "cd 'a b' && npm test".into()]), r#"C:\Git\bin\bash.exe -c "cd 'a b' && npm test""#);
    }

    #[test]
    fn reads_what_powershell_writes() {
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend("Safe mode is ready.\r\n".encode_utf16().flat_map(|u| u.to_le_bytes()));
        assert!(decode_text(&utf16).contains("Safe mode is ready."));
        assert_eq!(decode_text("plain".as_bytes()), "plain");
        assert_eq!(decode_text(b"\xEF\xBB\xBFbom"), "bom");
        assert_eq!(decode_text(b""), "");
    }

    #[test]
    fn encodes_powershell_commands() {
        // The documented example: "dir" → "ZABpAHIA".
        assert_eq!(encode_ps("dir"), "ZABpAHIA");
    }

    #[test]
    fn environment_block_is_sorted_and_double_terminated() {
        let b = env_block(&[("b".into(), "2".into()), ("A".into(), "1".into())]);
        let s = String::from_utf16(&b).unwrap();
        assert_eq!(s, "A=1\0b=2\0\0");
        assert_eq!(env_block(&[]), vec![0, 0]);
    }

    #[test]
    fn setup_script_creates_hides_firewalls_and_stores_the_password_encrypted() {
        let s = setup_script("idlehands", Path::new(r"C:\ProgramData\Idlehands\work"), "avinash", Path::new(r"C:\Users\avinash\.idlehands\l2.secret"));
        for needle in ["New-LocalUser", "SpecialAccounts\\UserList", "New-NetFirewallRule", "-LocalUser \"D:(A;;CC;;;$sid)\"", "ProtectedData]::Protect", "'CurrentUser'", "icacls $work", "/inheritance:r"] {
            assert!(s.contains(needle), "{needle}");
        }
        assert!(!s.contains("127.0.0.1"), "loopback stays reachable (the proxy)");
        assert!(setup_script("o'brien", Path::new("x"), "y", Path::new("z")).contains("'o''brien'"), "PowerShell quoting");
    }
}
