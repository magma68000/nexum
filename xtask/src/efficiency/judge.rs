//! Isolated external judge: apply a frozen patch to a fresh base checkout,
//! overlay trusted hidden tests, run the judge command, classify the result.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::process::run_with_timeout;
use super::schema::TaskSpec;
use super::temp::TempDir;
use super::workspace::{apply_patch, copy_overlay, create_base_repo, staged_changed_paths};

/// Outcome of one judge pipeline (including internal retries for judge
/// infrastructure failures on the same frozen patch).
pub struct JudgeOutcome {
    pub passed: bool,
    pub duration_ms: u64,
    pub classification: String,
    pub judge_attempts: u32,
    /// Raw output kept in memory for corpus validation only; never written to
    /// the result report by default.
    pub combined_output: String,
}

/// Protected paths the candidate must not modify: the judge restores the
/// manifest and overlays the hidden tests, and refuses build-hook escape
/// hatches.
pub fn protected_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    if matches!(
        normalized.as_str(),
        "Cargo.toml" | "Cargo.lock" | "build.rs"
    ) {
        return true;
    }
    if normalized == "tests/judge.rs" {
        return true;
    }
    normalized.split('/').any(|part| {
        matches!(
            part,
            ".cargo" | "build.rs" | "judge.rs" | "nexum_perf_judge"
        )
    })
}

fn classify(output: &super::process::CommandOutput) -> String {
    if output.spawn_error.is_some() {
        return "judge_error".to_owned();
    }
    if output.timed_out {
        return "judge_timeout".to_owned();
    }
    if output.exit_code == Some(0) {
        return "passed".to_owned();
    }
    let combined = output.combined_lossy();
    if combined.contains("test result: FAILED") || combined.contains("panicked at") {
        "tests_failed".to_owned()
    } else if combined.contains("error[E") || combined.contains("could not compile") {
        "compile_error".to_owned()
    } else {
        "judge_failed_other".to_owned()
    }
}

fn is_infra(classification: &str) -> bool {
    matches!(classification, "judge_error" | "judge_timeout")
}

fn configure_judge_env(cmd: &mut Command, private_dir: &Path) -> Result<(), String> {
    cmd.env_clear();
    for key in [
        "PATH",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "SYSTEMDRIVE",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
        "PROGRAMW6432",
        "COMMONPROGRAMFILES",
        "COMMONPROGRAMFILES(X86)",
        "PROGRAMDATA",
        "ALLUSERSPROFILE",
        "PUBLIC",
        "LOCALAPPDATA",
        "APPDATA",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "PROCESSOR_IDENTIFIER",
        "OS",
        "USERNAME",
        "USERDOMAIN",
        "RUSTUP_HOME",
        "CARGO_HOME",
        "RUSTUP_TOOLCHAIN",
        "RUSTC",
        "CARGO",
    ] {
        if let Ok(value) = std::env::var(key) {
            cmd.env(key, value);
        }
    }
    let original_home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    if std::env::var_os("RUSTUP_HOME").is_none()
        && let Some(home) = &original_home
    {
        cmd.env("RUSTUP_HOME", Path::new(home).join(".rustup"));
    }
    if std::env::var_os("CARGO_HOME").is_none()
        && let Some(home) = &original_home
    {
        cmd.env("CARGO_HOME", Path::new(home).join(".cargo"));
    }
    let home = private_dir.join("home");
    let tmp = private_dir.join("tmp");
    std::fs::create_dir_all(&home).map_err(|e| format!("judge home: {e}"))?;
    std::fs::create_dir_all(&tmp).map_err(|e| format!("judge tmp: {e}"))?;
    cmd.env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("TEMP", &tmp)
        .env("TMP", &tmp)
        .env("TMPDIR", &tmp)
        .env("CARGO_NET_OFFLINE", "true")
        .env("RUST_BACKTRACE", "0");
    Ok(())
}

/// Runs the judge on a frozen patch against a clean base checkout. Judge
/// infrastructure failures (`judge_error`, `judge_timeout`) are retried once
/// on the same frozen patch; patch failures and test failures are never
/// retried.
pub fn judge_patch(
    task: &TaskSpec,
    base_dir: &Path,
    base_commit: &str,
    patch: &str,
    changed_paths: &[String],
    max_attempts: u32,
) -> JudgeOutcome {
    let max_attempts = max_attempts.max(1);
    let mut total_duration = 0u64;
    let mut last = JudgeOutcome {
        passed: false,
        duration_ms: 0,
        classification: "judge_not_run".to_owned(),
        judge_attempts: 0,
        combined_output: String::new(),
    };
    for attempt in 1..=max_attempts {
        let started = std::time::Instant::now();
        let mut outcome = judge_once(task, base_dir, base_commit, patch, changed_paths);
        outcome.duration_ms = started.elapsed().as_millis() as u64;
        total_duration = total_duration.saturating_add(outcome.duration_ms);
        outcome.judge_attempts = attempt;
        last = outcome;
        if !is_infra(&last.classification) {
            break;
        }
    }
    last.duration_ms = total_duration;
    last
}

