//! nexum-store — SQLite (WAL), migrations, facade async (M0).
//!
//! Source unique de l'état du harness (spec §6). Toutes les méthodes sont
//! async : les appels `rusqlite` (synchrones) s'exécutent exclusivement dans
//! `spawn_blocking`, jamais sur le chemin async (spec §1.4). La `Mutex`
//! n'est détenue qu'à l'intérieur de `spawn_blocking`, donc jamais au
//! travers d'un `await`.
//!
//! [`redact`] expose le filtre de redaction partagé (spec §10.3, règle 6) ;
//! [`CATALOG_VERSION`] et [`family_names`] rendent le catalogue traçable.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod redact;
mod schema;

pub use redact::{CATALOG_VERSION, family_names, redact};

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use tokio::sync::Mutex;

/// Erreurs du store.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Erreur SQLite.
    #[error("erreur sqlite : {0}")]
    Sql(#[from] rusqlite::Error),
    /// Erreur d'E/S (création du dossier de la base).
    #[error("erreur d'E/S : {0}")]
    Io(#[from] std::io::Error),
    /// Tâche bloquante interrompue.
    #[error("tâche du store interrompue : {0}")]
    Join(#[from] tokio::task::JoinError),
    /// Ressource introuvable.
    #[error("ressource introuvable : {0}")]
    NotFound(String),
    /// Requête refusée (le tool `sql` est en lecture seule, spec §10.2).
    #[error("requête refusée : {0}")]
    InvalidQuery(String),
}

/// Type de résultat du store.
pub type Result<T> = std::result::Result<T, Error>;

/// Horodatage Unix en millisecondes (colonnes `*_at`).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Convertit une valeur SQLite en JSON (pour le tool `sql`).
fn value_to_json(v: rusqlite::types::ValueRef<'_>) -> Result<serde_json::Value> {
    Ok(match v {
        rusqlite::types::ValueRef::Null => serde_json::Value::Null,
        rusqlite::types::ValueRef::Integer(i) => serde_json::Value::Number(i.into()),
        rusqlite::types::ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        rusqlite::types::ValueRef::Text(t) => {
            serde_json::Value::String(String::from_utf8_lossy(t).to_string())
        }
        rusqlite::types::ValueRef::Blob(b) => {
            serde_json::Value::String(format!("<blob {} octets>", b.len()))
        }
    })
}

/// Message stocké (vue de lecture du moteur).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    /// Identifiant du message.
    pub id: String,
    /// Séquence d'ordre dans la session.
    pub seq: i64,
    /// Rôle (`system`, `user`, `assistant`, `tool`).
    pub role: String,
    /// Contenu texte (les arguments/résultats d'outils y sont encodés).
    pub content: String,
    /// Modèle producteur (messages assistant).
    pub model: Option<String>,
}

/// Budget d'une session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetRow {
    /// Plafond de tours.
    pub max_turns: i64,
    /// Plafond de tokens (cumul tour + outils).
    pub max_tokens: i64,
    /// Plafond de durée (millisecondes).
    pub max_duration_ms: i64,
    /// Tours consommés.
    pub spent_turns: i64,
    /// Tokens consommés.
    pub spent_tokens: i64,
    /// Début de la fenêtre de budget (ms Unix).
    pub started_at: i64,
}

/// Appel d'outil stocké (vue de lecture pour le rejeu, NX-012).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRow {
    /// Identifiant stable de l'appel.
    pub id: String,
    /// Séquence d'ordre dans la session.
    pub seq: i64,
    /// Famille (`read`, `edit`, `execute`, ...).
    pub kind: String,
    /// Statut final (`completed`, `failed`, `denied`, `cancelled`).
    pub status: String,
    /// Arguments JSON.
    pub args: String,
    /// Résultat (redacté + tronqué).
    pub result: Option<String>,
}

/// Compteurs bruts de KPI (M5, spec §11 / `NX-075`) — alimente `nexum audit`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KpiCounts {
    /// Nombre total de tours.
    pub total_turns: u64,
    /// Tours `verified`.
    pub verified: u64,
    /// Tours `end_turn`.
    pub end_turn: u64,
    /// Tours `budget`.
    pub budget: u64,
    /// Tours `cancelled`.
    pub cancelled: u64,
    /// Tours `error`.
    pub error: u64,
    /// Tours en cours (`ended_at IS NULL`).
    pub in_progress: u64,
    /// Tokens consommés (somme `budgets.spent_tokens`).
    pub total_tokens: u64,
    /// Nombre de compactions.
    pub total_compactions: u64,
}

/// Membre du swarm (spec §7.4) : session ACP enfant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRow {
    /// Identifiant du membre.
    pub id: String,
    /// Nom unique (cible du board `@<nom>`).
    pub name: String,
    /// Rôle : `coordinator|worker|verifier|monitor`.
    pub role: String,
    /// Modèle propre (facultatif).
    pub model: Option<String>,
    /// État : `active|waiting|sleeping|killed|quota_paused`.
    pub status: String,
    /// Worktree (NULL = workspace partagé).
    pub worktree: Option<String>,
}

/// Post du board (spec §7.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardPostRow {
    /// Identifiant du post.
    pub id: String,
    /// Auteur (nom du membre).
    pub author: String,
    /// Cible : `@all` ou `@<membre>`.
    pub target: String,
    /// Type : `msg|brief|progress|question|notice`.
    pub kind: String,
    /// Contenu.
    pub body: String,
    /// Horodatage (ms).
    pub created_at: i64,
}

