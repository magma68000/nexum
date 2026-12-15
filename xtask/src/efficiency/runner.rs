//! Efficiency campaign runner: local deterministic replay and opt-in real
//! model execution, with fresh workspaces, isolated judge and structured
//! result records.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nexum_core::{
    Budgets, DEFAULT_PCT, EngineError, EngineEvent, FsTool, MockProvider, ModelProvider,
    OpenAiProvider, PermissionAsk, PermissionDecision, PermissionGate, Registry, SYSTEM_PROMPT,
    ShellTool, SqlTool, StopReason, Store, ToolCall, TurnConfig, TurnEngine,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::corpus;
use super::judge::judge_patch;
use super::provider::{RecordingProvider, TraceState, parse_mock_script};
use super::schema::{
    AttemptRecord, CandidateVersion, CostRecord, EnvironmentReport, IsolationRecord, MetricsRecord,
    ModelReport, OutcomeRecord, PricingFile, ResultReport, TaskSpec, TimingRecord, TokenRecord,
    cost_record,
};
use super::temp::TempDir;
use super::workspace::{collect_patch, create_base_repo};

/// Execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    LocalDeterministic,
    RealModel,
}

/// Candidate harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Candidate {
    Nexum,
    Opencode,
}

impl Candidate {
    /// Stable candidate label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Nexum => "nexum",
            Self::Opencode => "opencode",
        }
    }
}

/// Options for a full campaign run.
#[derive(Debug, Clone)]
pub struct CampaignOptions {
    pub mode: RunMode,
    pub tasks: Vec<String>,
    pub repetitions: u32,
    pub campaigns: u32,
    pub candidates: Vec<Candidate>,
    pub model: Option<String>,
    pub pricing: Option<PricingFile>,
    pub budget_usd: Option<f64>,
    pub authorize_paid: bool,
    pub sandbox_confirmed: bool,
    pub max_harness_retries: u32,
    pub opencode_bin: String,
}

/// Per-attempt identity passed to the runners.
pub struct AttemptContext {
    pub attempt_id: String,
    pub campaign: String,
    pub candidate: String,
    pub candidate_version: Option<String>,
    pub attempt_index: u32,
    pub retry_of: Option<String>,
    pub order_index: u32,
}

struct StaticAsk;

impl PermissionAsk for StaticAsk {
    fn ask<'s>(
        &'s self,
        _call: &'s ToolCall,
        _scope: &'s str,
        _target: &'s str,
    ) -> Pin<Box<dyn Future<Output = PermissionDecision> + Send + 's>> {
        Box::pin(async { PermissionDecision::AllowOnce })
    }
}

struct TurnOutcome {
    stop_reason: Option<String>,
    failure_kind: Option<String>,
    timed_out: bool,
}

