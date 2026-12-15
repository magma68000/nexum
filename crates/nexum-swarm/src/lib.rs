//! nexum-swarm — Board SQL, members, worktrees, sleep/wake, recovery (M4).
//!
//! Swarm logic layer above [`nexum_store`] (spec §7.4 and §9). The board is
//! the **only** source of coordination; the members are child ACP sessions
//! managed elsewhere (ACP/CLI). This crate talks to the model only via
//! `core` (the members = child turns), never via a direct backend.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::sync::Arc;

use nexum_store::{BoardPostRow, FileLockRow, MemberRow, Result, Store, WorktreeRow};

// ---------------------------------------------------------------------------
// Domain constants (spec §7.4, §7.4.1, §7.5)
// ---------------------------------------------------------------------------

/// TTL of a file lock: 30 minutes (spec §7.4.1).
pub const LOCK_TTL_MS: i64 = 30 * 60 * 1000;

/// JSON-RPC code for "ownership conflict" (spec §7.5).
pub const CONFLICT_CODE: i64 = -32903;

/// States of a member (spec §7.4).
pub mod state {
    /// Active (can call the model).
    pub const ACTIVE: &str = "active";
    /// Waiting for work.
    pub const WAITING: &str = "waiting";
    /// Asleep (0 model calls until woken).
    pub const SLEEPING: &str = "sleeping";
    /// Killed (locks released, not automatically resurrected).
    pub const KILLED: &str = "killed";
    /// Quota exhausted (0 model calls, explicit resumption).
    pub const QUOTA_PAUSED: &str = "quota_paused";
}

/// Types of board post (spec §7.4).
pub mod kind {
    /// Simple message.
    pub const MSG: &str = "msg";
    /// Public brief (persisted coordination).
    pub const BRIEF: &str = "brief";
    /// Progress.
    pub const PROGRESS: &str = "progress";
    /// Question.
    pub const QUESTION: &str = "question";
    /// Notification (e.g. quota, death of a member).
    pub const NOTICE: &str = "notice";
}

/// Roles of a member (spec §7.4).
pub mod role {
    /// Coordinator (delegation proposed).
    pub const COORDINATOR: &str = "coordinator";
    /// Worker.
    pub const WORKER: &str = "worker";
    /// Verifier (peer verification).
    pub const VERIFIER: &str = "verifier";
    /// Monitor (silent, wakes on stall).
    pub const MONITOR: &str = "monitor";
}

/// Effect paths of a tool-call (spec §9, idempotency).
pub mod side_effect {
    /// No effect (re-executable without risk).
    pub const NONE: &str = "none";
    /// fs write (safe reapplication, signaled).
    pub const FS: &str = "fs";
    /// Shell (non-idempotent).
    pub const SHELL: &str = "shell";
    /// External (non-idempotent).
    pub const EXTERNAL: &str = "external";
}

/// Result of a lock acquisition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockAcquisition {
    /// Lock acquired (or re-acquired by its owner).
    Acquired,
    /// Ownership conflict: another holds the lock (to map `-32903`).
    Conflict,
}

/// Startup recovery report (spec §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// In-progress turns closed as `cancelled`.
    pub turns_closed: u64,
    /// Expired locks released.
    pub locks_released: u64,
    /// Non-idempotent tool-calls marked as `failed` ("uncertain state").
    pub tool_calls_failed: u64,
}

/// Report of `nexum doctor` (NX-061): deletes nothing.
#[derive(Debug, Clone, Default)]
pub struct DoctorReport {
    /// Worktrees without a living member.
    pub orphan_worktrees: Vec<String>,
    /// Expired locks (not yet released).
    pub expired_locks: Vec<String>,
    /// Inconsistencies of `seq` per session.
    pub seq_problems: Vec<String>,
}

