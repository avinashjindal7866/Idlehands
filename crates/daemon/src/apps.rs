//! What this machine can run, detected so owners don't have to list it:
//! Android SDK / emulator (with a virtual device) / Studio, Xcode and the iOS
//! simulator, Docker and common toolchains. Jobs ask for these by name
//! (`--app android-emulator`) and are placed only where they exist.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Where to look; `current()` for this machine, fake folders in tests.
pub struct Probe {
    pub home: PathBuf,
    pub android_home: Option<PathBuf>,
    pub avd_home: Option<PathBuf>,
    pub path: Option<OsString>,
    pub applications: PathBuf,
    pub opt: PathBuf,
}

impl Probe {
    pub fn current() -> Self {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        // Tests: look inside a fake machine instead of this one.
        if let Some(root) = var("IDLEHANDS_PROBE_ROOT") {
            return Probe {
                home: root.join("home"),
                android_home: None,
                avd_home: None,
                path: Some(root.join("bin").into_os_string()),
                applications: root.join("Applications"),
                opt: root.join("opt"),
            };
        }
        Probe {
            home: var("HOME").unwrap_or_default(),
            android_home: var("ANDROID_HOME").or_else(|| var("ANDROID_SDK_ROOT")),
            avd_home: var("ANDROID_AVD_HOME"),
            path: std::env::var_os("PATH"),
            applications: PathBuf::from("/Applications"),
            opt: PathBuf::from("/opt"),
        }
    }

    fn which(&self, bin: &str) -> bool {
        self.path.as_ref().is_some_and(|p| std::env::split_paths(p).any(|d| d.join(bin).is_file()))
    }

    fn android_sdk(&self) -> Option<PathBuf> {
        [self.android_home.clone(), Some(self.home.join("Library/Android/sdk")), Some(self.home.join("Android/Sdk"))]
            .into_iter()
            .flatten()
            .find(|d| d.join("platform-tools/adb").is_file())
    }

    fn has_avd(&self) -> bool {
        let dir = self.avd_home.clone().unwrap_or_else(|| self.home.join(".android/avd"));
        std::fs::read_dir(dir).is_ok_and(|rd| rd.flatten().any(|e| e.path().extension().is_some_and(|x| x == "ini")))
    }
}

/// Names of what this machine has, sorted.
pub fn detect(p: &Probe) -> Vec<String> {
    let mut out: Vec<&str> = vec![];
    if let Some(sdk) = p.android_sdk() {
        out.push("android-sdk");
        if sdk.join("emulator/emulator").is_file() && p.has_avd() {
            out.push("android-emulator");
        }
    }
    let studio = p.applications.join("Android Studio.app").is_dir()
        || p.which("studio.sh")
        || p.which("android-studio")
        || p.opt.join("android-studio/bin/studio.sh").is_file()
        || p.home.join("android-studio/bin/studio.sh").is_file();
    if studio {
        out.push("android-studio");
    }
    let xcode = p.applications.join("Xcode.app");
    if xcode.is_dir() {
        out.push("xcode");
        if xcode.join("Contents/Developer/Applications/Simulator.app").is_dir() {
            out.push("ios-simulator");
        }
    }
    for (bin, name) in [
        ("docker", "docker"),
        ("node", "node"),
        ("java", "java"),
        ("python3", "python"),
        ("go", "go"),
        ("cargo", "rust"),
        ("flutter", "flutter"),
        ("ruby", "ruby"),
        ("gradle", "gradle"),
    ] {
        if p.which(bin) {
            out.push(name);
        }
    }
    let mut v: Vec<String> = out.into_iter().map(String::from).collect();
    v.sort();
    v.dedup();
    v
}

/// Detected apps plus the ones the owner listed, without duplicates (case-insensitive).
pub fn merge(detected: &[String], configured: &[String]) -> Vec<String> {
    let mut out = detected.to_vec();
    for c in configured {
        if !out.iter().any(|d| d.eq_ignore_ascii_case(c)) {
            out.push(c.clone());
        }
    }
    out
}

/// Executable placeholder used by tests and `touch`-style fakes.
pub fn make_exe(p: &Path) {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, "#!/bin/sh\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(root: &Path) -> Probe {
        Probe {
            home: root.join("home"),
            android_home: None,
            avd_home: None,
            path: Some(std::env::join_paths([root.join("bin")]).unwrap()),
            applications: root.join("Applications"),
            opt: root.join("opt"),
        }
    }

    #[test]
    fn empty_machine_has_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert!(detect(&probe(d.path())).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn android_emulator_needs_sdk_emulator_and_a_virtual_device() {
        let d = tempfile::tempdir().unwrap();
        let p = probe(d.path());
        let sdk = d.path().join("home/Library/Android/sdk");
        make_exe(&sdk.join("platform-tools/adb"));
        assert_eq!(detect(&p), vec!["android-sdk"]);
        make_exe(&sdk.join("emulator/emulator"));
        assert_eq!(detect(&p), vec!["android-sdk"], "no virtual device yet: cannot run an emulator");
        std::fs::create_dir_all(d.path().join("home/.android/avd")).unwrap();
        std::fs::write(d.path().join("home/.android/avd/Pixel_8.ini"), "").unwrap();
        assert_eq!(detect(&p), vec!["android-emulator", "android-sdk"]);
    }

    #[cfg(unix)]
    #[test]
    fn android_home_and_avd_home_are_honoured() {
        let d = tempfile::tempdir().unwrap();
        let mut p = probe(d.path());
        p.android_home = Some(d.path().join("sdk"));
        p.avd_home = Some(d.path().join("avds"));
        make_exe(&d.path().join("sdk/platform-tools/adb"));
        make_exe(&d.path().join("sdk/emulator/emulator"));
        std::fs::create_dir_all(d.path().join("avds")).unwrap();
        std::fs::write(d.path().join("avds/test.ini"), "").unwrap();
        assert_eq!(detect(&p), vec!["android-emulator", "android-sdk"]);
    }

    #[cfg(unix)]
    #[test]
    fn studio_xcode_simulator_and_tools() {
        let d = tempfile::tempdir().unwrap();
        let p = probe(d.path());
        std::fs::create_dir_all(d.path().join("Applications/Android Studio.app")).unwrap();
        std::fs::create_dir_all(d.path().join("Applications/Xcode.app/Contents/Developer/Applications/Simulator.app")).unwrap();
        for b in ["node", "cargo", "python3", "docker"] {
            make_exe(&d.path().join("bin").join(b));
        }
        assert_eq!(detect(&p), vec!["android-studio", "docker", "ios-simulator", "node", "python", "rust", "xcode"]);
    }

    #[cfg(unix)]
    #[test]
    fn linux_studio_locations() {
        let d = tempfile::tempdir().unwrap();
        make_exe(&d.path().join("opt/android-studio/bin/studio.sh"));
        assert_eq!(detect(&probe(d.path())), vec!["android-studio"]);
    }

    #[test]
    fn owner_list_is_added_once() {
        let m = merge(&["node".into(), "android-sdk".into()], &["Node".into(), "unity".into()]);
        assert_eq!(m, vec!["node", "android-sdk", "unity"]);
    }
}
