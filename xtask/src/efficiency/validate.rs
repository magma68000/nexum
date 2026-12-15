//! Corpus admission validation: pinned base commit, expected initial
//! failure, reference fix passing, and mock script parseability.

use super::corpus;
use super::judge::judge_patch;
use super::provider::parse_mock_script;
use super::report::now_utc;
use super::schema::{TaskValidation, ValidationReport};
use super::workspace::deterministic_base_commit;

/// Validates every task in the manifest.
pub fn validate_corpus() -> Result<ValidationReport, String> {
    let (root, manifest) = corpus::load_manifest()?;
    let mut tasks = Vec::new();
    for task in &manifest.tasks {
        let base_dir = corpus::resolve(&root, &task.base_dir);
        let judge_dir = corpus::resolve(&root, &task.judge_dir);
        let mock_path = corpus::resolve(&root, &task.mock_script);
        let reference_path = corpus::resolve(&root, &task.reference_patch);
        let computed = deterministic_base_commit(&base_dir)?;
        let base_commit_matches = !task.base_commit.is_empty() && task.base_commit == computed;
        let judge_bundle_hash = corpus::hash_dir(&judge_dir).unwrap_or_default();
        let mock_script_parseable = parse_mock_script(&mock_path).is_ok();

        let initial = judge_patch(task, &base_dir, &computed, "", &[], 1);
        let initial_failure_classification = initial.classification.clone();
        let initial_failure_expected_reason =
            initial.classification == "tests_failed" && !initial.passed;

        let reference_patch = std::fs::read_to_string(&reference_path).unwrap_or_default();
        let reference = if reference_patch.trim().is_empty() {
            super::judge::JudgeOutcome {
                passed: false,
                duration_ms: 0,
                classification: "reference_missing".to_owned(),
                judge_attempts: 0,
                combined_output: String::new(),
            }
        } else {
            judge_patch(task, &base_dir, &computed, &reference_patch, &[], 1)
        };
        let reference_pass = reference.passed;
        let reference_classification = reference.classification.clone();

        let ok = base_commit_matches
            && !judge_bundle_hash.is_empty()
            && mock_script_parseable
            && initial_failure_expected_reason
            && reference_pass;
        tasks.push(TaskValidation {
            task_id: task.id.clone(),
            category: task.category.clone(),
            pilot: task.pilot,
            base_commit_expected: task.base_commit.clone(),
            base_commit_computed: computed,
            base_commit_matches,
            judge_bundle_hash,
            initial_failure_classification,
            initial_failure_expected_reason,
            reference_pass,
            reference_classification,
            mock_script_parseable,
            ok,
        });
        // Drop raw judge outputs immediately; never persist them.
        let _ = initial.combined_output;
        let _ = reference.combined_output;
    }
    let ok = tasks.iter().all(|t| t.ok);
    Ok(ValidationReport {
        schema_version: 1,
        generated_at: now_utc(),
        corpus_version: manifest.corpus_version.clone(),
        tasks,
        ok,
    })
}

/// Writes the validation report to `target/efficiency/validation.json`.
pub fn write_validation(report: &ValidationReport) -> Result<(), String> {
    let root = corpus::workspace_root()?;
    let path = root
        .join("target")
        .join("efficiency")
        .join("validation.json");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(report).map_err(|e| format!("validation json: {e}"))?;
    std::fs::write(&path, format!("{json}\n"))
        .map_err(|e| format!("writing {}: {e}", path.display()))?;
    Ok(())
}
