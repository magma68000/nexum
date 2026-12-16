# Prior art — Nexum

- **Statut** : v1.1 (2026-12-11).
- **Rôle** : traçabilité source → idée → décision → issue → eval. Toute structure ajoutée exige un eval A/B score+coût (`NX-100`) ; ce fichier documente l'origine de chaque import et les idées **non** importées (avec la raison).
- Méthode : articles lus intégralement ; dépôts inspectés en lecture seule (clones temporaires) : `QwenLM/qwen-code`, `openai/codex` (codex-rs), `block/goose`.

## 1. Articles fondateurs (base de conception)

### 1.1 Google Cloud — boucle en 4 couches (Learn / Guard / Review / Score)
- URL : https://x.com/GoogleCloudTech/status/2129999268446400616
- Apport : structure de la boucle d'agent en 4 couches ; chaque couche a un contenu identifiable et mesurable.
- Import : §1.1 de la spec (table Learn/Guard/Review/Score → sections du harness) ; couche Score = §11 (evals, bench, KPI, audit).

### 1.2 Anthropic — « Unhobbling agent harnesses »
- URL : https://claude.dev/blog/unhobbling-agent-harnesses/
- Chiffres mesurés **référence, non garantie** (autres stacks, autres modèles) :
  - +11 % de coût pour les boosters (IMPORTANT/MUST/CRITICAL) ;
  - +23 % pour les rituels de vérification ;
  - +55 % pour la délégation forcée ;
  - +89 % pour un reviewer par tool-call ;
  - budget 6 K tokens → 41 % de succès vs 40 K → 100 % (les ressources sont un signal) ;
  - audit du harness : −23 % de coût après retrait de structures sans gain.
- Import : §1.2 (principes), §1.3 règles 2/3/4/5 (pas de rituels, délégation proposée, pas de boosters, eval A/B), §11 (audit de poids mort, KPI).

### 1.3 Anthropic — Context editing & memory tool (context management)

- URL : https://www.anthropic.com/news/context-management (29 sept. 2025) ; doc technique : https://platform.claude.com/docs/en/build-with-claude/context-editing.
- Mécanisme inspecté (`clear_tool_uses_20250919`, API Claude) : effacement **côté serveur**, avant que le prompt n'atteigne le modèle ; les résultats de tool-calls les plus anciens sont effacés en premier (ordre chronologique) et remplacés par un texte indicatif (placeholder) ; paramètres : `trigger` (seuil de tokens d'entrée), `keep` (N derniers tool-uses jamais effacés), `clear_at_least` (gain minimum de tokens par passe), `exclude_tools` (outils jamais effacés) ; un tool-call `async` en cours (`status: running`) n'est jamais effacé, ni ses résultats. Outil **memory** séparé : stockage fichier côté client, persistant entre sessions, hors fenêtre de contexte.
- Chiffres mesurés **référence, non garantie** (autre stack, autre eval interne Anthropic) : effacement seul = **+29 %** sur un eval de recherche agentique interne ; effacement + mémoire = **+39 %** ; sur un eval de 100 tours de recherche web, l'effacement réduit la consommation de tokens de **84 %** et permet de terminer des workflows qui échoueraient sinon par épuisement du contexte. L'effacement **invalide le cache de préfixe** à partir du point effacé — documenté par Anthropic comme un coût à amortir en effaçant par lots suffisamment gros (`clear_at_least`).
- Décision : **non importé en v1**, tracé pour un import post-v1 gated par eval propre (les chiffres Anthropic ne transfèrent pas tels quels — même réserve que §1.2) :

