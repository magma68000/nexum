//! Aggregation, JSON/markdown reporting and UTC timestamp formatting.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use super::schema::{
    AggregateSummary, AttemptRecord, CampaignNoise, CampaignSummary, ResultReport, TaskSummary,
};

/// Current UTC timestamp in ISO-8601 form (seconds precision).
pub fn now_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + i64::from(m <= 2), m as u32, d as u32)
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        Some(values[n / 2])
    } else {
        Some((values[n / 2 - 1] + values[n / 2]) / 2.0)
    }
}

/// Public median helper used by the tracing-overhead report.
pub fn median_f64(values: Vec<f64>) -> Option<f64> {
    median(values)
}

fn min_u64(values: &[u64]) -> Option<u64> {
    values.iter().copied().min()
}

fn max_u64(values: &[u64]) -> Option<u64> {
    values.iter().copied().max()
}

fn is_evaluable(attempt: &AttemptRecord) -> bool {
    attempt.outcome.terminal_outcome != "harness_failure"
}

struct Counts {
    attempts: u64,
    evaluable: u64,
    successes: u64,
    patch_failures: u64,
    timeouts: u64,
    harness_failures: u64,
    false_completions: u64,
    retries: u64,
    total_wall: u64,
    total_cost: Option<f64>,
    success_walls: Vec<u64>,
    all_walls: Vec<f64>,
    judge_ms: Vec<f64>,
}

fn counts_for(attempts: &[&AttemptRecord]) -> Counts {
    let mut c = Counts {
        attempts: attempts.len() as u64,
        evaluable: 0,
        successes: 0,
        patch_failures: 0,
        timeouts: 0,
        harness_failures: 0,
        false_completions: 0,
        retries: 0,
        total_wall: 0,
        total_cost: None,
        success_walls: Vec::new(),
        all_walls: Vec::new(),
        judge_ms: Vec::new(),
    };
    let mut all_costs_present = !attempts.is_empty();
    let mut cost_sum = 0.0f64;
    for attempt in attempts {
        let terminal = attempt.outcome.terminal_outcome.as_str();
        if is_evaluable(attempt) {
            c.evaluable += 1;
            if let Some(cost) = attempt.metrics.cost.estimated_usd {
                cost_sum += cost;
            } else {
                all_costs_present = false;
            }
        }
        match terminal {
            "patch_pass" => {
                c.successes += 1;
                c.success_walls.push(attempt.timing.wall_ms);
            }
            "patch_fail" => c.patch_failures += 1,
            "budget_timeout" => c.timeouts += 1,
            "harness_failure" => c.harness_failures += 1,
            _ => {}
        }
        if attempt.outcome.false_completion {
            c.false_completions += 1;
        }
        if attempt.retry_of.is_some() {
            c.retries += 1;
        }
        c.total_wall = c.total_wall.saturating_add(attempt.timing.wall_ms);
        c.all_walls.push(attempt.timing.wall_ms as f64);
        if let Some(judge_ms) = attempt.timing.judge_ms {
            c.judge_ms.push(judge_ms as f64);
        }
    }
    if all_costs_present {
        c.total_cost = Some(cost_sum);
    }
    c
}

fn success_rate(c: &Counts) -> Option<f64> {
    (c.evaluable > 0).then(|| c.successes as f64 / c.evaluable as f64)
}

fn cost_per_fix(c: &Counts) -> Option<f64> {
    if c.successes == 0 {
        return None;
    }
    c.total_cost.map(|cost| cost / c.successes as f64)
}

