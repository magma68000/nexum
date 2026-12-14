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

pub use redact::{CATALOG_VERSION, contains_secret, family_names, redact};

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, TransactionBehavior, params};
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
    /// Tour déjà clos (`ended_at` non NULL) : double fermeture, typiquement
    /// après une reprise (NX-FU-01).
    #[error("tour déjà clos : {0}")]
    TurnAlreadyClosed(String),
    /// Tool-call déjà clos (statut final écrit) : double fermeture,
    /// typiquement après une reprise (NX-FU-01).
    #[error("tool-call déjà clos : {0}")]
    ToolCallAlreadyClosed(String),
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

/// Identité du processus : `{pid}-{16hex}` (nanos + compteur statique + pid,
/// pattern `uuid_like()`), stable pour la vie du processus (OnceLock).
#[must_use]
pub fn process_owner() -> String {
    static OWNER: OnceLock<String> = OnceLock::new();
    OWNER
        .get_or_init(|| {
            use std::hash::{Hash, Hasher};
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
                .hash(&mut hasher);
            COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
            std::process::id().hash(&mut hasher);
            let h = hasher.finish();
            format!("{}-{h:016x}", std::process::id())
        })
        .clone()
}

/// Durée de vie d'un lease par défaut (60 s) ; renouvellement recommandé à
/// 10 s ([`LEASE_HEARTBEAT_MS`]).
pub const LEASE_TTL_MS: u64 = 60_000;

/// Période de renouvellement recommandée des leases.
pub const LEASE_HEARTBEAT_MS: u64 = 10_000;

/// Plancher du TTL de lease (100 ms) — anti-rotation folle.
const LEASE_TTL_MIN_MS: u64 = 100;
/// Plafond du TTL de lease (1 h).
const LEASE_TTL_MAX_MS: u64 = 3_600_000;

/// Clamp du TTL de lease dans [`LEASE_TTL_MIN_MS`]…[`LEASE_TTL_MAX_MS`]
/// (fonction pure — testée directement, l'env est partagé par le processus).
#[must_use]
fn clamp_ttl(ttl_ms: u64) -> u64 {
    ttl_ms.clamp(LEASE_TTL_MIN_MS, LEASE_TTL_MAX_MS)
}

/// TTL effectif : override test/opérationnel `NEXUM_LEASE_TTL_MS` (u64)
/// borné par [`clamp_ttl`] (100 ms…1 h), sinon [`LEASE_TTL_MS`]. Une valeur
/// invalide (non numérique, négative) retombe sur le défaut.
#[must_use]
pub fn lease_ttl_ms() -> u64 {
    std::env::var("NEXUM_LEASE_TTL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(clamp_ttl)
        .unwrap_or(LEASE_TTL_MS)
}

/// Issue d'une acquisition de lease de session (NX-FU-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseAcquisition {
    /// Lease acquis (ou réacquis par son propriétaire).
    Acquired,
    /// Un autre owner tient encore un lease valide.
    HeldByOther,
}

/// Compteur de la reprise d'orphelins (NX-FU-01).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrphanRecovery {
    /// Sessions reprises (lease acquis + actifs fermés).
    pub sessions: usize,
    /// Tours ouverts fermés en `cancelled`.
    pub turns_closed: usize,
    /// Tool-calls ouverts marqués `failed`.
    pub tool_calls_failed: usize,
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

