//! Bench gate (NX-077) — Performance V1 mission.
//!
//! `cargo run --release -p xtask -- bench [--update] [--smoke] [--list]`
//!
//! Exit codes:
//! - `0` = pass (or explicit, reported skip);
//! - `1` = regression detected, scenario failure, incomplete baseline
//!   (scenario without a reference in the current environment), or required
//!   baseline missing (`NEXUM_BENCH_REQUIRE_BASELINE=1` in CI);
//! - `2` = configuration error (invalid baseline, `--update` in CI or
//!   combined with `--smoke`, 0 scenarios).
//!
//! The gate never passes silently: without a baseline for the current
//! environment, measurement is performed, the report is written and an
//! explicit message is displayed (loud skip, never a silent green).
//! The `target/bench/report.json` report is written on every run.
//!
//! `--update` is the only baseline write path: refused in CI,
//! incompatible with `--smoke`, and refuses to overwrite an invalid or
//! non-migratable baseline (no silent reset). The other environments of the
//! existing baseline are preserved.

mod baseline;
mod envinfo;
mod gate;
mod measure;
mod report;
mod scenarios;
mod stats;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use baseline::{Baseline, BenchEntry, EnvBaseline, LoadError};
use envinfo::EnvInfo;
use gate::{BenchClass, DEFAULT_THRESHOLDS, Verdict};
use report::ScenarioReport;
use serde_json::json;

/// Warmup (discarded iterations) for in-process scenarios.
const WARMUP_IN_PROCESS: u32 = 3;
/// Warmup for process/pty scenarios (dominant cost: OS/process).
const WARMUP_OTHER: u32 = 1;
/// Measured iterations for in-process scenarios.
const ITERS_IN_PROCESS: u32 = 21;
/// Measured iterations for process/pty scenarios.
const ITERS_OTHER: u32 = 11;
/// Number of runs aggregated by `--update` (pooled samples).
const UPDATE_RUNS: u32 = 3;

fn protocol_for(class: BenchClass) -> (u32, u32) {
    match class {
        BenchClass::InProcess => (WARMUP_IN_PROCESS, ITERS_IN_PROCESS),
        BenchClass::Process | BenchClass::Pty => (WARMUP_OTHER, ITERS_OTHER),
    }
}

fn protocol_json() -> serde_json::Value {
    json!({
        "warmup": {
            "in_process": WARMUP_IN_PROCESS,
            "process": WARMUP_OTHER,
            "pty": WARMUP_OTHER,
        },
        "iterations": {
            "in_process": ITERS_IN_PROCESS,
            "process": ITERS_OTHER,
            "pty": ITERS_OTHER,
        },
        "runs": UPDATE_RUNS,
        "stat": "median (samples pooled across reference runs)",
        "percentiles": "nearest-rank",
        "thresholds": {
            "in_process": DEFAULT_THRESHOLDS.in_process,
            "process": DEFAULT_THRESHOLDS.process,
            "pty": DEFAULT_THRESHOLDS.pty,
            "overrides": gate::SCENARIO_THRESHOLD_OVERRIDES
                .iter()
                .map(|(name, threshold)| ((*name).to_owned(), *threshold))
                .collect::<BTreeMap<_, _>>(),
        },
    })
}

/// Workspace root (parent of this crate's directory).
fn workspace_root() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
}

/// Effective `target` directory (respects `CARGO_TARGET_DIR`).
fn target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"))
}

/// Prebuilt `nexum` binary (`process` scenarios).
fn find_nexum_bin(root: &Path, profile: &str) -> Option<PathBuf> {
    let bin = target_dir(root)
        .join(profile)
        .join(format!("nexum{}", std::env::consts::EXE_SUFFIX));
    bin.exists().then_some(bin)
}

fn git_commit(root: &Path) -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(root)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn print_list() {
    println!(
        "bench scenarios — in_process: warmup {WARMUP_IN_PROCESS} + {ITERS_IN_PROCESS} iterations; \
         process/pty: warmup {WARMUP_OTHER} + {ITERS_OTHER} iterations; --update: {UPDATE_RUNS} runs"
    );
    for d in scenarios::SCENARIOS {
        println!(
            "  {:<15} {:<11} smoke={:<5} {}",
            d.name,
            d.class.label(),
            if d.smoke { "yes" } else { "no" },
            d.description
        );
    }
}

