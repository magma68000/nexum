//! Gate de bench (NX-077) — mission Performance V1.
//!
//! `cargo run --release -p xtask -- bench [--update] [--smoke] [--list]`
//!
//! Codes de sortie :
//! - `0` = passe (ou skip explicite et signalé) ;
//! - `1` = régression détectée, scénario en échec, baseline incomplète
//!   (scénario sans référence dans l'environnement courant), ou baseline
//!   requise absente (`NEXUM_BENCH_REQUIRE_BASELINE=1` en CI) ;
//! - `2` = erreur de configuration (baseline invalide, `--update` en CI ou
//!   combiné à `--smoke`, 0 scénario).
//!
//! Le gate ne passe jamais silencieusement : sans baseline pour
//! l'environnement courant, la mesure est réalisée, le rapport écrit et un
//! message explicite est affiché (skip bruyant, jamais un vert muet). Le
//! rapport `target/bench/report.json` est écrit à chaque exécution.
//!
//! `--update` est l'unique voie d'écriture de la baseline : refusé en CI,
//! incompatible avec `--smoke`, et refuse d'écraser une baseline invalide ou
//! non migrable (aucune réinitialisation silencieuse). Les autres
//! environnements de la baseline existante sont préservés.

mod baseline;
mod envinfo;
mod gate;
mod measure;
mod report;
mod scenarios;
mod stats;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use baseline::{Baseline, BenchEntry, EnvBaseline, LoadError};
use envinfo::EnvInfo;
use gate::{BenchClass, DEFAULT_THRESHOLDS, Verdict};
use report::ScenarioReport;
use serde_json::json;

/// Warmup (itérations jetées) des scénarios in-process.
const WARMUP_IN_PROCESS: u32 = 3;
/// Warmup des scénarios process/pty (coût dominant : l'OS/processus).
const WARMUP_OTHER: u32 = 1;
/// Itérations mesurées des scénarios in-process.
const ITERS_IN_PROCESS: u32 = 21;
/// Itérations mesurées des scénarios process/pty.
const ITERS_OTHER: u32 = 11;
/// Nombre de runs agrégés par `--update` (échantillons poolés).
const UPDATE_RUNS: u32 = 3;

fn protocol_for(class: BenchClass) -> (u32, u32) {
    match class {
        BenchClass::InProcess => (WARMUP_IN_PROCESS, ITERS_IN_PROCESS),
        BenchClass::Process | BenchClass::Pty => (WARMUP_OTHER, ITERS_OTHER),
    }
}

fn protocol_json() -> serde_json::Value {
    json!({
        "warmup": {
            "in_process": WARMUP_IN_PROCESS,
            "process": WARMUP_OTHER,
            "pty": WARMUP_OTHER,
        },
        "iterations": {
            "in_process": ITERS_IN_PROCESS,
            "process": ITERS_OTHER,
            "pty": ITERS_OTHER,
        },
        "runs": UPDATE_RUNS,
        "stat": "median (échantillons poolés sur les runs de référence)",
        "percentiles": "nearest-rank",
        "thresholds": {
            "in_process": DEFAULT_THRESHOLDS.in_process,
            "process": DEFAULT_THRESHOLDS.process,
            "pty": DEFAULT_THRESHOLDS.pty,
            "overrides": gate::SCENARIO_THRESHOLD_OVERRIDES
                .iter()
                .map(|(name, threshold)| ((*name).to_owned(), *threshold))
                .collect::<BTreeMap<_, _>>(),
        },
    })
}

/// Racine du workspace (parent du répertoire de ce crate).
fn workspace_root() -> Option<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
}

/// Répertoire `target` effectif (respecte `CARGO_TARGET_DIR`).
fn target_dir(root: &Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"))
}

/// Binaire `nexum` préconstruit (scénarios `process`).
fn find_nexum_bin(root: &Path, profile: &str) -> Option<PathBuf> {
    let bin = target_dir(root)
        .join(profile)
        .join(format!("nexum{}", std::env::consts::EXE_SUFFIX));
    bin.exists().then_some(bin)
}

fn git_commit(root: &Path) -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(root)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn print_list() {
    println!(
        "scénarios de bench — in_process : warmup {WARMUP_IN_PROCESS} + {ITERS_IN_PROCESS} itérations ; \
         process/pty : warmup {WARMUP_OTHER} + {ITERS_OTHER} itérations ; --update : {UPDATE_RUNS} runs"
    );
    for d in scenarios::SCENARIOS {
        println!(
            "  {:<15} {:<11} smoke={:<5} {}",
            d.name,
            d.class.label(),
            if d.smoke { "oui" } else { "non" },
            d.description
        );
    }
}

