# [P0-B] Corriger le sur-comptage quadratique de `spent_tokens`

- **Type :** Bug / métriques et budget
- **Priorité :** P0 (audit) — priorité de réalisation basse par rapport aux risques d'intégrité et de sécurité
- **Statut :** Ouvert
- **Composants :** `nexum-core`, `nexum-store`, KPI / TUI / REPL / evals

## Problème

Le Core cumule `total_tokens` au fil des itérations d'un tour, puis transmet ce cumul à `Store::bump_budget`. Or le Store effectue déjà une addition (`spent_tokens = spent_tokens + ?3`).

Chaque itération réadditionne donc les tokens déjà comptabilisés. Pour une consommation constante `x` sur `k` itérations, la valeur persistée devient :

`x × k × (k + 1) / 2`

au lieu de `x × k`.

L'audit a reproduit le problème sur la vraie table `budgets` : 4 itérations de 1 000 tokens donnent 10 000 persistés au lieu de 4 000 (facteur 2,5). Avec 25 itérations, le facteur atteint 13.

## Impact

Les valeurs de `budgets.spent_tokens` sont gonflées et faussent notamment :

- `cost_per_turn` dans les KPI ;
- l'affichage `budget_line` dans la TUI ;
- `/context` dans le REPL ;
- les évaluations `TokensAtMost`, qui peuvent produire de faux négatifs.

L'audit n'a pas constaté d'impact sur le mécanisme d'arrêt budgétaire en mémoire, qui reste correct. `spent_turns` est linéaire et n'est pas concerné.

La portée session / tour du plafond reste une ambiguïté de conception préexistante ; elle ne doit pas être modifiée implicitement dans ce correctif.

## Cause identifiée

- `nexum-core/src/lib.rs` transmet le cumul `total_tokens` à `bump_budget`.
- `nexum-store/src/lib.rs` ajoute la valeur reçue à `spent_tokens`.
- `save_budget` ne réinitialise pas les champs `spent_*`.

## Correction attendue

Transmettre à `bump_budget` le delta de l'itération courante (`usage.total()`), et non le cumul du tour.

La conversion `u32` vers `i64` peut être réalisée de manière sûre selon les types actuels. Ne pas modifier le mécanisme d'arrêt budgétaire en mémoire.

## Critères d'acceptation

- [ ] Pour un tour de K itérations, `spent_tokens` correspond exactement à la somme des `usage.total()` de ces itérations.
- [ ] Deux tours successifs cumulent correctement les deltas, sans remise à zéro involontaire ni double comptage.
- [ ] La sémantique additive de `Store::bump_budget` est explicitement couverte par un test.
- [ ] `spent_turns` conserve son comportement actuel.
- [ ] Le stop budgétaire en mémoire n'est pas modifié.
- [ ] Les KPI, la TUI, le REPL et les evals lisent désormais une valeur cohérente.

## Tests attendus

- Test Core avec mock : K itérations et vérification de la somme exacte.
- Test Core : deux tours successifs et cumul exact.
- Test Store : `bump_budget` reste additif et reçoit un delta.
- Test de non-régression du mécanisme d'arrêt budgétaire.

## Périmètre indicatif à inspecter

- `crates/nexum-core/src/lib.rs`
- `crates/nexum-store/src/lib.rs`
- Tests KPI / TUI / REPL / evals concernés.

## Contraintes

- Pas de changement de la politique de budget ou de sa portée session / tour.
- Pas de migration de données sans analyse spécifique.
- Préserver les modifications préexistantes ; utiliser `cargo --locked`.
- Diff minimal et tests ciblés avant la suite workspace.

## Définition of Done

La consommation persistée est la somme exacte des deltas d'usage, sur un ou plusieurs tours, et les tests empêchent le retour du double comptage.