| Élément Anthropic | Décision Nexum | Issue |
|---|---|---|
| Effacement serveur des tool-results les plus anciens, remplacés par un placeholder, avant d'atteindre le modèle | Pré-passe pure dans `nexum-compact` à `auto`/`hard` (échelle §7.3 inchangée), stub explicite, jamais de modification du store | NX-111→NX-114 |
| `keep` (N derniers tool-uses protégés) | Plancher protégé (`PROTECTED_FLOOR`) couvrant le tour courant + le suffixe retenu (NX-050) | NX-112 |
| `clear_at_least` (gain minimum par passe) | `CLEAR_MIN_GAIN` : pas d'effacement si le gain est marginal | NX-112 |
| `exclude_tools` | Classification re-dévable dérivée de `side_effect` §8.1 — effaçable ssi `none`/`fs.read`, jamais `shell`/`fs` write | NX-113 |
| Tool-call async en cours jamais effacé | Couvert par le plancher protégé (tour courant) | NX-112 |
| Invalidation du cache de préfixe, amortie par lots | Effacement en un seul lot au déclenchement `auto`/`hard` (pas en continu) | NX-114 |
| Outil **memory** (fichier, persistant, hors fenêtre) | Couvert architecturalement par l'existant : carte AGENTS.md, mémoire sémantique (`NX-042`), skills — pas un nouvel import | NX-042 |
| Eval interne Anthropic (+29 %/+39 %/−84 %) | **Non repris comme preuve** : gate propre requis (règle 5) — voir NX-111 | NX-111 |

## 2. Antigravity (Google)

Sources lues : docs `/swarm`, `/teamwork`, `/goal`, `/run-workflow`, artifacts, ACP (`agy acp`).