async fn run_nexum_turn(
    workspace: &Path,
    store_path: &Path,
    provider: Arc<dyn ModelProvider>,
    task: &TaskSpec,
    model: &str,
    state: Arc<Mutex<TraceState>>,
) -> TurnOutcome {
    let store = match Store::open(store_path).await {
        Ok(store) => store,
        Err(_) => {
            return TurnOutcome {
                stop_reason: None,
                failure_kind: Some("store_open_error".to_owned()),
                timed_out: false,
            };
        }
    };
    let cwd_string = workspace.to_string_lossy().into_owned();
    let session_id = "s-efficiency";
    let turn_id = "t-efficiency";
    if store
        .create_session(session_id, &cwd_string, model)
        .await
        .is_err()
    {
        return TurnOutcome {
            stop_reason: None,
            failure_kind: Some("store_session_error".to_owned()),
            timed_out: false,
        };
    }
    let registry = Arc::new(
        Registry::new()
            .register(FsTool::tool())
            .register(ShellTool::tool())
            .register(SqlTool::tool(Arc::new(store.clone()))),
    );
    let gate = Arc::new(PermissionGate::new(store.clone()));
    let engine = TurnEngine::new(provider, registry, gate, store, Arc::new(StaticAsk));
    let cfg = TurnConfig {
        session_id: session_id.to_owned(),
        turn_id: turn_id.to_owned(),
        system_prompt: SYSTEM_PROMPT.to_owned(),
        model: model.to_owned(),
        cwd: workspace.to_path_buf(),
        budgets: Budgets {
            max_turns: task.limits.max_turns,
            max_tokens: task.limits.max_tokens,
            max_duration: Duration::from_millis(task.limits.max_duration_ms),
        },
        user_message: Some(task.prompt.clone()),
        compact_pct: DEFAULT_PCT,
        completion: None,
        lease_owner: None,
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<EngineEvent>();
    let pump_state = Arc::clone(&state);
    let mut pump = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            pump_state.lock().unwrap().record_event(ev);
        }
    });
    state.lock().unwrap().mark_turn_start();
    let cancel = CancellationToken::new();
    let turn = engine.run_turn(&cfg, &cancel, tx);
    let timeout = Duration::from_millis(task.limits.wall_time_ms);
    let result = tokio::time::timeout(timeout, turn).await;
    if result.is_err() {
        cancel.cancel();
    }
    match tokio::time::timeout(Duration::from_millis(500), &mut pump).await {
        Ok(_) => {}
        Err(_) => pump.abort(),
    }
    match result {
        Err(_) => TurnOutcome {
            stop_reason: Some("wall_timeout".to_owned()),
            failure_kind: Some("wall_timeout".to_owned()),
            timed_out: true,
        },
        Ok(Ok(reason)) => {
            let stop = reason.as_str().to_owned();
            let failure_kind = if reason == StopReason::Error {
                Some(
                    if state.lock().unwrap().last_model_error() {
                        "provider_error"
                    } else {
                        "engine_error"
                    }
                    .to_owned(),
                )
            } else {
                None
            };
            TurnOutcome {
                stop_reason: Some(stop),
                failure_kind,
                timed_out: false,
            }
        }
        Ok(Err(err)) => {
            let kind = match err {
                EngineError::Provider(_) => "provider_error",
                EngineError::Store(_) => "store_error",
                EngineError::LeaseLost => "lease_lost",
                EngineError::Other(_) => "engine_error",
            };
            TurnOutcome {
                stop_reason: None,
                failure_kind: Some(kind.to_owned()),
                timed_out: false,
            }
        }
    }
}

fn empty_cost(note: &str) -> CostRecord {
    CostRecord {
        estimated_usd: None,
        billed_usd: None,
        pricing_source: None,
        pricing_date: None,
        note: Some(note.to_owned()),
    }
}

fn metrics_for_nexum(
    state: &TraceState,
    model: &str,
    usage_source: &str,
    pricing: Option<&PricingFile>,
) -> (MetricsRecord, Option<super::schema::NexumTraceRecord>) {
    let started = state.turn_started();
    let (input, output) = if started {
        state.token_totals()
    } else {
        (None, None)
    };
    let tokens = TokenRecord {
        input,
        output,
        cached_input: None,
        source: usage_source.to_owned(),
    };
    let cost = cost_record(&tokens, Some(model), pricing, None);
    let metrics = MetricsRecord {
        turns: started.then_some(1),
        model_calls: started.then(|| state.model_call_count()),
        retries: started.then_some(0),
        tool_calls: started.then(|| state.tool_call_count()),
        tokens,
        cost,
    };
    (metrics, Some(state.nexum_record(false)))
}

fn base_attempt_record(ctx: AttemptContext, task: &TaskSpec) -> AttemptRecord {
    AttemptRecord {
        attempt_id: ctx.attempt_id,
        campaign: ctx.campaign,
        task_id: task.id.clone(),
        task_category: task.category.clone(),
        candidate: ctx.candidate,
        candidate_version: ctx.candidate_version,
        model: None,
        attempt_index: ctx.attempt_index,
        retry_of: ctx.retry_of,
        order_index: ctx.order_index,
        limits: task.limits.clone(),
        outcome: OutcomeRecord {
            claimed_done: "unknown".to_owned(),
            terminal_outcome: "harness_failure".to_owned(),
            false_completion: false,
            stop_reason: None,
            reason: None,
            failure_kind: None,
            judge_status: None,
            changed_files: None,
        },
        timing: TimingRecord {
            agent_ms: 0,
            judge_ms: None,
            wall_ms: 0,
            time_to_first_useful_ms: None,
        },
        metrics: MetricsRecord {
            turns: None,
            model_calls: None,
            retries: None,
            tool_calls: None,
            tokens: TokenRecord {
                input: None,
                output: None,
                cached_input: None,
                source: "not_available".to_owned(),
            },
            cost: empty_cost("not available"),
        },
        nexum: None,
        isolation: IsolationRecord {
            fresh_workspace: false,
            fresh_store: false,
            judge_separate_copy: false,
            permissions_auto_allow: true,
            secrets_logged: false,
        },
    }
}

