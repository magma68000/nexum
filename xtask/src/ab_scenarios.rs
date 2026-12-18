//! Scenario corpus for `xtask ab corpus` (Phase 1): ten realistic tasks on
//! small fixture repositories, each with an automatic verification.
//!
//! Two modes:
//! - `mock` (default): the deterministic [`MockProvider`] replays a scripted
//!   solution; the verification checks the resulting working-copy state. This
//!   exercises the harness plumbing and is the CI-safe mode.
//! - `live`: a real OpenAI-compatible model (opt-in via `--live`); the same
//!   verification is the sole source of truth for A/B and the baseline.
//!
//! The baseline JSON records the mode, the model and the repetition count.

use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use nexum_core::{
    Budgets, DEFAULT_PCT, EngineEvent, MockProvider, OpenAiProvider, PermissionAsk,
    PermissionDecision, PermissionGate, ScriptStep, StopReason, Store, ToolCall, TurnConfig,
    TurnEngine, default_registry,
};
use nexum_model::{ChatMessage, MessageRole, ModelRequest};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::ab_retry::{DEFAULT_MAX_RPM, MAX_ATTEMPTS, RateLimiter, RetryingProvider};

/// Fail-fast: stop the run after this many consecutive provider failures
/// (retries exhausted) — a stuck provider must not burn the whole corpus.
const CONSECUTIVE_FAIL_FAST: u32 = 3;

/// Root of the fixtures, relative to the workspace root.
fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("xtask")
        .join("fixtures")
}

/// Verification command timeout (a hung verification must not block the run).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Resolves the Python interpreter available on this host. Windows ships
/// `python`/`python3` as Microsoft Store stubs (non-executable), so `py` is
/// preferred there; on Unix, `python3` then `python`.
fn python_interpreter() -> &'static str {
    #[cfg(windows)]
    {
        for cmd in ["py", "python", "python3"] {
            if command_exists(cmd) {
                return cmd;
            }
        }
        "py"
    }
    #[cfg(not(windows))]
    {
        for cmd in ["python3", "python"] {
            if command_exists(cmd) {
                return cmd;
            }
        }
        "python3"
    }
}

