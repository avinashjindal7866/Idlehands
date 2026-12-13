//! Get a project ready on a machine that has never seen it: install
//! dependencies the snapshot left behind (.gitignore'd node_modules…), use the
//! project's tool versions (mise, Nix), honour its devcontainer (L1), and keep
//! download caches between jobs.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub enum Wrap {
    /// `mise exec -- …` with the versions from mise.toml / .tool-versions.
    Mise,
    /// `nix develop --command …` (flake.nix).
    NixDevelop,
    /// `nix-shell --run …` (shell.nix / default.nix).
    NixShell,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// Commands to run first, in the job's folder and sandbox.
    pub steps: Vec<String>,
    pub wrap: Option<Wrap>,
    /// Container image the project asks for (devcontainer.json), used at L1.
    pub image: Option<String>,
    /// Things worth telling the requester.
    pub notes: Vec<String>,
}

fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// devcontainer.json allows comments and trailing commas (JSONC).
fn parse_jsonc(text: &str) -> Option<serde_json::Value> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let (mut in_str, mut esc) = (false, false);
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_str = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            _ => out.push(c),
        }
    }
    // Trailing commas before } or ].
    let mut cleaned = String::with_capacity(out.len());
    let bytes: Vec<char> = out.chars().collect();
    let mut in_str = false;
    for (i, &c) in bytes.iter().enumerate() {
        if c == '"' && (i == 0 || bytes[i - 1] != '\\') {
            in_str = !in_str;
        }
        if c == ',' && !in_str {
            let next = bytes[i + 1..].iter().find(|x| !x.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                continue;
            }
        }
        cleaned.push(c);
    }
    serde_json::from_str(&cleaned).ok()
}

fn post_create(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        serde_json::Value::Array(a) => {
            let parts: Vec<String> = a.iter().filter_map(|x| x.as_str()).map(q).collect();
            (!parts.is_empty()).then(|| parts.join(" "))
        }
        // An object maps names to commands that may run in parallel; run them in turn.
        serde_json::Value::Object(o) => {
            let cmds: Vec<String> = o.values().filter_map(post_create).collect();
            (!cmds.is_empty()).then(|| cmds.join(" && "))
        }
        _ => None,
    }
}

/// What to do in `dir` before the job's command. `has` says whether a program is installed.
pub fn plan(dir: &Path, has: &dyn Fn(&str) -> bool, install_packages: bool, in_container: bool) -> Plan {
    let mut p = Plan::default();
    let exists = |f: &str| dir.join(f).exists();

    // Devcontainer: its image and setup command apply inside a container (L1).
    let dc = [".devcontainer/devcontainer.json", ".devcontainer.json"].into_iter().map(|f| dir.join(f)).find(|f| f.is_file());
    if let Some(v) = dc.and_then(|f| std::fs::read_to_string(f).ok()).and_then(|t| parse_jsonc(&t)) {
        if in_container {
            p.image = v["image"].as_str().map(str::to_string);
            if let Some(c) = post_create(&v["postCreateCommand"]) {
                p.steps.push(c);
            }
            if v["image"].is_null() {
                p.notes.push("the devcontainer builds from a Dockerfile; using this machine's container image instead".into());
            }
        } else {
            p.notes.push("the project has a devcontainer; it is used on machines that lend in Container mode".into());
        }
    }

    // Tool versions.
    if exists("mise.toml") || exists(".mise.toml") || exists(".tool-versions") {
        if has("mise") {
            p.steps.push("mise trust --yes . >/dev/null 2>&1; mise install --yes".into());
            p.wrap = Some(Wrap::Mise);
        } else {
            p.notes.push("the project pins tool versions with mise, which this machine doesn't have; using its installed tools".into());
        }
    } else if exists("flake.nix") && has("nix") {
        p.wrap = Some(Wrap::NixDevelop);
    } else if (exists("shell.nix") || exists("default.nix")) && has("nix-shell") {
        p.wrap = Some(Wrap::NixShell);
    }

    // Dependencies the snapshot did not carry.
    if install_packages {
        if exists("package.json") && !exists("node_modules") {
            let cmd = if exists("pnpm-lock.yaml") && has("pnpm") {
                Some("pnpm install --frozen-lockfile")
            } else if exists("yarn.lock") && has("yarn") {
                Some("yarn install --frozen-lockfile")
            } else if exists("package-lock.json") || exists("npm-shrinkwrap.json") {
                Some("npm ci")
            } else if exists("bun.lockb") && has("bun") {
                Some("bun install --frozen-lockfile")
            } else {
                Some("npm install")
            };
            if let Some(c) = cmd {
                p.steps.push(c.to_string());
            }
        }
        if exists("Gemfile.lock") && has("bundle") {
            p.steps.push("bundle install".into());
        }
    }
    p
}