/// Lock de fichier (spec §7.4.1) : TTL 30 min.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLockRow {
    /// Chemin relatif verrouillé.
    pub path: String,
    /// Propriétaire (id du membre).
    pub owner: String,
    /// Session racine du swarm.
    pub session_id: String,
    /// Acquisition (ms).
    pub acquired_at: i64,
    /// Expiration (ms).
    pub expires_at: i64,
}

/// Worktree d'un membre (spec §7.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRow {
    /// Chemin du worktree.
    pub path: String,
    /// Membre qui y travaille (NULL = orphelin potentiel).
    pub member_id: Option<String>,
    /// État du membre (NULL si absent).
    pub member_status: Option<String>,
}

/// Tool-call encore ouvert (reprise, spec §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenToolCall {
    /// Identifiant de l'appel.
    pub id: String,
    /// Séquence.
    pub seq: i64,
    /// Famille.
    pub kind: String,
    /// Statut (`pending`, `in_progress`).
    pub status: String,
    /// Voie d'effet : `none|fs|shell|external`.
    pub side_effect: String,
}

/// Règle de permission persistée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRuleRow {
    /// Portée : `shell`, `fs:write`, `fs:edit`, ...
    pub scope: String,
    /// Motif JSON (ex. `{"command_prefix":"git "}`) ; `{}` = toute la portée.
    pub rule: String,
    /// Décision : `allow` ou `deny`.
    pub decision: String,
}

/// Mémoire sémantique de workspace (NX-042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRow {
    /// Clé stable (titre court de la mémoire).
    pub key: String,
    /// Contenu (injection en début de tour).
    pub content: String,
    /// Dernière utilisation (ordonnancement LRU).
    pub last_used_at: i64,
}

/// Compaction enregistrée (spec §6, table `compactions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionRow {
    /// Identifiant (`c-<seq>`).
    pub id: String,
    /// Séquence d'ordre dans la session.
    pub seq: i64,
    /// Déclencheur : `warn|auto|hard|manual`.
    pub trigger: String,
    /// Tokens d'entrée au moment de la compaction.
    pub input_tokens: i64,
    /// Résumé produit (snapshot structuré).
    pub summary: String,
    /// Nombre de messages de queue conservés.
    pub retained: i64,
}

