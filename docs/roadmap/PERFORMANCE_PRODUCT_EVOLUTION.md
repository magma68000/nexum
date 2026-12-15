# Nexum — Roadmap Performance & Product Evolution

> Livrable 1 de la mission « Performance & Product Evolution ». Date : 2026-12-14.
> Base : audit consolidé (`ARCHITECTURE_ASSESSMENT.md`), stratégie de mesure (`PERFORMANCE_BASELINE_STRATEGY.md`), inventaire des issues (`NX_ISSUES_INVENTORY.md`).
> Posture : **aucun lot n'est implémenté par cette mission** ; ce document est la base de travail des prochaines missions. Les fondations de Stabilization V1 (`ec48a54`) sont préservées : chaque lot est indépendant, borné, mesuré.

---

## 1. Vision produit

Nexum devient un Agent Harness Rust de très haute qualité pour piloter des agents de développement sur des tâches **complexes et longues**. Nexum reste : une application terminal/TUI, un serveur ACP v1, un moteur d'orchestration robuste — **pas un IDE graphique**. L'objectif n'est pas de multiplier les fonctionnalités mais de rendre le moteur fiable, efficace et mesurable.

Constat central de l'audit : l'écart est **vertical, pas horizontal**. Le vocabulaire de l'orchestration avancée existe déjà (mode objectif, swarm, monitor, budgets persistés, compaction) mais n'est **pas branché sur un exécuteur**, et la chaîne de mesure (bench) est **vide**. La roadmap suit donc l'ordre : **mesurer → brancher l'existant → traiter le goulot store → puis ajouter des capacités** — conformément à la règle 5 (toute structure ajoutée exige un eval A/B score+coût).

## 2. Principes d'ingénierie (rappel, non négociables)

- Performance : toute amélioration déclarée exige une mesure reproductible (gate ±5 % sur baseline).
- Architecture : composants spécialisés, interfaces minimales, pas d'abstraction prématurée, pas de runtime dupliqué, pas d'I/O bloquante dans les chemins async.
- Qualité agentique : les limites d'étapes ne sont jamais la seule réponse aux tâches longues ; reprise, budgets, contrôle de boucles, résultats vérifiables.
- Sécurité : aucun secret dans logs/traces/artifacts/contenu renvoyé au modèle ; fail-closed systématique.
- Références de travail : guidelines Karpathy, principes Google Cloud Tech déjà fournis, principes Nexum. (Les références externes non consultées ne sont pas revendiquées comme vérifiées.)

## 3. Vue d'ensemble des lots

| ID | Titre | Priorité | Catégorie | Coût | Dépendances |
|---|---|---|---|---|---|
| R-01 | Bench discriminant + baseline v2 | **P0** | Qualité/mesure | S-M | — |
| R-02 | Redaction du chemin d'erreur + garde `remember` | **P0** | Fiabilité/sécurité | S | — |
| R-03 | I/O hors runtime + cache repo map/AGENTS.md | **P0** | Performance | S-M | R-01 (pour prouver le gain) |
| R-04 | Anti-blocage de compaction + rétention budget-aware | **P0** | Fiabilité | M-L | — |
| R-05 | Environnement des enfants PTY | **P0** | Sécurité | M | — |
| R-06 | Fiabilité des tours longs (budgets, boucles, retry, préemption) | P1 | Fiabilité/fonctionnel | M | R-01 |
| R-07 | Store scalable (phases 1-2) | P1 | Dette/performance | (S-M)+(M-L) | R-01 |
| R-08 | Branchement du mode objectif + vérificateur dédié | P1 | Fonctionnel agentique | M | — |
| R-09 | Prompt caching + accounting enrichi | P1 | Performance/coût | M | R-03 |
| R-10 | Tests de concurrence moteur + stress | P2 | Qualité | M | R-01 |
| R-11 | Délégation : outil général + sessions enfants + multiplexeur | P2 | Fonctionnel agentique | M+M | R-07 phase 2 |
| R-12 | Reprise de tâche (`session/resume`) | P2 | Fonctionnel agentique | M | R-08 |
| R-13 | Evals étendus + corpus A/B élargi | P2 | Qualité | S-M | R-04, R-08 |
| R-14 | Réduction des coûts de sérialisation/allocations | P2 | Performance | M | R-01 |
| R-15 | Durcissements sécurité divers | P2 | Sécurité | S-M | — |
| R-22 | Tool `search` (NX-030) | P2 | Fonctionnel produit | M | — |
| R-16 | TUI : réactivité et tâches longues | P3 | Expérience terminal | S-M | R-11 (sous-agents) |
| R-17 | Observabilité : traces JSONL + KPI enrichis | P3 | Qualité/observabilité | M | — |
| R-18 | ACP multi-clients / reconnexion | P3 | Intégration ACP | L | R-11 |
| R-19 | Contexte pertinent (repo map, AGENTS.md hiérarchique) | P3 | Performance/qualité | M | R-03 |
| R-20 | Découpage structurel de `nexum-core` | P3 | Dette technique | M | R-07 phase 1 |
| R-21 | Étude sandbox OS (NX-035) | P3 | Sécurité | L (étude) | — |

