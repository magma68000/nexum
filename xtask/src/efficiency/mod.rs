//! `xtask efficiency` — reproducible agent-efficiency benchmark runner
//! (Performance Engineering V1.2). Complements `xtask bench` V2 without
//! modifying its scenarios, thresholds or baseline.

mod corpus;
mod hash;
mod judge;
mod process;
mod provider;
mod report;
mod runner;
mod schema;
mod selftest;
mod temp;
mod tracing_overhead;
mod validate;
mod workspace;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

use runner::{CampaignOptions, Candidate, RunMode};
use schema::{CorpusManifest, PricingFile};

fn usage() -> ExitCode {
    eprintln!(
        "usage: xtask efficiency <list|pin|validate|plan|run|tracing-overhead|selftest>\n\
         \n\
         run/plan flags:\n\
         \x20 --mode local|real             local deterministic (default) or opt-in real model\n\
         \x20 --all | --pilot | --tasks a,b  task selection (default: pilot tasks)\n\
         \x20 --repetitions N              repetitions per task/campaign (default 1)\n\
         \x20 --campaigns N                campaigns (default 1)\n\
         \x20 --candidates nexum,opencode  candidates (local mode allows nexum only)\n\
         \x20 --model M --pricing FILE --budget-usd X\n\
         \x20 --authorize-paid --sandbox-confirmed  required explicit gates for real mode\n\
         \x20 --output FILE --markdown FILE\n\
         \n\
         local example:\n\
         \x20 cargo run -p xtask -- efficiency validate\n\
         \x20 cargo run -p xtask -- efficiency run --mode local --all --repetitions 3 --campaigns 2"
    );
    ExitCode::FAILURE
}

struct ParsedRun {
    opts: CampaignOptions,
    all: bool,
    pilot: bool,
    explicit_tasks: Vec<String>,
    output: PathBuf,
    markdown: PathBuf,
}

fn parse_pricing(path: &str) -> Result<PricingFile, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("reading pricing {path}: {e}"))?;
    let pricing: PricingFile =
        serde_json::from_str(&raw).map_err(|e| format!("parsing pricing {path}: {e}"))?;
    if pricing.schema_version != 1 {
        return Err(format!(
            "unsupported pricing schema_version {} (expected 1)",
            pricing.schema_version
        ));
    }
    Ok(pricing)
}

fn parse_candidates(value: &str) -> Result<Vec<Candidate>, String> {
    let mut out = Vec::new();
    for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part {
            "nexum" => out.push(Candidate::Nexum),
            "opencode" => out.push(Candidate::Opencode),
            other => return Err(format!("unknown candidate: {other}")),
        }
    }
    if out.is_empty() {
        return Err("--candidates must not be empty".to_owned());
    }
    Ok(out)
}

