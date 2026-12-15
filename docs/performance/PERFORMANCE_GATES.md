# Gates de performance — architecture, seuils et CI

**Mission** : Performance Engineering V1  
**Date** : 15/12/2026  
**Code** : `xtask/src/bench/` (`mod.rs`, `baseline.rs`, `measure.rs`, `scenarios.rs`, `stats.rs`,
`gate.rs`, `report.rs`, `envinfo.rs`) ; `xtask/tests/bench_guardrails.rs`.

## 1. Architecture des benchmarks

- **Commande unique** : `cargo run --release -p xtask -- bench [--update] [--smoke] [--list]`.
  Le profil **release** est obligatoire pour comparer à la baseline release (`lto = "thin"`).
  `cargo run -p xtask -- bench` en debug produit un profil `debug` (clé d'environnement
  différente, aucune comparaison à la baseline release).
- **Modules** :
  - `scenarios.rs` : registre de 21 scénarios (`in_process`, `process`, `pty`), fixtures
    déterministes sans réseau, provider mock ;
  - `measure.rs` : harness setup hors chrono → warmup + itérations mesurées → médiane, CPU/RSS
    via `sysinfo` ; nettoyage des répertoires temporaires par `Drop` ; respect de
    `CARGO_TARGET_DIR` pour trouver le binaire `nexum` ;
  - `stats.rs` : médiane, percentiles nearest-rank, IQR, outiers de Tukey (signalés, jamais
    supprimés) ;
  - `gate.rs` : seuils par classe + surcharges nominatives + double garde IQR ;
  - `baseline.rs` : lecture/validation/écriture baseline v2 + migration v1 ;
  - `report.rs` : rapport machine `target/bench/report.json` à chaque exécution (écrit même en
    cas d'erreur d'exécution) ;
  - `envinfo.rs` : métadonnées d'environnement (OS, arch, CPU, CPU logiques, `rustc`, profil).
- **Binaire `nexum`** : les scénarios `process` (`cli_cold`, `cli_warm`) spawnent
  `target/{profile}/nexum` (ou `$CARGO_TARGET_DIR/{profile}/nexum`). Il doit être préconstruit
  (`cargo build --release -p nexum-cli`) — `xtask` ne dépend pas de `nexum-cli`.
- **Rapport** : `target/bench/report.json` contient `generated_at`, `git_commit`, `mode`
  (`reference` ou `smoke`), `environment`, `scenarios[]` (median, p95, p99, min, max, iqr, n,
  outliers, cpu_pct, rss_start/end/peak, baseline_median, delta_pct, verdict) et `summary`
  (`pass`, `regressions`, `coverage_gaps`, `missing_scenarios`, `execution_error`,
  `no_env_baseline`, `mode`, `runs`).

## 2. Format des baselines

Fichier : `bench/baseline.json` (commité à la racine), format **v2** :

```json
{
  "version": 2,
  "generated_at": "2026-12-15T17:00:18Z",
  "git_commit": "8538086",
  "protocol": {
    "warmup": { "in_process": 3, "process": 1, "pty": 1 },
    "iterations": { "in_process": 21, "process": 11, "pty": 11 },
    "runs": 3,
    "stat": "median (échantillons poolés sur les runs de référence)",
    "percentiles": "nearest-rank",
    "thresholds": {
      "in_process": 1.1, "process": 1.25, "pty": 1.5,
      "overrides": { "repo_map": 1.35, "redact_1mb": 1.35 }
    }
  },
  "environments": {
    "windows-x86_64-release": {
      "env": { "os": "windows", "arch": "x86_64", "cpu": "…", "logical_cpus": 12,
               "rustc": "1.98.1", "profile": "release" },
      "benchmarks": {
        "turn_simple": { "unit": "ms", "median": 4.883, "iqr": 0.269, "min": 4.599,
                         "max": 5.498, "iterations": 21, "runs": [4.778, 4.962, 4.869] }
      }
    }
  }
}
```

- **Clé d'environnement** : `{os}-{arch}-{profile}` (ex. `windows-x86_64-release`,
  `linux-x86_64-release`).
- **Migration v1** : v1 vide (`"benchmarks": {}`) ⇒ traitée comme « aucune baseline »
  (`LegacyEmpty`) ; v1 non vide ⇒ non migrable (`LegacyNonEmpty`), refusée par `--update` et en
  lecture (pas de reset silencieux).
