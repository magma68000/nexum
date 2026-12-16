# Backlog — Nexum

- **Statut** : v1.1 (2026-12-11, réécrit avec la spec). Issues `NX-nnn`, **aucune renumérotation** (règle 8).
- **Priorités** : `M` = Must (v1), `S` = Should (v1), `C` = Could (post-v1 sauf mention).
- **Format** : chaque issue a ses dépendances (`⇠`) et ses critères « Fait quand ».
- **Règle de process** : toute structure ajoutée exige un eval A/B score+coût (`NX-100`).
- Sources des imports : `docs/spec/prior-art.md`.

## Légende des jalons

| Jalon | Contenu | Gate de sortie |
|---|---|---|
| M0 | Fondations | CI verte sur workspace vide (build, clippy `-D warnings`, test, bench baseline) |
| M1 | Tour local | Un tour complet local (shell+fs) sur mock et provider réel (VCR) ; ACP minimal (init/new/prompt) ; permissions `ask` |
| M2 | Conformance ACP | TCK 100 % + gate d'evals CI |
| M3 | Contexte & compaction | Session 200 K sans débordement (eval) ; table §7.3 exacte ; breaker opérationnel |
| M4 | Swarm & reprise | 8 membres, 0 corruption ; kill -9 mid-swarm → démarrage propre ; monitor réveille sur stall ; quota en pause sans retry |
| M5 | Guard & Score | « Fausse complétion » rejetée ; eval A/B présente pour chaque structure ajoutée ; KPI rapportés ; lint-prompt = 0 |
| M6 | Finition | `nexum audit` complet vert ; docs ; OTLP optionnel |

Post-v1 (hors jalons) : `NX-107`→`NX-110`, `NX-111`→`NX-115` (effacement sélectif, gate NX-100), extension `_nexum/board`, client ACP.

---

## E1 — Fondations (M0)

### NX-001 · M · Workspace Cargo + structure de crates
- **Dép** : —
- **Fait quand** : `cargo build --workspace` vert ; 11 crates + `xtask` présents (conformes à la table §5.1) ; graphe de dépendances §5.2 respecté (vérifié par `cargo graph` ou test de build).

### NX-002 · M · `xtask` : bench, tck, eval, lint-prompt
- **Dép** : NX-001
- **Fait quand** : les 4 commandes existent et échouent proprement avec un message explicite tant que leur cible n'est pas implémentée.

### NX-003 · M · Lint : clippy (groupe sélectionné), fmt, docs publiques, pas d'`unwrap` en code prod
- **Dép** : NX-001
- **Fait quand** : une violation bloque la CI ; le workspace vide passe.

### NX-004 · M · `nexum-store` : SQLite WAL, migrations, facade async
- **Dép** : NX-001
- **Fait quand** : migrations appliquées depuis 0 sur DB vierge ; 2 sessions concurrentes sans corruption (test) ; aucun tour ne se termine sans `turns.ended_at` (test) ; tout appel rusqlite passe par `spawn_blocking` (test §13).

### NX-005 · M · Tracing + redaction (zéro secret dans spans/logs)
- **Dép** : NX-004
- **Fait quand** : un secret planté dans une sortie d'outil est absent des traces et logs (test) ; le filtre est le même que celui du §10.3 (module partagé).

## E2 — Moteur de tour (M1)

### NX-006 · M · `TurnEngine` : boucle modèle→tools→modèle, budgets, stops
- **Dép** : NX-004
- **Fait quand** : un tour se termine sur `end_turn|budget|cancelled|error|verified` avec `turns.ended_at` écrit ; `max_turns` respecté (test) ; annulation vérifiée à chaque itération et frontière d'outil (test).

### NX-007 · M · Budgets (tours/tokens/durée) persistés et signalés
- **Dép** : NX-006
- **Fait quand** : budget épuisé → erreur structurée `-32901` (test) ; usage rapporté via `session/update` (usage).

### NX-008 · M · Exécution sérialisée des tools mutatifs par session
- **Dép** : NX-006
- **Fait quand** : deux tools mutatifs ne s'exécutent jamais en parallèle sur une session (test) ; lectures parallélisables via `JoinSet` borné.

### NX-009 · M · Séquence `seq` globale par session (messages, tool_calls, compactions)
- **Dép** : NX-004, NX-006
- **Fait quand** : `seq` strictement croissant et unique par session (test de propriété) ; unique écrivain = le moteur.

### NX-010 · M · `tool_call_id` stable + `tool_call_update` final sur tous les chemins
- **Dép** : NX-006
- **Fait quand** : aucun tool-call n'est `pending`/`in_progress` à la fin d'un tour (assertion trace) ; un tool annulé reçoit son update final avant la réponse d'annulation.