fn apply_patch_and_judge(
    record: &mut AttemptRecord,
    task: &TaskSpec,
    base_dir: &Path,
    workspace: &Path,
    scratch_repo: &Path,
) {
    let patch = match collect_patch(base_dir, &task.base_commit, workspace, scratch_repo) {
        Ok(patch) => patch,
        Err(e) => {
            let policy = e.contains("symlink");
            record.outcome.terminal_outcome = "patch_fail".to_owned();
            record.outcome.reason = Some(if policy {
                "policy_violation".to_owned()
            } else {
                "patch_collection_error".to_owned()
            });
            record.outcome.failure_kind = (!policy).then_some("patch_collection_error".to_owned());
            record.outcome.judge_status = Some("not_run_patch_collection".to_owned());
            record.outcome.false_completion = policy && record.outcome.claimed_done == "yes";
            return;
        }
    };
    record.outcome.changed_files = Some(patch.changed_paths.len() as u32);
    let judge = judge_patch(
        task,
        base_dir,
        &task.base_commit,
        &patch.patch,
        &patch.changed_paths,
        2,
    );
    let classification = judge.classification.clone();
    record.timing.judge_ms = Some(judge.duration_ms);
    record.outcome.judge_status = Some(classification.clone());
    record.isolation.judge_separate_copy = true;
    if judge.passed {
        record.outcome.terminal_outcome = "patch_pass".to_owned();
        record.outcome.reason = None;
        record.outcome.failure_kind = None;
    } else if matches!(classification.as_str(), "judge_error" | "judge_timeout") {
        record.outcome.terminal_outcome = "harness_failure".to_owned();
        record.outcome.failure_kind = Some(classification.clone());
        record.outcome.reason = Some(classification);
    } else {
        record.outcome.terminal_outcome = "patch_fail".to_owned();
        record.outcome.reason = Some(classification);
        record.outcome.false_completion = record.outcome.claimed_done == "yes";
    }
}

/// Runs one Nexum attempt with a supplied provider.
pub async fn execute_nexum_attempt(
    task: &TaskSpec,
    corpus_root: &Path,
    provider_inner: Arc<dyn ModelProvider>,
    usage_source: &'static str,
    model: &str,
    pricing: Option<&PricingFile>,
    ctx: AttemptContext,
) -> AttemptRecord {
    let started_wall = Instant::now();
    let base_dir = corpus::resolve(corpus_root, &task.base_dir);
    let mut record = base_attempt_record(ctx, task);
    record.model = Some(model.to_owned());
    let Ok(tmp) = TempDir::new("nexum-perf-run") else {
        record.outcome.failure_kind = Some("temp_dir_error".to_owned());
        record.outcome.reason = Some("temp_dir_error".to_owned());
        return record;
    };
    let workspace = tmp.path().join("workspace");
    if let Err(e) = create_base_repo(&base_dir, &task.base_commit, &workspace) {
        record.outcome.failure_kind = Some("workspace_error".to_owned());
        record.outcome.reason = Some(e);
        record.timing.agent_ms = started_wall.elapsed().as_millis() as u64;
        record.timing.wall_ms = record.timing.agent_ms;
        return record;
    }
    record.isolation.fresh_workspace = true;
    let store_dir = tmp.path().join("store");
    if std::fs::create_dir_all(&store_dir).is_err() {
        record.outcome.failure_kind = Some("store_setup_error".to_owned());
        record.outcome.reason = Some("store_setup_error".to_owned());
        record.timing.agent_ms = started_wall.elapsed().as_millis() as u64;
        record.timing.wall_ms = record.timing.agent_ms;
        return record;
    }
    record.isolation.fresh_store = true;
    let store_path = store_dir.join("nexum.db");
    let state = Arc::new(Mutex::new(TraceState::new()));
    let provider = Arc::new(RecordingProvider::new(
        provider_inner,
        Arc::clone(&state),
        SYSTEM_PROMPT.len(),
    ));
    let agent_started = Instant::now();
    let turn = run_nexum_turn(
        &workspace,
        &store_path,
        provider,
        task,
        model,
        Arc::clone(&state),
    )
    .await;
    record.timing.agent_ms = agent_started.elapsed().as_millis() as u64;
    record.outcome.stop_reason = turn.stop_reason.clone();
    {
        let snapshot = state.lock().unwrap();
        let (metrics, nexum) = metrics_for_nexum(&snapshot, model, usage_source, pricing);
        record.metrics = metrics;
        record.nexum = nexum;
    }

    if let Some(kind) = &turn.failure_kind {
        if kind == "wall_timeout" || turn.timed_out {
            record.outcome.claimed_done = "no".to_owned();
            record.outcome.terminal_outcome = "budget_timeout".to_owned();
            record.outcome.reason = Some("wall_timeout".to_owned());
            record.outcome.judge_status = Some("not_run_budget_exhausted".to_owned());
        } else {
            record.outcome.claimed_done = "unknown".to_owned();
            record.outcome.terminal_outcome = "harness_failure".to_owned();
            record.outcome.failure_kind = Some(kind.clone());
            record.outcome.reason = Some(kind.clone());
        }
        record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
        return record;
    }

    let stop = turn.stop_reason.clone().unwrap_or_default();
    if matches!(stop.as_str(), "budget" | "cancelled") {
        record.outcome.claimed_done = "no".to_owned();
        record.outcome.terminal_outcome = "budget_timeout".to_owned();
        record.outcome.reason = Some(stop);
        record.outcome.judge_status = Some("not_run_budget_exhausted".to_owned());
        record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
        return record;
    }
    if stop == "error" {
        record.outcome.claimed_done = "unknown".to_owned();
        record.outcome.terminal_outcome = "harness_failure".to_owned();
        record.outcome.failure_kind = Some("engine_error".to_owned());
        record.outcome.reason = Some("error".to_owned());
        record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
        return record;
    }

    record.outcome.claimed_done = "yes".to_owned();
    let scratch = tmp.path().join("patch_repo");
    apply_patch_and_judge(&mut record, task, &base_dir, &workspace, &scratch);
    record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
    record
}

