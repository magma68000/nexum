# Baseline de performance — Windows V1

**Mission** : Performance Engineering V1 — Baseline, CI, Documentation & Publication  
**Branche** : `perf/nexum-performance-baseline-v1` (base `8538086`)  
**Date de campagne** : 15/12/2026 (UTC)  
**Fichier de référence** : [`bench/baseline.json`](../../bench/baseline.json) — format v2

## 1. Statut de la baseline

**Statut : BASELINE WINDOWS VALIDÉE pour l'environnement `windows-x86_64-release`.**

- 21 scénarios couverts, 3 runs de référence poolés (`n = 63` in-process, `n = 33` process/pty).
- 3 runs de contrôle consécutifs sans `--update` contre la baseline finale : **3/3 `PASSE`, 0 régression**.
- Garde-fous vérifiés (refus en CI, refus de baseline invalide, absence de `PASS` sans référence,
  `NEXUM_BENCH_REQUIRE_BASELINE=1`, scénario sans référence).

**Limite de couverture** : une seule plateforme est validée. Aucune baseline Linux/macOS n'existe ;
le job ubuntu de la CI mesure en **mode observation** (`SANS DÉCISION`), sans comparaison croisée
avec la baseline Windows. Une baseline Windows ne constitue **pas** une couverture multiplateforme.

## 2. Environnement de mesure

| Élément | Valeur |
|---|---|
| OS | Windows 11 Professionnel, build 10.0.26200 |
| Architecture | `x86_64` |
| CPU | AMD Ryzen 5 7600X 6-Core Processor |
| CPU logiques | 12 |
| Compilateur | `rustc 1.98.1 (48a229cea 2026-09-01)` |
| Cargo | `cargo 1.98.1 (797e8a9bc 2026-08-05)` |
| Profil | `release` (`lto = "thin"` dans `Cargo.toml`) |
| Clé d'environnement | `windows-x86_64-release` |
| Machine | poste de développement local (pas un runner CI) |

La clé d'environnement `{os}-{arch}-{profile}` est la clé de comparabilité minimale. Elle ne
contient ni le CPU, ni la RAM, ni le build OS : une autre machine Windows `x86_64` partage la
même clé. Voir `PERFORMANCE_GATES.md` pour cette limite de comparabilité.

## 3. Méthodologie