## E3 — ACP serveur (M1 minimal → M2 conformance)

### NX-011 · M · Serveur ACP : scaffold stdio + `initialize`
- **Dép** : NX-001
- **Fait quand** : `initialize` répond la dernière version supportée (jamais une erreur de version) + `agentCapabilities` (test).

### NX-012 · M · `session/new` + `session/load` (rejeu en ordre `seq`)
- **Dép** : NX-009, NX-011
- **Fait quand** : un `load` de session 20 messages reproduit l'historique identique (test) ; états incertains signalés au chargement (§9).

### NX-013 · M · `session/prompt` : un tour, streaming, usage
- **Dép** : NX-006, NX-011
- **Fait quand** : un tour complet (mock) produit les chunks d'agent, les tool_calls, le résultat final ; usage rapporté (test).

### NX-014 · M · `session/cancel` : pas une erreur
- **Dép** : NX-013
- **Fait quand** : annulation mid-stream → aucun tool-call pending sur le fil, stop reason d'annulation, aucune erreur `-32xxx` (test) ; en JSON-RPC, demande annulée → `-32800`.

### NX-015 · S · `session/request_permission` : options, timeout, vote unique
- **Dép** : NX-011
- **Fait quand** : timeout → `deny` + notice ; double vote → `already_resolved` ; annulation de la demande → pas d'erreur (tests).

### NX-016 · S · Capacités client `fs` + `terminal`
- **Dép** : NX-011
- **Fait quand** : les tools utilisent `fs/*` et `terminal/*` du client si la capacité est déclarée, sinon le backend local (test par combinaison de capacités).

### NX-017 · S · Mises à jour `plan` (session/update)
- **Dép** : NX-011
- **Fait quand** : chaque changement d'état d'un artifact plan/request émet une mise à jour `plan` (test).

### NX-018 · S · TCK officiel via `xtask tck`
- **Dép** : NX-011→NX-017
- **Fait quand** : TCK 100 % ; les écarts connus (TCK expérimental) sont listés dans un rapport versionné.

### NX-019 · M · Codes d'erreur conformes (§7.5)
- **Dép** : NX-011
- **Fait quand** : `-32002` session inconnue (avec `data.sessionId`) ; `-32800` annulation ; `-32901..-32904` émis et assertés chacun par un test ; aucun code custom dans les plages réservées (assertion).

## E4 — Modèles (M1)

### NX-020 · M · Trait `ModelProvider` + backend `mock` scripté
- **Dép** : NX-001
- **Fait quand** : le mock rejoue des tours scriptés (streaming + tool-calls) de façon déterministe ; utilisé par les evals.

### NX-021 · M · Backend `openai`-compatible (streaming, tools, abort)
- **Dép** : NX-020
- **Fait quand** : tour sur stream enregistré (VCR) vert ; abort mid-stream libère la boucle sans fuite (test).

### NX-022 · S · Backends `anthropic` + `gemini`
- **Dép** : NX-021
- **Fait quand** : les mêmes tests VCR passent par backend.

### NX-023 · M · Mapping `maxOutputTokens`/`contextWindow` par provider et par modèle
- **Dép** : NX-020
- **Fait quand** : table de mapping unit-testée par provider (dont le budget thinking/reasoning) ; le call de résumé reçoit le `max_output` **effectif** (test §7.3).

### NX-024 · M · Injection du contexte en début de tour
- **Dép** : NX-021, NX-040→NX-043 (M3 — injection branchée dès M1 si dispo, sinon stub)
- **Fait quand** : chaque source de contexte active apparaît dans le bloc système de la première requête (assertion trace) ; coût nul si inactif.

## E5 — Outils (M1)

### NX-025 · M · Registre + dispatch des 4 outils
- **Dép** : NX-006
- **Fait quand** : un appel inconnu → erreur structurée ; chaque tool renvoie un résultat structuré (contenu, `truncated`, `side_effect`) ; aucun outil étroit ajouté (relecture de spec §8.1).

### NX-026 · M · Tronquage + budget de tokens des sorties d'outils
- **Dép** : NX-025
- **Fait quand** : une sortie > N Ko est tronquée avec marqueur explicite + version complète dans `.nexum/artifacts/<session>/` (test).

### NX-027 · M · Redaction des sorties d'outils avant retour au modèle
- **Dép** : NX-025, NX-005
- **Fait quand** : un secret planté dans une sortie de commande est absent du contenu reçu par le modèle (test).

### NX-028 · M · Tool `shell` : PTY, groupe de processus, kill, timeout
- **Dép** : NX-025
- **Fait quand** : une commande longue est tuée sur annulation du tour (groupe de processus) ; code de sortie capturé ; resize PTY fonctionnel (tests).