/// The command as it runs: announced setup steps first, then the command in the
/// project's tool environment.
pub fn wrap_command(p: &Plan, cmd: &str) -> String {
    let inner = match p.wrap {
        None => cmd.to_string(),
        Some(Wrap::Mise) => format!("mise exec -- sh -c {}", q(cmd)),
        Some(Wrap::NixDevelop) => format!("nix develop --command sh -c {}", q(cmd)),
        Some(Wrap::NixShell) => format!("nix-shell --run {}", q(cmd)),
    };
    if p.steps.is_empty() {
        return inner;
    }
    let steps: Vec<String> = p.steps.iter().map(|s| format!("echo {} >&2 && ( {s} )", q(&format!("[idlehands] preparing: {s}")))).collect();
    format!("{} && {inner}", steps.join(" && "))
}

/// Split `cd 'sub dir' && rest` (how snapshot jobs start in a subfolder) into the folder and the rest.
pub fn split_cd(cmd: &str) -> (Option<String>, &str) {
    let Some(rest) = cmd.strip_prefix("cd '") else { return (None, cmd) };
    let mut dir = String::new();
    let mut chars = rest.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\'' {
            if rest[i..].starts_with(r"'\''") {
                dir.push('\'');
                for _ in 0..3 {
                    chars.next();
                }
                continue;
            }
            return match rest[i + 1..].strip_prefix(" && ") {
                Some(tail) => (Some(dir), tail),
                None => (None, cmd),
            };
        }
        dir.push(c);
    }
    (None, cmd)
}

/// A program launch run inside the project's tool environment.
pub fn wrap_launch(w: &Wrap, program: &str, args: &[String]) -> (String, Vec<String>) {
    let mut a: Vec<String> = match w {
        Wrap::Mise => vec!["exec".into(), "--".into(), program.into()],
        Wrap::NixDevelop => vec!["develop".into(), "--command".into(), program.into()],
        Wrap::NixShell => {
            let line = std::iter::once(program.to_string()).chain(args.iter().cloned()).map(|x| q(&x)).collect::<Vec<_>>().join(" ");
            return ("nix-shell".into(), vec!["--run".into(), line]);
        }
    };
    a.extend(args.iter().cloned());
    (if *w == Wrap::Mise { "mise" } else { "nix" }.into(), a)
}

/// Download caches kept between jobs, one set per requester, as env vars.
pub fn cache_env(root: &Path) -> Vec<(String, String)> {
    let d = |s: &str| root.join(s).display().to_string();
    vec![
        ("npm_config_cache".into(), d("npm")),
        ("YARN_CACHE_FOLDER".into(), d("yarn")),
        ("npm_config_store_dir".into(), d("pnpm")),
        ("PIP_CACHE_DIR".into(), d("pip")),
        ("GRADLE_USER_HOME".into(), d("gradle")),
        ("GOMODCACHE".into(), d("go/mod")),
        ("GOCACHE".into(), d("go/build")),
        ("CARGO_HOME".into(), d("cargo")),
        ("BUNDLE_PATH".into(), d("bundle")),
    ]
}