- **Séparation setup / mesure** : chaque itération prépare un état neuf hors chrono (store
  temporaire, fixtures, pré-remplissage d'historique, spawn de chauffe), puis seule l'opération
  cible est chronométrée par `Instant::now()`.
- **Warmup jeté** : 3 itérations pour les scénarios `in_process`, 1 pour `process` et `pty`.
- **Itérations mesurées** : 21 pour `in_process`, 11 pour `process` et `pty`.
- **Runs de référence** (`--update`) : 3 runs par scénario, échantillons poolés (médiane, IQR,
  min, max sur `n = 63` ou `n = 33`) ; les médianes brutes des 3 runs sont archivées.
- **Statistique primaire** : médiane. Les percentiles sont nearest-rank (`p95`, `p99`). Les
  outiers de Tukey sont signalés dans `target/bench/report.json`, jamais supprimés.
- **CPU / RSS** : `sysinfo` 0.33, échantillons hors chrono. Le CPU est `null` (JSON `null`, jamais
  0) quand la fenêtre du batch est inférieure à `MINIMUM_CPU_UPDATE_INTERVAL`. Le RSS mesure le
  processus `xtask` (début / pic / fin), pas le processus enfant des scénarios `process`.
- **Provider** : `MockProvider` sans latence ni réseau → mesures **harness-only** ; le modèle réel
  et le réseau ne sont pas mesurés.
- **Allocations** : non instrumentées (un allocateur global exigerait `unsafe`, interdit par les
  lints du workspace).
- **Commande de référence** :
  - génération : `cargo build --release -p xtask -p nexum-cli` puis
    `.\target\release\xtask.exe bench --update` ;
  - contrôle : `.\target\release\xtask.exe bench` (écrit `target/bench/report.json`).

## 4. Scénarios (21)

| # | Scénario | Classe | Smoke | Description |
|---:|---|---|---:|---|
| 1 | `store_ops` | in_process | oui | 14 round-trips store par session ×2 (session, seq, message, budget, charge) |
| 2 | `next_seq` | in_process | oui | 200 allocations de seq (3× MAX + upsert) — ms par lot de 200 |
| 3 | `session_init` | in_process | oui | création de session + début/fin de tour (3 round-trips store) |
| 4 | `turn_simple` | in_process | oui | tour complet, provider mock, sans outil |
| 5 | `turn_tools1` | in_process | oui | tour avec 1 lecture fs (référence de parallélisme) |
| 6 | `turn_tools4` | in_process | oui | tour avec 4 lectures fs parallélisées (`READ_PARALLELISM`) |
| 7 | `turn_shell` | pty | non | tour avec 1 appel shell (coût PTY/ConPTY dominant) |
| 8 | `history_1k` | in_process | oui | tour avec 1 000 messages d'historique pré-remplis (fenêtre 1M) |
| 9 | `history_10k` | in_process | non | tour avec 10 000 messages d'historique pré-remplis (fenêtre 1M) |
| 10 | `compaction` | in_process | oui | tour déclenchant la compaction auto (fenêtre 10k, 400 messages → seuil auto) |
| 11 | `long_turn` | in_process | oui | tour long : 12 itérations d'appels d'outils puis réponse finale |
| 12 | `repo_map` | in_process | oui | `context_block` sur repo synthétique (200 fichiers `.rs`, 16 k symboles) |
| 13 | `redact_100kb` | in_process | oui | redaction (8 regex) de 100 Ko de texte sain |
| 14 | `redact_1mb` | in_process | non | redaction (8 regex) de 1 Mo de texte sain |
| 15 | `acp_turn` | in_process | oui | échange ACP complet en mémoire (initialize → session/new → session/prompt) |
| 16 | `concurrency_1` | in_process | non | 1 tour mock (référence pour la dégradation multi-sessions) |
| 17 | `concurrency_4` | in_process | non | 4 tours parallèles sur un même store (dégradation vs `concurrency_1`) |
| 18 | `swarm_board` | in_process | non | board swarm : 8 membres × `posts_for` sur 100 posts (couche données) |
| 19 | `recovery` | in_process | non | reprise après interruption : `recover_orphans` sur 1 tour + 1 outil ouverts |
| 20 | `cli_cold` | process | non | démarrage à froid : spawn `nexum run` + création store + reprise orphelins |
| 21 | `cli_warm` | process | non | démarrage à chaud : spawn `nexum run` sur store déjà initialisé |

## 5. Résultats initiaux (campagne du 16:50 UTC, avant calibrage)

Une première baseline v2 a été générée le 15/12/2026 à `16:50:34Z` (commit `8538086`) avec les
seuils par classe initiaux (`×1.10` in-process, `×1.25` process, `×1.50` pty). Les médianes
obtenues (ms) étaient :

| Scénario | Médiane initiale | Scénario | Médiane initiale |
|---|---:|---|---:|
| `store_ops` | 6.924 | `repo_map` | 14.795 |
| `next_seq` | 17.270 | `redact_100kb` | 0.143 |
| `session_init` | 6.098 | `redact_1mb` | 1.673 |
| `turn_simple` | 4.877 | `acp_turn` | 7.393 |
| `turn_tools1` | 6.056 | `concurrency_1` | 4.975 |
| `turn_tools4` | 7.823 | `concurrency_4` | 6.653 |
| `turn_shell` | 327.488 | `swarm_board` | 5.592 |
| `history_1k` | 7.323 | `recovery` | 4.398 |
| `history_10k` | 18.780 | `cli_cold` | 39.255 |
| `compaction` | 7.445 | `cli_warm` | 22.089 |
| `long_turn` | 17.637 | | |

**Ces valeurs ne sont pas la référence validée.** Trois runs de contrôle ont montré une dérive
inter-run supérieure au seuil `×1.10` sur deux scénarios in-process :

- `repo_map` : 17.560 / 15.907 / 15.160 ms → **+18,7 % / +7,5 % / +2,5 %** vs 14.795 ms ;
- `redact_1mb` : 2.039 / 1.861 / 1.815 ms → **+21,9 % / +11,3 % / +8,5 %** vs 1.673 ms.

Ces deux scénarios ont reçu une surcharge de seuil nominative `×1.35` (sans élargir la classe
in-process), puis la baseline a été régénérée avec le protocole de seuils à jour.

## 6. Résultats de référence validés (17:00 UTC)

Baseline v2 finale : `generated_at = 2026-12-15T17:00:18Z`, `git_commit = 8538086`,
environnement `windows-x86_64-release`, 21 scénarios, 3 runs.
`min`/`max` sont les extrêmes des échantillons poolés (les extrêmes ponctuels peuvent provenir
d'un ordonnancement OS/antivirus ; ils ne pilotent pas la décision).

| Scénario | Classe | Médiane (ms) | IQR (ms) | min – max (ms) | Médianes des 3 runs (ms) | Seuil |
|---|---|---:|---:|---:|---|---:|
| `store_ops` | in_process | 7.087 | 0.468 | 6.548 – 7.833 | 7.068 / 7.060 / 7.195 | ×1.10 |
| `next_seq` | in_process | 17.450 | 1.106 | 15.574 – 21.064 | 16.936 / 17.515 / 17.624 | ×1.10 |
| `session_init` | in_process | 6.166 | 0.326 | 5.769 – 158.865 | 6.295 / 6.029 / 6.159 | ×1.10 |
| `turn_simple` | in_process | 4.883 | 0.269 | 4.599 – 5.498 | 4.778 / 4.962 / 4.869 | ×1.10 |
| `turn_tools1` | in_process | 5.990 | 0.530 | 5.648 – 10.526 | 6.059 / 5.956 / 6.333 | ×1.10 |
| `turn_tools4` | in_process | 7.565 | 0.453 | 6.970 – 8.436 | 7.572 / 7.545 / 7.575 | ×1.10 |
| `turn_shell` | pty | 327.455 | 0.839 | 325.826 – 515.464 | 327.697 / 327.455 / 327.358 | ×1.50 |
| `history_1k` | in_process | 7.373 | 0.443 | 6.837 – 572.292 | 7.409 / 7.361 / 7.354 | ×1.10 |
| `history_10k` | in_process | 18.292 | 0.958 | 17.201 – 22.560 | 18.135 / 18.491 / 18.177 | ×1.10 |
| `compaction` | in_process | 7.403 | 0.594 | 6.756 – 11.812 | 7.146 / 7.408 / 7.585 | ×1.10 |
| `long_turn` | in_process | 17.699 | 0.957 | 16.600 – 22.170 | 17.816 / 17.894 / 17.592 | ×1.10 |
| `repo_map` | in_process | 14.644 | 0.861 | 13.280 – 30.139 | 14.858 / 14.604 / 14.574 | **×1.35** |
| `redact_100kb` | in_process | 0.145 | 0.008 | 0.142 – 0.183 | 0.143 / 0.147 / 0.145 | ×1.10 |
| `redact_1mb` | in_process | 1.658 | 0.194 | 1.409 – 2.234 | 1.687 / 1.446 / 1.661 | **×1.35** |
| `acp_turn` | in_process | 7.461 | 0.366 | 6.887 – 9.743 | 7.397 / 7.500 / 7.460 | ×1.10 |
| `concurrency_1` | in_process | 5.039 | 0.395 | 4.782 – 79.761 | 5.300 / 5.035 / 5.010 | ×1.10 |
| `concurrency_4` | in_process | 6.418 | 0.336 | 5.926 – 8.217 | 6.481 / 6.476 / 6.378 | ×1.10 |
| `swarm_board` | in_process | 5.501 | 0.496 | 5.109 – 392.304 | 5.366 / 5.602 / 5.518 | ×1.10 |
| `recovery` | in_process | 4.382 | 0.210 | 4.156 – 8.217 | 4.382 / 4.362 / 4.403 | ×1.10 |
| `cli_cold` | process | 39.313 | 2.237 | 37.554 – 330.154 | 40.754 / 39.021 / 38.494 | ×1.25 |
| `cli_warm` | process | 21.971 | 1.247 | 21.046 – 32.811 | 22.126 / 22.021 / 21.741 | ×1.25 |

### Percentiles et ressources — run de contrôle n°6

Valeurs relevées dans `target/bench/report.json` lors du dernier run de contrôle (le rapport
complet est régénéré à chaque exécution ; il n'est pas commité). `p95`/`p99` sont nearest-rank :
pour `n = 11` (process/pty), `p95 = p99 = max`, donc très sensibles à un outier ponctuel.

| Scénario | p95 (ms) | p99 (ms) | CPU (%) | RSS début (MiB) | RSS pic (MiB) | Outliers Tukey |
|---|---:|---:|---:|---:|---:|---:|
| `store_ops` | 7.830 | 7.862 | 18.2 | 17.49 | 21.57 | 0 |
| `next_seq` | 17.147 | 17.666 | 49.2 | 21.56 | 21.71 | 0 |
| `session_init` | 6.312 | 6.409 | 18.6 | 21.63 | 21.71 | 1 |
| `turn_simple` | 5.344 | 8.147 | 24.4 | 21.64 | 22.07 | 1 |
| `turn_tools1` | 8.587 | 9.080 | 24.0 | 21.98 | 22.75 | 2 |
| `turn_tools4` | 10.040 | 10.081 | 34.5 | 22.68 | 23.64 | 4 |
| `turn_shell` | 401.708 | 401.708 | 1.4 | 23.60 | 24.07 | 2 |
| `history_1k` | 7.918 | 8.011 | 68.9 | 24.02 | 24.69 | 0 |
| `history_10k` | 20.369 | 20.546 | 72.9 | 24.46 | 26.38 | 0 |
| `compaction` | 7.941 | 10.913 | 57.3 | 25.31 | 25.78 | 1 |
| `long_turn` | 18.671 | 20.430 | 57.8 | 25.23 | 25.30 | 2 |
| `repo_map` | 17.197 | 20.256 | 63.8 | 25.21 | 25.65 | 5 |
| `redact_100kb` | 0.168 | 0.198 | `null` | 25.66 | 25.96 | 5 |
| `redact_1mb` | 1.874 | 1.913 | `null` | 26.49 | 26.49 | 0 |
| `acp_turn` | 7.879 | 11.868 | 23.9 | 25.45 | 26.85 | 1 |
| `concurrency_1` | 5.271 | 5.341 | 22.2 | 26.69 | 26.84 | 0 |
| `concurrency_4` | 6.842 | 7.068 | 32.6 | 26.69 | 26.85 | 0 |
| `swarm_board` | 6.116 | 6.423 | 29.6 | 26.78 | 26.90 | 2 |
| `recovery` | 4.897 | 84.399 | 14.1 | 26.59 | 26.69 | 1 |
| `cli_cold` | 41.266 | 41.266 | 3.0 | 26.63 | 26.68 | 0 |
| `cli_warm` | 22.683 | 22.683 | 8.0 | 26.66 | 26.68 | 0 |

Le RSS croît au fil des scénarios (fixtures et allocations libérées non rendues au système) : il
décrit le processus `xtask` cumulé, pas l'empreinte propre de chaque scénario.

## 7. Variabilité (runs de contrôle 4 → 6, contre la baseline finale)

Trois runs de contrôle complets (sans `--update`, ~66–72 s chacun) ont produit :

| Scénario | Baseline (ms) | Contrôles 4 / 5 / 6 (ms) | Δ max vs baseline |
|---|---:|---|---:|
| `store_ops` | 7.087 | 6.776 / 7.032 / 7.176 | +1,3 % |
| `next_seq` | 17.450 | 15.799 / 16.045 / 15.941 | −8,0 % |
| `session_init` | 6.166 | 6.175 / 6.123 / 6.118 | +0,1 % |
| `turn_simple` | 4.883 | 4.807 / 4.842 / 5.006 | +2,5 % |
| `turn_tools1` | 5.990 | 6.040 / 5.981 / 6.137 | +2,5 % |
| `turn_tools4` | 7.565 | 7.518 / 7.952 / 7.853 | +5,1 % |
| `turn_shell` | 327.455 | 327.445 / 327.932 / 327.622 | +0,1 % |
| `history_1k` | 7.373 | 7.217 / 7.161 / 7.441 | +0,9 % |
| `history_10k` | 18.292 | 18.102 / 18.451 / 18.944 | +3,6 % |
| `compaction` | 7.403 | 7.404 / 7.392 / 7.309 | 0,0 % |
| `long_turn` | 17.699 | 17.386 / 17.468 / 17.346 | −1,3 % |
| `repo_map` | 14.644 | 16.045 / 15.415 / 15.661 | **+9,6 %** |
| `redact_100kb` | 0.145 | 0.146 / 0.143 / 0.143 | +0,8 % |
| `redact_1mb` | 1.658 | 1.820 / 1.785 / 1.768 | **+9,8 %** |
| `acp_turn` | 7.461 | 7.418 / 7.419 / 7.407 | −0,6 % |
| `concurrency_1` | 5.039 | 4.989 / 4.914 / 4.983 | −1,0 % |
| `concurrency_4` | 6.418 | 6.583 / 6.434 / 6.550 | +2,6 % |
| `swarm_board` | 5.501 | 5.394 / 5.408 / 5.494 | −0,1 % |
| `recovery` | 4.382 | 4.363 / 4.399 / 4.426 | +1,0 % |
| `cli_cold` | 39.313 | 40.047 / 40.533 / 40.317 | +3,1 % |
| `cli_warm` | 21.971 | 22.219 / 22.126 / 22.193 | +1,1 % |

**Observations** :

- Les scénarios déterministes in-process sont très stables (la plupart ≤ 3,6 % d'écart max).
- `repo_map` et `redact_1mb` restent les plus variables (dérive inter-run jusqu'à ~10 % sur
  cette campagne, ~19–22 % sur la campagne initiale) : d'où leur surcharge `×1.35`.
- `turn_shell` est bien classé `pty` (coût ConPTY/OS ~327 ms, seuil `×1.50`) ; sa variabilité de
  médiane est faible, mais ses extrêmes ponctuels peuvent dépasser 400–500 ms.
- `redact_100kb` et `redact_1mb` ont `cpu_pct = null` sur tous les runs de contrôle : leur batch
  est plus court que l'intervalle minimal CPU de `sysinfo`. La valeur manquante reste `null` dans
  le rapport, elle n'est jamais convertie en 0.
- Les valeurs `max` et `p99` (et `p95` pour `n = 11`) reflètent des outiers OS ponctuels
  (`session_init` max 158 ms, `history_1k` max 572 ms, `swarm_board` max 392 ms) sans effet sur
  la médiane ni sur la décision du gate.

## 8. Limites

1. **Une seule machine / un seul OS** : pas de baseline Linux ou macOS ; les résultats dépendent
   de ce CPU, de ce build Windows et de l'antivirus/ordonnanceur.
2. **Clé d'environnement sans CPU/RAM/build OS** : la clé `windows-x86_64-release` n'est pas
   suffisante pour comparer deux machines Windows distinctes.
3. **Mesures harness-only** : provider mock sans latence ; le temps modèle/réseau est exclu.
4. **Scénarios `process`** : le binaire `nexum` est spawné, mais le RSS de l'enfant n'est pas
   capturé ; seul le RSS d'`xtask` l'est.
5. **Percentiles sur petits échantillons** : `n = 11` ⇒ `p95 = p99 = max` ; un outier ponctuel
   domine `p95`/`p99`.
6. **CPU indisponible sur les scénarios de redaction** : `cpu_pct = null` (batch trop court),
   représenté explicitement, jamais zéro.
7. **Allocations non mesurées** : pas d'allocateur instrumenté (`unsafe` interdit).
8. **Scénarios bruyants** : `repo_map` et `redact_1mb` conservent une variabilité notable ;
   leurs seuils sont surchargés et devront être réévalués après optimisation.
9. **Fixtures synthétiques** : repo map = 200 fichiers × 80 symboles ; historique = messages
   pré-remplis de 88 caractères ; les charges réelles peuvent différer.

## 9. Environnements couverts

| Environnement | Baseline commitée | Mode CI | Statut |
|---|---|---|---|
| `windows-x86_64-release` | oui | gate local (machine de référence) | **validée** |
| `linux-x86_64-release` | non | observation (`SANS DÉCISION`, exit 0) | non couverte |
| autres | non | observation | non couverts |

La procédure de génération d'une baseline Linux est décrite dans `PERFORMANCE_GATES.md` (§ Comparaison des environnements).