fn parse_run_flags(args: &[String]) -> Result<ParsedRun, String> {
    let root = corpus::workspace_root()?;
    let mut mode = RunMode::LocalDeterministic;
    let mut all = false;
    let mut pilot = false;
    let mut explicit_tasks: Vec<String> = Vec::new();
    let mut repetitions = 1u32;
    let mut campaigns = 1u32;
    let mut candidates = vec![Candidate::Nexum];
    let mut model: Option<String> = None;
    let mut pricing_path: Option<String> = None;
    let mut budget_usd: Option<f64> = None;
    let mut authorize_paid = false;
    let mut sandbox_confirmed = false;
    let mut max_harness_retries = 1u32;
    let mut opencode_bin = "opencode".to_owned();
    let mut output = root.join("target").join("efficiency").join("result.json");
    let mut markdown = root.join("target").join("efficiency").join("summary.md");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                match args.get(i).map(String::as_str) {
                    Some("local") => mode = RunMode::LocalDeterministic,
                    Some("real") => mode = RunMode::RealModel,
                    Some(other) => return Err(format!("unknown mode: {other}")),
                    None => return Err("--mode: missing value".to_owned()),
                }
            }
            "--all" => all = true,
            "--pilot" => pilot = true,
            "--tasks" => {
                i += 1;
                let value = args.get(i).ok_or("--tasks: missing value")?;
                explicit_tasks.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                );
            }
            "--repetitions" => {
                i += 1;
                repetitions = args
                    .get(i)
                    .ok_or("--repetitions: missing value")?
                    .parse()
                    .map_err(|_| "--repetitions: invalid integer".to_owned())?;
            }
            "--campaigns" => {
                i += 1;
                campaigns = args
                    .get(i)
                    .ok_or("--campaigns: missing value")?
                    .parse()
                    .map_err(|_| "--campaigns: invalid integer".to_owned())?;
            }
            "--candidates" => {
                i += 1;
                let value = args.get(i).ok_or("--candidates: missing value")?;
                candidates = parse_candidates(value)?;
            }
            "--model" => {
                i += 1;
                model = Some(args.get(i).ok_or("--model: missing value")?.clone());
            }
            "--pricing" => {
                i += 1;
                pricing_path = Some(args.get(i).ok_or("--pricing: missing value")?.clone());
            }
            "--budget-usd" => {
                i += 1;
                budget_usd = Some(
                    args.get(i)
                        .ok_or("--budget-usd: missing value")?
                        .parse()
                        .map_err(|_| "--budget-usd: invalid number".to_owned())?,
                );
            }
            "--authorize-paid" => authorize_paid = true,
            "--sandbox-confirmed" => sandbox_confirmed = true,
            "--max-harness-retries" => {
                i += 1;
                max_harness_retries = args
                    .get(i)
                    .ok_or("--max-harness-retries: missing value")?
                    .parse()
                    .map_err(|_| "--max-harness-retries: invalid integer".to_owned())?;
            }
            "--opencode-bin" => {
                i += 1;
                opencode_bin = args.get(i).ok_or("--opencode-bin: missing value")?.clone();
            }
            "--output" => {
                i += 1;
                output = PathBuf::from(args.get(i).ok_or("--output: missing value")?);
            }
            "--markdown" => {
                i += 1;
                markdown = PathBuf::from(args.get(i).ok_or("--markdown: missing value")?);
            }
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }
    let pricing = pricing_path.as_deref().map(parse_pricing).transpose()?;
    Ok(ParsedRun {
        opts: CampaignOptions {
            mode,
            tasks: Vec::new(),
            repetitions,
            campaigns,
            candidates,
            model,
            pricing,
            budget_usd,
            authorize_paid,
            sandbox_confirmed,
            max_harness_retries,
            opencode_bin,
        },
        all,
        pilot,
        explicit_tasks,
        output,
        markdown,
    })
}

fn select_tasks(manifest: &CorpusManifest, parsed: &ParsedRun) -> Result<Vec<String>, String> {
    if parsed.all {
        return Ok(manifest.tasks.iter().map(|t| t.id.clone()).collect());
    }
    if parsed.pilot && parsed.explicit_tasks.is_empty() {
        return Ok(manifest
            .tasks
            .iter()
            .filter(|t| t.pilot)
            .map(|t| t.id.clone())
            .collect());
    }
    if parsed.explicit_tasks.is_empty() {
        // Default: pilot corpus (three tasks).
        return Ok(manifest
            .tasks
            .iter()
            .filter(|t| t.pilot)
            .map(|t| t.id.clone())
            .collect());
    }
    let known: BTreeSet<&str> = manifest.tasks.iter().map(|t| t.id.as_str()).collect();
    for id in &parsed.explicit_tasks {
        if !known.contains(id.as_str()) {
            return Err(format!("unknown task id: {id}"));
        }
    }
    if parsed.pilot {
        let mut selected: Vec<String> = manifest
            .tasks
            .iter()
            .filter(|t| t.pilot || parsed.explicit_tasks.contains(&t.id))
            .map(|t| t.id.clone())
            .collect();
        selected.sort();
        selected.dedup();
        return Ok(selected);
    }
    Ok(manifest
        .tasks
        .iter()
        .filter(|t| parsed.explicit_tasks.contains(&t.id))
        .map(|t| t.id.clone())
        .collect())
}