/// Populates summaries and campaign noise from the raw attempt list.
pub fn finalize(report: &mut ResultReport) {
    let mut by_task: BTreeMap<(String, String), Vec<&AttemptRecord>> = BTreeMap::new();
    let mut by_campaign: BTreeMap<(String, String), Vec<&AttemptRecord>> = BTreeMap::new();
    let mut by_candidate: BTreeMap<String, Vec<&AttemptRecord>> = BTreeMap::new();
    for attempt in &report.attempts {
        by_task
            .entry((attempt.candidate.clone(), attempt.task_id.clone()))
            .or_default()
            .push(attempt);
        by_campaign
            .entry((attempt.candidate.clone(), attempt.campaign.clone()))
            .or_default()
            .push(attempt);
        by_candidate
            .entry(attempt.candidate.clone())
            .or_default()
            .push(attempt);
    }
    let mut task_summaries = Vec::new();
    for ((candidate, task_id), attempts) in &by_task {
        let c = counts_for(attempts);
        let category = attempts
            .first()
            .map(|a| a.task_category.clone())
            .unwrap_or_default();
        task_summaries.push(TaskSummary {
            candidate: candidate.clone(),
            task_id: task_id.clone(),
            category,
            attempts: c.attempts,
            evaluable_attempts: c.evaluable,
            successes: c.successes,
            success_rate: success_rate(&c),
            patch_failures: c.patch_failures,
            timeouts: c.timeouts,
            harness_failures: c.harness_failures,
            false_completions: c.false_completions,
            retries: c.retries,
            median_wall_ms: median(c.all_walls.clone()),
            median_success_wall_ms: median(c.success_walls.iter().map(|v| *v as f64).collect()),
            min_success_wall_ms: min_u64(&c.success_walls),
            max_success_wall_ms: max_u64(&c.success_walls),
            median_judge_ms: median(c.judge_ms.clone()),
            total_wall_ms: c.total_wall,
            total_cost_usd: c.total_cost,
            cost_per_verified_fix_usd: cost_per_fix(&c),
        });
    }
    let mut campaign_summaries = Vec::new();
    for ((candidate, campaign), attempts) in &by_campaign {
        let c = counts_for(attempts);
        campaign_summaries.push(CampaignSummary {
            candidate: candidate.clone(),
            campaign: campaign.clone(),
            attempts: c.attempts,
            evaluable_attempts: c.evaluable,
            successes: c.successes,
            success_rate: success_rate(&c),
            median_success_wall_ms: median(c.success_walls.iter().map(|v| *v as f64).collect()),
            timeouts: c.timeouts,
            harness_failures: c.harness_failures,
        });
    }
    let mut aggregate_summaries = Vec::new();
    for (candidate, attempts) in &by_candidate {
        let c = counts_for(attempts);
        let task_count = attempts
            .iter()
            .map(|a| a.task_id.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .len() as u64;
        aggregate_summaries.push(AggregateSummary {
            candidate: candidate.clone(),
            tasks: task_count,
            attempts: c.attempts,
            evaluable_attempts: c.evaluable,
            successes: c.successes,
            success_rate: success_rate(&c),
            patch_failures: c.patch_failures,
            timeouts: c.timeouts,
            harness_failures: c.harness_failures,
            false_completions: c.false_completions,
            retries: c.retries,
            median_success_wall_ms: median(c.success_walls.iter().map(|v| *v as f64).collect()),
            min_success_wall_ms: min_u64(&c.success_walls),
            max_success_wall_ms: max_u64(&c.success_walls),
            total_wall_ms: c.total_wall,
            total_cost_usd: c.total_cost,
            cost_per_verified_fix_usd: cost_per_fix(&c),
        });
    }
    let mut campaign_noise = Vec::new();
    for candidate in by_candidate.keys() {
        let summaries: Vec<&CampaignSummary> = campaign_summaries
            .iter()
            .filter(|s| &s.candidate == candidate)
            .collect();
        if summaries.len() < 2 {
            continue;
        }
        let rates: Vec<f64> = summaries.iter().filter_map(|s| s.success_rate).collect();
        let rate_delta = if rates.len() == summaries.len() {
            Some(
                rates.iter().copied().fold(f64::NEG_INFINITY, f64::max)
                    - rates.iter().copied().fold(f64::INFINITY, f64::min),
            )
        } else {
            None
        };
        let medians: Vec<f64> = summaries
            .iter()
            .filter_map(|s| s.median_success_wall_ms)
            .collect();
        let ratio = if medians.len() == summaries.len() && medians.iter().all(|m| *m > 0.0) {
            let hi = medians.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let lo = medians.iter().copied().fold(f64::INFINITY, f64::min);
            Some(hi / lo)
        } else {
            None
        };
        let outcomes_by_campaign: Vec<Vec<(String, String)>> = summaries
            .iter()
            .map(|s| {
                let mut pairs: Vec<(String, String)> = report
                    .attempts
                    .iter()
                    .filter(|a| &a.candidate == candidate && a.campaign == s.campaign)
                    .map(|a| (a.task_id.clone(), a.outcome.terminal_outcome.clone()))
                    .collect();
                pairs.sort();
                pairs
            })
            .collect();
        let identical = outcomes_by_campaign
            .first()
            .map(|first| outcomes_by_campaign.iter().all(|v| v == first));
        campaign_noise.push(CampaignNoise {
            candidate: candidate.clone(),
            campaigns: summaries.iter().map(|s| s.campaign.clone()).collect(),
            success_rate_abs_delta: rate_delta,
            median_success_wall_ratio: ratio,
            terminal_outcomes_identical: identical,
        });
    }
    report.task_summaries = task_summaries;
    report.campaign_summaries = campaign_summaries;
    report.aggregate_summaries = aggregate_summaries;
    report.campaign_noise = campaign_noise;
}

fn fmt_opt(value: Option<f64>, digits: usize) -> String {
    match value {
        Some(v) => format!("{v:.digits$}"),
        None => "not available".to_owned(),
    }
}

fn fmt_opt_u64(value: Option<u64>) -> String {
    match value {
        Some(v) => v.to_string(),
        None => "not available".to_owned(),
    }
}

fn fmt_rate(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{:.1}%", v * 100.0),
        None => "not defined".to_owned(),
    }
}

