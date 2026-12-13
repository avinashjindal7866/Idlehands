//! Job workspaces: snapshots of the requester's working tree, git clones,
//! and checkpoints that never touch the user's branch.

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().context("git not found")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().context("git not found")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn is_git_repo(dir: &Path) -> bool {
    git(dir, &["rev-parse", "--is-inside-work-tree"]).map(|s| s == "true").unwrap_or(false)
}

pub fn repo_root(dir: &Path) -> Option<std::path::PathBuf> {
    git(dir, &["rev-parse", "--show-toplevel"]).ok().map(Into::into)
}

/// Files bigger than this never ride along (a stray VM image or core dump).
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// Dependency and tool folders a job's own workspace never sends back.
const ALWAYS_SKIP: &[&str] = &["node_modules/", ".gradle/", ".venv/", "venv/", "__pycache__/", "Pods/", ".idea/", ".DS_Store", "target/debug/", "target/release/"];

/// A gzip tarball of the working tree: tracked + untracked files, honouring
/// .gitignore (so node_modules, build output and .env files stay home).
pub fn snapshot(dir: &Path) -> Result<Vec<u8>> {
    Ok(snapshot_with(dir, &[])?.0)
}

/// Every regular file under `dir` (relative paths), skipping .git and symlinks.
fn walk(dir: &Path) -> Vec<String> {
    fn go(root: &Path, d: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                if e.file_name() != ".git" {
                    go(root, &p, out);
                }
            } else if ft.is_file() {
                if let Ok(rel) = p.strip_prefix(root) {
                    out.push(rel.to_string_lossy().into_owned());
                }
            }
        }
    }
    let mut out = vec![];
    go(dir, dir, &mut out);
    out.sort();
    out
}

/// Files under `dir` matching any of `patterns` (`*` stays inside a folder, `**` crosses folders).
pub fn collect_matches(dir: &Path, patterns: &[String]) -> Vec<String> {
    let pats: Vec<glob::Pattern> = patterns
        .iter()
        .filter(|p| idlehands_proto::valid_collect_pattern(p))
        .filter_map(|p| glob::Pattern::new(p.trim()).ok())
        .collect();
    if pats.is_empty() {
        return vec![];
    }
    let opts = glob::MatchOptions { case_sensitive: true, require_literal_separator: true, require_literal_leading_dot: false };
    walk(dir).into_iter().filter(|f| pats.iter().any(|p| p.matches_with(f, opts))).collect()
}

