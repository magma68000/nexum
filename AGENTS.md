# AGENTS.md — Nexum

Harness d'agent de code en Rust, pilotable via le protocole ACP (Agent Client Protocol v1).
Document de référence pour les agents (et humains) travaillant dans ce dépôt.

## Ce qui existe en référence
- **Spécification technique** : `docs/spec/nexum-harness-spec.md` — lire avant de concevoir un module.
- **Backlog d'issues** : `docs/spec/backlog.md` — issues `NX-nnn`, priorités Must/Should/Could, dépendances, jalons M0→M6.
- **Prior art** : `docs/spec/prior-art.md` — sources de conception (Google, Anthropic, Antigravity, Qwen Code, Codex) et traçabilité source → décision → issue.

## Structure du workspace
| Crate | Rôle |
|---|---|
| `crates/nexum-core` | `TurnEngine`, budgets, horloge |
| `crates/nexum-acp` | serveur ACP v1 (`agent-client-protocol` 5.8) |
| `crates/nexum-model` | trait `ModelProvider` + backends openai/anthropic/gemini |
| `crates/nexum-tools` | shell/PTY, fs, search, sql, permissions, sandbox |
| `crates/nexum-context` | carte AGENTS.md, mémoire, skills, repo map (tree-sitter) |
| `crates/nexum-compact` | échelle de seuils warn/auto/hard, estimation, rétention |
| `crates/nexum-swarm` | board SQL, membres, worktrees, sleep/wake |
| `crates/nexum-verify` | critères de complétion, vérification unique |
| `crates/nexum-store` | SQLite (WAL), migrations |
| `crates/nexum-eval` | evals macro + assertions sur la trace |
| `crates/nexum-cli` | binaire : interactif, headless, `--acp` |
| `xtask/` | bench, TCK, eval, lint de prompt |

## Commandes
- `cargo build --workspace` puis `cargo clippy --workspace -- -D warnings`
- `cargo test --workspace`
- `cargo run -p xtask -- bench` (gate de non-régression perf)
- `cargo run -p xtask -- tck` (ACP Test Compatibility Kit, 100 % exigé)
- `cargo run -p xtask -- eval` (evals macro + trace)
- `cargo run -p xtask -- lint-prompt` (anti-patterns)

## Règles non négociables (détail : spec §1.3)
1. **Outils généraux** (shell, fs, search, sql). Ne pas ajouter d'outils étroits qui se recouvrent.
2. **Pas de rituels de vérification**, pas de reviewer par tool-call. Une seule vérification de fin contre des critères explicites.
3. **Délégation proposée, jamais imposée.** Pas de rôles de sous-agents figés.
4. **Pas de boosters** (IMPORTANT/MUST/CRITICAL) ni de consigne à écrire le raisonnement ; l'effort se pilote par paramètre.
5. Toute structure ajoutée (règle, consigne, étape, outil, sous-agent) **exige un eval A/B score+coût** joint (NX-100).
6. **Aucun secret** dans les logs, traces, artifacts ou contenu d'outils renvoyé au modèle.
7. Les seuils de compaction ont une **source unique** : `nexum-compact` (constantes §7.3 de la spec).
8. Le chemin critique et la numérotation des issues vivent dans `docs/spec/backlog.md` — ne pas renuméroter.

## En cas de doute
1. Lire la section de la spec correspondante.
2. Lire l'issue concernée du backlog (critères « Fait quand »).
3. Si la décision contredit la spec : ouvrir une issue, ne pas modifier la spec silencieusement.