/// Cheap existence probe of a command on `PATH` (Windows: `cmd /c where`).
fn command_exists(cmd: &str) -> bool {
    let probe = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
        .args(if cfg!(windows) {
            vec!["/c".to_owned(), "where".to_owned(), cmd.to_owned()]
        } else {
            vec!["-c".to_owned(), format!("command -v {cmd}")]
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(probe, Ok(s) if s.success())
}

/// Verification of a scenario (all entries must pass).
#[derive(Debug, Clone)]
pub enum Verify {
    /// A file contains a substring.
    FileContains { path: String, needle: String },
    /// A file does NOT contain a substring.
    FileNotContains { path: String, needle: String },
    /// The final agent text contains a substring.
    TextContains(String),
    /// A command exits with status 0 (run in the working copy), within a
    /// fixed timeout. `stdout_contains` optionally asserts a substring of the
    /// captured stdout (executable behavior, stronger than a file grep).
    CommandOk {
        program: String,
        args: Vec<String>,
        stdout_contains: Option<String>,
    },
}

/// A scenario: fixture + prompt + scripted solution (mock) + verification.
pub struct ScenarioDef {
    pub name: &'static str,
    /// Directory under `xtask/fixtures/`.
    pub fixture: &'static str,
    /// User message of the turn.
    pub prompt: &'static str,
    /// Scripted solution replayed by the mock provider.
    pub mock_script: Vec<ScriptStep>,
    /// Acceptance verification.
    pub verify: Vec<Verify>,
}

/// The ten-scenario corpus.
pub fn corpus() -> Vec<ScenarioDef> {
    let read = |p: &str| {
        ScriptStep::ToolCalls(vec![("fs".to_owned(), json!({ "op": "read", "path": p }))])
    };
    let write = |p: &str, c: &str| {
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "write", "path": p, "content": c }),
        )])
    };
    let edit = |p: &str, old: &str, new: &str| {
        ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({ "op": "edit", "path": p, "old": old, "new": new }),
        )])
    };
    let done = |t: &str| ScriptStep::Text(t.to_owned());

    vec![
        ScenarioDef {
            name: "fix_bug",
            fixture: "fix_bug",
            prompt: "Fix the bug in calc.py: add(a, b) must return a + b.",
            mock_script: vec![
                read("calc.py"),
                write("calc.py", "def add(a, b):\n    return a + b\n"),
                done("Fixed calc.py."),
            ],
            verify: vec![
                Verify::FileContains {
                    path: "calc.py".into(),
                    needle: "return a + b".into(),
                },
                Verify::FileNotContains {
                    path: "calc.py".into(),
                    needle: "return a - b".into(),
                },
                Verify::CommandOk {
                    program: python_interpreter().to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "from calc import add; assert add(2, 3) == 5".to_owned(),
                    ],
                    stdout_contains: None,
                },
            ],
        },
        ScenarioDef {
            name: "add_test",
            fixture: "add_test",
            prompt: "Add a unit test for double() in maths.py (file test_maths.py).",
            mock_script: vec![
                read("maths.py"),
                write(
                    "test_maths.py",
                    "from maths import double\n\n\ndef test_double():\n    assert double(4) == 8\n",
                ),
                done("Added test_maths.py."),
            ],
            verify: vec![Verify::FileContains {
                path: "test_maths.py".into(),
                needle: "def test_double".into(),
            }],
        },
        ScenarioDef {
            name: "rename_symbol",
            fixture: "rename_symbol",
            prompt: "Rename get_data to fetch_data in lib.py and main.py.",
            mock_script: vec![
                edit("lib.py", "def get_data", "def fetch_data"),
                edit(
                    "main.py",
                    "from lib import get_data",
                    "from lib import fetch_data",
                ),
                edit("main.py", "print(get_data())", "print(fetch_data())"),
                done("Renamed."),
            ],
            verify: vec![
                Verify::FileNotContains {
                    path: "lib.py".into(),
                    needle: "def get_data".into(),
                },
                Verify::FileNotContains {
                    path: "main.py".into(),
                    needle: "get_data".into(),
                },
                Verify::FileContains {
                    path: "main.py".into(),
                    needle: "fetch_data".into(),
                },
                Verify::CommandOk {
                    program: python_interpreter().to_owned(),
                    args: vec!["main.py".to_owned()],
                    stdout_contains: Some("42".to_owned()),
                },
            ],
        },
        ScenarioDef {
            name: "find_definition",
            fixture: "find_definition",
            prompt: "Where is Config::default defined? Answer with the file path and line.",
            mock_script: vec![
                ScriptStep::ToolCalls(vec![(
                    "fs".to_owned(),
                    json!({ "op": "read", "path": "src/config.rs" }),
                )]),
                done("Config::default is defined in src/config.rs (impl Config)."),
            ],
            verify: vec![Verify::TextContains("config.rs".into())],
        },
        ScenarioDef {
            name: "move_function",
            fixture: "move_function",
            prompt: "Move helper() from main.py into util.py; keep main.py working.",
            mock_script: vec![
                write("util.py", "def helper():\n    return \"help\"\n"),
                write("main.py", "from util import helper\n\nprint(helper())\n"),
                done("Moved helper into util.py."),
            ],
            verify: vec![
                Verify::FileContains {
                    path: "util.py".into(),
                    needle: "def helper".into(),
                },
                Verify::FileContains {
                    path: "main.py".into(),
                    needle: "helper".into(),
                },
                Verify::FileNotContains {
                    path: "main.py".into(),
                    needle: "def helper".into(),
                },
                Verify::CommandOk {
                    program: python_interpreter().to_owned(),
                    args: vec!["main.py".to_owned()],
                    stdout_contains: Some("help".to_owned()),
                },
            ],
        },
        ScenarioDef {
            name: "fix_typo",
            fixture: "fix_typo",
            prompt: "Fix the typo \"recieve\" in README.md.",
            mock_script: vec![edit("README.md", "recieve", "receive"), done("Typo fixed.")],
            verify: vec![
                Verify::FileNotContains {
                    path: "README.md".into(),
                    needle: "recieve".into(),
                },
                Verify::FileContains {
                    path: "README.md".into(),
                    needle: "receive".into(),
                },
            ],
        },
        ScenarioDef {
            name: "extract_constant",
            fixture: "extract_constant",
            prompt: "Extract the magic number 42 into a named constant THRESHOLD in score.py.",
            mock_script: vec![
                write(
                    "score.py",
                    "THRESHOLD = 42\n\n\ndef score(points):\n    if points > THRESHOLD:\n        return \"high\"\n    return \"low\"\n",
                ),
                done("Extracted THRESHOLD."),
            ],
            verify: vec![
                Verify::FileContains {
                    path: "score.py".into(),
                    needle: "THRESHOLD".into(),
                },
                Verify::FileNotContains {
                    path: "score.py".into(),
                    needle: "> 42".into(),
                },
                Verify::CommandOk {
                    program: python_interpreter().to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "from score import score; assert score(50) == 'high'; assert score(10) == 'low'".to_owned(),
                    ],
                    stdout_contains: None,
                },
            ],
        },
        ScenarioDef {
            name: "write_hello",
            fixture: "write_hello",
            prompt: "Create a file hello.txt containing the text \"hello\".",
            mock_script: vec![write("hello.txt", "hello\n"), done("Created hello.txt.")],
            verify: vec![Verify::FileContains {
                path: "hello.txt".into(),
                needle: "hello".into(),
            }],
        },
        ScenarioDef {
            name: "fix_off_by_one",
            fixture: "fix_off_by_one",
            prompt: "loop.py sums 1..9 but should sum 1..10. Fix it.",
            mock_script: vec![
                edit("loop.py", "range(1, 10)", "range(1, 11)"),
                done("Fixed the range."),
            ],
            verify: vec![
                Verify::FileContains {
                    path: "loop.py".into(),
                    needle: "range(1, 11)".into(),
                },
                Verify::FileNotContains {
                    path: "loop.py".into(),
                    needle: "range(1, 10)".into(),
                },
                Verify::CommandOk {
                    program: python_interpreter().to_owned(),
                    args: vec!["loop.py".to_owned()],
                    stdout_contains: Some("55".to_owned()),
                },
            ],
        },
        ScenarioDef {
            name: "fix_build_error",
            fixture: "fix_build_error",
            prompt: "Make `cargo test` pass in this crate.",
            mock_script: vec![
                read("src/lib.rs"),
                edit(
                    "src/lib.rs",
                    "format!(\"Hello, {}\", name)",
                    "format!(\"Hello, {}!\", name)",
                ),
                done("Fixed the greeting; tests should pass."),
            ],
            verify: vec![Verify::CommandOk {
                program: "cargo".into(),
                args: vec!["test".into()],
                stdout_contains: Some("test result: ok".into()),
            }],
        },
    ]
}