### NX-029 · M · Tool `fs` : read, write, edit, list — root set
- **Dép** : NX-025
- **Fait quand** : un write hors root set → `deny`/`ask` (test) ; `edit` = remplacement exact contextuel (échec si contexte absent).

### NX-030 · S · Tool `search` : glob + grep contenu
- **Dép** : NX-025
- **Fait quand** : recherche sur un arbre 10k fichiers < 2 s (bench) ; lecture seule (0 effet de bord).

### NX-031 · S · Tool `sql` : base de session
- **Dép** : NX-004, NX-025
- **Fait quand** : le modèle peut interroger board/messages/locks ; l'écriture des tables d'état passe par l'API interne uniquement (test : un DML direct sur l'état via `sql` est refusé).

### NX-032 · M · Médiation de permissions (défaut `ask`, règles persistées, 4 voies)
- **Dép** : NX-029, NX-028, NX-015
- **Fait quand** : chaque voie (fs, shell, terminal client, MCP) passe par le gate (test par voie) ; une règle survit au redémarrage ; `deny` > `allow` ; `.nexum/` hors root (§10.2).

### NX-033 · S · Classification des commandes shell (lecture seule vs mutation)
- **Dép** : NX-028, NX-032
- **Fait quand** : `git status` passable en auto-`allow` par règle, `rm` en `ask` (tests) ; la table de classification est versionnée.

### NX-034 · S · Client MCP : budget par serveur
- **Dép** : NX-025
- **Fait quand** : slots réservés **par nom de serveur**, réservation synchrone avant tout `await` ; avertissement à 75 % (réarmé à 37,5 %) ; modes `off|warn|enforce` ; refus au-delà du budget + notice groupée (tests) — référence : budget workspace MCP de Qwen (prior-art §3).

### NX-035 · S · Sandbox OS best-effort (Landlock / Seatbelt / restricted token)
- **Dép** : NX-028, NX-029
- **Fait quand** : un refus hors root set renvoie une erreur structurée par OS (tests, skip si indisponible) ; un mode exigeant un confinement indisponible est **refusé**, pas dégradé silencieusement ; référence : codex-rs (prior-art §4).

## E6 — Contexte & compaction (M3)

### NX-040 · M · Carte AGENTS.md hiérarchique
- **Dép** : NX-024
- **Fait quand** : un AGENTS.md de sous-répertoire s'applique aux fichiers sous cette répertoire (extension/règle la plus proche d'abord) (test).

### NX-041 · M · Repo map (tree-sitter), paresseuse
- **Dép** : NX-024
- **Fait quand** : repo map < 5k symboles en < 500 ms (bench) ; symboles stables entre runs (snapshot test) ; zéro serveur LSP externe (décision prior-art §3).

### NX-042 · M · Mémoire sémantique (extraction, stockage, injection, rétention)
- **Dép** : NX-024
- **Fait quand** : une mémoire écrite sur demande utilisateur est injectée au tour suivant (eval) ; N max mémoires avec remplacement LRU (test) ; Q6 tranchée ici.

### NX-043 · S · Skills (chargement à la demande)
- **Dép** : NX-024
- **Fait quand** : une skill est chargée uniquement sur tâche pertinente (assertion trace) ; aucune skill = coût nul (bench).

### NX-044 · S · Elicitation (questions au client ACP)
- **Dép** : NX-011
- **Fait quand** : une question avec options est rendue et répondue ; absence de réponse → défaut explicite (tests) ; utilisée par `NX-105`.

### NX-045 · M · Estimateur de tokens
- **Dép** : NX-020
- **Fait quand** : estimation dans ±30 % des comptes mesurés sur un corpus de 10 messages (test) ; CJK ×1,5 (test) ; l'estimation sert à déclencher tôt, jamais à éviter la compaction (assertion).

### NX-046 · M · `compute_thresholds` + source unique `nexum-compact`
- **Dép** : NX-045
- **Fait quand** : la table §7.3 est exacte pour 10 K/32 K/64 K/128 K/200 K/256 K/1 M ; invariants `warn ≤ auto ≤ hard ≤ window` (test de propriété) ; zéro constante de seuil hors `nexum-compact` (grep test).

### NX-047 · M · Déclenchement warn/auto/hard sur mesure réelle
- **Dép** : NX-046
- **Fait quand** : la mesure API prime, l'estimation fait office de filet ; pas de re-compaction en boucle sur une session 200 K (eval) ; `hard` bypasse le breaker (test).