/// Cleans the bench temporary directory on function exit (including errors).
struct TempCleanup(PathBuf);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let update = args.iter().any(|a| a == "--update");
    let smoke = args.iter().any(|a| a == "--smoke");
    let list = args.iter().any(|a| a == "--list");

    let Some(root) = workspace_root() else {
        eprintln!("error: workspace root not found");
        return ExitCode::from(2);
    };
    let env = EnvInfo::detect();
    let is_ci = std::env::var("CI").is_ok();
    let require = std::env::var("NEXUM_BENCH_REQUIRE_BASELINE").is_ok_and(|v| v == "1");

    if list {
        print_list();
        return ExitCode::SUCCESS;
    }
    if update && is_ci {
        eprintln!("error: --update is refused in CI (the gate never rewrites the baseline)");
        return ExitCode::from(2);
    }
    if update && smoke {
        eprintln!(
            "error: --update is incompatible with --smoke (a partial baseline would overwrite the reference)"
        );
        return ExitCode::from(2);
    }

    let defs: Vec<scenarios::ScenarioDef> = scenarios::SCENARIOS
        .iter()
        .filter(|d| !smoke || d.smoke)
        .cloned()
        .collect();
    if defs.is_empty() {
        eprintln!("error: 0 scenarios — empty gate (NX-077)");
        return ExitCode::from(2);
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: tokio runtime: {e}");
            return ExitCode::from(2);
        }
    };
    rt.block_on(run_inner(&root, &env, &defs, update, smoke, is_ci, require))
}

/// A measured scenario (before decision): statistics pooled across runs.
struct BenchResult {
    def: scenarios::ScenarioDef,
    median: f64,
    iqr: Option<f64>,
    min: f64,
    max: f64,
    p95: Option<f64>,
    p99: Option<f64>,
    n: usize,
    outliers: Vec<f64>,
    cpu_pct: Option<f64>,
    rss_start_mb: Option<f64>,
    rss_end_mb: Option<f64>,
    rss_peak_mb: Option<f64>,
    runs: Vec<f64>,
    decision: gate::Decision,
    /// Number of iterations per run (for the baseline).
    iterations: u32,
}