/// The per-requester cache folder under a machine's work root.
pub fn cache_dir(work_root: &Path, requester: &str) -> PathBuf {
    let safe: String = requester.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    work_root.join("cache").join(safe)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (f, body) in files {
            let p = d.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }
        d
    }

    fn all(_: &str) -> bool {
        true
    }
    fn none(_: &str) -> bool {
        false
    }

    #[test]
    fn installs_node_dependencies_the_snapshot_left_out() {
        let d = dir(&[("package.json", "{}"), ("package-lock.json", "{}")]);
        assert_eq!(plan(d.path(), &none, true, false).steps, vec!["npm ci"]);
        let d = dir(&[("package.json", "{}"), ("pnpm-lock.yaml", "")]);
        assert_eq!(plan(d.path(), &all, true, false).steps, vec!["pnpm install --frozen-lockfile"]);
        let d = dir(&[("package.json", "{}"), ("yarn.lock", "")]);
        assert_eq!(plan(d.path(), &all, true, false).steps, vec!["yarn install --frozen-lockfile"]);
        let d = dir(&[("package.json", "{}"), ("node_modules/x/index.js", "")]);
        assert!(plan(d.path(), &all, true, false).steps.is_empty(), "already there");
        let d = dir(&[("package.json", "{}"), ("package-lock.json", "{}")]);
        assert!(plan(d.path(), &all, false, false).steps.is_empty(), "the owner turned installs off");
    }

    #[test]
    fn uses_the_projects_tool_versions() {
        let d = dir(&[(".tool-versions", "nodejs 22.11.0\n")]);
        let p = plan(d.path(), &all, true, false);
        assert_eq!(p.wrap, Some(Wrap::Mise));
        assert_eq!(wrap_command(&p, "npm test"), "echo '[idlehands] preparing: mise trust --yes . >/dev/null 2>&1; mise install --yes' >&2 && ( mise trust --yes . >/dev/null 2>&1; mise install --yes ) && mise exec -- sh -c 'npm test'");
        let p = plan(d.path(), &none, true, false);
        assert_eq!(p.wrap, None);
        assert!(p.notes[0].contains("mise"), "says why the pinned versions are not used");
        let d = dir(&[("flake.nix", "{}")]);
        assert_eq!(wrap_command(&plan(d.path(), &all, true, false), "make"), "nix develop --command sh -c 'make'");
        let d = dir(&[("shell.nix", "{}")]);
        assert_eq!(wrap_command(&plan(d.path(), &all, true, false), "make it"), "nix-shell --run 'make it'");
    }

    #[cfg(unix)]
    #[test]
    fn devcontainer_image_and_setup_apply_in_containers() {
        let d = dir(&[(".devcontainer/devcontainer.json", r#"{
            // a comment
            "image": "mcr.microsoft.com/devcontainers/typescript-node:22", /* block */
            "postCreateCommand": "npm ci && echo ready",
            "customizations": { "vscode": { "extensions": ["a.b",], }, },
        }"#)]);
        let p = plan(d.path(), &none, true, true);
        assert_eq!(p.image.as_deref(), Some("mcr.microsoft.com/devcontainers/typescript-node:22"));
        assert_eq!(p.steps, vec!["npm ci && echo ready"]);
        let p = plan(d.path(), &none, true, false);
        assert!(p.image.is_none() && p.steps.is_empty());
        assert!(p.notes[0].contains("devcontainer"));
        let d = dir(&[(".devcontainer.json", r#"{"image":"alpine","postCreateCommand":["sh","-c","echo hi there"]}"#)]);
        assert_eq!(plan(d.path(), &none, true, true).steps, vec!["'sh' '-c' 'echo hi there'"]);
    }

    #[test]
    fn jsonc_keeps_slashes_inside_strings() {
        let v = parse_jsonc(r#"{"url": "https://x.dev/a//b", "s": "/* not a comment */"}"#).unwrap();
        assert_eq!(v["url"], "https://x.dev/a//b");
        assert_eq!(v["s"], "/* not a comment */");
    }

    #[test]
    fn finds_the_subfolder_a_snapshot_job_starts_in() {
        assert_eq!(split_cd("cd 'app' && npm test"), (Some("app".into()), "npm test"));
        assert_eq!(split_cd(r"cd 'it'\''s here' && make"), (Some("it's here".into()), "make"));
        assert_eq!(split_cd("npm test"), (None, "npm test"));
        assert_eq!(split_cd("cd 'x'; rm"), (None, "cd 'x'; rm"));
    }

    #[cfg(unix)]
    #[test]
    fn agents_start_inside_the_tool_environment() {
        let args = vec!["-p".to_string(), "fix it".to_string()];
        assert_eq!(wrap_launch(&Wrap::Mise, "claude", &args), ("mise".into(), vec!["exec".into(), "--".into(), "claude".into(), "-p".into(), "fix it".into()]));
        assert_eq!(wrap_launch(&Wrap::NixShell, "claude", &args).1, vec!["--run".to_string(), "'claude' '-p' 'fix it'".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_step_stops_the_job() {
        let p = Plan { steps: vec!["true; false".into()], ..Default::default() };
        let out = std::process::Command::new("sh").args(["-c", &wrap_command(&p, "echo RAN")]).output().unwrap();
        assert!(!String::from_utf8_lossy(&out.stdout).contains("RAN"), "the command does not run after a failed step");
        let p = Plan { steps: vec!["true".into()], ..Default::default() };
        let out = std::process::Command::new("sh").args(["-c", &wrap_command(&p, "echo RAN")]).output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("RAN"));
    }

    #[cfg(unix)]
    #[test]
    fn caches_are_per_person_and_named_safely() {
        let root = Path::new("/w");
        assert_eq!(cache_dir(root, "rahul"), Path::new("/w/cache/rahul"));
        assert_eq!(cache_dir(root, "../etc"), Path::new("/w/cache/___etc"));
        let env = cache_env(&cache_dir(root, "rahul"));
        assert!(env.contains(&("npm_config_cache".into(), "/w/cache/rahul/npm".into())));
        assert!(env.contains(&("GRADLE_USER_HOME".into(), "/w/cache/rahul/gradle".into())));
    }
}