### NX-048 · M · Call de résumé (dédié, max_output dynamique, format structuré)
- **Dép** : NX-046, NX-023
- **Fait quand** : l'invariant `estimated_input + max_output ≤ window` tient à tout instant (test) ; `finish_reason = max_tokens` → NOOP compté (test) ; le résumé est un snapshot structuré (fichiers, décisions, tâches ouvertes, état swarm) (assertion).

### NX-049 · M · Breaker 3 échecs consécutifs
- **Dép** : NX-047, NX-004
- **Fait quand** : 3 échecs auto (mock) → l'auto NOOP ; le manuel/le hard restent actifs ; le compteur se réinitialise sur compaction réussie et **survit au crash** (test) ; `SUMMARY_RESERVE` = plafond de `max_output` (assertion de cohérence, pas de constante dupliquée).

### NX-050 · M · Rétention (suffixe + résumé, préfixe stable)
- **Dép** : NX-048
- **Fait quand** : le suffixe conservé contient au minimum le dernier message utilisateur + les derniers messages assistant (test) ; le préfixe résumé est stable entre deux compactions successives (test cache).

## E7 — Swarm (M4)

### NX-051 · M · Membres (création, kill, états)
- **Dép** : NX-006, NX-012
- **Fait quand** : transitions d'état loggées (`active|waiting|sleeping|killed|quota_paused`) ; un membre `killed` libère ses locks ; un membre est une session ACP enfant avec `_meta.parent_id`.

### NX-052 · M · Board SQL (posts, targets, kinds)
- **Dép** : NX-004, NX-051
- **Fait quand** : un post est visible par son target au tour suivant (test) ; briefs publics persistés (pas de coordination implicite) (assertion).

### NX-053 · S · Sleep/wake
- **Dép** : NX-051
- **Fait quand** : un membre endormi fait 0 call modèle jusqu'au réveil par mention (assertion trace) ; le réveil injecte les posts accumulés.

### NX-054 · M · Sessions ACP enfants par membre
- **Dép** : NX-051, NX-012
- **Fait quand** : 8 membres = 8 sessions ACP visibles par le client ; le board est interrogeable via le tool `sql` (test) ; **pas de méthode ACP custom** en v1 (relecture §7.1).

### NX-055 · M · Quota par membre (budget)
- **Dép** : NX-007, NX-051
- **Fait quand** : un membre à quota est `quota_paused` avec notice au board ; 0 call modèle pendant la pause (mock) ; la reprise est **explicite** (humain ou coordinateur), jamais automatique.

### NX-056 · S · Locks de fichier
- **Dép** : NX-051, NX-029
- **Fait quand** : deux membres écrivant le même chemin → le second reçoit `-32903` (test) ; un lock périmé (TTL) est libéré au démarrage (test).

### NX-057 · S · Worktrees à la demande
- **Dép** : NX-051
- **Fait quand** : un membre en worktree laisse 0 changement visible hors de son worktree (test) ; le défaut est le workspace partagé (décision Q3) ; un worktree orphelin est listé par `nexum doctor` (test).

### NX-058 · S · Coordinateur (délégation proposée)
- **Dép** : NX-051, NX-052
- **Fait quand** : le coordinateur peut proposer un découpage ; aucune split automatique sans approbation (eval) ; les rôles restent non figés (règle 3) — le découpage est une proposition, pas une politique.

## E8 — Reprise (M4)

### NX-059 · M · Démarrage propre après crash
- **Dép** : NX-004, NX-006
- **Fait quand** : kill -9 mid-turn → au démarrage, tout tour `ended_at IS NULL` est `cancelled`, les locks périmés sont libérés, 0 tool-call pending (test).

### NX-060 · M · Idempotence par voie d'effet
- **Dép** : NX-009, NX-059
- **Fait quand** : crash entre lancement et résultat d'un call `shell` → au rejeu, `failed` « état incertain », **0 ré-exécution** (test) ; un `fs` write est réappliqué en signalant la réapplication (test) ; `none` ré-exécutable sans signal.

### NX-061 · S · `nexum doctor`
- **Dép** : NX-059
- **Fait quand** : détecte et rapporte worktrees orphelines, locks périmés, `seq` incohérents (tests plantés) ; ne supprime rien automatiquement.

## E9 — Vérification & artifacts (M5)

### NX-062 · M · Gate plan : écritures larges sur artifact approuvé
- **Dép** : NX-029, NX-015
- **Fait quand** : 0 écriture large sans plan/request approuvé (eval) ; l'état d'approbation est persisté et visible (`session/update` plan, `NX-017`).

### NX-063 · S · Artifact diff (généré par le harness)
- **Dép** : NX-029
- **Fait quand** : un artifact diff est présent après un lot d'écritures (eval) ; généré par le harness, pas par le modèle.

