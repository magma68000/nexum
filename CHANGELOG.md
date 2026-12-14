# Changelog — Nexum

Tous les changements notables, organisés par **jalon** (M0→M6). Format inspiré
de [Keep a Changelog](https://keepachangelog.com/fr/1.0/) ; la numérotation des
issues `NX-nnn` vit dans [`docs/spec/backlog.md`](docs/spec/backlog.md).

## [M6] — Finition (2026-12-12)

### Ajouté
- **Redaction** : catalogue de motifs **versionné** (`CATALOG_VERSION`) et
  **testé par famille** (bearer, openai, github, aws-access-key, slack, google,
  keyed-env) ; famille « secrets d'env » ajoutée (`NX-083`).
- **Documentation** : `README` (sommaire de la spec), `SECURITY.md` (limites
  tracées), client ACP minimal **testé** (`nexum-acp/examples/acp_client.rs`)
  qui connecte et pilote un tour (`NX-084`).
- **Changelog + notes de sécurité** : limites (terminal client, sandbox
  best-effort, TCK expérimental) documentées et tracées (`NX-085`).
- Gate M6 : `nexum audit` complet vert, docs.

## [M5] — Guard & Score (2026-12-12)

### Ajouté
- **Guard** (`nexum-core::verification`) : critères structurés, verdict,
  contrôle d'évidence « pas d'évidence ⇒ pas fini », prompt de vérification
  neutre, trace bornée (256 Ko antichronologique), mode objectif (≤ 3
  reprises). La **fausse complétion est rejetée** ; une seule vérification de
  fin de tour (`NX-102`, `NX-065`).
- **lint-prompt** : détecteur d'anti-patterns (boosters, rituels, injonctions)
  + scanner de littéraux + gate CI (`NX-067`).
- **KPI + audit** : couche Score `nexum-verify` (KPI pur), `store.kpi_counts`,
  commande `nexum audit` (KPI + TCK + bench + poids mort, `--fast`)
  (`NX-075`, `NX-078`).
- **Eval A/B** : `xtask ab` (structure « guard » on/off, métrique de justesse,
  rapport archivé `.nexum/ab/`) ; règle `NX-100` opérationnelle (`NX-076`).

## [M4] — Swarm socle & reprise (2026-12-11)

### Ajouté
- **Swarm socle** : `nexum-swarm` (board SQL, membres = sessions, lock de
  fichier, worktrees à la demande, sleep/wake) (`NX-051`, `NX-052`).
- **Reprise** : kill-9 → démarrage propre, monitor de stall, quota → pause sans
  retry (`NX-054`, `NX-058`, `NX-104`).
- **Tool `sql`** (lecture seule) : le board est interrogeable (`NX-055`).
- **Issue spec `NX-116`** : intégration ACP profonde du swarm (sessions enfants
  + board écrit par le moteur) reportée, décision spec ouverte (`_meta.parent_id`).

## [M3] — Compaction fiable (2026-12-11)

### Ajouté
- **Compaction** échelle warn/auto/hard, source unique `nexum-compact`,
  invariant budgétaire vérifié sur 10 K→1 M, NOOP sur `max_tokens`
  (`NX-040`→`NX-050`).

## [M2] — ACP v1 complet + evals CI (2026-12-10)

### Ajouté
- **ACP v1** : `initialize`/`session/*`, capacités client `fs`/`terminal`,
  mises à jour, annulation JSON-RPC ; **TCK 100 %** (`NX-018`).
- **Evals en CI** : `xtask eval` + gate (`NX-072`, `NX-073`).

## [M1] — Tour local (2026-12-09)

### Ajouté
- **Moteur de tour** (`TurnEngine`), budgets, annulation (`NX-013`).
- **4 outils généraux** : shell (PTY), fs, search, sql ; permissions par défaut
  `ask` + règles persistées (`NX-020`→`NX-032`).
- **CLI** : interactif (REPL + `/context`), headless (sortie JSON), `--acp`
  (`NX-079`, `NX-080`, `NX-081`).

## [M0] — Socle (2026-12-08)

### Ajouté
- **Store** SQLite (WAL) + migrations + facade async (`NX-005`).
- **xtask** : bench (baseline ±5 %), TCK, eval, graphe de dépendances (`NX-002`).
- **CI** : `clippy -- -D warnings`, tests, TCK, eval, gate de bench.