fn print_plan(manifest: &CorpusManifest, parsed: &ParsedRun, tasks: &[String]) {
    let opts = &parsed.opts;
    println!("Nexum efficiency plan (no paid call is made by `plan`):");
    println!(
        "  mode: {}",
        match opts.mode {
            RunMode::LocalDeterministic => "local deterministic (mock replay, zero cost)",
            RunMode::RealModel => "real model (opt-in, paid)",
        }
    );
    if opts.mode == RunMode::LocalDeterministic {
        println!("  provider: mock-replay (no network)");
        println!("  model: mock");
    } else {
        println!(
            "  provider endpoint: {}",
            std::env::var("NEXUM_OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_owned())
        );
        println!("  model: {}", opts.model.as_deref().unwrap_or("<missing>"));
        println!("  model version: not available (provider/model id recorded)");
        println!(
            "  credentials: NEXUM_OPENAI_API_KEY or OPENAI_API_KEY must be set; values are never logged"
        );
        println!(
            "  budget cap: {}",
            opts.budget_usd
                .map(|b| format!("{b:.6} USD (operational cost of all attempts)"))
                .unwrap_or_else(|| "<missing>".to_owned())
        );
        println!(
            "  pricing: {}",
            opts.pricing
                .as_ref()
                .map(|p| format!("{} ({}, {})", p.source, p.effective_date, p.currency))
                .unwrap_or_else(|| "<missing>".to_owned())
        );
        println!(
            "  explicit gates: authorize_paid={} sandbox_confirmed={}",
            opts.authorize_paid, opts.sandbox_confirmed
        );
        println!(
            "  stop conditions: per-run wall timeout / turn / token / duration budgets; stop launching new attempts when cumulative estimated cost reaches the budget cap; one harness-failure retry per cell; no retry for patch_fail or timeout"
        );
    }
    println!(
        "  candidates: {}",
        opts.candidates
            .iter()
            .map(|c| c.label())
            .collect::<Vec<_>>()
            .join(", ")
    );
    println!("  tasks ({}): {}", tasks.len(), tasks.join(", "));
    println!("  repetitions: {}", opts.repetitions);
    println!("  campaigns: {}", opts.campaigns);
    println!(
        "  planned attempts per candidate: {}",
        tasks.len() as u64 * u64::from(opts.repetitions) * u64::from(opts.campaigns)
    );
    println!("  per-task limits:");
    for t in &manifest.tasks {
        if tasks.contains(&t.id) {
            println!(
                "    {} [{}]: wall {} ms, max_turns {}, max_tokens {}, max_duration {} ms, judge_timeout {} ms",
                t.id,
                t.category,
                t.limits.wall_time_ms,
                t.limits.max_turns,
                t.limits.max_tokens,
                t.limits.max_duration_ms,
                t.limits.judge_timeout_ms
            );
        }
    }
    println!(
        "  payload policy: no prompts, responses, file contents or secrets written to reports; relative task IDs and metadata only"
    );
}

fn print_report_summary(report: &schema::ResultReport) {
    for s in &report.aggregate_summaries {
        println!(
            "aggregate {}: tasks={} attempts={} evaluable={} successes={} success_rate={} timeouts={} harness_failures={} false_completions={} median_success_wall_ms={} cost_per_verified_fix={}",
            s.candidate,
            s.tasks,
            s.attempts,
            s.evaluable_attempts,
            s.successes,
            s.success_rate
                .map(|r| format!("{:.1}%", r * 100.0))
                .unwrap_or_else(|| "not defined".to_owned()),
            s.timeouts,
            s.harness_failures,
            s.false_completions,
            s.median_success_wall_ms
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "not available".to_owned()),
            s.cost_per_verified_fix_usd
                .map(|v| format!("{v:.6}"))
                .unwrap_or_else(|| "not available".to_owned()),
        );
    }
    for s in &report.task_summaries {
        println!(
            "task {} {}: attempts={} success={}/{} rate={} timeouts={} harness_failures={} false_completions={} median_success_wall_ms={} median_judge_ms={}",
            s.candidate,
            s.task_id,
            s.attempts,
            s.successes,
            s.evaluable_attempts,
            s.success_rate
                .map(|r| format!("{:.1}%", r * 100.0))
                .unwrap_or_else(|| "not defined".to_owned()),
            s.timeouts,
            s.harness_failures,
            s.false_completions,
            s.median_success_wall_ms
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "not available".to_owned()),
            s.median_judge_ms
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "not available".to_owned()),
        );
    }
}