| Idée | Décision Nexum | Issue |
|---|---|---|
| Coordinateur + workers nommés + briefs publics + board | Swarm v1 : membres = sessions ACP enfants, board SQL comme **seule** source de coordination, briefs persistés | E7 (NX-051→NX-058) |
| Vérification par les pairs (verifier 2–4) | Rôle `verifier` existant ; la vérification **finale** de session reste unique (règle 2) — pas de reviewer par tool-call | NX-102, NX-065 |
| Membre `@monitor` (détecte le silence, 0 token) | Importé : stall = aucun tool in_progress + aucun tour terminé sur T ; post `@all` ; 0 call modèle en veille | NX-104 |
| Quota épuisé → pause + notice, jamais de retry auto | Importé : `quota_paused` + notice au board, reprise explicite | NX-104 (avec NX-055) |
| Worktrees par membre (défaut partagé) | Importé avec défaut partagé : worktree **à la demande** (décision Q3) | NX-057 |
| Sleep/wake des membres | Importé : dormant = 0 call modèle, réveillé par mention | NX-053 |
| `/teamwork` : interview de cadrage → artifact « request » approuvé | Importé : interview optionnelle (elicitation) → artifact `request` gate les écritures larges | NX-105, NX-071 |
| `/teamwork` : modes d'intégrité (development/demo/benchmark) | Importé (Could) : le mode paramètre la stricteur du vérificateur (détection de façade) | NX-106 |
| `/teamwork` : successor-swap entre jalons (orchestrateur neuf) | Reporté post-v1 | NX-109 |
| `/teamwork` : gates adversariaux (Critic/Challenger/Auditor) | **Non importé** : coût de structure non justifié en v1 (règle 2, +89 % reviewer par appel) ; un vérificateur unique sur trace suffit au périmètre v1 | — |
| `/goal` : objectif + stop hook + « pas d'évidence ⇒ pas fini » + attend les helpers | Importé : critères structurés + vérificateur sur trace bornée + mode objectif (≤ 3 reprises) | NX-102, NX-103 |
| `/run-workflow` : workflows scriptés (agent/parallel/pipeline, résultats schématisés, script approuvé, réutilisable) | Reporté post-v1, gated par eval A/B | NX-107 |
| Artifacts (plan/diff/walkthrough + feedback) | Importé : plan/request (approuvé), diff (généré par le harness), walkthrough | NX-062, NX-063, NX-064, NX-071 |
| ACP (`agy acp` comme sous-processus) | Confirme la stratégie : Nexum **agent** ACP v1 (le client reste l'UI) | §7.1, Q4 |

## 3. Qwen Code

Sources lues : README, doc de design de l'auto-compaction + **code livré**, système Goals, Agent Teams, série de docs « daemon deep dive », scoring SWE-bench.

### 3.1 Compaction (source du §7.3 — source unique)

Code inspecté : `packages/core/src/services/chatCompressionService.ts` (fonction `computeThresholds` et constantes). La formule **livrée** a évolué par rapport au doc de design (2026-05-14) : le terme absolu est un **plafond** combiné par `min` (et non un plancher par `max`), et le `max_output` du résumé est **dynamique**. C'est la version livrée qui est reprise :

| Élément | Valeur Qwen (livrée) | Nexum §7.3 |
|---|---|---|
| `DEFAULT_PCT` | 0.85, configurable (`autoCompactThreshold`) | 0.85, configurable 0.0..=1.0 (Q1) |
| `SUMMARY_RESERVE` | 20 000 = plafond de `max_output` du résumé | identique |
| `AUTOCOMPACT_BUFFER` | 13 000 (distance auto → effective) | identique |
| `WARN_BUFFER` | 20 000 (warn = auto − 20 K) | identique |
| `HARD_BUFFER` | 3 000 (`hard = min(window, max(effective − 3 K, auto + 3 K))`) | identique (+ `SAFETY_MARGIN` 1 K pour le call) |
| `MAX_CONSECUTIVE_FAILURES` | 3 (breaker ; le hard bypasse) | identique |
| Combinatoire | `auto = plafond > 0 ? min(pct×window, plafond) : pct×window` | identique |
| `max_output` du résumé | **dynamique** : `min(plafond, max(1, window − input_estimé − marge))` | identique (invariant budgétaire) |
| Estimation | chars/4, **CJK ×1.5**, images | identique (±30 %) |
| Format du résumé | directive : bloc d'analyse puis **snapshot structuré** | identique (fichiers, décisions, tâches ouvertes, état swarm) |
| Instructions additionnelles (hooks) | plafond 4 000 caractères | identique |
| Échec sur `max_tokens` | NOOP | identique |

- Décision : **la formule livrée est normative** pour §7.3 ; la table de référence est unit-testée (NX-046). Le risque documenté par Qwen (petites fenêtres dégénérées) est couvert par le `max_output` dynamique : le résumé se rétrécit au lieu de déborder.

### 3.2 Goals

| Idée | Décision Nexum | Issue |
|---|---|---|
| Objectif structuré (Outcome / Done when / Must not / Budget / On block / Context) | Importé : `CompletionCriteria` de même forme | NX-102 |
| Vérificateur sur le transcript : fenêtre bornée (~256 Ko), lecture antichronologique, « pas d'outil décisif ⇒ pas fini » | Importé : fenêtre ≤ 256 Ko antichronologique, evidence → ids de tool-calls | NX-102 |
| Propose_goal : l'objectif est **approuvé** avant d'activer le mode | Importé : critères rattachés à l'artifact plan approuvé | NX-102, NX-071 |
| Détection de non-progrès (temps écoulé sans avancement) | Absorbé par le mode objectif (temps écoulé dans le rappel) | NX-103 |
| Budgets d'objectif (turns/tokens/minutes) | Importé : champ `budget` des critères + budgets de session | NX-102, NX-007 |

### 3.3 Agent Teams & Arena

| Idée | Décision Nexum | Issue |
|---|---|---|
| Agent Teams : leader + teammates, task list partagée avec owner, `request_shutdown` leader-only, worktrees épinglés au leader | Référence d'implémentation (inspecté : `packages/core/src/agents/team/`). Nexum garde le **board SQL** comme source unique de coordination (pas de task list parallèle) ; l'ownership exclusive par fichier est assurée par les locks | E7 |
| Agent Arena : N tentatives multi-modèles en worktrees, garde la meilleure | Reporté post-v1, gated NX-100 | NX-108 |
| Dynamic Workflows : scripts générés réutilisables | Reporté post-v1, gated NX-100 | NX-107 |
| LSP pour la navigation du code | **Non importé** : tree-sitter choisi (zéro serveur externe, déterministe, testable hors IDE) | NX-041 |
| Scoring SWE-bench version par version (7 versions, 76,4–77,8 %) | Référence de la couche Score : le harness se score **version à version** ; Nexum le fait par evals + bench + audit (pas de SWE-bench en v1) | §11, NX-075 |

### 3.4 Daemon (docs `docs/developers/daemon/`)

| Idée | Décision Nexum | Issue |
|---|---|---|
| Permission mediation multi-clients : 4 politiques (`first-responder`, `designated`, `consensus`, `local-only`) ; timeout armé **synchroniquement** dans `request()` ; FIFO borné des votes résolus ; cancel-sentinel protégé | v1 = client unique : vote unique + timeout + déjà-résolu (NX-015). La table des 4 politiques est la référence pour le daemon post-v1 | NX-015, NX-110 |
| Budget MCP **par workspace** : slots par nom de serveur, réservation synchrone avant `await`, hystérésis 75 % / 37,5 %, modes `off|warn|enforce`, refus groupés en batch | Importé dans la médiation v1 (par session en v1, par workspace au daemon) | NX-034, NX-110 |
| Event bus SSE + backpressure ; error taxonomy versionnée | Référence pour le daemon post-v1 | NX-110 |

## 4. Codex-rs (OpenAI, Rust)

Inspecté : `codex-rs/` (structure des crates + `sandboxing/src/lib.rs`, `linux-sandbox/src/seccomp.rs`, templates `.sbpl` Seatbelt).

| Élément observé | Usage pour Nexum |
|---|---|
| `sandboxing` : backends par OS (bwrap+Landlock+seccomp / Seatbelt `.sbpl` / Windows MXC), `SandboxManager`, policy fs+réseau, enregistrement des **violations** typées, `sandbox_integrity` (intégrité du binaire de sandbox), PID namespace, scratch | Référence d'implémentation de `NX-035` (Should, best-effort) : le pattern policy-par-OS + violation-typée + refus (pas dégradation silencieuse) est repris |
| `execpolicy` / `execpolicy-rules` : règles allow/deny sur les commandes | Référence de `NX-033` (classification shell) |
| Autres crates notables (`message-board`, `worktree`, `rollout-trace`, `skills`, `turn-milestones`) | Confirme la pertinence des éléments choisis (board, worktrees, traces, skills) ; topologie différente → aucun import direct |

## 5. Goose (Block)

- Le pattern **flock** (leader + board + worktrees, en Rust) était documenté ; **non retrouvé dans l'arbre inspecté** (recherche de répertoire/fichiers : absent au moment de l'inspection).
- Décision : aucun import ; Antigravity (`/swarm`) et Qwen (Agent Teams) fournissent les références équivalentes déjà exploitées.

