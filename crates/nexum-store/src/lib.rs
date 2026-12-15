//! nexum-store — SQLite (WAL), migrations, async facade (M0).
//!
//! Single source of truth for the harness state (spec §6). All methods are
//! async: `rusqlite` calls (synchronous) are executed exclusively inside
//! `spawn_blocking`, never on the async path (spec §1.4). The `Mutex` is
//! only held inside `spawn_blocking`, therefore never across an `await`.
//!
//! [`redact`] exposes the shared redaction filter (spec §10.3, rule 6);
//! [`CATALOG_VERSION`] and [`family_names`] make the catalog traceable.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

mod redact;
mod schema;

pub use redact::{CATALOG_VERSION, contains_secret, family_names, redact};

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, TransactionBehavior, params};
use tokio::sync::Mutex;

/// Store errors.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// SQLite error.
    #[error("erreur sqlite : {0}")]
    Sql(#[from] rusqlite::Error),
    /// I/O error (creation of the database folder).
    #[error("erreur d'E/S : {0}")]
    Io(#[from] std::io::Error),
    /// Blocked task interrupted.
    #[error("tâche du store interrompue : {0}")]
    Join(#[from] tokio::task::JoinError),
    /// Resource not found.
    #[error("ressource introuvable : {0}")]
    NotFound(String),
    /// Query refused (the `sql` tool is read-only, spec §10.2).
    #[error("requête refusée : {0}")]
    InvalidQuery(String),
    /// Turn already closed (`ended_at` non NULL): double close, typically
    /// after a resume (NX-FU-01).
    #[error("tour déjà clos : {0}")]
    TurnAlreadyClosed(String),
    /// Tool call already closed (final status written): double close,
    /// typically after a resume (NX-FU-01).
    #[error("tool-call déjà clos : {0}")]
    ToolCallAlreadyClosed(String),
}

/// Store result type.
pub type Result<T> = std::result::Result<T, Error>;

/// Unix timestamp in milliseconds (`*_at` columns).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Process identity: `{pid}-{16hex}` (nanos + pid,
/// `uuid_like()` pattern), stable for the life of the process (OnceLock).
#[must_use]
pub fn process_owner() -> String {
    static OWNER: OnceLock<String> = OnceLock::new();
    OWNER
        .get_or_init(|| {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
                .hash(&mut hasher);
            std::process::id().hash(&mut hasher);
            let h = hasher.finish();
            format!("{}-{h:016x}", std::process::id())
        })
        .clone()
}

/// Default lease lifetime (60 s); renewal recommended every
/// 10 s ([`LEASE_HEARTBEAT_MS`]).
pub const LEASE_TTL_MS: u64 = 60_000;

/// Recommended renewal period for leases.
pub const LEASE_HEARTBEAT_MS: u64 = 10_000;

/// Floor of the lease TTL (100 ms) — against runaway rotation.
const LEASE_TTL_MIN_MS: u64 = 100;
/// Ceiling of the lease TTL (1 h).
const LEASE_TTL_MAX_MS: u64 = 3_600_000;

/// Clamps the lease TTL within [`LEASE_TTL_MIN_MS`]…[`LEASE_TTL_MAX_MS`]
/// (pure function — tested directly, env is shared by the process).
#[must_use]
fn clamp_ttl(ttl_ms: u64) -> u64 {
    ttl_ms.clamp(LEASE_TTL_MIN_MS, LEASE_TTL_MAX_MS)
}

/// Effective TTL: test/operational override `NEXUM_LEASE_TTL_MS` (u64)
/// bounded by [`clamp_ttl`] (100 ms…1 h), otherwise [`LEASE_TTL_MS`]. An
/// invalid value (non-numeric, negative) falls back to the default.
#[must_use]
pub fn lease_ttl_ms() -> u64 {
    std::env::var("NEXUM_LEASE_TTL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(clamp_ttl)
        .unwrap_or(LEASE_TTL_MS)
}

/// Outcome of a session lease acquisition (NX-FU-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseAcquisition {
    /// Lease acquired (or re-acquired by its owner).
    Acquired,
    /// Another owner still holds a valid lease.
    HeldByOther,
}

/// Orphan recovery counters (NX-FU-01).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrphanRecovery {
    /// Sessions resumed (lease acquired + actives closed).
    pub sessions: usize,
    /// Open turns closed as `cancelled`.
    pub turns_closed: usize,
    /// Open tool calls marked `failed`.
    pub tool_calls_failed: usize,
}

/// Converts a SQLite value to JSON (for the `sql` tool).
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

/// Stored message (engine read view).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    /// Message identifier.
    pub id: String,
    /// Ordering sequence within the session.
    pub seq: i64,
    /// Role (`system`, `user`, `assistant`, `tool`).
    pub role: String,
    /// Text content (tool arguments/results are encoded in it).
    pub content: String,
    /// Producing model (assistant messages).
    pub model: Option<String>,
}

/// Budget of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetRow {
    /// Turn ceiling.
    pub max_turns: i64,
    /// Token ceiling (turn + tools cumulative).
    pub max_tokens: i64,
    /// Duration ceiling (milliseconds).
    pub max_duration_ms: i64,
    /// Turns consumed.
    pub spent_turns: i64,
    /// Tokens consumed.
    pub spent_tokens: i64,
    /// Start of the budget window (Unix ms).
    pub started_at: i64,
}

/// Stored tool call (read view for replay, NX-012).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRow {
    /// Stable identifier of the call.
    pub id: String,
    /// Ordering sequence within the session.
    pub seq: i64,
    /// Family (`read`, `edit`, `execute`, ...).
    pub kind: String,
    /// Final status (`completed`, `failed`, `denied`, `cancelled`).
    pub status: String,
    /// JSON arguments.
    pub args: String,
    /// Result (redacted + truncated).
    pub result: Option<String>,
}

/// Raw KPI counters (M5, spec §11 / `NX-075`) — feeds `nexum audit`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KpiCounts {
    /// Total number of turns.
    pub total_turns: u64,
    /// `verified` turns.
    pub verified: u64,
    /// `end_turn` turns.
    pub end_turn: u64,
    /// `budget` turns.
    pub budget: u64,
    /// `cancelled` turns.
    pub cancelled: u64,
    /// In-progress turns (`ended_at IS NULL`).
    pub in_progress: u64,
    /// Tokens consumed (sum of `budgets.spent_tokens`).
    pub total_tokens: u64,
    /// Number of compactions.
    pub total_compactions: u64,
}

/// Swarm member (spec §7.4): child ACP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRow {
    /// Member identifier.
    pub id: String,
    /// Unique name (target of the board `@<name>`).
    pub name: String,
    /// Role: `coordinator|worker|verifier|monitor`.
    pub role: String,
    /// Own model (optional).
    pub model: Option<String>,
    /// State: `active|waiting|sleeping|killed|quota_paused`.
    pub status: String,
    /// Worktree (NULL = shared workspace).
    pub worktree: Option<String>,
}

/// Board post (spec §7.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardPostRow {
    /// Post identifier.
    pub id: String,
    /// Author (member name).
    pub author: String,
    /// Target: `@all` or `@<member>`.
    pub target: String,
    /// Type: `msg|brief|progress|question|notice`.
    pub kind: String,
    /// Content.
    pub body: String,
    /// Timestamp (ms).
    pub created_at: i64,
}

/// File lock (spec §7.4.1): TTL 30 min.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLockRow {
    /// Locked relative path.
    pub path: String,
    /// Owner (member id).
    pub owner: String,
    /// Root session of the swarm.
    pub session_id: String,
    /// Acquisition (ms).
    pub acquired_at: i64,
    /// Expiration (ms).
    pub expires_at: i64,
}

/// Worktree of a member (spec §7.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRow {
    /// Path of the worktree.
    pub path: String,
    /// Member working in it (NULL = potential orphan).
    pub member_id: Option<String>,
    /// State of the member (NULL if absent).
    pub member_status: Option<String>,
}