/// Allocation du prochain `seq` d'une session : upsert + `RETURNING` dans la
/// même opération (atomique, NX-009). Source unique de l'instruction —
/// utilisée par [`Store::next_seq`] (facade async) et par la repair de
/// l'historique dans la transaction de reprise (C2).
const NEXT_SEQ_SQL: &str = "INSERT INTO seq_counters (session_id, next_seq)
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
 RETURNING next_seq";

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

    /// Répertoire de travail stocké de la session (réhydratation
    /// `session/load`, NX-FU-01) : le store fait foi.
    pub async fn session_cwd(&self, session_id: &str) -> Result<String> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let r: Option<String> = conn
                .query_row(
                    "SELECT cwd FROM sessions WHERE id = ?1",
                    params![session_id],
                    |row| row.get(0),
                )
                .ok();
            r.ok_or_else(|| Error::NotFound(format!("session {session_id}")))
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
    ///
    /// Conditionnel (`ended_at IS NULL`) : un tour déjà clos (reprise,
    /// NX-FU-01) ne peut pas être re-fermé — [`Error::TurnAlreadyClosed`]
    /// distingue « déjà clos » de « inexistant ».
    pub async fn end_turn(&self, turn_id: &str, stop_reason: &str) -> Result<()> {
        let (turn_id, stop_reason) = (turn_id.to_owned(), stop_reason.to_owned());
        self.with_conn(move |conn| {
            let n = conn.execute(
                "UPDATE turns SET ended_at = ?3, stop_reason = ?2
                 WHERE id = ?1 AND ended_at IS NULL",
                params![turn_id, stop_reason, now_ms()],
            )?;
            if n == 0 {
                let closed: i64 = conn
                    .query_row(
                        "SELECT 1 FROM turns WHERE id = ?1 AND ended_at IS NOT NULL",
                        params![turn_id],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok()
                    .unwrap_or(0);
                if closed == 1 {
                    return Err(Error::TurnAlreadyClosed(turn_id));
                }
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
            let seq: i64 = conn.query_row(NEXT_SEQ_SQL, params![session_id], |r| r.get(0))?;
            Ok(seq)
        })
        .await
    }

    /// Ajoute un message (l'`id` est fourni par le moteur).
    ///
    /// Contenu redigé à la frontière (P0-G) — idempotent avec la redaction
    /// déjà faite côté moteur.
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
            redact(content),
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
    ///
    /// Arguments redigés à la frontière (P0-G) — idempotent avec la redaction
    /// déjà faite côté moteur.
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
            redact(args),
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
    ///
    /// Conditionnel (statut `pending`/`in_progress`) : un tool-call déjà clos
    /// (reprise, NX-FU-01) ne peut pas être re-fermé —
    /// [`Error::ToolCallAlreadyClosed`] distingue « déjà clos » de
    /// « inexistant ».
    ///
    /// Résultat redigé à la frontière (P0-G) — idempotent avec la redaction
    /// déjà faite côté moteur.
    pub async fn finish_tool_call(
        &self,
        id: &str,
        status: &str,
        result: Option<&str>,
    ) -> Result<()> {
        let (id, status, result) = (id.to_owned(), status.to_owned(), result.map(redact));
        self.with_conn(move |conn| {
            let n = conn.execute(
                "UPDATE tool_calls SET status = ?2, result = ?3
                 WHERE id = ?1 AND status IN ('pending', 'in_progress')",
                params![id, status, result],
            )?;
            if n == 0 {
                let closed: i64 = conn
                    .query_row(
                        "SELECT 1 FROM tool_calls WHERE id = ?1
                         AND status NOT IN ('pending', 'in_progress')",
                        params![id],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok()
                    .unwrap_or(0);
                if closed == 1 {
                    return Err(Error::ToolCallAlreadyClosed(id));
                }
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

    /// Incrémente la dépense de budget (sémantique additive, P0-B).
    ///
    /// `turns` et `tokens` sont des **deltas** (un delta par itération pour
    /// le moteur), jamais des cumuls : les valeurs reçues s'additionnent aux
    /// compteurs existants (`spent_turns += turns`, `spent_tokens += tokens`).
    /// Deux bumps successifs avec `d1` puis `d2` donnent `spent_tokens =
    /// d1 + d2` ; un tour suivant continue d'additionner, sans reset.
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
    ///
    /// Contenu redigé à la frontière (P0-G) — idempotent avec la redaction
    /// déjà faite côté moteur.
    pub async fn remember_lru(&self, key: &str, content: &str, max_memories: i64) -> Result<usize> {
        let (key, content) = (key.to_owned(), redact(content));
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
    ///
    /// Résumé redigé à la frontière (P0-G) — idempotent avec la redaction
    /// déjà faite côté moteur.
    pub async fn record_compaction(
        &self,
        session_id: &str,
        seq: i64,
        trigger: &str,
        input_tokens: i64,
        summary: &str,
        retained: i64,
    ) -> Result<()> {
        let (session_id, trigger, summary) =
            (session_id.to_owned(), trigger.to_owned(), redact(summary));
        self.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO compactions (id, session_id, seq, trigger, input_tokens, summary, retained, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    format!("{session_id}-c-{seq}"),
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

    /// Applique une compaction de façon **atomique** (C9) : suppression du
    /// préfixe résumé, insertion du message `compaction` à la frontière et
    /// trace dans `compactions` dans **une seule transaction** — un crash
    /// entre les écritures ne peut plus laisser un préfixe perdu sans résumé,
    /// ni un résumé sans trace (KPI faux, `previous_summary` faux). En cas
    /// d'échec, la transaction est rollbackée : l'ancien historique est
    /// conservé intact.
    ///
    /// Mêmes colonnes et mêmes identifiants que la voie historique
    /// (`append_message` + `record_compaction`) : id de message et de trace
    /// `{sid}-c-{seq}`, contenu redigé à la frontière (P0-G, redaction
    /// idempotente avec celle déjà faite côté moteur).
    #[expect(
        clippy::too_many_arguments,
        reason = "un paramètre par colonne écrite (messages + compactions)"
    )]
    pub async fn apply_compaction(
        &self,
        session_id: &str,
        turn_id: &str,
        boundary_seq: i64,
        trigger: &str,
        input_tokens: i64,
        summary: &str,
        retained: i64,
    ) -> Result<()> {
        let (session_id, turn_id, trigger, summary) = (
            session_id.to_owned(),
            turn_id.to_owned(),
            trigger.to_owned(),
            redact(summary),
        );
        self.with_conn(move |conn| {
            let tx = conn.transaction()?;
            // 1. Le préfixe (frontière incluse) sort du contexte.
            tx.execute(
                "DELETE FROM messages WHERE session_id = ?1 AND seq <= ?2",
                params![session_id, boundary_seq],
            )?;
            // 2. Le résumé prend sa place à la frontière (seq stable, préfixe
            //    stable ; projeté en message système par `stored_to_chat`).
            tx.execute(
                "INSERT INTO messages (id, session_id, turn_id, seq, role, content, model, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'compaction', ?5, NULL, ?6)",
                params![
                    format!("{session_id}-c-{boundary_seq}"),
                    session_id,
                    turn_id,
                    boundary_seq,
                    summary,
                    now_ms()
                ],
            )?;
            // 3. La trace (mêmes colonnes que `record_compaction`).
            tx.execute(
                "INSERT INTO compactions (id, session_id, seq, trigger, input_tokens, summary, retained, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    format!("{session_id}-c-{boundary_seq}"),
                    session_id,
                    boundary_seq,
                    trigger,
                    input_tokens,
                    summary,
                    retained,
                    now_ms()
                ],
            )?;
            tx.commit()?;
            Ok(())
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
    ///
    /// Après `prepare`, l'instruction non en lecture seule est refusée via
    /// `Statement::readonly` (défense en profondeur, spec §10.2).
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
            if !stmt.readonly() {
                return Err(Error::InvalidQuery(
                    "seules les requêtes de lecture (SELECT / WITH) sont autorisées".to_owned(),
                ));
            }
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
    ///
    /// Corps redigé à la frontière (P0-G) — idempotent avec la redaction
    /// déjà faite côté moteur.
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
            redact(body),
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
    ///
    /// Une seule instruction (anti-TOCTOU) : le steal ne se fait que si le
    /// lock existant est périmé (`expires_at < now`) ou déjà le nôtre.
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
            let n = conn.execute(
                "INSERT INTO file_locks (path, owner, session_id, acquired_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(path) DO UPDATE SET
                   owner = excluded.owner, session_id = excluded.session_id,
                   acquired_at = excluded.acquired_at, expires_at = excluded.expires_at
                 WHERE file_locks.expires_at < ?4 OR file_locks.owner = ?2",
                params![path, owner, session_id, now, expires],
            )?;
            Ok(n == 1)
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
    // Lease de session (P0-C, NX-FU-01)
    // ------------------------------------------------------------------

    /// Acquiert (ou renouvelle) le lease d'une session.
    ///
    /// **Une seule instruction atomique** (anti-TOCTOU — ne pas copier le
    /// SELECT-then-upsert) : le steal ne se fait que si le lease existant est
    /// périmé (`expires_at < now`) ou déjà le nôtre. `now` et le TTL sont
    /// fournis par l'appelant (ms ; même sémantique que [`now_ms`]).
    pub async fn acquire_lease(
        &self,
        session_id: &str,
        owner: &str,
        ttl_ms: u64,
        now: i64,
    ) -> Result<LeaseAcquisition> {
        let (session_id, owner) = (session_id.to_owned(), owner.to_owned());
        // Le TTL est déjà borné (1 h) par l'appelant via `lease_ttl_ms` ;
        // `saturating_add` garde la forme sûre contre tout débordement.
        let expires = now.saturating_add(ttl_ms as i64);
        self.with_conn(move |conn| {
            let n = conn.execute(
                "INSERT INTO leases (session_id, owner, acquired_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(session_id) DO UPDATE SET
                   owner = excluded.owner, acquired_at = excluded.acquired_at,
                   expires_at = excluded.expires_at
                 WHERE leases.expires_at < ?3 OR leases.owner = ?2",
                params![session_id, owner, now, expires],
            )?;
            Ok(if n == 1 {
                LeaseAcquisition::Acquired
            } else {
                LeaseAcquisition::HeldByOther
            })
        })
        .await
    }

    /// Renouvelle un lease (uniquement par son propriétaire).
    /// `true` = le lease existait et est à jour ; `false` = rien à faire.
    pub async fn renew_lease(
        &self,
        session_id: &str,
        owner: &str,
        ttl_ms: u64,
        now: i64,
    ) -> Result<bool> {
        let (session_id, owner) = (session_id.to_owned(), owner.to_owned());
        let expires = now + i64::try_from(ttl_ms).unwrap_or(i64::MAX);
        self.with_conn(move |conn| {
            let n = conn.execute(
                "UPDATE leases SET acquired_at = ?3, expires_at = ?4
                 WHERE session_id = ?1 AND owner = ?2",
                params![session_id, owner, now, expires],
            )?;
            Ok(n == 1)
        })
        .await
    }

    /// Libère un lease (uniquement par son propriétaire).
    pub async fn release_lease(&self, session_id: &str, owner: &str) -> Result<bool> {
        let (session_id, owner) = (session_id.to_owned(), owner.to_owned());
        self.with_conn(move |conn| {
            let n = conn.execute(
                "DELETE FROM leases WHERE session_id = ?1 AND owner = ?2",
                params![session_id, owner],
            )?;
            Ok(n == 1)
        })
        .await
    }

    /// Le lease de la session est-il vivant pour cet owner (`expires_at >= now`) ?
    pub async fn lease_live(&self, session_id: &str, owner: &str, now: i64) -> Result<bool> {
        let (session_id, owner) = (session_id.to_owned(), owner.to_owned());
        self.with_conn(move |conn| {
            let n: i64 = conn
                .query_row(
                    "SELECT 1 FROM leases
                     WHERE session_id = ?1 AND owner = ?2 AND expires_at >= ?3",
                    params![session_id, owner, now],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
                .unwrap_or(0);
            Ok(n == 1)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Reprise (M4, spec §9)
    // ------------------------------------------------------------------

    /// Reprise après crash multi-processus (NX-FU-01, spec §9).
    ///
    /// Politique (issue NX-FU-01) :
    /// - **jamais** une session dont un autre owner tient un lease valide —
    ///   la course à la reprise se joue sur le steal du lease, et une session
    ///   protégée est laissée telle quelle ;
    /// - un tool non idempotent (`shell`, `external`) est **jamais
    ///   réexécuté** : il est fermé `failed` avec un résultat explicite
    ///   (état incertain) ; un tool `fs` est signalé « vérifier avant
    ///   réapplication » ;
    /// - l'opération est **idempotente** : toutes les instructions sont
    ///   conditionnelles, un second passage ne change rien.
    ///
    /// Pour chaque session cible, la reprise est [`Self::recover_session`]
    /// (transaction `BEGIN IMMEDIATE` : steal du lease — upsert conditionnel,
    /// TTL [`lease_ttl_ms`] ; si la course est perdue, la session est passée —
    /// fermeture des tours ouverts en `cancelled`, clôture des tool-calls
    /// ouverts en `failed`, libération des locks fichiers de la session :
    /// l'owner est déclaré mort, quelle que soit l'expiration).
    ///
    /// À la fin : nettoyage hygiénique des leases périmés non candidats
    /// (non normatif) puis [`Self::release_expired_locks`].
    ///
    /// Limites documentées :
    /// - un processus **hangué** (pas mort) qui cesse de renouveler son lease
    ///   sera repris après le TTL, mais rien ne l'empêche d'écrire : pas de
    ///   kill par pid ;
    /// - le lease n'est pas une **authentification** : n'importe quel
    ///   processus peut se déclarer owner d'une session ;
    /// - **rollout mixte versions** : ne pas faire tourner deux versions de
    ///   nexum sur le même store en même temps (les anciennes n'ont pas de
    ///   leases).
    pub async fn recover_orphans(&self, owner: &str, now: i64) -> Result<OrphanRecovery> {
        let owner = owner.to_owned();
        // Candidats : sessions avec un tour ouvert ou un tool non clos,
        // dont on a le droit de reprendre la session (pas de lease valide
        // d'un autre owner).
        let owner_scan = owner.clone();
        let candidates = self
            .with_conn(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT c.session_id
                 FROM (
                     SELECT session_id FROM turns WHERE ended_at IS NULL
                     UNION
                     SELECT session_id FROM tool_calls
                     WHERE status IN ('pending', 'in_progress')
                 ) c
                 LEFT JOIN leases l ON l.session_id = c.session_id
                 WHERE l.session_id IS NULL OR l.expires_at < ?1 OR l.owner = ?2
                 ORDER BY c.session_id",
                )?;
                let sessions = stmt
                    .query_map(params![now, owner_scan], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(sessions)
            })
            .await?;

        let mut report = OrphanRecovery::default();
        for session in candidates {
            // Une transaction `BEGIN IMMEDIATE` par session : la course au
            // steal se joue sur le write lock.
            let r = self.recover_session(&session, &owner, now).await?;
            report.sessions += r.sessions;
            report.turns_closed += r.turns_closed;
            report.tool_calls_failed += r.tool_calls_failed;
        }

        // Nettoyage hygiénique (non normatif) : leases périmés de sessions
        // qui ne sont plus des candidats.
        self.with_conn(move |conn| {
            conn.execute(
                "DELETE FROM leases WHERE expires_at < ?1 AND session_id NOT IN (
                    SELECT session_id FROM turns WHERE ended_at IS NULL
                    UNION
                    SELECT session_id FROM tool_calls
                    WHERE status IN ('pending', 'in_progress')
                )",
                params![now],
            )?;
            Ok(())
        })
        .await?;
        // Locks périmés (globale, sûre : l'expiration est l'unique critère).
        self.release_expired_locks().await?;
        Ok(report)
    }

    /// Reprise scopée à une session (NX-FU-01) : même transaction qu'une
    /// session de [`Self::recover_orphans`] — steal du lease (absent, périmé
    /// ou déjà le nôtre) dans une transaction `BEGIN IMMEDIATE`, sinon skip ;
    /// fermeture des tours ouverts (`cancelled`) ; clôture des tool-calls
    /// ouverts (`failed`, CASE par `side_effect`) ; réparation de
    /// l'historique (C2) : une réponse `tool` synthétique est insérée pour
    /// chaque `tool_call_id` d'assistant resté sans réponse après un crash
    /// de batch (le résultat d'un tool-call `completed` est préservé, sinon
    /// texte terminal « crash ») — sans cela, un provider strict (OpenAI)
    /// rejetterait l'historique repris. Suppression des locks fichiers de la
    /// session (la colonne `session_id` existe — schema v1).
    ///
    /// L'invariant de l'historique vaut pour **toute** voie de reprise :
    /// [`Self::recover_orphans`] délègue chaque session à cette méthode.
    ///
    /// Idempotente : toutes les instructions sont conditionnelles, un second
    /// passage ne change rien. Le rapport compte la session si le lease a été
    /// pris, et les tours fermés et tool-calls clos au passage (une session
    /// saine reprise pour son lease renvoie donc `{sessions: 1, 0, 0}`).
    pub async fn recover_session(
        &self,
        session_id: &str,
        owner: &str,
        now: i64,
    ) -> Result<OrphanRecovery> {
        let (session_id, owner) = (session_id.to_owned(), owner.to_owned());
        self.with_conn(move |conn| {
            let mut report = OrphanRecovery::default();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // `lease_ttl_ms` est déjà borné (1 h) — `saturating_add` garde la
            // forme sûre contre tout débordement.
            let ttl = lease_ttl_ms() as i64;
            let n = tx.execute(
                "INSERT INTO leases (session_id, owner, acquired_at, expires_at)
                  VALUES (?1, ?2, ?3, ?4)
                  ON CONFLICT(session_id) DO UPDATE SET
                    owner = excluded.owner, acquired_at = excluded.acquired_at,
                    expires_at = excluded.expires_at
                  WHERE leases.expires_at < ?3 OR leases.owner = ?2",
                params![session_id, owner, now, now.saturating_add(ttl)],
            )?;
            if n == 0 {
                // Perdu la course (un autre owner tient un lease valide) :
                // la session est laissée telle quelle.
                tx.rollback()?;
                return Ok(report);
            }
            report.turns_closed += tx.execute(
                "UPDATE turns SET ended_at = ?2, stop_reason = 'cancelled'
                 WHERE session_id = ?1 AND ended_at IS NULL",
                params![session_id, now],
            )?;
            report.tool_calls_failed += tx.execute(
                "UPDATE tool_calls
                 SET status = 'failed',
                     result = CASE side_effect
                         WHEN 'shell' THEN 'état incertain (lancé, résultat inconnu)'
                         WHEN 'external' THEN 'état incertain (lancé, résultat inconnu)'
                         WHEN 'fs' THEN 'interrompue par un crash — vérifier avant réapplication'
                         ELSE 'interrompue par un crash'
                     END
                 WHERE session_id = ?1 AND status IN ('pending', 'in_progress')",
                params![session_id],
            )?;
            // C2 : l'invariant « une réponse `tool` par `tool_call_id` » est
            // rétabli dans la MÊME transaction, APRÈS la clôture des
            // tool-calls ouverts (un `in_progress` ne peut plus être pris
            // pour un résultat validé) — aucune fenêtre d'incohérence.
            let repaired = repair_missing_tool_messages(&tx, &session_id)?;
            if repaired > 0 {
                tracing::info!(
                    session = %session_id,
                    repaired,
                    "reprise : réponses tool manquantes insérées"
                );
            }
            // Locks fichiers de la session : l'owner est déclaré mort
            // (quelle que soit l'expiration).
            tx.execute(
                "DELETE FROM file_locks WHERE session_id = ?1",
                params![session_id],
            )?;
            tx.commit()?;
            report.sessions += 1;
            Ok(report)
        })
        .await
    }

    /// Répare l'historique d'une session (C2) **hors reprise** — wrapper
    /// public minimal autour de [`repair_missing_tool_messages`], dans la
    /// même transaction `BEGIN IMMEDIATE` que [`Self::recover_session`] :
    /// - une réponse `tool` synthétisée pour chaque `tool_call_id` d'un
    ///   assistant resté sans réponse (les réponses déjà persistées sont
    ///   conservées telles quelles) ;
    /// - le résultat validé d'un tool-call `completed` prime (jamais
    ///   remplacé), sinon texte terminal explicite (effet externe incertain) ;
    /// - contenu redigé (P0-G), encodage du codec, `seq` allouée par le même
    ///   upsert atomique — idempotent (une réponse déjà présente n'est
    ///   jamais dupliquée).
    ///
    /// Contrairement à [`Self::recover_session`], cette méthode ne vole pas
    /// le lease, ne ferme ni tour ni tool-call ouvert, ne supprime pas les
    /// locks fichiers : elle ne fait QUE rétablir l'invariant d'historique.
    /// Usage prévu : le panic d'un tour ACP (C35), après le
    /// `end_turn("error")` best-effort — le processus est vivant et
    /// propriétaire de la session, seule la trace du tour est incohérente.
    ///
    /// Renvoie le nombre de réponses insérées.
    pub async fn repair_history(&self, session_id: &str) -> Result<usize> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let repaired = repair_missing_tool_messages(&tx, &session_id)?;
            tx.commit()?;
            Ok(repaired)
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

/// Répare l'historique d'une session après un crash de batch d'outils (C2) :
/// chaque message `assistant` portant des `calls` doit être suivi d'une
/// réponse `tool` par `tool_call_id` — sinon un provider strict (OpenAI)
/// rejette l'historique à la reprise. Les réponses manquantes sont insérées
/// DANS la transaction de reprise (même mécanisme que
/// [`Store::recover_session`]) :
/// - le résultat déjà validé d'un tool-call `completed` prime et est
///   préservé tel quel (jamais remplacé) ;
/// - sinon (in_progress/failed/absent) un texte terminal explicite — l'effet
///   externe est incertain, on n'affirme JAMAIS que l'action n'a pas eu lieu ;
/// - contenu redigé (P0-G), encodage identique au codec du moteur
///   (`{"tool_call_id","text"}`, nexum-core `codec::stored_to_chat`), id
///   `{sid}-m-{seq}`, `seq` alloué par le même upsert atomique que
///   [`Store::next_seq`] ;
/// - idempotent : une réponse déjà présente n'est jamais dupliquée.
///
/// Renvoie le nombre de réponses insérées. Complexité O(messages) — une fois
/// au recovery, acceptable.
fn repair_missing_tool_messages(tx: &rusqlite::Transaction<'_>, session_id: &str) -> Result<usize> {
    // Un passage de chargement : (seq, role, content, turn_id) dans l'ordre
    // `seq`, et l'ensemble des `tool_call_id` déjà répondus.
    let mut messages: Vec<(i64, String, String, String)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT seq, role, content, turn_id FROM messages
             WHERE session_id = ?1 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![session_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            messages.push(row?);
        }
    }
    let mut answered: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, role, content, _) in &messages {
        if role != "tool" {
            continue;
        }
        // Même lecture que le codec : objet JSON portant `tool_call_id`.
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(content)
            && let Some(id) = v.get("tool_call_id").and_then(serde_json::Value::as_str)
        {
            answered.insert(id.to_owned());
        }
    }

    // Les appels d'assistant restés sans réponse (avec le turn porteur, pour
    // la clé étrangère de l'insert).
    let mut missing: Vec<(String, String)> = Vec::new();
    for (_, role, content, turn_id) in &messages {
        if role != "assistant" {
            continue;
        }
        // Même détection que `parse_assistant` : un objet avec `calls` ; un
        // assistant en texte simple (hors encodage) n'a rien à réparer.
        let Ok(v) = serde_json::from_str::<serde_json::Value>(content) else {
            continue;
        };
        let Some(calls) = v.get("calls").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for call in calls {
            let Some(id) = call.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if !answered.contains(id) {
                missing.push((id.to_owned(), turn_id.clone()));
            }
        }
    }
    if missing.is_empty() {
        return Ok(0);
    }

    let mut repaired = 0usize;
    for (call_id, turn_id) in missing {
        // Source de vérité du texte : le résultat persisté d'un tool-call
        // `completed` (déjà validé et redigé à la frontière) ; sinon le
        // texte terminal de crash. (Appelé APRÈS l'UPDATE de clôture de la
        // reprise : un `in_progress` est déjà `failed` ici.)
        // Fail-closed : seule l'ABSENCE de row (`QueryReturnedNoRows`) mène
        // au texte crash — cas normal d'un appel sans trace. Toute autre
        // erreur SQL est propagée (`?`) : la transaction rollbacke et la
        // reprise échoue proprement, au lieu de remplacer un résultat
        // `completed` validé par le texte crash à cause d'une erreur store
        // transitoire.
        let row: Option<(String, Option<String>)> = match tx.query_row(
            "SELECT status, result FROM tool_calls WHERE id = ?1 AND session_id = ?2",
            params![call_id, session_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        let text = match row {
            Some((status, Some(result))) if status == "completed" => result,
            _ => "exécution interrompue (crash) ; effet externe incertain".to_owned(),
        };
        let content =
            redact(&serde_json::json!({ "tool_call_id": call_id, "text": text }).to_string());
        let seq: i64 = tx.query_row(NEXT_SEQ_SQL, params![session_id], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO messages (id, session_id, turn_id, seq, role, content, model, created_at)
             VALUES (?1, ?2, ?3, ?4, 'tool', ?5, NULL, ?6)",
            params![
                format!("{session_id}-m-{seq}"),
                session_id,
                turn_id,
                seq,
                content,
                now_ms()
            ],
        )?;
        repaired += 1;
    }
    Ok(repaired)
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
            // `OR IGNORE` + re-vérification : deux processus qui migrent une
            // base fraîche en même temps ne s'écrasent pas — la première
            // écriture de la transaction prend le write lock, puis le
            // `changes()` de l'insert re-vérifie qui a réellement enregistré
            // la version (l'autre processus ayant déjà commité, l'insert est
            // un no-op et le batch est sauté, le schéma étant déjà appliqué).
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO migrations (version, applied_at) VALUES (?1, ?2)",
                params![version, now_ms()],
            )?;
            if inserted == 1 {
                tx.execute_batch(sql)?;
            }
            tx.commit()?;
            // C7 : la passe Rust de la v4 court APRÈS le batch SQL (ordre
            // cohérent avec la table `migrations` — la version y est déjà
            // enregistrée). `inserted == 1` garantit qu'elle ne s'exécute
            // qu'une fois, même si deux processus migrent en même temps
            // (le perdant de la course saute batch et passe ensemble).
            if version == 4 && inserted == 1 {
                let redacted = redact_permission_rules(conn)?;
                // Réduit le WAL après la réécriture (best effort) : la valeur
                // LOGIQUE est remplacée, mais des résidus peuvent subsister
                // physiquement dans les pages réallouées — pas d'effacement
                // forensique, c'est la limite assumée du support SQLite.
                let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
                tracing::debug!(redacted, "migration v4 : règles de permission redigées");
            }
            tracing::debug!(version, "migration appliquée");
        }
    }
    Ok(())
}

/// C7 : redaction rétroactive des règles de permission (migration v4).
///
/// Transaction IMMEDIATE : lecture `(id, rule)`, redaction de chaque règle,
/// UPDATE uniquement si la valeur diffère — idempotent par construction
/// ([`redact`] l'est et la condition de diff court-circuite le reste). Seul
/// le NOMBRE de règles modifiées est journalisé, jamais leur contenu
/// (règle 6).
fn redact_permission_rules(conn: &mut Connection) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rules: Vec<(String, String)> = {
        let mut stmt = tx.prepare("SELECT id, rule FROM permission_rules")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut redacted = 0usize;
    for (id, rule) in &rules {
        let clean = redact(rule);
        if &clean != rule {
            tx.execute(
                "UPDATE permission_rules SET rule = ?2 WHERE id = ?1",
                params![id, clean],
            )?;
            redacted += 1;
        }
    }
    tx.commit()?;
    if redacted > 0 {
        tracing::warn!(
            redacted,
            "migration v4 : secrets redigés dans permission_rules (nombre seul journalisé)"
        );
    }
    Ok(redacted)
}

/// Plancher d'intervalle du heartbeat (F-6, anti-boucle chaude) : en
/// dessous de 100 ms la boucle martèlerait le store sans temps de
/// respiration — tout intervalle plus court est clampé. Fonction pure,
/// testée directement (C6).
#[must_use]
fn heartbeat_interval_ms(interval_ms: u64) -> u64 {
    interval_ms.max(100)
}

/// Décision « log-once » de l'épisode d'échec du heartbeat (C6) : `true`
/// uniquement quand le compteur de ticks consécutifs avec échec atteint 2 —
/// ni au premier tick (bruit), ni aux suivants (spam). Le réarmement est le
/// retour à 0 du compteur par un tick intégralement réussi.
#[must_use]
fn heartbeat_should_log(consec: u32) -> bool {
    consec == 2
}

/// Heartbeat des leases de session (NX-FU-01) : tous les `interval_ms`,
/// renouvelle les leases des sessions listées par `collect`.
///
/// La tâche vit sur le runtime async (pas de `spawn_blocking` au-dessus :
/// `renew_lease` s'offload elle-même). **Pas d'auto-démotion** : l'abandon du
/// tour est fait par le moteur via [`Store::lease_live`] (NX-FU-01) ; ici on
/// se contente de signaler après 2 renouvellements consécutifs ratés.
///
/// L'échec du renew d'une session n'interrompt pas les autres (anti-cascade)
/// : chaque session est renouvelée indépendamment à chaque tick, les échecs
/// du tick sont comptés, et l'état « épisode d'échec » logue `tracing::error!`
/// UNE FOIS (quand le compteur de ticks consécutifs avec échec passe de 1 à
/// 2), réarmé par un tick intégralement réussi. `interval_ms` est borné en
/// dessous (plancher 100 ms, anti-boucle chaude).
///
/// `now_fn` fournit l'horloge (ms), lue à chaque tick : la production passe
/// [`now_ms`] (comportement inchangé), les tests injectent une horloge
/// virtuelle (C6) pour piloter l'expiration sans dépendre du temps réel.
#[must_use]
pub async fn lease_heartbeat(
    store: Store,
    owner: String,
    collect: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    interval_ms: u64,
    ttl_ms: u64,
    now_fn: Arc<dyn Fn() -> i64 + Send + Sync>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // Plancher anti-boucle chaude (F-6).
        let interval = Duration::from_millis(heartbeat_interval_ms(interval_ms));
        let mut consec = 0u32;
        loop {
            tokio::time::sleep(interval).await;
            let now = (now_fn)();
            // F-3 : chaque session est renouvelée indépendamment — l'échec de
            // l'une n'interrompt pas les autres (anti-cascade).
            let mut failed = 0u32;
            for s in collect().iter() {
                if !store
                    .renew_lease(s, &owner, ttl_ms, now)
                    .await
                    .unwrap_or(false)
                {
                    failed += 1;
                }
            }
            // Épisode d'échec : logué UNE FOIS (au 2ᵉ tick consécutif avec
            // échec), réarmé par un tick intégralement réussi.
            if failed > 0 {
                consec += 1;
                if heartbeat_should_log(consec) {
                    tracing::error!(
                        failed,
                        "lease : 2 ticks consécutifs avec renouvellement raté — session potentiellement reprise par un autre processus"
                    );
                }
            } else {
                consec = 0;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{Error, Store, StoredMessage, now_ms};
    use super::{
        LeaseAcquisition, OrphanRecovery, ToolCallRow, heartbeat_interval_ms, heartbeat_should_log,
        lease_heartbeat, lease_ttl_ms, process_owner,
    };
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
    use std::time::Duration;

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
        assert_eq!(store.applied_migrations().await.unwrap(), 4);

        // Vérification directe de l'état du fichier (test, hors chemin applicatif).
        let check = rusqlite::Connection::open(&path).unwrap();
        let tables: i64 = check
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 17);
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
        assert_eq!(store.applied_migrations().await.unwrap(), 4);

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

    // ------------------------------------------------------------------------
    // C9 : atomicité de la compaction (`apply_compaction`).
    // ------------------------------------------------------------------------

    /// Fixture C9 : une session avec 4 messages utilisateur (seq 1..4).
    async fn session_with_messages(store: &Store, prefix: &str) {
        store.create_session(prefix, "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", prefix).await.unwrap();
        for i in 1..=4 {
            let seq = store.next_seq(prefix).await.unwrap();
            store
                .append_message(
                    &format!("{prefix}-m-{seq}"),
                    prefix,
                    "t1",
                    seq,
                    "user",
                    &format!("msg {i}"),
                    None,
                )
                .await
                .unwrap();
        }
    }

    /// C9 (succès) : le préfixe est supprimé, le résumé est à la frontière,
    /// `load_latest_compaction` renvoie exactement la row écrite, et
    /// `next_seq` n'a pas régressé.
    #[tokio::test]
    async fn apply_compaction_atomic_success() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        session_with_messages(&store, "s").await;

        store
            .apply_compaction("s", "t1", 2, "auto", 500, "résumé du préfixe", 2)
            .await
            .unwrap();

        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "préfixe seq<=2 remplacé par le résumé : {msgs:?}"
        );
        assert_eq!(msgs[0].id, "s-c-2");
        assert_eq!(msgs[0].seq, 2);
        assert_eq!(msgs[0].role, "compaction");
        assert_eq!(msgs[0].content, "résumé du préfixe");
        assert_eq!(msgs[1].seq, 3);
        assert_eq!(msgs[1].content, "msg 3");
        assert_eq!(msgs[2].seq, 4);
        assert_eq!(msgs[2].content, "msg 4");

        let latest = store
            .load_latest_compaction("s")
            .await
            .unwrap()
            .expect("trace de compaction");
        assert_eq!(latest.id, "s-c-2");
        assert_eq!(latest.seq, 2);
        assert_eq!(latest.trigger, "auto");
        assert_eq!(latest.input_tokens, 500);
        assert_eq!(latest.summary, "résumé du préfixe");
        assert_eq!(latest.retained, 2);

        // Le compteur n'a pas régressé : la prochaine allocation dépasse le
        // max courant (4).
        let next = store.next_seq("s").await.unwrap();
        assert!(next > 4, "next_seq = {next}");
        let _ = std::fs::remove_file(&path);
    }

    /// C9 (échec injecté en milieu de transaction) : une collision d'id
    /// volontaire sur `compactions` (PK `{sid}-c-{seq}` pré-écrite) fait
    /// échouer l'INSERT APRÈS le DELETE — le rollback intégral laisse le
    /// préfixe intact, sans résumé et sans nouvelle trace.
    #[tokio::test]
    async fn apply_compaction_rolls_back_on_mid_transaction_failure() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        session_with_messages(&store, "s").await;

        // Injection : une trace occupe déjà l'id que `apply_compaction` va
        // insérer (PK) — l'échec survient après le DELETE du préfixe.
        store
            .record_compaction("s", 2, "manual", 1, "trace préexistante", 9)
            .await
            .unwrap();

        let err = store
            .apply_compaction("s", "t1", 2, "auto", 500, "résumé", 2)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Sql(_)), "erreur inattendue : {err:?}");

        // Rien n'est écrit : historique intact (préfixe conservé), aucun
        // message `compaction` inséré, trace préexistante inchangée.
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(msgs.len(), 4, "préfixe intact : {msgs:?}");
        assert!(
            msgs.iter().all(|m| m.role != "compaction"),
            "aucun résumé ne doit être inséré : {msgs:?}"
        );
        let comps = store.load_compactions("s").await.unwrap();
        assert_eq!(comps.len(), 1);
        assert_eq!(comps[0].summary, "trace préexistante");
        let _ = std::fs::remove_file(&path);
    }

    /// C9 (comptabilisation) : un second `apply_compaction` sur la même
    /// frontière échoue proprement (collision PK sur `compactions.id`) et le
    /// rollback préserve intégralement le premier état — une frontière ne
    /// peut pas être compactée deux fois.
    #[tokio::test]
    async fn apply_compaction_second_apply_same_boundary_preserves_first() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        session_with_messages(&store, "s").await;

        store
            .apply_compaction("s", "t1", 2, "auto", 500, "premier résumé", 2)
            .await
            .unwrap();
        let first_msgs = store.load_messages("s").await.unwrap();
        let first_comps = store.load_compactions("s").await.unwrap();
        assert_eq!(first_comps.len(), 1);

        // Second apply sur la même frontière : le DELETE retire le message
        // résumé (seq = frontière) puis l'INSERT de la trace heurte la PK
        // `{sid}-c-{seq}` déjà écrite → échec, rollback.
        let err = store
            .apply_compaction("s", "t1", 2, "auto", 600, "résumé bis", 2)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Sql(_)), "erreur inattendue : {err:?}");

        assert_eq!(
            store.load_messages("s").await.unwrap(),
            first_msgs,
            "le premier état (messages) est intact"
        );
        let comps = store.load_compactions("s").await.unwrap();
        assert_eq!(comps, first_comps, "le premier état (trace) est intact");
        assert_eq!(comps[0].summary, "premier résumé");
        let _ = std::fs::remove_file(&path);
    }

    /// P0-D : un DML derrière un CTE (`WITH`) est refusé par la vérification
    /// `readonly` (spec §10.2) — avant la correction, le `DELETE` exécutait
    /// (contournement confirmé en audit).
    #[tokio::test]
    async fn query_rejects_cte_delete() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store
            .post_board("s", "p1", "bob", "@all", "msg", "seed")
            .await
            .unwrap();

        let v = store
            .query("SELECT COUNT(*) AS n FROM board_posts")
            .await
            .unwrap();
        let avant: i64 = v.as_array().unwrap()[0]
            .get("n")
            .and_then(|n| n.as_i64())
            .unwrap();
        assert_eq!(avant, 1);

        let err = store
            .query("WITH d AS (SELECT 1) DELETE FROM board_posts")
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::InvalidQuery(_)),
            "erreur inattendue : {err:?}"
        );

        let v = store
            .query("SELECT COUNT(*) AS n FROM board_posts")
            .await
            .unwrap();
        let apres: i64 = v.as_array().unwrap()[0]
            .get("n")
            .and_then(|n| n.as_i64())
            .unwrap();
        assert_eq!(apres, avant, "le DELETE derrière le CTE a exécuté");
        let _ = std::fs::remove_file(&path);
    }

    /// P0-D : même contournement via `UPDATE` derrière un CTE — le modèle de
    /// la session reste inchangé.
    #[tokio::test]
    async fn query_rejects_cte_update() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();

        let err = store
            .query("WITH d AS (SELECT 1) UPDATE sessions SET model = 'x' WHERE id = 's'")
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::InvalidQuery(_)),
            "erreur inattendue : {err:?}"
        );

        // Le modèle est inchangé (celui fourni à `create_session`).
        let v = store
            .query("SELECT model FROM sessions WHERE id = 's'")
            .await
            .unwrap();
        assert_eq!(
            v.as_array().unwrap()[0]
                .get("model")
                .and_then(|m| m.as_str()),
            Some("mock")
        );
        let _ = std::fs::remove_file(&path);
    }

    /// P0-D : la forme exacte du contournement confirmé en audit (auto-élévation
    /// par `INSERT` derrière un CTE) — aucune règle ne doit être créée.
    #[tokio::test]
    async fn query_rejects_cte_insert() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();

        let err = store
            .query(
                "WITH d AS (SELECT 1) INSERT INTO permission_rules \
                 (id, session_id, scope, rule, decision, created_at) \
                 VALUES ('evil', NULL, 'sql', '{}', 'allow', 0) RETURNING 1",
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::InvalidQuery(_)),
            "erreur inattendue : {err:?}"
        );

        // Aucune règle n'a été insérée.
        let v = store
            .query("SELECT COUNT(*) AS n FROM permission_rules WHERE id = 'evil'")
            .await
            .unwrap();
        let n: i64 = v.as_array().unwrap()[0]
            .get("n")
            .and_then(|n| n.as_i64())
            .unwrap();
        assert_eq!(n, 0, "la règle 'evil' a été insérée");
        let _ = std::fs::remove_file(&path);
    }

    /// P0-D (anti-sur-rejet) : un CTE en lecture pure reste autorisé.
    #[tokio::test]
    async fn query_allows_cte_select() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();

        let v = store
            .query("WITH d AS (SELECT 1 AS x) SELECT x FROM d")
            .await
            .unwrap();
        let rows = v.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get("x").and_then(|x| x.as_i64()), Some(1));
        let _ = std::fs::remove_file(&path);
    }

    /// P0-A : deux sessions du même store ont des identifiants de message
    /// disjoints (`{sid}-m-{seq}`), `load_messages` reste isolé par session et
    /// la contrainte `UNIQUE(session_id, seq)` demeure effective par session.
    #[tokio::test]
    async fn two_sessions_messages_unique_ids_and_isolation() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        let (s1, s2) = (
            "s-1111111111111111111111111111a1b2",
            "s-2222222222222222222222222222b2c3",
        );
        for (sid, turn) in [(s1, "t1"), (s2, "t2")] {
            store.create_session(sid, "/tmp", "mock").await.unwrap();
            store.begin_turn(turn, sid).await.unwrap();
            for i in 1..=3 {
                let seq = store.next_seq(sid).await.unwrap();
                assert_eq!(seq, i as i64);
                store
                    .append_message(
                        &format!("{sid}-m-{seq}"),
                        sid,
                        turn,
                        seq,
                        "user",
                        &format!("contenu {sid} {i}"),
                        None,
                    )
                    .await
                    .unwrap();
            }
        }

        let m1 = store.load_messages(s1).await.unwrap();
        assert_eq!(m1.len(), 3, "historique de s1 : {m1:?}");
        for (m, i) in m1.iter().zip(1..=3) {
            assert_eq!(m.id, format!("{s1}-m-{i}"));
            assert_eq!(m.seq, i as i64);
            assert_eq!(m.content, format!("contenu {s1} {i}"));
        }
        let m2 = store.load_messages(s2).await.unwrap();
        assert_eq!(m2.len(), 3, "historique de s2 : {m2:?}");
        for (m, i) in m2.iter().zip(1..=3) {
            assert_eq!(m.id, format!("{s2}-m-{i}"));
            assert_eq!(m.seq, i as i64);
            assert_eq!(m.content, format!("contenu {s2} {i}"));
        }

        // `UNIQUE(session_id, seq)` : même (session, seq) refusé, id distinct.
        let err = store
            .append_message("m-dup", s1, "t1", 1, "user", "dupliqué", None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Sql(_)), "erreur inattendue : {err:?}");
        let _ = std::fs::remove_file(&path);
    }

    /// P0-A : les compactions de deux sessions n'ont plus d'identifiants en
    /// collision (`{sid}-c-{seq}` au lieu de `c-{seq}`).
    #[tokio::test]
    async fn two_sessions_compactions_no_id_collision() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        let (s1, s2) = (
            "s-1111111111111111111111111111a1b2",
            "s-2222222222222222222222222222b2c3",
        );
        store.create_session(s1, "/tmp", "mock").await.unwrap();
        store.create_session(s2, "/tmp", "mock").await.unwrap();

        store
            .record_compaction(s1, 1, "auto", 100, "résumé s1 1", 2)
            .await
            .unwrap();
        store
            .record_compaction(s2, 1, "auto", 200, "résumé s2 1", 3)
            .await
            .unwrap();
        store
            .record_compaction(s1, 2, "hard", 300, "résumé s1 2", 1)
            .await
            .unwrap();

        let c1 = store.load_compactions(s1).await.unwrap();
        assert_eq!(c1.len(), 2, "compactions de s1 : {c1:?}");
        assert_eq!(c1[0].id, format!("{s1}-c-1"));
        assert_eq!(c1[0].seq, 1);
        assert_eq!(c1[1].id, format!("{s1}-c-2"));
        assert_eq!(c1[1].seq, 2);

        let c2 = store.load_compactions(s2).await.unwrap();
        assert_eq!(c2.len(), 1, "compactions de s2 : {c2:?}");
        assert_eq!(c2[0].id, format!("{s2}-c-1"));
        assert_eq!(c2[0].seq, 1);

        let latest = store
            .load_latest_compaction(s1)
            .await
            .unwrap()
            .expect("une compaction attendue pour s1");
        assert_eq!(latest.seq, 2);
        assert_eq!(latest.id, format!("{s1}-c-2"));
        let _ = std::fs::remove_file(&path);
    }

    /// P0-A : les anciens identifiants (`m-{seq}`, écrits avant la correction)
    /// coexistent avec le nouveau format (`{sid}-m-{seq}`) sans friction.
    #[tokio::test]
    async fn old_and_new_message_id_formats_coexist() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        let sid = "s-old";
        store.create_session(sid, "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", sid).await.unwrap();

        store
            .append_message("m-1", sid, "t1", 1, "user", "ancien format", None)
            .await
            .unwrap();
        let seq = store.next_seq(sid).await.unwrap();
        assert_eq!(seq, 2);
        store
            .append_message(
                &format!("{sid}-m-2"),
                sid,
                "t1",
                seq,
                "user",
                "nouveau format",
                None,
            )
            .await
            .unwrap();

        let msgs = store.load_messages(sid).await.unwrap();
        assert_eq!(msgs.len(), 2, "historique mixte : {msgs:?}");
        assert_eq!(msgs[0].id, "m-1");
        assert_eq!(msgs[0].seq, 1);
        assert_eq!(msgs[1].id, format!("{sid}-m-2"));
        assert_eq!(msgs[1].seq, 2);
        assert_eq!(store.next_seq(sid).await.unwrap(), 3);
        let _ = std::fs::remove_file(&path);
    }

    /// NX-FU-01 : l'identité du processus est stable (OnceLock) et de forme
    /// `{pid}-{16hex}`.
    #[test]
    fn process_owner_is_stable_and_prefixed_by_pid() {
        let o1 = process_owner();
        let o2 = process_owner();
        assert_eq!(o1, o2, "stable pour la vie du processus");
        let (pid, hex) = o1.split_once('-').unwrap();
        assert_eq!(pid, std::process::id().to_string());
        assert_eq!(hex.len(), 16);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
    }

    /// NX-FU-01 : sans override `NEXUM_LEASE_TTL_MS`, le TTL est le défaut
    /// (l'override n'est pas testé : l'environnement est partagé par les
    /// tests parallèles du processus).
    #[test]
    fn lease_ttl_default_without_override() {
        assert_eq!(lease_ttl_ms(), super::LEASE_TTL_MS);
    }

    /// F-6 : le TTL est borné à 100 ms…1 h. L'env étant partagé par tous les
    /// tests du binaire (pas de manipulation ici), le clamp est testé via la
    /// fonction pure `clamp_ttl` — `lease_ttl_ms` est une simple lecture +
    /// clamp.
    #[test]
    fn lease_ttl_override_clamped() {
        assert_eq!(super::clamp_ttl(1), 100);
        assert_eq!(super::clamp_ttl(4_000_000_000_000_000_000), 3_600_000);
        assert_eq!(super::clamp_ttl(5000), 5000);
        assert_eq!(super::clamp_ttl(super::LEASE_TTL_MS), super::LEASE_TTL_MS);
    }

    /// NX-FU-01 : cycle de vie du lease — acquisition, renouvellement,
    /// libération, puis acquisition par un autre owner.
    #[tokio::test]
    async fn lease_acquire_renew_release() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        let now = 1_000_000i64;

        assert_eq!(
            store.acquire_lease("s", "A", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );
        // Renewal by the owner (and only the owner).
        assert!(
            store
                .renew_lease("s", "A", 60_000, now + 5_000)
                .await
                .unwrap()
        );
        assert!(
            !store
                .renew_lease("s", "B", 60_000, now + 5_000)
                .await
                .unwrap()
        );
        assert!(store.release_lease("s", "A").await.unwrap());
        // No more lease : B can acquire.
        assert_eq!(
            store
                .acquire_lease("s", "B", 60_000, now + 5_000)
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );
    }

    /// NX-FU-01 : a lease held by another owner blocks acquisition; the
    /// expired lease can be stolen.
    #[tokio::test]
    async fn lease_conflict_held_by_other() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        let now = 1_000_000i64;

        assert_eq!(
            store.acquire_lease("s", "A", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );
        // A's lease is still valid : B is refused.
        assert!(store.lease_live("s", "A", now + 1_000).await.unwrap());
        assert_eq!(
            store
                .acquire_lease("s", "B", 60_000, now + 1_000)
                .await
                .unwrap(),
            LeaseAcquisition::HeldByOther
        );
        // A's lease has expired : B can steal it.
        assert_eq!(
            store
                .acquire_lease("s", "B", 60_000, now + 60_000 + 1)
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );
        assert!(store.lease_live("s", "B", now + 60_000 + 1).await.unwrap());
    }

    /// NX-FU-01 (core criterion) : B never reclaims a session for which
    /// another owner holds a valid lease.
    #[tokio::test]
    async fn recover_skips_session_held_by_live_other_owner() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        store
            .record_tool_call("tc1", "s", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();
        let now = 1_000_000i64;
        // "A" holds a valid lease on the session.
        assert_eq!(
            store.acquire_lease("s", "A", 60_000, now).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        let report = store.recover_orphans("B", now).await.unwrap();
        assert_eq!(report, OrphanRecovery::default());

        // The turn is still open, the tool is still `in_progress`.
        assert_eq!(
            store.in_progress_turns("s").await.unwrap(),
            vec!["t1".to_string()]
        );
        let open = store.open_tool_calls("s").await.unwrap();
        assert_eq!(open.len(), 1, "open tools : {open:?}");
        assert_eq!(open[0].status, "in_progress");
        // "B" has not taken the lease.
        assert!(!store.lease_live("s", "B", now).await.unwrap());
    }

    /// NX-FU-01 : a session without a lease and a session whose lease has
    /// expired are both reclaimed (turn → `cancelled`, tool → `failed`,
    /// lease taken over by the caller).
    #[tokio::test]
    async fn recover_reclaims_unleased_and_expired() {
        let store = Store::open(temp_path()).await.unwrap();
        let now = 1_000_000i64;

        // S1 : no lease (crash without a lease — the canonical case).
        store.create_session("s1", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s1").await.unwrap();
        store
            .record_tool_call("tc1", "s1", "t1", 1, "edit", "in_progress", "{}", "fs")
            .await
            .unwrap();

        // S2 : a lease whose owner "dead" no longer renews (expired).
        store.create_session("s2", "/tmp", "mock").await.unwrap();
        store.begin_turn("t2", "s2").await.unwrap();
        store
            .record_tool_call(
                "tc2",
                "s2",
                "t2",
                1,
                "execute",
                "in_progress",
                "{}",
                "shell",
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .acquire_lease("s2", "dead", 1_000, now - 2_000)
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );

        let report = store.recover_orphans("B", now).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 2,
                turns_closed: 2,
                tool_calls_failed: 2
            }
        );

        // The turns are closed as `cancelled` (KPI/doctor probes are empty).
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert_eq!(
            store.turn_stop_reason("t2").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert!(store.in_progress_turns("s1").await.unwrap().is_empty());
        assert!(store.in_progress_turns("s2").await.unwrap().is_empty());
        assert!(store.open_tool_calls("s1").await.unwrap().is_empty());
        assert!(store.open_tool_calls("s2").await.unwrap().is_empty());

        // The tools are `failed`, with a message per side_effect (fs ≠ shell).
        let calls1 = store.load_tool_calls("s1").await.unwrap();
        let calls2 = store.load_tool_calls("s2").await.unwrap();
        assert_eq!(calls1[0].status, "failed");
        assert_eq!(
            calls1[0].result.as_deref(),
            Some("interrompue par un crash — vérifier avant réapplication")
        );
        assert_eq!(calls2[0].status, "failed");
        assert_eq!(
            calls2[0].result.as_deref(),
            Some("état incertain (lancé, résultat inconnu)")
        );
        assert_ne!(calls1[0].result, calls2[0].result);

        // "B" holds the lease on both sessions ; "dead" holds nothing more.
        assert!(store.lease_live("s1", "B", now).await.unwrap());
        assert!(store.lease_live("s2", "B", now).await.unwrap());
        assert!(!store.lease_live("s2", "dead", now).await.unwrap());
    }

    /// NX-FU-01 : recovery is idempotent — a second pass changes nothing.
    #[tokio::test]
    async fn recover_is_idempotent() {
        let store = Store::open(temp_path()).await.unwrap();
        let now = 1_000_000i64;
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        store
            .record_tool_call("tc1", "s", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        let first = store.recover_orphans("B", now).await.unwrap();
        assert_eq!(
            first,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 1,
                tool_calls_failed: 1
            }
        );
        // Second pass : nothing left to do (all instructions are conditional).
        let second = store.recover_orphans("B", now + 1).await.unwrap();
        assert_eq!(second, OrphanRecovery::default());
    }

    /// NX-FU-01 : la reprise scopée ne touche que la session demandée — une
    /// autre session ouverte reste INTACTE (le serveur ACP l'appelle à chaque
    /// `session/load`).
    #[tokio::test]
    async fn recover_session_scoped_to_one_session() {
        let store = Store::open(temp_path()).await.unwrap();
        let now = 1_000_000i64;
        // Deux sessions avec un état ouvert, aucune lease.
        for (sid, turn, tc) in [("s1", "t1", "tc1"), ("s2", "t2", "tc2")] {
            store.create_session(sid, "/tmp", "mock").await.unwrap();
            store.begin_turn(turn, sid).await.unwrap();
            store
                .record_tool_call(tc, sid, turn, 1, "execute", "in_progress", "{}", "shell")
                .await
                .unwrap();
        }

        let report = store.recover_session("s1", "B", now).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 1,
                tool_calls_failed: 1
            }
        );

        // S1 : fermée (tour `cancelled`, tool `failed`), lease détenu par B.
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert!(store.in_progress_turns("s1").await.unwrap().is_empty());
        assert!(store.open_tool_calls("s1").await.unwrap().is_empty());
        assert!(store.lease_live("s1", "B", now).await.unwrap());

        // S2 : INTACTE — tour ouvert, tool in_progress, aucun lease pour B.
        assert_eq!(
            store.in_progress_turns("s2").await.unwrap(),
            vec!["t2".to_string()]
        );
        let open = store.open_tool_calls("s2").await.unwrap();
        assert_eq!(open.len(), 1, "ouverts : {open:?}");
        assert_eq!(open[0].status, "in_progress");
        assert!(!store.lease_live("s2", "B", now).await.unwrap());
    }

    /// NX-FU-01 : two `Store` on the same base (two "processes") race on the
    /// acquisition of the same session — exactly one `Acquired`.
    #[tokio::test]
    async fn concurrent_acquire_single_winner() {
        let path = temp_path();
        let a = Store::open(&path).await.unwrap();
        let b = Store::open(&path).await.unwrap();
        a.create_session("s", "/tmp", "mock").await.unwrap();
        let now = 1_000_000i64;

        let (ra, rb) = tokio::join!(
            a.acquire_lease("s", "A", 60_000, now),
            b.acquire_lease("s", "B", 60_000, now)
        );
        let (ra, rb) = (ra.unwrap(), rb.unwrap());
        assert!(
            matches!(ra, LeaseAcquisition::Acquired) ^ matches!(rb, LeaseAcquisition::Acquired),
            "exactly one Acquired : (a={ra:?}, b={rb:?})"
        );
    }

    /// P0-C : a base at the v2 schema, with legacy values `file`/`command`,
    /// is migrated by `Store::open` to the canonical vocabulary + `leases`
    /// table.
    #[tokio::test]
    async fn migration_v3_converts_legacy_side_effect() {
        let path = temp_path();
        use super::schema::{MIGRATION_V1, MIGRATION_V2};
        // Base built by hand at the v2 schema (before the V3 migration).
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "CREATE TABLE migrations (
                    version INTEGER PRIMARY KEY,
                    applied_at INTEGER NOT NULL
                )",
                [],
            )
            .unwrap();
            conn.execute_batch(MIGRATION_V1).unwrap();
            conn.execute(
                "INSERT INTO migrations (version, applied_at) VALUES (1, 0)",
                [],
            )
            .unwrap();
            conn.execute_batch(MIGRATION_V2).unwrap();
            conn.execute(
                "INSERT INTO migrations (version, applied_at) VALUES (2, 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions (id, cwd, model, config, created_at)
                 VALUES ('s1', '/tmp', 'mock', '{}', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns (id, session_id, started_at) VALUES ('t1', 's1', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tool_calls (id, session_id, turn_id, seq, kind, status, args, side_effect, created_at)
                 VALUES ('tc1', 's1', 't1', 1, 'edit', 'completed', '{}', 'file', 0),
                        ('tc2', 's1', 't1', 2, 'execute', 'completed', '{}', 'command', 0)",
                [],
            )
            .unwrap();
        }

        let store = Store::open(&path).await.unwrap();
        assert_eq!(store.applied_migrations().await.unwrap(), 4);

        let check = rusqlite::Connection::open(&path).unwrap();
        let (fs, shell): (String, String) = check
            .query_row(
                "SELECT (SELECT side_effect FROM tool_calls WHERE id = 'tc1'),
                        (SELECT side_effect FROM tool_calls WHERE id = 'tc2')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((fs.as_str(), shell.as_str()), ("fs", "shell"));
        let leases: i64 = check
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'leases'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leases, 1);
        drop(check);
        let _ = std::fs::remove_file(&path);
    }

    /// C7 : une base au schéma v3 contenant des règles de permission dont le
    /// préfixe porte un secret (marqueur factice, famille bearer) est migrée
    /// par `Store::open` : version 4 appliquée, règles redigées EN BASE
    /// (lecture SQL directe), ré-ouverture inchangée (idempotence), et la
    /// voie `sql` du store (`Store::query`, lecture seule exposée au modèle)
    /// relit la table sans exposer le secret — la valeur stockée elle-même
    /// est redigée.
    #[tokio::test]
    async fn migration_v4_redacts_permission_rules() {
        let path = temp_path();
        use super::schema::{MIGRATION_V1, MIGRATION_V2, MIGRATION_V3};
        // Marqueur factice (famille bearer), jamais de vrai secret.
        const FAKE_BEARER: &str = "Bearer abcdef123456789";
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "CREATE TABLE migrations (
                    version INTEGER PRIMARY KEY,
                    applied_at INTEGER NOT NULL
                )",
                [],
            )
            .unwrap();
            conn.execute_batch(MIGRATION_V1).unwrap();
            conn.execute(
                "INSERT INTO migrations (version, applied_at) VALUES (1, 0)",
                [],
            )
            .unwrap();
            conn.execute_batch(MIGRATION_V2).unwrap();
            conn.execute(
                "INSERT INTO migrations (version, applied_at) VALUES (2, 0)",
                [],
            )
            .unwrap();
            conn.execute_batch(MIGRATION_V3).unwrap();
            conn.execute(
                "INSERT INTO migrations (version, applied_at) VALUES (3, 0)",
                [],
            )
            .unwrap();
            // Règles d'avant correctif : allow + deny, préfixes portant le
            // marqueur factice (état que la passe v4 doit assainir).
            let allow_rule = format!("{{\"prefix\":\"deploy {FAKE_BEARER}\"}}");
            conn.execute(
                "INSERT INTO permission_rules (id, session_id, scope, rule, decision, created_at)
                 VALUES ('r1', 's1', 'shell', ?1, 'allow', 0)",
                [&allow_rule],
            )
            .unwrap();
            let deny_rule = format!("{{\"prefix\":\"revoke {FAKE_BEARER}\"}}");
            conn.execute(
                "INSERT INTO permission_rules (id, session_id, scope, rule, decision, created_at)
                 VALUES ('r2', 's1', 'shell', ?1, 'deny', 0)",
                [&deny_rule],
            )
            .unwrap();
        }

        let store = Store::open(&path).await.unwrap();
        assert_eq!(store.applied_migrations().await.unwrap(), 4);

        // En base (lecture SQL directe) : le marqueur factice a disparu, le
        // marqueur de redaction est présent — allow ET deny.
        let check = rusqlite::Connection::open(&path).unwrap();
        let (allow_rule, deny_rule): (String, String) = check
            .query_row(
                "SELECT (SELECT rule FROM permission_rules WHERE id = 'r1'),
                        (SELECT rule FROM permission_rules WHERE id = 'r2')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(!allow_rule.contains(FAKE_BEARER), "allow : {allow_rule:?}");
        assert!(allow_rule.contains("[REDACTED]"), "allow : {allow_rule:?}");
        assert!(!deny_rule.contains(FAKE_BEARER), "deny : {deny_rule:?}");
        assert!(deny_rule.contains("[REDACTED]"), "deny : {deny_rule:?}");
        drop(check);

        // Ré-ouverture : la migration ne se rejoue pas, valeurs inchangées
        // (idempotence de la passe).
        let store2 = Store::open(&path).await.unwrap();
        assert_eq!(store2.applied_migrations().await.unwrap(), 4);

        // Voie `sql` du store (lecture seule exposée au modèle) : la valeur
        // stockée étant redigée, la sortie n'expose pas le secret.
        let rows = store2
            .query("SELECT rule FROM permission_rules WHERE id = 'r1'")
            .await
            .unwrap();
        let out = rows.to_string();
        assert!(!out.contains(FAKE_BEARER), "voie sql : {out:?}");
        assert!(out.contains("[REDACTED]"), "voie sql : {out:?}");

        // Idempotence : la valeur relue après la seconde ouverture est
        // identique à celle d'après la première passe.
        let again: String = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT rule FROM permission_rules WHERE id = 'r1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(again, allow_rule, "la ré-ouverture ne doit rien changer");
        let _ = std::fs::remove_file(&path);
    }

    /// P0-C (security review) : an already-closed turn cannot be re-closed —
    /// `TurnAlreadyClosed` (not `NotFound`); a nonexistent turn is
    /// `NotFound`.
    #[tokio::test]
    async fn end_turn_rejects_double_close() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        store.end_turn("t1", "end_turn").await.unwrap();

        let err = store.end_turn("t1", "end_turn").await.unwrap_err();
        assert!(
            matches!(err, Error::TurnAlreadyClosed(_)),
            "erreur : {err:?}"
        );

        let err = store.end_turn("missing", "end_turn").await.unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "erreur : {err:?}");
    }

    /// P0-C (security review) : an already-closed tool-call cannot be
    /// re-closed — `ToolCallAlreadyClosed` (not `NotFound`).
    #[tokio::test]
    async fn finish_tool_call_rejects_double_close() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        store
            .record_tool_call("tc1", "s", "t1", 1, "read", "in_progress", "{}", "none")
            .await
            .unwrap();
        store
            .finish_tool_call("tc1", "completed", Some("ok"))
            .await
            .unwrap();

        let err = store
            .finish_tool_call("tc1", "completed", Some("ok2"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::ToolCallAlreadyClosed(_)),
            "erreur : {err:?}"
        );

        let err = store
            .finish_tool_call("missing", "completed", None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "erreur : {err:?}");
    }

    // ------------------------------------------------------------------------
    // P0-G : redaction à toutes les frontières de persistance du store.
    //
    // Chaque frontière persiste un contenu synthétique contenant
    // `sk-abcDEF1234567890xyz` ET `API_KEY="quoted-secret-9"` (marqueurs
    // factices, jamais de vrai secret) puis relit : les secrets sont absents,
    // `[REDACTED]` présent, la clé conservée.
    // ------------------------------------------------------------------------

    /// Fixture de test P0-G : contenu synthétique (deux marqueurs factices).
    fn secret_fixture() -> String {
        "clé sk-abcDEF1234567890xyz et API_KEY=\"quoted-secret-9\"".to_owned()
    }

    /// P0-G : `append_message` redige `messages.content` à la frontière.
    #[tokio::test]
    async fn append_message_redacts_content_at_boundary() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        store
            .append_message("m1", "s", "t1", 1, "user", &secret_fixture(), None)
            .await
            .unwrap();
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(msgs.len(), 1);
        let content = &msgs[0].content;
        assert!(
            !content.contains("sk-abcDEF1234567890xyz"),
            "secret visible : {content:?}"
        );
        assert!(
            !content.contains("quoted-secret-9"),
            "secret visible : {content:?}"
        );
        assert!(content.contains("[REDACTED]"), "content : {content:?}");
        assert!(content.contains("API_KEY"), "clé conservée : {content:?}");
    }

    /// P0-G : `record_tool_call` redige `tool_calls.args` à la frontière.
    #[tokio::test]
    async fn record_tool_call_redacts_args_at_boundary() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        // Arguments JSON d'un fs write : le secret est échappé dans la string
        // JSON hôte (cas du codec) — la redaction préserve le document.
        let args = serde_json::json!({
            "path": "a.txt",
            "content": secret_fixture(),
        })
        .to_string();
        store
            .record_tool_call("tc1", "s", "t1", 1, "fs", "in_progress", &args, "fs")
            .await
            .unwrap();
        let calls = store.load_tool_calls("s").await.unwrap();
        assert_eq!(calls.len(), 1);
        let stored = &calls[0].args;
        assert!(
            !stored.contains("sk-abcDEF1234567890xyz"),
            "secret visible : {stored:?}"
        );
        assert!(
            !stored.contains("quoted-secret-9"),
            "secret visible : {stored:?}"
        );
        assert!(stored.contains("[REDACTED]"), "args : {stored:?}");
        assert!(stored.contains("path"), "clé conservée : {stored:?}");
        // Les arguments restent parseables en JSON.
        let v: serde_json::Value = serde_json::from_str(stored).unwrap();
        assert_eq!(v["path"], "a.txt");
    }

    /// P0-G : `finish_tool_call` redige `tool_calls.result` à la frontière.
    #[tokio::test]
    async fn finish_tool_call_redacts_result_at_boundary() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        store
            .record_tool_call("tc1", "s", "t1", 1, "fs", "in_progress", "{}", "none")
            .await
            .unwrap();
        store
            .finish_tool_call("tc1", "completed", Some(&secret_fixture()))
            .await
            .unwrap();
        let calls = store.load_tool_calls("s").await.unwrap();
        let result = calls[0].result.as_deref().unwrap();
        assert!(
            !result.contains("sk-abcDEF1234567890xyz"),
            "secret visible : {result:?}"
        );
        assert!(
            !result.contains("quoted-secret-9"),
            "secret visible : {result:?}"
        );
        assert!(result.contains("[REDACTED]"), "result : {result:?}");
        assert!(result.contains("API_KEY"), "clé conservée : {result:?}");
    }

    /// P0-G : `remember_lru` redige `memories.content` à la frontière.
    #[tokio::test]
    async fn remember_lru_redacts_content_at_boundary() {
        let store = Store::open(temp_path()).await.unwrap();
        store
            .remember_lru("clé-test", &secret_fixture(), 10)
            .await
            .unwrap();
        let mems = store.load_memories().await.unwrap();
        assert_eq!(mems.len(), 1);
        let content = &mems[0].content;
        assert!(
            !content.contains("sk-abcDEF1234567890xyz"),
            "secret visible : {content:?}"
        );
        assert!(
            !content.contains("quoted-secret-9"),
            "secret visible : {content:?}"
        );
        assert!(content.contains("[REDACTED]"), "content : {content:?}");
        assert!(content.contains("API_KEY"), "clé conservée : {content:?}");
    }

    /// P0-G : `record_compaction` redige `compactions.summary` à la frontière.
    #[tokio::test]
    async fn record_compaction_redacts_summary_at_boundary() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store
            .record_compaction("s", 1, "manual", 100, &secret_fixture(), 5)
            .await
            .unwrap();
        let row = store
            .load_latest_compaction("s")
            .await
            .unwrap()
            .expect("compaction lue");
        let summary = &row.summary;
        assert!(
            !summary.contains("sk-abcDEF1234567890xyz"),
            "secret visible : {summary:?}"
        );
        assert!(
            !summary.contains("quoted-secret-9"),
            "secret visible : {summary:?}"
        );
        assert!(summary.contains("[REDACTED]"), "summary : {summary:?}");
        assert!(summary.contains("API_KEY"), "clé conservée : {summary:?}");
    }

    /// P0-G : `post_board` redige `board_posts.body` à la frontière.
    #[tokio::test]
    async fn post_board_redacts_body_at_boundary() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store
            .post_board("s", "p1", "alice", "@all", "msg", &secret_fixture())
            .await
            .unwrap();
        let posts = store.list_board("s").await.unwrap();
        assert_eq!(posts.len(), 1);
        let body = &posts[0].body;
        assert!(
            !body.contains("sk-abcDEF1234567890xyz"),
            "secret visible : {body:?}"
        );
        assert!(
            !body.contains("quoted-secret-9"),
            "secret visible : {body:?}"
        );
        assert!(body.contains("[REDACTED]"), "body : {body:?}");
        assert!(body.contains("API_KEY"), "clé conservée : {body:?}");
    }

    /// P0-B : sémantique additive de `bump_budget` — le moteur transmet un
    /// delta par itération ; deux bumps s'additionnent et un second tour
    /// continue d'accumuler, sans reset.
    #[tokio::test]
    async fn bump_budget_adds_deltas_without_reset() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.save_budget("s", 25, 160_000, 60_000).await.unwrap();

        // Tour 1 : deux itérations, deltas 100 puis 200.
        store.bump_budget("s", 1, 100).await.unwrap();
        store.bump_budget("s", 1, 200).await.unwrap();
        let b = store.load_budget("s").await.unwrap().unwrap();
        assert_eq!(b.spent_tokens, 300, "d1 + d2, pas de sur-comptage");
        assert_eq!(b.spent_turns, 2);

        // Tour 2 : continue d'additionner, sans reset.
        store.bump_budget("s", 1, 50).await.unwrap();
        let b = store.load_budget("s").await.unwrap().unwrap();
        assert_eq!(b.spent_tokens, 350);
        assert_eq!(b.spent_turns, 3);
    }

    // ------------------------------------------------------------------------
    // C2 : réparation de l'historique après crash d'un batch d'outils.
    // ------------------------------------------------------------------------

    /// Contenu assistant encodé (même format que le codec nexum-core) :
    /// `{"text","calls":[{"id","name","args"}]}`.
    fn assistant_json(calls: &[(&str, &str)]) -> String {
        serde_json::json!({
            "text": "j'appelle des outils",
            "calls": calls
                .iter()
                .map(|(id, name)| serde_json::json!({"id": id, "name": name, "args": {}}))
                .collect::<Vec<_>>(),
        })
        .to_string()
    }

    /// Contenu réponse outil encodé : `{"tool_call_id","text"}`.
    fn tool_json(call_id: &str, text: &str) -> String {
        serde_json::json!({ "tool_call_id": call_id, "text": text }).to_string()
    }

    /// C2 : après crash d'un batch (1 assistant avec 2 calls, 1 seule réponse
    /// persistée, 1 tool_call `in_progress`), `recover_session` insère UNE
    /// réponse synthétique pour l'appel resté sans réponse (texte terminal
    /// « crash »), et un second passage ne duplique rien (idempotence).
    #[tokio::test]
    async fn recover_repairs_missing_tool_response_and_is_idempotent() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        // État post-crash : assistant seq 1 avec 2 calls ; réponse pour c1
        // (seq 2) ; c2 resté `in_progress` (crash avant clôture et append).
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs"), ("c2", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "tool",
                &tool_json("c1", "réponse c1"),
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "read", "in_progress", "{}", "none")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("réponse c1"))
            .await
            .unwrap();
        store
            .record_tool_call("c2", "s", "t1", 2, "read", "in_progress", "{}", "none")
            .await
            .unwrap();

        let report = store.recover_session("s", "B", 1_000_000).await.unwrap();
        assert_eq!(
            report.tool_calls_failed, 1,
            "c2 clos `failed` par la reprise"
        );

        // Exactement une réponse par call : la synthétique porte le texte
        // terminal (pas le résultat de c1), après l'assistant.
        let msgs = store.load_messages("s").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 2, "une réponse tool par appel : {tools:?}");
        let synth = tools
            .iter()
            .find(|m| m.content.contains("c2"))
            .expect("réponse synthétique pour c2");
        let v: serde_json::Value = serde_json::from_str(&synth.content).unwrap();
        assert_eq!(v["tool_call_id"], "c2");
        assert_eq!(
            v["text"],
            "exécution interrompue (crash) ; effet externe incertain"
        );
        assert!(synth.seq > 2, "la synthétique suit l'assistant (seq {seq})");

        // Idempotence : un second recover ne duplique rien.
        store.recover_session("s", "B", 1_000_001).await.unwrap();
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(
            msgs.iter().filter(|m| m.role == "tool").count(),
            2,
            "pas de duplication : {msgs:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// C2 : crash APRÈS la clôture du tool-call (`completed` + résultat
    /// persisté) mais AVANT l'append du message — la réponse synthétique
    /// porte le RÉSULTAT validé, pas le texte « interrompu ».
    #[tokio::test]
    async fn recover_prefers_persisted_completed_result() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        // L'outil a terminé (résultat persisté) mais le crash a eu lieu avant
        // l'append du message tool.
        store
            .record_tool_call("c1", "s", "t1", 1, "read", "in_progress", "{}", "none")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("RÉSULTAT C1 VALIDÉ"))
            .await
            .unwrap();

        store.recover_session("s", "B", 1_000_000).await.unwrap();

        let msgs = store.load_messages("s").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(
            tools.len(),
            1,
            "la réponse manquante est insérée : {tools:?}"
        );
        let v: serde_json::Value = serde_json::from_str(&tools[0].content).unwrap();
        assert_eq!(v["tool_call_id"], "c1");
        assert_eq!(
            v["text"], "RÉSULTAT C1 VALIDÉ",
            "le résultat déjà validé prime sur le texte « interrompu »"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// C2 : assistant sans `calls` (texte simple), assistant avec `calls: []`
    /// et historique déjà complet → `recover_session` n'insère RIEN.
    #[tokio::test]
    async fn recover_leaves_complete_history_untouched() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        // Assistant en texte simple (pas d'encodage, pas de calls).
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                "réponse simple sans outils",
                Some("mock"),
            )
            .await
            .unwrap();
        // Assistant avec calls[], tous répondus.
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "tool",
                &tool_json("c1", "réponse c1"),
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "read", "completed", "{}", "none")
            .await
            .unwrap();

        let before = store.load_messages("s").await.unwrap();
        store.recover_session("s", "B", 1_000_000).await.unwrap();
        let after = store.load_messages("s").await.unwrap();
        assert_eq!(after, before, "aucune insertion sur un historique complet");
        let _ = std::fs::remove_file(&path);
    }

    // ------------------------------------------------------------------------
    // ACP-3 : `repair_history` — la réparation d'historique (C2) accessible
    // HORS reprise (panic d'un tour ACP), mêmes garanties, périmètre réduit.
    // ------------------------------------------------------------------------

    /// ACP-3 : état post-panic (assistant avec 2 calls, 1 réponse persistée,
    /// 1 tool_call `in_progress`) — `repair_history` insère UNE réponse
    /// synthétique pour l'appel resté sans réponse (texte terminal), ne
    /// touche pas aux tool-calls ouverts (périmètre : historique seul) et un
    /// second passage ne duplique rien (idempotence).
    #[tokio::test]
    async fn repair_history_fixes_missing_tool_response_and_is_idempotent() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs"), ("c2", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "tool",
                &tool_json("c1", "réponse c1"),
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "read", "in_progress", "{}", "none")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("réponse c1"))
            .await
            .unwrap();
        store
            .record_tool_call("c2", "s", "t1", 2, "read", "in_progress", "{}", "none")
            .await
            .unwrap();

        // Périmètre réduit : contrairement à `recover_session`, la
        // réparation ne ferme PAS les tool-calls ouverts (le processus est
        // vivant, propriétaire de la session) et ne clôt pas le tour.
        let repaired = store.repair_history("s").await.unwrap();
        assert_eq!(repaired, 1, "une seule réponse manquante");
        assert_eq!(
            store.open_tool_calls("s").await.unwrap().len(),
            1,
            "c2 reste ouvert : repair_history ne ferme pas les tool-calls"
        );
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap(),
            None,
            "le tour reste ouvert : repair_history ne ferme pas les tours"
        );

        let msgs = store.load_messages("s").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 2, "une réponse tool par appel : {tools:?}");
        let synth = tools
            .iter()
            .find(|m| m.content.contains("c2"))
            .expect("réponse synthétique pour c2");
        let v: serde_json::Value = serde_json::from_str(&synth.content).unwrap();
        assert_eq!(v["tool_call_id"], "c2");
        assert_eq!(
            v["text"],
            "exécution interrompue (crash) ; effet externe incertain"
        );

        // Idempotence : un second passage ne duplique rien.
        let repaired = store.repair_history("s").await.unwrap();
        assert_eq!(repaired, 0, "idempotence");
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(
            msgs.iter().filter(|m| m.role == "tool").count(),
            2,
            "pas de duplication : {msgs:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// ACP-3 : le résultat déjà validé d'un tool-call `completed` (persisté
    /// mais sans message tool) prime — jamais remplacé par le texte terminal.
    #[tokio::test]
    async fn repair_history_preserves_completed_result() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "read", "in_progress", "{}", "none")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("RÉSULTAT C1 VALIDÉ"))
            .await
            .unwrap();

        store.repair_history("s").await.unwrap();

        let msgs = store.load_messages("s").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 1, "réponse manquante insérée : {tools:?}");
        let v: serde_json::Value = serde_json::from_str(&tools[0].content).unwrap();
        assert_eq!(v["tool_call_id"], "c1");
        assert_eq!(
            v["text"], "RÉSULTAT C1 VALIDÉ",
            "le résultat déjà validé prime sur le texte « interrompu »"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// ACP-3 : historique déjà complet — `repair_history` n'insère RIEN
    /// (aucune modification, aucune écriture inutile).
    #[tokio::test]
    async fn repair_history_leaves_complete_history_untouched() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "tool",
                &tool_json("c1", "réponse c1"),
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "read", "completed", "{}", "none")
            .await
            .unwrap();

        let before = store.load_messages("s").await.unwrap();
        let repaired = store.repair_history("s").await.unwrap();
        assert_eq!(repaired, 0);
        let after = store.load_messages("s").await.unwrap();
        assert_eq!(after, before, "aucune insertion sur un historique complet");
        let _ = std::fs::remove_file(&path);
    }

    // ------------------------------------------------------------------------
    // C6 : heartbeat des leases (horloge injectée, zéro timing sub-100 ms).
    //
    // Méthode : une horloge virtuelle (`VClock`) lue par le heartbeat à
    // chaque tick — le test avance le temps quand il veut, la position des
    // ticks réels (tous ≥ 100 ms) importe peu. Toute attente est une boucle
    // de polling à deadline large (5 s ≈ 50 ticks), jamais un sleep calé :
    // les assertions portent sur des bornes hautes, pas des égalités de
    // timing.
    // ------------------------------------------------------------------------

    /// Horloge virtuelle partagée (ms) : le heartbeat lit `now` à chaque tick
    /// via la closure injectée ; le test pilote la valeur.
    struct VClock(Arc<AtomicI64>);

    impl VClock {
        fn at(start: i64) -> Self {
            Self(Arc::new(AtomicI64::new(start)))
        }

        fn now_fn(&self) -> Arc<dyn Fn() -> i64 + Send + Sync> {
            let inner = Arc::clone(&self.0);
            Arc::new(move || inner.load(Ordering::SeqCst))
        }

        fn get(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }

        fn set(&self, v: i64) {
            self.0.store(v, Ordering::SeqCst);
        }
    }

    /// Attend (polling de 20 ms, deadline `timeout` ≫ intervalle du
    /// heartbeat) que `cond` devienne vrai ; `false` = deadline dépassée.
    async fn wait_for<F>(timeout: Duration, mut cond: impl FnMut() -> F) -> bool
    where
        F: std::future::Future<Output = bool>,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if cond().await {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Lecture (voie publique `query`, SELECT en lecture seule) de la row de
    /// lease d'une session : `Some((owner, expires_at))`, `None` si absente.
    /// Identifiants de session constants dans les tests — interpolation sûre.
    async fn lease_row(store: &Store, sid: &str) -> Option<(String, i64)> {
        let v = store
            .query(&format!(
                "SELECT owner, expires_at FROM leases WHERE session_id = '{sid}'"
            ))
            .await
            .ok()?;
        let row = v.as_array()?.first()?.clone();
        Some((
            row.get("owner")?.as_str()?.to_owned(),
            row.get("expires_at")?.as_i64()?,
        ))
    }

    /// C6-1 : le heartbeat d'un lease vivant repousse `expires_at` à chaque
    /// tick — le lease survit bien au-delà de son TTL initial (plusieurs
    /// ticks) et `lease_live` reste vrai.
    #[tokio::test]
    async fn heartbeat_renews_live_lease() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        let clock = VClock::at(1_000_000);
        let ttl = 500u64;
        assert_eq!(
            store
                .acquire_lease("s", "A", ttl, clock.get())
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );
        let hb = lease_heartbeat(
            store.clone(),
            "A".to_owned(),
            Arc::new(|| vec!["s".to_owned()]),
            100,
            ttl,
            clock.now_fn(),
        )
        .await;

        // Tick avant l'échéance initiale (1_000_500) : `expires_at` est
        // repoussé strictement au-delà — preuve du renouvellement.
        clock.set(1_000_400);
        let renewed = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s")
                .await
                .is_some_and(|(_, exp)| exp > 1_000_500)
        })
        .await;
        assert!(renewed, "le heartbeat doit avoir repoussé expires_at");

        // Le lease est vivant à un instant POSTÉRIEUR au TTL initial :
        // seuls des renouvellements effectifs l'expliquent.
        clock.set(1_000_800);
        assert!(
            store.lease_live("s", "A", clock.get()).await.unwrap(),
            "le lease doit rester vivant à travers les ticks"
        );
        hb.abort();
    }

    /// C6-2 : sans heartbeat, le lease expire — `lease_live` faux au-delà du
    /// TTL et le steal par un autre owner réussit (déterministe : aucun tick
    /// en jeu).
    #[tokio::test]
    async fn lease_expires_and_is_stealable_without_heartbeat() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        assert_eq!(
            store.acquire_lease("s", "A", 300, 1_000_000).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        // Aucun heartbeat : au-delà de 2× le TTL (marge large), le lease est
        // mort pour tous.
        let late = 1_001_000;
        assert!(!store.lease_live("s", "A", late).await.unwrap());
        assert_eq!(
            store.acquire_lease("s", "B", 500, late).await.unwrap(),
            LeaseAcquisition::Acquired,
            "le lease expiré doit être volable par B"
        );
    }

    /// C6-3 : plusieurs sessions indépendantes du même owner — un tick du
    /// heartbeat renouvelle TOUTES les sessions listées par `collect`.
    #[tokio::test]
    async fn heartbeat_renews_all_sessions_of_owner() {
        let store = Store::open(temp_path()).await.unwrap();
        for sid in ["s1", "s2", "s3"] {
            store.create_session(sid, "/tmp", "mock").await.unwrap();
            assert_eq!(
                store.acquire_lease(sid, "A", 500, 1_000_000).await.unwrap(),
                LeaseAcquisition::Acquired
            );
        }
        let sids: Vec<String> = vec!["s1".into(), "s2".into(), "s3".into()];
        let clock = VClock::at(1_000_000);
        let hb = lease_heartbeat(
            store.clone(),
            "A".to_owned(),
            Arc::new(move || sids.clone()),
            100,
            500,
            clock.now_fn(),
        )
        .await;

        // Tick avant l'échéance initiale (1_000_500) : les trois leases sont
        // repoussés strictement au-delà.
        clock.set(1_000_400);
        let all_renewed = wait_for(Duration::from_secs(5), || async {
            for sid in ["s1", "s2", "s3"] {
                if !lease_row(&store, sid)
                    .await
                    .is_some_and(|(_, exp)| exp > 1_000_500)
                {
                    return false;
                }
            }
            true
        })
        .await;
        assert!(all_renewed, "les 3 leases doivent être renouvelées");

        // Tous vivants à un instant postérieur au TTL initial.
        clock.set(1_000_800);
        for sid in ["s1", "s2", "s3"] {
            assert!(
                store.lease_live(sid, "A", clock.get()).await.unwrap(),
                "{sid} doit rester vivant à travers les ticks"
            );
        }
        hb.abort();
    }

    /// C6-4 : anti-cascade — le lease de S1 volé par B (échec de renew
    /// PERMANENT : la clause `owner = 'A'` ne matche plus) n'empêche pas le
    /// renouvellement de S2, saine, sur plusieurs ticks successifs.
    #[tokio::test]
    async fn heartbeat_failure_on_one_session_does_not_stop_others() {
        let store = Store::open(temp_path()).await.unwrap();
        for sid in ["s1", "s2"] {
            store.create_session(sid, "/tmp", "mock").await.unwrap();
            assert_eq!(
                store.acquire_lease(sid, "A", 500, 1_000_000).await.unwrap(),
                LeaseAcquisition::Acquired
            );
        }

        // Sans heartbeat, l'horloge saute au-delà des deux TTL (marge > 2×) :
        // B vole S1 ; S2 reste à A (personne ne la prend).
        let late = 1_002_000;
        assert_eq!(
            store.acquire_lease("s1", "B", 500, late).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        // Le heartbeat de A liste les DEUX sessions : S1 échouera à chaque
        // tick (owner = B), S2 doit continuer d'être renouvelée.
        let sids = vec!["s1".to_owned(), "s2".to_owned()];
        let clock = VClock::at(late);
        let hb = lease_heartbeat(
            store.clone(),
            "A".to_owned(),
            Arc::new(move || sids.clone()),
            100,
            500,
            clock.now_fn(),
        )
        .await;

        // S2 est renouvelée : premier tick avec now ≥ 1_002_400 → expires
        // ≥ 1_002_900, strictement au-delà du lease initial (1_000_500).
        clock.set(1_002_400);
        let s2_first_tick = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s2")
                .await
                .is_some_and(|(_, exp)| exp > 1_002_500)
        })
        .await;
        assert!(
            s2_first_tick,
            "S2 doit être renouvelée malgré l'échec de S1"
        );

        // Renouvellement SOUTENU : l'horloge avance, un nouveau tick (now
        // ≥ 1_002_700) repousse expires ≥ 1_003_200 — au moins deux ticks
        // sont donc passés avec S1 en échec permanent.
        clock.set(1_002_700);
        let s2_sustained = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s2")
                .await
                .is_some_and(|(_, exp)| exp >= 1_003_200)
        })
        .await;
        assert!(s2_sustained, "S2 doit continuer d'être renouvelée");

        // S1 n'a PAS été touchée : la row reste à B avec son expires_at
        // d'origine (l'UPDATE de A ne peut pas matcher — invariant hors
        // timing, valable quel que soit le nombre de ticks écoulés).
        let (owner, exp) = lease_row(&store, "s1")
            .await
            .expect("le lease volé de S1 existe");
        assert_eq!((owner.as_str(), exp), ("B", 1_002_500));
        assert!(!store.lease_live("s1", "A", 1_002_400).await.unwrap());
        assert!(store.lease_live("s1", "B", 1_002_400).await.unwrap());
        hb.abort();
    }

    /// C6-5 : décision « log-once » — le log ne survient qu'au 2ᵉ tick
    /// consécutif en échec ; un tick propre réarme le compteur et un nouvel
    /// échec isolé ne re-logue pas (fonction pure `heartbeat_should_log`,
    /// plus fiable qu'un abonné tracing).
    #[test]
    fn heartbeat_should_log_only_second_consecutive_failure() {
        assert!(!heartbeat_should_log(0), "pas de tick, pas de log");
        assert!(!heartbeat_should_log(1), "premier échec : silence");
        assert!(heartbeat_should_log(2), "2ᵉ échec consécutif : log");
        assert!(!heartbeat_should_log(3), "pas de spam au-delà du 2ᵉ");

        // Séquence complète échec, échec, tick propre, échec, échec : deux
        // épisodes distincts, log aux positions 2 et 5 uniquement.
        let mut consec = 0u32;
        let mut logged = Vec::new();
        for (i, ok) in [false, false, true, false, false].into_iter().enumerate() {
            if ok {
                consec = 0;
            } else {
                consec += 1;
            }
            if heartbeat_should_log(consec) {
                logged.push(i);
            }
        }
        assert_eq!(
            logged,
            vec![1, 4],
            "un log par épisode, réarmé par le tick propre"
        );
    }

    /// C6-6 : plancher temporel — tout intervalle demandé sous 100 ms est
    /// clampé (fonction pure extraite de la boucle, testée directement :
    /// aucun timing réel à mesurer).
    #[test]
    fn heartbeat_interval_floor_is_100ms() {
        assert_eq!(heartbeat_interval_ms(0), 100);
        assert_eq!(heartbeat_interval_ms(1), 100);
        assert_eq!(heartbeat_interval_ms(99), 100);
        assert_eq!(heartbeat_interval_ms(100), 100, "la borne exacte passe");
        assert_eq!(heartbeat_interval_ms(250), 250, "au-dessus : inchangé");
        // L'intervalle de production (10 s, cf. LEASE_HEARTBEAT_MS) n'est pas
        // clampé.
        assert_eq!(heartbeat_interval_ms(10_000), 10_000);
    }

    /// C6-7 : récupération après retour du store — le lease de A volé par B,
    /// puis le lease de B expiré à son tour : A ré-acquiert (steal d'un
    /// expiré) et son renew redevient effectif (plus d'échecs).
    #[tokio::test]
    async fn heartbeat_recovers_after_lease_stolen_then_reacquired() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        let clock = VClock::at(1_000_000);
        assert_eq!(
            store
                .acquire_lease("s", "A", 300, clock.get())
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );
        let hb = lease_heartbeat(
            store.clone(),
            "A".to_owned(),
            Arc::new(|| vec!["s".to_owned()]),
            100,
            300,
            clock.now_fn(),
        )
        .await;

        // Le lease de A expire, B le vole (déterministe).
        clock.set(1_001_000);
        assert_eq!(
            store.acquire_lease("s", "B", 300, 1_001_000).await.unwrap(),
            LeaseAcquisition::Acquired
        );
        // L'échec de A est réel et stable : son renew ne matche plus.
        clock.set(1_001_400);
        assert!(!store.renew_lease("s", "A", 300, clock.get()).await.unwrap());

        // Le lease de B expire à son tour : A re-acquiert (owner différent,
        // expiré → steal autorisé).
        clock.set(1_002_000);
        assert_eq!(
            store.acquire_lease("s", "A", 300, 1_002_000).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        // Le heartbeat retrouve un renew effectif : `expires_at` repousse
        // strictement au-delà de 1_002_300 (posé par le re-acquire).
        clock.set(1_002_100);
        let renewed = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s")
                .await
                .is_some_and(|(_, exp)| exp > 1_002_300)
        })
        .await;
        assert!(renewed, "le renew de A doit redevenir effectif");
        assert!(
            store.renew_lease("s", "A", 300, 1_002_200).await.unwrap(),
            "le renew direct de A confirme la reprise"
        );
        hb.abort();
    }

    /// C6-8 : owner vivant jamais volé — tant que A renouvelle, chaque
    /// tentative d'acquisition de B échoue (`HeldByOther`), y compris APRÈS
    /// l'échéance initiale du lease (le renouvellement l'a repoussée).
    #[tokio::test]
    async fn heartbeat_renewal_prevents_steal_by_other() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        let clock = VClock::at(1_000_000);
        assert_eq!(
            store
                .acquire_lease("s", "A", 500, clock.get())
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );
        let hb = lease_heartbeat(
            store.clone(),
            "A".to_owned(),
            Arc::new(|| vec!["s".to_owned()]),
            100,
            500,
            clock.now_fn(),
        )
        .await;

        // Pendant la validité du lease initial : refusé, sans même attendre
        // un tick (déterministe).
        for t in [1_000_100, 1_000_200, 1_000_300] {
            assert_eq!(
                store.acquire_lease("s", "B", 500, t).await.unwrap(),
                LeaseAcquisition::HeldByOther,
                "tentative de B à {t}"
            );
        }

        // Le heartbeat a repoussé l'échéance : B réessaie alors À UN INSTANT
        // POSTÉRIEUR à l'échéance initiale (1_000_500) — toujours refusé,
        // car le premier renouvellement (now ≥ 1_000_400) a posé
        // expires ≥ 1_000_900.
        clock.set(1_000_400);
        let renewed = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s")
                .await
                .is_some_and(|(_, exp)| exp > 1_000_500)
        })
        .await;
        assert!(renewed, "le heartbeat doit avoir repoussé l'échéance");
        assert_eq!(
            store.acquire_lease("s", "B", 500, 1_000_600).await.unwrap(),
            LeaseAcquisition::HeldByOther,
            "le lease renouvelé n'est pas volable"
        );
        hb.abort();
    }

    /// C6-9 : simultanéité — deux heartbeats concurrents sur des sessions
    /// distinctes (même owner, même horloge) se renouvellent sans se gêner.
    #[tokio::test]
    async fn heartbeat_concurrent_tasks_on_distinct_sessions() {
        let store = Store::open(temp_path()).await.unwrap();
        for sid in ["s1", "s2"] {
            store.create_session(sid, "/tmp", "mock").await.unwrap();
            assert_eq!(
                store.acquire_lease(sid, "A", 500, 1_000_000).await.unwrap(),
                LeaseAcquisition::Acquired
            );
        }
        let clock = VClock::at(1_000_000);
        let hb1 = lease_heartbeat(
            store.clone(),
            "A".to_owned(),
            Arc::new(|| vec!["s1".to_owned()]),
            100,
            500,
            clock.now_fn(),
        )
        .await;
        let hb2 = lease_heartbeat(
            store.clone(),
            "A".to_owned(),
            Arc::new(|| vec!["s2".to_owned()]),
            100,
            500,
            clock.now_fn(),
        )
        .await;

        clock.set(1_000_400);
        let both = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s1")
                .await
                .is_some_and(|(_, exp)| exp > 1_000_500)
                && lease_row(&store, "s2")
                    .await
                    .is_some_and(|(_, exp)| exp > 1_000_500)
        })
        .await;
        assert!(both, "les deux heartbeats doivent renouveler");

        clock.set(1_000_800);
        for sid in ["s1", "s2"] {
            assert!(
                store.lease_live(sid, "A", clock.get()).await.unwrap(),
                "{sid} doit rester vivant"
            );
        }
        hb1.abort();
        hb2.abort();
    }

    // ------------------------------------------------------------------------
    // C14 : matrice crash recovery (états fabriqués via les API publiques du
    // store, comme les tests recovery existants ; les statuts terminaux
    // `completed`/`failed`/`denied`/`cancelled` ne sont jamais réécrits).
    // ------------------------------------------------------------------------

    /// Instantané d'état d'une session pour les comparaisons d'idempotence
    /// (C14-5/9) : messages, tool-calls, tours ouverts, stop_reason par tour.
    async fn session_snapshot(
        store: &Store,
        sid: &str,
        turns: &[&str],
    ) -> (
        Vec<StoredMessage>,
        Vec<ToolCallRow>,
        Vec<String>,
        Vec<Option<String>>,
    ) {
        let mut reasons = Vec::new();
        for t in turns {
            reasons.push(store.turn_stop_reason(t).await.unwrap());
        }
        (
            store.load_messages(sid).await.unwrap(),
            store.load_tool_calls(sid).await.unwrap(),
            store.in_progress_turns(sid).await.unwrap(),
            reasons,
        )
    }

    /// C14-1 : crash pendant la génération modèle — tour ouvert, AUCUN
    /// message assistant ni tool-call : la reprise ferme le tour en
    /// `cancelled` sans rien toucher d'autre, le message user est préservé.
    #[tokio::test]
    async fn recover_crash_during_model_generation() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "user",
                "la question",
                None,
            )
            .await
            .unwrap();

        let report = store.recover_session("s", "B", 1_000_000).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 1,
                tool_calls_failed: 0
            },
            "rien à clore côté outils"
        );
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert!(store.in_progress_turns("s").await.unwrap().is_empty());
        assert!(
            store.open_tool_calls("s").await.unwrap().is_empty(),
            "aucun tool-call n'a existé : rien n'est fabriqué"
        );

        // Le message user est intact, aucune insertion parasite.
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(msgs.len(), 1, "historique inchangé : {msgs:?}");
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].content, "la question");
    }

    /// C14-2 : crash AVANT la persistance du batch tool_calls — l'assistant
    /// porte N = 2 calls, zéro row tool_calls, zéro message tool : la reprise
    /// ferme le tour et répare l'historique avec UNE réponse synthétique par
    /// call (texte terminal « effet incertain »). La cohérence provider-safe
    /// de la projection est vérifiée côté nexum-core (codec).
    #[tokio::test]
    async fn recover_crash_before_tool_batch_persisted() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs"), ("c2", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        // Aucune row tool_calls, aucun message tool : crash avant le batch.

        let report = store.recover_session("s", "B", 1_000_000).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 1,
                tool_calls_failed: 0
            }
        );
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );

        // L'historique compte exactement une réponse par call, au texte
        // terminal « effet incertain », toutes après l'assistant.
        let msgs = store.load_messages("s").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 2, "une réponse par call : {tools:?}");
        for (tc, m) in [("c1", tools[0]), ("c2", tools[1])] {
            let v: serde_json::Value = serde_json::from_str(&m.content).unwrap();
            assert_eq!(v["tool_call_id"], tc);
            assert_eq!(
                v["text"],
                "exécution interrompue (crash) ; effet externe incertain"
            );
            assert!(m.seq > seq, "après l'assistant (seq {seq})");
        }
        assert!(tools[0].seq < tools[1].seq, "seq croissants");
    }

    /// C14-3 : crash en MILIEU de batch — c1 `completed` avec résultat
    /// validé, c2 `in_progress`, aucun message tool : le résultat de c1 est
    /// préservé tel quel (perte zéro), c2 est clos `failed` (« état
    /// incertain » côté shell), et l'historique offre 2 réponses.
    #[tokio::test]
    async fn recover_mid_batch_completed_result_is_kept() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "shell"), ("c2", "shell")]),
                Some("mock"),
            )
            .await
            .unwrap();
        // c1 a fini (résultat persisté), c2 est resté ouvert ; aucun message
        // tool : crash avant la fin du batch.
        store
            .record_tool_call("c1", "s", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("RÉSULTAT C1 VALIDÉ"))
            .await
            .unwrap();
        store
            .record_tool_call("c2", "s", "t1", 2, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        let report = store.recover_session("s", "B", 1_000_000).await.unwrap();
        assert_eq!(report.tool_calls_failed, 1, "c2 seul est clos");

        // Rows : c1 INTACT (statut terminal jamais réécrit), c2 `failed` avec
        // le texte shell « état incertain ».
        let calls = store.load_tool_calls("s").await.unwrap();
        let c1 = calls.iter().find(|c| c.id == "c1").unwrap();
        let c2 = calls.iter().find(|c| c.id == "c2").unwrap();
        assert_eq!(c1.status, "completed");
        assert_eq!(c1.result.as_deref(), Some("RÉSULTAT C1 VALIDÉ"));
        assert_eq!(c2.status, "failed");
        assert_eq!(
            c2.result.as_deref(),
            Some("état incertain (lancé, résultat inconnu)")
        );

        // Historique : 2 réponses — le résultat validé de c1 prime, c2 porte
        // le texte terminal.
        let msgs = store.load_messages("s").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 2, "une réponse par call : {tools:?}");
        let v1: serde_json::Value = serde_json::from_str(&tools[0].content).unwrap();
        assert_eq!(v1["tool_call_id"], "c1");
        assert_eq!(v1["text"], "RÉSULTAT C1 VALIDÉ", "perte zéro côté c1");
        let v2: serde_json::Value = serde_json::from_str(&tools[1].content).unwrap();
        assert_eq!(v2["tool_call_id"], "c2");
        assert_eq!(
            v2["text"],
            "exécution interrompue (crash) ; effet externe incertain"
        );
    }

    /// C14-4 : crash après la fin d'un outil (réponse c1 déjà persistée) mais
    /// avant la fin du batch — la réponse synthétique de c2 s'insère en `seq`
    /// strictement croissant APRÈS l'existant, sans réordonner l'historique.
    #[tokio::test]
    async fn recover_appends_synthetic_in_seq_order() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "fs"), ("c2", "fs")]),
                Some("mock"),
            )
            .await
            .unwrap();
        let seq = store.next_seq("s").await.unwrap();
        let seq_c1 = seq;
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "tool",
                &tool_json("c1", "réponse c1"),
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "read", "completed", "{}", "none")
            .await
            .unwrap();
        store
            .record_tool_call("c2", "s", "t1", 2, "read", "in_progress", "{}", "none")
            .await
            .unwrap();

        store.recover_session("s", "B", 1_000_000).await.unwrap();

        // Les seq de messages restent strictement croissants et la réponse
        // synthétique de c2 arrive APRÈS la réponse existante de c1.
        let seqs = store.message_seqs("s").await.unwrap();
        assert!(
            seqs.windows(2).all(|w| w[0] < w[1]),
            "seq strictement croissants : {seqs:?}"
        );
        let msgs = store.load_messages("s").await.unwrap();
        let tools: Vec<&StoredMessage> = msgs.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(
            tools.len(),
            2,
            "réponse existante + synthétique : {tools:?}"
        );
        assert_eq!(tools[0].seq, seq_c1, "la réponse existante garde sa place");
        let v: serde_json::Value = serde_json::from_str(&tools[0].content).unwrap();
        assert_eq!(v["tool_call_id"], "c1");
        assert_eq!(v["text"], "réponse c1", "jamais réécrite");
        assert!(tools[1].seq > seq_c1, "la synthétique suit l'existant");
        let v: serde_json::Value = serde_json::from_str(&tools[1].content).unwrap();
        assert_eq!(v["tool_call_id"], "c2");
    }

    /// C14-5 : recovery exécuté deux fois (session puis orphans) — les
    /// statuts `completed` ne sont JAMAIS réécrits et l'état complet
    /// (messages, tool-calls, tours) est identique après chaque passe
    /// supplémentaire : idempotence intégrale, messages compris.
    #[tokio::test]
    async fn recover_repeated_passes_never_rewrite_completed() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "shell"), ("c2", "shell")]),
                Some("mock"),
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("RÉSULTAT C1 VALIDÉ"))
            .await
            .unwrap();
        store
            .record_tool_call("c2", "s", "t1", 2, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        // Passe 1 : répare (c2 → failed, réponse synthétique pour c2).
        store.recover_session("s", "B", 1_000_000).await.unwrap();
        let snap1 = session_snapshot(&store, "s", &["t1"]).await;

        // Passe 2 puis 3 : strictement rien ne change.
        store.recover_session("s", "B", 1_000_001).await.unwrap();
        assert_eq!(
            session_snapshot(&store, "s", &["t1"]).await,
            snap1,
            "le 2ᵉ recover ne réécrit rien"
        );
        let report = store.recover_orphans("B", 1_000_002).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery::default(),
            "plus aucun orphelin à reprendre"
        );
        assert_eq!(
            session_snapshot(&store, "s", &["t1"]).await,
            snap1,
            "le recover_orphans ne réécrit rien"
        );

        // Le résultat terminé reste identique mot pour mot.
        let calls = store.load_tool_calls("s").await.unwrap();
        let c1 = calls.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!(c1.status, "completed");
        assert_eq!(c1.result.as_deref(), Some("RÉSULTAT C1 VALIDÉ"));
    }

    /// C14-6 : reprise après fermeture inattendue — deux tours dans la
    /// session (un clos proprement, un ouvert) : la reprise ne touche QU'AU
    /// tour ouvert, le tour clos garde son stop_reason d'origine.
    #[tokio::test]
    async fn recover_only_touches_the_open_turn() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        // Tour 1 : clos proprement.
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "user",
                "première question",
                None,
            )
            .await
            .unwrap();
        store.end_turn("t1", "end_turn").await.unwrap();
        // Tour 2 : resté ouvert par le crash.
        store.begin_turn("t2", "s").await.unwrap();
        store
            .record_tool_call("tc1", "s", "t2", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        let report = store.recover_session("s", "B", 1_000_000).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 1,
                tool_calls_failed: 1
            },
            "seul le tour ouvert est compté"
        );

        // Tour clos : stop_reason d'origine intact.
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("end_turn"),
            "le tour clos proprement n'est pas retouché"
        );
        // Tour ouvert : fermé `cancelled`, tool clos `failed`.
        assert_eq!(
            store.turn_stop_reason("t2").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert!(store.in_progress_turns("s").await.unwrap().is_empty());
        let calls = store.load_tool_calls("s").await.unwrap();
        let tc1 = calls.iter().find(|c| c.id == "tc1").unwrap();
        assert_eq!(tc1.status, "failed");
        // L'historique du tour clos est intact.
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "première question");
    }

    /// C14-7 : double écrivain après expiration et reprise de lease — B
    /// reprend la session (tour → `cancelled`, tool → `failed`) puis le
    /// zombie A tente `finish_tool_call` et `end_turn` : erreurs TYPÉES
    /// (`ToolCallAlreadyClosed` / `TurnAlreadyClosed`, pas d'erreur SQL) et
    /// aucune écriture tardive n'écrase les statuts posés par la reprise
    /// (statuts terminaux immuables).
    #[tokio::test]
    async fn recover_zombie_writer_hits_terminal_errors() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "user",
                "la question",
                None,
            )
            .await
            .unwrap();
        store
            .record_tool_call("tc1", "s", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();
        // Le lease de A a expiré (posé 2 s avant `now`, TTL 1 s).
        assert_eq!(
            store
                .acquire_lease("s", "A", 1_000, 1_000_000 - 2_000)
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );

        // B reprend (le lease expiré est volé dans la transaction).
        let report = store.recover_session("s", "B", 1_000_000).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 1,
                tool_calls_failed: 1
            }
        );

        // Le zombie A écrit tardivement : refus typé des deux fois.
        let err = store
            .finish_tool_call("tc1", "completed", Some("écriture tardive"))
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::ToolCallAlreadyClosed(_)),
            "erreur : {err:?}"
        );
        let err = store.end_turn("t1", "end_turn").await.unwrap_err();
        assert!(
            matches!(err, Error::TurnAlreadyClosed(_)),
            "erreur : {err:?}"
        );

        // Les statuts posés par la reprise sont intacts (jamais écrasés).
        let calls = store.load_tool_calls("s").await.unwrap();
        let tc1 = calls.iter().find(|c| c.id == "tc1").unwrap();
        assert_eq!(tc1.status, "failed");
        assert_eq!(
            tc1.result.as_deref(),
            Some("état incertain (lancé, résultat inconnu)"),
            "le résultat de recovery n'est pas remplacé par l'écriture tardive"
        );
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert!(store.lease_live("s", "B", 1_000_000).await.unwrap());
    }

    /// C14-8 : écriture tardive par l'ancien owner (MESSAGES) — après la
    /// reprise de B, le zombie A append un message tool : `append_message`
    /// alloue un `seq` neuf (la contrainte UNIQUE(session_id, seq) n'est pas
    /// heurtée), la réponse synthétique de reprise reste en place et les
    /// statuts terminaux sont intacts.
    ///
    /// Limite DOCUMENTÉE (le lease n'est pas une authentification) : l'écriture
    /// tardive est POSSIBLE — elle s'ajoute en fin d'historique, jamais
    /// destructive : elle ne réécrit ni ne supprime rien, et la projection
    /// reste structurellement cohérente (chaque réponse porte un
    /// `tool_call_id` correct ; le doublon sémantique de réponse pour c1 est
    /// la limite assumée, vérifiée aussi côté codec nexum-core).
    #[tokio::test]
    async fn recover_late_message_appends_without_destroying_recovery() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "user",
                "la question",
                None,
            )
            .await
            .unwrap();
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "shell")]),
                Some("mock"),
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        // B reprend : c1 → failed, réponse synthétique insérée pour c1.
        store.recover_session("s", "B", 1_000_000).await.unwrap();
        let after_recovery = store.load_messages("s").await.unwrap();

        // Écriture tardive du zombie A : ajouté avec un `seq` neuf alloué
        // par `next_seq` — ni erreur SQL, ni écrasement.
        let seq = store.next_seq("s").await.unwrap();
        store
            .append_message(
                &format!("s-m-{seq}"),
                "s",
                "t1",
                seq,
                "tool",
                &tool_json("c1", "écriture tardive A"),
                None,
            )
            .await
            .unwrap();

        // La reprise n'a pas été détruite : les rows d'avant l'écriture
        // tardive sont toutes encore là, à leur place.
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(
            &msgs[..after_recovery.len()],
            after_recovery.as_slice(),
            "les écritures de reprise sont intactes, la tardive s'ajoute après"
        );
        let late = msgs.last().unwrap();
        let v: serde_json::Value = serde_json::from_str(&late.content).unwrap();
        assert_eq!(v["tool_call_id"], "c1");
        assert_eq!(v["text"], "écriture tardive A");

        // Seq strictement croissants (projection ordonnée préservée).
        let seqs = store.message_seqs("s").await.unwrap();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq : {seqs:?}");

        // Statuts terminaux intacts.
        let calls = store.load_tool_calls("s").await.unwrap();
        let c1 = calls.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!(c1.status, "failed");
        assert_eq!(
            c1.result.as_deref(),
            Some("état incertain (lancé, résultat inconnu)")
        );
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
    }

    /// C14-9 : reprise répétée — `recover_orphans` et `recover_session`
    /// alternés sur 4 passes : après la 2ᵉ, l'état complet des deux sessions
    /// est stable (aucune passe ne change plus rien).
    #[tokio::test]
    async fn recover_alternating_passes_reach_stable_state() {
        let store = Store::open(temp_path()).await.unwrap();
        // S1 : crash en milieu de batch (c1 complété, c2 ouvert).
        store.create_session("s1", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s1").await.unwrap();
        let seq = store.next_seq("s1").await.unwrap();
        store
            .append_message(
                &format!("s1-m-{seq}"),
                "s1",
                "t1",
                seq,
                "assistant",
                &assistant_json(&[("c1", "shell"), ("c2", "shell")]),
                Some("mock"),
            )
            .await
            .unwrap();
        store
            .record_tool_call("c1", "s1", "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();
        store
            .finish_tool_call("c1", "completed", Some("RÉSULTAT C1 VALIDÉ"))
            .await
            .unwrap();
        store
            .record_tool_call("c2", "s1", "t1", 2, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();
        // S2 : crash pendant la génération modèle.
        store.create_session("s2", "/tmp", "mock").await.unwrap();
        store.begin_turn("t2", "s2").await.unwrap();
        let seq = store.next_seq("s2").await.unwrap();
        store
            .append_message(
                &format!("s2-m-{seq}"),
                "s2",
                "t2",
                seq,
                "user",
                "la question",
                None,
            )
            .await
            .unwrap();

        // Passe 1 (orphans) : les deux sessions sont réparées.
        let report = store.recover_orphans("B", 1_000_000).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 2,
                turns_closed: 2,
                tool_calls_failed: 1
            }
        );

        // Passe 2 (session) : plus rien à faire.
        let r = store.recover_session("s1", "B", 1_000_001).await.unwrap();
        assert_eq!(
            r,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 0,
                tool_calls_failed: 0
            }
        );
        let r = store.recover_session("s2", "B", 1_000_001).await.unwrap();
        assert_eq!(
            r,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 0,
                tool_calls_failed: 0
            }
        );
        let snap1 = session_snapshot(&store, "s1", &["t1"]).await;
        let snap2 = session_snapshot(&store, "s2", &["t2"]).await;

        // Passe 3 (orphans) : plus aucun candidat, état inchangé.
        let report = store.recover_orphans("B", 1_000_002).await.unwrap();
        assert_eq!(report, OrphanRecovery::default());
        assert_eq!(session_snapshot(&store, "s1", &["t1"]).await, snap1);
        assert_eq!(session_snapshot(&store, "s2", &["t2"]).await, snap2);

        // Passe 4 (session) : idem, état inchangé.
        store.recover_session("s1", "B", 1_000_003).await.unwrap();
        store.recover_session("s2", "B", 1_000_003).await.unwrap();
        assert_eq!(session_snapshot(&store, "s1", &["t1"]).await, snap1);
        assert_eq!(session_snapshot(&store, "s2", &["t2"]).await, snap2);
    }
}