/// Nettoie le répertoire temporaire du bench en sortie de fonction (y
/// compris sur erreur).
struct TempCleanup(PathBuf);

impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let update = args.iter().any(|a| a == "--update");
    let smoke = args.iter().any(|a| a == "--smoke");
    let list = args.iter().any(|a| a == "--list");

    let Some(root) = workspace_root() else {
        eprintln!("erreur : racine du workspace introuvable");
        return ExitCode::from(2);
    };
    let env = EnvInfo::detect();
    let is_ci = std::env::var("CI").is_ok();
    let require = std::env::var("NEXUM_BENCH_REQUIRE_BASELINE").is_ok_and(|v| v == "1");

    if list {
        print_list();
        return ExitCode::SUCCESS;
    }
    if update && is_ci {
        eprintln!("erreur : --update refusé en CI (le gate ne réécrit jamais la baseline)");
        return ExitCode::from(2);
    }
    if update && smoke {
        eprintln!(
            "erreur : --update incompatible avec --smoke (une baseline partielle écraserait la référence)"
        );
        return ExitCode::from(2);
    }

    let defs: Vec<scenarios::ScenarioDef> = scenarios::SCENARIOS
        .iter()
        .filter(|d| !smoke || d.smoke)
        .cloned()
        .collect();
    if defs.is_empty() {
        eprintln!("erreur : 0 scénario — gate vide (NX-077)");
        return ExitCode::from(2);
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("erreur : runtime tokio : {e}");
            return ExitCode::from(2);
        }
    };
    rt.block_on(run_inner(&root, &env, &defs, update, smoke, is_ci, require))
}

/// Un scénario mesuré (avant décision) : statistiques poolées sur les runs.
struct BenchResult {
    def: scenarios::ScenarioDef,
    median: f64,
    iqr: Option<f64>,
    min: f64,
    max: f64,
    p95: Option<f64>,
    p99: Option<f64>,
    n: usize,
    outliers: Vec<f64>,
    cpu_pct: Option<f64>,
    rss_start_mb: Option<f64>,
    rss_end_mb: Option<f64>,
    rss_peak_mb: Option<f64>,
    runs: Vec<f64>,
    decision: gate::Decision,
    /// Nombre d'itérations par run (pour la baseline).
    iterations: u32,
}

