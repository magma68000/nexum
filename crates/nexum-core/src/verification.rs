//! Completion verification (M5, spec §8.2 / §8.2.1) — the "Guard".
//!
//! **Pure** logic (testable without I/O): structured criteria, verdict,
//! evidence check ("no evidence ⇒ not done"), verifier prompt, trace
//! bounding (≤ 256 KiB, antichronological), objective mode (≤ 3 retries).
//! The turn loop (this crate) calls it at turn end; `nexum-verify` reuses it
//! offline (KPI, audit, A/B).
//!
//! Rules 2/4 respected: no verification ritual, no booster in the verifier
//! prompt — effort is driven by the dedicated model, not by injunction.

use serde_json::Value;

/// Verifier trace window: 256 KiB (spec §8.2.1, test table).
pub const MAX_TRACE_BYTES: usize = 256 * 1024;

/// Maximum retries of objective mode (spec §8.2.1 / NX-103).
pub const MAX_OBJECTIVE_RETRIES: u32 = 3;

/// Structured completion criteria (spec §8.2 / NX-102).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionCriteria {
    /// Expected outcome (sentence).
    pub outcome: String,
    /// End conditions — each must be proved by a tool call.
    pub done_when: Vec<String>,
    /// What must not happen.
    pub must_not: Vec<String>,
    /// Expected budget (optional).
    pub budget: Option<String>,
    /// Conduct in case of blockage (optional).
    pub on_block: Option<String>,
    /// Context (optional).
    pub context: Option<String>,
}

impl CompletionCriteria {
    /// Validates and builds from JSON (schema NX-102): non-empty `outcome`
    /// and `done_when` required.
    pub fn from_json(v: &Value) -> Result<Self, String> {
        let obj = v
            .as_object()
            .ok_or("critères : un objet JSON est attendu")?;
        let outcome = obj
            .get("outcome")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or("critères : 'outcome' requis")?;
        let done_when = obj
            .get("done_when")
            .and_then(Value::as_array)
            .ok_or("critères : 'done_when' requis (tableau)")?
            .iter()
            .map(|x| {
                x.as_str()
                    .map(str::to_owned)
                    .ok_or("done_when : chaîne attendue")
            })
            .collect::<Result<Vec<_>, _>>()?;
        if done_when.is_empty() {
            return Err("critères : 'done_when' non vide requis".to_owned());
        }
        let must_not = obj
            .get("must_not")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|x| x.as_str().unwrap_or("").to_owned())
                    .collect()
            })
            .unwrap_or_default();
        let opt = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
        Ok(Self {
            outcome: outcome.to_owned(),
            done_when,
            must_not,
            budget: opt("budget"),
            on_block: opt("on_block"),
            context: opt("context"),
        })
    }
}

/// Verifiable tool calls (neutral view of the turn trace).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiableCall {
    /// Stable tool-call identifier.
    pub id: String,
    /// Family (read/edit/execute/query).
    pub kind: String,
    /// Final status.
    pub status: String,
    /// Result (redacted + truncated).
    pub result: Option<String>,
}

/// Evidence: a `done_when` condition proved by a specific tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    /// Label of the proved `done_when` condition.
    pub criterion: String,
    /// Id of the decisive tool call.
    pub tool_call_id: String,
}

/// Verifier verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// The criteria are satisfied.
    pub pass: bool,
    /// Evidence (condition → decisive tool call).
    pub evidence: Vec<Evidence>,
    /// Unproved conditions / violations.
    pub missing: Vec<String>,
}

impl Verdict {
    /// Explicit failure (no evidence) — e.g. verifier unavailable.
    #[must_use]
    pub fn fail_all(criteria: &CompletionCriteria) -> Self {
        Self {
            pass: false,
            evidence: Vec::new(),
            missing: criteria.done_when.clone(),
        }
    }
}

/// Parses the verifier's JSON answer.
///
/// Expected: `{ "pass": bool, "evidence": [{"criterion","tool_call_id"}],
/// "missing": [str] }`.
pub fn parse_verdict(text: &str) -> Result<Verdict, String> {
    // The verifier may wrap the JSON in text: isolate the first JSON object.
    let start = text.find('{').ok_or("verdict : aucun objet JSON trouvé")?;
    let end = text.rfind('}').ok_or("verdict : objet JSON non fermé")?;
    if end < start {
        return Err("verdict : objet JSON mal formé".to_owned());
    }
    let v: Value =
        serde_json::from_str(&text[start..=end]).map_err(|e| format!("verdict JSON : {e}"))?;
    let pass = v.get("pass").and_then(Value::as_bool).unwrap_or(false);
    let mut evidence = Vec::new();
    if let Some(arr) = v.get("evidence").and_then(Value::as_array) {
        for e in arr {
            let criterion = e.get("criterion").and_then(Value::as_str).unwrap_or("");
            let tool_call_id = e.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
            if !criterion.is_empty() && !tool_call_id.is_empty() {
                evidence.push(Evidence {
                    criterion: criterion.to_owned(),
                    tool_call_id: tool_call_id.to_owned(),
                });
            }
        }
    }
    let missing = v
        .get("missing")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(Verdict {
        pass,
        evidence,
        missing,
    })
}

