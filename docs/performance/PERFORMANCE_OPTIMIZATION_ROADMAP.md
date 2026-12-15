# Roadmap d'optimisation — Performance Optimization V1

**Dernière mise à jour** : 15/12/2026  
**Fondation** : baseline Windows V1 (`bench/baseline.json`, environnement
`windows-x86_64-release`, 21 scénarios). Aucune optimisation de production n'est réalisée dans
la mission Baseline ; ce document prépare la mission suivante.

> **Règle** : aucun gain chiffré n'est promis sans mesure avant/après. Les « gains attendus »
> ci-dessous décrivent une direction et la mesure de référence à améliorer. Les chiffres cités
> sont les médianes de la baseline Windows V1 (ms).

## 1. Méthode commune de comparaison avant/après

Pour chaque lot :

1. Partir de la baseline commitée (`bench/baseline.json`) et de l'environnement
   `windows-x86_64-release` (même machine, même profil release).
2. Exécuter avant modification :
   - `.\target\release\xtask.exe bench` (contrôle, sans `--update`) ;
   - conserver `target/bench/report.json` de référence.
3. Implémenter le lot seul (un lot = un changement vérifiable et réversible).
4. Exécuter les tests ciblés du lot, puis :
   - `cargo fmt --all --check`, `cargo clippy --workspace -- -D warnings`,
     `cargo test --workspace` ;
   - `cargo run -p xtask -- tck`, `cargo run -p xtask -- eval`,
     `cargo run -p xtask -- lint-prompt` ;
   - `.\target\release\xtask.exe bench` au moins 2–3 fois pour séparer le bruit de la mesure.
5. Comparer les médianes, p95 et la variabilité ; ne conclure à un gain que si l'écart dépasse la
   variabilité observée (voir `PERFORMANCE_GATES.md`). Mettre à jour la baseline uniquement
   après validation du lot, avec revue explicite du diff `bench/baseline.json`.
6. Toute structure ajoutée (règle, consigne, étape, outil, sous-agent) exige un eval A/B
   score+coût joint (règle 5 / NX-100).

Scénarios de référence par sujet :

