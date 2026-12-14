//! nexum-swarm — Board SQL, membres, worktrees, sleep/wake, reprise (M4).
//!
//! Couche de logique swarm au-dessus de [`nexum_store`] (spec §7.4 et §9).
//! Le board est la **seule** source de coordination ; les membres sont des
//! sessions ACP enfant gérées ailleurs (ACP/CLI). Ce crate ne parle au modèle
//! que via `core` (les membres = tours enfants), jamais via un backend direct.
#![cfg_attr(test, allow(clippy::expect_used, clippy::unwrap_used))]

use std::sync::Arc;

use nexum_store::{BoardPostRow, FileLockRow, MemberRow, Result, Store, WorktreeRow};

// ---------------------------------------------------------------------------
// Constantes du domaine (spec §7.4, §7.4.1, §7.5)
// ---------------------------------------------------------------------------

/// TTL d'un lock de fichier : 30 minutes (spec §7.4.1).
pub const LOCK_TTL_MS: i64 = 30 * 60 * 1000;

/// Code JSON-RPC « conflit d'ownership » (spec §7.5).
pub const CONFLICT_CODE: i64 = -32903;

/// États d'un membre (spec §7.4).
pub mod state {
    /// Actif (peut appeler le modèle).
    pub const ACTIVE: &str = "active";
    /// En attente de travail.
    pub const WAITING: &str = "waiting";
    /// Endormi (0 call modèle jusqu'au réveil).
    pub const SLEEPING: &str = "sleeping";
    /// Tué (locks libérés, non ressuscité automatiquement).
    pub const KILLED: &str = "killed";
    /// Quota épuisé (0 call modèle, reprise explicite).
    pub const QUOTA_PAUSED: &str = "quota_paused";
}

/// Types de post du board (spec §7.4).
pub mod kind {
    /// Message simple.
    pub const MSG: &str = "msg";
    /// Brief public (coordination persistée).
    pub const BRIEF: &str = "brief";
    /// Avancement.
    pub const PROGRESS: &str = "progress";
    /// Question.
    pub const QUESTION: &str = "question";
    /// Notification (ex. quota, mort d'un membre).
    pub const NOTICE: &str = "notice";
}

/// Rôles d'un membre (spec §7.4).
pub mod role {
    /// Coordinateur (délégation proposée).
    pub const COORDINATOR: &str = "coordinator";
    /// Travailleur.
    pub const WORKER: &str = "worker";
    /// Vérificateur (vérification par les pairs).
    pub const VERIFIER: &str = "verifier";
    /// Monitor (silencieux, réveille sur stall).
    pub const MONITOR: &str = "monitor";
}

/// Voies d'effet d'un tool-call (spec §9, idempotence).
pub mod side_effect {
    /// Aucun effet (ré-exécutable sans risque).
    pub const NONE: &str = "none";
    /// Écriture fs (réapplication sûre, signalée).
    pub const FS: &str = "fs";
    /// Shell (non idempotent).
    pub const SHELL: &str = "shell";
    /// Externe (non idempotent).
    pub const EXTERNAL: &str = "external";
}

/// Résultat d'une acquisition de lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockAcquisition {
    /// Lock acquis (ou réacquis par son propriétaire).
    Acquired,
    /// Conflit d'ownership : un autre tient le lock (à mapper `-32903`).
    Conflict,
}

/// Rapport de reprise au démarrage (spec §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// Tours en cours fermés en `cancelled`.
    pub turns_closed: u64,
    /// Locks périmés libérés.
    pub locks_released: u64,
    /// Tool-calls non idempotents marqués `failed` (« état incertain »).
    pub tool_calls_failed: u64,
}

/// Rapport de `nexum doctor` (NX-061) : ne supprime rien.
#[derive(Debug, Clone, Default)]
pub struct DoctorReport {
    /// Worktrees sans membre vivant.
    pub orphan_worktrees: Vec<String>,
    /// Locks périmés (non encore libérés).
    pub expired_locks: Vec<String>,
    /// Incohérences de `seq` par session.
    pub seq_problems: Vec<String>,
}