- **Écriture** : `--update` est l'unique voie d'écriture. Il refuse :
  - en CI (`CI` défini) → exit 2 ;
  - combiné à `--smoke` → exit 2 ;
  - une baseline invalide ou v1 non vide → exit 2.
- **Préservation** : `--update` remplace uniquement l'environnement courant via
  `Baseline::upsert_environment` ; les autres environnements de `environments` sont conservés
  (test unitaire `upsert_preserves_other_environments`).
- **Métadonnées** : `env` est informatif ; la comparabilité est verrouillée par la clé. Les
  `runs` (médianes brutes des 3 runs) sont archivés pour traçabilité.

## 3. Comparaison des environnements

- **Une baseline n'est jamais réutilisée pour un autre environnement** : la clé
  `{os}-{arch}-{profile}` doit correspondre exactement. La baseline Windows n'est **jamais**
  comparée à des mesures Linux.
- **Limite de la clé** : `{os}-{arch}-{profile}` ne contient pas le CPU, la RAM ni le build OS.
  Deux machines Windows `x86_64` partagent donc `windows-x86_64-release` alors que leurs temps
  peuvent différer. La baseline Windows V1 est liée à la machine de référence (Ryzen 5 7600X,
  Windows 11 26200) ; ne pas l'utiliser telle quelle sur un runner GitHub Windows ou une autre
  machine sans validation dédiée. Pour un futur besoin multi-machines, envisager une clé
  enrichie (v3) plutôt que de réutiliser une baseline incomparable.
- **Linux** : aucune baseline Linux n'est commitée. Le job ubuntu mesure en mode observation
  (voir § 8). Procédure pour produire une baseline Linux reproductible :
  1. utiliser un environnement Ubuntu de référence stable (idéalement même image/runner que la
     CI, CPU comparable, ou documenter le CPU) ;
  2. installer la même toolchain (ou noter la version exacte : ici `rustc 1.98.1`) ;
  3. `cargo build --release -p nexum-cli` (binaire `nexum` requis par `process`) puis
     `cargo run --release -p xtask -- bench --update` **hors CI** (`CI` non défini) ;
  4. vérifier que `bench/baseline.json` contient `linux-x86_64-release` avec 21 scénarios,
     sans écraser `windows-x86_64-release` ;
  5. exécuter 3 runs de contrôle sans `--update` et documenter la variabilité ;
  6. committer la baseline après revue, puis seulement envisager d'activer
     `NEXUM_BENCH_REQUIRE_BASELINE=1` pour la CI.
  - État local : WSL Ubuntu est présent mais **Rust n'y est pas installé** (`cargo`/`rustc`
    absents) ; la procédure n'a pas été exécutée et aucun résultat Linux n'est inventé.

## 4. Seuils de régression