Ordre recommandé : **R-01 → (R-02 ∥ R-03 ∥ R-04 ∥ R-05) → (R-06 ∥ R-07 ∥ R-08) → R-09 → (R-10 ∥ R-13 ∥ R-14 ∥ R-15 ∥ R-22) → R-11 → R-12 → P3**.

---

## 4. Fiches des lots P0

### R-01 — Bench discriminant + baseline v2

- **Objectif** : rendre la performance mesurable et verrouillable — implémenter la stratégie de `PERFORMANCE_BASELINE_STRATEGY.md`.
- **Problème résolu** : `BENCHMARKS = &[]` (`xtask/src/bench.rs:18`) — aucune détection de régression perf possible ; tous les autres lots perf sont indémontrables.
- **Justification** : prérequis de toute la roadmap ; la règle du projet interdit de déclarer un gain sans mesure.
- **Crates** : `xtask` (+ fixtures versionnées `xtask/bench-data/`).
- **Dépendances** : aucune.
- **Complexité** : S-M.
- **Risques** : chiffres bruités (mitigation : warmup + p50/p95 + répétitions) ; baselines non comparables entre OS (mitigation : champ `platform` + échec propre).
- **Impact perf** : nul direct — rend les gains des autres lots prouvables.
- **Tests requis** : tests unitaires du registre de bench et du comparateur de baseline.
- **Benchmarks requis** : c'est le lot qui les crée (M01→E03).
- **Critères d'acceptation** : `cargo run -p xtask -- bench` produit ≥ 12 mesures réelles ; `bench/baseline.json` v2 committée ; gate ±5 % actif ; rapport embarque environnement complet ; baseline vide → gate étiqueté « non discriminant » (jamais « validé »).
- **Rollback** : retour à la baseline vide (gate inerte mais vert) ; aucun code produit touché.

### R-02 — Redaction du chemin d'erreur des outils + garde `remember`