impl DoctorReport {
    /// Le rapport est-il sans anomalie ?
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.orphan_worktrees.is_empty()
            && self.expired_locks.is_empty()
            && self.seq_problems.is_empty()
    }
}

// ---------------------------------------------------------------------------
// Fonctions pures (testables sans base)
// ---------------------------------------------------------------------------

/// Un membre bloque-t-il les appels au modèle (dort, quota épuisé, tué) ?
///
/// Le moteur (via `core`) n'appelle le modèle pour un membre que si ce
/// prédicat est faux. Le réveil / la reprise de quota sont **explicites**.
#[must_use]
pub fn member_model_blocked(status: &str) -> bool {
    matches!(
        status,
        state::SLEEPING | state::QUOTA_PAUSED | state::KILLED
    )
}

/// Le `@monitor` doit-il se réveiller (stall) ?
///
/// Silencieux tant que tout avance : s'il reste un tool `in_progress`, ou si un
/// tour s'est terminé dans la fenêtre `window_ms`, il ne poste rien. Sinon
/// (aucun tool en cours et aucun tour terminé sur la fenêtre) → stall.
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

/// Rend le board en bloc texte (injection en début de tour de chaque membre).
#[must_use]
pub fn render_board(posts: &[BoardPostRow]) -> String {
    posts
        .iter()
        .map(|p| format!("[{}] {} -> {} : {}", p.kind, p.author, p.target, p.body))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Détecte des incohérences de `seq` (non positives ou dupliquées).
#[must_use]
pub fn seq_problems(seqs: &[i64]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for s in seqs {
        if *s <= 0 {
            problems.push(format!("seq non positif : {s}"));
        }
        if !seen.insert(*s) {
            problems.push(format!("seq dupliqué : {s}"));
        }
    }
    problems
}

// ---------------------------------------------------------------------------
// Swarm : façade sur le store
// ---------------------------------------------------------------------------

/// Façade swarm sur le store (membres, board, locks, worktrees, reprise).
#[derive(Clone)]
pub struct Swarm {
    store: Arc<Store>,
}

impl Swarm {
    /// Crée la façade sur un store partagé.
    #[must_use]
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    /// Store sous-jacent (accès direct pour le moteur / ACP).
    #[must_use]
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    // ---- Membres (NX-051) ------------------------------------------------

    /// Crée un membre (session ACP enfant), état initial `active`.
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

    /// Transition d'état d'un membre (loggée) ; retourne l'ancien état.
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
            tracing::info!(member = member_id, de = %prev, vers = %status, "transition d'état de membre");
        }
        Ok(old)
    }

    /// Tue un membre : état `killed` + libération de ses locks + notice au board
    /// (spec §9 : « un notice est posté au board »). Retourne le nb de locks libérés.
    pub async fn kill_member(&self, session_id: &str, member_id: &str) -> Result<u64> {
        let name = self
            .store
            .list_members(session_id)
            .await?
            .into_iter()
            .find(|m| m.id == member_id)
            .map(|m| m.name);
        let released = self.store.kill_member(session_id, member_id).await?;
        if let Some(name) = &name {
            self.post(
                session_id,
                "system",
                "@all",
                kind::NOTICE,
                &format!("membre {name} tué"),
            )
            .await?;
        }
        tracing::info!(member = member_id, locks_libérés = released, "membre tué");
        Ok(released)
    }

    /// Membres d'une session.
    pub async fn members(&self, session_id: &str) -> Result<Vec<MemberRow>> {
        self.store.list_members(session_id).await
    }

    /// Nombre de membres d'une session.
    pub async fn count(&self, session_id: &str) -> Result<i64> {
        self.store.count_members(session_id).await
    }

    /// Met un membre en veille (0 call modèle jusqu'au réveil).
    pub async fn sleep(&self, session_id: &str, member_id: &str) -> Result<()> {
        self.store
            .set_member_status(session_id, member_id, state::SLEEPING)
            .await?;
        Ok(())
    }

    /// Réveille un membre (état `active`) — réveil **explicite**.
    pub async fn wake(&self, session_id: &str, member_id: &str) -> Result<()> {
        self.store
            .set_member_status(session_id, member_id, state::ACTIVE)
            .await?;
        Ok(())
    }

    /// Pause quota d'un membre (0 call modèle, reprise explicite) + notice au board
    /// (spec §7.4 : « quota_paused + notice au board »).
    pub async fn pause_quota(&self, session_id: &str, member_id: &str) -> Result<()> {
        let name = self
            .store
            .list_members(session_id)
            .await?
            .into_iter()
            .find(|m| m.id == member_id)
            .map(|m| m.name);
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

    /// Reprend un membre (état `active`) — reprise **explicite** (jamais auto).
    pub async fn resume(&self, session_id: &str, member_id: &str) -> Result<()> {
        self.store
            .set_member_status(session_id, member_id, state::ACTIVE)
            .await?;
        Ok(())
    }

    // ---- Board (NX-052) --------------------------------------------------

    /// Poste sur le board (id auto). Le board est la seule source de coordination.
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

    /// Posts visibles par `target` (avec `@`) postés après `since_ms`.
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

    /// Tout le board d'une session.
    pub async fn board(&self, session_id: &str) -> Result<Vec<BoardPostRow>> {
        self.store.list_board(session_id).await
    }

    // ---- Locks (NX-056) --------------------------------------------------

    /// Acquiert un lock de fichier (TTL 30 min). `Conflict` → `-32903`.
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

    /// Libère un lock (seulement par son propriétaire).
    pub async fn release_lock(&self, path: &str, owner: &str) -> Result<bool> {
        self.store.release_lock(path, owner).await
    }

    /// Libère les locks périmés.
    pub async fn release_expired(&self) -> Result<u64> {
        self.store.release_expired_locks().await
    }

    /// Locks détenus par un propriétaire.
    pub async fn locks_for_owner(&self, owner: &str) -> Result<Vec<FileLockRow>> {
        self.store.locks_for_owner(owner).await
    }

    // ---- Worktrees (NX-057) ---------------------------------------------

    /// Enregistre un worktree pour un membre.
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

    /// Worktrees d'une session (avec l'état du membre).
    pub async fn worktrees(&self, session_id: &str) -> Result<Vec<WorktreeRow>> {
        self.store.list_worktrees(session_id).await
    }

    // ---- Reprise (NX-059, NX-060) ----------------------------------------

    /// Démarrage propre après crash (spec §9, NX-FU-01) : délègue à
    /// [`Store::recover_orphans`] — reprise **par propriétaire** (les
    /// sessions dont un autre owner tient un lease valide sont laissées
    /// telles quelles) — puis libère les locks périmés :
    /// - tours ouverts des sessions reprises → `cancelled` ;
    /// - tool-calls ouverts des sessions reprises → `failed` ;
    /// - locks périmés → libérés.
    ///
    /// Les worktrees orphelines sont **listés** (via [`Self::doctor`]), jamais
    /// supprimés automatiquement.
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
                tours_fermés = turns_closed,
                locks_libérés = locks_released,
                tool_calls_clos = tool_calls_failed,
                "reprise au démarrage"
            );
        }
        Ok(RecoveryReport {
            turns_closed,
            locks_released,
            tool_calls_failed,
        })
    }

    /// `nexum doctor` (NX-061) : détecte et rapporte (ne supprime rien)
    /// worktrees orphelines, locks périmés, incohérences de `seq`.
    pub async fn doctor(&self, session_id: &str) -> Result<DoctorReport> {
        let now = nexum_store::now_ms();
        let mut report = DoctorReport::default();

        // Worktrees sans membre vivant (absent ou tué).
        for wt in self.store.list_worktrees(session_id).await? {
            let orphan = matches!(wt.member_status.as_deref(), None | Some(state::KILLED));
            if orphan {
                report.orphan_worktrees.push(wt.path);
            }
        }

        // Locks périmés (non encore libérés).
        for lock in self.store.list_locks(session_id).await? {
            if lock.expires_at < now {
                report.expired_locks.push(lock.path);
            }
        }

        // Incohérences de `seq` des messages.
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

    /// 8 membres créés sans corruption (gate M4) : tous présents, rôles/noms intacts.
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
        // Unicité des noms et rôles intacts (pas de corruption).
        let names: std::collections::BTreeSet<_> =
            members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names.len(), 8);
        assert!(
            members
                .iter()
                .all(|m| m.role == role::WORKER && m.status == state::ACTIVE)
        );
    }

    /// Un post est visible par son target au tour suivant (NX-052).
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

        // bob poste à @alice après t0.
        swarm
            .post(sid, "bob", "@alice", kind::BRIEF, "fais le travail A")
            .await
            .unwrap();
        swarm
            .post(sid, "bob", "@all", kind::MSG, "info générale")
            .await
            .unwrap();

        // alice lit ce qui lui est destiné (target @alice) + @all.
        let for_alice = swarm.posts_for(sid, "@alice", 0).await.unwrap();
        let bodies: Vec<&str> = for_alice.iter().map(|p| p.body.as_str()).collect();
        assert!(bodies.contains(&"fais le travail A"));
        assert!(bodies.contains(&"info générale"));

        // bob ne reçoit PAS le brief d'alice (pas de coordination implicite).
        let for_bob = swarm.posts_for(sid, "@bob", 0).await.unwrap();
        let bob_bodies: Vec<&str> = for_bob.iter().map(|p| p.body.as_str()).collect();
        assert!(!bob_bodies.contains(&"fais le travail A"));
        assert!(bob_bodies.contains(&"info générale"));
    }

    /// Un membre tué libère ses locks (NX-051 / §9).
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

    /// Deux membres sur le même chemin → le second reçoit un conflit (-32903) (NX-056).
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

        // Le même propriétaire peut réacquérir (pas de conflit avec soi-même).
        assert!(matches!(
            swarm.acquire_lock(sid, "src/x.rs", "a").await.unwrap(),
            LockAcquisition::Acquired
        ));
    }

    /// Lock périmé (TTL) libéré au démarrage (NX-056).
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

        // Lock avec TTL 1 ms → périmé après un court instant.
        store
            .acquire_lock(sid, "src/old.rs", "ghost", 1)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let released = swarm.release_expired().await.unwrap();
        assert!(released >= 1);
        // Le chemin est libre : un autre propriétaire peut l'acquérir.
        assert!(matches!(
            swarm.acquire_lock(sid, "src/old.rs", "c").await.unwrap(),
            LockAcquisition::Acquired
        ));
    }

    /// Reprise : crash mid-turn → démarrage propre (NX-059).
    #[tokio::test]
    async fn recover_on_startup_after_crash() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();

        // Simule un crash : un tour ouvert + un tool shell in_progress.
        store.begin_turn("t1", sid).await.unwrap();
        store
            .record_tool_call("tc1", sid, "t1", 1, "execute", "in_progress", "{}", "shell")
            .await
            .unwrap();

        // La session du test n'a pas de lease (cas canonique crash).
        let report = swarm.recover_on_startup("owner-a").await.unwrap();
        assert_eq!(report.turns_closed, 1);
        assert_eq!(report.tool_calls_failed, 1);

        // Le tour est fermé `cancelled`, le tool est `failed` « état incertain ».
        assert_eq!(
            store.turn_stop_reason("t1").await.unwrap().as_deref(),
            Some("cancelled")
        );
        let calls = store.open_tool_calls(sid).await.unwrap();
        assert!(calls.is_empty(), "0 tool-call pending après reprise");
    }

    /// Reprise : une session dont un autre owner tient un lease valide n'est
    /// jamais touchée (NX-FU-01).
    #[tokio::test]
    async fn recover_on_startup_skips_lease_held_by_other_owner() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();
        store.begin_turn("t1", sid).await.unwrap();

        // « b » tient un lease valide sur la session.
        store
            .acquire_lease(sid, "b", nexum_store::LEASE_TTL_MS, nexum_store::now_ms())
            .await
            .unwrap();

        let report = swarm.recover_on_startup("owner-a").await.unwrap();
        assert_eq!(report, RecoveryReport::default(), "rapport : {report:?}");

        // Le tour reste ouvert : la session de « b » n'est pas reprise.
        assert_eq!(
            store.in_progress_turns(sid).await.unwrap(),
            vec!["t1".to_string()]
        );
    }

    /// Monitor : se réveille uniquement en cas de stall (gate M4).
    #[test]
    fn monitor_wakes_only_on_stall() {
        let window = 60_000i64;
        let now = 1_000_000i64;
        // Tool in_progress → pas de réveil.
        assert!(!monitor_should_wake(1, Some(now - 1_000), now, window));
        // Tour terminé il y a peu (dans la fenêtre) → pas de réveil.
        assert!(!monitor_should_wake(0, Some(now - 1_000), now, window));
        // Aucun tool, dernier tour hors fenêtre → stall → réveil.
        assert!(monitor_should_wake(0, Some(now - 120_000), now, window));
        // Rien du tout → stall → réveil.
        assert!(monitor_should_wake(0, None, now, window));
    }

    /// Quota : un membre `quota_paused` bloque les appels au modèle (gate M4).
    #[test]
    fn quota_paused_blocks_model() {
        assert!(member_model_blocked(state::QUOTA_PAUSED));
        assert!(member_model_blocked(state::SLEEPING));
        assert!(member_model_blocked(state::KILLED));
        assert!(!member_model_blocked(state::ACTIVE));
        assert!(!member_model_blocked(state::WAITING));
    }

    /// Pause quota → notice au board (NX-055 / §7.4).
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

        // alice est quota_paused (bloque le modèle) et une notice est au board.
        let alice = swarm.members(sid).await.unwrap().pop().unwrap();
        assert_eq!(alice.status, state::QUOTA_PAUSED);
        assert!(member_model_blocked(&alice.status));
        let board = swarm.board(sid).await.unwrap();
        assert!(
            board
                .iter()
                .any(|p| p.kind == kind::NOTICE && p.body.contains("alice"))
        );

        // Reprene explicite (jamais auto) → active à nouveau.
        swarm.resume(sid, "a").await.unwrap();
        let alice = swarm.members(sid).await.unwrap().pop().unwrap();
        assert_eq!(alice.status, state::ACTIVE);
        assert!(!member_model_blocked(&alice.status));
    }

    /// Doctor : détecte worktrees orphelines + locks périmés, ne supprime rien (NX-061).
    #[tokio::test]
    async fn doctor_reports_orphans_and_expired() {
        let store = temp_store().await;
        let swarm = Swarm::new(store.clone());
        let sid = "swarm-root";
        store.create_session(sid, "/tmp", "mock").await.unwrap();

        // Worktree orphelin (membre tué).
        swarm
            .create_member(sid, "a", "alice", role::WORKER, None)
            .await
            .unwrap();
        swarm
            .create_worktree(sid, "wt-alice", Some("a"))
            .await
            .unwrap();
        swarm.kill_member(sid, "a").await.unwrap();

        // Lock périmé.
        store
            .acquire_lock(sid, "src/p.rs", "ghost", 1)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;

        let report = swarm.doctor(sid).await.unwrap();
        assert!(!report.is_clean());
        assert!(report.orphan_worktrees.contains(&"wt-alice".to_string()));
        assert!(report.expired_locks.contains(&"src/p.rs".to_string()));
        // Le doctor ne supprime rien : le worktree et le lock persistent.
        assert_eq!(swarm.worktrees(sid).await.unwrap().len(), 1);
    }
}
