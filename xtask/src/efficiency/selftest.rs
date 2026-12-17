//! Runner selftest: success, false completion, timeout, provider error,
//! budget exhaustion, judge failure, missing pricing, and run isolation.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use nexum_core::{MockProvider, ModelProvider, ScriptStep};
use nexum_model::{ModelError, ModelInfo, ModelRequest, ModelStream};
use serde_json::json;

use super::corpus;
use super::runner::{AttemptContext, CampaignOptions, Candidate, RunMode, execute_nexum_attempt};
use super::schema::{CostRecord, PricingFile, TokenRecord, cost_record};

struct SlowProvider;

impl ModelProvider for SlowProvider {
    fn model_info(&self) -> ModelInfo {
        ModelInfo::assumed("slow")
    }

    fn complete<'a>(
        &'a self,
        _request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Err(ModelError::Aborted)
        })
    }
}

struct FailingProvider;

impl ModelProvider for FailingProvider {
    fn model_info(&self) -> ModelInfo {
        ModelInfo::assumed("failing")
    }

    fn complete<'a>(
        &'a self,
        _request: ModelRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelStream, ModelError>> + Send + 'a>> {
        Box::pin(async {
            Err(ModelError::Http {
                status: 500,
                path: "/chat/completions".to_owned(),
                body: None,
                retry_after_secs: None,
            })
        })
    }
}

fn ctx(name: &str) -> AttemptContext {
    AttemptContext {
        attempt_id: format!("selftest-{name}"),
        campaign: "selftest".to_owned(),
        candidate: "nexum".to_owned(),
        candidate_version: Some("selftest".to_owned()),
        attempt_index: 0,
        retry_of: None,
        order_index: 0,
    }
}

fn mock_task(manifest: &super::schema::CorpusManifest) -> Result<super::schema::TaskSpec, String> {
    manifest
        .tasks
        .iter()
        .find(|t| t.id == "pilot-local-bug")
        .cloned()
        .ok_or_else(|| "pilot-local-bug missing".to_owned())
}

fn mock_provider_from_task(
    task: &super::schema::TaskSpec,
    root: &std::path::Path,
) -> Result<Arc<dyn ModelProvider>, String> {
    let path = corpus::resolve(root, &task.mock_script);
    let steps = super::provider::parse_mock_script(&path)?;
    Ok(Arc::new(MockProvider::new(steps)))
}

