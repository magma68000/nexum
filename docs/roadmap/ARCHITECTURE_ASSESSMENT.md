# Nexum — Évaluation architecturale (audit consolidé)

> Livrable 3 de la mission « Performance & Product Evolution ».
> Base : HEAD `ec48a54` (`release/nexum-stabilization-v1`), date : 2026-12-14.
> Méthode : 6 audits indépendants en lecture seule (rust-architect, agent-engineer, context-engineer, qa-engineer, security-engineer, rust-developer), périmètres cloisonnés, puis consolidation par l'orchestrateur avec vérification ponctuelle des affirmations critiques dans le code.
> Toute affirmation référencée ci-dessous a été vérifiée par l'auditeur concerné ; les 5 affirmations les plus structurantes ont été re-vérifiées directement par l'orchestrateur (marquées ✓).

---

## 1. Synthèse par auditeur

### 1.1 rust-architect — architecture Rust globale

**Forces** :
- Graphe de dépendances interne acyclique et en couches (feuilles pures : `nexum-compact` zéro dépendance, `nexum-verify` serde seul ; noyau `nexum-core` ; adaptateurs `nexum-acp`/`nexum-tui`/`nexum-eval` ; assembleurs `nexum-cli`/`xtask`).
- Discipline d'annulation de bout en bout (`CancellationToken` depuis `ModelRequest` jusqu'aux outils et au store).
- Exécution d'outils défensive : parallélisme borné (`READ_PARALLELISM = 4`), mutatifs sérialisés, drain exhaustif du `JoinSet` avec `catch_unwind` et filet `finalize_lost_slots`.
- Store : `spawn_blocking` systématique, jamais de `Mutex` à travers un `await`.
- Zéro TODO/FIXME/HACK, lints stricts (`unsafe_code = "forbid"`).