### NX-064 · S · Walkthrough (résumé de vérification pour le client)
- **Dép** : NX-102
- **Fait quand** : un walkthrough est émis sur verdict pass (eval) ; il cite les preuves (ids de tool-calls).

### NX-065 · M · Vérification unique de fin de tour (pas de rituel)
- **Dép** : NX-102
- **Fait quand** : sur un tour de 10 tools, exactement **un** call vérificateur (assertion trace) ; aucune vérification par tool-call (relecture règle 2).

### NX-066 · S · Coût du vérificateur
- **Dép** : NX-102
- **Fait quand** : le vérificateur utilise un modèle dédié ≤ modèle principal ; son coût est rapporté en KPI et reste ≤ 10 % du tour par défaut (eval).

### NX-067 · M · `lint-prompt` : anti-patterns dans les prompts du harness
- **Dép** : NX-002
- **Fait quand** : `xtask lint-prompt` détecte boosters, rituels, injonctions à raisonner à voix haute (tests plantés) ; 0 anti-pattern dans les prompts prod (gate CI).

### NX-068 · S · `report_harness_problem`
- **Dép** : NX-067
- **Fait quand** : un rapport du modèle est stocké hors de la boucle de trace (test) ; aucune modification de prompt sans eval `NX-100` (gate de revue).

### NX-069 · M · Traces JSONL par session
- **Dép** : NX-009, NX-005
- **Fait quand** : `.nexum/traces/<session>.jsonl` rejouable en ordre `seq` (test) ; redaction appliquée (secret planté absent) ; les verdicts y figurent.

### NX-070 · C · Export OTLP (optionnel)
- **Dép** : NX-069
- **Fait quand** : l'export est sur demande ; coût 0 si désactivé (bench).

### NX-071 · M · Plan/request : gate d'écriture large + structure
- **Dép** : NX-062, NX-044
- **Fait quand** : l'artifact `request`/`plan` porte périmètre, livrables, **vérification attendue par exigence**, critères d'acceptation, répertoire de travail (test de schéma) ; l'approbation gate les écritures larges (eval, cf. `NX-062`).

## E10 — Evals, KPI, audit (M5)

### NX-072 · M · Assertions de trace (`nexum-eval`)
- **Dép** : NX-069
- **Fait quand** : la macro eval s'utilise sur tout scénario headless (tool-calls, ordre `seq`, absences, seuils) ; 10 scénarios stables sur 10 runs (0 flakiness).

### NX-073 · M · Gate d'evals en CI
- **Dép** : NX-072
- **Fait quand** : un échec d'eval bloque la merge (test de CI simulée).

### NX-074 · S · Evals sur provider réel (opt-in, plafond de coût)
- **Dép** : NX-072
- **Fait quand** : run nightly plafonné en coût ; rapport archivé.

### NX-075 · M · KPI (succès, vérification, coût/tour, compactions, annulations)
- **Dép** : NX-069, NX-072
- **Fait quand** : `nexum audit` rapporte les KPI sur le corpus d'evals (test).

### NX-076 · S · Eval A/B (règle `NX-100`)
- **Dép** : NX-072
- **Fait quand** : deux structures mesurées avec/sans sur le même corpus ; le rapport (score + coût) est archivé ; une structure sans gain est retirée (gate de revue).

### NX-077 · M · Gate bench (non-régression relative ±5 %)
- **Dep** : NX-002
- **Fait quand** : une régression > 5 % bloque la CI (test) ; baseline figée au premier commit.

### NX-078 · M · `nexum audit` (KPI + poids mort + TCK + bench)
- **Dép** : NX-075, NX-018, NX-077
- **Fait quand** : un seul appel, exit 0 si tout est vert (test).

## E11 — CLI (M1/M6)

### NX-079 · M · CLI interactif (REPL + `/context`)
- **Dép** : NX-013
- **Fait quand** : `/context` affiche seuils actuels + estimation courante (test) ; le REPL gère annulation (Ctrl-C) proprement.

### NX-080 · M · CLI headless (prompt, sortie JSON)
- **Dép** : NX-013
- **Fait quand** : le code de sortie reflète `stop_reason` ; la sortie est machine-readable (test) ; utilisé par les evals.

### NX-081 · S · CLI `--acp` (serveur sur stdio)
- **Dép** : NX-018
- **Fait quand** : comportement identique au serveur embarqué (TCK sur le binaire).

### NX-082 · S · `nexum doctor` + `nexum audit` câblés dans le CLI
- **Dép** : NX-061, NX-078
- **Fait quand** : les deux commandes sont disponibles et documentées (test de fumée).

## E12 — Finition (M6)

