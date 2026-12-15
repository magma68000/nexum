//! Rapport machine `target/bench/report.json` (parité avec `eval`/`tck`) :
//! chaque exécution du gate laisse une trace auditable.

use std::path::Path;

use serde_json::json;

use crate::bench::envinfo::EnvInfo;

/// Ligne de scénario du rapport.
#[derive(Debug)]
pub struct ScenarioReport {
    pub name: String,
    pub class: &'static str,
    pub description: &'static str,
    pub unit: &'static str,
    pub median: f64,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
    pub min: f64,
    pub max: f64,
    pub iqr: Option<f64>,
    pub n: usize,
    pub outliers: Vec<f64>,
    pub cpu_pct: Option<f64>,
    pub rss_start_mb: Option<f64>,
    pub rss_end_mb: Option<f64>,
    pub rss_peak_mb: Option<f64>,
    /// Médiane de la baseline pour l'environnement courant (si disponible).
    pub baseline_median: Option<f64>,
    pub delta_pct: Option<f64>,
    /// `pass` | `regression` | `no-baseline`.
    pub verdict: &'static str,
}

impl ScenarioReport {
    fn to_json(&self) -> serde_json::Value {
        json!({
            "name": self.name,
            "class": self.class,
            "description": self.description,
            "unit": self.unit,
            "median": self.median,
            "p95": self.p95,
            "p99": self.p99,
            "min": self.min,
            "max": self.max,
            "iqr": self.iqr,
            "n": self.n,
            "outliers": self.outliers,
            "cpu_pct": self.cpu_pct,
            "rss_start_mb": self.rss_start_mb,
            "rss_end_mb": self.rss_end_mb,
            "rss_peak_mb": self.rss_peak_mb,
            "baseline_median": self.baseline_median,
            "delta_pct": self.delta_pct,
            "verdict": self.verdict,
        })
    }
}

/// Écrit le rapport ; crée les répertoires parents.
pub fn write(
    path: &Path,
    env: &EnvInfo,
    mode: &str,
    git_commit: &str,
    scenarios: &[ScenarioReport],
    summary: serde_json::Value,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let report = json!({
        "generated_at": now_utc(),
        "git_commit": git_commit,
        "mode": mode,
        "environment": env.to_json(),
        "scenarios": scenarios.iter().map(ScenarioReport::to_json).collect::<Vec<_>>(),
        "summary": summary,
    });
    std::fs::write(
        path,
        serde_json::to_string_pretty(&report)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?,
    )
}

/// Horodatage UTC `YYYY-MM-DDTHH:MM:SSZ` sans dépendance (durée depuis
/// l'époque, convertie en jours — suffisant pour un rapport).
pub fn now_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Conversion jour → date (algorithme civil, époque 1970-01-01).
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}
