//! Versioned corpus manifest and result schema for the agent-efficiency
//! benchmark (Performance Engineering V1.2).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CorpusManifest {
    pub schema_version: u32,
    pub corpus_version: String,
    pub tasks: Vec<TaskSpec>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TaskSpec {
    pub id: String,
    pub title: String,
    pub category: String,
    pub pilot: bool,
    pub base_commit: String,
    pub prompt: String,
    pub limits: Limits,
    pub judge_command: Vec<String>,
    pub base_dir: String,
    pub solution_dir: String,
    pub judge_dir: String,
    pub reference_patch: String,
    pub mock_script: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Limits {
    pub wall_time_ms: u64,
    pub max_turns: u32,
    pub max_tokens: u64,
    pub max_duration_ms: u64,
    pub judge_timeout_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResultReport {
    pub schema_version: u32,
    pub generated_at: String,
    pub mode: String,
    pub corpus_version: String,
    pub candidate_versions: Vec<CandidateVersion>,
    pub model: Option<ModelReport>,
    pub environment: EnvironmentReport,
    pub pricing: Option<PricingSummary>,
    pub campaigns: Vec<String>,
    pub attempts: Vec<AttemptRecord>,
    pub task_summaries: Vec<TaskSummary>,
    pub campaign_summaries: Vec<CampaignSummary>,
    pub aggregate_summaries: Vec<AggregateSummary>,
    pub campaign_noise: Vec<CampaignNoise>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateVersion {
    pub candidate: String,
    pub version: Option<String>,
    pub available: bool,
    pub details: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelReport {
    pub provider: String,
    pub model: String,
    pub model_version: Option<String>,
    pub endpoint: Option<String>,
    pub pricing_source: Option<String>,
    pub pricing_date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentReport {
    pub os: String,
    pub arch: String,
    pub rustc: Option<String>,
    pub profile: String,
    pub platform_tested: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PricingSummary {
    pub source: String,
    pub effective_date: String,
    pub currency: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PricingFile {
    pub schema_version: u32,
    pub currency: String,
    pub effective_date: String,
    pub source: String,
    pub models: BTreeMap<String, ModelPricing>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelPricing {
    pub input_per_million_usd: f64,
    pub output_per_million_usd: f64,
    #[serde(default)]
    pub cached_input_per_million_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub attempt_id: String,
    pub campaign: String,
    pub task_id: String,
    pub task_category: String,
    pub candidate: String,
    pub candidate_version: Option<String>,
    pub model: Option<String>,
    pub attempt_index: u32,
    pub retry_of: Option<String>,
    pub order_index: u32,
    pub limits: Limits,
    pub outcome: OutcomeRecord,
    pub timing: TimingRecord,
    pub metrics: MetricsRecord,
    pub nexum: Option<NexumTraceRecord>,
    pub isolation: IsolationRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutcomeRecord {
    pub claimed_done: String,
    pub terminal_outcome: String,
    pub false_completion: bool,
    pub stop_reason: Option<String>,
    pub reason: Option<String>,
    pub failure_kind: Option<String>,
    pub judge_status: Option<String>,
    pub changed_files: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimingRecord {
    pub agent_ms: u64,
    pub judge_ms: Option<u64>,
    pub wall_ms: u64,
    pub time_to_first_useful_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsRecord {
    pub turns: Option<u64>,
    pub model_calls: Option<u64>,
    pub retries: Option<u64>,
    pub tool_calls: Option<u64>,
    pub tokens: TokenRecord,
    pub cost: CostRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRecord {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached_input: Option<u64>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostRecord {
    pub estimated_usd: Option<f64>,
    pub billed_usd: Option<f64>,
    pub pricing_source: Option<String>,
    pub pricing_date: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NexumTraceRecord {
    pub context_preparation_ms: Option<u64>,
    pub model_wait_ms: Option<u64>,
    pub tool_execution_ms: Option<u64>,
    pub verification_ms: Option<u64>,
    pub verification_enabled: bool,
    pub context_builds: Option<u64>,
    pub compactions: u64,
    pub repeated_tool_calls: Option<u64>,
    pub repeated_read_wasted: Option<u64>,
    pub repeated_read_useful: Option<u64>,
    pub first_text_delta_ms: Option<u64>,
    pub max_messages_per_request: Option<u64>,
    pub max_estimated_input_tokens: Option<u64>,
    pub max_injected_context_chars: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IsolationRecord {
    pub fresh_workspace: bool,
    pub fresh_store: bool,
    pub judge_separate_copy: bool,
    pub permissions_auto_allow: bool,
    pub secrets_logged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSummary {
    pub candidate: String,
    pub task_id: String,
    pub category: String,
    pub attempts: u64,
    pub evaluable_attempts: u64,
    pub successes: u64,
    pub success_rate: Option<f64>,
    pub patch_failures: u64,
    pub timeouts: u64,
    pub harness_failures: u64,
    pub false_completions: u64,
    pub retries: u64,
    pub median_wall_ms: Option<f64>,
    pub median_success_wall_ms: Option<f64>,
    pub min_success_wall_ms: Option<u64>,
    pub max_success_wall_ms: Option<u64>,
    pub median_judge_ms: Option<f64>,
    pub total_wall_ms: u64,
    pub total_cost_usd: Option<f64>,
    pub cost_per_verified_fix_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CampaignSummary {
    pub candidate: String,
    pub campaign: String,
    pub attempts: u64,
    pub evaluable_attempts: u64,
    pub successes: u64,
    pub success_rate: Option<f64>,
    pub median_success_wall_ms: Option<f64>,
    pub timeouts: u64,
    pub harness_failures: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregateSummary {
    pub candidate: String,
    pub tasks: u64,
    pub attempts: u64,
    pub evaluable_attempts: u64,
    pub successes: u64,
    pub success_rate: Option<f64>,
    pub patch_failures: u64,
    pub timeouts: u64,
    pub harness_failures: u64,
    pub false_completions: u64,
    pub retries: u64,
    pub median_success_wall_ms: Option<f64>,
    pub min_success_wall_ms: Option<u64>,
    pub max_success_wall_ms: Option<u64>,
    pub total_wall_ms: u64,
    pub total_cost_usd: Option<f64>,
    pub cost_per_verified_fix_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CampaignNoise {
    pub candidate: String,
    pub campaigns: Vec<String>,
    pub success_rate_abs_delta: Option<f64>,
    pub median_success_wall_ratio: Option<f64>,
    pub terminal_outcomes_identical: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationReport {
    pub schema_version: u32,
    pub generated_at: String,
    pub corpus_version: String,
    pub tasks: Vec<TaskValidation>,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskValidation {
    pub task_id: String,
    pub category: String,
    pub pilot: bool,
    pub base_commit_expected: String,
    pub base_commit_computed: String,
    pub base_commit_matches: bool,
    pub judge_bundle_hash: String,
    pub initial_failure_classification: String,
    pub initial_failure_expected_reason: bool,
    pub reference_pass: bool,
    pub reference_classification: String,
    pub mock_script_parseable: bool,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TracingOverheadReport {
    pub schema_version: u32,
    pub generated_at: String,
    pub profile: String,
    pub iterations: u32,
    pub warmup: u32,
    pub off_median_ms: f64,
    pub on_median_ms: f64,
    pub delta_ms: f64,
    pub delta_pct: Option<f64>,
    pub events_per_turn: f64,
    pub notes: Vec<String>,
}

/// Computes a cost record from token usage and an optional pricing table.
pub fn cost_record(
    tokens: &TokenRecord,
    model: Option<&str>,
    pricing: Option<&PricingFile>,
    billed_usd: Option<f64>,
) -> CostRecord {
    let mut record = CostRecord {
        estimated_usd: None,
        billed_usd,
        pricing_source: pricing.map(|p| p.source.clone()),
        pricing_date: pricing.map(|p| p.effective_date.clone()),
        note: None,
    };
    if tokens.source != "provider" {
        record.note = Some("cost not available in local deterministic mode".to_owned());
        return record;
    }
    let Some(pricing) = pricing else {
        record.note = Some("no pricing data supplied; cost unavailable".to_owned());
        return record;
    };
    let Some(model) = model else {
        record.note = Some("model name unavailable for pricing".to_owned());
        return record;
    };
    let Some(entry) = pricing.models.get(model) else {
        record.note = Some(format!("no pricing entry for model {model}"));
        return record;
    };
    let Some(input) = tokens.input else {
        record.note = Some("input token count unavailable".to_owned());
        return record;
    };
    let Some(output) = tokens.output else {
        record.note = Some("output token count unavailable".to_owned());
        return record;
    };
    let cached = tokens.cached_input.unwrap_or(0);
    let uncached = input.saturating_sub(cached);
    let cached_rate = entry
        .cached_input_per_million_usd
        .unwrap_or(entry.input_per_million_usd);
    let cost = (uncached as f64 * entry.input_per_million_usd
        + cached as f64 * cached_rate
        + output as f64 * entry.output_per_million_usd)
        / 1_000_000.0;
    record.estimated_usd = Some(cost);
    record.note = Some(format!(
        "estimated from provider token usage and pricing source {} ({})",
        pricing.source, pricing.effective_date
    ));
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: u64, output: u64) -> TokenRecord {
        TokenRecord {
            input: Some(input),
            output: Some(output),
            cached_input: None,
            source: "provider".to_owned(),
        }
    }

    #[test]
    fn cost_is_unavailable_without_pricing() {
        let rec = cost_record(&tokens(100, 50), Some("m"), None, None);
        assert!(rec.estimated_usd.is_none());
        assert!(rec.note.unwrap().contains("unavailable"));
    }

    #[test]
    fn cost_is_unavailable_for_unknown_model() {
        let mut models = BTreeMap::new();
        models.insert(
            "known".to_owned(),
            ModelPricing {
                input_per_million_usd: 1.0,
                output_per_million_usd: 2.0,
                cached_input_per_million_usd: None,
            },
        );
        let p = PricingFile {
            schema_version: 1,
            currency: "USD".to_owned(),
            effective_date: "2026-01-01".to_owned(),
            source: "test".to_owned(),
            models,
        };
        let rec = cost_record(&tokens(100, 50), Some("unknown"), Some(&p), None);
        assert!(rec.estimated_usd.is_none());
        assert!(rec.note.unwrap().contains("no pricing entry"));
    }

    #[test]
    fn cost_computed_from_usage() {
        let mut models = BTreeMap::new();
        models.insert(
            "m".to_owned(),
            ModelPricing {
                input_per_million_usd: 2.0,
                output_per_million_usd: 4.0,
                cached_input_per_million_usd: None,
            },
        );
        let p = PricingFile {
            schema_version: 1,
            currency: "USD".to_owned(),
            effective_date: "2026-01-01".to_owned(),
            source: "test".to_owned(),
            models,
        };
        let rec = cost_record(&tokens(1_000_000, 500_000), Some("m"), Some(&p), None);
        assert!((rec.estimated_usd.unwrap() - 4.0).abs() < 1e-9);
    }

    #[test]
    fn mock_tokens_never_produce_cost() {
        let rec = cost_record(
            &TokenRecord {
                input: Some(12),
                output: Some(10),
                cached_input: None,
                source: "mock_synthetic".to_owned(),
            },
            Some("mock"),
            None,
            None,
        );
        assert!(rec.estimated_usd.is_none());
    }
}