### NX-083 · M · Redaction : catalogue de motifs + tests
- **Dép** : NX-005
- **Fait quand** : le catalogue de motifs (clés, tokens, secrets env) est versionné et testé par famille ; un motif manquant est détecté par test.

### NX-084 · M · Documentation : README, guide ACP, exemple de client
- **Dép** : NX-081
- **Fait quand** : un client minimal ACP (extrait) se connecte et pilote un tour (exemple testé) ; README = sommaire de cette spec.

### NX-085 · M · Changelog + notes de sécurité
- **Dép** : NX-083
- **Fait quand** : les limites de sécurité (terminal client, sandbox best-effort, TCK expérimental) sont documentées et traçées.

## E13 — Règle de process (transverse)

### NX-100 · M · Toute structure ajoutée exige un eval A/B score+coût
- **Dép** : NX-076
- **Fait quand** : chaque PR ajoutant une structure (règle, consigne, étape, outil, sous-agent) porte un rapport A/B archivé ; les deux dernières structures ajoutées ont leur eval (revue).

## E14 — Imports prior-art (M5, sauf mention)

Sources : `docs/spec/prior-art.md` (Antigravity, Qwen Code).

### NX-102 · M · Critères de complétion structurés + vérification sur trace bornée
- **Dép** : NX-069, NX-072
- **Source** : Qwen Goals (objectif structuré, vérificateur sur transcript, fenêtre 256 Ko antichronologique) + Antigravity `/goal` (évidence-based).
- **Fait quand** : `CompletionCriteria { outcome, done_when[], must_not[], budget, on_block, context }` validé par schéma et rattaché à l'artifact plan (`NX-071`) ; le vérificateur (call dédié) reçoit la trace bornée (≤ 256 Ko, antichronologique) et rend `{ pass|fail, evidence→ids de tool-calls, missing[] }` ; **un `done_when` sans résultat de tool décisif dans la fenêtre ⇒ `fail`** (« pas d'évidence ⇒ pas fini ») ; une « fausse complétion » plantée (claim sans test exécuté) est rejetée (eval).

### NX-103 · S · Mode objectif : interception des arrêts prématurés
- **Dép** : NX-102, NX-006
- **Source** : Antigravity `/goal` (stop hook, attente des helpers, bornage des reprises).
- **Fait quand** : si des critères existent et ne sont pas prouvés, la fin de tour est interceptée ; le modèle reçoit un rappel (critères manquants, temps écoulé, compte de reprises) ; **3 reprises max**, puis fin `budget` avec rapport explicite (test) ; un turn avec un worker en cours dont il dépend ne déclare pas la complétion (eval) ; `stop_reason = verified` uniquement sur pass.

### NX-104 · S · `@monitor` + pause sur quota
- **Dép** : NX-055, NX-052
- **Source** : Antigravity `/swarm` (membre monitor, quota → pause + notice, jamais de retry).
- **Fait quand** : un stall planté (aucun tool in_progress, aucun tour terminé sur la fenêtre T) produit un post `@monitor` à `@all` dans le budget de temps (test) ; le monitor est **0 call modèle** en veille (assertion trace) ; un membre à quota reste `quota_paused` 60 s après réappro → 0 call et 0 retry (mock) ; T par défaut 10 min, calibré par eval (Q7).

### NX-105 · S · Interview de cadrage optionnelle → artifact request approuvé
- **Dép** : NX-071, NX-044
- **Source** : Antigravity `/teamwork` (scoping interview → request artifact → exécution approuvée).
- **Fait quand** : sur tâche large (heuristique de périmètre), une interview optionnelle (élucidation ACP) produit un artifact `request` : périmètre, exigences avec **vérification attendue par exigence**, critères d'acceptation, répertoire de travail ; 0 effet de bord avant approbation (eval) ; le schéma exige une vérification par exigence (test).