/// Permission path of the runner: allow everything (the scenarios are the
/// focus, not the permission gate).
struct AllowAll;

impl PermissionAsk for AllowAll {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async move { PermissionDecision::AllowOnce })
    }
}

/// Reads the remaining stdout/stderr of a child into a lossy string.
fn read_to_string_lossy<R: std::io::Read>(mut r: R) -> String {
    let mut buf = String::new();
    let _ = r.read_to_string(&mut buf);
    buf
}

/// Shared `CARGO_TARGET_DIR` for all `cargo test` verifications: one build
/// cache across scenarios and runs, under the workspace `target/` (already
/// gitignored), keyed by the ab corpus so it never collides with the normal
/// build.
fn shared_target_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .join("target")
        .join("ab-corpus-target")
}

/// Short, lossy excerpt of a (potentially large) command output, for the
/// failure diagnostic — never the whole body.
fn excerpt(s: &str) -> String {
    const MAX: usize = 240;
    let s = s.trim();
    if s.chars().count() <= MAX {
        s.to_owned()
    } else {
        let head: String = s.chars().take(MAX).collect();
        format!("{head}…")
    }
}

/// Minimal live-provider probe (point 1): one tiny completion call, drained
/// to surface any stream error. Returns the exact error on failure. Never
/// prints the API key.
async fn probe_provider(provider: &Arc<dyn nexum_core::ModelProvider>) -> Result<(), String> {
    let msgs = vec![ChatMessage::text(MessageRole::User, "ping")];
    let req = ModelRequest {
        messages: &msgs,
        tools: &[],
        max_output_tokens: 8,
        cancel: CancellationToken::new(),
    };
    match provider.complete(req).await {
        Ok(mut stream) => {
            while let Some(item) = stream.next().await {
                if let Err(e) = item {
                    return Err(format!("probe: {e}"));
                }
            }
            Ok(())
        }
        Err(e) => Err(format!("probe: {e}")),
    }
}

/// Decision of the baseline write: refuse when no model call ever completed
/// (`total_turns == 0`), or when **any** attempt failed at the provider (a
/// provider error means the measurement is not trustworthy — verification
/// failures alone are still accepted).
fn should_write_baseline(provider_failures: u64, total_runs: u64, total_turns: u64) -> bool {
    total_turns > 0 && provider_failures == 0 && total_runs > 0
}

/// Whether the run covered the whole corpus (every scenario completed).
/// Only a full-corpus run may overwrite the canonical baseline; a partial
/// run (e.g. a filtered subset) is a diagnostic and must not clobber the
/// A/B reference.
fn is_full_corpus_run(completed_scenarios: usize, scenario_count: usize) -> bool {
    completed_scenarios == scenario_count
}

/// Canonical baseline filename for a mode (`bench/ab-baseline*.json`).
fn canonical_baseline_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Mock => "ab-baseline.json",
        Mode::Live => "ab-baseline-live.json",
    }
}