async fn run_inner(
    root: &Path,
    env: &EnvInfo,
    defs: &[scenarios::ScenarioDef],
    update: bool,
    smoke: bool,
    is_ci: bool,
    require: bool,
) -> ExitCode {
    let baseline_path = root.join("bench").join("baseline.json");
    let loaded = baseline::load(&baseline_path);

    let tmp = std::env::temp_dir().join(format!("nexum-bench-{}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&tmp) {
        eprintln!("error: temporary directory {tmp:?}: {e}");
        return ExitCode::from(2);
    }
    let _cleanup = TempCleanup(tmp.clone());
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let nexum_bin = find_nexum_bin(root, profile);
    if nexum_bin.is_none() && defs.iter().any(|d| d.class == BenchClass::Process) {
        eprintln!(
            "note: `nexum` binary missing in {:?} — `process` scenarios will fail \
             (cargo build --release -p nexum-cli)",
            target_dir(root).join(profile)
        );
    }
    let ctx = scenarios::BenchCtx { tmp, nexum_bin };

    let loaded_baseline: Option<Baseline> = match &loaded {
        Ok(b) => Some(b.clone()),
        Err(e) => {
            if update {
                match e {
                    LoadError::Missing | LoadError::LegacyEmpty => None,
                    _ => {
                        eprintln!(
                            "error: {e} — --update refused (an invalid or non-migratable \
                             baseline is never silently reset)"
                        );
                        return ExitCode::from(2);
                    }
                }
            } else {
                match e {
                    LoadError::Missing | LoadError::LegacyEmpty => {
                        eprintln!(
                            "warning: {e} — measurement without decision; create the baseline with `xtask bench --update`"
                        );
                        if is_ci {
                            eprintln!(
                                "error: CI — the committed baseline is required (NX-077); the gate no longer passes itself"
                            );
                            return ExitCode::from(1);
                        }
                        None
                    }
                    LoadError::LegacyNonEmpty | LoadError::Invalid(_) => {
                        eprintln!("error: {e}");
                        return ExitCode::from(2);
                    }
                }
            }
        }
    };

    let env_key = env.key();
    let env_base: Option<&EnvBaseline> = loaded_baseline
        .as_ref()
        .and_then(|b| b.environments.get(&env_key));
    let no_env_baseline = env_base.is_none();
    if no_env_baseline && !update {
        let envs: Vec<String> = loaded_baseline
            .as_ref()
            .map(|b| b.environments.keys().cloned().collect())
            .unwrap_or_default();
        eprintln!(
            "note: no baseline for environment {env_key} (present: {envs:?}) — \
             measurements recorded, no regression decision. To enable the gate on this \
             environment: generate a baseline (`xtask bench --update`) and commit it."
        );
    }

    let thresholds = DEFAULT_THRESHOLDS;
    let runs = if update { UPDATE_RUNS } else { 1 };
    let mode = if smoke { "smoke" } else { "reference" };
    let mut results: Vec<BenchResult> = Vec::new();
    let mut execution_error: Option<String> = None;

    for def in defs {
        let (warmup, iters) = protocol_for(def.class);
        let mut run_medians: Vec<f64> = Vec::new();
        let mut all: Vec<f64> = Vec::new();
        let mut cpu_pct = None;
        let mut rss_start_mb = None;
        let mut rss_end_mb = None;
        let mut rss_peak_mb: Option<f64> = None;
        for _round in 0..runs {
            match scenarios::measure_scenario(&ctx, def.name, warmup, iters).await {
                Ok(m) => {
                    if let Some(med) = m.median_ms() {
                        run_medians.push(med);
                    }
                    all.extend_from_slice(&m.values);
                    cpu_pct = m.cpu_pct;
                    if rss_start_mb.is_none() {
                        rss_start_mb = m.rss_start_mb;
                    }
                    rss_end_mb = m.rss_end_mb;
                    if let Some(p) = m.rss_peak_mb {
                        rss_peak_mb = Some(rss_peak_mb.map_or(p, |cur| cur.max(p)));
                    }
                }
                Err(e) => {
                    execution_error = Some(format!("{}: {e}", def.name));
                    break;
                }
            }
        }
        if all.is_empty() {
            if execution_error.is_none() {
                execution_error = Some(format!("{}: no samples", def.name));
            }
            continue;
        }
        all.sort_by(f64::total_cmp);
        let Some(median) = stats::median(&all) else {
            continue;
        };
        let base = env_base
            .and_then(|e| e.benchmarks.get(def.name))
            .map(|b| (b.median, b.iqr));
        let decision = gate::decide(def.class, def.name, median, base, &thresholds);
        println!(
            "  {:<15} {:<11} {:>10.3} ms (n={})",
            def.name,
            def.class.label(),
            median,
            all.len()
        );
        results.push(BenchResult {
            def: *def,
            median,
            iqr: stats::iqr(&all),
            min: all[0],
            max: all[all.len() - 1],
            p95: stats::percentile(&all, 95.0),
            p99: stats::percentile(&all, 99.0),
            n: all.len(),
            outliers: stats::tukey_outliers(&all),
            cpu_pct,
            rss_start_mb,
            rss_end_mb,
            rss_peak_mb,
            runs: run_medians,
            decision,
            iterations: iters,
        });
    }

    // Scenarios without a reference while a baseline exists for this
    // environment: incomplete coverage (never a silent green).
    let coverage_gaps: Vec<String> = if env_base.is_some() {
        results
            .iter()
            .filter(|r| r.decision.verdict == Verdict::NoBaseline)
            .map(|r| r.def.name.to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let missing_refs: Vec<String> = defs
        .iter()
        .map(|d| d.name)
        .filter(|n| !results.iter().any(|r| r.def.name == *n))
        .map(str::to_owned)
        .collect();

    // Report (written even on error: traceability).
    let reports: Vec<ScenarioReport> = results
        .iter()
        .map(|r| {
            let verdict = match r.decision.verdict {
                Verdict::Pass => "pass",
                Verdict::Regression => "regression",
                Verdict::NoBaseline => "no-baseline",
            };
            ScenarioReport {
                name: r.def.name.to_owned(),
                class: r.def.class.label(),
                description: r.def.description,
                unit: "ms",
                median: r.median,
                p95: r.p95,
                p99: r.p99,
                min: r.min,
                max: r.max,
                iqr: r.iqr,
                n: r.n,
                outliers: r.outliers.clone(),
                cpu_pct: r.cpu_pct,
                rss_start_mb: r.rss_start_mb,
                rss_end_mb: r.rss_end_mb,
                rss_peak_mb: r.rss_peak_mb,
                baseline_median: r.decision.baseline,
                delta_pct: r.decision.delta_pct,
                verdict,
            }
        })
        .collect();
    let regressions: Vec<String> = results
        .iter()
        .filter(|r| r.decision.verdict == Verdict::Regression)
        .map(|r| {
            format!(
                "{}: {:+.1} % (current {:.1} ms / baseline {:.1} ms, threshold ×{})",
                r.def.name,
                r.decision.delta_pct.unwrap_or(0.0),
                r.decision.current,
                r.decision.baseline.unwrap_or(0.0),
                thresholds.for_scenario(r.def.class, r.def.name)
            )
        })
        .collect();
    // `pass` is never true without a reference for the current environment:
    // a measurement without a baseline is an observation, not a validation.
    let summary = json!({
        "pass": regressions.is_empty()
            && coverage_gaps.is_empty()
            && missing_refs.is_empty()
            && execution_error.is_none()
            && !no_env_baseline,
        "regressions": regressions,
        "coverage_gaps": coverage_gaps,
        "missing_scenarios": missing_refs,
        "execution_error": execution_error,
        "no_env_baseline": no_env_baseline,
        "mode": mode,
        "runs": runs,
    });
    let report_path = root.join("target").join("bench").join("report.json");
    if let Err(e) = report::write(
        &report_path,
        env,
        mode,
        &git_commit(root),
        &reports,
        summary,
    ) {
        eprintln!("warning: report not written {report_path:?}: {e}");
    }

    if let Some(e) = execution_error {
        eprintln!("error: scenario execution: {e}");
        eprintln!("       report: {report_path:?}");
        return ExitCode::from(1);
    }
    if !missing_refs.is_empty() {
        eprintln!(
            "error: scenarios not measured: {} — incomplete report, baseline not written",
            missing_refs.join(", ")
        );
        return ExitCode::from(1);
    }

    if update {
        let mut bl = loaded_baseline.unwrap_or(Baseline {
            version: 2,
            generated_at: String::new(),
            git_commit: String::new(),
            protocol: json!({}),
            environments: BTreeMap::new(),
        });
        let mut benchmarks = BTreeMap::new();
        for r in &results {
            benchmarks.insert(
                r.def.name.to_owned(),
                BenchEntry {
                    unit: "ms".to_owned(),
                    median: r.median,
                    iqr: r.iqr.unwrap_or(0.0),
                    min: r.min,
                    max: r.max,
                    iterations: r.iterations,
                    runs: r.runs.clone(),
                },
            );
        }
        bl.protocol = protocol_json();
        bl.upsert_environment(
            env_key.clone(),
            EnvBaseline {
                env: env.to_json(),
                benchmarks,
            },
        );
        bl.generated_at = report::now_utc();
        bl.git_commit = git_commit(root);
        if let Err(e) = baseline::save(&baseline_path, &bl) {
            eprintln!("error: writing baseline {baseline_path:?}: {e}");
            return ExitCode::from(2);
        }
        println!(
            "bench: baseline v2 written {baseline_path:?} (env {env_key}, {} scenarios, \
             preserved environments: {}) — commit after review",
            results.len(),
            bl.environments
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
        return ExitCode::SUCCESS;
    }

    // Final display + exit code.
    if !regressions.is_empty() {
        eprintln!(
            "bench: FAIL — {} regression(s): {}",
            regressions.len(),
            regressions.join(" | ")
        );
        eprintln!("       report: {report_path:?}");
        return ExitCode::from(1);
    }
    if !coverage_gaps.is_empty() {
        eprintln!(
            "bench: FAIL — incomplete baseline for {env_key}: {} scenario(s) without reference: {}",
            coverage_gaps.len(),
            coverage_gaps.join(", ")
        );
        eprintln!("       regenerate the baseline with `xtask bench --update` then commit it");
        return ExitCode::from(1);
    }
    if no_env_baseline {
        println!(
            "bench: NO DECISION (no baseline for {env_key}) — {} scenarios measured, \
             report {report_path:?}",
            results.len()
        );
        if require {
            eprintln!("error: NEXUM_BENCH_REQUIRE_BASELINE=1 but no baseline for {env_key}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    println!(
        "bench: PASS — {} scenario(s), 0 regression, report {report_path:?}",
        results.len()
    );
    ExitCode::SUCCESS
}