fn opencode_metrics() -> MetricsRecord {
    MetricsRecord {
        turns: None,
        model_calls: None,
        retries: None,
        tool_calls: None,
        tokens: TokenRecord {
            input: None,
            output: None,
            cached_input: None,
            source: "not_available".to_owned(),
        },
        cost: empty_cost("OpenCode token/cost data not exposed by the adapter"),
    }
}

async fn run_opencode_attempt(
    task: &TaskSpec,
    corpus_root: &Path,
    model: Option<&str>,
    opencode_bin: &str,
    ctx: AttemptContext,
) -> AttemptRecord {
    let started_wall = Instant::now();
    let base_dir = corpus::resolve(corpus_root, &task.base_dir);
    let mut record = base_attempt_record(ctx, task);
    record.model = model.map(str::to_owned);
    let Ok(tmp) = TempDir::new("nexum-perf-opencode") else {
        record.outcome.failure_kind = Some("temp_dir_error".to_owned());
        return record;
    };
    let workspace = tmp.path().join("workspace");
    if let Err(e) = create_base_repo(&base_dir, &task.base_commit, &workspace) {
        record.outcome.failure_kind = Some("workspace_error".to_owned());
        record.outcome.reason = Some(e);
        return record;
    }
    record.isolation.fresh_workspace = true;
    record.isolation.fresh_store = true;
    let Some(model_name) = model else {
        record.outcome.failure_kind = Some("missing_model".to_owned());
        record.outcome.reason = Some("real mode requires --model".to_owned());
        return record;
    };
    let mut cmd = Command::new(opencode_bin);
    cmd.arg("run")
        .arg(&task.prompt)
        .arg("--format")
        .arg("json")
        .arg("--auto")
        .arg("--pure")
        .arg("--dir")
        .arg(&workspace)
        .arg("--model")
        .arg(model_name);
    let output =
        super::process::run_with_timeout(&mut cmd, Duration::from_millis(task.limits.wall_time_ms));
    record.timing.agent_ms = output.duration_ms;
    record.metrics = opencode_metrics();
    if let Some(err) = output.spawn_error {
        record.outcome.claimed_done = "unknown".to_owned();
        record.outcome.terminal_outcome = "harness_failure".to_owned();
        record.outcome.failure_kind = Some("opencode_spawn_error".to_owned());
        record.outcome.reason = Some(err);
        record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
        return record;
    }
    if output.timed_out {
        record.outcome.claimed_done = "no".to_owned();
        record.outcome.terminal_outcome = "budget_timeout".to_owned();
        record.outcome.reason = Some("wall_timeout".to_owned());
        record.outcome.judge_status = Some("not_run_budget_exhausted".to_owned());
        record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
        return record;
    }
    if output.exit_code != Some(0) {
        record.outcome.claimed_done = "unknown".to_owned();
        record.outcome.terminal_outcome = "harness_failure".to_owned();
        record.outcome.failure_kind = Some("opencode_exit_nonzero".to_owned());
        record.outcome.reason = Some(format!("exit_code={:?}", output.exit_code));
        record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
        return record;
    }
    record.outcome.claimed_done = "yes".to_owned();
    let scratch = tmp.path().join("patch_repo");
    apply_patch_and_judge(&mut record, task, &base_dir, &workspace, &scratch);
    record.timing.wall_ms = started_wall.elapsed().as_millis() as u64;
    record
}