- **Objectif** : fermer le résidu P0-G — appliquer la redaction à la branche `Err` de `run_tool` avant renvoi au modèle ; refuser un préfixe vide (et composé) dans `PermissionGate::remember`.
- **Problème résolu** : `nexum-core/src/lib.rs:1500` — `format!("erreur d'outil : {e}")` part **non redigé** vers le modèle (le chemin `Ok` est redigé l.1466) ; un chemin/argument contenant un secret serait visible du modèle. `permission.rs:129-131` — `remember` accepte un préfixe vide (« toute la portée »).
- **Justification** : règle 6 du projet (« aucun secret dans le contenu d'outils renvoyé au modèle ») — résidu identifié par l'audit sécurité (N1, N5).
- **Crates** : `nexum-core`, `nexum-tools`.
- **Dépendances** : aucune.
- **Complexité** : S.
- **Risques** : quasi nuls (une passe `redact` supplémentaire + deux gardes).
- **Impact perf** : négligeable (une regex sur chaîne d'erreur).
- **Tests requis** : test de régression — erreur d'outil contenant un pattern de secret → chaîne reçue par le modèle redigée ; test `remember` préfixe vide refusé.
- **Benchmarks requis** : M03 (redaction) avant/après (impact attendu négligeable).
- **Critères d'acceptation** : les deux tests échouent avant le correctif et passent après ; lint-prompt/evals restent verts.
- **Rollback** : revert isolé du commit (2 fichiers).

### R-03 — I/O hors runtime + cache repo map/AGENTS.md

- **Objectif** : déplacer les E/S bloquantes hors du runtime async (`tokio::fs`/`spawn_blocking` dans `fs_tool`, `confinement`, `truncation`, `repo_map`) et cacher la repo map + AGENTS.md par session (invalidation mtime/TTL) au lieu d'un rescan intégral à chaque tour et après chaque compaction.
- **Problème résolu** : architect F3 + context F1 — stall d'un worker tokio à chaque tour sur gros arbre ; surcoût systématique avant le premier token ; invalidation silencieuse du prompt cache (R-09 en dépend).
- **Justification** : deux audits convergents, la plus grande source de latence évitable par tour.
- **Crates** : `nexum-tools`, `nexum-context`, `nexum-core`.
- **Dépendances** : R-01 pour la preuve de gain.
- **Complexité** : S-M.
- **Risques** : fraîcheur du cache (mitigation : invalidation par mtimes racines + rebuild explicite après compaction si les fichiers ont changé) ; comportement différent Windows/Unix (ne pas durcir un seul OS).
- **Impact perf** : suppression du scan O(arbre) par tour — à démontrer sur I01/E01.
- **Tests requis** : tests existants verts (confinement, tour, compaction) ; test d'invalidation du cache (mtime changé → rebuild).
- **Benchmarks requis** : I01, E01, I05 avant/après.
- **Critères d'acceptation** : plus d'`std::fs` synchrone direct dans les chemins async cités ; le bench I01 montre la réduction ; zéro régression des evals.
- **Rollback** : revert par crate ; le cache peut être désactivé par constante en cas de problème.

### R-04 — Anti-blocage de compaction + rétention budget-aware

- **Objectif** : garantir qu'aucun tour long ne peut se terminer en erreur par dépassement de fenêtre : (a) `plan_retention` devient budget-aware (le champ `tokens` de `CompactMessage` est enfin lu) ; (b) quand `split ≤ 1` et pression ≥ hard, écrêter les sorties d'outils anciennes du suffixe en **stubs persistés** (avec trace) au lieu du NOOP silencieux.
- **Problème résolu** : context F2 — impasse de compaction : après la 1ʳᵉ compaction d'un tour outil-bouclé, le dernier message utilisateur est en position 1 → NOOP permanent → `context_length_exceeded` → tour en erreur. Contredit directement l'objectif « tâches longues ».
- **Justification** : fiabilité fondamentale de la promesse produit ; la troncation bornée existe déjà (`truncation.rs:45-73`) et le bornage par artefact est en place.
- **Crates** : `nexum-compact` (politique pure), `nexum-core` (orchestration), `nexum-store` (stubs persistés, migration éventuelle).
- **Dépendances** : aucune directe ; R-01 pour la mesure I05.
- **Complexité** : M-L (politique de rétention nouvelle = structure → **eval A/B score+coût obligatoire**, règle 5).
- **Risques** : perte de contexte utile (mitigation : écrêtage seulement sous hard, stubs traçables, résumé conservé) ; stabilité du préfixe rolling à préserver (compatible cache KV) ; PK `compactions {session_id, seq}` à respecter.
- **Impact perf** : évite des itérations sous pression hors-fenêtre (chacune = call modèle + reload complet du store).
- **Tests requis** : test d'impasse reproduit (historique outil-bouclé, pression hard) → compaction effective ; invariants `warn ≤ auto ≤ hard ≤ window` inchangés ; tests `nexum-compact/tests/single_source.rs` verts (source unique des seuils).
- **Benchmarks requis** : I05 ; eval A02 (compaction mid-tour).
- **Critères d'acceptation** : aucun scénario tour-long ne finit en `context_length_exceeded` dans les tests de stress I04/I08 ; eval A/B joint au lot.
- **Rollback** : l'écrêtage peut être neutralisé (constante) ; la rétention budget-aware peut retomber sur la coupure positionnelle (comportement actuel).

### R-05 — Environnement des enfants PTY

- **Objectif** : allowlist d'environnement pour les processus lancés par le tool `shell` (conserver `PATH`, `HOME`/`USERPROFILE`, outils de build ; retirer `*_API_KEY`, `*_TOKEN`, `*_SECRET`).
- **Problème résolu** : security N2 — `shell_tool.rs:92-103` : `CommandBuilder` filtre rien ; la clé API du provider est à portée de tout processus lancé (y compris indirectement via un `build.rs`), contournant la règle 6 par un canal hors catalogue.
- **Justification** : la plus substantielle des faiblesses de sécurité non répertoriées ; pratique standard des harnesss équivalents.
- **Crates** : `nexum-tools` (+ `nexum-core` si l'allowlist est paramétrable).
- **Dépendances** : aucune.
- **Complexité** : M.
- **Risques** : casser des outils légitimes nécessitant des variables spécialisées (mitigation : allowlist documentée + variable d'env d'extension explicite côté utilisateur, jamais côté modèle) ; différences Windows/Unix (gérer les deux).
- **Impact perf** : nul.
- **Tests requis** : test `printenv`/`echo` dans le shell mocké → aucune variable `*_API_KEY` visible ; test que les outils de build usuels restent fonctionnels (cargo, git) sur les deux OS.
- **Benchmarks requis** : aucun.
- **Critères d'acceptation** : aucune variable `*_KEY/TOKEN/SECRET` dans l'environnement enfant ; tests verts sur Windows et Linux ; SECURITY.md mis à jour.
- **Rollback** : revert isolé ; l'allowlist peut être élargie sans changer la mécanique.

---

## 5. Fiches des lots P1

### R-06 — Fiabilité des tours longs

- **Objectif** : cinq sous-parties indépendantes dans la boucle (`loop_turn`) : (1) budgets **cumulatifs par session** consultés en tête de `run_turn` (la table `budgets` existe, jamais lue par le moteur) et **configurables** (flags CLI + champs `session/prompt` ACP) ; (2) détection de boucles improductives (signature canonique nom+arguments des appels consécutifs + échecs consécutifs → note data-driven dans l'historique, même style que le warn de compaction) ; (3) retry/backoff borné pour erreurs provider transitoires (429/5xx) avant `StopReason::Error` ; (4) `max_output_tokens` paramétrable dans `TurnConfig` (au lieu de 4 096 figé, `lib.rs:492`) avec détection `FinishReason::MaxTokens` ; (5) durée préemptive (`tokio::select!` sur timer pour `max_duration`).
- **Problème résolu** : agent F4 (la seule réponse aux tâches longues est `max_turns`), F5 (pas de plafond cumulatif, un client peut enchaîner N prompts sans limite), F6 (un 429 coûte tout le travail de l'itération), F7 (troncature silencieuse des sorties), F8 (budget durée non préemptif).
- **Justification** : la mission exige que « la limite d'étapes d'un orchestrateur ne constitue jamais une solution artificielle à la gestion des tâches longues ».
- **Crates** : `nexum-core`, `nexum-model`, `nexum-acp` (paramétrage), `nexum-cli`.
- **Dépendances** : R-01 (mesures I03/I08).
- **Complexité** : M (5×S structurées ; chaque sous-partie livrable séparément).
- **Risques** : note de boucle = structure prompt → eval A/B (règle 5) ; retry : ne jamais retenter un call mutatif déjà émis côté modèle (idempotence du tour) ; budgets cumulatifs : risque de blocage inattendu de sessions existantes (mitigation : valeur par défaut = plafond élevé + configurable).
- **Impact perf** : évite les tours perdus (retry), borne le coût réel des sessions (cumul), supprime les itérations gaspillées (détection de boucles).
- **Tests requis** : par sous-partie : budget cumulatif déclenche l'arrêt inter-sessions ; boucle (même tool-call 3×) → note injectée ; 429 mocké → retry puis succès ; `FinishReason::MaxTokens` → continuation ; shell pendeur → préemption à `max_duration`.
- **Benchmarks requis** : I03 (pente inchangée), I08.
- **Critères d'acceptation** : chaque sous-partie avec test de régression ; eval A/B pour la note de boucle ; `nexum audit` affiche les budgets cumulatifs.
- **Rollback** : chaque sous-partie est un commit isolé, réversible indépendamment.

### R-07 — Store scalable (phases 1 et 2)

- **Objectif** : lever le goulot central (architect F2). **Phase 1** : découper `nexum-store/src/lib.rs` (5 196 lignes) en modules par domaine (messages, turns, leases, board, permissions, memory, compaction, recovery — API inchangée) ; batcher les écritures du tour (`append_tool_replies` en 1 transaction, fusion `next_seq`+`append`) ; cacher les `permission_rules` par session (invalidation à `add_permission_rule`). **Phase 2** : pool de connexions lecteurs WAL + 1 écrivain verrouillé (`next_seq` reste sur l'écrivain pour préserver l'ordre total).
- **Problème résolu** : toutes les lectures/écritures de toutes les sessions sérialisées par un `Mutex<Connection>` — blocant pour le multi-sessions, le swarm et toute délégation parallèle (R-11).
- **Justification** : architect F1/F2/F4 — 14-16 allers-retours sérialisés par lot de 4 tool-calls.
- **Crates** : `nexum-store` (+ `nexum-core` pour les appels batchés).
- **Dépendances** : R-01 ; phase 2 mesurée par bench A/B avant/après (règle 5).
- **Complexité** : phase 1 S-M, phase 2 M-L.
- **Risques** : phase 1 — régression mécanique (API inchangée, risque faible) ; phase 2 — cohérence de lecture (WAL : lecteurs voient un snapshot ; sémantique `seq` à préserver), multi-OS SQLite (ne pas durcir un seul OS).
- **Impact perf** : ×2-3 attendu sur la persistance d'un lot d'outils (phase 1) ; scalabilité multi-sessions (phase 2) — **à mesurer**, pas à déclarer.
- **Tests requis** : 79 tests store existants verts à chaque étape ; tests de concurrence R-10 en appui pour la phase 2.
- **Benchmarks requis** : M05, I02, I06 avant/après chaque phase.
- **Critères d'acceptation** : phase 1 — aucun changement d'API publique, bench M05/I02 améliorés ; phase 2 — I06 montre une scalabilité > 1 (au lieu de la sérialisation), invariants `seq` et leases inchangés (tests recovery verts).
- **Rollback** : phase 1 revertible par commit mécanique ; phase 2 conservée derrière un constructeur alternatif (pool vs connexion unique) pendant une fenêtre de validation.

### R-08 — Branchement du mode objectif + vérificateur dédié

- **Objectif** : exposer `completion` (nexum-verify) dans l'API — champ du `PromptRequest` ACP, flag/paramètre CLI et TUI — et brancher `run_verifier` sur un `verifier_provider` dédié (symétrique de `summary_provider`) ; comptabiliser le coût du vérificateur (`bump_budget`).
- **Problème résolu** : agent F1/F2/F9 — le mode objectif est du code mort en production (`completion: None` codé en dur dans ACP/CLI/TUI/REPL) ; le verdict est rendu par le modèle principal (autovérification biaisée) et son coût n'est pas compté.
- **Justification** : « les agents doivent produire des résultats vérifiables » ; tout le code existe et est testé dans `nexum-core` — c'est le branchement qui manque.
- **Crates** : `nexum-acp`, `nexum-core`, `nexum-cli`, `nexum-tui`.
- **Dépendances** : aucune directe ; s'articule avec R-13 (eval `verified`).
- **Complexité** : M.
- **Risques** : contrats ACP étendus (TCK à revalider) ; vérificateur dédié = 2ᵉ provider à configurer (mitigation : défaut = provider principal, dédié optionnel) ; mode objectif = boucle prolongée (budgets R-06 à respecter).
- **Impact perf** : neutre hors mode objectif ; le coût du vérificateur devient visible dans les KPI.
- **Tests requis** : tests ACP avec `completion` fourni → vérification déclenchée, coût compté ; eval A04 (`verified`).
- **Benchmarks requis** : aucun direct (A04 côté agentique).
- **Critères d'acceptation** : un prompt ACP avec critères de complétion exécute la vérification unique de fin ; le coût du vérificateur apparaît dans `budgets` ; TCK reste 100 %.
- **Rollback** : champ optionnel — absence de `completion` = comportement actuel.

### R-09 — Prompt caching OpenAI + accounting enrichi

- **Objectif** : parser `prompt_tokens_details.cached_tokens` côté SSE/openai, l'exposer dans `Usage` et les KPI ; garantir l'octet-stabilité du préfixe système (hash du bloc injecté, reconstruction seulement si changement) ; option `prompt_cache_key`.
- **Problème résolu** : context F4 — le préfixe stable est déjà un design du projet (résumé rolling compatible cache KV) mais le caching est ni exploité ni mesuré ; le bloc injecté reconstruit à chaque tour invalide le cache silencieusement (dépend de R-03).
- **Justification** : la portion répétée de l'entrée (system + historique compacté) domine le coût tokens des longues sessions.
- **Crates** : `nexum-model`, `nexum-core`, `nexum-store` (KPI), `xtask` (audit).
- **Dépendances** : R-03 (préfixe stable).
- **Complexité** : M.
- **Risques** : dépendance au comportement du fournisseur (mesurer, ne pas promettre) ; champs optionnels de l'API à parser défensivement.
- **Impact perf/coût** : tokens d'entrée répétés au tarif cache — mesuré par le taux de hit dans les KPI.
- **Tests requis** : parsing SSE avec `cached_tokens` présent/absent ; KPI agrégés.
- **Benchmarks requis** : aucun gate (métrique de coût, pas de latence moteur) ; rapport `nexum audit` enrichi.
- **Critères d'acceptation** : taux de cache-hit visible dans `nexum audit` ; préfixe byte-stable vérifié par test (hash constant à tours identiques).
- **Rollback** : parsing défensif — absence du champ = comportement actuel.

---

## 6. Fiches des lots P2 (résumés)

### R-10 — Tests de concurrence moteur + stress
Deux tours en `tokio::join!` sur un même engine/store (asserts `seq`, isolation des historiques, annulation croisée) ; suite de stress (historique 1000+ messages, contexte ~100 k tokens, 100 tool-calls/tour, board volumineux) ; cassettes VCR dégradées (JSON invalide, EOF, 500, 429) ; horloge injectable pour leases/heartbeat/TTL. Coût M. Prereq R-01. Critères : les invariants NX-006→010 tiennent sous concurrence ; aucune fuite RSS sur I08 ; flakiness timing éliminé. Rollback : ajout de tests uniquement.

### R-11 — Délégation : outil général + sessions enfants + multiplexeur
Outil général de délégation (règle 1 : outil général, pas d'outil étroit) créant une session enfant (engine séparé, propre lease), postant le brief au board, acquérant les locks ; multiplexeur d'événements (routage des `EngineEvent` de N moteurs vers le client, annulation en cascade via arbre de `CancellationToken`) ; budgets agrégés parent/enfant. Coût M+M. Dépend R-07 phase 2 (sans pool lecteurs, la délégation parallèle est illusoire) et R-06 (budgets). Liens backlog : NX-054/055/058/104/116 — **délégation proposée, jamais imposée** (règle 3) ; eval A/B obligatoire. Risques : invariants ACP-1/ACP-2, TCK, sweep vs leases enfants heartbeattés. Critères : un tour délégué complet visible du client avec préfixe membre, annulable, budgeté. Rollback : l'outil est opt-in (non enregistré par défaut pendant la fenêtre de validation).

### R-12 — Reprise de tâche (`session/resume`)
Reprise **de travail** (pas seulement d'état) : réutiliser `repair_history` + reminder objectif pour relancer un tour fermé `cancelled` par le recovery ; point d'entrée ACP `session/resume` + auto-resume opt-in à `session/load`. Coût M. Dépend R-08. Risques : distinction tours abandonnés vs processus actif (précaution P0-C : ne pas voler un lease vivant). Critères : un eval de reprise (A03) vert ; aucune reprise d'une session détenue. Rollback : opt-in.

### R-13 — Evals étendus + corpus A/B élargi
Nouveaux evals : reprise post-panic (A03), compaction mid-tour (A02), mode `verified` (A04) ; corpus A/B ≥ 8 scénarios × ≥ 5 runs (règle 5 crédible) ; property-based (proptest) sur `SseParser`, tronquage, rétention, idempotence de redaction. Coût S-M. Critères : evals verts en CI ; corpus A/B archivé dans `.nexum/ab/`. Rollback : ajout de tests uniquement.

### R-14 — Réduction des coûts de sérialisation/allocations
`ToolCall` construit 1× et passé par référence ; événements en `Arc<str>` (suppression du clone de sortie) ; un seul passage de redaction par flux (au lieu de 2) ; sérialisation OpenAI typée (structs `Serialize` + `to_vec` au lieu de forêt `json!`) ; construction incrémentale de la requête (préfixe bufferisé, delta par itération) ; `estimate_context` compte les arguments des `tool_calls`. Coût M. Dépend R-01. Critères : benchs M01-M05 et I03/I04 améliorés ; wire format identique (tests TCK/evals verts). Rollback : par micro-refactor, chacun réversible.

### R-15 — Durcissements sécurité divers
Révocation des règles de permission (API + `nexum permissions list/revoke`, aligne SECURITY.md — N3) ; tool `sql` scopé par session (filtre obligatoire ou vue — N4) ; plafond d'octets sur `fs read` (N6) ; rétention des dumps PTY de test (N7) ; modèle de menace prompt injection dans SECURITY.md (N8). Coût S-M. Critères : chaque point avec test ; docs alignées. Rollback : par point.

### R-22 — Tool `search` (NX-030)
Le registre actuel n'a que `fs`/`shell`/`sql` (vérifié : 8 modules, pas de `search.rs`) — la spec §1.3 prévoit 4 outils généraux incluant `search` (glob + grep contenu). Lecture seule, parallélisable (plafonné), sortie tronquée/redigée comme les autres. Coût M. Dépend : rien. Critères : tool enregistré, testé (les deux OS), permissions alignées (lecture → auto-able), eval de recherche basique. Rollback : tool non enregistré.

---

## 7. Fiches des lots P3 (résumés)

### R-16 — TUI : réactivité et tâches longues
Batch des `TextDelta` (1 redraw par frame au lieu de par delta), fenêtrage/virtualisation du transcript (`trans`/`tools` sont des `Vec` non bornées — O(taille) par frame sur tâches longues), barre de statut d'états, snapshots TUI (insta) pour verrouiller l'affichage sans PTY. Affichage des sous-agents **dépend de R-11**. Coût S-M (+M sous-agents). Risques : `e2e_mock_full_session` cadence-dépendant ; drain `try_recv` de fin de tour à rester exhaustif.

### R-17 — Observabilité : traces JSONL + KPI enrichis
NX-069 (traces JSONL par session) ; colonnes `tool_calls.ended_at` (migration v5) pour la latence par outil ; branchement de `monitor_should_wake` (détection de stall, déjà pur et testé) sur les compteurs du store ; tokens réels par tour (`turns.tokens_in/out` jamais alimentées). Toute nouvelle donnée persistée passe la redaction (règle 6). Coût M. Dépend : rien (migration v5 à faire selon la mécanique existante).

### R-18 — ACP multi-clients / reconnexion
Boucle d'acceptation multi-connexions, association session↔connexion, sémantique des leases déjà multi-processus (avantage réel), reconnexion par `session/load` + rejeu. **Post-v1** (adjacent NX-110). Coût L. Risques : invariants ACP-1/ACP-2 « porteurs », pompe prompt/cancel fragile. Ne pas entreprendre avant R-11.

### R-19 — Contexte pertinent
Repo map triée par pertinence (récence git, symboles référencés dans l'historique récent) au lieu du tri alphabétique plafonné à 150 ; branchement de `nearest_agents_md` (carte hiérarchique NX-040, aujourd'hui capacité morte) à la demande ; plafond de taille de l'AGENTS.md injecté. Coût M. Dépend R-03 (cache). Eval A/B obligatoire (structure de prompt).

### R-20 — Découpage structurel de `nexum-core`
`lib.rs` (2 889 lignes) → modules (`turn.rs`, `compaction.rs`, `tools_exec.rs`, `events.rs`) ; ré-exports ciblés au lieu du tout-ré-export (« god crate »). Coût M. Dépend R-07 phase 1 (même démarche mécanique). Risque faible (API inchangée), conditionne la maintenabilité des évolutions futures.

### R-21 — Étude sandbox OS (NX-035)
Étude de faisabilité (Landlock/Seatbelt/restricted token) avec prototype évalué par eval A/B — fermerait le TOCTOU assumé du confinement et l'équivalence shell ≡ privilèges harness. Coût L (étude seulement dans ce lot ; l'implémentation nécessiterait un arbitrage). Ne pas durcir un seul OS.

---

## 8. Jalons et stratégie d'exécution

| Jalon | Contenu | Résultat |
|---|---|---|
| **J1 « Mesurer »** | R-01 | Baseline réelle, gate ±5 % actif — tout le reste devient démontrable |
| **J2 « Fondations sûres »** | R-02 ∥ R-03 ∥ R-04 ∥ R-05 | Résidus sécurité fermés, latence/tour réduite, compaction fiable |
| **J3 « Moteur fiable »** | R-06 ∥ R-07(1) ∥ R-08 | Budgets réels, store débotté phase 1, mode objectif branché |
| **J4 « Scalable »** | R-07(2) ∥ R-09 ∥ R-10 | Multi-sessions démontré, prompt caching mesuré, concurrence testée |
| **J5 « Agentique »** | R-11 → R-12 ∥ R-13 ∥ R-14 ∥ R-15 ∥ R-22 | Délégation et reprise opérationnelles |
| **J6 « Polish »** | P3 au fil de l'eau | TUI, observabilité, contextes, dette résiduelle |

Règles d'exécution transverses :
1. Un lot = des commits isolés, chaque sous-partie réversible indépendamment.
2. Toute structure ajoutée (note de boucle, délégation, rétention nouvelle) exige un eval A/B score+coût joint (règle 5, NX-100).
3. `Cargo.lock` conservé, `--locked` partout, pas de renumérotation d'issues (voir `NX_ISSUES_INVENTORY.md`).
4. Le chemin critique (bench I01-I08) est ré-exécuté à chaque lot perf : un lot perf sans amélioration mesurée est soit reverté, soit documenté comme neutre avec justification.

## 9. Hors périmètre (explicitement)

- Aucun IDE graphique.
- Aucune refonte générale (le découpage R-07/R-20 est mécanique, API inchangée).
- Aucune modification des invariants de sécurité ni des seuils des gates (compaction : source unique `nexum-compact`).
- Pas de suppression de fonctionnalités ; NX-033 n'est pas réintroduit sans spécification formalisée (voir inventaire).
- Aucun benchmark déclaratif : « non discriminant » reste l'étiquette honnête tant que la baseline est vide.
