//! Baseline v2: real measurements + environment metadata (NX-077).
//!
//! The committed v1 file (`"benchmarks": {}`) was a placeholder: the gate
//! validated the JSON format, never performance. Migration rules:
//! - empty v1 ⇒ "no baseline" (equivalent to a missing file);
//! - non-empty v1 ⇒ "non-migratable, regenerate" (the v1 schema has neither
//!   statistics nor environment: nothing comparable).
//!
//! The gate never passes by "creating" a baseline: `--update` is
//! the only write path, and it is refused in CI.

use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Baseline {
    pub version: u64,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub git_commit: String,
    /// Statistical reference protocol (warmup, iterations, runs, thresholds).
    #[serde(default)]
    pub protocol: serde_json::Value,
    /// Per environment `{os}-{arch}-{profile}`.
    pub environments: BTreeMap<String, EnvBaseline>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EnvBaseline {
    /// Environment metadata at measurement time.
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
    /// Raw per-reference-run medians (traceability, `--update` = 3 runs).
    pub runs: Vec<f64>,
}

/// Load errors — distinguished for clear actionable messages.
#[derive(Debug)]
pub enum LoadError {
    /// Missing file.
    Missing,
    /// Empty v1 baseline: equivalent to "no baseline".
    LegacyEmpty,
    /// Non-empty v1 baseline: non-migratable (must be regenerated in v2).
    LegacyNonEmpty,
    /// Invalid JSON, unknown version, missing required field.
    Invalid(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "baseline missing"),
            Self::LegacyEmpty => {
                write!(
                    f,
                    "empty v1 baseline (historic placeholder — no measurements)"
                )
            }
            Self::LegacyNonEmpty => {
                write!(
                    f,
                    "non-migratable v1 baseline (no statistics/environment) — regenerate with `xtask bench --update`"
                )
            }
            Self::Invalid(reason) => write!(f, "invalid baseline: {reason}"),
        }
    }
}

/// Loads and validates the baseline. Never creates a file.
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
                return Err(LoadError::Invalid("no environment recorded".to_owned()));
            }
            Ok(b)
        }
        Some(n) => Err(LoadError::Invalid(format!("unknown version: {n}"))),
        None => Err(LoadError::Invalid("missing `version` field".to_owned())),
    }
}

impl Baseline {
    /// Updates environment `key` without touching other environments
    /// (preserves baselines of already-registered environments).
    pub fn upsert_environment(&mut self, key: String, env: EnvBaseline) {
        self.environments.insert(key, env);
    }
}

/// Writes the baseline (readable JSON, keys sorted by `BTreeMap`).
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
        save(&p, &v2()).expect("write");
        let b = load(&p).expect("read");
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

        std::fs::write(&p, r#"{"version":1,"benchmarks":{}}"#).expect("write empty v1");
        assert!(matches!(load(&p), Err(LoadError::LegacyEmpty)));

        std::fs::write(&p, r#"{"version":1,"benchmarks":{"a":1}}"#).expect("write v1");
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
        std::fs::write(&p, "not json").expect("write");
        assert!(matches!(load(&p), Err(LoadError::Invalid(_))));
        std::fs::write(&p, r#"{"version":3,"environments":{}}"#).expect("write");
        assert!(matches!(load(&p), Err(LoadError::Invalid(_))));
        std::fs::write(&p, r#"{"environments":{}}"#).expect("write");
        assert!(matches!(load(&p), Err(LoadError::Invalid(_))));
        let _ = std::fs::remove_file(&p);
    }
}