/// Renders the human-readable report (per-task first, then aggregate).
pub fn render_markdown(report: &ResultReport) -> String {
    let mut out = String::new();
    out.push_str("# Nexum agent-efficiency report\n\n");
    out.push_str(&format!("- Generated: {}\n", report.generated_at));
    out.push_str(&format!("- Mode: {}\n", report.mode));
    out.push_str(&format!("- Corpus version: {}\n", report.corpus_version));
    out.push_str(&format!(
        "- Environment: {} (rustc: {})\n",
        report.environment.platform_tested,
        report
            .environment
            .rustc
            .as_deref()
            .unwrap_or("not available")
    ));
    if let Some(model) = &report.model {
        out.push_str(&format!(
            "- Provider/model: {} / {} (version: {})\n",
            model.provider,
            model.model,
            model.model_version.as_deref().unwrap_or("not available")
        ));
    }
    for candidate in &report.candidate_versions {
        out.push_str(&format!(
            "- Candidate {}: version {}, available {}\n",
            candidate.candidate,
            candidate.version.as_deref().unwrap_or("not available"),
            candidate.available
        ));
    }
    if !report.notes.is_empty() {
        out.push_str("\n## Notes\n\n");
        for note in &report.notes {
            out.push_str(&format!("- {note}\n"));
        }
    }
    out.push_str("\n## Per-task results\n\n");
    out.push_str(
        "| Candidate | Task | Category | Attempts | Evaluable | Success | Success rate | Patch fail | Timeout | Harness failure | False completion | Retries | Median success wall (ms) | Min/Max success wall (ms) | Median judge (ms) | Total wall (ms) | Cost per verified fix (USD) |\n",
    );
    out.push_str(
        "|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|\n",
    );
    for s in &report.task_summaries {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}/{} | {} | {} | {} |\n",
            s.candidate,
            s.task_id,
            s.category,
            s.attempts,
            s.evaluable_attempts,
            s.successes,
            fmt_rate(s.success_rate),
            s.patch_failures,
            s.timeouts,
            s.harness_failures,
            s.false_completions,
            s.retries,
            fmt_opt(s.median_success_wall_ms, 1),
            fmt_opt_u64(s.min_success_wall_ms),
            fmt_opt_u64(s.max_success_wall_ms),
            fmt_opt(s.median_judge_ms, 1),
            s.total_wall_ms,
            fmt_opt(s.cost_per_verified_fix_usd, 6),
        ));
    }
    out.push_str("\n## Campaign breakdown\n\n");
    out.push_str("| Candidate | Campaign | Attempts | Evaluable | Success | Success rate | Median success wall (ms) | Timeouts | Harness failures |\n");
    out.push_str("|---|---|---:|---:|---:|---:|---:|---:|---:|\n");
    for s in &report.campaign_summaries {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            s.candidate,
            s.campaign,
            s.attempts,
            s.evaluable_attempts,
            s.successes,
            fmt_rate(s.success_rate),
            fmt_opt(s.median_success_wall_ms, 1),
            s.timeouts,
            s.harness_failures,
        ));
    }
    if !report.campaign_noise.is_empty() {
        out.push_str("\n## Campaign noise (same commit)\n\n");
        out.push_str("| Candidate | Campaigns | Success-rate abs delta | Median success wall ratio | Terminal outcomes identical |\n");
        out.push_str("|---|---|---:|---:|---|\n");
        for n in &report.campaign_noise {
            out.push_str(&format!(
                "| {} | {} | {} | {} | {} |\n",
                n.candidate,
                n.campaigns.join(", "),
                fmt_opt(n.success_rate_abs_delta, 3),
                fmt_opt(n.median_success_wall_ratio, 3),
                n.terminal_outcomes_identical
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "not available".to_owned()),
            ));
        }
    }
    out.push_str("\n## Aggregate\n\n");
    out.push_str("| Candidate | Tasks | Attempts | Evaluable | Success | Success rate | Patch fail | Timeout | Harness failure | False completion | Retries | Median success wall (ms) | Min/Max success wall (ms) | Total wall (ms) | Total cost (USD) | Cost per verified fix (USD) |\n");
    out.push_str(
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|\n",
    );
    for s in &report.aggregate_summaries {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}/{} | {} | {} | {} |\n",
            s.candidate,
            s.tasks,
            s.attempts,
            s.evaluable_attempts,
            s.successes,
            fmt_rate(s.success_rate),
            s.patch_failures,
            s.timeouts,
            s.harness_failures,
            s.false_completions,
            s.retries,
            fmt_opt(s.median_success_wall_ms, 1),
            fmt_opt_u64(s.min_success_wall_ms),
            fmt_opt_u64(s.max_success_wall_ms),
            s.total_wall_ms,
            fmt_opt(s.total_cost_usd, 6),
            fmt_opt(s.cost_per_verified_fix_usd, 6),
        ));
    }
    out.push_str(
        "\nTiming semantics: `wall` is launch-to-external-verdict; `judge` is reported separately. \
         Cost per verified fix divides the cost of all evaluable attempts (including failures) by \
         the number of verified successes; it is `not defined` when there are zero successes and \
         `not available` when pricing or usage is missing. `time_to_first_useful` is not defined \
         across candidates and is left null. \n",
    );
    out
}

/// Writes JSON and markdown reports.
pub fn write_reports(
    report: &ResultReport,
    json_path: &Path,
    markdown_path: &Path,
) -> Result<(), String> {
    if let Some(parent) = json_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let json =
        serde_json::to_string_pretty(report).map_err(|e| format!("serializing report: {e}"))?;
    std::fs::write(json_path, format!("{json}\n"))
        .map_err(|e| format!("writing {}: {e}", json_path.display()))?;
    if let Some(parent) = markdown_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    std::fs::write(markdown_path, render_markdown(report))
        .map_err(|e| format!("writing {}: {e}", markdown_path.display()))?;
    Ok(())
}
