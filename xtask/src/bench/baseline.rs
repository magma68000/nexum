//! Baseline v2 : mesures réelles + métadonnées d'environnement (NX-077).
//!
//! Le fichier v1 commité (`"benchmarks": {}`) était un placeholder : le gate
//! validait le format JSON, jamais les performances. Règles de migration :
//! - v1 vide ⇒ « aucune baseline » (équivalent fichier absent) ;
//! - v1 non vide ⇒ « non migrable, régénérer » (le schéma v1 n'a ni
//!   statistiques ni environnement : rien de comparable).
//!
//! Le gate ne passe jamais « en créant » une baseline : `--update` est
//! l'unique voie d'écriture, et il est refusé en CI.

use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Baseline {
    pub version: u64,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub git_commit: String,
    /// Protocole statistique de référence (warmup, itérations, runs, seuils).
    #[serde(default)]
    pub protocol: serde_json::Value,
    /// Par environnement `{os}-{arch}-{profile}`.
    pub environments: BTreeMap<String, EnvBaseline>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EnvBaseline {
    /// Métadonnées d'environnement au moment de la mesure.
    pub env: serde_json::Value,
    pub benchmarks: BTreeMap<String, BenchEntry>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BenchEntry {
    pub unit: String,
    pub median: f64,
    pub iqr: f64,
    pub min: f64,
    pub max: f64,
    pub iterations: u32,
    /// Médianes brutes par run de référence (traçabilité, `--update` = 3 runs).
    pub runs: Vec<f64>,
}

/// Erreurs de chargement — distinguées pour des messages d'action clairs.
#[derive(Debug)]
pub enum LoadError {
    /// Fichier absent.
    Missing,
    /// Baseline v1 vide : équivalent « aucune baseline ».
    LegacyEmpty,
    /// Baseline v1 non vide : non migrable (à régénérer en v2).
    LegacyNonEmpty,
    /// JSON invalide, version inconnue, champ requis manquant.
    Invalid(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "baseline absente"),
            Self::LegacyEmpty => {
                write!(
                    f,
                    "baseline v1 vide (placeholder historique — aucune mesure)"
                )
            }
            Self::LegacyNonEmpty => {
                write!(
                    f,
                    "baseline v1 non migrable (sans statistiques/environnement) — régénérer avec `xtask bench --update`"
                )
            }
            Self::Invalid(reason) => write!(f, "baseline invalide : {reason}"),
        }
    }
}

/// Charge et valide la baseline. Ne crée jamais de fichier.
pub fn load(path: &Path) -> Result<Baseline, LoadError> {
    let text = std::fs::read_to_string(path).map_err(|_| LoadError::Missing)?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| LoadError::Invalid(e.to_string()))?;
    match value.get("version").and_then(serde_json::Value::as_u64) {
        Some(1) => {
            let empty = value
                .get("benchmarks")
                .and_then(serde_json::Value::as_object)
                .is_none_or(serde_json::Map::is_empty);
            if empty {
                Err(LoadError::LegacyEmpty)
            } else {
                Err(LoadError::LegacyNonEmpty)
            }
        }
        Some(2) => {
            let b: Baseline =
                serde_json::from_value(value).map_err(|e| LoadError::Invalid(e.to_string()))?;
            if b.environments.is_empty() {
                return Err(LoadError::Invalid(
                    "aucun environnement enregistré".to_owned(),
                ));
            }
            Ok(b)
        }
        Some(n) => Err(LoadError::Invalid(format!("version inconnue : {n}"))),
        None => Err(LoadError::Invalid("champ `version` manquant".to_owned())),
    }
}

impl Baseline {
    /// Met à jour l'environnement `key` sans toucher aux autres environnements
    /// (préserve les baselines des environnements déjà enregistrés).
    pub fn upsert_environment(&mut self, key: String, env: EnvBaseline) {
        self.environments.insert(key, env);
    }
}

/// Écrit la baseline (JSON lisible, clé triées par `BTreeMap`).
pub fn save(path: &Path, baseline: &Baseline) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(baseline)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "nexum-bench-baseline-test-{name}-{}",
            std::process::id()
        ))
    }

    fn v2() -> Baseline {
        Baseline {
            version: 2,
            generated_at: "2026-12-14T00:00:00Z".to_owned(),
            git_commit: "deadbeef".to_owned(),
            protocol: serde_json::json!({ "warmup": 3, "iterations": 21, "runs": 3 }),
            environments: {
                let mut m = BTreeMap::new();
                m.insert(
                    "windows-x86_64-release".to_owned(),
                    EnvBaseline {
                        env: serde_json::json!({ "os": "windows" }),
                        benchmarks: {
                            let mut b = BTreeMap::new();
                            b.insert(
                                "turn_simple".to_owned(),
                                BenchEntry {
                                    unit: "ms".to_owned(),
                                    median: 12.0,
                                    iqr: 0.5,
                                    min: 11.0,
                                    max: 13.0,
                                    iterations: 21,
                                    runs: vec![11.9, 12.0, 12.1],
                                },
                            );
                            b
                        },
                    },
                );
                m
            },
        }
    }

    #[test]
    fn roundtrip_v2() {
        let p = tmp("roundtrip");
        let _ = std::fs::remove_file(&p);
        save(&p, &v2()).expect("écriture");
        let b = load(&p).expect("lecture");
        assert_eq!(b.version, 2);
        let e = &b.environments["windows-x86_64-release"];
        assert_eq!(e.benchmarks["turn_simple"].median, 12.0);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn missing_and_v1_rules() {
        let p = tmp("missing");
        let _ = std::fs::remove_file(&p);
        assert!(matches!(load(&p), Err(LoadError::Missing)));

        std::fs::write(&p, r#"{"version":1,"benchmarks":{}}"#).expect("écriture v1 vide");
        assert!(matches!(load(&p), Err(LoadError::LegacyEmpty)));

        std::fs::write(&p, r#"{"version":1,"benchmarks":{"a":1}}"#).expect("écriture v1");
        assert!(matches!(load(&p), Err(LoadError::LegacyNonEmpty)));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn upsert_preserves_other_environments() {
        let mut b = v2();
        let other = EnvBaseline {
            env: serde_json::json!({ "os": "linux" }),
            benchmarks: BTreeMap::new(),
        };
        b.upsert_environment("linux-x86_64-release".to_owned(), other);
        b.upsert_environment(
            "windows-x86_64-release".to_owned(),
            EnvBaseline {
                env: serde_json::json!({ "os": "windows", "rewritten": true }),
                benchmarks: BTreeMap::new(),
            },
        );
        assert_eq!(b.environments.len(), 2);
        assert!(b.environments.contains_key("linux-x86_64-release"));
        assert!(
            b.environments["windows-x86_64-release"]
                .env
                .get("rewritten")
                .is_some()
        );
    }

    #[test]
    fn invalid_json_and_unknown_version() {
        let p = tmp("invalid");
        std::fs::write(&p, "pas du json").expect("écriture");
        assert!(matches!(load(&p), Err(LoadError::Invalid(_))));
        std::fs::write(&p, r#"{"version":3,"environments":{}}"#).expect("écriture");
        assert!(matches!(load(&p), Err(LoadError::Invalid(_))));
        std::fs::write(&p, r#"{"environments":{}}"#).expect("écriture");
        assert!(matches!(load(&p), Err(LoadError::Invalid(_))));
        let _ = std::fs::remove_file(&p);
    }
}