fn run_selftest() -> ExitCode {
    match selftest::run() {
        Ok(cases) => {
            for case in cases {
                println!("ok: {case}");
            }
            println!("selftest: PASS");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("selftest: FAIL — {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_trace_probe(args: &[String]) -> ExitCode {
    if args.len() < 5 {
        eprintln!("usage: xtask efficiency trace-probe <on|off> <iterations> <warmup> <task_id>");
        return ExitCode::FAILURE;
    }
    let enabled = match args[1].as_str() {
        "on" => true,
        "off" => false,
        other => {
            eprintln!("unknown trace-probe mode: {other}");
            return ExitCode::FAILURE;
        }
    };
    let iterations: u32 = match args[2].parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("invalid iterations");
            return ExitCode::FAILURE;
        }
    };
    let warmup: u32 = match args[3].parse() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("invalid warmup");
            return ExitCode::FAILURE;
        }
    };
    match tracing_overhead::probe(enabled, iterations, warmup, &args[4]) {
        Ok(output) => match serde_json::to_string(&output) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("trace-probe serialization: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("trace-probe: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Entry point for `xtask efficiency ...`.
pub fn run(args: &[String]) -> ExitCode {
    let Some(sub) = args.first() else {
        return usage();
    };
    match sub.as_str() {
        "list" => {
            let (_, manifest) = match corpus::load_manifest() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            for task in &manifest.tasks {
                println!(
                    "{:<24} {:<16} pilot={:<5} base={}  {}",
                    task.id,
                    task.category,
                    task.pilot,
                    if task.base_commit.is_empty() {
                        "<unpinned>"
                    } else {
                        &task.base_commit[..task.base_commit.len().min(12)]
                    },
                    task.title
                );
            }
            ExitCode::SUCCESS
        }
        "pin" => {
            let (root, mut manifest) = match corpus::load_manifest() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            for task in &mut manifest.tasks {
                let base_dir = corpus::resolve(&root, &task.base_dir);
                match workspace::deterministic_base_commit(&base_dir) {
                    Ok(sha) => {
                        task.base_commit = sha.clone();
                        println!("{} -> {}", task.id, sha);
                    }
                    Err(e) => {
                        eprintln!("error pinning {}: {e}", task.id);
                        return ExitCode::FAILURE;
                    }
                }
            }
            if let Err(e) = corpus::save_manifest(&root, &manifest) {
                eprintln!("error: {e}");
                return ExitCode::FAILURE;
            }
            println!("corpus.json updated with pinned base commits");
            ExitCode::SUCCESS
        }
        "validate" => match validate::validate_corpus() {
            Ok(report) => {
                if let Err(e) = validate::write_validation(&report) {
                    eprintln!("warning: {e}");
                }
                for t in &report.tasks {
                    println!(
                        "{} {}: base_commit={} initial={}({}) reference={} mock={}",
                        if t.ok { "PASS" } else { "FAIL" },
                        t.task_id,
                        if t.base_commit_matches {
                            "ok"
                        } else {
                            "MISMATCH"
                        },
                        t.initial_failure_classification,
                        if t.initial_failure_expected_reason {
                            "expected"
                        } else {
                            "unexpected"
                        },
                        t.reference_classification,
                        t.mock_script_parseable
                    );
                }
                println!(
                    "validate: {} ({} tasks)",
                    if report.ok { "PASS" } else { "FAIL" },
                    report.tasks.len()
                );
                if report.ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(e) => {
                eprintln!("validate: FAIL — {e}");
                ExitCode::FAILURE
            }
        },
        "plan" => {
            let (_, manifest) = match corpus::load_manifest() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let mut parsed = match parse_run_flags(&args[1..]) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let tasks = match select_tasks(&manifest, &parsed) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            parsed.opts.tasks = tasks.clone();
            print_plan(&manifest, &parsed, &tasks);
            ExitCode::SUCCESS
        }
        "run" => {
            let (root, manifest) = match corpus::load_manifest() {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let mut parsed = match parse_run_flags(&args[1..]) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let tasks = match select_tasks(&manifest, &parsed) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            parsed.opts.tasks = tasks.clone();
            print_plan(&manifest, &parsed, &tasks);
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    eprintln!("error: runtime: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let report = match rt.block_on(runner::run_campaign(&parsed.opts, &manifest, &root)) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("run: FAIL — {e}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(e) = report::write_reports(&report, &parsed.output, &parsed.markdown) {
                eprintln!("error writing reports: {e}");
                return ExitCode::FAILURE;
            }
            print_report_summary(&report);
            println!(
                "result: {} | summary: {}",
                parsed.output.display(),
                parsed.markdown.display()
            );
            ExitCode::SUCCESS
        }
        "tracing-overhead" => match tracing_overhead::run_overhead() {
            Ok(report) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("tracing-overhead: FAIL — {e}");
                ExitCode::FAILURE
            }
        },
        "trace-probe" => run_trace_probe(args),
        "selftest" => run_selftest(),
        other => {
            eprintln!("unknown efficiency subcommand: {other}");
            usage()
        }
    }
}
