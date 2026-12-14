//! Schéma de la base (spec §6) — migrations versionnées.

/// Migration v1 : toutes les tables du modèle de données (spec §6).
pub const MIGRATION_V1: &str = r#"
CREATE TABLE sessions (
  id TEXT PRIMARY KEY,
  cwd TEXT NOT NULL,
  model TEXT NOT NULL,
  config TEXT NOT NULL DEFAULT '{}',
  created_at INTEGER NOT NULL,
  ended_at INTEGER
);

CREATE TABLE turns (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  stop_reason TEXT,
  tokens_in INTEGER NOT NULL DEFAULT 0,
  tokens_out INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE messages (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  role TEXT NOT NULL,
  content TEXT NOT NULL,
  model TEXT,
  created_at INTEGER NOT NULL,
  UNIQUE (session_id, seq)
);

CREATE TABLE tool_calls (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  turn_id TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  kind TEXT NOT NULL,
  status TEXT NOT NULL,
  args TEXT NOT NULL,
  result TEXT,
  side_effect TEXT NOT NULL DEFAULT 'none',
  created_at INTEGER NOT NULL,
  UNIQUE (session_id, seq)
);

CREATE TABLE compactions (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  trigger TEXT NOT NULL,
  input_tokens INTEGER NOT NULL,
  summary TEXT NOT NULL,
  retained INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  UNIQUE (session_id, seq)
);

CREATE TABLE budgets (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  max_turns INTEGER NOT NULL,
  max_tokens INTEGER NOT NULL,
  max_duration_ms INTEGER NOT NULL,
  spent_turns INTEGER NOT NULL DEFAULT 0,
  spent_tokens INTEGER NOT NULL DEFAULT 0,
  started_at INTEGER NOT NULL
);

CREATE TABLE permission_rules (
  id TEXT PRIMARY KEY,
  session_id TEXT,
  scope TEXT NOT NULL,
  rule TEXT NOT NULL,
  decision TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE compaction_state (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  consecutive_failures INTEGER NOT NULL DEFAULT 0,
  last_failure_at INTEGER
);

CREATE TABLE artifacts (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  path TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'draft',
  created_at INTEGER NOT NULL
);

CREATE TABLE members (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  role TEXT NOT NULL,
  model TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  worktree TEXT,
  created_at INTEGER NOT NULL
);

CREATE TABLE board_posts (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  author TEXT NOT NULL,
  target TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'msg',
  body TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

CREATE TABLE file_locks (
  path TEXT PRIMARY KEY,
  owner TEXT NOT NULL,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  acquired_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);

CREATE TABLE worktrees (
  path TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  member_id TEXT REFERENCES members(id) ON DELETE SET NULL,
  created_at INTEGER NOT NULL
);

-- Compteur de `seq` par session (NX-009) : l'allocation est un upsert
-- atomique (lecture MAX + incrémentation dans la même opération),
-- donc sûre même si plusieurs outils s'exécutent en parallèle.
CREATE TABLE seq_counters (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  next_seq INTEGER NOT NULL
);

CREATE INDEX idx_turns_session ON turns (session_id);
CREATE INDEX idx_messages_session ON messages (session_id);
CREATE INDEX idx_tool_calls_session ON tool_calls (session_id);
CREATE INDEX idx_board_session ON board_posts (session_id);
"#;

/// Migration v2 : mémoire sémantique de workspace (backlog NX-042, Q6).
///
/// La mémoire est **par workspace** (le store vit dans `.nexum/`, Q5) : pas
/// de `session_id`. La rétention (N max + LRU) est appliquée par le moteur
/// via [`crate::Store::remember_lru`] — la décision de politique est tranchée
/// dans `nexum-context`.
pub const MIGRATION_V2: &str = r#"
CREATE TABLE memories (
  key TEXT PRIMARY KEY,
  content TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  last_used_at INTEGER NOT NULL
);
"#;

/// Migration v3 : vocabulaire side_effect canonique + table des leases.
///
/// P0-C : les valeurs héritées (`file`, `command`) sont converties en
/// vocabulaire canonique spec §9 (`fs`, `shell`, aligné sur
/// `nexum_swarm::side_effect`). La table `leases` porte la reprise
/// multi-processus (NX-FU-01).
pub const MIGRATION_V3: &str = r#"
-- P0-C : vocabulaire side_effect canonique (spec §9) + leases de session (NX-FU-01).
UPDATE tool_calls SET side_effect = 'fs' WHERE side_effect = 'file';
UPDATE tool_calls SET side_effect = 'shell' WHERE side_effect = 'command';
CREATE TABLE leases (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  owner TEXT NOT NULL,
  acquired_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);
"#;

/// Migration v4 : redaction rétroactive de `permission_rules.rule` (C7).
///
/// Les règles de permission votées « toujours » avant l'extension du
/// catalogue (famille `url-credentials`) peuvent contenir un secret dans
/// leur préfixe : la colonne était volontairement non redigée, hypothèse
/// reconnue invalide. La migration SQL ne change pas le schéma (no-op
/// documenté) ; la passe effective est Rust ([`crate::redact`]), exécutée
/// par `migrate()` juste après ce batch (`redact_permission_rules`), dans un
/// ordre cohérent avec la table `migrations` — la version y est enregistrée
/// avant la passe.
pub const MIGRATION_V4: &str = r#"
-- C7 : no-op de schéma — la redaction rétroactive des règles de permission
-- est exécutée en Rust (redact_permission_rules) après ce batch.
SELECT 1;
"#;

/// Migrations ordonnées (index 0 = version 1).
pub const MIGRATIONS: &[&str] = &[MIGRATION_V1, MIGRATION_V2, MIGRATION_V3, MIGRATION_V4];