/// **Deterministic** evidence check (spec §8.2: "no evidence ⇒ not done"):
/// - evidence citing a non-existent tool call is discarded;
/// - each `done_when` condition must be covered by at least one valid
///   evidence;
/// - reported violations (`missing`) are kept.
///
/// The returned verdict is the engine's source of truth (it takes
/// precedence over the raw `pass` of the verifier).
#[must_use]
pub fn check_evidence(
    verdict: &Verdict,
    criteria: &CompletionCriteria,
    calls: &[VerifiableCall],
) -> Verdict {
    let ids: std::collections::BTreeSet<&str> = calls.iter().map(|c| c.id.as_str()).collect();
    let valid: Vec<Evidence> = verdict
        .evidence
        .iter()
        .filter(|e| ids.contains(e.tool_call_id.as_str()))
        .cloned()
        .collect();

    let mut missing: Vec<String> = Vec::new();
    for criterion in &criteria.done_when {
        let covered = valid.iter().any(|e| &e.criterion == criterion);
        if !covered {
            missing.push(criterion.clone());
        }
    }
    for m in &verdict.missing {
        if !missing.contains(m) {
            missing.push(m.clone());
        }
    }
    Verdict {
        pass: missing.is_empty(),
        evidence: valid,
        missing,
    }
}