impl DoctorReport {
    /// Is the report without anomaly?
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.orphan_worktrees.is_empty()
            && self.expired_locks.is_empty()
            && self.seq_problems.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Pure functions (testable without a database)
// ---------------------------------------------------------------------------

/// Does a member block the model calls (asleep, quota exhausted, killed)?
///
/// The engine (via `core`) only calls the model for a member if this
/// predicate is false. The wake / the quota resumption are **explicit**.
#[must_use]
pub fn member_model_blocked(status: &str) -> bool {
    matches!(
        status,
        state::SLEEPING | state::QUOTA_PAUSED | state::KILLED
    )
}

/// Should the `@monitor` wake up (stall)?
///
/// Silent as long as everything advances: if there remains a tool
/// `in_progress`, or if a turn has ended within the `window_ms` window, it
/// posts nothing. Otherwise (no tool in progress and no turn ended on the
/// window) → stall.
#[must_use]
pub fn monitor_should_wake(
    in_progress_tools: u32,
    last_turn_ended_ms: Option<i64>,
    now_ms: i64,
    window_ms: i64,
) -> bool {
    if in_progress_tools > 0 {
        return false;
    }
    match last_turn_ended_ms {
        Some(end) => now_ms.saturating_sub(end) >= window_ms,
        None => true,
    }
}

/// Renders the board as a text block (injection at the start of each
/// member's turn).
#[must_use]
pub fn render_board(posts: &[BoardPostRow]) -> String {
    posts
        .iter()
        .map(|p| format!("[{}] {} -> {} : {}", p.kind, p.author, p.target, p.body))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Detects inconsistencies of `seq` (non-positive or duplicated).
#[must_use]
pub fn seq_problems(seqs: &[i64]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for s in seqs {
        if *s <= 0 {
            problems.push(format!("non-positive seq: {s}"));
        }
        if !seen.insert(*s) {
            problems.push(format!("duplicate seq: {s}"));
        }
    }
    problems
}

// ---------------------------------------------------------------------------
// Swarm: facade on the store
// ---------------------------------------------------------------------------

/// Swarm facade on the store (members, board, locks, worktrees, recovery).
#[derive(Clone)]
pub struct Swarm {
    store: Arc<Store>,
}

impl Swarm {
    /// Creates the facade on a shared store.
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    /// Underlying store (direct access for the engine / ACP).
    #[must_use]
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    // ---- Members (NX-051) ------------------------------------------------

    /// Creates a member (child ACP session), initial state `active`.
    pub async fn create_member(
        &self,
        session_id: &str,
        id: &str,
        name: &str,
        role: &str,
        model: Option<&str>,
    ) -> Result<()> {
        self.store
            .create_member(session_id, id, name, role, model)
            .await
    }

    /// State transition of a member (logged); returns the old state.
    pub async fn set_status(
        &self,
        session_id: &str,
        member_id: &str,
        status: &str,
    ) -> Result<Option<String>> {
        let old = self
            .store
            .set_member_status(session_id, member_id, status)
            .await?;
        if let Some(prev) = &old {
            tracing::info!(member = member_id, from = %prev, to = %status, "member state transition");
        }
        Ok(old)
    }

    /// Member display name (board notices cite the name, not the id).
    async fn member_name(&self, session_id: &str, member_id: &str) -> Result<Option<String>> {
        let members = self.store.list_members(session_id).await?;
        Ok(members
            .into_iter()
            .find(|m| m.id == member_id)
            .map(|m| m.name))
    }

    /// Kills a member: state `killed` + release of its locks + notice to the
    /// board (spec §9: "a notice is posted to the board"). Returns the number
    /// of locks released.
    pub async fn kill_member(&self, session_id: &str, member_id: &str) -> Result<u64> {
        let name = self.member_name(session_id, member_id).await?;
        let released = self.store.kill_member(session_id, member_id).await?;
        if let Some(name) = &name {
            self.post(
                session_id,
                "system",
                "@all",
                kind::NOTICE,
                &format!("member {name} killed"),
            )
            .await?;
        }
        tracing::info!(
            member = member_id,
            locks_released = released,
            "member killed"
        );
        Ok(released)
    }

    /// Members of a session.
    pub async fn members(&self, session_id: &str) -> Result<Vec<MemberRow>> {
        self.store.list_members(session_id).await
    }

    /// Number of members of a session.
    pub async fn count(&self, session_id: &str) -> Result<i64> {
        self.store.count_members(session_id).await
    }

    /// Puts a member to sleep (0 model calls until woken).
    pub async fn sleep(&self, session_id: &str, member_id: &str) -> Result<()> {
        self.store
            .set_member_status(session_id, member_id, state::SLEEPING)
            .await?;
        Ok(())
    }

    /// Wakes a member (state `active`) — **explicit** wake.
    pub async fn wake(&self, session_id: &str, member_id: &str) -> Result<()> {
        self.store
            .set_member_status(session_id, member_id, state::ACTIVE)
            .await?;
        Ok(())
    }

    /// Quota pause of a member (0 model calls, explicit resumption) + notice
    /// to the board (spec §7.4: "quota_paused + notice to the board").
    pub async fn pause_quota(&self, session_id: &str, member_id: &str) -> Result<()> {
        let name = self.member_name(session_id, member_id).await?;
        self.store
            .set_member_status(session_id, member_id, state::QUOTA_PAUSED)
            .await?;
        if let Some(name) = &name {
            self.post(
                session_id,
                "system",
                "@all",
                kind::NOTICE,
                &format!("membre {name} en pause quota"),
            )
            .await?;
        }
        Ok(())
    }

    /// Resumes a member (state `active`) — **explicit** resumption (never
    /// auto).
    ///
    /// Same effect as [`Self::wake`]: both names stay (spec §7.4 vocabulary),
    /// one shared body.
    pub async fn resume(&self, session_id: &str, member_id: &str) -> Result<()> {
        self.wake(session_id, member_id).await
    }

    // ---- Board (NX-052) --------------------------------------------------

    /// Posts to the board (auto id). The board is the only source of
    /// coordination.
    pub async fn post(
        &self,
        session_id: &str,
        author: &str,
        target: &str,
        kind: &str,
        body: &str,
    ) -> Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        self.store
            .post_board(session_id, &id, author, target, kind, body)
            .await
    }

    /// Posts visible to `target` (with `@`) posted after `since_ms`.
    pub async fn posts_for(
        &self,
        session_id: &str,
        target: &str,
        since_ms: i64,
    ) -> Result<Vec<BoardPostRow>> {
        self.store
            .board_posts_for(session_id, target, since_ms)
            .await
    }

    /// The whole board of a session.
    pub async fn board(&self, session_id: &str) -> Result<Vec<BoardPostRow>> {
        self.store.list_board(session_id).await
    }

    // ---- Locks (NX-056) --------------------------------------------------

    /// Acquires a file lock (TTL 30 min). `Conflict` → `-32903`.
    pub async fn acquire_lock(
        &self,
        session_id: &str,
        path: &str,
        owner: &str,
    ) -> Result<LockAcquisition> {
        let ok = self
            .store
            .acquire_lock(session_id, path, owner, LOCK_TTL_MS)
            .await?;
        Ok(if ok {
            LockAcquisition::Acquired
        } else {
            LockAcquisition::Conflict
        })
    }

    /// Releases a lock (only by its owner).
    pub async fn release_lock(&self, path: &str, owner: &str) -> Result<bool> {
        self.store.release_lock(path, owner).await
    }

    /// Releases the expired locks.
    pub async fn release_expired(&self) -> Result<u64> {
        self.store.release_expired_locks().await
    }

    /// Locks held by an owner.
    pub async fn locks_for_owner(&self, owner: &str) -> Result<Vec<FileLockRow>> {
        self.store.locks_for_owner(owner).await
    }

    // ---- Worktrees (NX-057) ---------------------------------------------

    /// Registers a worktree for a member.
    pub async fn create_worktree(
        &self,
        session_id: &str,
        path: &str,
        member_id: Option<&str>,
    ) -> Result<()> {
        self.store
            .create_worktree(session_id, path, member_id)
            .await
    }

    /// Worktrees of a session (with the state of the member).
    pub async fn worktrees(&self, session_id: &str) -> Result<Vec<WorktreeRow>> {
        self.store.list_worktrees(session_id).await
    }

    // ---- Recovery (NX-059, NX-060) ----------------------------------------

    /// Clean startup after crash (spec §9, NX-FU-01): delegates to
    /// [`Store::recover_orphans`] — recovery **by owner** (the sessions whose
    /// valid lease is held by another owner are left as-is) — then releases
    /// the expired locks:
    /// - open turns of the recovered sessions → `cancelled`;
    /// - open tool-calls of the recovered sessions → `failed`;
    /// - expired locks → released.
    ///
    /// Orphan worktrees are **listed** (via [`Self::doctor`]), never
    /// automatically deleted.
    pub async fn recover_on_startup(&self, owner: &str) -> Result<RecoveryReport> {
        let report = self
            .store
            .recover_orphans(owner, nexum_store::now_ms())
            .await?;
        let locks_released = self.store.release_expired_locks().await?;
        let turns_closed = report.turns_closed as u64;
        let tool_calls_failed = report.tool_calls_failed as u64;
        if turns_closed > 0 || locks_released > 0 || tool_calls_failed > 0 {
            tracing::info!(
                sessions = report.sessions,
                closed_turns = turns_closed,
                released_locks = locks_released,
                failed_tool_calls = tool_calls_failed,
                "startup recovery"
            );
        }
        Ok(RecoveryReport {
            turns_closed,
            locks_released,
            tool_calls_failed,
        })
    }

    /// `nexum doctor` (NX-061): detects and reports (deletes nothing) orphan
    /// worktrees, expired locks, inconsistencies of `seq`.
    pub async fn doctor(&self, session_id: &str) -> Result<DoctorReport> {
        let now = nexum_store::now_ms();
        let mut report = DoctorReport::default();

        // Worktrees without a living member (absent or killed).
        for wt in self.store.list_worktrees(session_id).await? {
            let orphan = matches!(wt.member_status.as_deref(), None | Some(state::KILLED));
            if orphan {
                report.orphan_worktrees.push(wt.path);
            }
        }

        // Expired locks (not yet released).
        for lock in self.store.list_locks(session_id).await? {
            if lock.expires_at < now {
                report.expired_locks.push(lock.path);
            }
        }

        // Inconsistencies of `seq` of the messages.
        let seqs = self.store.message_seqs(session_id).await?;
        report.seq_problems = seq_problems(&seqs);

        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn temp_store() -> Arc<Store> {
        let dir = std::env::temp_dir().join(format!("nexum-swarm-{}", uuid::Uuid::new_v4()));
        Arc::new(Store::open(dir.join("swarm.db")).await.unwrap())
    }

    /// 8 members created without corruption (gate M4): all present,
    /// roles/names intact.
    #[tokio::test]
    async fn eight_members_no_corruption() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        swarm
            .store()
            .create_session(sid, "/tmp", "mock")
            .await
            .unwrap();

        for i in 0..8 {
            swarm
                .create_member(
                    sid,
                    &format!("m{i}"),
                    &format!("member-{i}"),
                    role::WORKER,
                    None,
                )
                .await
                .unwrap();
        }

        assert_eq!(swarm.count(sid).await.unwrap(), 8);
        let members = swarm.members(sid).await.unwrap();
        assert_eq!(members.len(), 8);
        // Uniqueness of the names and roles intact (no corruption).
        let names: std::collections::BTreeSet<_> =
            members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names.len(), 8);
        assert!(
            members
                .iter()
                .all(|m| m.role == role::WORKER && m.status == state::ACTIVE)
        );
    }

