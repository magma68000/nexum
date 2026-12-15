# Nexum — Inventaire des issues NX (audit Performance & Product Evolution)

> Livrable 4 de la mission « Performance & Product Evolution ». Date : 2026-12-14.
> Sources vérifiées : historique Git (`docs/spec/backlog.md` dernière version : `git show f86e70f:docs/spec/backlog.md`), dossier `nexum-issues/`, audits de code réels au HEAD `ec48a54`.
> Règles respectées : aucune duplication d'issue existante ; aucune issue déjà résolue réinventée ; **NX-033 n'est pas réintroduit** sans spécification formalisée (NX-FU-02 reste le point d'entrée de ce sujet).

---

## 1. Statut réel des issues de `nexum-issues/` (vérifié par code)

L'audit sécurité a établi, avec preuves fichier:ligne, que `README.md` était périmé. **Le README a été mis à jour** par cette mission pour refléter le HEAD.

| Issue | Ancien statut (README) | Statut réel au HEAD | Preuve principale |
|---|---|---|---|
| P0-A (IDs SQLite collision) | Ouvert | **Corrigé** | IDs préfixés session (`{sid}-m-{seq}`, `{sid}-c-{seq}`), mock seedé par instance, tests multi-sessions |
| P0-B (sur-comptage tokens) | Ouvert | **Corrigé** | Delta d'itération (`lib.rs:547`), store additif, tests `spent_tokens_sum_of_iteration_deltas` etc. |
| P0-C (crash recovery) | Ouvert | **Corrigé** | Vocabulaire `SideEffect`, migration v3, `recover_orphans`/`repair_history` câblés aux 4 points d'entrée |
| P0-D (bypass SQL read-only) | Fermé — lot 1 | **Corrigé** (confirmé) | Garde lexicale + `stmt.readonly()`, tests des 3 vecteurs |
| P0-E (portée règles shell) | Ouvert | **Corrigé** | Cible = commande complète normalisée, downgrade fail-closed `AllowAlways` |
| P0-F (confinement fs) | Ouvert | **Corrigé** | Deny `.nexum` lexical + canonique + casse, jonctions refusées ; résidu TOCTOU assumé |
| P0-G (redaction secrets) | Ouvert | **Corrigé à ~95 %** | Redaction aux 8 frontières + migration v4 ; **résidu : erreurs d'outils non redigées vers le modèle → NX-FU-05** |
| P0-H (gate graphe) | Ouvert | **Corrigé** | Filtre `kind: null`, anti-vacuité, 4 méta-tests |
| NX-FU-01 (sessions ACP) | Sujet complémentaire | **Corrigé** | Leases atomiques, `-32905`/`-32906`, sweep sans purge de tour actif |
| NX-FU-02 (classification shell) | Sujet complémentaire | **Partiel — assumé** | Détection best-effort fail-closed, pas de parseur (contrainte documentée dans l'issue) |
| NX-FU-03 (logs/redaction) | Sujet complémentaire | **Tranché** | Option 1 : zéro subscriber, promesse documentaire alignée |
| NX-FU-04 (artifacts) | Sujet complémentaire | **Corrigé** | Confinement partagé, `sanitize_filename`, chemin validé avant écriture |

## 2. Issues à créer — faites par cette mission

Deux nouvelles issues, créées dans `nexum-issues/` (système existant, format respecté) :

| Issue | Titre | Origine | Coût | Lot roadmap |
|---|---|---|---|---|
| **NX-FU-05** | Redaction du chemin d'erreur des outils avant renvoi au modèle | security N1 (`nexum-core/src/lib.rs:1500`) | S | R-02 (P0) |
| **NX-FU-06** | Allowlist d'environnement pour les enfants PTY | security N2 (`shell_tool.rs:92-103`) | M | R-05 (P0) |

## 3. Issues à créer — candidates (sur arbitrage, non créées)

Regroupées pour éviter la prolifération ; chacune est documentée dans l'audit (`ARCHITECTURE_ASSESSMENT.md` §1.5) :

| ID proposé | Titre | Origine | Coût | Lot roadmap |
|---|---|---|---|---|
| NX-FU-07 | Révocation des règles de permission + garde `remember` (préfixe vide) | security N3 + N5 | S-M | R-02 + R-15 |
| NX-FU-08 | Tool `sql` scopé par session (filtre obligatoire ou vue) | security N4 | M | R-15 |
| NX-FU-09 | Plafond d'octets sur `fs read` | security N6 | S | R-15 |
| NX-FU-10 | Rétention/nettoyage des dumps PTY de test (`nexum-pty-silence-*.txt`) | security N7 | S | R-15 |
| NX-FU-11 | Modèle de menace prompt injection indirecte dans SECURITY.md | security N8 | S | R-15 |

## 4. Issues du backlog (historique) — mise en correspondance avec la roadmap

Issues existantes **toujours ouvertes**, qu'il ne faut PAS dupliquer ; les lots de la roadmap les absorbent :

| Issue backlog | État réel | Absorbée par |
|---|---|---|
| NX-077 (gate bench ±5 %) | Ouvert de facto (`BENCHMARKS = &[]`) | **R-01** |
| NX-103 (mode objectif) | Code fait dans core, branchement production manquant | **R-08** |
| NX-054 (sessions ACP enfants) | Persistance swarm prête, exécution absente | **R-11** |
| NX-055 (quota par membre) | Table budgets prête, jamais consultée | **R-11 + R-06** |
| NX-058 (coordinateur délégation) | Non fait | **R-11** |
| NX-104 (@monitor + pause quota) | `monitor_should_wake` pur et testé, jamais branché | **R-11 + R-17** |
| NX-116 (intégration ACP profonde swarm) | Issue à spec écrite, reportée (décision M4 documentée dans le commit `4377059`) | **R-11** (garder la spec NX-116 comme base, ne pas renuméroter) |
| NX-069 (traces JSONL) | Non fait | **R-17** |
| NX-030 (tool search) | Non fait (registre actuel : fs/shell/sql uniquement) | **R-22** |
| NX-066 (coût du vérificateur) | Non fait (`run_verifier` ne compte pas l'usage) | **R-08** |
| NX-023 (mapping maxOutputTokens/contextWindow par modèle) | Partiel (fenêtre mock configurable ; `max_output_tokens` figé 4 096) | **R-06 sous-partie 4** |
| NX-022 (backends anthropic/gemini) | Non fait | Post-v1, hors roadmap actuelle |
| NX-034 (client MCP) | Non fait | Post-v1 |
| NX-035 (sandbox OS) | Non fait (hors v1 selon SECURITY.md) | **R-21** (étude) |
| NX-070 (export OTLP) | Non fait (optionnel) | Post-v1 |
| NX-105 (interview de cadrage) | Non fait | Post-v1 |
| NX-106 (modes d'intégrité) | Non fait | Post-v1 |
| NX-107→NX-110 (workflows dynamiques, arena, successor-swap, daemon HTTP+SSE) | Non faits (C, post-v1) | Hors roadmap actuelle (NX-110 adjacent à R-18) |
| NX-111→NX-115 (effacement sélectif, gates en chaîne) | Non faits (C, post-v1, gate NX-100) | Hors roadmap actuelle |

Issues du backlog **effectivement réalisées et verrouillées par tests** (ne pas rouvrir) : NX-001→NX-029, NX-031, NX-032, NX-040→NX-050 (NX-040 partiel : carte hiérarchique codée mais seule la racine injectée — voir R-19), NX-051→NX-053, NX-056, NX-057, NX-059→NX-065, NX-067, NX-068, NX-071→NX-076, NX-078→NX-085, NX-100, NX-102.

## 5. Points de vigilance documentaires

1. **NX-033** (classification shell) : interdit de réintroduire sans spécification formalisée. NX-FU-02 (partiel assumé, fail-closed) est le seul point d'entrée valide.
2. **`docs/spec/backlog.md`** : supprimé de l'arbre de travail (décision documentée dans AGENTS.md). Cet inventaire ne le restaure pas ; il référence l'historique Git (`f86e70f`) comme source de numérotation. **Ne pas renuméroter** les issues existantes.
3. **P0-B** : issue et README marqués « Ouvert » alors que le correctif est testé au HEAD — corrigé dans le README par cette mission ; l'issue P0-B elle-même peut être marquée résolue lors du prochain lot touchant nexum-issues (modif légère, à valider).
4. Les nouveaux lots R-xx de la roadmap **ne créent pas** de nouvelles numérotations NX (elles réutilisent les issues existantes ou les NX-FU-xx proposés) — l'attribution de nouveaux numéros NX-1xx relève de l'arbitrage du propriétaire du backlog.

## 6. Actions effectuées par cette mission (issues)

| Action | Fichier | Nature |
|---|---|---|
| Mise à jour statuts | `nexum-issues/README.md` | Table de statuts corrigée + note de mise à jour datée |
| Création | `nexum-issues/NX-FU-05-tool-error-redaction.md` | Nouvelle issue (résidu P0-G, règle 6) |
| Création | `nexum-issues/NX-FU-06-pty-child-env.md` | Nouvelle issue (environnement PTY, règle 6) |
| Inventaire | `docs/roadmap/NX_ISSUES_INVENTORY.md` | Ce document |