/// Verifier prompt (spec §8.2) — neutral, no booster nor ritual
/// (rules 2/4): criteria, bounded trace, and the JSON answer contract.
#[must_use]
pub fn build_verifier_prompt(criteria: &CompletionCriteria, trace: &str) -> String {
    let done = criteria
        .done_when
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{}. {c}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let mut_not = if criteria.must_not.is_empty() {
        String::new()
    } else {
        let items = criteria
            .must_not
            .iter()
            .map(|c| format!("- {c}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("\nInterdictions (doivent rester absentes) :\n{items}\n")
    };
    let outcome = criteria.outcome.as_str();
    format!(
        "Tu vérifies la complétion d'une tâche à partir de la trace ci-dessous.\n\n\
         Résultat attendu : {outcome}\n\n\
         Conditions de fin (à prouver chacune par un appel d'outil de la trace) :\n{done}\n\
         {mut_not}\
         Réponds UNIQUEMENT avec un objet JSON :\n\
         {{ \"pass\": bool, \"evidence\": [{{\"criterion\": <condition prouvée>, \
         \"tool_call_id\": <id de l'appel d'outil décisif>}}], \
         \"missing\": [<conditions non prouvées>] }}\n\n\
         Règle : une condition sans appel d'outil décisif dans la trace n'est \
         pas prouvée (à lister dans \"missing\").\n\n\
         Trace (du plus récent au plus ancien) :\n{trace}"
    )
}

/// Trace bounding (spec §8.2.1): ≤ [`MAX_TRACE_BYTES`], **antichronological**
/// (most recent first). `chronological` is passed from oldest to most
/// recent.
#[must_use]
pub fn bound_trace(chronological: &[String]) -> String {
    let mut out = String::new();
    for entry in chronological.iter().rev() {
        if out.len().saturating_add(entry.len()).saturating_add(1) > MAX_TRACE_BYTES {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(entry);
    }
    out
}

/// Objective-mode reminder (spec §8.2.1): missing criteria, elapsed time,
/// retry count. Sent back to the model for a new attempt.
#[must_use]
pub fn build_objective_reminder(verdict: &Verdict, retry: u32, elapsed_ms: u128) -> String {
    let missing = if verdict.missing.is_empty() {
        "(aucune condition listée — preuves insuffisantes)".to_owned()
    } else {
        verdict.missing.join(", ")
    };
    format!(
        "La vérification n'est pas passée. Conditions non prouvées : {missing}. \
         Temps écoulé : {elapsed_ms} ms. Reprise {retry}/{MAX_OBJECTIVE_RETRIES}. \
         Apporte l'évidence manquante (exécute l'outil décisif) ou signale le blocage."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn criteria() -> CompletionCriteria {
        CompletionCriteria::from_json(&json!({
            "outcome": "Les tests passent",
            "done_when": ["les tests compilent", "les tests passent"],
            "must_not": ["commit non demandé"]
        }))
        .unwrap()
    }

    fn call(id: &str, status: &str) -> VerifiableCall {
        VerifiableCall {
            id: id.to_owned(),
            kind: "execute".to_owned(),
            status: status.to_owned(),
            result: Some("ok".to_owned()),
        }
    }

    /// Parsing of a valid verdict.
    #[test]
    fn parse_verdict_valid() {
        let v = parse_verdict(
            "Voici mon verdict : {\"pass\": true, \"evidence\": \
             [{\"criterion\": \"les tests passent\", \"tool_call_id\": \"tc1\"}], \
             \"missing\": []}",
        )
        .unwrap();
        assert!(v.pass);
        assert_eq!(v.evidence.len(), 1);
        assert_eq!(v.evidence[0].tool_call_id, "tc1");
    }

    /// Unreadable JSON → error (no panic).
    #[test]
    fn parse_verdict_invalid() {
        assert!(parse_verdict("aucun json ici").is_err());
        assert!(parse_verdict("{\"pass\": true").is_err());
    }

    /// "No evidence ⇒ not done": a done_when without a valid decisive
    /// tool call → fail, even if the verifier answered `pass`.
    #[test]
    fn no_evidence_means_not_done() {
        let c = criteria();
        let calls = vec![call("tc1", "completed")];
        // The verifier claims pass but cites a non-existent tool for the
        // 2nd condition.
        let verdict = Verdict {
            pass: true,
            evidence: vec![
                Evidence {
                    criterion: "les tests compilent".to_owned(),
                    tool_call_id: "tc1".to_owned(),
                },
                Evidence {
                    criterion: "les tests passent".to_owned(),
                    tool_call_id: "tc-inexistant".to_owned(),
                },
            ],
            missing: Vec::new(),
        };
        let checked = check_evidence(&verdict, &c, &calls);
        assert!(!checked.pass, "sans evidence valide, ce n'est pas fini");
        assert_eq!(checked.missing, vec!["les tests passent".to_owned()]);
        // The invalid evidence is discarded.
        assert_eq!(checked.evidence.len(), 1);
    }

    /// All conditions proved by real tool calls → pass.
    #[test]
    fn all_evidenced_is_pass() {
        let c = criteria();
        let calls = vec![call("tc1", "completed"), call("tc2", "completed")];
        let verdict = Verdict {
            pass: true,
            evidence: vec![
                Evidence {
                    criterion: "les tests compilent".to_owned(),
                    tool_call_id: "tc1".to_owned(),
                },
                Evidence {
                    criterion: "les tests passent".to_owned(),
                    tool_call_id: "tc2".to_owned(),
                },
            ],
            missing: Vec::new(),
        };
        assert!(check_evidence(&verdict, &c, &calls).pass);
    }

    /// The trace window is bounded to 256 KiB and antichronological.
    #[test]
    fn trace_bounded_and_antichronological() {
        let big = "x".repeat(MAX_TRACE_BYTES);
        let entries = vec!["ancien".to_owned(), big.clone(), "recent".to_owned()];
        let t = bound_trace(&entries);
        assert!(t.len() <= MAX_TRACE_BYTES);
        // Antichronological window: the most recent fits, the giant breaks
        // the window (the oldest are no longer reached).
        assert_eq!(t, "recent");
    }

    /// Bounding: if the trace fits, everything is included (antichronological
    /// order).
    #[test]
    fn trace_within_budget_kept_all() {
        let entries = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let t = bound_trace(&entries);
        assert_eq!(t, "c\nb\na");
    }

    /// Constants: 256 KiB window, max 3 retries.
    #[test]
    fn constants() {
        assert_eq!(MAX_TRACE_BYTES, 256 * 1024);
        assert_eq!(MAX_OBJECTIVE_RETRIES, 3);
    }

    /// The verifier prompt contains criteria + trace, no booster.
    #[test]
    fn verifier_prompt_neutral() {
        let c = criteria();
        let p = build_verifier_prompt(&c, "TRACE");
        assert!(p.contains("les tests passent"));
        assert!(p.contains("TRACE"));
        assert!(p.contains("tool_call_id"));
        // Rule 4: no booster.
        assert!(!p.to_ascii_uppercase().contains("IMPORTANT"));
        assert!(!p.to_ascii_uppercase().contains("CRITICAL"));
    }
}