/// Tool call still open (resume, spec §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenToolCall {
    /// Call identifier.
    pub id: String,
    /// Sequence.
    pub seq: i64,
    /// Family.
    pub kind: String,
    /// Status (`pending`, `in_progress`).
    pub status: String,
    /// Effect path: `none|fs|shell|external`.
    pub side_effect: String,
}

/// Persisted permission rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRuleRow {
    /// Scope: `shell`, `fs:write`, `fs:edit`, ...
    pub scope: String,
    /// JSON pattern (e.g. `{"command_prefix":"git "}`); `{}` = whole scope.
    pub rule: String,
    /// Decision: `allow` or `deny`.
    pub decision: String,
}

/// Workspace semantic memory (NX-042).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRow {
    /// Stable key (short title of the memory).
    pub key: String,
    /// Content (injected at the start of the turn).
    pub content: String,
    /// Last use (LRU ordering).
    pub last_used_at: i64,
}

/// Recorded compaction (spec §6, `compactions` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionRow {
    /// Identifier (`c-<seq>`).
    pub id: String,
    /// Ordering sequence within the session.
    pub seq: i64,
    /// Trigger: `warn|auto|hard|manual`.
    pub trigger: String,
    /// Input tokens at the time of the compaction.
    pub input_tokens: i64,
    /// Produced summary (structured snapshot).
    pub summary: String,
    /// Number of queue messages kept.
    pub retained: i64,
}

/// Allocation of the next `seq` of a session: upsert + `RETURNING` in the
/// same operation (atomic, NX-009). Single source of the statement —
/// used by [`Store::next_seq`] (async facade) and by the history repair in
/// the resume transaction (C2).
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