/// Store : base SQLite en WAL, accès uniquement via la facade async.
///
/// Une seule connexion, un seul écrivain à la fois : c'est ce qui garantit
/// l'ordre total des écritures (`seq`, spec §6).
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Ouvre (ou crée) la base au chemin donné, active le WAL et applique les migrations.
    pub async fn open(path: impl AsRef<Path> + Send) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::open_sync(&path)).await?
    }

    /// Exécute `f` sur la connexion, dans une tâche bloquante.
    async fn with_conn<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.blocking_lock();
            f(&mut guard)
        })
        .await?
    }

    fn open_sync(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        configure(&conn)?;
        migrate(&mut conn)?;
        tracing::debug!(path = %path.display(), "store ouvert (WAL)");
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Crée une session.
    pub async fn create_session(&self, id: &str, cwd: &str, model: &str) -> Result<()> {
        let (id, cwd, model) = (id.to_owned(), cwd.to_owned(), model.to_owned());
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO sessions (id, cwd, model, config, created_at)
                 VALUES (?1, ?2, ?3, '{}', ?4)",
                params![id, cwd, model, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Indique si une session existe.
    pub async fn session_exists(&self, id: &str) -> Result<bool> {
        let id = id.to_owned();
        self.with_conn(move |conn| {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            Ok(n > 0)
        })
        .await
    }

    /// Démarre un tour sur une session.
    pub async fn begin_turn(&self, turn_id: &str, session_id: &str) -> Result<()> {
        let (turn_id, session_id) = (turn_id.to_owned(), session_id.to_owned());
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO turns (id, session_id, started_at) VALUES (?1, ?2, ?3)",
                params![turn_id, session_id, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Termine un tour avec sa raison d'arrêt.
    pub async fn end_turn(&self, turn_id: &str, stop_reason: &str) -> Result<()> {
        let (turn_id, stop_reason) = (turn_id.to_owned(), stop_reason.to_owned());
        self.with_conn(move |conn| {
            let n = conn.execute(
                "UPDATE turns SET ended_at = ?3, stop_reason = ?2 WHERE id = ?1",
                params![turn_id, stop_reason, now_ms()],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!("tour {turn_id}")));
            }
            Ok(())
        })
        .await
    }

    /// Raison d'arrêt d'un tour terminé (`None` s'il est encore en cours).
    pub async fn turn_stop_reason(&self, turn_id: &str) -> Result<Option<String>> {
        let turn_id = turn_id.to_owned();
        self.with_conn(move |conn| {
            let r: Option<String> = conn
                .query_row(
                    "SELECT stop_reason FROM turns WHERE id = ?1 AND ended_at IS NOT NULL",
                    params![turn_id],
                    |row| row.get(0),
                )
                .ok();
            Ok(r)
        })
        .await
    }

    /// Tours d'une session encore en cours (`ended_at` NULL).
    pub async fn in_progress_turns(&self, session_id: &str) -> Result<Vec<String>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM turns WHERE session_id = ?1 AND ended_at IS NULL ORDER BY started_at",
            )?;
            let ids = stmt
                .query_map(params![session_id], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(ids)
        })
        .await
    }

    /// Prochain `seq` de la session (messages, tool_calls, compactions —
    /// strictement croissant et unique). L'unique écrivain est le moteur
    /// (spec §6, NX-009) ; l'allocation est **atomique** (upsert +
    /// `RETURNING` dans la même opération), donc sûre en parallèle.
    pub async fn next_seq(&self, session_id: &str) -> Result<i64> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let seq: i64 = conn.query_row(
                "INSERT INTO seq_counters (session_id, next_seq)
                 SELECT ?1, COALESCE(
                    (SELECT MAX(m) FROM (
                        SELECT MAX(seq) AS m FROM messages WHERE session_id = ?1
                        UNION ALL
                        SELECT MAX(seq) AS m FROM tool_calls WHERE session_id = ?1
                        UNION ALL
                        SELECT MAX(seq) AS m FROM compactions WHERE session_id = ?1
                    )),
                    0
                 ) + 1
                 ON CONFLICT(session_id) DO UPDATE SET next_seq = next_seq + 1
                 RETURNING next_seq",
                params![session_id],
                |r| r.get(0),
            )?;
            Ok(seq)
        })
        .await
    }

    /// Ajoute un message (l'`id` est fourni par le moteur).
    #[expect(
        clippy::too_many_arguments,
        reason = "un paramètre par colonne de la table `messages`"
    )]
    pub async fn append_message(
        &self,
        id: &str,
        session_id: &str,
        turn_id: &str,
        seq: i64,
        role: &str,
        content: &str,
        model: Option<&str>,
    ) -> Result<()> {
        let (id, session_id, turn_id, role, content, model) = (
            id.to_owned(),
            session_id.to_owned(),
            turn_id.to_owned(),
            role.to_owned(),
            content.to_owned(),
            model.map(str::to_owned),
        );
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO messages (id, session_id, turn_id, seq, role, content, model, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![id, session_id, turn_id, seq, role, content, model, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Supprime les messages d'une session dont `seq` est inférieur ou égal à
    /// `up_to_seq` (compaction M3 : le préfixe résumé — dernier message inclus
    /// — est retiré du contexte ; la table `compactions` garde la trace).
    /// Renvoie le nombre de lignes supprimées.
    pub async fn delete_messages_up_to(&self, session_id: &str, up_to_seq: i64) -> Result<usize> {
        let (session_id, up_to_seq) = (session_id.to_owned(), up_to_seq);
        self.with_conn(move |conn| {
            let n = conn.execute(
                "DELETE FROM messages WHERE session_id = ?1 AND seq <= ?2",
                params![session_id, up_to_seq],
            )?;
            Ok(n)
        })
        .await
    }

    /// Historique d'une session, en ordre `seq` croissant.
    pub async fn load_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, seq, role, content, model FROM messages
                 WHERE session_id = ?1 ORDER BY seq",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(StoredMessage {
                        id: r.get(0)?,
                        seq: r.get(1)?,
                        role: r.get(2)?,
                        content: r.get(3)?,
                        model: r.get(4)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Enregistre un appel d'outil (statut initial, avant exécution).
    #[expect(
        clippy::too_many_arguments,
        reason = "un paramètre par colonne de la table `tool_calls`"
    )]
    pub async fn record_tool_call(
        &self,
        id: &str,
        session_id: &str,
        turn_id: &str,
        seq: i64,
        kind: &str,
        status: &str,
        args: &str,
        side_effect: &str,
    ) -> Result<()> {
        let (id, session_id, turn_id, kind, status, args, side_effect) = (
            id.to_owned(),
            session_id.to_owned(),
            turn_id.to_owned(),
            kind.to_owned(),
            status.to_owned(),
            args.to_owned(),
            side_effect.to_owned(),
        );
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO tool_calls (id, session_id, turn_id, seq, kind, status, args, side_effect, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![id, session_id, turn_id, seq, kind, status, args, side_effect, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Statut final d'un appel d'outil (NX-010 : toujours un statut final).
    pub async fn finish_tool_call(
        &self,
        id: &str,
        status: &str,
        result: Option<&str>,
    ) -> Result<()> {
        let (id, status, result) = (id.to_owned(), status.to_owned(), result.map(str::to_owned));
        self.with_conn(move |conn| {
            let n = conn.execute(
                "UPDATE tool_calls SET status = ?2, result = ?3 WHERE id = ?1",
                params![id, status, result],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!("tool_call {id}")));
            }
            Ok(())
        })
        .await
    }

    /// Appels d'outils d'une session, en ordre `seq` croissant (rejeu, NX-012).
    pub async fn load_tool_calls(&self, session_id: &str) -> Result<Vec<ToolCallRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, seq, kind, status, args, result FROM tool_calls
                 WHERE session_id = ?1 ORDER BY seq",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(ToolCallRow {
                        id: r.get(0)?,
                        seq: r.get(1)?,
                        kind: r.get(2)?,
                        status: r.get(3)?,
                        args: r.get(4)?,
                        result: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Budget d'une session (règle 7 : les valeurs canoniques vivent dans
    /// `nexum-compact` ; ici, seulement le stockage et la comptabilité).
    pub async fn save_budget(
        &self,
        session_id: &str,
        max_turns: i64,
        max_tokens: i64,
        max_duration_ms: i64,
    ) -> Result<()> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO budgets (session_id, max_turns, max_tokens, max_duration_ms, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(session_id) DO UPDATE SET
                   max_turns = excluded.max_turns,
                   max_tokens = excluded.max_tokens,
                   max_duration_ms = excluded.max_duration_ms",
                params![session_id, max_turns, max_tokens, max_duration_ms, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Budget courant (plafonds + dépenses).
    pub async fn load_budget(&self, session_id: &str) -> Result<Option<BudgetRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let r: Option<BudgetRow> = conn
                .query_row(
                    "SELECT max_turns, max_tokens, max_duration_ms, spent_turns, spent_tokens, started_at
                     FROM budgets WHERE session_id = ?1",
                    params![session_id],
                    |r| {
                        Ok(BudgetRow {
                            max_turns: r.get(0)?,
                            max_tokens: r.get(1)?,
                            max_duration_ms: r.get(2)?,
                            spent_turns: r.get(3)?,
                            spent_tokens: r.get(4)?,
                            started_at: r.get(5)?,
                        })
                    },
                )
                .ok();
            Ok(r)
        })
        .await
    }

    /// Incrémente la dépense de budget (tours et tokens cumulés).
    pub async fn bump_budget(&self, session_id: &str, turns: i64, tokens: i64) -> Result<()> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            conn.execute(
                "UPDATE budgets SET spent_turns = spent_turns + ?2, spent_tokens = spent_tokens + ?3
                 WHERE session_id = ?1",
                params![session_id, turns, tokens],
            )?;
            Ok(())
        })
        .await
    }

    /// Règles de permission d'une session (+ règles globales, `session_id` NULL).
    pub async fn permission_rules(&self, session_id: &str) -> Result<Vec<PermissionRuleRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT scope, rule, decision FROM permission_rules
                 WHERE session_id = ?1 OR session_id IS NULL",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(PermissionRuleRow {
                        scope: r.get(0)?,
                        rule: r.get(1)?,
                        decision: r.get(2)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Ajoute une règle de permission (survit au redémarrage, NX-032).
    pub async fn add_permission_rule(
        &self,
        id: &str,
        session_id: Option<&str>,
        scope: &str,
        rule: &str,
        decision: &str,
    ) -> Result<()> {
        let (id, session_id, scope, rule, decision) = (
            id.to_owned(),
            session_id.map(str::to_owned),
            scope.to_owned(),
            rule.to_owned(),
            decision.to_owned(),
        );
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO permission_rules (id, session_id, scope, rule, decision, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, session_id, scope, rule, decision, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Écrit (ou met à jour) une mémoire de workspace ; la rétention LRU est
    /// appliquée dans la même opération : au-delà de `max_memories`, les plus
    /// anciennes (par `last_used_at`) sont évincées (NX-042, Q6 : N max + LRU).
    /// Renvoie le nombre d'évictions.
    pub async fn remember_lru(&self, key: &str, content: &str, max_memories: i64) -> Result<usize> {
        let (key, content) = (key.to_owned(), content.to_owned());
        self.with_conn(move |conn| {
            let now = now_ms();
            // `last_used_at` strictement croissant (max(now, precedent+1)) :
            // l'ordre LRU est déterministe même pour des écritures dans la
            // même milliseconde (pas de flou de cadence d'horloge).
            conn.execute(
                "INSERT INTO memories (key, content, created_at, last_used_at)
                 SELECT ?1, ?2, ?3, MAX(?3, COALESCE((SELECT MAX(last_used_at) FROM memories), 0) + 1)
                 ON CONFLICT(key) DO UPDATE SET
                   content = ?2,
                   last_used_at = MAX(?3, COALESCE(memories.last_used_at, 0) + 1)",
                params![key, content, now],
            )?;
            let evicted = conn.execute(
                "DELETE FROM memories WHERE key NOT IN (
                     SELECT key FROM memories ORDER BY last_used_at DESC, key LIMIT ?1
                 )",
                params![max_memories],
            )?;
            Ok(evicted)
        })
        .await
    }

    /// Mémoires du workspace, les plus récentes d'abord (injection en début
    /// de tour, NX-042).
    pub async fn load_memories(&self) -> Result<Vec<MemoryRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT key, content, last_used_at FROM memories ORDER BY last_used_at DESC, key",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(MemoryRow {
                        key: r.get(0)?,
                        content: r.get(1)?,
                        last_used_at: r.get(2)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Enregistre une compaction (le `seq` est la frontière de rétention).
    pub async fn record_compaction(
        &self,
        session_id: &str,
        seq: i64,
        trigger: &str,
        input_tokens: i64,
        summary: &str,
        retained: i64,
    ) -> Result<()> {
        let (session_id, trigger, summary) = (
            session_id.to_owned(),
            trigger.to_owned(),
            summary.to_owned(),
        );
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO compactions (id, session_id, seq, trigger, input_tokens, summary, retained, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    format!("c-{seq}"),
                    session_id,
                    seq,
                    trigger,
                    input_tokens,
                    summary,
                    retained,
                    now_ms()
                ],
            )?;
            Ok(())
        })
        .await
    }

    /// Dernière compaction de la session (la plus grande `seq`).
    pub async fn load_latest_compaction(&self, session_id: &str) -> Result<Option<CompactionRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let row = match conn.query_row(
                "SELECT id, seq, trigger, input_tokens, summary, retained FROM compactions
                 WHERE session_id = ?1 ORDER BY seq DESC LIMIT 1",
                params![session_id],
                |r| {
                    Ok(CompactionRow {
                        id: r.get(0)?,
                        seq: r.get(1)?,
                        trigger: r.get(2)?,
                        input_tokens: r.get(3)?,
                        summary: r.get(4)?,
                        retained: r.get(5)?,
                    })
                },
            ) {
                Ok(row) => Some(row),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(e) => return Err(e.into()),
            };
            Ok(row)
        })
        .await
    }

    /// Historique des compactions d'une session, en ordre `seq` croissant.
    pub async fn load_compactions(&self, session_id: &str) -> Result<Vec<CompactionRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, seq, trigger, input_tokens, summary, retained FROM compactions
                 WHERE session_id = ?1 ORDER BY seq",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(CompactionRow {
                        id: r.get(0)?,
                        seq: r.get(1)?,
                        trigger: r.get(2)?,
                        input_tokens: r.get(3)?,
                        summary: r.get(4)?,
                        retained: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Compteur d'échecs consécutifs de compaction (breakers NX-049) :
    /// l'état persiste et **survit au crash**.
    pub async fn compaction_failures(&self, session_id: &str) -> Result<u32> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let n: Option<i64> = match conn.query_row(
                "SELECT consecutive_failures FROM compaction_state WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            ) {
                Ok(n) => Some(n),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(e) => return Err(e.into()),
            };
            Ok(n.unwrap_or(0) as u32)
        })
        .await
    }

    /// Met à jour le compteur d'échecs consécutifs (breakers NX-049).
    pub async fn set_compaction_failures(
        &self,
        session_id: &str,
        failures: u32,
        last_failure_at: Option<i64>,
    ) -> Result<()> {
        let (session_id, last_failure_at) = (session_id.to_owned(), last_failure_at);
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO compaction_state (session_id, consecutive_failures, last_failure_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                   consecutive_failures = ?2,
                   last_failure_at = COALESCE(?3, last_failure_at)",
                params![session_id, failures as i64, last_failure_at],
            )?;
            Ok(())
        })
        .await
    }

    /// Exécute une requête de **lecture** (SELECT / WITH) sur la base de session
    /// et retourne les lignes en JSON (tableau d'objets colonnes→valeurs).
    ///
    /// Les écritures des tables d'état passent par l'API interne, jamais par ce
    /// chemin (spec §10.2). Toute autre instruction est refusée.
    pub async fn query(&self, sql: &str) -> Result<serde_json::Value> {
        let sql = sql.to_owned();
        self.with_conn(move |conn| {
            let trimmed = sql.trim();
            let head = trimmed
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(head.as_str(), "select" | "with") {
                return Err(Error::InvalidQuery(
                    "seules les requêtes de lecture (SELECT / WITH) sont autorisées".to_owned(),
                ));
            }
            let mut stmt = conn.prepare(trimmed)?;
            let columns: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
            let mut rows = Vec::new();
            let mut iter = stmt.query([])?;
            while let Some(row) = iter.next()? {
                let mut obj = serde_json::Map::new();
                for (i, name) in columns.iter().enumerate() {
                    let v = value_to_json(row.get_ref(i)?)?;
                    obj.insert(name.clone(), v);
                }
                rows.push(serde_json::Value::Object(obj));
            }
            Ok(serde_json::Value::Array(rows))
        })
        .await
    }

    /// Compteurs bruts de KPI (M5, spec §11 / `NX-075`) : tours par
    /// `stop_reason`, tokens (budgets), compactions.
    pub async fn kpi_counts(&self) -> Result<KpiCounts> {
        self.with_conn(|conn| {
            let count = |q: &str| -> Result<i64> { Ok(conn.query_row(q, [], |r| r.get(0))?) };
            let by_reason = |reason: &str| -> Result<i64> {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM turns WHERE stop_reason = ?1",
                    params![reason],
                    |r| r.get(0),
                )?)
            };
            Ok(KpiCounts {
                total_turns: count("SELECT COUNT(*) FROM turns")? as u64,
                verified: by_reason("verified")? as u64,
                end_turn: by_reason("end_turn")? as u64,
                budget: by_reason("budget")? as u64,
                cancelled: by_reason("cancelled")? as u64,
                error: by_reason("error")? as u64,
                in_progress: count("SELECT COUNT(*) FROM turns WHERE ended_at IS NULL")? as u64,
                total_tokens: conn
                    .query_row(
                        "SELECT COALESCE(SUM(spent_tokens),0) FROM budgets",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0) as u64,
                total_compactions: count("SELECT COUNT(*) FROM compactions")? as u64,
            })
        })
        .await
    }

    // ------------------------------------------------------------------
    // Swarm (M4, spec §7.4) — membres, board, locks, worktrees
    // ------------------------------------------------------------------

    /// Crée un membre du swarm (session ACP enfant), état initial `active`.
    pub async fn create_member(
        &self,
        session_id: &str,
        id: &str,
        name: &str,
        role: &str,
        model: Option<&str>,
    ) -> Result<()> {
        let (session_id, id, name, role, model) = (
            session_id.to_owned(),
            id.to_owned(),
            name.to_owned(),
            role.to_owned(),
            model.map(str::to_owned),
        );
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO members (id, session_id, name, role, model, status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'active', ?6)",
                params![id, session_id, name, role, model, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Transition d'état d'un membre ; retourne l'ancien état (pour la loggée).
    pub async fn set_member_status(
        &self,
        session_id: &str,
        member_id: &str,
        status: &str,
    ) -> Result<Option<String>> {
        let (session_id, member_id, status) = (
            session_id.to_owned(),
            member_id.to_owned(),
            status.to_owned(),
        );
        self.with_conn(move |conn| {
            let old: Option<String> = conn
                .query_row(
                    "SELECT status FROM members WHERE id = ?1 AND session_id = ?2",
                    params![member_id, session_id],
                    |r| r.get(0),
                )
                .ok();
            let n = conn.execute(
                "UPDATE members SET status = ?3 WHERE id = ?1 AND session_id = ?2",
                params![member_id, session_id, status],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!("membre {member_id}")));
            }
            Ok(old)
        })
        .await
    }

    /// Tue un membre : état `killed` **et** libération de ses locks (spec §9).
    /// Retourne le nombre de locks libérés.
    pub async fn kill_member(&self, session_id: &str, member_id: &str) -> Result<u64> {
        let (session_id, member_id) = (session_id.to_owned(), member_id.to_owned());
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            let n = tx.execute(
                "UPDATE members SET status = 'killed' WHERE id = ?1 AND session_id = ?2",
                params![member_id, session_id],
            )?;
            if n == 0 {
                return Err(Error::NotFound(format!("membre {member_id}")));
            }
            let released = tx.execute(
                "DELETE FROM file_locks WHERE owner = ?1",
                params![member_id],
            )?;
            tx.commit()?;
            Ok(released as u64)
        })
        .await
    }

    /// Liste les membres d'une session (ordre de création).
    pub async fn list_members(&self, session_id: &str) -> Result<Vec<MemberRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, role, model, status, worktree FROM members
                 WHERE session_id = ?1 ORDER BY created_at, id",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                Ok(MemberRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    role: r.get(2)?,
                    model: r.get(3)?,
                    status: r.get(4)?,
                    worktree: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Nombre de membres d'une session (gate « 8 membres »).
    pub async fn count_members(&self, session_id: &str) -> Result<i64> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let n: i64 = conn.query_row(
                "SELECT COUNT(*) FROM members WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )?;
            Ok(n)
        })
        .await
    }

    /// Poste un message sur le board (source unique de coordination).
    pub async fn post_board(
        &self,
        session_id: &str,
        id: &str,
        author: &str,
        target: &str,
        kind: &str,
        body: &str,
    ) -> Result<()> {
        let (session_id, id, author, target, kind, body) = (
            session_id.to_owned(),
            id.to_owned(),
            author.to_owned(),
            target.to_owned(),
            kind.to_owned(),
            body.to_owned(),
        );
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO board_posts (id, session_id, author, target, kind, body, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![id, session_id, author, target, kind, body, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Posts visibles par `target` (`@all` ou `@<target>`) postés après `since_ms`.
    /// Le target est passé avec son `@` (ex. `@alice`).
    pub async fn board_posts_for(
        &self,
        session_id: &str,
        target: &str,
        since_ms: i64,
    ) -> Result<Vec<BoardPostRow>> {
        let (session_id, target, at) = (session_id.to_owned(), target.to_owned(), since_ms);
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, author, target, kind, body, created_at FROM board_posts
                 WHERE session_id = ?1 AND (target = '@all' OR target = ?2) AND created_at > ?3
                 ORDER BY created_at, id",
            )?;
            let rows = stmt.query_map(params![session_id, target, at], |r| {
                Ok(BoardPostRow {
                    id: r.get(0)?,
                    author: r.get(1)?,
                    target: r.get(2)?,
                    kind: r.get(3)?,
                    body: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Tout le board d'une session (ordre chronologique).
    pub async fn list_board(&self, session_id: &str) -> Result<Vec<BoardPostRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, author, target, kind, body, created_at FROM board_posts
                 WHERE session_id = ?1 ORDER BY created_at, id",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                Ok(BoardPostRow {
                    id: r.get(0)?,
                    author: r.get(1)?,
                    target: r.get(2)?,
                    kind: r.get(3)?,
                    body: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Acquiert un lock de fichier (atomique, TTL).
    /// `Ok(true)` = acquis ; `Ok(false)` = conflit d'ownership (à mapper `-32903`).
    pub async fn acquire_lock(
        &self,
        session_id: &str,
        path: &str,
        owner: &str,
        ttl_ms: i64,
    ) -> Result<bool> {
        let (session_id, path, owner, ttl) = (
            session_id.to_owned(),
            path.to_owned(),
            owner.to_owned(),
            ttl_ms,
        );
        self.with_conn(move |conn| {
            let now = now_ms();
            let expires = now + ttl;
            let existing: Option<(String, i64)> = conn
                .query_row(
                    "SELECT owner, expires_at FROM file_locks WHERE path = ?1",
                    params![path],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            if let Some((o, exp)) = existing
                && exp >= now
                && o != owner
            {
                // Un autre propriétaire tient encore un lock valide → conflit.
                return Ok(false);
            }
            conn.execute(
                "INSERT INTO file_locks (path, owner, session_id, acquired_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(path) DO UPDATE SET
                   owner = ?2, session_id = ?3, acquired_at = ?4, expires_at = ?5",
                params![path, owner, session_id, now, expires],
            )?;
            Ok(true)
        })
        .await
    }

    /// Libère un lock (uniquement si le propriétaire est l'appelant).
    pub async fn release_lock(&self, path: &str, owner: &str) -> Result<bool> {
        let (path, owner) = (path.to_owned(), owner.to_owned());
        self.with_conn(move |conn| {
            let n = conn.execute(
                "DELETE FROM file_locks WHERE path = ?1 AND owner = ?2",
                params![path, owner],
            )?;
            Ok(n > 0)
        })
        .await
    }

    /// Libère les locks périmés (`expires_at < now`) ; retourne le nombre.
    pub async fn release_expired_locks(&self) -> Result<u64> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "DELETE FROM file_locks WHERE expires_at < ?1",
                params![now_ms()],
            )?;
            Ok(n as u64)
        })
        .await
    }

    /// Locks détenus par un propriétaire (kill / doctor).
    pub async fn locks_for_owner(&self, owner: &str) -> Result<Vec<FileLockRow>> {
        let owner = owner.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT path, owner, session_id, acquired_at, expires_at FROM file_locks
                 WHERE owner = ?1 ORDER BY path",
            )?;
            let rows = stmt.query_map(params![owner], |r| {
                Ok(FileLockRow {
                    path: r.get(0)?,
                    owner: r.get(1)?,
                    session_id: r.get(2)?,
                    acquired_at: r.get(3)?,
                    expires_at: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Tous les locks d'une session (doctor : détection des périmés).
    pub async fn list_locks(&self, session_id: &str) -> Result<Vec<FileLockRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT path, owner, session_id, acquired_at, expires_at FROM file_locks
                 WHERE session_id = ?1 ORDER BY path",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                Ok(FileLockRow {
                    path: r.get(0)?,
                    owner: r.get(1)?,
                    session_id: r.get(2)?,
                    acquired_at: r.get(3)?,
                    expires_at: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Enregistre un worktree pour un membre.
    pub async fn create_worktree(
        &self,
        session_id: &str,
        path: &str,
        member_id: Option<&str>,
    ) -> Result<()> {
        let (session_id, path, member_id) = (
            session_id.to_owned(),
            path.to_owned(),
            member_id.map(str::to_owned),
        );
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO worktrees (path, session_id, member_id, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![path, session_id, member_id, now_ms()],
            )?;
            Ok(())
        })
        .await
    }

    /// Worktrees d'une session avec l'état du membre qui y travaille.
    pub async fn list_worktrees(&self, session_id: &str) -> Result<Vec<WorktreeRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT w.path, w.member_id, m.status FROM worktrees w
                 LEFT JOIN members m ON m.id = w.member_id
                 WHERE w.session_id = ?1 ORDER BY w.created_at",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                Ok(WorktreeRow {
                    path: r.get(0)?,
                    member_id: r.get(1)?,
                    member_status: r.get(2)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Reprise (M4, spec §9)
    // ------------------------------------------------------------------

    /// Au démarrage : ferme tous les tours en cours (`ended_at` NULL) en `cancelled`.
    /// Retourne le nombre de tours fermés.
    pub async fn close_open_turns(&self) -> Result<u64> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE turns SET ended_at = ?1, stop_reason = 'cancelled' WHERE ended_at IS NULL",
                params![now_ms()],
            )?;
            Ok(n as u64)
        })
        .await
    }

    /// Au rejeu : marque `failed` les tool-calls non idempotents restés
    /// `pending`/`in_progress` (« état incertain ») — jamais ré-exécutés.
    /// Retourne le nombre de tool-calls fermés.
    pub async fn mark_indecisive_tool_calls_failed(&self) -> Result<u64> {
        self.with_conn(|conn| {
            let n = conn.execute(
                "UPDATE tool_calls
                 SET status = 'failed', result = 'état incertain (lancé, résultat inconnu)'
                 WHERE side_effect IN ('shell', 'external')
                   AND status IN ('pending', 'in_progress')",
                [],
            )?;
            Ok(n as u64)
        })
        .await
    }

    /// Tool-calls d'une session encore ouverts (`pending`/`in_progress`).
    pub async fn open_tool_calls(&self, session_id: &str) -> Result<Vec<OpenToolCall>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, seq, kind, status, side_effect FROM tool_calls
                 WHERE session_id = ?1 AND status IN ('pending', 'in_progress')
                 ORDER BY seq",
            )?;
            let rows = stmt.query_map(params![session_id], |r| {
                Ok(OpenToolCall {
                    id: r.get(0)?,
                    seq: r.get(1)?,
                    kind: r.get(2)?,
                    status: r.get(3)?,
                    side_effect: r.get(4)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Séquences de messages d'une session (doctor : incohérences de `seq`).
    pub async fn message_seqs(&self, session_id: &str) -> Result<Vec<i64>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt =
                conn.prepare("SELECT seq FROM messages WHERE session_id = ?1 ORDER BY seq")?;
            let rows = stmt.query_map(params![session_id], |r| r.get(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Nombre de migrations appliquées.
    pub async fn applied_migrations(&self) -> Result<u32> {
        self.with_conn(|conn| {
            let v: i64 = conn.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM migrations",
                [],
                |r| r.get(0),
            )?;
            Ok(v as u32)
        })
        .await
    }
}

fn configure(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS migrations (
            version INTEGER PRIMARY KEY,
            applied_at INTEGER NOT NULL
        )",
        [],
    )?;
    let applied: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM migrations",
        [],
        |r| r.get(0),
    )?;
    for (idx, sql) in schema::MIGRATIONS.iter().enumerate() {
        let version = (idx + 1) as i64;
        if version > applied {
            let tx = conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO migrations (version, applied_at) VALUES (?1, ?2)",
                params![version, now_ms()],
            )?;
            tx.commit()?;
            tracing::debug!(version, "migration appliquée");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Store, now_ms};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_path() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nexum-store-test-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[tokio::test]
    async fn open_creates_schema_from_zero() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        assert_eq!(store.applied_migrations().await.unwrap(), 2);

        // Vérification directe de l'état du fichier (test, hors chemin applicatif).
        let check = rusqlite::Connection::open(&path).unwrap();
        let tables: i64 = check
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 16);
        drop(check);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn open_uses_wal_and_is_idempotent() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        drop(store);

        // Réouverture : les migrations ne se rejouent pas.
        let store = Store::open(&path).await.unwrap();
        assert_eq!(store.applied_migrations().await.unwrap(), 2);

        let check = rusqlite::Connection::open(&path).unwrap();
        let mode: String = check
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        drop(check);
        let _ = std::fs::remove_file(&path);
    }

    async fn run_session(store: &Store, prefix: &str) {
        let sid = format!("{prefix}-s1");
        store.create_session(&sid, "/tmp", "mock").await.unwrap();
        for i in 0..5 {
            let tid = format!("{prefix}-t{i}");
            store.begin_turn(&tid, &sid).await.unwrap();
            store.end_turn(&tid, "end_turn").await.unwrap();
        }
    }

    #[tokio::test]
    async fn two_sessions_concurrent_no_corruption() {
        let store = Store::open(temp_path()).await.unwrap();
        tokio::join!(run_session(&store, "a"), run_session(&store, "b"));
        let (sa, sb) = ("a-s1".to_string(), "b-s1".to_string());

        assert!(store.session_exists(&sa).await.unwrap());
        assert!(store.session_exists(&sb).await.unwrap());
        assert!(store.in_progress_turns(&sa).await.unwrap().is_empty());
        assert!(store.in_progress_turns(&sb).await.unwrap().is_empty());
        assert_eq!(
            store.turn_stop_reason("a-t4").await.unwrap().as_deref(),
            Some("end_turn")
        );
        assert_eq!(
            store.turn_stop_reason("b-t0").await.unwrap().as_deref(),
            Some("end_turn")
        );
    }

    #[tokio::test]
    async fn no_turn_ends_without_stop_reason() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        assert_eq!(
            store.in_progress_turns("s").await.unwrap(),
            vec!["t1".to_string()]
        );
        store.end_turn("t1", "budget").await.unwrap();
        assert!(store.in_progress_turns("s").await.unwrap().is_empty());
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("budget")
        );
    }

    /// NX-009 : `seq` strictement croissant et unique sur `messages` ET
    /// `tool_calls` confondus (même en alternance des deux).
    #[tokio::test]
    async fn next_seq_unique_across_messages_and_tool_calls() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        let mut seen: Vec<i64> = Vec::new();
        for i in 0..10 {
            // Alterne message puis tool_call pour forcer les collisions.
            let sm = store.next_seq("s").await.unwrap();
            store
                .append_message(
                    &format!("m-{sm}"),
                    "s",
                    "t1",
                    sm,
                    "user",
                    &format!("m{i}"),
                    None,
                )
                .await
                .unwrap();
            let st = store.next_seq("s").await.unwrap();
            store
                .record_tool_call(
                    &format!("tc-{st}"),
                    "s",
                    "t1",
                    st,
                    "read",
                    "pending",
                    "{}",
                    "none",
                )
                .await
                .unwrap();
            seen.push(sm);
            seen.push(st);
        }

        let mut sorted = seen.clone();
        sorted.sort_unstable();
        assert_eq!(seen, sorted, "seq non croissants dans l'ordre d'émission");
        assert_eq!(
            sorted.windows(2).filter(|w| w[0] == w[1]).count(),
            0,
            "doublons de seq : {seen:?}"
        );
        assert_eq!(seen.first().copied(), Some(1), "départ à 1");
        let _ = std::fs::remove_file(&path);
    }

    /// NX-042 (Q6) : N max mémoires avec remplacement LRU — au-delà du N, la
    /// plus ancienne (par `last_used_at`) est évincée.
    #[tokio::test]
    async fn memories_lru_evicts_oldest_beyond_max() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        // max = 2. On écrit a, b, puis c : a (la plus ancienne) doit partir.
        // `last_used_at` est strictement croissant, l'ordre LRU est déterministe.
        assert_eq!(store.remember_lru("a", "A", 2).await.unwrap(), 0);
        assert_eq!(store.remember_lru("b", "B", 2).await.unwrap(), 0);
        assert_eq!(store.remember_lru("c", "C", 2).await.unwrap(), 1);

        let mems = store.load_memories().await.unwrap();
        let keys: Vec<&str> = mems.iter().map(|m| m.key.as_str()).collect();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&"b"));
        assert!(keys.contains(&"c"));
        assert!(!keys.contains(&"a"), "a doit être évincée : {keys:?}");
        let _ = std::fs::remove_file(&path);
    }

    /// NX-042 : réécrire une clé existante la rafraîchit (LRU) sans dupliquer.
    #[tokio::test]
    async fn remember_updates_existing_key() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.remember_lru("k", "v1", 10).await.unwrap();
        store.remember_lru("k", "v2", 10).await.unwrap();
        let mems = store.load_memories().await.unwrap();
        assert_eq!(mems.len(), 1);
        assert_eq!(mems[0].content, "v2");
        let _ = std::fs::remove_file(&path);
    }

    /// NX-049 : l'état du breaker persiste (survit au crash / réouverture).
    #[tokio::test]
    async fn compaction_failures_persist() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        assert_eq!(store.compaction_failures("s").await.unwrap(), 0);

        store
            .set_compaction_failures("s", 3, Some(now_ms()))
            .await
            .unwrap();
        assert_eq!(store.compaction_failures("s").await.unwrap(), 3);

        // Réouverture : le compteur survit.
        drop(store);
        let store = Store::open(&path).await.unwrap();
        assert_eq!(store.compaction_failures("s").await.unwrap(), 3);
        let _ = std::fs::remove_file(&path);
    }

    /// Compaction : enregistrement puis lecture de la dernière (la plus haute
    /// `seq`).
    #[tokio::test]
    async fn record_and_load_compactions() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store
            .record_compaction("s", 1, "auto", 1000, "résumé un", 5)
            .await
            .unwrap();
        store
            .record_compaction("s", 2, "hard", 2000, "résumé deux", 3)
            .await
            .unwrap();

        let latest = store.load_latest_compaction("s").await.unwrap().unwrap();
        assert_eq!(latest.seq, 2);
        assert_eq!(latest.trigger, "hard");
        assert_eq!(latest.summary, "résumé deux");

        let all = store.load_compactions("s").await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].seq, 1);
        let _ = std::fs::remove_file(&path);
    }
}