Le seuil historique **±5 % uniforme** (documentaire, issu de l'audit) est **rejeté** comme
seuil unique : la campagne de variabilité Windows V1 a montré des écarts inter-run de +9,8 %
(`cli_warm`/`redact_1mb` selon campagne) à +21,9 % (`redact_1mb`), et même des scénarios
réputés stables à +3–5 %. Un ±5 % produirait des faux positifs récurrents.

Seuils par classe (`DEFAULT_THRESHOLDS`, `gate.rs`) :

| Classe | Seuil | Justification |
|---|---:|---|
| `in_process` | ×1.10 | crates liées, majorité des scénarios stables (< 5 % d'écart observé) |
| `process` | ×1.25 | spawn du binaire `nexum`, page cache/antivirus ; max observé ~3–10 % |
| `pty` | ×1.50 | ConPTY/ptmx, coût OS dominant ; médiane très stable mais extrêmes ponctuels |

Surcharges nominatives (`SCENARIO_THRESHOLD_OVERRIDES`) :

| Scénario | Seuil | Raison mesurée |
|---|---:|---|
| `repo_map` | ×1.35 | dérive inter-run observée jusqu'à +18,7 % (campagne initiale), +9,6 % (campagne finale) |
| `redact_1mb` | ×1.35 | mesure ~1,7 ms, dérive jusqu'à +21,9 % (campagne initiale), +9,8 % (finale) |

Les surcharges ne s'appliquent **qu'aux scénarios nommés** : les autres scénarios in-process
restent à ×1.10. Elles devront être réévaluées après optimisation (ne pas élargir un seuil pour
masquer une régression).

**Double garde IQR** : même si le seuil de classe/nominatif est dépassé, une régression n'est
déclarée que si :

```
(current − baseline) > max(2 × IQR_baseline, 1 % × baseline)
```

Une baseline bruitée ne déclenche donc pas sur du bruit ; une baseline stable détecte un écart
au-delà de `10 %` (ou du seuil surchargé) et du plancher de bruit. Les tests unitaires de
`gate.rs` couvrent absence de baseline, seuil exact (`110` = passe), régression, garde IQR,
seuils par classe et surcharge nominative.

## 5. Gestion de la variabilité

- **Warmup** : 3 itérations jetées (`in_process`), 1 (`process`/`pty`) ; page cache, migrations,
  warmup allocateur.
- **Itérations** : 21 (`in_process`) / 11 (`process`/`pty`) par run.
- **Baseline** : 3 runs poolés (`n = 63` / `n = 33`) ; la médiane poolée est la référence ; les
  médianes des runs sont conservées pour audit.
- **Contrôles** : le gate ne fait qu'un run par scénario (n = 21/11) ; pour une mesure de
  variabilité, exécuter plusieurs fois sans `--update` et comparer les médianes/écarts.
- **Outliers** : les bornes de Tukey sont calculées et listées dans le rapport ; les outiers ne
  sont **jamais** supprimés (masquer un outier pourrait masquer une régression ou une instabilité).
- **p95 / p99** : nearest-rank. Conséquence : avec `n = 11` (process/pty), `p95 = p99 = max` ;
  avec `n = 21`, `p99 = max`. Un outier OS ponctuel (ex. `turn_shell` 401 ms, `recovery` p99
  84 ms) domine donc ces percentiles ; les décisions du gate portent sur la médiane.
- **CPU indisponible** : `cpu_pct` est `null` si la fenêtre du batch est inférieure à
  `MINIMUM_CPU_UPDATE_INTERVAL` de `sysinfo`. C'est le cas de `redact_100kb` et `redact_1mb`
  (mesures trop courtes). La valeur manquante reste `null` dans le rapport ; elle n'est **jamais**
  convertie en 0.
- **RSS** : `rss_start_mb`, `rss_end_mb`, `rss_peak_mb` mesurent le processus `xtask` uniquement
  (échantillons hors chrono). Le RSS de l'enfant `nexum` des scénarios `process` n'est pas
  capturé.
- **Allocations** : non instrumentées (`unsafe` interdit par les lints du workspace).

## 6. Conditions de validation

Le rapport (`target/bench/report.json`) n'a `summary.pass = true` que si **toutes** ces
conditions sont réunies :

1. `regressions` vide ;
2. `coverage_gaps` vide (aucun scénario mesuré sans référence alors qu'une baseline existe pour
   l'environnement) ;
3. `missing_scenarios` vide (aucun scénario défini non mesuré) ;
4. `execution_error` absent ;
5. `no_env_baseline = false` (une baseline existe pour l'environnement courant).

Une mesure sans baseline pour l'environnement produit `summary.pass = false` et
`verdict = "no-baseline"` pour chaque scénario : c'est une **observation**, jamais un `PASS`.

Codes de sortie de `xtask bench` :

| Code | Signification |
|---:|---|
| `0` | gate vert (toutes conditions ci-dessus réunies), ou observation sans baseline (skip explicite signalé, sauf `NEXUM_BENCH_REQUIRE_BASELINE=1`) |
| `1` | régression détectée, scénario en échec d'exécution, baseline incomplète/absente avec référence requise |
| `2` | erreur de configuration : baseline invalide/non migrable, `--update` en CI ou avec `--smoke`, 0 scénario, erreur runtime/écriture |

Messages : `bench : PASSE — …`, `bench : ÉCHEC — …`, `bench : SANS DÉCISION (aucune baseline
pour <env>) — …` ; le rapport est écrit dans tous les cas (sauf erreur de configuration avant
mesure).

## 7. Gestion des scénarios manquants

- **Scénario non mesuré** (erreur d'exécution ou absence de résultat) : `missing_scenarios`
  non vide → exit 1, message « scénarios non mesurés : … », baseline non écrite.
- **Scénario mesuré sans entrée dans la baseline** de l'environnement : verdict
  `NoBaseline` → `coverage_gaps` non vide → exit 1, message « baseline incomplète pour <env> :
  N scénario(s) sans référence : … », invitation à régénérer avec `--update` et committer.
- **Aucune baseline pour l'environnement** : mode observation explicite (`SANS DÉCISION`, exit
  0) ; `summary.pass = false` ; si `NEXUM_BENCH_REQUIRE_BASELINE=1` (CI ou local) → exit 1.
- **Baseline absente ou v1 vide** : en CI → exit 1 (la baseline commitée est requise) ; hors CI
  → mesure sans décision (warning explicite). En `--update`, une v1 vide est acceptée pour
  créer la v2.
- **`--smoke`** : sous-ensemble déterministe (12 scénarios sans spawn) ; ne sert pas à générer
  une baseline (`--update --smoke` refusé) ; utile pour vérifier rapidement les garde-fous.
- **Clippy/fmt/bench** : la CI ubuntu exécute le bench ; un scénario `process` échouera si le
  binaire `nexum` release n'a pas été construit (étape ajoutée dans `ci.yml`).

## 8. Comportement en CI

`.github/workflows/ci.yml` :

| Job | Étapes | Bench |
|---|---|---|
| `ci` (`ubuntu-latest`) | build, clippy, fmt, test, **build release `nexum-cli`**, bench release, TCK, evals, lint-prompt | **mode observation** : aucune baseline Linux commitée → `SANS DÉCISION`, exit 0, rapport `pass=false` ; `NEXUM_BENCH_REQUIRE_BASELINE` non activé |
| `windows` | build, tests NTFS/PTY/TUI/e2e, TCK stdio | **pas de bench en CI** : le runner windows-latest a un CPU différent de la machine de référence et la clé `windows-x86_64-release` ne les distingue pas ; le gate Windows est exécuté/validé localement contre la baseline commitée |

- La CI **ne compare jamais** des mesures Linux à la baseline Windows (`env_key` ≠
  `windows-x86_64-release` → `no_env_baseline`).
- Aucun échec artificiel n'est activé pour Linux : `NEXUM_BENCH_REQUIRE_BASELINE` reste désactivé
  tant qu'une baseline Linux de référence n'est pas commitée et validée.
- Une baseline absente n'est **jamais** présentée comme une validation des performances :
  `summary.pass=false`, message `SANS DÉCISION`.
- Côté Windows local, la baseline est chargée (`windows-x86_64-release`), les régressions
  produisent exit 1 et un message explicite.

### Activation progressive des gates

| Étape | État actuel | Conditions de passage à l'étape suivante |
|---|---|---|
| 0 — Observation | Linux CI mesure sans référence ; Windows mesure contre baseline commitée localement | — |
| 1 — Référence Windows | `bench/baseline.json` v2 `windows-x86_64-release` commitée ; 3 contrôles verts | déjà atteinte |
| 2 — Référence Linux | baseline `linux-x86_64-release` non fournie | générer sur Ubuntu de référence, 3 contrôles verts, documenter variabilité et seuils |
| 3 — Gate bloquant multi-env | `NEXUM_BENCH_REQUIRE_BASELINE=1` non activé | baselines par environnement validées + portabilité des seuils vérifiée ; activer alors `NEXUM_BENCH_REQUIRE_BASELINE=1` en CI (et éventuellement un bench Windows dédié sur machine identique) |

## 9. Garde-fous testés

- Tests unitaires : `xtask/src/bench/baseline.rs` (roundtrip v2, v1 vide/non vide, JSON invalide,
  version inconnue, `upsert_preserves_other_environments`), `gate.rs` (verdicts, seuils par
  classe, surcharge nominative, garde IQR), `stats.rs`, `measure.rs`, `scenarios.rs`.
- Tests d'intégration : `xtask/tests/bench_guardrails.rs` — `--update` en CI refusé (exit 2,
  baseline inchangée), `--update --smoke` refusé (exit 2).
- Vérifications manuelles destructives évitées (fixtures avec backup/restauration, hash vérifié) :
  baseline invalide refusée en `--update` (exit 2) ; environnement sans baseline → observation
  exit 0, `summary.pass=false`, `no_env_baseline=true` ; `NEXUM_BENCH_REQUIRE_BASELINE=1` →
  exit 1 ; scénario retiré d'une baseline → `coverage_gaps` → exit 1.