### NX-106 · C · Modes d'intégrité (development|demo|benchmark)
- **Dép** : NX-102
- **Source** : Antigravity `/teamwork` (modes d'intégrité, détection de façade).
- **Fait quand** : le mode déclaré dans l'artifact plan paramètre la stricteur du vérificateur (détection de façade : « ça marche » sans exécution réelle du chemin ; benchmark : copie de logique interdite, stdlib seul) ; un test planté par mode ; le mode est enregistré dans l'artifact.

### NX-107 · C · Workflows dynamiques scriptés (post-v1, gate NX-100)
- **Source** : Antigravity `/run-workflow` + Qwen Dynamic Workflows.
- **Fait quand** : (post-v1) script généré (`agent`/`parallel`/`pipeline`, résultats validés par schéma), approbation du script avant exécution, script réutilisable ; un script rejeté ⇒ 0 lancement d'agent ; un résultat hors schéma ⇒ erreur au script ; **l'eval A/B (score+coût) justifie la structure avant activation**.

### NX-108 · C · Arena multi-modèles (post-v1, gate NX-100)
- **Dép** : NX-057
- **Source** : Qwen Agent Arena.
- **Fait quand** : (post-v1) N tentatives en worktrees isolés, comparaison sur les critères, merge du gagnant ; 0 worktree orpheline ; eval A/B avant activation.

### NX-109 · C · Successor-swap par jalon (post-v1)
- **Dép** : NX-105, NX-055
- **Source** : Antigravity `/teamwork` (orCHESTRATOR fresh entre jalons).
- **Fait quand** : (post-v1) entre deux jalons approuvés, le coordinateur est remplacé par une session neuve recevant l'état (plan, briefs, verdicts) sans l'historique complet ; l'état transmis est reproductible (test).

### NX-110 · C · Daemon multi-clients HTTP+SSE (post-v1)
- **Source** : Qwen daemon (permission mediation, budget MCP workspace, backpressure SSE).
- **Fait quand** : (post-v1) bridge ACP→HTTP+SSE ; médiation de permissions multi-clients (défaut `first-responder`, timeout armé synchronously, votes doublés → `already_resolved`); budget MCP **par workspace** (pas par session) ; backpressure SSE bornée.

### NX-111 · C · Eval A/B de l'effacement sélectif de tool-outputs (post-v1, gate NX-100)
- **Dép** : NX-073, NX-076
- **Source** : Anthropic, context editing / memory tool — voir prior-art §1.3.
- **Fait quand** : (post-v1) corpus de sessions 200 K à forte densité `fs.read`/`search` sur modèle mock scripté qui référence tardivement un contenu lu précocement (test de fidélité) ; rapport A/B (avec/sans effacement) sur score, tokens, nombre de re-lectures, nombre de compactions évitées ; **l'eval doit exister avant toute intégration (NX-112→115)**.

### NX-112 · C · `plan_clearing` pur dans `nexum-compact` (gate NX-111)
- **Dép** : NX-046, NX-111
- **Fait quand** : fonction pure (aucune I/O) prenant seq/kind/taille/re-dévabilité, renvoyant les seq à stubber ; constantes `CLEAR_MIN_GAIN`, `CLEAR_HYSTERESIS`, `PROTECTED_FLOOR` dans `nexum-compact` (règle 7, zéro constante ailleurs) ; tests de propriété : jamais un élément non re-dévable, jamais dans le plancher protégé (tour courant + suffixe NX-050), plan vide si gain < `CLEAR_MIN_GAIN`.

### NX-113 · C · Classification re-dévable + stub rédigé (gate NX-111)
- **Dép** : NX-112
- **Fait quand** : mapping depuis `side_effect` §8.1 — effaçable ssi `none` (search, sql lecture) ou `fs.read` ; jamais `shell` ni `fs` write/edit ; le stub (outil, args digest, taille d'origine) ne contient aucun secret (règle 6, test).

### NX-114 · C · Intégration core : pré-passe à `auto`/`hard` (gate NX-111)
- **Dép** : NX-047, NX-113
- **Fait quand** : à `auto`/`hard`, la pré-passe d'effacement s'exécute avant le call de résumé ; ré-estimation post-effacement déterministe (fonction pure de seq + seuils, aucun nouvel état persisté, rejeu `session/load` identique) ; si la fenêtre repasse sous `auto − CLEAR_HYSTERESIS`, le résumé est sauté et un événement « compaction évitée » est tracé ; la mesure API continue de primer pour le déclenchement du résumé (invariant NX-045 préservé) ; table §7.3 inchangée (test de non-régression).

### NX-115 · C · KPI effacement (gate NX-111)
- **Dép** : NX-114, NX-075
- **Fait quand** : `nexum audit`/KPI rapportent « compactions évitées » et « tokens effacés » en plus des métriques existantes (NX-075) ; une structure sans gain mesuré (score ≥ baseline et coût réduit) est retirée du plan d'implémentation (règle 5).

### NX-116 · S · Intégration ACP profonde du swarm — sessions enfants + board écrit par le moteur
- **Dép** : NX-051, NX-052, NX-054, NX-055, NX-058, NX-104
- **Source** : spec §7.1, §7.4, §8.1.
- **Statut** : **reporté** — contradiction spec/SDK à trancher avant implémentation (voir « Écart »).
- **Écart spec/SDK (à trancher)** : la spec §7.1 indique que `session/new` porte `_meta.parent_id` pour les sessions enfants, mais le SDK ACP `NewSessionRequest` (`agent-client-protocol` 5.8.0) n'a **pas** de champ `_meta`. Trancher entre (a) documenter le véhicule réel du `parent_id` (convention Nexum ou champ dédié) et (b) tenir le rattachement parent dans le store via le coordinateur (absent du wire ACP). Décision requise — ne pas modifier la spec silencieusement (AGENTS.md).
- **Périmètre reporté** : membres = sessions ACP enfants visibles par le client (NX-054) ; écriture du board par le **moteur** (API interne, spec §8.1) → `TurnEngine` swarm-aware (progress membre, quota/sleep, monitor, briefs coordinateur) ; coordinateur délégation proposée (NX-058). Le moteur swarm-aware est une **structure** → **eval A/B requis (règle 5 / NX-100)** avant activation.
- **Fait quand** : le véhicule du `parent_id` est tranché (spec ou store) ; 8 membres = 8 sessions ACP enfants visibles ; le moteur (pas le modèle) écrit les posts du board (progress/question/brief) via l'API interne ; l'eval A/B du moteur swarm-aware est archivé (score + coût).
- **Note** : la **gate de sortie M4 est atteinte** au niveau store/swarm (8 membres 0 corruption, kill-9 → démarrage propre, monitor stall, quota pause — testés) et le tool `sql` (lecture seule) rend le board interrogeable. Cette issue tracke le « Fait quand » restant de NX-054/NX-058/NX-104, **pas** la gate M4.

---

## Matrices

### FR → issues
| FR | Issues |
|---|---|
| FR-1 ACP | NX-011→NX-019 |
| FR-2 Tour | NX-006→NX-010 |
| FR-3 Outils | NX-025→NX-031, NX-033, NX-034, NX-035 |
| FR-4 Permissions | NX-032, NX-015, NX-033, NX-034, NX-035 |
| FR-5 Compaction | NX-045→NX-050 |
| FR-6 Contexte | NX-040→NX-044, NX-024 |
| FR-7 Swarm | NX-051→NX-058, NX-104, NX-116 (intégration ACP reportée) |
| FR-8 Vérification | NX-102, NX-103, NX-062→NX-066, NX-071, NX-105, NX-106 |

### UC → issues
| UC | Jalons/issues clés |
|---|---|
| UC-1 Session ACP | M1+M2 (E2, E3, E4, E5) |
| UC-2 Reprise après crash | NX-012, NX-059, NX-060, NX-061 |
| UC-3 Swarm | M4 (E7) + NX-104 |
| UC-4 Compaction | M3 (E6) |
| UC-5 Eval/CI | NX-072→NX-078, NX-080 |

### Priorités (comptage)
- **Must** : E1 (5), E2 (5), E3 (NX-011, 012, 013, 014, 019), E4 (NX-020, 021, 023, 024), E5 (NX-025, 026, 027, 028, 029, 032), E6 (NX-040, 041, 042, 045, 046, 047, 048, 049, 050), E7 (NX-051, 052, 054, 055), E8 (NX-059, 060), E9 (NX-062, 065, 067, 069, 071), E10 (NX-072, 073, 075, 077, 078), E11 (NX-079, 080), E12 (NX-083, 084, 085), NX-100, NX-102 → **57 Must**.
- **Should** : NX-015, 016, 017, 018, 022, 030, 031, 033, 034, 035, 043, 044, 053, 056, 057, 058, 061, 063, 064, 066, 068, 074, 076, 081, 082, NX-103, NX-104, NX-105 → **28 Should**.
- **Could (post-v1)** : NX-070, NX-106, NX-107, NX-108, NX-109, NX-110, NX-111, NX-112, NX-113, NX-114, NX-115 → **11 Could**.

## Chemin critique

`NX-004 → NX-006 → NX-013 → NX-017 → NX-046 → NX-048 → NX-102 → NX-075`

(store → moteur → prompt ACP → plan updates → seuils → call de résumé → vérification sur trace → KPI)

## Séquence de livraison

1. **M0** (E1) → CI verte.
2. **M1** (E2, E3 minimal, E4, E5, NX-079/080) → tour local complet.
3. **M2** (E3 restant, NX-072/073) → TCK 100 % + evals en CI.
4. **M3** (E6) → compaction fiable (table exacte, breaker, invariant).
5. **M4** (E7, E8, NX-104) — partiellement parallélisable avec M5 après M3 (swarm et vérification sont indépendantes).
6. **M5** (E9, E10, E14 : NX-102→NX-106) → Guard & Score complets.
7. **M6** (E11 restant, E12) → audit complet vert, docs.

## Questions ouvertes

- Q6 (rétention mémoire) → trancher dans `NX-042`.
- Q7 (fenêtre T du `@monitor`) → calibrer par eval au M4 (`NX-104`).
- Q1→Q5 : tranchées — voir spec §14.
