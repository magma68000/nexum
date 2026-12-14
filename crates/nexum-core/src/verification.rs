//! Vérification de complétion (M5, spec §8.2 / §8.2.1) — le « Guard ».
//!
//! Logique **pure** (testable sans I/O) : critères structurés, verdict,
//! contrôle d'évidence (« pas d'évidence ⇒ pas fini »), prompt du
//! vérificateur, bornage de la trace (≤ 256 Ko, antichronologique), mode
//! objectif (≤ 3 reprises). La boucle de tour (ce crate) l'appelle à la fin de
//! tour ; `nexum-verify` la réutilise hors-ligne (KPI, audit, A/B).
//!
//! Règles 2/4 respectées : ni rituel de vérification, ni booster dans le prompt
//! du vérificateur — l'effort se pilote par le modèle dédié, pas par l'injonction.

use serde_json::Value;

/// Fenêtre de trace du vérificateur : 256 Ko (spec §8.2.1, table de tests).
pub const MAX_TRACE_BYTES: usize = 256 * 1024;

/// Reprises maximales du mode objectif (spec §8.2.1 / NX-103).
pub const MAX_OBJECTIVE_RETRIES: u32 = 3;

/// Critères de complétion structurés (spec §8.2 / NX-102).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionCriteria {
    /// Résultat attendu (phrase).
    pub outcome: String,
    /// Conditions de fin — chacune doit être prouvée par un tool-call.
    pub done_when: Vec<String>,
    /// Ce qui ne doit pas se produire.
    pub must_not: Vec<String>,
    /// Budget attendu (facultatif).
    pub budget: Option<String>,
    /// Conduite à tenir en cas de blocage (facultatif).
    pub on_block: Option<String>,
    /// Contexte (facultatif).
    pub context: Option<String>,
}

impl CompletionCriteria {
    /// Valide et construit depuis JSON (schéma NX-102) : `outcome` et
    /// `done_when` non vide requis.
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

/// Appels d'outils vérifiables (vue neutre de la trace du tour).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiableCall {
    /// Identifiant stable du tool-call.
    pub id: String,
    /// Famille (read/edit/execute/query).
    pub kind: String,
    /// Statut final.
    pub status: String,
    /// Résultat (redacté + tronqué).
    pub result: Option<String>,
}

/// Preuve : une condition `done_when` prouvée par un tool-call précis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    /// Libellé de la condition `done_when` prouvée.
    pub criterion: String,
    /// Id du tool-call décisif.
    pub tool_call_id: String,
}

/// Verdict du vérificateur.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// Les critères sont satisfaits.
    pub pass: bool,
    /// Preuves (condition → tool-call décisif).
    pub evidence: Vec<Evidence>,
    /// Conditions non prouvées / violations.
    pub missing: Vec<String>,
}

impl Verdict {
    /// Échec explicite (aucune preuve) — ex. vérificateur indisponible.
    #[must_use]
    pub fn fail_all(criteria: &CompletionCriteria) -> Self {
        Self {
            pass: false,
            evidence: Vec::new(),
            missing: criteria.done_when.clone(),
        }
    }
}

/// Parse la réponse JSON du vérificateur.
///
/// Attendu : `{ "pass": bool, "evidence": [{"criterion","tool_call_id"}],
/// "missing": [str] }`.
pub fn parse_verdict(text: &str) -> Result<Verdict, String> {
    // Le vérificateur peut envelopper le JSON dans du texte : on isole le
    // premier objet JSON.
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

/// Contrôle **déterministe** de l'évidence (spec §8.2 : « pas d'évidence ⇒
/// pas fini ») :
/// - une evidence citant un tool-call inexistant est écartée ;
/// - chaque condition `done_when` doit être couverte par au moins une
///   evidence valide ;
/// - les violations signalées (`missing`) sont conservées.
///
/// Le verdict renvoyé est la source de vérité du moteur (il prime le `pass`
/// brut du vérificateur).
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

/// Prompt du vérificateur (spec §8.2) — neutre, sans booster ni rituel
/// (règles 2/4) : critères, trace bornée, et le contrat de réponse JSON.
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

/// Bornage de la trace (spec §8.2.1) : ≤ [`MAX_TRACE_BYTES`], **antichronologique**
/// (le plus récent d'abord). `chronological` est passé de l'ancien au plus récent.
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

/// Rappel du mode objectif (spec §8.2.1) : critères manquants, temps écoulé,
/// compte de reprises. Renvoyé au modèle pour une nouvelle tentative.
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

    /// Parse d'un verdict valide.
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

    /// JSON illisible → erreur (pas de panique).
    #[test]
    fn parse_verdict_invalid() {
        assert!(parse_verdict("aucun json ici").is_err());
        assert!(parse_verdict("{\"pass\": true").is_err());
    }

    /// « Pas d'évidence ⇒ pas fini » : une done_when sans tool-call décisif
    /// valide → fail, même si le vérificateur a répondu `pass`.
    #[test]
    fn no_evidence_means_not_done() {
        let c = criteria();
        let calls = vec![call("tc1", "completed")];
        // Le vérificateur prétend pass mais cite un tool inexistant pour la
        // 2e condition.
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
        // L'evidence invalide est écartée.
        assert_eq!(checked.evidence.len(), 1);
    }

    /// Toutes conditions prouvées par des tool-calls réels → pass.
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

    /// La fenêtre de trace est bornée à 256 Ko et antichronologique.
    #[test]
    fn trace_bounded_and_antichronological() {
        let big = "x".repeat(MAX_TRACE_BYTES);
        let entries = vec!["ancien".to_owned(), big.clone(), "recent".to_owned()];
        let t = bound_trace(&entries);
        assert!(t.len() <= MAX_TRACE_BYTES);
        // Fenêtre antichronologique : la plus récente rentre, la géante casse
        // la fenêtre (les plus anciennes ne sont plus atteintes).
        assert_eq!(t, "recent");
    }

    /// Bornage : si la trace tient, tout est inclus (ordre antichronologique).
    #[test]
    fn trace_within_budget_kept_all() {
        let entries = vec!["a".to_owned(), "b".to_owned(), "c".to_owned()];
        let t = bound_trace(&entries);
        assert_eq!(t, "c\nb\na");
    }

    /// Constantes : fenêtre 256 Ko, 3 reprises max.
    #[test]
    fn constants() {
        assert_eq!(MAX_TRACE_BYTES, 256 * 1024);
        assert_eq!(MAX_OBJECTIVE_RETRIES, 3);
    }

    /// Le prompt du vérificateur contient critères + trace, sans booster.
    #[test]
    fn verifier_prompt_neutral() {
        let c = criteria();
        let p = build_verifier_prompt(&c, "TRACE");
        assert!(p.contains("les tests passent"));
        assert!(p.contains("TRACE"));
        assert!(p.contains("tool_call_id"));
        // Règle 4 : pas de booster.
        assert!(!p.to_ascii_uppercase().contains("IMPORTANT"));
        assert!(!p.to_ascii_uppercase().contains("CRITICAL"));
    }
}
