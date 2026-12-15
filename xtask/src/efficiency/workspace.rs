//! Fresh deterministic task workspaces, patch collection and git helpers.

use std::path::Path;
use std::process::{Command, Output};

use super::temp::TempDir;

const BASE_AUTHOR: &str = "Nexum Perf Corpus";
const BASE_EMAIL: &str = "perf@nexum.local";
const BASE_DATE: &str = "2000-01-01T00:00:00Z";
const BASE_MESSAGE: &str = "Initialize task base";

/// Patch collected from an agent workspace.
pub struct PatchInfo {
    pub patch: String,
    pub changed_paths: Vec<String>,
}

/// Normalizes CRLF to LF so pinned commits and patches are portable.
pub fn normalize_lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn copy_dir_normalized(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("creating {}: {e}", dest.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("reading {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("reading {}: {e}", src.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("metadata {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink in corpus base: {}", path.display()));
        }
        let target = dest.join(entry.file_name());
        if meta.is_dir() {
            copy_dir_normalized(&path, &target)?;
        } else if meta.is_file() {
            let bytes =
                std::fs::read(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
            std::fs::write(&target, normalize_lf(&bytes))
                .map_err(|e| format!("writing {}: {e}", target.display()))?;
        }
    }
    Ok(())
}

fn git_command(cwd: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    cmd
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<Output, String> {
    git_command(cwd, args)
        .output()
        .map_err(|e| format!("spawning git {}: {e}", args.join(" ")))
}

fn git_ok(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let out = run_git(cwd, args)?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed in {}: {}",
            args.join(" "),
            cwd.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Copies `base_dir` into `dest` and creates the deterministic pinned base
/// commit. Returns the resulting commit SHA.
pub fn init_repo(dest: &Path, base_dir: &Path) -> Result<String, String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("creating {}: {e}", dest.display()))?;
    copy_dir_normalized(base_dir, dest)?;
    git_ok(dest, &["init", "-q"])?;
    git_ok(dest, &["config", "core.autocrlf", "false"])?;
    git_ok(dest, &["config", "core.filemode", "false"])?;
    git_ok(dest, &["config", "user.name", BASE_AUTHOR])?;
    git_ok(dest, &["config", "user.email", BASE_EMAIL])?;
    git_ok(dest, &["config", "commit.gpgsign", "false"])?;
    git_ok(dest, &["add", "-A"])?;
    let out = git_command(dest, &["commit", "--no-verify", "-q", "-m", BASE_MESSAGE])
        .env("GIT_AUTHOR_NAME", BASE_AUTHOR)
        .env("GIT_AUTHOR_EMAIL", BASE_EMAIL)
        .env("GIT_COMMITTER_NAME", BASE_AUTHOR)
        .env("GIT_COMMITTER_EMAIL", BASE_EMAIL)
        .env("GIT_AUTHOR_DATE", BASE_DATE)
        .env("GIT_COMMITTER_DATE", BASE_DATE)
        .output()
        .map_err(|e| format!("git commit: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git commit failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    git_ok(dest, &["rev-parse", "HEAD"])
}

/// Computes the deterministic base commit SHA without persisting a repo.
pub fn deterministic_base_commit(base_dir: &Path) -> Result<String, String> {
    let tmp = TempDir::new("nexum-perf-pin")?;
    init_repo(tmp.path(), base_dir)
}

/// Creates a clean repository at the pinned base commit and verifies it.
pub fn create_base_repo(
    base_dir: &Path,
    expected_commit: &str,
    dest: &Path,
) -> Result<String, String> {
    let sha = init_repo(dest, base_dir)?;
    if !expected_commit.is_empty() && sha != expected_commit {
        return Err(format!(
            "base commit mismatch: expected {expected_commit}, computed {sha}"
        ));
    }
    Ok(sha)
}

fn excluded_path(rel: &str) -> bool {
    if rel == "Cargo.lock" {
        return true;
    }
    rel.split('/').any(|part| {
        matches!(
            part,
            ".git" | ".nexum" | "target" | "__pycache__" | ".pytest_cache"
        )
    })
}

fn snapshot_workspace(dir: &Path, prefix: &str, out: &mut Vec<String>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("metadata {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("symlink in agent workspace: {rel}"));
        }
        if excluded_path(&rel) {
            continue;
        }
        if meta.is_dir() {
            snapshot_workspace(&path, &rel, out)?;
        } else if meta.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

fn remove_contents_except_git(dir: &Path) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("metadata {}: {e}", path.display()))?;
        if meta.is_dir() {
            std::fs::remove_dir_all(&path)
                .map_err(|e| format!("removing {}: {e}", path.display()))?;
        } else {
            std::fs::remove_file(&path).map_err(|e| format!("removing {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// Collects the candidate patch relative to the pinned base by copying a
/// filtered snapshot of the agent workspace into an isolated git repo. The
/// agent workspace's own `.git` is never trusted for patch extraction.
pub fn collect_patch(
    base_dir: &Path,
    expected_base_commit: &str,
    workspace: &Path,
    scratch: &Path,
) -> Result<PatchInfo, String> {
    let base = create_base_repo(base_dir, expected_base_commit, scratch)?;
    remove_contents_except_git(scratch)?;
    let mut files = Vec::new();
    snapshot_workspace(workspace, "", &mut files)?;
    files.sort();
    for rel in &files {
        let src = workspace.join(rel);
        let dest = scratch.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        let bytes = std::fs::read(&src).map_err(|e| format!("reading {}: {e}", src.display()))?;
        std::fs::write(&dest, normalize_lf(&bytes))
            .map_err(|e| format!("writing {}: {e}", dest.display()))?;
    }
    git_ok(scratch, &["add", "-A"])?;
    let names = git_ok(scratch, &["diff", "--cached", "--name-only", &base])?;
    let changed_paths = names
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let out = run_git(scratch, &["diff", "--cached", "--binary", &base])?;
    if !out.status.success() {
        return Err(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let patch = String::from_utf8_lossy(&out.stdout).into_owned();
    Ok(PatchInfo {
        patch,
        changed_paths,
    })
}

/// Copies an overlay directory (e.g. hidden judge tests) into `dest`,
/// overwriting existing files and normalizing line endings.
pub fn copy_overlay(src: &Path, dest: &Path) -> Result<(), String> {
    copy_dir_normalized(src, dest)
}

/// Applies a patch file to a clean repository.
pub fn apply_patch(repo: &Path, patch_file: &Path) -> Result<(), String> {
    let patch_file = patch_file.to_string_lossy().into_owned();
    git_ok(
        repo,
        &["apply", "--binary", "--whitespace=nowarn", &patch_file],
    )
    .map(|_| ())
}

/// Stages the working tree and lists changed paths relative to `base`.
pub fn staged_changed_paths(repo: &Path, base: &str) -> Result<Vec<String>, String> {
    git_ok(repo, &["add", "-A"])?;
    let names = git_ok(repo, &["diff", "--cached", "--name-only", base])?;
    Ok(names
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}
