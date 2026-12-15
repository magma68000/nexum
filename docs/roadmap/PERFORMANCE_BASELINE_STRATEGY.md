# Nexum — Stratégie de baseline et de benchmarking

> Livrable 2 de la mission « Performance & Product Evolution ». Date : 2026-12-14.
> État constaté : `xtask/src/bench.rs` contient `const BENCHMARKS: &[&str] = &[]` — la gate bench tourne mais ne mesure rien, `bench/baseline.json` est vide et le gate ±5 % est inerte. Ce document définit le système qui rend la performance **mesurable, reproductible et verrouillable**.

---

## 1. Principes non négociables

1. **Aucune amélioration de performance déclarée sans mesure reproductible** (mission §10).
2. **Séparation stricte moteur / réseau LLM** : tous les benchmarks de performance du moteur tournent contre le provider **mock scripté** (zéro réseau). La latence d'un fournisseur LLM réel n'est **jamais** mesurée dans un gate — elle est mesurable à part, en opt-in, comme signal brut non bloquant.
3. **Déterminisme** : seeds fixes, scripts mock fixes, données d'entrée versionnées dans le dépôt (`xtask/bench-data/`), horloge du moteur injectable quand elle existe.
4. **Baseline versionnée et committée** (`bench/baseline.json`) ; mise à jour délibérée uniquement, jamais régénérée en CI.
5. **Un gate = un écart relatif**, pas une valeur absolue inventée : les SLO absolus (ex. « démarrage < 200 ms ») ne seront figés qu'après la première campagne de mesure (§6).
6. Conformité aux règles du projet : le bench reste dans `xtask`, la baseline reste sous `bench/` (commitée), `.nexum/` reste gitignoré.

## 2. Taxonomie des benchmarks

| Classe | Définition | Ce qui est mesuré | Provider |
|---|---|---|---|
| **Micro** | Fonction pure ou couple fonction/store, sans runtime tour complet | Coût CPU, allocations d'une brique | — |
| **Intégration** | `TurnEngine` + store + registre d'outils en process | Latence d'un tour, d'un lot d'outils, croissance O(n) | Mock scripté in-process |
| **End-to-end** | Binaire `nexum` réel (headless `run`, serveur `--acp` stdio) | Spawn → premier événement, spawn → sortie, framing JSON | Mock scripté via sous-processus |
| **Agentique** | Qualité × coût sur scénarios comportementaux | Tokens, nombre de tours, taux de succès | Mock pour le gate ; provider réel en opt-in |

Les classes micro/intégration/e2e alimentent le **gate de non-régression** (±5 %). Les benchmarks agentiques alimentent le **dispositif eval A/B** existant (`xtask ab`) — ils suivent la règle NX-100 et ne sont pas dans le gate perf.

## 3. Architecture technique

### 3.1 Harness micro + intégration
- Extension de `xtask/src/bench.rs` : registre `BenchFn` (nom, classe, itérations, warmup) remplaçant la constante vide. Le squelette (chargement/écriture/comparaison de la baseline) existe déjà et est conservé.
- Exécution sur runtime tokio multi-thread dédié (créé et détruit par bench, jamais partagé avec les gates tests).
- **Comptage d'allocations** : allocateur global de comptage installé pendant la mesure (wrapper `GlobalAlloc`), pour exposer `allocs/op` et `bytes/op` — c'est l'indicateur le plus fin pour les lots « sérialisation » et « clones ».
- **Mémoire** : pic RSS lu via `std::process` (heuristique locale) ou crate `memory-stats` (dépendance minime à arbitrer) — métrique indicative, non gate.
- **Latence** : `Instant` wall-clock, p50/p95/max sur N répétitions après warmup.

### 3.2 Harness end-to-end
- Réutilisation du harnais PTY partagé de `tests/support/` (paire conservée en vie — piège ConPTY documenté) pour le binaire réel.
- Variantes headless (`nexum run --mock`) sans PTY pour isoler le coût du binaire du coût du rendu TUI.
- Serveur ACP : client stdio minimal (même mécanique que `tck_stdio.rs`), séquences scriptées.