## 6. Décisions tranchées et reports

- **Q1** (pct et combinatoire) : formule livrée Qwen — 0.85 configurable, plafond par `min`, `hard` ≥ `auto + 3 K` et ≤ fenêtre, `max_output` dynamique. → spec §14, §7.3, NX-046.
- **Q2** (board) : sessions ACP enfants uniquement en v1 ; `_nexum/board` post-v1. → spec §14, §7.1.
- **Q3** (isolation des membres) : workspace partagé par défaut, worktree à la demande. → spec §14, NX-057.
- **Q4** (client ACP) : hors v1. → spec §2.2.
- **Q5** (store) : par workspace, `.nexum/` hors root d'écriture du modèle. → spec §14, §10.2.
- **Q8** (effacement sélectif de tool-outputs, Anthropic context editing) : non importé en v1 ; tracé post-v1, gated par eval propre NX-111 avant toute intégration NX-112→NX-114. → spec §14, §1.3.
- **Post-v1** : NX-107 (workflows), NX-108 (arena), NX-109 (successor-swap), NX-110 (daemon), NX-111→NX-115 (effacement sélectif), extension `_nexum/board`, client ACP.
- **Non importé (raison)** : gates adversariaux (coût, règle 2), LSP (tree-sitter), budget MCP par session vs workspace (workspace retenu, référence Qwen), permissions `consensus`/`designated` (client unique en v1), effacement sélectif de tool-outputs (règle 5 — aucun eval propre encore produit, cf. Q8).

## 7. Règle de contrôle

Chaque ligne des tableaux ci-dessus est soit une issue du backlog, soit explicitement non importé avec raison. Une idée nouvelle d'une source existante suit le même chemin : issue + eval A/B (`NX-100`).