**Faiblesses majeures** :
- **F1 (haute)** — Monolithe `nexum-store/src/lib.rs` : 5 196 lignes, 56 méthodes publiques, 12+ structs de rows, leases/board/permissions/mémoire dans un seul fichier.
- **F2 (haute)** — Une seule connexion SQLite derrière `Arc<tokio::sync::Mutex<Connection>>` : toutes les lectures ET écritures de toutes les sessions sérialisées. Goulot central de scalabilité.
- **F3 (haute)** — E/S bloquantes sur le runtime async : `fs_tool` (std::fs), `confinement` (canonicalisation), `truncation` (écriture d'artefacts), et surtout `repo_map::build` qui scanne l'arbre entier **à chaque tour** sans cache.
- **F4 (haute)** — 14-16 allers-retours store sérialisés par lot de 4 tool-calls (lease, seq, record, règles de permission rechargées à chaque évaluation, finish, append).
- **F5 (moyenne)** — `nexum-core/src/lib.rs` : 2 889 lignes (« god crate » de façade, ré-exports massifs).
- **F6 (moyenne)** — Prompt système dupliqué en 4 copies (tui, main, repl, acp).
- **F7-F9 (moyenne)** — Reconstruction du registre et des `ToolSpec` à chaque prompt ; ~6-8 copies mémoire + 2 passes regex par sortie d'outil ; sérialisation O(historique) à chaque itération de tour ; canal d'événements ACP unbounded sans backpressure.

### 1.2 agent-engineer — moteur agentique

**Forces** :
- Boucle de tour aux invariants persistés solides (`end_turn` garanti sauf `LeaseLost` volontaire, `seq` global atomique).
- Crash recovery multi-processus de qualité production (leases atomiques anti-TOCTOU, `recover_orphans` respectant les leases d'autrui, `repair_history`, branché aux 4 points d'entrée : ACP, TUI, run, REPL).
- Vérification unique au design sain (contrôle d'évidence déterministe, une seule vérification de fin, trace bornée).

**Faiblesses majeures** :
- **F1 (haute)** ✓ — Mode objectif/vérification **non branché en production** : `completion: None` codé en dur dans ACP (`lib.rs:776`), CLI headless (`main.rs:426`), TUI (`run.rs:610`), REPL (`repl.rs:123`). Tout `MAX_OBJECTIVE_RETRIES` est du code mort en prod.
- **F2 (haute)** — Pas de vérificateur dédié : `run_verifier` appelle le provider principal (autovérification biaisée).
- **F3 (haute)** — `nexum-swarm` est de la **persistance inerte** : membres, board, locks, worktrees, `monitor_should_wake` jamais alimentés par aucun chemin d'exécution (seul consommateur : `nexum doctor`).
- **F4 (haute)** — Aucune détection de boucles improductives : la seule réponse aux tâches longues est le compteur `max_turns`.
- **F5 (haute)** — Budgets par défaut codés en dur (25 tours / 160 k tokens / 600 s), non configurables ; la table `budgets` persistée **jamais consultée par le moteur** (pas de plafond cumulatif par session).
- **F6 (haute)** — Échec provider = arrêt immédiat sans retry ni distinction transitoire/fatale (un 429 ponctuel coûte tout le travail de l'itération).
- **F10 (moyenne)** — La reprise répare l'état mais ne relance pas la tâche : aucun point d'entrée « resume ».

### 1.3 context-engineer — gestion du contexte

**Forces** :
- Source unique des seuils respectée (`nexum-compact` pur, table verrouillée par test).
- Compaction atomique transactionnelle, résumé rolling à préfixe stable (compatible cache KV), breaker persistant, NOOP gratuit avant tout appel provider.
- **P0-B (sur-comptage quadratique `spent_tokens`) : CORRIGÉ** et verrouillé par des tests — mais l'issue reste marquée « Ouvert » dans `nexum-issues/` (désynchronisation documentaire).

**Faiblesses majeures** :
- **F1 (haute)** — Repo map reconstruite intégralement à chaque tour (et après chaque compaction) en I/O bloquante, sans cache : surcoût avant le premier token du modèle.
- **F2 (haute)** — **Impasse de compaction en tour long** : rétention purement positionnelle (le champ `tokens` de `CompactMessage` est porté mais jamais lu) ; après la 1ʳᵉ compaction d'un tour outil-bouclé, `split ≤ 1` → NOOP permanent → risque `context_length_exceeded` → tour en erreur. C'est une fiabilité, pas seulement de la perf.
- **F3 (moyenne)** — Sérialisation complète du contexte à chaque appel modèle : coût quadratique CPU/allocations sur tours à K itérations.
- **F4 (moyenne)** — Prompt caching OpenAI ni exploité ni mesuré (`cached_tokens` non parsé ; le bloc injecté reconstruit à chaque tour invalide le cache silencieusement).
- **F5 (moyenne)** — `estimate_context` sous-compte (arguments des `tool_calls` exclus).

### 1.4 qa-engineer — stratégie de tests

**Forces** :
- Zéro réseau en gate (tout le parcours critique sur mock scripté), VCR maison pour le chemin SSE réel, harnais PTY robuste et documenté, tests de concurrence ACP exigeants (courses 200 rounds avec barrières), store très éprouvé (~79 tests dont recovery/zombies), sécurité testée aux frontières.

**Faiblesses majeures** :
- **F1 (critique)** ✓ — Bench structurellement vide : `const BENCHMARKS: &[&str] = &[]` (`xtask/src/bench.rs:18`). Aucune mesure, aucun harness, gate toujours verte. **Aucune détection de régression perf possible aujourd'hui.**
- **F2 (élevée)** — Aucun test de charge/stress : les limites (truncation, compaction, seq) n'ont jamais été éprouvées au-delà de quelques dizaines de Ko (rien sur historique 1000+ messages, contexte ~100 k tokens, 50+ tool-calls par tour).
- **F3 (élevée)** — Multi-session moteur = séquentiel uniquement (`tokio::join!` jamais testé au niveau `TurnEngine`) ; la concurrence réelle n'est testée qu'au niveau store et carte ACP.
- **F4 (moyenne)** — Réponses LLM malformées sous-couvertes (JSON invalide, 5xx, 429, coupure TCP non testés).
- **F6 (moyenne)** — Timings réels dans les tests d'intégration (marges 1 s sur TTL 3 s, sleeps) — flakiness latent sur runners chargés ; aucune horloge injectable.

### 1.5 security-engineer — sécurité

**Forces** :
- Fail-closed systématique (défaut `Ask`, erreurs store → `Ask`, headless sans `--allow` → `Deny`).
- Confinement filesystem sérieux (deny `.nexum` lexical + canonique + casse-insensible, jonctions refusées, TOCTOU documenté comme best-effort assumé).
- Redaction centralisée versionnée (catalogue v4, 8 frontières store couvertes, idempotence testée).

**Statut des 13 issues de l'audit P0 contradictoire** ✓ : P0-A/B/C/D/E/F/H **corrigés avec tests** au HEAD ; P0-G corrigé **à ~95 %** (résidu N1) ; NX-FU-01 corrigé ; NX-FU-02 partiel assumé (fail-closed, pas de parseur shell) ; NX-FU-03 tranché (option zéro subscriber) ; NX-FU-04 corrigé. **`nexum-issues/README.md` est périmé** (8 issues déclarées ouvertes alors que le HEAD les corrige).

**Nouvelles faiblesses non couvertes par l'audit précédent** :
- **N1 (moyen)** ✓ — Erreurs d'outils **non redigées avant renvoi au modèle** : `crates/nexum-core/src/lib.rs:1500` — `Err(e) => (ToolStatus::Failed, format!("erreur d'outil : {e}"))`. Le chemin `Ok` est redigé (l.1466), le chemin `Err` non. Violation résiduelle de la règle 6 (un chemin/argument contenant un secret serait visible du modèle).
- **N2 (élevé)** ✓ — **Environnement complet hérité par les enfants PTY** : `shell_tool.rs:92-103` — `CommandBuilder` ne filtre rien ; `OPENAI_API_KEY`/`NEXUM_OPENAI_API_KEY` (lues par le provider, `openai.rs:79`) sont à portée de tout processus lancé par un tool shell approuvé, y compris indirectement (ex. `build.rs` lors d'un `cargo build` en `AllowAlways`). Contournement de la règle 6 par canal hors catalogue (ex. encodage base64).
- **N3 (faible)** — Promesse de révocation des règles (SECURITY.md) non tenue : aucun `DELETE FROM permission_rules` dans le workspace.
- **N4 (faible)** — Le tool `sql` lit toutes les sessions du store partagé (fuite croisée entre sessions cohabitantes).
- **N5 (faible)** — `PermissionGate::remember` accepte un préfixe vide (défense en profondeur absente, aucune voie active).
- **N6 (faible)** — `fs read` charge le fichier entier en mémoire avant troncature (pas de plafond d'octets).

### 1.6 rust-developer — faisabilité des 7 axes

| Axe | Coût | Verdict faisabilité | Dépendances |
|---|---|---|---|
| A — Orchestration avancée | L | Nécessite refonte partielle | — (prérequis de G-sous-agents et B-scheduling) |
| B — Runtime agentique | M | Direct (backpressure, supervision, recovery) | Scheduling → dépend de A |
| C — Context engineering | M | Direct | Contraintes : règle 5 A/B, seuils verrouillés |
| D — Exécution des outils | M (streaming → L) | Direct (parallélisme/timeouts) ; streaming = refonte partielle du trait `ToolHandler` | Contrat `EngineEvent` partagé avec A/G |
| E — Qualité/observabilité | M (1ʳᵉᵉ brique S) | Direct | Migration store v5 |
| F — ACP | M (multi-clients → L) | Robustesse direct ; multi-clients/reconnexion = refonte partielle | — |
| G — UX terminal | S–M | Direct (réactivité, états) ; sous-agents dépendant de A | Affichage sous-agents → dépend de A |

**Point de vigilance transverse** : le goulot de performance réel n'est ni tokio ni la TUI mais le **store sérialisé** (mutex global sur une connexion SQLite WAL) — tout axe visant la parallélisation effective (A, B, D) devra traiter le store ou accepter cette borne. Toute évolution du contrat `EngineEvent` est une modification d'interface publique inter-crates.

---

## 2. Convergences (signaux forts, multi-auditeurs)

1. **Le bench vide est le blocage n°1** (qa F1 critique + mission elle-même). Sans baseline, aucun lot « performance » n'est démontrable — contre la règle du projet : « aucune amélioration de performance ne doit être déclarée sans mesure reproductible ».
2. **Le store sérialisé est le goulot structurel** (architect F2, developer transverse). Toutes les sessions, lectures comme écritures, passent par un seul `Mutex<Connection>`.
3. **I/O bloquantes + repo map rescan à chaque tour** (architect F3, context F1) : double convergence sur la latence de début de tour.
4. **La structure d'orchestration existe en données mais n'a pas d'exécuteur** (agent F1/F3/F4/F5, developer Axe A « refonte partielle ») : mode objectif, swarm, monitor, budgets persistés — tout est écrit et testé, rien n'est branché. Le chantier prioritaire est le **branchement**, pas la création.
5. **Fiabilité de la compaction en tour long** (context F2) : l'impasse `split ≤ 1` contredit directement l'objectif produit « tâches longues ».
6. **Coût CPU quadratique résiduel par tour** (architect F8/F9, context F3) : sérialisation complète + clones multiples à chaque itération.
7. **Deux trous de sécurité réels non répertoriés** (security N1/N2, vérifiés ✓) : redaction du chemin d'erreur et environnement PTY.
8. **Aucune mesure de concurrence moteur ni de stress dans les tests** (qa F2/F3) : le board swarm et le `--acp` multi-clients reposent sur ce chemin non éprouvé.
9. **Documentation d'issues désynchronisée du code** (context + security N10) : risque de retravailler des sujets clos ou d'ignorer les résidus réels.

## 3. Divergences et arbitrages

| Sujet | Position 1 | Position 2 | Arbitrage orchestrateur |
|---|---|---|---|
| Ordre des priorités perf | architect : I/O offload d'abord | qa : bench d'abord | **Bench d'abord (R-01)** : sans mesure, les gains d'I/O offload sont indémontrables et le gate ±5 % reste vide. L'I/O offload vient immédiatement après. |
| Découpage `nexum-store` | architect : haute priorité structurelle | autres : non mentionné | Prérequis **mécanique** des lots perf store (R-07 phase 1) ; API inchangée, risque faible. |
| Axe A (orchestration) | developer : refonte partielle, coût L | agent : brancher l'existant d'abord (reco 1-6) | Pas de contradiction : les branchements (objectif, détection de boucles, budgets) sont la **première tranche** de l'axe A ; la délégation complète (sessions enfants, multiplexeur) vient après le store scalable. |
| Prompt caching | context : M, prioritaire | architect : non évoqué | Retenu (R-09) : portion dominante du coût tokens sur longues sessions, et le préfixe stable est déjà un design du projet. |
| Store pool lecteurs | architect : reco 5 après les autres | developer : condition de toute parallélisation | Deux phases dans R-07 : découpage/batch (phase 1) puis pool lecteurs (phase 2), avec bench A/B avant/après conformément à la règle 5. |

## 4. Risques principaux

| # | Risque | Origine | Sévérité |
|---|---|---|---|
| 1 | Impasse de compaction → tour long se termine en erreur (`context_length_exceeded`) | context F2 | Haute |
| 2 | Clé API du provider exposée à tout processus enfant PTY | security N2 | Haute |
| 3 | Toute la roadmap perf indémontrable (bench vide) | qa F1 | Haute |
| 4 | Délégation parallèle bornée par le store sérialisé (parallélisme illusoire) | architect F2, developer | Haute |
| 5 | Échec provider transitoire = tour perdu sans retry | agent F6 | Haute |
| 6 | Évolution du contrat `EngineEvent` (sous-agents, streaming) casse ACP-1/ACP-2 + TCK 100 % | developer | Moyenne |
| 7 | Flakiness CI sur timings réels (TTL/sleeps) au fur et à mesure des ajouts | qa F6 | Moyenne |
| 8 | Désynchronisation doc/issues → travail redondant ou résidus ignorés | security N10 | Moyenne |

## 5. Opportunités (par catégorie)

- **Dette technique** : découpage `nexum-store` (5 196 l.) et `nexum-core` (2 889 l.) ; source unique du prompt système ; cache des `ToolSpec`.
- **Fiabilité** : anti-blocage de compaction ; budgets cumulatifs consultés par le moteur ; retry backoff provider ; durée préemptive ; détection de boucles.
- **Performance** : I/O hors runtime ; cache repo map/AGENTS.md ; batch écritures store ; pool lecteurs WAL ; sérialisation incrémentale typée ; prompt caching ; réduction des clones du chemin tool-call.
- **Fonctionnalités agentiques** : branchement du mode objectif + vérificateur dédié ; outil général de délégation ; multiplexeur d'événements ; reprise de tâche (`session/resume`) ; budgets parent/enfant.
- **Expérience terminal** : réactivité TUI, visibilité des états, fenêtrage du transcript (Vec non bornées sur tâches longues), affichage des sous-agents (dépend de la délégation).
- **Intégration ACP** : émission de `Compacted` au client, `session/resume`, multi-clients/reconnexion (post-v1, NX-110 adjacent).
- **Qualité** : tests de concurrence moteur, suite de stress, VCR dégradés, horloge injectable, evals de reprise/compaction, corpus A/B élargi, snapshots TUI.

## 6. Verdict global

Le socle (invariants de trace, annulation, crash recovery, compaction, permissions, confinement) est d'une maturité élevée et densemment testé. L'écart critique est **vertical, pas horizontal** : le vocabulaire de l'orchestration avancée existe en données et en prédicats purs mais n'est branché sur aucun exécuteur, et la chaîne de mesure (bench) est vide. La stratégie recommandée est donc : **mesurer d'abord** (R-01), **branchements avant structures nouvelles** (R-06/R-08), **store avant parallélisme** (R-07), et **fiabilité tâches longues** (R-04) — conformément à la règle 5 du projet (toute structure ajoutée exige un eval A/B score+coût).

Les limites de cet audit : analyse statique uniquement, aucun profilage à l'exécution ; les coûts d'allocations/latence sont des estimations fondées sur la lecture du code — la première exécution du bench (R-01) validera ou corrigera ces estimations.