### 3.3 Latence « provider » sans réseau
- **Cassette SSE déterministe** : réutilisation de l'infrastructure VCR de `nexum-core/tests/tour_vcr.rs` (serveur TCP local rejouant du SSE réel) pour mesurer le chemin complet provider → moteur **sans latence réseau variable**. C'est la mesure du chemin de désérialisation/streaming, pas celle du réseau.
- Un benchmark « latence provider réel » (opt-in, variables d'env, jamais en gate) peut compléter le tableau, clairement étiqueté hors gate.

### 3.4 Environnement de mesure
- Chaque rapport embarque : OS, archi, modèle CPU, RAM, version rustc, mode (debug/release), flag `--locked`, hash Git. Le gate compare **uniquement des mesures de même plateforme** (§5).

## 4. Scénarios

### 4.1 Microbenchmarks (M01-M05)

| ID | Scénario | Objectif | Méthode | Mesures | Répétitions |
|---|---|---|---|---|---|
| M01 | Projection historique (`history_to_chat`) | Coût de re-projection O(n) à chaque tour | Fixture 100/1000 messages (données versionnées) | ns/op, allocs/op | 200 après 20 warmup |
| M02 | Estimation `estimate_context` | Coût du filet de déclenchement | Fixture 100 k tokens estimés | ns/op, allocs/op | 100 |
| M03 | Redaction (2 passes regex) | Coût CPU des passes regex par sortie d'outil | Corpus de sorties 1 k / 20 k / 1 M chars | ns/op, allocs/op | 100 |
| M04 | Tronquage + écriture artefact | Coût de la policy 20 k + I/O artefact | Idem M03 | ns/op | 50 |
| M05 | Persistance : `next_seq` + `append_message` | Coût d'un aller-retour store complet | Base SQLite temporaire, 1 msg / batch 20 | µs/op, µs/op batché | 100 |

### 4.2 Benchmarks d'intégration (I01-I08)

| ID | Scénario (mission §13) | Objectif | Données d'entrée | Mesures | Variabilité contrôlée | Seuil |
|---|---|---|---|---|---|---|
| I01 | **Premier tour agent** (#2) | Latence de base d'un tour | Mock 1 itération, 0 outil | ms/tour (p50/p95), allocs | Script mock fixé | ±5 % |
| I02 | **Tour avec plusieurs outils** (#3) | Coût d'un lot mixte | Mock : 4 lectures parallèles + 2 mutatifs | ms/tour, ms/outil | Ordre scripté | ±5 % |
| I03 | **Série de tours successifs** (#4) | Détection de croissance O(n²) | 10 tours, historique cumulatif | Pente latence/tour (régression linéaire) | Pente vs pente baseline | ±5 % sur la pente |
| I04 | **Contexte volumineux** (#5) | Comportement sous charge | Historique 1000 messages (~100 k tokens, fenêtre mock configurée) | ms/tour, pic RSS, allocs | Fenêtre mock fixée | ±5 % |
| I05 | **Compaction** (#6) | Coût d'une compaction auto | Historique dépassant `auto`, provider résumé mocké | ms/compaction, allocs, taille résumé | Événements scriptés | ±5 % |
| I06 | **Plusieurs agents** (#7) | Scalabilité multi-sessions sur store partagé | 5 sessions × 3 tours **concurrents** (`tokio::join!`) | wall total, p95 par session | Nombre de sessions fixé | ±5 % (révélera la borne store) |
| I07 | **Outils en parallèle** (#8) | Scaling du parallélisme lectures | 8 lectures (2× `READ_PARALLELISM`) vs 4 | ms/lot, speedup | Fichiers temporaires fixes | ±5 % |
| I08 | **Tâche longue** (#9) | Croissance mémoire + stabilité | 25 tours, sorties d'outils 20 k chars | wall total, pic RSS final, pente RSS/tour | Script mock déterministe | pente RSS : détection de fuite (pas de gate ±5 %, alerte si pente > seuil défini après 1ʳᵉ mesure) |

### 4.3 Benchmarks end-to-end (E01-E03)

| ID | Scénario (mission §13) | Objectif | Données | Mesures | Seuil |
|---|---|---|---|---|---|
| E01 | **Démarrage à froid** (#1) | Spawn binaire → premier événement | `nexum run --mock fixture.json` (headless) | ms spawn→1ᵉʳ event, ms spawn→exit, pic RSS | ±5 % |
| E02 | **Session ACP** (#11) | Coût du transport + serveur | Binaire `--acp` + client stdio, 20 prompts scriptés | ms/prompt p50/p95, débit framing (msg/s) | ±5 % |
| E03 | **Reprise après interruption** (#10) | Coût du recovery | Session orpheline pré-seedée (tours ouverts, tool-calls en vol), puis `recover_orphans` + 1ᵉʳ tour repris | ms/recovery, ms/tour repris | ±5 % |

### 4.4 Benchmarks agentiques (A01-A04, hors gate perf, dispositif A/B)

| ID | Scénario (mission §13) | Mesures | Dispositif |
|---|---|---|---|
| A01 | Charge concurrente (#12) : 10 sessions × prompts entrelacés | wall, p95, erreurs, séquences `seq` | Suite de stress (R-10) ; mesure archivée, non gate |
| A02 | Compaction mid-tour en eval comportemental | tokens, tours, succès | `xtask eval` (nouveau scénario, R-13) |
| A03 | Reprise post-panic → prompt suivant réussit | taux de reprise | eval (R-13) |
| A04 | Mode objectif `verified` | taux, coût | corpus A/B élargi (R-13) |

## 5. Baseline versionnée

### 5.1 Format (`bench/baseline.json`)
```json
{
  "version": 2,
  "platform": "windows-x86_64",
  "git_sha": "ec48a54",
  "mode": "release",
  "benchmarks": {
    "I01_first_turn": { "p50_ms": 0.0, "p95_ms": 0.0, "allocs": 0, "reps": 30 },
    "I03_series_slope": { "slope_ms_per_turn": 0.0, "reps": 30 }
  }
}
```
- `platform` obligatoire : le gate **échoue proprement** (message clair) si la plateforme locale ≠ plateforme baseline — pas de comparaison pommes/oranges.
- Deux baselines committées à terme : `bench/baseline.json` (ubuntu, référence CI) et `bench/baseline-windows.json` (dev local) — même schéma.
- La version passe à 2 (schéma incompatible avec l'objet vide actuel) ; migration tolérée côté lecteur.

### 5.2 Procédure de mise à jour
1. `cargo run -p xtask -- bench --update-baseline` (échec volontaire si le working tree est sale ou si le SHA ne correspond pas au HEAD).
2. Le diff de baseline passe en revue **comme du code** : chaque variation est commentée dans le message de commit (cause identifiée ou inexpliquée).
3. Interdiction de régénérer depuis CI sans justification (règle héritée de la baseline actuelle : « ne pas régénérer sans motif »).

### 5.3 Gate de non-régression
- Écart relatif > **+5 %** sur p50 ou p95 d'un benchmark intégré → gate rouge (mécanique ±5 % existante conservée).
- Les microbenchmarks < 1 µs sont exclus du gate (bruit dominant) : ils sont mesurés et archivés, comparés à ±15 % informatif.
- Baseline vide → gate **vert mais étiqueté « non discriminant »** dans le rapport (comportement actuel assumé, conservé jusqu'à la première campagne).

## 6. Seuils d'acceptation absolus (à figer après la 1ʳᵉ campagne)

La première exécution complète (lot R-01) produit les chiffres de référence. Sont alors figés, dans ce document et dans la baseline :
- SLO candidats (proposition, à valider par la mesure) : démarrage à froid < 300 ms p50 ; premier tour mock < 50 ms p50 ; overhead store < 2 ms par aller-retour ; pente I03 < 5 ms/tour additionnel.
- Toute valeur ne pourra être fixée **qu'après** mesure effective — aucune n'est déclarée valide aujourd'hui.

## 7. Ce que ce système ne mesure pas (et ne doit pas prétendre mesurer)

- La latence réseau réelle des fournisseurs LLM (hors gate, opt-in).
- Le coût API monétaire (suivi par KPI `nexum audit`, données `budgets` — après lot R-06).
- Le comportement sous charge réelle multi-utilisateur (les benchmarks simulent la charge, ils ne la produisent pas).

## 8. Résumé des livrables techniques attendus (pour le lot R-01)

1. Registre de benchmarks dans `xtask/src/bench.rs` (remplace `BENCHMARKS = &[]`) — M01→E03.
2. Données d'entrée versionnées `xtask/bench-data/` + fixtures mock dédiées.
3. Allocateur de comptage + métrique RSS.
4. Baseline v2 par plateforme + procédure `--update-baseline` garde-fous.
5. Gate ±5 % actif sur p50/p95 des classes intégration/e2e, plateforme vérifiée.
6. Première campagne de mesure complète, résultats archivés, SLO absolus proposés (non figés avant).