/// Store: SQLite database in WAL, access only via the async facade.
///
/// A single connection, a single writer at a time: this is what guarantees
/// the total order of writes (`seq`, spec §6).
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Opens (or creates) the database at the given path, enables WAL and applies the migrations.
    pub async fn open(path: impl AsRef<Path> + Send) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        tokio::task::spawn_blocking(move || Self::open_sync(&path)).await?
    }

    /// Executes `f` on the connection, in a blocking task.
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

    /// Creates a session.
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

    /// Stored working directory of the session (`session/load`
    /// rehydration, NX-FU-01): the store is authoritative.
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

    /// Indicates whether a session exists.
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

    /// Starts a turn on a session.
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

    /// Ends a turn with its stop reason.
    ///
    /// Conditional (`ended_at IS NULL`): a turn already closed (resume,
    /// NX-FU-01) cannot be re-closed — [`Error::TurnAlreadyClosed`]
    /// distinguishes "already closed" from "nonexistent".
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

    /// Stop reason of an ended turn (`None` if it is still in progress).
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

    /// Turns of a session still in progress (`ended_at` NULL).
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

    /// Next `seq` of the session (messages, tool_calls, compactions —
    /// strictly increasing and unique). The sole writer is the engine
    /// (spec §6, NX-009); the allocation is **atomic** (upsert +
    /// `RETURNING` in the same operation), therefore safe in parallel.
    pub async fn next_seq(&self, session_id: &str) -> Result<i64> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let seq: i64 = conn.query_row(NEXT_SEQ_SQL, params![session_id], |r| r.get(0))?;
            Ok(seq)
        })
        .await
    }

    /// Appends a message (the `id` is provided by the engine).
    ///
    /// Content redacted at the boundary (P0-G) — idempotent with the
    /// redaction already done on the engine side.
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

    /// History of a session, in ascending `seq` order.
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

    /// Records a tool call (initial status, before execution).
    ///
    /// Arguments redacted at the boundary (P0-G) — idempotent with the
    /// redaction already done on the engine side.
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

    /// Final status of a tool call (NX-010: always a final status).
    ///
    /// Conditional (status `pending`/`in_progress`): a tool call already
    /// closed (resume, NX-FU-01) cannot be re-closed —
    /// [`Error::ToolCallAlreadyClosed`] distinguishes "already closed" from
    /// "nonexistent".
    ///
    /// Result redacted at the boundary (P0-G) — idempotent with the
    /// redaction already done on the engine side.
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

    /// Tool calls of a session, in ascending `seq` order (replay, NX-012).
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

    /// Budget of a session (rule 7: the canonical values live in
    /// `nexum-compact`; here, only storage and bookkeeping).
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

    /// Current budget (ceilings + spending).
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

    /// Increments the budget spending (additive semantics, P0-B).
    ///
    /// `turns` and `tokens` are **deltas** (one delta per iteration for
    /// the engine), never running totals: the received values are added to
    /// the existing counters (`spent_turns += turns`, `spent_tokens += tokens`).
    /// Two successive bumps with `d1` then `d2` give `spent_tokens =
    /// d1 + d2`; a following turn keeps adding, without reset.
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

    /// Permission rules of a session (+ global rules, `session_id` NULL).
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

    /// Adds a permission rule (survives restart, NX-032).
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

    /// Writes (or updates) a workspace memory; the LRU retention is
    /// applied in the same operation: beyond `max_memories`, the oldest
    /// (by `last_used_at`) are evicted (NX-042, Q6: N max + LRU).
    /// Returns the number of evictions.
    ///
    /// Content redacted at the boundary (P0-G) — idempotent with the
    /// redaction already done on the engine side.
    pub async fn remember_lru(&self, key: &str, content: &str, max_memories: i64) -> Result<usize> {
        let (key, content) = (key.to_owned(), redact(content));
        self.with_conn(move |conn| {
            let now = now_ms();
            // `last_used_at` strictly increasing (max(now, previous+1)):
            // the LRU order is deterministic even for writes in the same
            // millisecond (no clock-cadence ambiguity).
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

    /// Memories of the workspace, most recent first (injection at the
    /// start of the turn, NX-042).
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

    /// Records a compaction (the `seq` is the retention boundary).
    ///
    /// Summary redacted at the boundary (P0-G) — idempotent with the
    /// redaction already done on the engine side.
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
            insert_compaction_trace(
                conn,
                &session_id,
                seq,
                &trigger,
                input_tokens,
                &summary,
                retained,
            )
        })
        .await
    }

    /// Latest compaction of the session (the greatest `seq`).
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

    /// History of a session's compactions, in ascending `seq` order.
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

    /// Applies a compaction **atomically** (C9): removal of the
    /// summarized prefix, insertion of the `compaction` message at the boundary
    /// and trace into `compactions` in **a single transaction** — a crash
    /// between the writes can no longer leave a lost prefix without summary,
    /// nor a summary without trace (wrong KPI, wrong `previous_summary`). On
    /// failure, the transaction is rolled back: the previous history is
    /// kept intact.
    ///
    /// Same columns and same identifiers as the historical path
    /// (`append_message` + `record_compaction`): message and trace id
    /// `{sid}-c-{seq}`, content redacted at the boundary (P0-G, redaction
    /// idempotent with the one already done on the engine side).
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
            // 1. The prefix (boundary included) leaves the context.
            tx.execute(
                "DELETE FROM messages WHERE session_id = ?1 AND seq <= ?2",
                params![session_id, boundary_seq],
            )?;
            // 2. The summary takes its place at the boundary (stable seq,
            //    stable prefix; projected as a system message by `stored_to_chat`).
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
            // 3. The trace (same columns as `record_compaction`).
            insert_compaction_trace(
                &tx,
                &session_id,
                boundary_seq,
                &trigger,
                input_tokens,
                &summary,
                retained,
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Consecutive compaction failure counter (breakers NX-049):
    /// the state persists and **survives a crash**.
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

    /// Updates the consecutive failure counter (breakers NX-049).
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

    /// Executes a **read** query (SELECT / WITH) on the session database
    /// and returns the rows as JSON (array of column→value objects).
    ///
    /// Writes to the state tables go through the internal API, never through
    /// this path (spec §10.2). Any other statement is refused.
    ///
    /// After `prepare`, a non-read-only statement is refused via
    /// `Statement::readonly` (defense in depth, spec §10.2).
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

    /// Raw KPI counters (M5, spec §11 / `NX-075`): turns by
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
    // Swarm (M4, spec §7.4) — members, board, locks, worktrees
    // ------------------------------------------------------------------

    /// Creates a swarm member (child ACP session), initial state `active`.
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

    /// State transition of a member; returns the old state (for logging).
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

    /// Kills a member: `killed` state **and** release of its locks (spec §9).
    /// Returns the number of locks released.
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

    /// Lists the members of a session (creation order).
    pub async fn list_members(&self, session_id: &str) -> Result<Vec<MemberRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, role, model, status, worktree FROM members
                 WHERE session_id = ?1 ORDER BY created_at, id",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(MemberRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        role: r.get(2)?,
                        model: r.get(3)?,
                        status: r.get(4)?,
                        worktree: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Number of members of a session ("8 members" gate).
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

    /// Posts a message on the board (single source of coordination).
    ///
    /// Body redacted at the boundary (P0-G) — idempotent with the
    /// redaction already done on the engine side.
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

    /// Posts visible to `target` (`@all` or `@<target>`) posted after `since_ms`.
    /// The target is passed with its `@` (e.g. `@alice`).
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
            let rows = stmt
                .query_map(params![session_id, target, at], |r| {
                    Ok(BoardPostRow {
                        id: r.get(0)?,
                        author: r.get(1)?,
                        target: r.get(2)?,
                        kind: r.get(3)?,
                        body: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// The whole board of a session (chronological order).
    pub async fn list_board(&self, session_id: &str) -> Result<Vec<BoardPostRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, author, target, kind, body, created_at FROM board_posts
                 WHERE session_id = ?1 ORDER BY created_at, id",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(BoardPostRow {
                        id: r.get(0)?,
                        author: r.get(1)?,
                        target: r.get(2)?,
                        kind: r.get(3)?,
                        body: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Acquires a file lock (atomic, TTL).
    /// `Ok(true)` = acquired; `Ok(false)` = ownership conflict (to map `-32903`).
    ///
    /// A single statement (anti-TOCTOU): the steal only happens if the
    /// existing lock is expired (`expires_at < now`) or already ours.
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

    /// Releases a lock (only if the owner is the caller).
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

    /// Releases expired locks (`expires_at < now`); returns the count.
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

    /// Locks held by an owner (kill / doctor).
    pub async fn locks_for_owner(&self, owner: &str) -> Result<Vec<FileLockRow>> {
        let owner = owner.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT path, owner, session_id, acquired_at, expires_at FROM file_locks
                 WHERE owner = ?1 ORDER BY path",
            )?;
            let rows = stmt
                .query_map(params![owner], |r| {
                    Ok(FileLockRow {
                        path: r.get(0)?,
                        owner: r.get(1)?,
                        session_id: r.get(2)?,
                        acquired_at: r.get(3)?,
                        expires_at: r.get(4)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// All locks of a session (doctor: detection of expired ones).
    pub async fn list_locks(&self, session_id: &str) -> Result<Vec<FileLockRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT path, owner, session_id, acquired_at, expires_at FROM file_locks
                 WHERE session_id = ?1 ORDER BY path",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(FileLockRow {
                        path: r.get(0)?,
                        owner: r.get(1)?,
                        session_id: r.get(2)?,
                        acquired_at: r.get(3)?,
                        expires_at: r.get(4)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Records a worktree for a member.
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

    /// Worktrees of a session with the state of the member working in them.
    pub async fn list_worktrees(&self, session_id: &str) -> Result<Vec<WorktreeRow>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT w.path, w.member_id, m.status FROM worktrees w
                 LEFT JOIN members m ON m.id = w.member_id
                 WHERE w.session_id = ?1 ORDER BY w.created_at",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(WorktreeRow {
                        path: r.get(0)?,
                        member_id: r.get(1)?,
                        member_status: r.get(2)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Session lease (P0-C, NX-FU-01)
    // ------------------------------------------------------------------

    /// Acquires (or renews) the lease of a session.
    ///
    /// **A single atomic statement** (anti-TOCTOU — do not copy the
    /// SELECT-then-upsert pattern): the steal only happens if the existing
    /// lease is expired (`expires_at < now`) or already ours. `now` and the
    /// TTL are provided by the caller (ms; same semantics as [`now_ms`]).
    pub async fn acquire_lease(
        &self,
        session_id: &str,
        owner: &str,
        ttl_ms: u64,
        now: i64,
    ) -> Result<LeaseAcquisition> {
        let (session_id, owner) = (session_id.to_owned(), owner.to_owned());
        // The TTL is already bounded (1 h) by the caller via `lease_ttl_ms`;
        // `saturating_add` keeps the safe form against any overflow.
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

    /// Renews a lease (only by its owner).
    /// `true` = the lease existed and is updated; `false` = nothing to do.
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

    /// Releases a lease (only by its owner).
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

    /// Is the session lease alive for this owner (`expires_at >= now`)?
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
    // Resume (M4, spec §9)
    // ------------------------------------------------------------------

    /// Multi-process resume after a crash (NX-FU-01, spec §9).
    ///
    /// Policy (issue NX-FU-01):
    /// - **never** a session for which another owner holds a valid lease —
    ///   the resume race is settled on the lease steal, and a protected
    ///   session is left as is;
    /// - a non-idempotent tool (`shell`, `external`) is **NEVER
    ///   re-executed**: it is closed `failed` with an explicit result
    ///   (uncertain state); an `fs` tool is flagged "verify before
    ///   reapplication";
    /// - the operation is **idempotent**: all statements are
    ///   conditional, a second pass changes nothing.
    ///
    /// For each target session, the resume is [`Self::recover_session`]
    /// (`BEGIN IMMEDIATE` transaction: lease steal — conditional upsert,
    /// TTL [`lease_ttl_ms`]; if the race is lost, the session is skipped —
    /// closing open turns as `cancelled`, closing open tool calls as
    /// `failed`, releasing the session's file locks:
    /// the owner is declared dead, whatever the expiration).
    ///
    /// At the end: hygiene cleanup of expired non-candidate leases
    /// (non-normative) then [`Self::release_expired_locks`].
    ///
    /// Documented limits:
    /// - a **hung** (not dead) process that stops renewing its lease
    ///   will be resumed after the TTL, but nothing prevents it from writing:
    ///   no kill by pid;
    /// - a lease is not an **authentication**: any
    ///   process can declare itself the owner of a session;
    /// - **mixed-versions rollout**: do not run two versions of
    ///   nexum on the same store at the same time (old ones have no
    ///   leases).
    pub async fn recover_orphans(&self, owner: &str, now: i64) -> Result<OrphanRecovery> {
        let owner = owner.to_owned();
        // Candidates: sessions with an open turn or an unclosed tool,
        // for which we are allowed to resume the session (no valid lease
        // from another owner).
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
            // A `BEGIN IMMEDIATE` transaction per session: the steal race
            // is settled on the write lock.
            let r = self.recover_session(&session, &owner, now).await?;
            report.sessions += r.sessions;
            report.turns_closed += r.turns_closed;
            report.tool_calls_failed += r.tool_calls_failed;
        }

        // Hygiene cleanup (non-normative): expired leases of sessions
        // that are no longer candidates.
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
        // Expired locks (global, safe: expiration is the only criterion).
        self.release_expired_locks().await?;
        Ok(report)
    }

    /// Resume scoped to a session (NX-FU-01): same transaction as one
    /// session of [`Self::recover_orphans`] — lease steal (absent, expired
    /// or already ours) in a `BEGIN IMMEDIATE` transaction, otherwise skip;
    /// closing open turns (`cancelled`); closing open tool calls
    /// (`failed`, CASE by `side_effect`); history
    /// repair (C2): a synthetic `tool` response is inserted for
    /// each assistant `tool_call_id` left without a response after a batch
    /// crash (the result of a `completed` tool call is preserved, otherwise
    /// terminal text "crash") — without this, a strict provider (OpenAI)
    /// would reject the resumed history. Removal of the session's file
    /// locks (the `session_id` column exists — schema v1).
    ///
    /// The history invariant holds for **every** resume path:
    /// [`Self::recover_orphans`] delegates each session to this method.
    ///
    /// Idempotent: all statements are conditional, a second
    /// pass changes nothing. The report counts the session if the lease was
    /// taken, and the turns closed and tool calls closed along the way (a
    /// healthy session resumed for its lease therefore returns `{sessions: 1, 0, 0}`).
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
            // `lease_ttl_ms` is already bounded (1 h) — `saturating_add` keeps the
            // safe form against any overflow.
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
                // Lost the race (another owner holds a valid lease):
                // the session is left as is.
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
            // C2: the "one `tool` response per `tool_call_id`" invariant is
            // re-established in the SAME transaction, AFTER the closing of
            // open tool calls (an `in_progress` can no longer be taken
            // for a validated result) — no inconsistency window.
            let repaired = repair_missing_tool_messages(&tx, &session_id)?;
            if repaired > 0 {
                tracing::info!(
                    session = %session_id,
                    repaired,
                    "reprise : réponses tool manquantes insérées"
                );
            }
            // File locks of the session: the owner is declared dead
            // (whatever the expiration).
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

    /// Repairs the history of a session (C2) **outside resume** — a
    /// minimal public wrapper around [`repair_missing_tool_messages`], in
    /// the same `BEGIN IMMEDIATE` transaction as [`Self::recover_session`]:
    /// - a synthesized `tool` response for each `tool_call_id` of an
    ///   assistant left without a response (already persisted responses
    ///   are kept as they are);
    /// - the validated result of a `completed` tool call wins (never
    ///   replaced), otherwise explicit terminal text (external effect uncertain);
    /// - redacted content (P0-G), codec encoding, `seq` allocated by the same
    ///   atomic upsert — idempotent (an already present response is
    ///   never duplicated).
    ///
    /// Unlike [`Self::recover_session`], this method does not steal
    /// the lease, does not close open turns or tool calls, does not remove
    /// file locks: it ONLY restores the history invariant.
    /// Intended use: the panic of an ACP turn (C35), after the
    /// best-effort `end_turn("error")` — the process is alive and
    /// owner of the session, only the turn trace is inconsistent.
    ///
    /// Returns the number of responses inserted.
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

    /// Tool calls of a session still open (`pending`/`in_progress`).
    pub async fn open_tool_calls(&self, session_id: &str) -> Result<Vec<OpenToolCall>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, seq, kind, status, side_effect FROM tool_calls
                 WHERE session_id = ?1 AND status IN ('pending', 'in_progress')
                 ORDER BY seq",
            )?;
            let rows = stmt
                .query_map(params![session_id], |r| {
                    Ok(OpenToolCall {
                        id: r.get(0)?,
                        seq: r.get(1)?,
                        kind: r.get(2)?,
                        status: r.get(3)?,
                        side_effect: r.get(4)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Message sequences of a session (doctor: `seq` inconsistencies).
    pub async fn message_seqs(&self, session_id: &str) -> Result<Vec<i64>> {
        let session_id = session_id.to_owned();
        self.with_conn(move |conn| {
            let mut stmt =
                conn.prepare("SELECT seq FROM messages WHERE session_id = ?1 ORDER BY seq")?;
            let rows = stmt
                .query_map(params![session_id], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Number of migrations applied.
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

/// Inserts a `compactions` trace row (shared by `record_compaction` and the
/// `apply_compaction` transaction — same columns, same `{sid}-c-{seq}` id).
/// The `summary` must already be redacted (P0-G) by the caller.
fn insert_compaction_trace(
    conn: &Connection,
    session_id: &str,
    seq: i64,
    trigger: &str,
    input_tokens: i64,
    summary: &str,
    retained: i64,
) -> Result<()> {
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
}

/// Repairs the history of a session after a tool batch crash (C2):
/// each `assistant` message carrying `calls` must be followed by a
/// `tool` response per `tool_call_id` — otherwise a strict provider (OpenAI)
/// rejects the history on resume. The missing responses are inserted
/// INSIDE the resume transaction (same mechanism as
/// [`Store::recover_session`]):
/// - the already validated result of a `completed` tool call wins and is
///   preserved as-is (never replaced);
/// - otherwise (in_progress/failed/absent) an explicit terminal text — the
///   external effect is uncertain, one NEVER claims the action did not happen;
/// - redacted content (P0-G), encoding identical to the engine codec
///   (`{"tool_call_id","text"}`, nexum-core `codec::stored_to_chat`), id
///   `{sid}-m-{seq}`, `seq` allocated by the same atomic upsert as
///   [`Store::next_seq`];
/// - idempotent: an already present response is never duplicated.
///
/// Returns the number of responses inserted. Complexity O(messages) — once
/// at recovery, acceptable.
fn repair_missing_tool_messages(tx: &rusqlite::Transaction<'_>, session_id: &str) -> Result<usize> {
    // One loading pass: (seq, role, content, turn_id) in
    // `seq` order, and the set of already answered `tool_call_id`.
    let messages: Vec<(i64, String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT seq, role, content, turn_id FROM messages
             WHERE session_id = ?1 ORDER BY seq",
        )?;
        stmt.query_map(params![session_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut answered: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_, role, content, _) in &messages {
        if role != "tool" {
            continue;
        }
        // Same reading as the codec: JSON object carrying `tool_call_id`.
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(content)
            && let Some(id) = v.get("tool_call_id").and_then(serde_json::Value::as_str)
        {
            answered.insert(id.to_owned());
        }
    }

    // Assistant calls left without a response (with the carrying turn, for
    // the foreign key of the insert).
    let mut missing: Vec<(String, String)> = Vec::new();
    for (_, role, content, turn_id) in &messages {
        if role != "assistant" {
            continue;
        }
        // Same detection as `parse_assistant`: an object with `calls`; a
        // plain-text assistant (outside encoding) has nothing to repair.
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
        // Source of truth for the text: the persisted result of a tool call
        // `completed` (already validated and redacted at the boundary); otherwise the
        // crash terminal text. (Called AFTER the resume closing UPDATE:
        // an `in_progress` is already `failed` here.)
        // Fail-closed: only the ABSENCE of the row (`QueryReturnedNoRows`) leads
        // to the crash text — the normal case of a call without trace. Any other
        // SQL error is propagated (`?`): the transaction rolls back and the
        // resume fails cleanly, instead of replacing a validated
        // `completed` result with the crash text because of a transient store
        // error.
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
            // `OR IGNORE` + re-check: two processes migrating a
            // fresh database at the same time do not clobber each other — the first
            // write of the transaction takes the write lock, then the
            // `changes()` of the insert re-checks who actually recorded
            // the version (the other process having already committed, the insert is
            // a no-op and the batch is skipped, the schema already applied).
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO migrations (version, applied_at) VALUES (?1, ?2)",
                params![version, now_ms()],
            )?;
            if inserted == 1 {
                tx.execute_batch(sql)?;
            }
            tx.commit()?;
            // C7: the Rust pass of v4 runs AFTER the SQL batch (order
            // consistent with the `migrations` table — the version is already
            // recorded there). `inserted == 1` guarantees it executes
            // only once, even if two processes migrate at the same time
            // (the loser of the race skips batch and pass together).
            if version == 4 && inserted == 1 {
                let redacted = redact_permission_rules(conn)?;
                // Shrinks the WAL after the rewrite (best effort): the
                // LOGICAL value is replaced, but residues may remain
                // physically in the reallocated pages — no forensic
                // erasure, it is the accepted limit of SQLite support.
                let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
                tracing::debug!(redacted, "migration v4 : règles de permission redigées");
            }
            tracing::debug!(version, "migration appliquée");
        }
    }
    Ok(())
}

/// C7: retroactive redaction of permission rules (migration v4).
///
/// IMMEDIATE transaction: reads `(id, rule)`, redacts each rule,
/// UPDATEs only if the value differs — idempotent by construction
/// ([`redact`] is, and the diff condition short-circuits the rest). Only
/// the NUMBER of changed rules is logged, never their content
/// (rule 6).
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

/// Heartbeat interval floor (F-6, anti-hot-loop): below
/// 100 ms the loop would hammer the store with no breathing room —
/// any shorter interval is clamped. Pure function,
/// tested directly (C6).
#[must_use]
fn heartbeat_interval_ms(interval_ms: u64) -> u64 {
    interval_ms.max(100)
}

/// "Log-once" decision of the heartbeat failure episode (C6): `true`
/// only when the counter of consecutive failed ticks reaches 2 —
/// neither at the first tick (noise), nor at the following ones (spam). The reset is the
/// counter returning to 0 by a fully successful tick.
#[must_use]
fn heartbeat_should_log(consec: u32) -> bool {
    consec == 2
}

/// Heartbeat of session leases (NX-FU-01): every `interval_ms`,
/// renews the leases of the sessions listed by `collect`.
///
/// The task lives on the async runtime (no `spawn_blocking` above it:
/// `renew_lease` offloads itself). **No auto-demotion**: the
/// turn abandonment is done by the engine via [`Store::lease_live`] (NX-FU-01); here we
/// only signal after 2 consecutive failed renewals.
///
/// A failed renewal of one session does not interrupt the others (anti-cascade)
/// : each session is renewed independently at every tick, the
/// failures of the tick are counted, and the "failure episode" state logs `tracing::error!`
/// ONCE (when the counter of consecutive failed ticks goes from 1 to
/// 2), reset by a fully successful tick. `interval_ms` is bounded
/// below (floor 100 ms, anti-hot-loop).
///
/// `now_fn` provides the clock (ms), read at each tick: production passes
/// [`now_ms`] (unchanged behavior), tests inject a virtual
/// clock (C6) to drive expiration without depending on real time.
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
        // Anti-hot-loop floor (F-6).
        let interval = Duration::from_millis(heartbeat_interval_ms(interval_ms));
        let mut consec = 0u32;
        loop {
            tokio::time::sleep(interval).await;
            let now = (now_fn)();
            // F-3: each session is renewed independently — the failure of
            // one does not interrupt the others (anti-cascade).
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
            // Failure episode: logged ONCE (on the 2nd consecutive failed
            // tick), reset by a fully successful tick.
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

        // Direct check of the file state (test, outside the application path).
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

        // Reopen: migrations are not replayed.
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

    /// NX-009: `seq` strictly increasing and unique across `messages` AND
    /// `tool_calls` combined (even alternating between the two).
    #[tokio::test]
    async fn next_seq_unique_across_messages_and_tool_calls() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        let mut seen: Vec<i64> = Vec::new();
        for i in 0..10 {
            // Alternates message then tool_call to force collisions.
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

    /// NX-042 (Q6): N max memories with LRU replacement — beyond N, the
    /// oldest (by `last_used_at`) is evicted.
    #[tokio::test]
    async fn memories_lru_evicts_oldest_beyond_max() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        // max = 2. We write a, b, then c: a (the oldest) must go.
        // `last_used_at` is strictly increasing, the LRU order is deterministic.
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

    /// NX-042: rewriting an existing key refreshes it (LRU) without duplicating.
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

    /// NX-049: the breaker state persists (survives crash / reopen).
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

        // Reopen: the counter survives.
        drop(store);
        let store = Store::open(&path).await.unwrap();
        assert_eq!(store.compaction_failures("s").await.unwrap(), 3);
        let _ = std::fs::remove_file(&path);
    }

    /// Compaction: record then read the latest (the highest `seq`).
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
    // C9: atomicity of compaction (`apply_compaction`).
    // ------------------------------------------------------------------------

    /// C9 fixture: a session with 4 user messages (seq 1..4).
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

    /// C9 (success): the prefix is removed, the summary is at the boundary,
    /// `load_latest_compaction` returns exactly the row written, and
    /// `next_seq` has not regressed.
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

        // The counter has not regressed: the next allocation exceeds the
        // current max (4).
        let next = store.next_seq("s").await.unwrap();
        assert!(next > 4, "next_seq = {next}");
        let _ = std::fs::remove_file(&path);
    }

    /// C9 (failure injected mid-transaction): a deliberate id
    /// collision on `compactions` (pre-written PK `{sid}-c-{seq}`) makes
    /// the INSERT fail AFTER the DELETE — the full rollback leaves the
    /// prefix intact, without summary and without new trace.
    #[tokio::test]
    async fn apply_compaction_rolls_back_on_mid_transaction_failure() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        session_with_messages(&store, "s").await;

        // Injection: a trace already occupies the id that `apply_compaction`
        // will insert (PK) — the failure happens after the prefix DELETE.
        store
            .record_compaction("s", 2, "manual", 1, "trace préexistante", 9)
            .await
            .unwrap();

        let err = store
            .apply_compaction("s", "t1", 2, "auto", 500, "résumé", 2)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Sql(_)), "erreur inattendue : {err:?}");

        // Nothing is written: history intact (prefix kept), no
        // `compaction` message inserted, pre-existing trace unchanged.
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

    /// C9 (accounting): a second `apply_compaction` on the same
    /// boundary fails cleanly (PK collision on `compactions.id`) and the
    /// rollback fully preserves the first state — a boundary
    /// cannot be compacted twice.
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

        // Second apply on the same boundary: the DELETE removes the
        // summary message (seq = boundary) then the trace INSERT hits the
        // already written PK `{sid}-c-{seq}` → failure, rollback.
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

    /// P0-D: a DML behind a CTE (`WITH`) is refused by the
    /// `readonly` check (spec §10.2) — before the fix, the `DELETE` executed
    /// (bypass confirmed in audit).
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

    /// P0-D: same bypass via `UPDATE` behind a CTE — the
    /// session's model remains unchanged.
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

        // The model is unchanged (the one provided to `create_session`).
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

    /// P0-D: the exact form of the bypass confirmed in audit (self-elevation
    /// via `INSERT` behind a CTE) — no rule must be created.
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

        // No rule was inserted.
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

    /// P0-D (anti-over-rejection): a pure read-only CTE remains allowed.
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

    /// P0-A: two sessions of the same store have disjoint
    /// message identifiers (`{sid}-m-{seq}`), `load_messages` stays isolated per session, and
    /// the `UNIQUE(session_id, seq)` constraint remains effective per session.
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

        // `UNIQUE(session_id, seq)`: same (session, seq) refused, distinct id.
        let err = store
            .append_message("m-dup", s1, "t1", 1, "user", "dupliqué", None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Sql(_)), "erreur inattendue : {err:?}");
        let _ = std::fs::remove_file(&path);
    }

    /// P0-A: compactions of two sessions no longer have
    /// colliding identifiers (`{sid}-c-{seq}` instead of `c-{seq}`).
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

    /// P0-A: the old identifiers (`m-{seq}`, written before the fix)
    /// coexist with the new format (`{sid}-m-{seq}`) without friction.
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

    /// NX-FU-01: the process identity is stable (OnceLock) and of the form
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

    /// NX-FU-01: without a `NEXUM_LEASE_TTL_MS` override, the TTL is the
    /// default (the override is not tested: the environment is shared by the
    /// parallel tests of the process).
    #[test]
    fn lease_ttl_default_without_override() {
        assert_eq!(lease_ttl_ms(), super::LEASE_TTL_MS);
    }

    /// F-6: the TTL is bounded to 100 ms…1 h. The env being shared by all
    /// tests of the binary (no manipulation here), the clamp is tested via
    /// the pure function `clamp_ttl` — `lease_ttl_ms` is a simple read +
    /// clamp.
    #[test]
    fn lease_ttl_override_clamped() {
        assert_eq!(super::clamp_ttl(1), 100);
        assert_eq!(super::clamp_ttl(4_000_000_000_000_000_000), 3_600_000);
        assert_eq!(super::clamp_ttl(5000), 5000);
        assert_eq!(super::clamp_ttl(super::LEASE_TTL_MS), super::LEASE_TTL_MS);
    }

    /// NX-FU-01: lease lifecycle — acquisition, renewal,
    /// release, then acquisition by another owner.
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

    /// NX-FU-01: the scoped resume touches only the requested session —
    /// another open session stays INTACT (the ACP server calls it on every
    /// `session/load`).
    #[tokio::test]
    async fn recover_session_scoped_to_one_session() {
        let store = Store::open(temp_path()).await.unwrap();
        let now = 1_000_000i64;
        // Two sessions with an open state, no lease.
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

        // S1: closed (turn `cancelled`, tool `failed`), lease held by B.
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert!(store.in_progress_turns("s1").await.unwrap().is_empty());
        assert!(store.open_tool_calls("s1").await.unwrap().is_empty());
        assert!(store.lease_live("s1", "B", now).await.unwrap());

        // S2: INTACT — turn open, tool in_progress, no lease for B.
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

    /// C7: a database at the v3 schema containing permission rules whose
    /// prefix carries a secret (synthetic marker, bearer family) is migrated
    /// by `Store::open`: version 4 applied, rules redacted IN THE DATABASE
    /// (direct SQL read), reopen unchanged (idempotence), and the store's
    /// `sql` path (`Store::query`, read-only exposed to the model)
    /// re-reads the table without exposing the secret — the stored value
    /// itself is redacted.
    #[tokio::test]
    async fn migration_v4_redacts_permission_rules() {
        let path = temp_path();
        use super::schema::{MIGRATION_V1, MIGRATION_V2, MIGRATION_V3};
        // Synthetic marker (bearer family), never a real secret.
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
            // Pre-fix rules: allow + deny, prefixes carrying the
            // synthetic marker (state the v4 pass must sanitize).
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

        // In the database (direct SQL read): the synthetic marker has
        // disappeared, the redaction marker is present — allow AND deny.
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

        // Reopen: the migration is not replayed, values unchanged
        // (idempotence of the pass).
        let store2 = Store::open(&path).await.unwrap();
        assert_eq!(store2.applied_migrations().await.unwrap(), 4);

        // The store's `sql` path (read-only exposed to the model): the
        // stored value being redacted, the output does not expose the secret.
        let rows = store2
            .query("SELECT rule FROM permission_rules WHERE id = 'r1'")
            .await
            .unwrap();
        let out = rows.to_string();
        assert!(!out.contains(FAKE_BEARER), "voie sql : {out:?}");
        assert!(out.contains("[REDACTED]"), "voie sql : {out:?}");

        // Idempotence: the value re-read after the second open is
        // identical to the one after the first pass.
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
    // P0-G: redaction at every store persistence boundary.
    //
    // Each boundary persists a synthetic content containing
    // `sk-abcDEF1234567890xyz` AND `API_KEY="quoted-secret-9"` (synthetic
    // markers, never a real secret) then re-reads: the secrets are absent,
    // `[REDACTED]` present, the key kept.
    // ------------------------------------------------------------------------

    /// P0-G test fixture: synthetic content (two synthetic markers).
    fn secret_fixture() -> String {
        "clé sk-abcDEF1234567890xyz et API_KEY=\"quoted-secret-9\"".to_owned()
    }

    /// P0-G: `append_message` redacts `messages.content` at the boundary.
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

    /// P0-G: `record_tool_call` redacts `tool_calls.args` at the boundary.
    #[tokio::test]
    async fn record_tool_call_redacts_args_at_boundary() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();
        // JSON arguments of an fs write: the secret is escaped in the host
        // JSON string (codec case) — redaction preserves the document.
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
        // The arguments remain parseable as JSON.
        let v: serde_json::Value = serde_json::from_str(stored).unwrap();
        assert_eq!(v["path"], "a.txt");
    }

    /// P0-G: `finish_tool_call` redacts `tool_calls.result` at the boundary.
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

    /// P0-G: `remember_lru` redacts `memories.content` at the boundary.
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

    /// P0-G: `record_compaction` redacts `compactions.summary` at the boundary.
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

    /// P0-G: `post_board` redacts `board_posts.body` at the boundary.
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

    /// P0-B: additive semantics of `bump_budget` — the engine sends a
    /// delta per iteration; two bumps add up and a second turn
    /// keeps accumulating, without reset.
    #[tokio::test]
    async fn bump_budget_adds_deltas_without_reset() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.save_budget("s", 25, 160_000, 60_000).await.unwrap();

        // Turn 1: two iterations, deltas 100 then 200.
        store.bump_budget("s", 1, 100).await.unwrap();
        store.bump_budget("s", 1, 200).await.unwrap();
        let b = store.load_budget("s").await.unwrap().unwrap();
        assert_eq!(b.spent_tokens, 300, "d1 + d2, pas de sur-comptage");
        assert_eq!(b.spent_turns, 2);

        // Turn 2: keeps adding, without reset.
        store.bump_budget("s", 1, 50).await.unwrap();
        let b = store.load_budget("s").await.unwrap().unwrap();
        assert_eq!(b.spent_tokens, 350);
        assert_eq!(b.spent_turns, 3);
    }

    // ------------------------------------------------------------------------
    // C2: history repair after a tool batch crash.
    // ------------------------------------------------------------------------

    /// Encoded assistant content (same format as the nexum-core codec):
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

    /// Encoded tool response content: `{"tool_call_id","text"}`.
    fn tool_json(call_id: &str, text: &str) -> String {
        serde_json::json!({ "tool_call_id": call_id, "text": text }).to_string()
    }

    /// C2: after a batch crash (1 assistant with 2 calls, 1 persisted
    /// response, 1 tool_call `in_progress`), `recover_session` inserts ONE
    /// synthetic response for the call left without a response (terminal
    /// text "crash"), and a second pass duplicates nothing (idempotence).
    #[tokio::test]
    async fn recover_repairs_missing_tool_response_and_is_idempotent() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        // Post-crash state: assistant seq 1 with 2 calls; response for c1
        // (seq 2); c2 left `in_progress` (crash before close and append).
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

        // Exactly one response per call: the synthetic one carries the
        // terminal text (not the result of c1), after the assistant.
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

        // Idempotence: a second recover duplicates nothing.
        store.recover_session("s", "B", 1_000_001).await.unwrap();
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(
            msgs.iter().filter(|m| m.role == "tool").count(),
            2,
            "pas de duplication : {msgs:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// C2: crash AFTER the tool call close (`completed` + result
    /// persisted) but BEFORE the message append — the synthetic response
    /// carries the VALIDATED RESULT, not the "interrupted" text.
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
        // The tool finished (result persisted) but the crash happened before
        // the tool message append.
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

    /// C2: assistant without `calls` (plain text), assistant with `calls: []`
    /// and history already complete → `recover_session` inserts NOTHING.
    #[tokio::test]
    async fn recover_leaves_complete_history_untouched() {
        let path = temp_path();
        let store = Store::open(&path).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", "s").await.unwrap();

        // Assistant in plain text (no encoding, no calls).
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
        // Assistant with calls[], all answered.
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
    // ACP-3: `repair_history` — history repair (C2) accessible
    // OUTSIDE resume (panic of an ACP turn), same guarantees, reduced scope.
    // ------------------------------------------------------------------------

    /// ACP-3: post-panic state (assistant with 2 calls, 1 persisted
    /// response, 1 tool_call `in_progress`) — `repair_history` inserts ONE
    /// synthetic response for the call left without a response (terminal
    /// text), does not touch open tool calls (scope: history only) and a
    /// second pass duplicates nothing (idempotence).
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

        // Reduced scope: unlike `recover_session`, the
        // repair does NOT close open tool calls (the process is
        // alive, owner of the session) and does not close the turn.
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

        // Idempotence: a second pass duplicates nothing.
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

    /// ACP-3: the already validated result of a `completed` tool call (persisted
    /// but without tool message) wins — never replaced by the terminal text.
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

    /// ACP-3: history already complete — `repair_history` inserts NOTHING
    /// (no modification, no useless write).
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
    // C6: lease heartbeat (injected clock, zero sub-100 ms timing).
    //
    // Method: a virtual clock (`VClock`) read by the heartbeat at
    // each tick — the test advances time when it wants, the position of the
    // real ticks (all ≥ 100 ms) matters little. Every wait is a polling
    // loop with a wide deadline (5 s ≈ 50 ticks), never a tuned
    // sleep: assertions carry on high bounds, not timing
    // equalities.
    // ------------------------------------------------------------------------

    /// Shared virtual clock (ms): the heartbeat reads `now` at every tick
    /// via the injected closure; the test drives the value.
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

    /// Waits (20 ms polling, `timeout` deadline ≫ heartbeat
    /// interval) until `cond` becomes true; `false` = deadline exceeded.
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

    /// Read (public `query` path, read-only SELECT) of the lease
    /// row of a session: `Some((owner, expires_at))`, `None` if absent.
    /// Session identifiers are constants in the tests — safe interpolation.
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

    /// C6-1: the heartbeat of a live lease pushes `expires_at` back at
    /// every tick — the lease survives well beyond its initial TTL (several
    /// ticks) and `lease_live` stays true.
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

        // Tick before the initial deadline (1_000_500): `expires_at` is
        // pushed strictly beyond — proof of the renewal.
        clock.set(1_000_400);
        let renewed = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s")
                .await
                .is_some_and(|(_, exp)| exp > 1_000_500)
        })
        .await;
        assert!(renewed, "le heartbeat doit avoir repoussé expires_at");

        // The lease is alive at a moment POSTERIOR to the initial TTL:
        // only effective renewals explain it.
        clock.set(1_000_800);
        assert!(
            store.lease_live("s", "A", clock.get()).await.unwrap(),
            "le lease doit rester vivant à travers les ticks"
        );
        hb.abort();
    }

    /// C6-2: without a heartbeat, the lease expires — `lease_live` false
    /// beyond the TTL and the steal by another owner succeeds (deterministic:
    /// no tick involved).
    #[tokio::test]
    async fn lease_expires_and_is_stealable_without_heartbeat() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        assert_eq!(
            store.acquire_lease("s", "A", 300, 1_000_000).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        // No heartbeat: beyond 2× the TTL (wide margin), the lease is
        // dead for everyone.
        let late = 1_001_000;
        assert!(!store.lease_live("s", "A", late).await.unwrap());
        assert_eq!(
            store.acquire_lease("s", "B", 500, late).await.unwrap(),
            LeaseAcquisition::Acquired,
            "le lease expiré doit être volable par B"
        );
    }

    /// C6-3: several independent sessions of the same owner — a tick of
    /// the heartbeat renews ALL the sessions listed by `collect`.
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

        // Tick before the initial deadline (1_000_500): the three leases
        // are pushed strictly beyond.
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

        // All alive at a moment posterior to the initial TTL.
        clock.set(1_000_800);
        for sid in ["s1", "s2", "s3"] {
            assert!(
                store.lease_live(sid, "A", clock.get()).await.unwrap(),
                "{sid} doit rester vivant à travers les ticks"
            );
        }
        hb.abort();
    }

    /// C6-4: anti-cascade — S1's lease stolen by B (PERMANENT
    /// renewal failure: the `owner = 'A'` clause no longer matches) does not prevent
    /// the renewal of S2, which is healthy, over several consecutive ticks.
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

        // Without a heartbeat, the clock jumps beyond both TTLs (margin > 2×):
        // B steals S1; S2 stays with A (nobody takes it).
        let late = 1_002_000;
        assert_eq!(
            store.acquire_lease("s1", "B", 500, late).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        // A's heartbeat lists BOTH sessions: S1 will fail on every
        // tick (owner = B), S2 must keep being renewed.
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

        // S2 is renewed: first tick with now ≥ 1_002_400 → expires
        // ≥ 1_002_900, strictly beyond the initial lease (1_000_500).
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

        // SUSTAINED renewal: the clock advances, a new tick (now
        // ≥ 1_002_700) pushes expires back to ≥ 1_003_200 — so at least two ticks
        // have passed with S1 in permanent failure.
        clock.set(1_002_700);
        let s2_sustained = wait_for(Duration::from_secs(5), || async {
            lease_row(&store, "s2")
                .await
                .is_some_and(|(_, exp)| exp >= 1_003_200)
        })
        .await;
        assert!(s2_sustained, "S2 doit continuer d'être renouvelée");

        // S1 has NOT been touched: the row stays with B and its
        // original expires_at (A's UPDATE cannot match — a timing-independent
        // invariant, valid whatever the number of ticks elapsed).
        let (owner, exp) = lease_row(&store, "s1")
            .await
            .expect("le lease volé de S1 existe");
        assert_eq!((owner.as_str(), exp), ("B", 1_002_500));
        assert!(!store.lease_live("s1", "A", 1_002_400).await.unwrap());
        assert!(store.lease_live("s1", "B", 1_002_400).await.unwrap());
        hb.abort();
    }

    /// C6-5: "log-once" decision — the log happens only on the 2nd
    /// consecutive failed tick; a clean tick resets the counter and a new
    /// isolated failure does not log again (pure function `heartbeat_should_log`,
    /// more reliable than a tracing subscriber).
    #[test]
    fn heartbeat_should_log_only_second_consecutive_failure() {
        assert!(!heartbeat_should_log(0), "pas de tick, pas de log");
        assert!(!heartbeat_should_log(1), "premier échec : silence");
        assert!(heartbeat_should_log(2), "2ᵉ échec consécutif : log");
        assert!(!heartbeat_should_log(3), "pas de spam au-delà du 2ᵉ");

        // Complete sequence failure, failure, clean tick, failure, failure: two
        // distinct episodes, log at positions 2 and 5 only.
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

    /// C6-6: time floor — any requested interval below 100 ms is
    /// clamped (pure function extracted from the loop, tested directly:
    /// no real timing to measure).
    #[test]
    fn heartbeat_interval_floor_is_100ms() {
        assert_eq!(heartbeat_interval_ms(0), 100);
        assert_eq!(heartbeat_interval_ms(1), 100);
        assert_eq!(heartbeat_interval_ms(99), 100);
        assert_eq!(heartbeat_interval_ms(100), 100, "la borne exacte passe");
        assert_eq!(heartbeat_interval_ms(250), 250, "au-dessus : inchangé");
        // The production interval (10 s, cf. LEASE_HEARTBEAT_MS) is not
        // clamped.
        assert_eq!(heartbeat_interval_ms(10_000), 10_000);
    }

    /// C6-7: recovery after the store comes back — A's lease stolen by B,
    /// then B's lease in turn expired: A re-acquires (steal of an
    /// expired one) and its renew becomes effective again (no more failures).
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

        // A's lease expires, B steals it (deterministic).
        clock.set(1_001_000);
        assert_eq!(
            store.acquire_lease("s", "B", 300, 1_001_000).await.unwrap(),
            LeaseAcquisition::Acquired
        );
        // A's failure is real and stable: its renew no longer matches.
        clock.set(1_001_400);
        assert!(!store.renew_lease("s", "A", 300, clock.get()).await.unwrap());

        // B's lease in turn expires: A re-acquires (different owner,
        // expired → steal allowed).
        clock.set(1_002_000);
        assert_eq!(
            store.acquire_lease("s", "A", 300, 1_002_000).await.unwrap(),
            LeaseAcquisition::Acquired
        );

        // The heartbeat finds an effective renew again: `expires_at` pushed
        // strictly beyond 1_002_300 (set by the re-acquire).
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

    /// C6-8: living owner never stolen — as long as A renews, each
    /// acquisition attempt by B fails (`HeldByOther`), including AFTER
    /// the initial deadline of the lease (the renewal has pushed it back).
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

        // During the validity of the initial lease: refused, without even waiting
        // for a tick (deterministic).
        for t in [1_000_100, 1_000_200, 1_000_300] {
            assert_eq!(
                store.acquire_lease("s", "B", 500, t).await.unwrap(),
                LeaseAcquisition::HeldByOther,
                "tentative de B à {t}"
            );
        }

        // The heartbeat has pushed the deadline back: B then retries AT A MOMENT
        // POSTERIOR to the initial deadline (1_000_500) — still refused,
        // because the first renewal (now ≥ 1_000_400) has set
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

    /// C6-9: concurrency — two concurrent heartbeats on
    /// distinct sessions (same owner, same clock) renew without interfering.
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
    // C14: crash recovery matrix (states fabricated via the store's
    // public APIs, like the existing recovery tests; the terminal statuses
    // `completed`/`failed`/`denied`/`cancelled` are never rewritten).
    // ------------------------------------------------------------------------

    /// State snapshot of a session for idempotence
    /// comparisons (C14-5/9): messages, tool calls, open turns, stop_reason per turn.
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

    /// C14-1: crash during model generation — turn open, NO
    /// assistant message nor tool call: the resume closes the turn as
    /// `cancelled` without touching anything else, the user message is preserved.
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

        // The user message is intact, no spurious insertion.
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(msgs.len(), 1, "historique inchangé : {msgs:?}");
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].content, "la question");
    }

    /// C14-2: crash BEFORE the tool_calls batch persistence — the assistant
    /// carries N = 2 calls, zero tool_calls rows, zero tool message: the resume
    /// closes the turn and repairs the history with ONE synthetic response per
    /// call (terminal text "uncertain effect"). The provider-safe
    /// coherence of the projection is verified on the nexum-core side (codec).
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
        // No tool_calls rows, no tool message: crash before the batch.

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

        // The history counts exactly one response per call, with the
        // terminal text "uncertain effect", all after the assistant.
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

    /// C14-3: crash MID batch — c1 `completed` with a
    /// validated result, c2 `in_progress`, no tool message: c1's result is
    /// preserved as-is (zero loss), c2 is closed `failed` ("state
    /// uncertain" on the shell side), and the history provides 2 responses.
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
        // c1 finished (result persisted), c2 stayed open; no tool
        // message: crash before the end of the batch.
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

        // Rows: c1 INTACT (terminal status never rewritten), c2 `failed` with
        // the shell text "state uncertain".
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

        // History: 2 responses — c1's validated result wins, c2 carries
        // the terminal text.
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

    /// C14-4: crash after the end of a tool (c1's response already persisted) but
    /// before the end of the batch — c2's synthetic response is inserted in `seq`
    /// strictly increasing AFTER the existing one, without reordering the history.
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

        // Message seqs stay strictly increasing and c2's
        // synthetic response arrives AFTER c1's existing response.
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

    /// C14-5: recovery executed twice (session then orphans) — the
    /// `completed` statuses are NEVER rewritten and the complete state
    /// (messages, tool calls, turns) is identical after each additional
    /// pass: full idempotence, messages included.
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

        // Pass 1: repair (c2 → failed, synthetic response for c2).
        store.recover_session("s", "B", 1_000_000).await.unwrap();
        let snap1 = session_snapshot(&store, "s", &["t1"]).await;

        // Pass 2 then 3: strictly nothing changes.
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

        // The finished result remains identical word for word.
        let calls = store.load_tool_calls("s").await.unwrap();
        let c1 = calls.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!(c1.status, "completed");
        assert_eq!(c1.result.as_deref(), Some("RÉSULTAT C1 VALIDÉ"));
    }

    /// C14-6: resume after unexpected close — two turns in the
    /// session (one properly closed, one open): the resume touches ONLY
    /// the open turn, the closed turn keeps its original stop_reason.
    #[tokio::test]
    async fn recover_only_touches_the_open_turn() {
        let store = Store::open(temp_path()).await.unwrap();
        store.create_session("s", "/tmp", "mock").await.unwrap();
        // Turn 1: properly closed.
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
        // Turn 2: left open by the crash.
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

        // Closed turn: original stop_reason intact.
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("end_turn"),
            "le tour clos proprement n'est pas retouché"
        );
        // Open turn: closed `cancelled`, tool closed `failed`.
        assert_eq!(
            store.turn_stop_reason("t2").await.unwrap().as_deref(),
            Some("cancelled")
        );
        assert!(store.in_progress_turns("s").await.unwrap().is_empty());
        let calls = store.load_tool_calls("s").await.unwrap();
        let tc1 = calls.iter().find(|c| c.id == "tc1").unwrap();
        assert_eq!(tc1.status, "failed");
        // The closed turn's history is intact.
        let msgs = store.load_messages("s").await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "première question");
    }

    /// C14-7: double writer after expiration and lease resume — B
    /// resumes the session (turn → `cancelled`, tool → `failed`) then
    /// zombie A attempts `finish_tool_call` and `end_turn`: TYPED errors
    /// (`ToolCallAlreadyClosed` / `TurnAlreadyClosed`, no SQL error) and
    /// no late write overwrites the statuses set by the resume
    /// (terminal statuses immutable).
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
        // A's lease has expired (set 2 s before `now`, TTL 1 s).
        assert_eq!(
            store
                .acquire_lease("s", "A", 1_000, 1_000_000 - 2_000)
                .await
                .unwrap(),
            LeaseAcquisition::Acquired
        );

        // B resumes (the expired lease is stolen in the transaction).
        let report = store.recover_session("s", "B", 1_000_000).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 1,
                turns_closed: 1,
                tool_calls_failed: 1
            }
        );

        // Zombie A writes late: typed refusal both times.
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

        // The statuses set by the resume are intact (never overwritten).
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

    /// C14-8: late write by the former owner (MESSAGES) — after
    /// B's resume, zombie A appends a tool message: `append_message`
    /// allocates a fresh `seq` (the UNIQUE(session_id, seq) constraint is not
    /// hit), the resume synthetic response stays in place and the
    /// terminal statuses are intact.
    ///
    /// DOCUMENTED limit (a lease is not an authentication): the late
    /// write is POSSIBLE — it appends at the end of the history, never
    /// destructive: it rewrites nothing and removes nothing, and the projection
    /// stays structurally coherent (every response carries a
    /// correct `tool_call_id`; the semantic duplication of the response for c1
    /// is the accepted limit, also verified on the nexum-core codec side).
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

        // B resumes: c1 → failed, synthetic response inserted for c1.
        store.recover_session("s", "B", 1_000_000).await.unwrap();
        let after_recovery = store.load_messages("s").await.unwrap();

        // Zombie A's late write: added with a fresh `seq` allocated
        // by `next_seq` — no SQL error, no overwrite.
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

        // The resume was not destroyed: the rows from before the
        // late write are all still there, in their place.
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

        // Strictly increasing seqs (ordered projection preserved).
        let seqs = store.message_seqs("s").await.unwrap();
        assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq : {seqs:?}");

        // Terminal statuses intact.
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

    /// C14-9: repeated resume — `recover_orphans` and `recover_session`
    /// alternated over 4 passes: after the 2nd, the complete state of both
    /// sessions is stable (no pass changes anything anymore).
    #[tokio::test]
    async fn recover_alternating_passes_reach_stable_state() {
        let store = Store::open(temp_path()).await.unwrap();
        // S1: mid-batch crash (c1 completed, c2 open).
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
        // S2: crash during model generation.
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

        // Pass 1 (orphans): both sessions are repaired.
        let report = store.recover_orphans("B", 1_000_000).await.unwrap();
        assert_eq!(
            report,
            OrphanRecovery {
                sessions: 2,
                turns_closed: 2,
                tool_calls_failed: 1
            }
        );

        // Pass 2 (session): nothing left to do.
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

        // Pass 3 (orphans): no more candidates, state unchanged.
        let report = store.recover_orphans("B", 1_000_002).await.unwrap();
        assert_eq!(report, OrphanRecovery::default());
        assert_eq!(session_snapshot(&store, "s1", &["t1"]).await, snap1);
        assert_eq!(session_snapshot(&store, "s2", &["t2"]).await, snap2);

        // Pass 4 (session): same, state unchanged.
        store.recover_session("s1", "B", 1_000_003).await.unwrap();
        store.recover_session("s2", "B", 1_000_003).await.unwrap();
        assert_eq!(session_snapshot(&store, "s1", &["t1"]).await, snap1);
        assert_eq!(session_snapshot(&store, "s2", &["t2"]).await, snap2);
    }
}