fn git_commit_short(root: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn rustc_version() -> Option<String> {
    let out = Command::new("rustc").arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn environment_report() -> EnvironmentReport {
    let os = std::env::consts::OS.to_owned();
    let arch = std::env::consts::ARCH.to_owned();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    EnvironmentReport {
        platform_tested: format!("{os}-{arch}-{profile}"),
        os,
        arch,
        rustc: rustc_version(),
        profile: profile.to_owned(),
    }
}

fn probe_opencode(bin: &str) -> CandidateVersion {
    let mut cmd = Command::new(bin);
    cmd.arg("--version");
    let out = super::process::run_with_timeout(&mut cmd, Duration::from_secs(5));
    if out.spawn_error.is_none() && out.exit_code == Some(0) {
        CandidateVersion {
            candidate: "opencode".to_owned(),
            version: Some(out.stdout_lossy().trim().to_owned()),
            available: true,
            details: None,
        }
    } else {
        CandidateVersion {
            candidate: "opencode".to_owned(),
            version: None,
            available: false,
            details: out
                .spawn_error
                .or_else(|| Some(format!("exit_code={:?}", out.exit_code))),
        }
    }
}

/// Runs a campaign and returns the populated report (summaries finalized).
pub async fn run_campaign(
    opts: &CampaignOptions,
    manifest: &super::schema::CorpusManifest,
    corpus_root: &Path,
) -> Result<ResultReport, String> {
    if opts.mode == RunMode::RealModel {
        if !opts.authorize_paid {
            return Err(
                "real model mode requires explicit --authorize-paid authorization".to_owned(),
            );
        }
        if !opts.sandbox_confirmed {
            return Err(
                "real model mode requires --sandbox-confirmed (disposable container/VM with \
                 scrubbed environment)"
                    .to_owned(),
            );
        }
        let Some(budget) = opts.budget_usd else {
            return Err("real model mode requires --budget-usd <positive cap>".to_owned());
        };
        if !(budget > 0.0 && budget.is_finite()) {
            return Err("--budget-usd must be a positive finite number".to_owned());
        }
        let Some(model) = opts.model.as_deref() else {
            return Err("real model mode requires --model".to_owned());
        };
        let Some(pricing) = opts.pricing.as_ref() else {
            return Err(
                "real model mode requires --pricing <file> (tariff source + date)".to_owned(),
            );
        };
        if !pricing.models.contains_key(model) {
            return Err(format!(
                "pricing file has no entry for model {model}; cost cap cannot be enforced"
            ));
        }
    }
    if opts.mode == RunMode::LocalDeterministic && opts.candidates.contains(&Candidate::Opencode) {
        return Err(
            "OpenCode is an external real-model candidate and is never simulated in local mode"
                .to_owned(),
        );
    }
    let selected: Vec<&TaskSpec> = opts
        .tasks
        .iter()
        .map(|id| {
            manifest
                .tasks
                .iter()
                .find(|t| &t.id == id)
                .ok_or_else(|| format!("unknown task id: {id}"))
        })
        .collect::<Result<Vec<_>, String>>()?;
    if selected.is_empty() {
        return Err("no tasks selected".to_owned());
    }
    if opts.repetitions == 0 || opts.campaigns == 0 {
        return Err("repetitions and campaigns must be >= 1".to_owned());
    }
    let workspace_root = corpus::workspace_root()?;
    let nexum_version = git_commit_short(&workspace_root)
        .map(|sha| format!("{sha}-xtask-in-process"))
        .or_else(|| Some("unknown".to_owned()));
    let mut candidate_versions = Vec::new();
    for candidate in &opts.candidates {
        match candidate {
            Candidate::Nexum => candidate_versions.push(CandidateVersion {
                candidate: "nexum".to_owned(),
                version: nexum_version.clone(),
                available: true,
                details: Some("in-process TurnEngine with public recording provider".to_owned()),
            }),
            Candidate::Opencode => {
                if opts.mode == RunMode::RealModel {
                    candidate_versions.push(probe_opencode(&opts.opencode_bin));
                }
            }
        }
    }
    let opencode_available = candidate_versions
        .iter()
        .find(|c| c.candidate == "opencode")
        .map(|c| c.available)
        .unwrap_or(false);
    let mut notes = Vec::new();
    if opts.candidates.contains(&Candidate::Opencode)
        && opts.mode == RunMode::RealModel
        && !opencode_available
    {
        notes.push(
            "opencode unavailable: no results simulated; Nexum campaign continues".to_owned(),
        );
    }
    let model_name = opts.model.clone().unwrap_or_else(|| "mock".to_owned());
    let model_report = Some(match opts.mode {
        RunMode::LocalDeterministic => ModelReport {
            provider: "mock-replay".to_owned(),
            model: "mock".to_owned(),
            model_version: None,
            endpoint: None,
            pricing_source: None,
            pricing_date: None,
        },
        RunMode::RealModel => ModelReport {
            provider: std::env::var("NEXUM_OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_owned()),
            model: model_name.clone(),
            model_version: None,
            endpoint: std::env::var("NEXUM_OPENAI_BASE_URL").ok(),
            pricing_source: opts.pricing.as_ref().map(|p| p.source.clone()),
            pricing_date: opts.pricing.as_ref().map(|p| p.effective_date.clone()),
        },
    });
    let pricing_summary = opts
        .pricing
        .as_ref()
        .map(|p| super::schema::PricingSummary {
            source: p.source.clone(),
            effective_date: p.effective_date.clone(),
            currency: p.currency.clone(),
            models: p.models.keys().cloned().collect(),
        });
    let mut attempts = Vec::new();
    let mut order_index = 0u32;
    let mut spent_usd = 0.0f64;
    let mut budget_stop = false;
    let campaign_labels: Vec<String> = (1..=opts.campaigns)
        .map(|c| format!("campaign-{c}"))
        .collect();
    for campaign_idx in 0..opts.campaigns {
        if budget_stop {
            break;
        }
        let campaign = &campaign_labels[campaign_idx as usize];
        let mut task_order: Vec<&TaskSpec> = selected.clone();
        if campaign_idx % 2 == 1 {
            task_order.reverse();
        }
        for task in &task_order {
            if budget_stop {
                break;
            }
            for rep in 0..opts.repetitions {
                if budget_stop {
                    break;
                }
                let pair_index = campaign_idx
                    .saturating_mul(opts.repetitions)
                    .saturating_add(rep);
                let mut ordered = opts.candidates.clone();
                if ordered.len() > 1 && pair_index % 2 == 1 {
                    ordered.reverse();
                }
                for candidate in ordered {
                    if budget_stop {
                        break;
                    }
                    if candidate == Candidate::Opencode && !opencode_available {
                        continue;
                    }
                    let mut attempt_idx = 0u32;
                    let mut retry_of: Option<String> = None;
                    loop {
                        if opts.mode == RunMode::RealModel {
                            let cap = opts.budget_usd.unwrap_or(0.0);
                            if spent_usd >= cap {
                                budget_stop = true;
                                notes.push(format!(
                                    "budget cap reached ({spent_usd:.6} >= {cap:.6} USD); remaining attempts not launched"
                                ));
                                break;
                            }
                        }
                        let attempt_id = format!(
                            "{campaign}-{}-{}-{}-a{}",
                            task.id,
                            candidate.label(),
                            rep,
                            attempt_idx
                        );
                        let ctx = AttemptContext {
                            attempt_id: attempt_id.clone(),
                            campaign: campaign.clone(),
                            candidate: candidate.label().to_owned(),
                            candidate_version: match candidate {
                                Candidate::Nexum => nexum_version.clone(),
                                Candidate::Opencode => candidate_versions
                                    .iter()
                                    .find(|c| c.candidate == "opencode")
                                    .and_then(|c| c.version.clone()),
                            },
                            attempt_index: attempt_idx,
                            retry_of: retry_of.clone(),
                            order_index,
                        };
                        order_index += 1;
                        let record = match (opts.mode, candidate) {
                            (RunMode::LocalDeterministic, Candidate::Nexum) => {
                                let mock_path = corpus::resolve(corpus_root, &task.mock_script);
                                let steps = match parse_mock_script(&mock_path) {
                                    Ok(steps) => steps,
                                    Err(e) => {
                                        let mut rec = base_attempt_record(ctx, task);
                                        rec.model = Some("mock".to_owned());
                                        rec.outcome.terminal_outcome = "harness_failure".to_owned();
                                        rec.outcome.failure_kind =
                                            Some("mock_script_error".to_owned());
                                        rec.outcome.reason = Some(e);
                                        attempts.push(rec);
                                        break;
                                    }
                                };
                                let provider: Arc<dyn ModelProvider> =
                                    Arc::new(MockProvider::with_call_id_seed(steps, 0xEFF1));
                                execute_nexum_attempt(
                                    task,
                                    corpus_root,
                                    provider,
                                    "mock_synthetic",
                                    "mock",
                                    opts.pricing.as_ref(),
                                    ctx,
                                )
                                .await
                            }
                            (RunMode::RealModel, Candidate::Nexum) => {
                                let model = opts.model.clone().unwrap_or_default();
                                let provider = match OpenAiProvider::from_env(&model) {
                                    Ok(p) => Arc::new(p) as Arc<dyn ModelProvider>,
                                    Err(e) => {
                                        let mut rec = base_attempt_record(ctx, task);
                                        rec.model = Some(model.clone());
                                        rec.outcome.terminal_outcome = "harness_failure".to_owned();
                                        rec.outcome.failure_kind =
                                            Some("provider_config".to_owned());
                                        rec.outcome.reason = Some(e.to_string());
                                        attempts.push(rec);
                                        break;
                                    }
                                };
                                execute_nexum_attempt(
                                    task,
                                    corpus_root,
                                    provider,
                                    "provider",
                                    &model,
                                    opts.pricing.as_ref(),
                                    ctx,
                                )
                                .await
                            }
                            (RunMode::RealModel, Candidate::Opencode) => {
                                run_opencode_attempt(
                                    task,
                                    corpus_root,
                                    opts.model.as_deref(),
                                    &opts.opencode_bin,
                                    ctx,
                                )
                                .await
                            }
                            (RunMode::LocalDeterministic, Candidate::Opencode) => unreachable!(),
                        };
                        let terminal = record.outcome.terminal_outcome.clone();
                        if opts.mode == RunMode::RealModel {
                            if let Some(cost) = record.metrics.cost.estimated_usd {
                                spent_usd += cost;
                            } else if terminal != "harness_failure" {
                                budget_stop = true;
                                notes.push(
                                    "cost unavailable for an attempt; remaining attempts not launched to preserve the budget cap"
                                        .to_owned(),
                                );
                            }
                        }
                        attempts.push(record);
                        if terminal == "harness_failure"
                            && attempt_idx < opts.max_harness_retries.min(1)
                        {
                            retry_of = Some(attempt_id);
                            attempt_idx += 1;
                            continue;
                        }
                        break;
                    }
                }
            }
        }
    }
    if attempts.is_empty() {
        return Err("campaign produced no attempts".to_owned());
    }
    let mut report = ResultReport {
        schema_version: 1,
        generated_at: super::report::now_utc(),
        mode: match opts.mode {
            RunMode::LocalDeterministic => "local_deterministic".to_owned(),
            RunMode::RealModel => "real_model".to_owned(),
        },
        corpus_version: manifest.corpus_version.clone(),
        candidate_versions,
        model: model_report,
        environment: environment_report(),
        pricing: pricing_summary,
        campaigns: campaign_labels,
        attempts,
        task_summaries: Vec::new(),
        campaign_summaries: Vec::new(),
        aggregate_summaries: Vec::new(),
        campaign_noise: Vec::new(),
        notes,
    };
    super::report::finalize(&mut report);
    Ok(report)
}