async fn run_inner() -> Result<Vec<String>, String> {
    let (root, manifest) = corpus::load_manifest()?;
    let mut passed = Vec::new();

    // 1. Success.
    let task = mock_task(&manifest)?;
    let provider = mock_provider_from_task(&task, &root)?;
    let rec = execute_nexum_attempt(
        &task,
        &root,
        provider,
        "mock_synthetic",
        "mock",
        None,
        ctx("success"),
    )
    .await;
    if rec.outcome.terminal_outcome != "patch_pass" {
        return Err(format!(
            "success case expected patch_pass, got {} ({:?})",
            rec.outcome.terminal_outcome, rec.outcome.reason
        ));
    }
    if rec.outcome.claimed_done != "yes" || rec.outcome.false_completion {
        return Err("success case claimed/false_completion mismatch".to_owned());
    }
    if rec.metrics.model_calls != Some(2) || rec.metrics.tool_calls != Some(1) {
        return Err(format!(
            "success case metrics mismatch: model_calls={:?} tool_calls={:?}",
            rec.metrics.model_calls, rec.metrics.tool_calls
        ));
    }
    if rec.metrics.tokens.source != "mock_synthetic" || rec.metrics.cost.estimated_usd.is_some() {
        return Err("success case must mark mock tokens synthetic and cost unavailable".to_owned());
    }
    if rec.timing.time_to_first_useful_ms.is_some() {
        return Err("time_to_first_useful must be unavailable".to_owned());
    }
    let nexum = rec.nexum.as_ref().ok_or("missing nexum trace")?;
    if nexum.verification_enabled || nexum.verification_ms.is_some() {
        return Err("verification must be disabled with null duration".to_owned());
    }
    if nexum.context_builds != Some(1) {
        return Err(format!(
            "expected one context build, got {:?}",
            nexum.context_builds
        ));
    }
    if !rec.isolation.fresh_workspace
        || !rec.isolation.fresh_store
        || !rec.isolation.judge_separate_copy
        || rec.isolation.secrets_logged
    {
        return Err("isolation flags mismatch on success case".to_owned());
    }
    passed.push(
        "success: patch_pass, mocked tokens, fresh workspace/store, separate judge".to_owned(),
    );

    // 2. False completion (agent says done, no patch).
    let provider: Arc<dyn ModelProvider> = Arc::new(MockProvider::new(vec![ScriptStep::Text(
        "Done.".to_owned(),
    )]));
    let rec = execute_nexum_attempt(
        &task,
        &root,
        provider,
        "mock_synthetic",
        "mock",
        None,
        ctx("false-done"),
    )
    .await;
    if rec.outcome.terminal_outcome != "patch_fail"
        || !rec.outcome.false_completion
        || rec.outcome.claimed_done != "yes"
    {
        return Err(format!(
            "false completion case mismatch: {:?} claimed={} false={}",
            rec.outcome.terminal_outcome, rec.outcome.claimed_done, rec.outcome.false_completion
        ));
    }
    passed.push("false completion: claimed yes, judge fails, flagged".to_owned());

    // 3. Timeout (wall clock).
    let mut short_task = task.clone();
    short_task.limits.wall_time_ms = 120;
    let rec = execute_nexum_attempt(
        &short_task,
        &root,
        Arc::new(SlowProvider),
        "mock_synthetic",
        "slow",
        None,
        ctx("timeout"),
    )
    .await;
    if rec.outcome.terminal_outcome != "budget_timeout"
        || rec.outcome.reason.as_deref() != Some("wall_timeout")
    {
        return Err(format!(
            "timeout case mismatch: {:?} reason={:?}",
            rec.outcome.terminal_outcome, rec.outcome.reason
        ));
    }
    passed.push("timeout: hard wall timeout classified budget_timeout".to_owned());

    // 4. Provider error.
    let rec = execute_nexum_attempt(
        &task,
        &root,
        Arc::new(FailingProvider),
        "provider",
        "failing",
        None,
        ctx("provider-error"),
    )
    .await;
    if rec.outcome.terminal_outcome != "harness_failure"
        || rec.outcome.failure_kind.as_deref() != Some("provider_error")
    {
        return Err(format!(
            "provider error case mismatch: {:?} kind={:?}",
            rec.outcome.terminal_outcome, rec.outcome.failure_kind
        ));
    }
    if rec.metrics.tokens.input.is_some() {
        return Err("failed provider call must not report zero tokens as measured".to_owned());
    }
    passed.push("provider error: harness_failure/provider_error, tokens unavailable".to_owned());

    // 5. Budget exceeded (max_turns = 1 with a tool call).
    let mut one_turn_task = task.clone();
    one_turn_task.limits.max_turns = 1;
    let provider: Arc<dyn ModelProvider> =
        Arc::new(MockProvider::new(vec![ScriptStep::ToolCalls(vec![(
            "fs".to_owned(),
            json!({"op":"list","path":"."}),
        )])]));
    let rec = execute_nexum_attempt(
        &one_turn_task,
        &root,
        provider,
        "mock_synthetic",
        "mock",
        None,
        ctx("budget"),
    )
    .await;
    if rec.outcome.terminal_outcome != "budget_timeout"
        || rec.outcome.stop_reason.as_deref() != Some("budget")
    {
        return Err(format!(
            "budget case mismatch: {:?} stop={:?}",
            rec.outcome.terminal_outcome, rec.outcome.stop_reason
        ));
    }
    passed.push("budget exhausted: stop_reason budget classified budget_timeout".to_owned());

    // 6. Judge infrastructure failure.
    let mut bad_judge_task = task.clone();
    bad_judge_task.judge_command = vec!["__nexum_missing_judge_command__".to_owned()];
    let provider = mock_provider_from_task(&task, &root)?;
    let rec = execute_nexum_attempt(
        &bad_judge_task,
        &root,
        provider,
        "mock_synthetic",
        "mock",
        None,
        ctx("judge-error"),
    )
    .await;
    if rec.outcome.terminal_outcome != "harness_failure"
        || rec.outcome.failure_kind.as_deref() != Some("judge_error")
    {
        return Err(format!(
            "judge failure case mismatch: {:?} kind={:?} judge={:?}",
            rec.outcome.terminal_outcome, rec.outcome.failure_kind, rec.outcome.judge_status
        ));
    }
    passed.push("judge failure: harness_failure/judge_error (not patch_fail)".to_owned());

    // 7. Missing pricing data: never zero, unavailable.
    let tokens = TokenRecord {
        input: Some(1000),
        output: Some(250),
        cached_input: None,
        source: "provider".to_owned(),
    };
    let cost: CostRecord = cost_record(&tokens, Some("model-x"), None, None);
    if cost.estimated_usd.is_some() || !cost.note.unwrap_or_default().contains("unavailable") {
        return Err("missing pricing must yield unavailable cost, never zero".to_owned());
    }
    // Real-mode preflight guards.
    let model_pricing = PricingFile {
        schema_version: 1,
        currency: "USD".to_owned(),
        effective_date: "2026-01-01".to_owned(),
        source: "selftest".to_owned(),
        models: std::collections::BTreeMap::new(),
    };
    let base_opts = CampaignOptions {
        mode: RunMode::RealModel,
        tasks: vec![task.id.clone()],
        repetitions: 1,
        campaigns: 1,
        candidates: vec![Candidate::Nexum],
        model: Some("model-x".to_owned()),
        pricing: Some(model_pricing.clone()),
        budget_usd: Some(1.0),
        authorize_paid: true,
        sandbox_confirmed: true,
        max_harness_retries: 1,
        opencode_bin: "opencode".to_owned(),
    };
    let mut opts = base_opts.clone();
    opts.authorize_paid = false;
    if super::runner::run_campaign(&opts, &manifest, &root)
        .await
        .is_ok()
    {
        return Err("real mode without --authorize-paid must be rejected".to_owned());
    }
    let mut opts = base_opts.clone();
    opts.sandbox_confirmed = false;
    if super::runner::run_campaign(&opts, &manifest, &root)
        .await
        .is_ok()
    {
        return Err("real mode without --sandbox-confirmed must be rejected".to_owned());
    }
    let mut opts = base_opts.clone();
    opts.budget_usd = None;
    if super::runner::run_campaign(&opts, &manifest, &root)
        .await
        .is_ok()
    {
        return Err("real mode without budget cap must be rejected".to_owned());
    }
    let opts = CampaignOptions {
        pricing: None,
        ..base_opts.clone()
    };
    if super::runner::run_campaign(&opts, &manifest, &root)
        .await
        .is_ok()
    {
        return Err("real mode without pricing must be rejected".to_owned());
    }
    if super::runner::run_campaign(&base_opts, &manifest, &root)
        .await
        .is_ok()
    {
        return Err("real mode with missing model pricing entry must be rejected".to_owned());
    }
    let local_opencode = CampaignOptions {
        mode: RunMode::LocalDeterministic,
        candidates: vec![Candidate::Opencode],
        ..base_opts
    };
    if super::runner::run_campaign(&local_opencode, &manifest, &root)
        .await
        .is_ok()
    {
        return Err("local OpenCode simulation must be rejected".to_owned());
    }
    passed.push("missing pricing / real-mode guards: rejected or marked unavailable".to_owned());

    // 8. Run isolation: an extra file in attempt 1 must not leak into attempt 2.
    let solution_lib = corpus::resolve(&root, &task.solution_dir)
        .join("src")
        .join("lib.rs");
    let fixed =
        std::fs::read_to_string(&solution_lib).map_err(|e| format!("reading solution: {e}"))?;
    let contaminated_provider: Arc<dyn ModelProvider> = Arc::new(MockProvider::new(vec![
        ScriptStep::ToolCalls(vec![
            (
                "fs".to_owned(),
                json!({"op":"write","path":"src/lib.rs","content":fixed}),
            ),
            (
                "fs".to_owned(),
                json!({"op":"write","path":"poison.txt","content":"attempt 1 only"}),
            ),
        ]),
        ScriptStep::Text("done".to_owned()),
    ]));
    let first = execute_nexum_attempt(
        &task,
        &root,
        contaminated_provider,
        "mock_synthetic",
        "mock",
        None,
        ctx("isolation-1"),
    )
    .await;
    if first.outcome.terminal_outcome != "patch_pass" || first.outcome.changed_files != Some(2) {
        return Err(format!(
            "isolation first run mismatch: {:?} files={:?}",
            first.outcome.terminal_outcome, first.outcome.changed_files
        ));
    }
    let provider = mock_provider_from_task(&task, &root)?;
    let second = execute_nexum_attempt(
        &task,
        &root,
        provider,
        "mock_synthetic",
        "mock",
        None,
        ctx("isolation-2"),
    )
    .await;
    if second.outcome.terminal_outcome != "patch_pass" || second.outcome.changed_files != Some(1) {
        return Err(format!(
            "isolation second run mismatch (contaminated?): {:?} files={:?}",
            second.outcome.terminal_outcome, second.outcome.changed_files
        ));
    }
    passed.push("isolation: attempt 1 extra file absent from attempt 2".to_owned());

    Ok(passed)
}

/// Runs all selftest cases.
pub fn run() -> Result<Vec<String>, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("selftest runtime: {e}"))?;
    rt.block_on(run_inner())
}