async fn run_inner(
    root: &Path,
    env: &EnvInfo,
    defs: &[scenarios::ScenarioDef],
    update: bool,
    smoke: bool,
    is_ci: bool,
    require: bool,
) -> ExitCode {
    let baseline_path = root.join("bench").join("baseline.json");
    let loaded = baseline::load(&baseline_path);

    let tmp = std::env::temp_dir().join(format!("nexum-bench-{}", std::process::id()));
    if let Err(e) = std::fs::create_dir_all(&tmp) {
        eprintln!("erreur : répertoire temporaire {tmp:?} : {e}");
        return ExitCode::from(2);
    }
    let _cleanup = TempCleanup(tmp.clone());
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let nexum_bin = find_nexum_bin(root, profile);
    if nexum_bin.is_none() && defs.iter().any(|d| d.class == BenchClass::Process) {
        eprintln!(
            "note : binaire `nexum` absent dans {:?} — les scénarios `process` échoueront \
             (cargo build --release -p nexum-cli)",
            target_dir(root).join(profile)
        );
    }
    let ctx = scenarios::BenchCtx { tmp, nexum_bin };

    let loaded_baseline: Option<Baseline> = match &loaded {
        Ok(b) => Some(b.clone()),
        Err(e) => {
            if update {
                match e {
                    LoadError::Missing | LoadError::LegacyEmpty => None,
                    _ => {
                        eprintln!(
                            "erreur : {e} — --update refusé (une baseline invalide ou non migrable \
                             n'est jamais réinitialisée silencieusement)"
                        );
                        return ExitCode::from(2);
                    }
                }
            } else {
                match e {
                    LoadError::Missing | LoadError::LegacyEmpty => {
                        eprintln!(
                            "warning : {e} — mesure sans décision ; créer la baseline avec `xtask bench --update`"
                        );
                        if is_ci {
                            eprintln!(
                                "erreur : CI — la baseline commitée est requise (NX-077) ; le gate ne s'auto-passe plus"
                            );
                            return ExitCode::from(1);
                        }
                        None
                    }
                    LoadError::LegacyNonEmpty | LoadError::Invalid(_) => {
                        eprintln!("erreur : {e}");
                        return ExitCode::from(2);
                    }
                }
            }
        }
    };

    let env_key = env.key();
    let env_base: Option<&EnvBaseline> = loaded_baseline
        .as_ref()
        .and_then(|b| b.environments.get(&env_key));
    let no_env_baseline = env_base.is_none();
    if no_env_baseline && !update {
        let envs: Vec<String> = loaded_baseline
            .as_ref()
            .map(|b| b.environments.keys().cloned().collect())
            .unwrap_or_default();
        eprintln!(
            "note : aucune baseline pour l'environnement {env_key} (présentes : {envs:?}) — \
             mesures enregistrées, aucune décision de régression. Pour activer le gate sur cet \
             environnement : générer une baseline (`xtask bench --update`) et la committer."
        );
    }

    let thresholds = DEFAULT_THRESHOLDS;
    let runs = if update { UPDATE_RUNS } else { 1 };
    let mode = if smoke { "smoke" } else { "reference" };
    let mut results: Vec<BenchResult> = Vec::new();
    let mut execution_error: Option<String> = None;

    for def in defs {
        let (warmup, iters) = protocol_for(def.class);
        let mut run_medians: Vec<f64> = Vec::new();
        let mut all: Vec<f64> = Vec::new();
        let mut cpu_pct = None;
        let mut rss_start_mb = None;
        let mut rss_end_mb = None;
        let mut rss_peak_mb: Option<f64> = None;
        for _round in 0..runs {
            match scenarios::measure_scenario(&ctx, def.name, warmup, iters).await {
                Ok(m) => {
                    if let Some(med) = m.median_ms() {
                        run_medians.push(med);
                    }
                    all.extend_from_slice(&m.values);
                    cpu_pct = m.cpu_pct;
                    if rss_start_mb.is_none() {
                        rss_start_mb = m.rss_start_mb;
                    }
                    rss_end_mb = m.rss_end_mb;
                    if let Some(p) = m.rss_peak_mb {
                        rss_peak_mb = Some(rss_peak_mb.map_or(p, |cur| cur.max(p)));
                    }
                }
                Err(e) => {
                    execution_error = Some(format!("{} : {e}", def.name));
                    break;
                }
            }
        }
        if all.is_empty() {
            if execution_error.is_none() {
                execution_error = Some(format!("{} : aucun échantillon", def.name));
            }
            continue;
        }
        all.sort_by(f64::total_cmp);
        let Some(median) = stats::median(&all) else {
            continue;
        };
        let base = env_base
            .and_then(|e| e.benchmarks.get(def.name))
            .map(|b| (b.median, b.iqr));
        let decision = gate::decide(def.class, def.name, median, base, &thresholds);
        println!(
            "  {:<15} {:<11} {:>10.3} ms (n={})",
            def.name,
            def.class.label(),
            median,
            all.len()
        );
        results.push(BenchResult {
            def: *def,
            median,
            iqr: stats::iqr(&all),
            min: all[0],
            max: all[all.len() - 1],
            p95: stats::percentile(&all, 95.0),
            p99: stats::percentile(&all, 99.0),
            n: all.len(),
            outliers: stats::tukey_outliers(&all),
            cpu_pct,
            rss_start_mb,
            rss_end_mb,
            rss_peak_mb,
            runs: run_medians,
            decision,
            iterations: iters,
        });
    }

    // Scénarios sans référence alors qu'une baseline existe pour cet
    // environnement : couverture incomplète (jamais un vert silencieux).
    let coverage_gaps: Vec<String> = if env_base.is_some() {
        results
            .iter()
            .filter(|r| r.decision.verdict == Verdict::NoBaseline)
            .map(|r| r.def.name.to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let missing_refs: Vec<String> = defs
        .iter()
        .map(|d| d.name)
        .filter(|n| !results.iter().any(|r| r.def.name == *n))
        .map(str::to_owned)
        .collect();

    // Rapport (écrit même en cas d'erreur : traçabilité).
    let reports: Vec<ScenarioReport> = results
        .iter()
        .map(|r| {
            let verdict = match r.decision.verdict {
                Verdict::Pass => "pass",
                Verdict::Regression => "regression",
                Verdict::NoBaseline => "no-baseline",
            };
            ScenarioReport {
                name: r.def.name.to_owned(),
                class: r.def.class.label(),
                description: r.def.description,
                unit: "ms",
                median: r.median,
                p95: r.p95,
                p99: r.p99,
                min: r.min,
                max: r.max,
                iqr: r.iqr,
                n: r.n,
                outliers: r.outliers.clone(),
                cpu_pct: r.cpu_pct,
                rss_start_mb: r.rss_start_mb,
                rss_end_mb: r.rss_end_mb,
                rss_peak_mb: r.rss_peak_mb,
                baseline_median: r.decision.baseline,
                delta_pct: r.decision.delta_pct,
                verdict,
            }
        })
        .collect();
    let regressions: Vec<String> = results
        .iter()
        .filter(|r| r.decision.verdict == Verdict::Regression)
        .map(|r| {
            format!(
                "{} : {:+.1} % (courant {:.1} ms / baseline {:.1} ms, seuil ×{})",
                r.def.name,
                r.decision.delta_pct.unwrap_or(0.0),
                r.decision.current,
                r.decision.baseline.unwrap_or(0.0),
                thresholds.for_scenario(r.def.class, r.def.name)
            )
        })
        .collect();
    // `pass` n'est jamais vrai sans référence pour l'environnement courant :
    // une mesure sans baseline est une observation, pas une validation.
    let summary = json!({
        "pass": regressions.is_empty()
            && coverage_gaps.is_empty()
            && missing_refs.is_empty()
            && execution_error.is_none()
            && !no_env_baseline,
        "regressions": regressions,
        "coverage_gaps": coverage_gaps,
        "missing_scenarios": missing_refs,
        "execution_error": execution_error,
        "no_env_baseline": no_env_baseline,
        "mode": mode,
        "runs": runs,
    });
    let report_path = root.join("target").join("bench").join("report.json");
    if let Err(e) = report::write(
        &report_path,
        env,
        mode,
        &git_commit(root),
        &reports,
        summary,
    ) {
        eprintln!("warning : rapport non écrit {report_path:?} : {e}");
    }

    if let Some(e) = execution_error {
        eprintln!("erreur : exécution de scénario : {e}");
        eprintln!("       rapport : {report_path:?}");
        return ExitCode::from(1);
    }
    if !missing_refs.is_empty() {
        eprintln!(
            "erreur : scénarios non mesurés : {} — rapport incomplet, baseline non écrite",
            missing_refs.join(", ")
        );
        return ExitCode::from(1);
    }

    if update {
        let mut bl = loaded_baseline.unwrap_or(Baseline {
            version: 2,
            generated_at: String::new(),
            git_commit: String::new(),
            protocol: json!({}),
            environments: BTreeMap::new(),
        });
        let mut benchmarks = BTreeMap::new();
        for r in &results {
            benchmarks.insert(
                r.def.name.to_owned(),
                BenchEntry {
                    unit: "ms".to_owned(),
                    median: r.median,
                    iqr: r.iqr.unwrap_or(0.0),
                    min: r.min,
                    max: r.max,
                    iterations: r.iterations,
                    runs: r.runs.clone(),
                },
            );
        }
        bl.protocol = protocol_json();
        bl.upsert_environment(
            env_key.clone(),
            EnvBaseline {
                env: env.to_json(),
                benchmarks,
            },
        );
        bl.generated_at = report::now_utc();
        bl.git_commit = git_commit(root);
        if let Err(e) = baseline::save(&baseline_path, &bl) {
            eprintln!("erreur : écriture de la baseline {baseline_path:?} : {e}");
            return ExitCode::from(2);
        }
        println!(
            "bench : baseline v2 écrite {baseline_path:?} (env {env_key}, {} scénarios, \
             environnements préservés : {}) — à committer après revue",
            results.len(),
            bl.environments
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
        return ExitCode::SUCCESS;
    }

    // Affichage final + code de sortie.
    if !regressions.is_empty() {
        eprintln!(
            "bench : ÉCHEC — {} régression(s) : {}",
            regressions.len(),
            regressions.join(" | ")
        );
        eprintln!("       rapport : {report_path:?}");
        return ExitCode::from(1);
    }
    if !coverage_gaps.is_empty() {
        eprintln!(
            "bench : ÉCHEC — baseline incomplète pour {env_key} : {} scénario(s) sans référence : {}",
            coverage_gaps.len(),
            coverage_gaps.join(", ")
        );
        eprintln!("       régénérer la baseline avec `xtask bench --update` puis la committer");
        return ExitCode::from(1);
    }
    if no_env_baseline {
        println!(
            "bench : SANS DÉCISION (aucune baseline pour {env_key}) — {} scénarios mesurés, \
             rapport {report_path:?}",
            results.len()
        );
        if require {
            eprintln!(
                "erreur : NEXUM_BENCH_REQUIRE_BASELINE=1 mais aucune baseline pour {env_key}"
            );
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    println!(
        "bench : PASSE — {} scénario(s), 0 régression, rapport {report_path:?}",
        results.len()
    );
    ExitCode::SUCCESS
}