fn judge_once(
    task: &TaskSpec,
    base_dir: &Path,
    base_commit: &str,
    patch: &str,
    changed_paths: &[String],
) -> JudgeOutcome {
    if changed_paths.iter().any(|p| protected_path(p)) {
        return JudgeOutcome {
            passed: false,
            duration_ms: 0,
            classification: "policy_violation".to_owned(),
            judge_attempts: 1,
            combined_output: format!("protected path modified: {changed_paths:?}"),
        };
    }
    let judge_tmp = match TempDir::new("nexum-perf-judge") {
        Ok(t) => t,
        Err(e) => {
            return JudgeOutcome {
                passed: false,
                duration_ms: 0,
                classification: "judge_error".to_owned(),
                judge_attempts: 1,
                combined_output: e,
            };
        }
    };
    let repo = judge_tmp.path().join("repo");
    if let Err(e) = create_base_repo(base_dir, base_commit, &repo) {
        return JudgeOutcome {
            passed: false,
            duration_ms: 0,
            classification: "judge_error".to_owned(),
            judge_attempts: 1,
            combined_output: e,
        };
    }
    if !patch.trim().is_empty() {
        let patch_file = judge_tmp.path().join("candidate.patch");
        if let Err(e) = std::fs::write(&patch_file, patch) {
            return JudgeOutcome {
                passed: false,
                duration_ms: 0,
                classification: "judge_error".to_owned(),
                judge_attempts: 1,
                combined_output: format!("writing patch: {e}"),
            };
        }
        if let Err(e) = apply_patch(&repo, &patch_file) {
            return JudgeOutcome {
                passed: false,
                duration_ms: 0,
                classification: "patch_apply_failed".to_owned(),
                judge_attempts: 1,
                combined_output: e,
            };
        }
    }
    // Re-check protected paths from the actual applied diff as defense in
    // depth (for reference/manual patches with empty `changed_paths`).
    match staged_changed_paths(&repo, base_commit) {
        Ok(actual) => {
            if actual.iter().any(|p| protected_path(p)) {
                return JudgeOutcome {
                    passed: false,
                    duration_ms: 0,
                    classification: "policy_violation".to_owned(),
                    judge_attempts: 1,
                    combined_output: format!("protected path modified: {actual:?}"),
                };
            }
        }
        Err(e) => {
            return JudgeOutcome {
                passed: false,
                duration_ms: 0,
                classification: "judge_error".to_owned(),
                judge_attempts: 1,
                combined_output: e,
            };
        }
    }
    // Overlay the trusted hidden judge files after candidate changes.
    let judge_dir = super::corpus::resolve(
        &super::corpus::corpus_root().unwrap_or_default(),
        &task.judge_dir,
    );
    if let Err(e) = copy_overlay(&judge_dir, &repo) {
        return JudgeOutcome {
            passed: false,
            duration_ms: 0,
            classification: "judge_error".to_owned(),
            judge_attempts: 1,
            combined_output: e,
        };
    }
    let Some(program) = task.judge_command.first() else {
        return JudgeOutcome {
            passed: false,
            duration_ms: 0,
            classification: "judge_error".to_owned(),
            judge_attempts: 1,
            combined_output: "empty judge_command".to_owned(),
        };
    };
    let mut cmd = Command::new(program);
    cmd.args(&task.judge_command[1..]).current_dir(&repo);
    let private_dir = judge_tmp.path().join("private");
    if let Err(e) = configure_judge_env(&mut cmd, &private_dir) {
        return JudgeOutcome {
            passed: false,
            duration_ms: 0,
            classification: "judge_error".to_owned(),
            judge_attempts: 1,
            combined_output: e,
        };
    }
    let timeout = Duration::from_millis(task.limits.judge_timeout_ms);
    let output = run_with_timeout(&mut cmd, timeout);
    let classification = classify(&output);
    let passed = classification == "passed";
    JudgeOutcome {
        passed,
        duration_ms: output.duration_ms,
        classification,
        judge_attempts: 1,
        combined_output: output.combined_lossy(),
    }
}