    /// A post is visible to its target at the next turn (NX-052).
    #[tokio::test]
    async fn post_visible_to_target_next_turn() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        swarm
            .store()
            .create_session(sid, "/tmp", "mock")
            .await
            .unwrap();
        swarm
            .create_member(sid, "a", "alice", role::WORKER, None)
            .await
            .unwrap();
        swarm
            .create_member(sid, "b", "bob", role::WORKER, None)
            .await
            .unwrap();

        // bob posts to @alice after t0.
        swarm
            .post(sid, "bob", "@alice", kind::BRIEF, "do work A")
            .await
            .unwrap();
        swarm
            .post(sid, "bob", "@all", kind::MSG, "general info")
            .await
            .unwrap();

        // alice reads what is addressed to her (target @alice) + @all.
        let for_alice = swarm.posts_for(sid, "@alice", 0).await.unwrap();
        let bodies: Vec<&str> = for_alice.iter().map(|p| p.body.as_str()).collect();
        assert!(bodies.contains(&"do work A"));
        assert!(bodies.contains(&"general info"));

        // bob does NOT receive alice's brief (no implicit coordination).
        let for_bob = swarm.posts_for(sid, "@bob", 0).await.unwrap();
        let bob_bodies: Vec<&str> = for_bob.iter().map(|p| p.body.as_str()).collect();
        assert!(!bob_bodies.contains(&"do work A"));
        assert!(bob_bodies.contains(&"general info"));
    }

    /// A killed member releases its locks (NX-051 / §9).
    #[tokio::test]
    async fn kill_member_releases_locks() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        swarm
            .store()
            .create_session(sid, "/tmp", "mock")
            .await
            .unwrap();
        swarm
            .create_member(sid, "a", "alice", role::WORKER, None)
            .await
            .unwrap();

        assert!(matches!(
            swarm.acquire_lock(sid, "src/main.rs", "a").await.unwrap(),
            LockAcquisition::Acquired
        ));
        assert_eq!(swarm.locks_for_owner("a").await.unwrap().len(), 1);

        let released = swarm.kill_member(sid, "a").await.unwrap();
        assert_eq!(released, 1);
        assert_eq!(swarm.locks_for_owner("a").await.unwrap().len(), 0);
        let alice = swarm.members(sid).await.unwrap().pop().unwrap();
        assert_eq!(alice.status, state::KILLED);
    }

    /// Two members on the same path → the second receives a conflict
    /// (-32903) (NX-056).
    #[tokio::test]
    async fn lock_conflict_second_writer() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        swarm
            .store()
            .create_session(sid, "/tmp", "mock")
            .await
            .unwrap();

        assert!(matches!(
            swarm.acquire_lock(sid, "src/x.rs", "a").await.unwrap(),
            LockAcquisition::Acquired
        ));
        assert!(matches!(
            swarm.acquire_lock(sid, "src/x.rs", "b").await.unwrap(),
            LockAcquisition::Conflict
        ));
        assert_eq!(CONFLICT_CODE, -32903);

        // The same owner can re-acquire (no conflict with itself).
        assert!(matches!(
            swarm.acquire_lock(sid, "src/x.rs", "a").await.unwrap(),
            LockAcquisition::Acquired
        ));
    }

    /// Expired lock (TTL) released at startup (NX-056).
    #[tokio::test]
    async fn expired_lock_released_on_startup() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        swarm
            .store()
            .create_session(sid, "/tmp", "mock")
            .await
            .unwrap();

        // Lock with TTL 1 ms → expired after a short while.
        store
            .acquire_lock(sid, "src/old.rs", "ghost", 1)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let released = swarm.release_expired().await.unwrap();
        assert!(released >= 1);
        // The path is free: another owner can acquire it.
        assert!(matches!(
            swarm.acquire_lock(sid, "src/old.rs", "c").await.unwrap(),
            LockAcquisition::Acquired
        ));
    }

    /// Recovery: crash mid-turn → clean startup (NX-059).
    #[tokio::test]
    async fn recover_on_startup_after_crash() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();

        // Simulates a crash: an open turn + an in_progress shell tool.
        store.begin_turn("t1", sid).await.unwrap();
        store
            .record_tool_call("tc1", sid, "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        // The test session has no lease (canonical crash case).
        let report = swarm.recover_on_startup("owner-a").await.unwrap();
        assert_eq!(report.turns_closed, 1);
        assert_eq!(report.tool_calls_failed, 1);

        // The turn is closed as `cancelled`, the tool is `failed`
        // "uncertain state".
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
        let calls = store.open_tool_calls(sid).await.unwrap();
        assert!(calls.is_empty(), "0 pending tool-calls after recovery");
    }

    /// Recovery: a session whose valid lease is held by another owner is
    /// never touched (NX-FU-01).
    #[tokio::test]
    async fn recover_on_startup_skips_lease_held_by_other_owner() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", sid).await.unwrap();

        // "b" holds a valid lease on the session.
        store
            .acquire_lease(sid, "b", nexum_store::LEASE_TTL_MS, nexum_store::now_ms())
            .await
            .unwrap();

        let report = swarm.recover_on_startup("owner-a").await.unwrap();
        assert_eq!(report, RecoveryReport::default(), "rapport : {report:?}");

        // The turn stays open: the session of "b" is not recovered.
        assert_eq!(
            store.in_progress_turns(sid).await.unwrap(),
            vec!["t1".to_string()]
        );
    }

    /// Monitor: wakes up only in case of stall (gate M4).
    #[test]
    fn monitor_wakes_only_on_stall() {
        let window = 60_000i64;
        let now = 1_000_000i64;
        // Tool in_progress → no wake.
        assert!(!monitor_should_wake(1, Some(now - 1_000), now, window));
        // Turn ended recently (within the window) → no wake.
        assert!(!monitor_should_wake(0, Some(now - 1_000), now, window));
        // No tool, last turn outside the window → stall → wake.
        assert!(monitor_should_wake(0, Some(now - 120_000), now, window));
        // Nothing at all → stall → wake.
        assert!(monitor_should_wake(0, None, now, window));
    }

    /// Quota: a `quota_paused` member blocks the model calls (gate M4).
    #[test]
    fn quota_paused_blocks_model() {
        assert!(member_model_blocked(state::QUOTA_PAUSED));
        assert!(member_model_blocked(state::SLEEPING));
        assert!(member_model_blocked(state::KILLED));
        assert!(!member_model_blocked(state::ACTIVE));
        assert!(!member_model_blocked(state::WAITING));
    }

    /// Quota pause → notice to the board (NX-055 / §7.4).
    #[tokio::test]
    async fn quota_pause_posts_board_notice() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        swarm
            .store()
            .create_session(sid, "/tmp", "mock")
            .await
            .unwrap();
        swarm
            .create_member(sid, "a", "alice", role::WORKER, None)
            .await
            .unwrap();

        swarm.pause_quota(sid, "a").await.unwrap();

        // alice is quota_paused (blocks the model) and a notice is on the
        // board.
        let alice = swarm.members(sid).await.unwrap().pop().unwrap();
        assert_eq!(alice.status, state::QUOTA_PAUSED);
        assert!(member_model_blocked(&alice.status));
        let board = swarm.board(sid).await.unwrap();
        assert!(
            board
                .iter()
                .any(|p| p.kind == kind::NOTICE && p.body.contains("alice"))
        );

        // Explicit resumption (never auto) → active again.
        swarm.resume(sid, "a").await.unwrap();
        let alice = swarm.members(sid).await.unwrap().pop().unwrap();
        assert_eq!(alice.status, state::ACTIVE);
        assert!(!member_model_blocked(&alice.status));
    }

    /// Doctor: detects orphan worktrees + expired locks, deletes nothing
    /// (NX-061).
    #[tokio::test]
    async fn doctor_reports_orphans_and_expired() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();

        // Orphan worktree (killed member).
        swarm
            .create_member(sid, "a", "alice", role::WORKER, None)
            .await
            .unwrap();
        swarm
            .create_worktree(sid, "wt-alice", Some("a"))
            .await
            .unwrap();
        swarm.kill_member(sid, "a").await.unwrap();

        // Expired lock.
        store
            .acquire_lock(sid, "src/p.rs", "ghost", 1)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let report = swarm.doctor(sid).await.unwrap();
        assert!(!report.is_clean());
        assert!(report.orphan_worktrees.contains(&"wt-alice".to_string()));
        assert!(report.expired_locks.contains(&"src/p.rs".to_string()));
        // The doctor deletes nothing: the worktree and the lock persist.
        assert_eq!(swarm.worktrees(sid).await.unwrap().len(), 1);
    }
}