| Sujet | Scénarios de mesure |
|---|---|
| Store SQLite | `store_ops`, `next_seq`, `session_init`, `concurrency_1`, `concurrency_4`, `recovery` |
| Historique / compaction | `history_1k`, `history_10k`, `long_turn`, `compaction` |
| Redaction | `redact_100kb`, `redact_1mb`, `turn_tools4` (sorties d'outils) |
| Repo map / contexte | `repo_map`, `turn_simple`, `turn_tools1` |
| PermissionGate | aucun scénario dédié → à créer avant optimisation |
| Démarrage CLI | `cli_cold`, `cli_warm` |
| Shell/PTY | `turn_shell` (dominé OS, faible levier attendu) |

## 2. Lots priorisés

### P0-1 — Store SQLite : réduire les round-trips et la sérialisation

- **Problème** : chaque opération store paie `spawn_blocking` + mutex sur connexion unique ;
  `next_seq` et l'insertion sont deux appels distincts ; le tour enchaîne de nombreux
  round-trips séquentiels ; `next_seq` refait des `MAX` par sous-requêtes ; la concurrence
  sérialise au même mutex.
- **Objectif** : regrouper les écritures liées (ex. allocation de `seq` + insertion atomique,
  réponses d'outils en lot) et réduire le coût par opération sans changer l'ordre total des
  écritures ni l'unicité de `seq`.
- **Gain attendu** : à mesurer sur `store_ops` (7.087), `next_seq` (17.450 / 200 op ≈ 0,087
  ms/op), `session_init` (6.166), `concurrency_4` (6.418) et `concurrency_1` (5.039) ; direction :
  baisse des médianes et de l'écart de concurrence. Pas de pourcentage promis.
- **Mesure de référence** : baseline Windows V1 (ci-dessus) + `target/bench/report.json`.
- **Complexité** : élevée (schéma/transactions/API store et appelants moteur).
- **Risque** : élevé — ordre `seq`, atomicité compaction/reprise, WAL/crash, multi-sessions,
  migration. Toute optimisation doit rester compatible avec les tests de concurrence et de
  reprise existants.
- **Dépendances** : aucune (premier lot).
- **Tests nécessaires** : tests store existants (`next_seq` unique, transactions compaction,
  reprise, multi-session), nouveaux tests d'atomicité allocation+insert et de concurrence
  4 sessions ; `cargo test --workspace` ; bench complet + 3 contrôles.
- **Méthode de comparaison** : avant/après sur la même machine, mêmes scénarios ; vérifier
  `store_ops`/`next_seq`/`session_init` en priorité, contrôler l'absence de régression sur
  `recovery` et `compaction`.

### P0-2 — Historique : éviter rechargement/reprojection/estimation O(N) répétés

- **Problème** : `run_turn` recharge tout l'historique et le reprojette ; chaque itération
  recalcule `estimate_context(messages)` en O(N) ; la compaction recharge et ré-estime deux fois.
- **Objectif** : compteur de tokens incrémental et suppression des rechargements/reprojections
  redondants dans le tour et après compaction.
- **Gain attendu** : à mesurer sur `history_1k` (7.373) vs `history_10k` (18.292, Δ +10.919 ms),
  `long_turn` (17.699) et `compaction` (7.403) ; direction : réduire l'écart entre 1k et 10k et
  le coût des tours longs/compaction.
- **Mesure de référence** : baseline Windows V1, notamment `history_1k`/`history_10k`.
- **Complexité** : moyenne à élevée.
- **Risque** : moyen — seuils de compaction (source unique `nexum-compact`), rétention,
  compaction `hard`/`auto`, breaker, traces persistées, exactitude de l'estimation.
- **Dépendances** : indépendant de P0-1 (mais peut réutiliser une API store plus efficace si
  P0-1 est livré avant).
- **Tests nécessaires** : tests compaction/historique existants (`nexum-core` tests compaction,
  codec, redaction), tests d'équivalence des seuils et de l'ordre des messages ; vérifier que la
  compaction est toujours réellement déclenchée (scénario `compaction`).
- **Méthode de comparaison** : avant/après sur `history_1k`, `history_10k`, `long_turn`,
  `compaction`, `turn_simple` ; contrôler que `history_10k` reste stable sur 3 runs.

### P1-1 — Redaction : une seule passe utile, sans affaiblir la garantie

- **Problème** : `redact` applique 8 regex avec copies successives ; une même sortie d'outil
  peut être redactée jusqu'à 3 fois (moteur puis store). Une seule passe mesurée : 0.145 ms /
  100 Ko et 1.658 ms / 1 Mo.
- **Objectif** : éviter les passes redondantes et les allocations inutiles tout en garantissant
  qu'aucun secret ne sort vers le modèle, le client ou la persistance (règle 6).
- **Gain attendu** : à mesurer sur `redact_100kb` (0.145), `redact_1mb` (1.658) et un scénario
  de sortie d'outil volumineuse (à ajouter ou via `turn_tools4` avec sorties plus grosses) ;
  direction : réduction du temps par Mo et des allocations. Pas de gain chiffré promis.
- **Mesure de référence** : baseline Windows V1 (`redact_100kb`, `redact_1mb`, `turn_tools4`).
- **Complexité** : moyenne.
- **Risque** : élevé côté sécurité — toute suppression de passage doit préserver la défense en
  profondeur, l'idempotence et les tests de fuite de secrets.
- **Dépendances** : aucune.
- **Tests nécessaires** : `cargo test -p nexum-store` (redaction, idempotence, secrets),
  `cargo test -p nexum-core --test redaction`, tests ACP de redaction, test dédié vérifiant que
  chaque frontière (modèle, événement, persistance) reste redactée.
- **Méthode de comparaison** : avant/après sur `redact_100kb`/`redact_1mb` ; vérifier que les
  tests sécurité restent verts et qu'aucun secret n'est exposé ; si un seul passage est supprimé,
  mesurer le scénario de bout en bout correspondant.

### P1-2 — Repo map / context block : cache et sortie du thread async

- **Problème** : `context_block` reconstruit toute la repo map à chaque début de tour (et après
  compaction) en I/O bloquante ; le scan parcourt tous les `.rs` et trie tous les symboles alors
  que seuls 150 sont injectés.
- **Objectif** : sortir l'I/O du thread async (`spawn_blocking`) et introduire un cache
  invalidable (ou un scan incrémental borné) sans changer le format déterministe du bloc.
- **Gain attendu** : à mesurer sur `repo_map` (14.644 ms, variabilité ±10–22 %) et indirectement
  sur les tours complets ; direction : réduire la médiane et la variabilité. Pas de pourcentage
  promis.
- **Mesure de référence** : baseline Windows V1 `repo_map` (surcharge de seuil ×1.35).
- **Complexité** : moyenne.
- **Risque** : moyen — résultats obsolètes si le cache ne s'invalide pas correctement ; le test
  `context_block_aggregates_sources` et le tri déterministe doivent rester verts.
- **Dépendances** : aucune.
- **Tests nécessaires** : tests `nexum-context` (context_block, repo_map), nouveau test
  d'invalidation de cache (ajout/modification/suppression de fichier), test de non-blocage async
  si applicable ; comparer le bloc produit avant/après (identité exacte).
- **Méthode de comparaison** : avant/après sur `repo_map` (3 runs) ; mesurer aussi un dépôt plus
  petit/grand si possible ; vérifier que le seuil ×1.35 n'est pas modifié sans justification.

### P2-1 — PermissionGate : mesurer puis réduire les requêtes répétées

- **Problème** : chaque `evaluate` interroge le store (round-trip sérialisé + SELECT + parsing)
  sans cache ni index dédié.
- **Objectif** : d'abord **créer la mesure** (scénario `permission_eval` : règles + N
  évaluations), puis si le coût dépasse le bruit, ajouter un cache invalidé à l'ajout de règles
  et/ou un index.
- **Gain attendu** : **inconnu** tant que le scénario n'existe pas ; ne pas promettre de gain.
- **Mesure de référence** : aucune actuellement ; ajouter un scénario au registre et générer la
  baseline correspondante.
- **Complexité** : faible pour la mesure ; moyenne pour le cache.
- **Risque** : sécurité — fail-closed, priorité `deny > allow`, commandes shell composées →
  `ask` ; une règle ajoutée doit être visible immédiatement (y compris règle globale).
- **Dépendances** : ajout du scénario de mesure (système de bench) ; aucune dépendance de code
  production.
- **Tests nécessaires** : tests `nexum-tools::permission` existants, tests de cache/invalidation,
  tests ACP de permissions, fail-closed sur erreur store.
- **Méthode de comparaison** : baseline du nouveau scénario, avant/après, + contrôle des scénarios
  `turn_tools1`/`turn_tools4`.

### P3-1 — Démarrage CLI à froid (exploratoire)

- **Problème** : `cli_cold` (39.313 ms) est ~17.3 ms plus lent que `cli_warm` (21.971 ms) ;
  `cli_cold` inclut création de store + migrations + reprise des orphelins.
- **Objectif** : identifier la part migrations/store/reprise dans l'écart froid/chaud avant
  d'envisager une optimisation.
- **Gain attendu** : inconnu ; d'abord instrumenter/mesurer.
- **Mesure de référence** : `cli_cold` 39.313 ms, `cli_warm` 21.971 ms.
- **Complexité** : faible (analyse) puis variable.
- **Risque** : faible pour l'analyse ; ne pas retarder la reprise de sécurité ni les migrations.
- **Dépendances** : éventuellement P0-1 (store).
- **Tests nécessaires** : tests CLI de reprise/migrations existants ; bench `cli_cold`/`cli_warm`.
- **Méthode de comparaison** : avant/après sur `cli_cold`/`cli_warm`, 3 runs.

### P3-2 — `turn_shell` (non prioritaire)

- **Problème** : `turn_shell` mesure 327.455 ms, dominé par le coût PTY/ConPTY/OS.
- **Objectif** : aucun objectif de latence immédiat ; vérifier seulement que les optimisations
  du harness ne dégradent pas ce scénario (garde de non-régression).
- **Gain attendu** : faible (dominé OS) ; ne pas investir avant les lots P0/P1.
- **Mesure de référence** : `turn_shell` 327.455 ms (classe `pty`, seuil ×1.50).
- **Complexité** : élevée si l'on touche au PTY.
- **Risque** : élevé (comportement shell/Windows/Linux, timeouts, kills).
- **Dépendances** : aucune.
- **Tests nécessaires** : tests `nexum-tools` shell/PTY (Windows + Linux), e2e/TUI.
- **Méthode de comparaison** : suivi de non-régression uniquement.

## 3. Hors roadmap performance — risques sécurité N1/N2

| Réf | Risque | Décision |
|---|---|---|
| **N1** | Erreur d'outil non redigée dans `run_tool` (`Err(e)` → `format!("erreur d'outil : {e}")`) | À traiter dans une mission sécurité dédiée ; ne pas mélanger avec les gains perf. |
| **N2** | Environnement PTY hérité par le shell enfant (`CommandBuilder` sans `env_clear`/allowlist) | À traiter dans une mission sécurité dédiée ; tests Windows/Linux requis. |

Ces points ne sont **pas** corrigés dans la mission Performance V1 (état constaté) et ne
constituent pas des optimisations.

## 4. Ordre d'exécution proposé

1. **P0-1** Store SQLite (round-trips/atomicité) — impact sur le plus grand nombre de scénarios.
2. **P0-2** Historique/compaction — cible mesurée claire (`history_10k`).
3. **P1-1** Redaction (une seule passe utile) — sécurité à valider strictement.
4. **P1-2** Repo map/context block (cache + `spawn_blocking`).
5. **P2-1** PermissionGate : d'abord la mesure, puis optimisation conditionnelle.
6. **P3** CLI cold start (analyse) et suivi `turn_shell`.

Chaque lot doit être livré, mesuré et validé séparément (lots indépendants et vérifiables). La
baseline de référence ne doit être mise à jour qu'après validation d'un lot, jamais pour
masquer une régression.