/// Outcome of a run, deciding where (and whether) the result is written.
enum WriteOutcome {
    /// Overwrite the canonical `bench/ab-baseline*.json`.
    Canonical,
    /// Save a diagnostic under `bench/ab-runs/` and report the gap against
    /// the canonical baseline.
    Diagnostic,
    /// Refuse: the canonical baseline was requested but the preconditions are
    /// unmet (partial run or provider errors) — exit non-zero, write nothing.
    Refused(&'static str),
}

/// Decides the write outcome from the flags and the run shape.
///
/// - `--write-baseline` + full + no provider error → [`WriteOutcome::Canonical`].
/// - `--write-baseline` + partial (or provider error) → [`WriteOutcome::Refused`].
/// - no flag → [`WriteOutcome::Diagnostic`] (never clobbers the canonical).
fn write_outcome(write_baseline: bool, full_run: bool, provider_failures: u64) -> WriteOutcome {
    if write_baseline {
        if full_run && provider_failures == 0 {
            WriteOutcome::Canonical
        } else if !full_run {
            WriteOutcome::Refused("partial run: the corpus did not complete")
        } else {
            WriteOutcome::Refused("provider errors make the measurement untrustworthy")
        }
    } else {
        WriteOutcome::Diagnostic
    }
}

/// Exit code of a completed run. A success rate is a measurement, not a
/// failure: a run with no provider error and a written baseline exits `0`
/// even below 100 %, unless `--min-success` is set (CI gate).
fn final_exit_code(
    provider_failures: u64,
    baseline_written: bool,
    success_rate: f64,
    min_success: Option<f64>,
) -> ExitCode {
    if provider_failures > 0 || !baseline_written {
        return ExitCode::FAILURE;
    }
    if let Some(min) = min_success
        && success_rate < min
    {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// The last real provider error (status + truncated body) of a live run,
/// read from the retained [`RetryingProvider`] handle. `None` in mock mode or
/// when no provider error occurred.
fn live_provider_error(retrying: &Option<Arc<RetryingProvider>>) -> Option<String> {
    retrying.as_ref().and_then(|r| r.last_error())
}

/// Recursively copies a directory into `dst`.
fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Token usage of a run (input and output separately).
#[derive(Debug, Default, Clone, Copy)]
struct Usage {
    tokens_in: u64,
    tokens_out: u64,
}

/// Result of one scenario run.
struct RunOutcome {
    reason: StopReason,
    usage: Usage,
    turns: u64,
    text: String,
    /// Provider/verification/command failure detail, if the run did not
    /// succeed (populated for diagnostics, point 2).
    failure: Option<String>,
}

/// Runs one scenario and returns the run outcome.
async fn run_scenario(
    scenario: &ScenarioDef,
    work: &Path,
    model: &str,
    provider: Arc<dyn nexum_core::ModelProvider>,
) -> RunOutcome {
    // Copy the fixture into a fresh working copy (the verification inspects
    // this copy, so the source fixtures stay pristine).
    let cwd = work.join(scenario.name);
    let _ = std::fs::remove_dir_all(&cwd);
    copy_dir(&fixtures_dir().join(scenario.fixture), &cwd).expect("copy fixture");

    let store_path = work.join(format!("{}-{}.db", scenario.name, std::process::id()));
    let _ = std::fs::remove_file(&store_path);
    let store = Store::open(&store_path).await.expect("store");
    let cwd_str = cwd.to_str().unwrap().to_owned();
    store
        .create_session("s1", &cwd_str, model)
        .await
        .expect("session");

    let registry = Arc::new(default_registry(Arc::new(store.clone())));
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let engine = TurnEngine::new(provider, registry, gate, store, Arc::new(AllowAll));

    let cfg = TurnConfig {
        session_id: "s1".into(),
        turn_id: "t1".into(),
        system_prompt: "You are a coding agent. Work in the given directory.".into(),
        model: model.to_owned(),
        cwd,
        budgets: Budgets::default(),
        user_message: Some(scenario.prompt.into()),
        compact_pct: DEFAULT_PCT,
        completion: None,
        lease_owner: None,
    };
    let cancel = CancellationToken::new();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let reason = match engine.run_turn(&cfg, &cancel, tx).await {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&store_path);
            return RunOutcome {
                reason: StopReason::Error,
                usage: Usage::default(),
                turns: 0,
                text: String::new(),
                failure: Some(format!("engine error: {e}")),
            };
        }
    };
    let mut usage = Usage::default();
    let mut turns = 0u64;
    let mut text = String::new();
    while let Some(e) = rx.recv().await {
        match e {
            EngineEvent::Usage {
                input_tokens,
                output_tokens,
            } => {
                usage.tokens_in += input_tokens;
                usage.tokens_out += output_tokens;
                turns += 1;
            }
            EngineEvent::TextDelta(d) => text.push_str(&d),
            _ => {}
        }
    }
    let _ = std::fs::remove_file(&store_path);
    // A turn that errored before any model call completed is a provider
    // failure (no Usage event was produced).
    let failure = match reason {
        StopReason::Error if turns == 0 => {
            Some("provider error: no model call completed (0 Usage events)".to_owned())
        }
        StopReason::Error => Some("turn ended in error".to_owned()),
        _ => None,
    };
    RunOutcome {
        reason,
        usage,
        turns,
        text,
        failure,
    }
}

/// Verifies a working copy against the scenario's acceptance checks.
fn verify(scenario: &ScenarioDef, work: &Path) -> Result<(), String> {
    for check in &scenario.verify {
        match check {
            Verify::FileContains { path, needle } => {
                let content = std::fs::read_to_string(work.join(path)).unwrap_or_default();
                if !content.contains(needle.as_str()) {
                    return Err(format!("{path:?} does not contain {needle:?}"));
                }
            }
            Verify::FileNotContains { path, needle } => {
                let content = std::fs::read_to_string(work.join(path)).unwrap_or_default();
                if content.contains(needle.as_str()) {
                    return Err(format!("{path:?} still contains {needle:?}"));
                }
            }
            Verify::TextContains(needle) => {
                // The text is passed separately (the working copy does not
                // carry the agent's answer).
                let _ = needle;
            }
            Verify::CommandOk {
                program,
                args,
                stdout_contains,
            } => {
                let started = Instant::now();
                // `cargo` commands share a single target dir (fast, avoids
                // recompiling the stdlib on every scenario) and are refused
                // if they would inherit an ambient `CARGO_TARGET_DIR` from
                // the parent workspace.
                let mut cmd = std::process::Command::new(program);
                cmd.args(args).current_dir(work);
                if program == "cargo" {
                    cmd.env("CARGO_TARGET_DIR", shared_target_dir());
                    cmd.env_remove("CARGO_MANIFEST_DIR");
                }
                // Timeout: `output()` blocks, so we spawn + poll with a
                // deadline.
                let mut child = cmd
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("command {program:?}: {e}"))?;
                let status = loop {
                    if started.elapsed() > COMMAND_TIMEOUT {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("command {program:?} timed out after 120s"));
                    }
                    match child.try_wait() {
                        Ok(Some(status)) => break status,
                        Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                        Err(e) => return Err(format!("command {program:?}: {e}")),
                    }
                };
                if !status.success() {
                    let stderr = child
                        .stderr
                        .take()
                        .map(read_to_string_lossy)
                        .unwrap_or_default();
                    return Err(format!(
                        "{program:?} failed (exit {}): {}",
                        status.code().unwrap_or(-1),
                        excerpt(&stderr)
                    ));
                }
                if let Some(needle) = stdout_contains {
                    let stdout = child
                        .stdout
                        .take()
                        .map(read_to_string_lossy)
                        .unwrap_or_default();
                    if !stdout.contains(needle) {
                        return Err(format!(
                            "{program:?} stdout does not contain {needle:?}: {}",
                            excerpt(&stdout)
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Verifies the text-based checks (the agent answer).
fn verify_text(scenario: &ScenarioDef, text: &str) -> Result<(), String> {
    for check in &scenario.verify {
        if let Verify::TextContains(needle) = check
            && !text.contains(needle.as_str())
        {
            return Err(format!("agent text does not contain {needle:?}"));
        }
    }
    Ok(())
}

/// The run mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Mock,
    Live,
}

/// Per-scenario aggregate result.
struct ScenarioResult {
    name: &'static str,
    runs: u32,
    successes: u32,
    tokens_in: u64,
    tokens_out: u64,
    turns: u64,
}

/// Parsed CLI options for `xtask ab corpus`.
struct Opts {
    mode: Mode,
    repetitions: u32,
    model: String,
    max_rpm: u32,
    /// Optional minimum success rate (0..=1). When set and the run falls
    /// below it, the process exits non-zero (CI gate for future A/B).
    min_success: Option<f64>,
    /// Explicitly overwrite the canonical baseline. Without it, the run is a
    /// diagnostic: it goes to `bench/ab-runs/<timestamp>.json` and prints the
    /// gap against the current canonical baseline.
    write_baseline: bool,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut mode = Mode::Mock;
    let mut repetitions = 3u32;
    let mut model = std::env::var("NEXUM_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_owned());
    let mut max_rpm = DEFAULT_MAX_RPM;
    let mut min_success = None;
    let mut write_baseline = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--live" => mode = Mode::Live,
            "--write-baseline" => write_baseline = true,
            "--repetitions" => {
                i += 1;
                repetitions = args
                    .get(i)
                    .ok_or("--repetitions: missing value")?
                    .parse()
                    .map_err(|_| "--repetitions: invalid integer")?;
            }
            "--model" => {
                i += 1;
                model = args.get(i).ok_or("--model: missing value")?.clone();
            }
            "--max-rpm" => {
                i += 1;
                max_rpm = args
                    .get(i)
                    .ok_or("--max-rpm: missing value")?
                    .parse()
                    .map_err(|_| "--max-rpm: invalid integer")?;
            }
            "--min-success" => {
                i += 1;
                min_success = Some(
                    args.get(i)
                        .ok_or("--min-success: missing value")?
                        .parse()
                        .map_err(|_| "--min-success: invalid ratio")?,
                );
            }
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }
    // The mock provider's model name is fixed (`mock`): an ambient
    // `NEXUM_MODEL` must not leak into the mock baseline.
    if mode == Mode::Mock {
        model = "mock".to_owned();
    }
    Ok(Opts {
        mode,
        repetitions,
        model,
        max_rpm,
        min_success,
        write_baseline,
    })
}

/// Entry point for `xtask ab corpus`.
pub fn run(args: &[String]) -> ExitCode {
    let opts = match parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("ab corpus: {e}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let scenarios = corpus();
    let scenario_count = scenarios.len();
    let work_root = std::env::temp_dir().join(format!(
        "nexum-ab-corpus-{}-{}",
        std::process::id(),
        if opts.mode == Mode::Live {
            "live"
        } else {
            "mock"
        }
    ));
    let _ = std::fs::create_dir_all(&work_root);

    // Live mode builds one retrying, rate-limited provider reused across runs;
    // mock builds a fresh scripted provider per run (a script is consumed by a
    // single turn). The concrete retry handle is retained so the run can read
    // the real provider error (status + truncated body) for diagnostics.
    let limiter = Arc::new(RateLimiter::new(opts.max_rpm));
    let mut retrying_handle: Option<Arc<RetryingProvider>> = None;
    let live_provider: Arc<dyn nexum_core::ModelProvider> = match opts.mode {
        Mode::Mock => Arc::new(MockProvider::new(vec![])),
        Mode::Live => match OpenAiProvider::from_env(&opts.model) {
            Ok(p) => {
                let retrying =
                    RetryingProvider::new(Arc::new(p), Arc::clone(&limiter), MAX_ATTEMPTS);
                let retrying = Arc::new(retrying);
                retrying_handle = Some(Arc::clone(&retrying));
                retrying as Arc<dyn nexum_core::ModelProvider>
            }
            Err(e) => {
                eprintln!("ab corpus live: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    // Point 1: verify the configuration and reach the provider BEFORE running
    // any scenario. A misconfigured endpoint/key must fail here, loudly, with
    // the exact error (status/body), never silently degrade into 0/30.
    if opts.mode == Mode::Live {
        eprintln!(
            "ab corpus live: model={} base_url={} max_rpm={} key={}",
            opts.model,
            std::env::var("NEXUM_OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1 (default)".to_owned()),
            opts.max_rpm,
            if std::env::var("NEXUM_OPENAI_API_KEY").is_ok()
                || std::env::var("OPENAI_API_KEY").is_ok()
            {
                "present"
            } else {
                "missing"
            },
        );
        if let Err(e) = runtime.block_on(probe_provider(&live_provider)) {
            eprintln!("ab corpus live: provider probe failed: {e}");
            return ExitCode::FAILURE;
        }
        eprintln!("ab corpus live: provider probe OK");
    }

    let mut results: Vec<ScenarioResult> = Vec::new();
    let mut provider_failures = 0u64;
    let mut consecutive_provider_failures = 0u32;
    'outer: for scenario in &scenarios {
        let mut successes = 0u32;
        let mut tokens_in = 0u64;
        let mut tokens_out = 0u64;
        let mut turns = 0u64;
        for rep in 0..opts.repetitions {
            // Mock: a fresh scripted provider per run (the script is consumed).
            let provider = match opts.mode {
                Mode::Mock => Arc::new(MockProvider::new(scenario.mock_script.clone()))
                    as Arc<dyn nexum_core::ModelProvider>,
                Mode::Live => Arc::clone(&live_provider),
            };
            let outcome =
                runtime.block_on(run_scenario(scenario, &work_root, &opts.model, provider));
            let work = work_root.join(scenario.name);
            // Provider failure: the RetryingProvider exhausted its retries and
            // surfaced the real error. In live mode, the diagnostic is read
            // from the provider wrapper (status + truncated body).
            let is_provider_failure =
                outcome.turns == 0 && matches!(outcome.reason, StopReason::Error);
            if is_provider_failure {
                provider_failures += 1;
                consecutive_provider_failures += 1;
            } else {
                consecutive_provider_failures = 0;
            }
            let verify_result = verify(scenario, &work);
            let ok = matches!(outcome.reason, StopReason::EndTurn | StopReason::Verified)
                && verify_result.is_ok()
                && verify_text(scenario, &outcome.text).is_ok();
            if ok {
                successes += 1;
            } else if !ok {
                // Real provider error (status + body) takes precedence over
                // the generic "no model call completed" message (point 3).
                let cause = live_provider_error(&retrying_handle)
                    .or_else(|| outcome.failure.clone())
                    .unwrap_or_else(|| {
                        if let Err(e) = &verify_result {
                            format!("verification failed: {e}")
                        } else if let Err(e) = verify_text(scenario, &outcome.text) {
                            e
                        } else {
                            format!("stop_reason: {}", outcome.reason.as_str())
                        }
                    });
                eprintln!("  FAIL {}:{rep} -> {cause}", scenario.name);
            }
            tokens_in += outcome.usage.tokens_in;
            tokens_out += outcome.usage.tokens_out;
            turns += outcome.turns;

            // Point 4 (fail-fast): 3 consecutive provider failures stop the
            // run immediately.
            if consecutive_provider_failures >= CONSECUTIVE_FAIL_FAST {
                eprintln!(
                    "ab corpus: fail-fast after {consecutive_provider_failures} consecutive provider failures; aborting"
                );
                break 'outer;
            }
        }
        results.push(ScenarioResult {
            name: scenario.name,
            runs: opts.repetitions,
            successes,
            tokens_in,
            tokens_out,
            turns,
        });
    }

    let _ = std::fs::remove_dir_all(&work_root);

    let total_runs = scenarios.len() as u64 * u64::from(opts.repetitions);
    let total_successes: u32 = results.iter().map(|r| r.successes).sum();
    let total_tokens_in: u64 = results.iter().map(|r| r.tokens_in).sum();
    let total_tokens_out: u64 = results.iter().map(|r| r.tokens_out).sum();
    let total_turns: u64 = results.iter().map(|r| r.turns).sum();

    println!(
        "ab corpus: mode={} model={} repetitions={}",
        match opts.mode {
            Mode::Mock => "mock",
            Mode::Live => "live",
        },
        opts.model,
        opts.repetitions
    );
    for r in &results {
        println!(
            "  {:<18} success={}/{} tokens_in={} tokens_out={} turns={}",
            r.name, r.successes, r.runs, r.tokens_in, r.tokens_out, r.turns
        );
    }
    println!(
        "aggregate: success_rate={:.3} ({}/{}) tokens_in={} tokens_out={} turns={}",
        total_successes as f64 / total_runs as f64,
        total_successes,
        total_runs,
        total_tokens_in,
        total_tokens_out,
        total_turns
    );

    // Point 5: never write a baseline when the model was never reached
    // (turns == 0) or when ANY attempt failed at the provider (a provider
    // error makes the measurement untrustworthy). Verification failures are
    // accepted and recorded.
    if !should_write_baseline(provider_failures, total_runs, total_turns) {
        eprintln!(
            "ab corpus: refusing to write a baseline (turns=0 or {provider_failures} provider failure(s)); aborting"
        );
        return ExitCode::FAILURE;
    }

    let full_run = is_full_corpus_run(results.len(), scenario_count);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    let totals = Totals {
        runs: total_runs as u32,
        successes: total_successes,
        tokens_in: total_tokens_in,
        tokens_out: total_tokens_out,
        turns: total_turns,
    };

    // The canonical baseline is written only on an explicit `--write-baseline`
    // of a full, provider-clean run. A partial run requested with
    // `--write-baseline` is refused; otherwise the run is a diagnostic under
    // `bench/ab-runs/` that reports its gap against the canonical baseline.
    let (out_path, wrote_canonical) = match write_outcome(
        opts.write_baseline,
        full_run,
        provider_failures,
    ) {
        WriteOutcome::Canonical => (
            root.join("bench").join(canonical_baseline_name(opts.mode)),
            true,
        ),
        WriteOutcome::Refused(why) => {
            eprintln!("ab corpus: refusing to write the canonical baseline ({why})");
            return ExitCode::FAILURE;
        }
        WriteOutcome::Diagnostic => {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let dir = root.join("bench").join("ab-runs");
            std::fs::create_dir_all(&dir).expect("create bench/ab-runs");
            eprintln!(
                "ab corpus: diagnostic run (no --write-baseline); result saved under bench/ab-runs/ (canonical baseline untouched)"
            );
            (
                dir.join(format!(
                    "ab-run-{}-{stamp}.json",
                    match opts.mode {
                        Mode::Mock => "mock",
                        Mode::Live => "live",
                    }
                )),
                false,
            )
        }
    };

    write_baseline(&opts, &results, &totals, &out_path);

    if !wrote_canonical {
        if let Some(baseline) = load_canonical_baseline(root, opts.mode)
            && let Some(report) = gap_report(&results, &totals, &baseline)
        {
            println!("{report}");
        } else {
            eprintln!(
                "ab corpus: no canonical baseline to compare against (bench/{} missing)",
                canonical_baseline_name(opts.mode)
            );
        }
    }

    final_exit_code(
        provider_failures,
        true,
        total_successes as f64 / total_runs as f64,
        opts.min_success,
    )
}

/// Aggregate totals of a run (the "aggregate" block of the baseline).
struct Totals {
    runs: u32,
    successes: u32,
    tokens_in: u64,
    tokens_out: u64,
    turns: u64,
}

/// Writes the baseline JSON to an explicit `path` (canonical for a full run,
/// `bench/ab-runs/<timestamp>.json` for a partial run).
fn write_baseline(opts: &Opts, results: &[ScenarioResult], totals: &Totals, path: &Path) {
    let scenarios: Vec<Value> = results
        .iter()
        .map(|r| {
            json!({
                "name": r.name,
                "runs": r.runs,
                "successes": r.successes,
                "success_rate": r.successes as f64 / r.runs as f64,
                "tokens_in": r.tokens_in,
                "tokens_out": r.tokens_out,
                "turns": r.turns,
            })
        })
        .collect();
    // `max_rpm` is only meaningful in live mode (mock is instantaneous).
    let mut report = json!({
        "kind": "ab-baseline",
        "mode": match opts.mode { Mode::Mock => "mock", Mode::Live => "live" },
        "model": opts.model,
        "repetitions": opts.repetitions,
        "generated_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        "aggregate": {
            "success_rate": totals.successes as f64 / totals.runs as f64,
            "successes": totals.successes,
            "runs": totals.runs,
            "tokens_in": totals.tokens_in,
            "tokens_out": totals.tokens_out,
            "turns": totals.turns,
        },
        "scenarios": scenarios,
    });
    if opts.mode == Mode::Live {
        report["max_rpm"] = json!(opts.max_rpm);
    }
    std::fs::write(
        path,
        serde_json::to_string_pretty(&report).expect("serialize baseline"),
    )
    .expect("write baseline");
    eprintln!("ab corpus: baseline written to {}", path.display());
}

/// Loads the canonical baseline JSON for a mode, if present and parseable.
fn load_canonical_baseline(root: &Path, mode: Mode) -> Option<Value> {
    let path = root.join("bench").join(canonical_baseline_name(mode));
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Formats a `metric` delta as `+x.xx` / `-x.xx` (or `n/a` without a
/// baseline).
fn fmt_delta(current: f64, baseline: Option<f64>) -> String {
    match baseline {
        Some(b) => format!("{:+0.2}", current - b),
        None => "n/a".to_owned(),
    }
}

/// Builds the per-scenario + aggregate gap report against the canonical
/// baseline. Returns `None` when there is no baseline to compare against.
fn gap_report(results: &[ScenarioResult], totals: &Totals, baseline: &Value) -> Option<String> {
    let base_scenarios = baseline.get("scenarios")?.as_array()?;
    let base_agg = baseline.get("aggregate")?;
    let mut out = String::from("  gap vs canonical baseline (Δ = run − baseline):\n");
    for r in results {
        let base = base_scenarios
            .iter()
            .find(|s| s.get("name").and_then(Value::as_str) == Some(r.name));
        let base_rate = base
            .and_then(|s| s.get("success_rate"))
            .and_then(Value::as_f64);
        let rate = r.successes as f64 / r.runs as f64;
        out.push_str(&format!(
            "    {:<18} success_rate Δ{} (run {:.3}, base {})\n",
            r.name,
            fmt_delta(rate, base_rate),
            rate,
            base_rate.map_or("n/a".to_owned(), |b| format!("{b:.3}")),
        ));
    }
    let agg_rate = totals.successes as f64 / totals.runs as f64;
    let base_agg_rate = base_agg.get("success_rate").and_then(Value::as_f64);
    let base_in = base_agg.get("tokens_in").and_then(Value::as_u64);
    let base_out = base_agg.get("tokens_out").and_then(Value::as_u64);
    let base_turns = base_agg.get("turns").and_then(Value::as_u64);
    out.push_str(&format!(
        "    aggregate         success_rate Δ{} (run {agg_rate:.3}) tokens_in Δ{} tokens_out Δ{} turns Δ{}\n",
        fmt_delta(agg_rate, base_agg_rate),
        fmt_delta(totals.tokens_in as f64, base_in.map(|v| v as f64)),
        fmt_delta(totals.tokens_out as f64, base_out.map(|v| v as f64)),
        fmt_delta(totals.turns as f64, base_turns.map(|v| v as f64)),
    ));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Point 5: a single provider failure (however small) refuses the baseline
    /// write; a clean run allows it; turns == 0 always refuses. Verification
    /// failures alone (no provider failure) are accepted.
    #[test]
    fn baseline_refused_on_provider_failure() {
        // A single provider failure: refuse.
        assert!(!should_write_baseline(1, 30, 30));
        // All attempts failed at the provider: refuse.
        assert!(!should_write_baseline(30, 30, 0));
        // No model call completed (turns == 0): refuse.
        assert!(!should_write_baseline(0, 30, 0));
        // A clean run: allow.
        assert!(should_write_baseline(0, 30, 30));
        // Verification failures only (no provider failure): allow.
        assert!(should_write_baseline(0, 30, 25));
        // Empty run: refuse.
        assert!(!should_write_baseline(0, 0, 0));
    }

    /// The excerpt helper stays bounded and never mangles short text.
    #[test]
    fn excerpt_is_bounded() {
        let short = "small";
        assert_eq!(excerpt(short), short);
        let long = "x".repeat(500);
        let out = excerpt(&long);
        assert!(out.chars().count() <= 240 + 1, "excerpt bounded: {out}");
        assert!(out.ends_with('…'));
    }

    /// A full-corpus run is the only one allowed to overwrite the canonical
    /// baseline; any subset (fewer scenarios than the corpus) is partial and
    /// must be redirected to `bench/ab-runs/`.
    #[test]
    fn full_corpus_run_detection() {
        // All 10 scenarios completed: full.
        assert!(is_full_corpus_run(10, 10));
        // A filtered subset (e.g. 2 of 10 scenarios): partial.
        assert!(!is_full_corpus_run(2, 10));
        // Zero scenarios: partial.
        assert!(!is_full_corpus_run(0, 10));
        // Single scenario corpus: full when completed.
        assert!(is_full_corpus_run(1, 1));
    }

    /// `--write-baseline` writes the canonical only for a full, provider-clean
    /// run. A partial run with the flag is refused; a run without the flag is
    /// always a diagnostic (never clobbers the canonical).
    #[test]
    fn write_outcome_rules() {
        // Full + clean + explicit → canonical.
        assert!(matches!(
            write_outcome(true, true, 0),
            WriteOutcome::Canonical
        ));
        // Full + provider error + explicit → refused.
        assert!(matches!(
            write_outcome(true, true, 1),
            WriteOutcome::Refused(_)
        ));
        // Partial + explicit → refused.
        assert!(matches!(
            write_outcome(true, false, 0),
            WriteOutcome::Refused(_)
        ));
        // No flag, whatever the shape → diagnostic.
        assert!(matches!(
            write_outcome(false, true, 0),
            WriteOutcome::Diagnostic
        ));
        assert!(matches!(
            write_outcome(false, false, 0),
            WriteOutcome::Diagnostic
        ));
        assert!(matches!(
            write_outcome(false, true, 2),
            WriteOutcome::Diagnostic
        ));
    }

    /// The gap report surfaces a per-scenario and aggregate delta against a
    /// canonical baseline, and is `None` without a `scenarios` array.
    #[test]
    fn gap_report_renders_deltas() {
        let results = vec![ScenarioResult {
            name: "fix_bug",
            runs: 3,
            successes: 3,
            tokens_in: 100,
            tokens_out: 50,
            turns: 4,
        }];
        let totals = Totals {
            runs: 3,
            successes: 3,
            tokens_in: 100,
            tokens_out: 50,
            turns: 4,
        };
        let baseline = json!({
            "scenarios": [
                { "name": "fix_bug", "success_rate": 0.66, "tokens_in": 90, "tokens_out": 60, "turns": 5 }
            ],
            "aggregate": {
                "success_rate": 0.66,
                "tokens_in": 90,
                "tokens_out": 60,
                "turns": 5,
            }
        });
        let report = gap_report(&results, &totals, &baseline).expect("report");
        assert!(report.contains("fix_bug"), "per-scenario line: {report}");
        assert!(report.contains("aggregate"), "aggregate line: {report}");
        // +0.34 on the rate (1.0 vs 0.66).
        assert!(report.contains("+0.34"), "rate delta: {report}");
        // Missing scenarios array → None.
        assert!(gap_report(&results, &totals, &json!({})).is_none());
    }

    /// Verification failures alone (no provider error) exit 0: a success rate
    /// is a measurement, not a panic. Provider errors or a refused baseline
    /// exit 1. `--min-success` turns a below-threshold rate into a failure.
    #[test]
    fn exit_code_reflects_measurement_not_quality() {
        // Baseline written, no provider error, below 100%: success.
        assert_eq!(final_exit_code(0, true, 0.83, None), ExitCode::SUCCESS);
        // Perfect run: success.
        assert_eq!(final_exit_code(0, true, 1.0, None), ExitCode::SUCCESS);
        // Provider error: failure even with a written baseline.
        assert_eq!(final_exit_code(1, true, 1.0, None), ExitCode::FAILURE);
        // Refused baseline (not written): failure.
        assert_eq!(final_exit_code(0, false, 1.0, None), ExitCode::FAILURE);
        // `--min-success 0.9` with 0.83: failure (CI gate).
        assert_eq!(final_exit_code(0, true, 0.83, Some(0.9)), ExitCode::FAILURE);
        // `--min-success 0.8` with 0.83: success.
        assert_eq!(final_exit_code(0, true, 0.83, Some(0.8)), ExitCode::SUCCESS);
    }
}