/// Like `snapshot`, plus files matching `extra` even if ignored. Returns the
/// archive and the files left out for being too big.
pub fn snapshot_with(dir: &Path, extra: &[String]) -> Result<(Vec<u8>, Vec<String>)> {
    if !is_git_repo(dir) {
        bail!("{} is not a git repository; snapshots need git to know what to leave out", dir.display());
    }
    let out = Command::new("git").arg("-C").arg(dir).args(["ls-files", "-co", "--exclude-standard", "-z"]).output()?;
    if !out.status.success() {
        bail!("git ls-files failed");
    }
    let mut files: Vec<String> = out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect();
    files.extend(collect_matches(dir, extra));
    files.sort();
    files.dedup();
    let mut list: Vec<u8> = vec![];
    let mut skipped = vec![];
    for f in files {
        let Ok(meta) = std::fs::symlink_metadata(dir.join(&f)) else { continue };
        // Links ride along as links (extract checks they stay inside); folders are listed by their files.
        if !meta.is_file() && !meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() && meta.len() > MAX_FILE_BYTES {
            skipped.push(f);
            continue;
        }
        list.extend_from_slice(f.as_bytes());
        list.push(0);
    }
    let mut child = Command::new("tar")
        .arg("-czf")
        .arg("-")
        .arg("--null")
        .arg("-T")
        .arg("-")
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("tar not found")?;
    {
        let mut stdin = child.stdin.take().context("tar stdin")?;
        stdin.write_all(&list)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("tar failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok((out.stdout, skipped))
}

/// Turn a job folder into a git repo whose first commit is its current state,
/// so later checkpoints and results contain exactly what the job added or changed.
pub fn track(dir: &Path) -> Result<()> {
    if !dir.join(".git").exists() {
        git(dir, &["init", "-q"])?;
    }
    let exclude = dir.join(".git/info/exclude");
    if let Some(p) = exclude.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(&exclude, ALWAYS_SKIP.join("\n") + "\n")?;
    git(dir, &["add", "-A"])?;
    git(dir, &["-c", "user.email=idlehands@localhost", "-c", "user.name=idlehands", "commit", "-q", "--allow-empty", "-m", "start"])?;
    Ok(())
}

fn tar_list(bytes: &[u8], verbose: bool) -> Result<String> {
    let mut child = Command::new("tar")
        .arg(if verbose { "-tvzf" } else { "-tzf" })
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("tar not found")?;
    let mut stdin = child.stdin.take().context("tar stdin")?;
    let data = bytes.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&data));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        bail!("not a valid snapshot: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn unsafe_path(p: &str) -> bool {
    let p = p.trim();
    p.starts_with('/') || p.starts_with('\\') || p.split(['/', '\\']).any(|c| c == "..")
}

/// Refuse archives that could write outside the target folder: absolute paths,
/// `..` components, or symlinks pointing outside.
pub fn check_archive(bytes: &[u8]) -> Result<()> {
    for name in tar_list(bytes, false)?.lines() {
        if unsafe_path(name) {
            bail!("snapshot rejected: unsafe path {name:?}");
        }
    }
    for line in tar_list(bytes, true)?.lines() {
        if line.starts_with('l') {
            if let Some((_, target)) = line.rsplit_once(" -> ") {
                if unsafe_path(target) {
                    bail!("snapshot rejected: symlink points outside ({target})");
                }
            }
        }
    }
    Ok(())
}

/// Extract a snapshot into `dir` (created if needed) after safety checks.
pub fn extract(bytes: &[u8], dir: &Path) -> Result<()> {
    check_archive(bytes)?;
    std::fs::create_dir_all(dir)?;
    let mut child = Command::new("tar")
        .args(["-xzf", "-", "--no-same-owner", "-C"])
        .arg(dir)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("tar not found")?;
    child.stdin.take().context("tar stdin")?.write_all(bytes)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("extract failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

pub fn clone(url: &str, branch: Option<&str>, dir: &Path) -> Result<()> {
    let parent = dir.parent().context("bad dir")?;
    std::fs::create_dir_all(parent)?;
    let mut args = vec!["clone", "--quiet"];
    if let Some(b) = branch {
        args.extend(["--branch", b]);
    }
    let d = dir.display().to_string();
    args.extend([url, d.as_str()]);
    git(parent, &args)?;
    Ok(())
}

/// Restore files from a checkpoint commit into the working tree (HEAD stays put).
pub fn restore_checkpoint(dir: &Path, git_ref: &str) -> Result<()> {
    let _ = git(dir, &["fetch", "--quiet", "origin", &format!("+{git_ref}:{git_ref}")]);
    git(dir, &["checkout", git_ref, "--", "."])?;
    Ok(())
}

/// Commit the whole working tree to `refs/idlehands/<job>/<n>` using a temporary
/// index, without moving HEAD or touching any branch. Returns the ref, or None
/// if nothing changed since the last checkpoint.
pub fn checkpoint(dir: &Path, job_id: &str, n: u64, push: bool) -> Result<Option<String>> {
    if !is_git_repo(dir) {
        return Ok(None);
    }
    let index = dir.join(".git").join("idlehands-index");
    let idx = index.display().to_string();
    let env = [("GIT_INDEX_FILE", idx.as_str())];
    git_env(dir, &["read-tree", "HEAD"], &env)?;
    git_env(dir, &["add", "-A"], &env)?;
    let tree = git_env(dir, &["write-tree"], &env)?;
    let _ = std::fs::remove_file(&index);
    let prev_ref = format!("refs/idlehands/{job_id}/{}", n.saturating_sub(1));
    let parent = git(dir, &["rev-parse", "--verify", "--quiet", &prev_ref]).or_else(|_| git(dir, &["rev-parse", "HEAD"]))?;
    let parent_tree = git(dir, &["rev-parse", &format!("{parent}^{{tree}}")])?;
    if parent_tree == tree {
        return Ok(None);
    }
    let ident = [
        ("GIT_AUTHOR_NAME", "idlehands"),
        ("GIT_AUTHOR_EMAIL", "idlehands@localhost"),
        ("GIT_COMMITTER_NAME", "idlehands"),
        ("GIT_COMMITTER_EMAIL", "idlehands@localhost"),
    ];
    let commit = git_env(dir, &["commit-tree", &tree, "-p", &parent, "-m", &format!("idlehands checkpoint {job_id} #{n}")], &ident)?;
    let r = format!("refs/idlehands/{job_id}/{n}");
    git(dir, &["update-ref", &r, &commit])?;
    if push {
        git(dir, &["push", "--quiet", "origin", &format!("{r}:{r}")])?;
    }
    Ok(Some(r))
}

/// If the job changed files, commit them on `idlehands/<job>` and push it.
pub fn push_result_branch(dir: &Path, job_id: &str, message: &str) -> Result<Option<String>> {
    if !is_git_repo(dir) || git(dir, &["status", "--porcelain"])?.is_empty() {
        return Ok(None);
    }
    let branch = format!("idlehands/{job_id}");
    git(dir, &["checkout", "-q", "-b", &branch])?;
    git(dir, &["add", "-A"])?;
    let ident = [
        ("GIT_AUTHOR_NAME", "idlehands"),
        ("GIT_AUTHOR_EMAIL", "idlehands@localhost"),
        ("GIT_COMMITTER_NAME", "idlehands"),
        ("GIT_COMMITTER_EMAIL", "idlehands@localhost"),
    ];
    git_env(dir, &["commit", "-q", "-m", message], &ident)?;
    git(dir, &["push", "--quiet", "-u", "origin", &branch])?;
    Ok(Some(branch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        git(p, &["init", "-q"]).unwrap();
        std::fs::write(p.join("a.txt"), "one").unwrap();
        std::fs::write(p.join(".gitignore"), "node_modules/\n.env\n").unwrap();
        git(p, &["add", "."]).unwrap();
        git_env(p, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "init"], &[]).unwrap();
        d
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_includes_untracked_but_respects_gitignore() {
        let r = repo();
        std::fs::write(r.path().join("new.txt"), "untracked").unwrap();
        std::fs::create_dir_all(r.path().join("node_modules/x")).unwrap();
        std::fs::write(r.path().join("node_modules/x/big.js"), "x").unwrap();
        std::fs::write(r.path().join(".env"), "SECRET=1").unwrap();
        let bytes = snapshot(r.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        extract(&bytes, out.path()).unwrap();
        assert_eq!(std::fs::read_to_string(out.path().join("a.txt")).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(out.path().join("new.txt")).unwrap(), "untracked");
        assert!(!out.path().join("node_modules").exists());
        assert!(!out.path().join(".env").exists(), ".env never leaves the machine in a snapshot");
    }

    #[cfg(unix)]
    #[test]
    fn collect_brings_back_ignored_build_outputs_but_never_escapes() {
        let r = repo();
        let p = r.path();
        std::fs::write(p.join(".gitignore"), "build/\nnode_modules/\n.env\n").unwrap();
        std::fs::create_dir_all(p.join("app/build/outputs/apk/debug")).unwrap();
        std::fs::write(p.join("app/build/outputs/apk/debug/app-debug.apk"), "APK").unwrap();
        std::fs::write(p.join("app/build/outputs/apk/debug/output.json"), "{}").unwrap();
        std::fs::write(p.join(".env"), "SECRET=1").unwrap();
        let pats = vec!["app/build/outputs/**/*.apk".to_string(), "../outside".to_string(), "/etc/passwd".to_string()];
        assert_eq!(collect_matches(p, &pats), vec!["app/build/outputs/apk/debug/app-debug.apk".to_string()]);
        let (bytes, skipped) = snapshot_with(p, &pats).unwrap();
        assert!(skipped.is_empty());
        let out = tempfile::tempdir().unwrap();
        extract(&bytes, out.path()).unwrap();
        assert_eq!(std::fs::read_to_string(out.path().join("app/build/outputs/apk/debug/app-debug.apk")).unwrap(), "APK");
        assert!(!out.path().join("app/build/outputs/apk/debug/output.json").exists(), "only what was asked for");
        assert!(!out.path().join(".env").exists());
        assert_eq!(collect_matches(p, &["*.apk".to_string()]), Vec::<String>::new(), "* stays in one folder");
    }

    #[cfg(unix)]
    #[test]
    fn huge_files_are_left_out_and_reported() {
        let r = repo();
        let f = std::fs::File::create(r.path().join("disk.img")).unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap(); // sparse: no real disk use
        let (bytes, skipped) = snapshot_with(r.path(), &[]).unwrap();
        assert_eq!(skipped, vec!["disk.img".to_string()]);
        assert!(bytes.len() < 1_000_000);
    }

    #[cfg(unix)]
    #[test]
    fn tracked_job_folder_returns_only_what_the_job_made() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::write(p.join("given.txt"), "from requester").unwrap();
        track(p).unwrap();
        track(p).unwrap(); // idempotent
        std::fs::create_dir_all(p.join("node_modules/x")).unwrap();
        std::fs::write(p.join("node_modules/x/i.js"), "dep").unwrap();
        std::fs::write(p.join("gradle.log"), "BUILD FAILED").unwrap();
        assert!(checkpoint(p, "job-t", 1, false).unwrap().is_some(), "new file counts as a change");
        let out = tempfile::tempdir().unwrap();
        extract(&snapshot(p).unwrap(), out.path()).unwrap();
        assert_eq!(std::fs::read_to_string(out.path().join("gradle.log")).unwrap(), "BUILD FAILED");
        assert!(out.path().join("given.txt").exists());
        assert!(!out.path().join("node_modules").exists(), "dependency folders stay behind");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_inside_the_project_still_ride_along() {
        let r = repo();
        std::os::unix::fs::symlink("a.txt", r.path().join("link.txt")).unwrap();
        let out = tempfile::tempdir().unwrap();
        extract(&snapshot(r.path()).unwrap(), out.path()).unwrap();
        assert!(std::fs::symlink_metadata(out.path().join("link.txt")).unwrap().file_type().is_symlink());
    }

    #[cfg(unix)]
    fn tar_of(dir: &Path, args: &[&str]) -> Vec<u8> {
        let out = Command::new("tar").arg("-czf").arg("-").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success());
        out.stdout
    }

    #[cfg(unix)]
    #[test]
    fn rejects_path_traversal_and_escaping_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let inner = d.path().join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(d.path().join("evil.txt"), "x").unwrap();
        // ../evil.txt from inside `inner` (-P keeps the `..`; GNU tar would strip it otherwise)
        let bad = tar_of(&inner, &["-P", "../evil.txt"]);
        assert!(tar_list(&bad, false).unwrap().contains("../evil.txt"), "the fixture really is malicious");
        let out = tempfile::tempdir().unwrap();
        assert!(extract(&bad, out.path()).is_err());
        assert!(!d.path().join("out-escape").exists());
        // an absolute path
        let bad = tar_of(&inner, &["-P", d.path().join("evil.txt").to_str().unwrap()]);
        assert!(tar_list(&bad, false).unwrap().trim_start().starts_with('/'), "the fixture keeps its leading /");
        assert!(extract(&bad, out.path()).is_err());
        // symlink to an absolute path
        std::os::unix::fs::symlink("/etc/passwd", inner.join("link")).unwrap();
        let bad = tar_of(&inner, &["link"]);
        assert!(extract(&bad, out.path()).unwrap_err().to_string().contains("symlink"));
        // a safe relative symlink is fine
        std::fs::remove_file(inner.join("link")).unwrap();
        std::fs::write(inner.join("a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("a.txt", inner.join("ok-link")).unwrap();
        let good = tar_of(&inner, &["a.txt", "ok-link"]);
        assert!(extract(&good, out.path()).is_ok());
        assert!(extract(b"not a tarball", out.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_handles_spaces_unicode_and_nested_dirs() {
        let r = repo();
        std::fs::create_dir_all(r.path().join("src/deep er/ünï")).unwrap();
        std::fs::write(r.path().join("src/deep er/ünï/fïle 1.txt"), "ok ✓").unwrap();
        let bytes = snapshot(r.path()).unwrap();
        let out = tempfile::tempdir().unwrap();
        extract(&bytes, out.path()).unwrap();
        assert_eq!(std::fs::read_to_string(out.path().join("src/deep er/ünï/fïle 1.txt")).unwrap(), "ok ✓");
    }

    #[test]
    fn snapshot_requires_git() {
        let d = tempfile::tempdir().unwrap();
        assert!(snapshot(d.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn checkpoint_does_not_move_head_and_restores_elsewhere() {
        let r = repo();
        let head = git(r.path(), &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(checkpoint(r.path(), "job-1", 1, false).unwrap(), None, "nothing changed yet");
        std::fs::write(r.path().join("a.txt"), "two").unwrap();
        std::fs::write(r.path().join("b.txt"), "new").unwrap();
        let cp = checkpoint(r.path(), "job-1", 1, false).unwrap().unwrap();
        assert_eq!(cp, "refs/idlehands/job-1/1");
        assert_eq!(git(r.path(), &["rev-parse", "HEAD"]).unwrap(), head, "HEAD untouched");
        assert_eq!(checkpoint(r.path(), "job-1", 2, false).unwrap(), None, "no change since #1");
        // Another clone restores the checkpointed files.
        let other = tempfile::tempdir().unwrap();
        let dest = other.path().join("c");
        clone(&r.path().display().to_string(), None, &dest).unwrap();
        git(&dest, &["fetch", "-q", "origin", "refs/idlehands/job-1/1:refs/idlehands/job-1/1"]).unwrap();
        restore_checkpoint(&dest, "refs/idlehands/job-1/1").unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("a.txt")).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(dest.join("b.txt")).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn result_branch_pushed_only_when_changed() {
        let origin = repo();
        let work = tempfile::tempdir().unwrap();
        let dest = work.path().join("w");
        // Push to a non-bare repo's other branch is allowed for new branches.
        clone(&origin.path().display().to_string(), None, &dest).unwrap();
        assert_eq!(push_result_branch(&dest, "job-9", "x").unwrap(), None);
        std::fs::write(dest.join("fix.txt"), "fixed").unwrap();
        assert_eq!(push_result_branch(&dest, "job-9", "fix").unwrap().as_deref(), Some("idlehands/job-9"));
        assert!(git(origin.path(), &["branch", "--list", "idlehands/job-9"]).unwrap().contains("idlehands/job-9"));
    }
}
