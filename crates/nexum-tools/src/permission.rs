//! Permission mediation (backlog NX-032).
//!
//! - **Default `ask`**: without a rule, the call goes to the user.
//! - **Persisted rules**: `permission_rules` (store), they survive
//!   restart; `scope` = operation family (`shell`, `fs:read`,
//!   `fs:write`, `fs:edit`, `fs:list`).
//! - **`deny` > `allow`**: a single `deny` rule wins.
//! - **Compound → `ask`** (M4, fail-closed): a compound shell command
//!   (composition, redirection, newline — [`is_compound_shell`]) can never
//!   be silently authorized: the `allow` rules do not apply to it (`deny`
//!   priority kept) and it never persists an "always" rule.
//! - Every path (fs, shell, client terminal, MCP) goes through this gate.
//!
//! On store error: `ask` (fail-closed, never a silent authorization).

use nexum_store::{Store, contains_secret};
use serde_json::Value;

/// Result of the gate evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionAction {
    /// Allowed by a rule.
    Allow,
    /// Denied by a rule.
    Deny,
    /// No rule: ask the user.
    Ask,
}

/// User decision (brought back by the voting path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    /// Allow once.
    AllowOnce,
    /// Allow and memorize a rule.
    AllowAlways,
    /// Deny (once; the denial is never memorized).
    Deny,
}

/// Permission gate fed by the store.
#[derive(Clone)]
pub struct PermissionGate {
    store: Store,
}

impl PermissionGate {
    /// Builds the gate on an existing store.
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Evaluates a call.
    ///
    /// - `scope`: `shell` or `fs:<op>` (produced by [`scope_and_target`]);
    /// - `target`: the target of the operation (fully normalized shell
    ///   command, file path, ...) for the `prefix` patterns.
    ///
    /// `shell` prefix matching is word-bounded (P0-E): a rule `git`
    /// allows neither `gitk` nor `gitlab`; paths (`fs`) stay a simple
    /// prefix.
    ///
    /// M4/H1 (fail-closed): for a **compound** `shell` command
    /// ([`is_compound_shell`], including a newline composition flattened
    /// into `"; "`), the `allow` rules are ignored — the `deny` rules
    /// still apply — and the decision is `ask`. Consistency with the
    /// persistence guard: a compound can NEVER be silently authorized,
    /// neither by a recent rule nor by an old rule (target = 1st word)
    /// persisted before the fix. False positives (quoted operator) cost a
    /// prompt: acceptable, fail-closed.
    pub async fn evaluate(&self, session_id: &str, scope: &str, target: &str) -> PermissionAction {
        let Ok(rules) = self.store.permission_rules(session_id).await else {
            tracing::warn!(
                scope,
                "gate : store indisponible — décision `ask` (fail-closed)"
            );
            return PermissionAction::Ask;
        };
        let word_boundary = scope == "shell";
        // M4: a compound shell command can never be silently authorized —
        // `allow` ignored, `deny` priority kept.
        let compound_shell = word_boundary && is_compound_shell(target);
        let mut allow = false;
        for rule in &rules {
            if rule.scope != scope || !matches_rule(&rule.rule, target, word_boundary) {
                continue;
            }
            match rule.decision.as_str() {
                "deny" => return PermissionAction::Deny,
                "allow" if !compound_shell => allow = true,
                _ => {}
            }
        }
        if allow {
            PermissionAction::Allow
        } else {
            PermissionAction::Ask
        }
    }

    /// Memorizes a rule after an "always" vote (NX-032).
    ///
    /// C7 (defense in depth): a prefix containing a secret is NEVER
    /// persisted — it would survive restart in clear in
    /// `permission_rules.rule`. When the engine guard already degrades the
    /// vote to AllowOnce, this path is not reached; the guard below covers
    /// direct paths to `remember`. Normal return without write (the
    /// AllowOnce decision is already applied upstream in that case) and
    /// logging without any content (rule 6).
    pub async fn remember(
        &self,
        session_id: Option<&str>,
        scope: &str,
        prefix: &str,
        allow: bool,
    ) -> Result<(), nexum_store::Error> {
        if contains_secret(prefix) {
            tracing::warn!(
                scope,
                "gate : règle AllowAlways non persistée — secret détecté dans la cible"
            );
            return Ok(());
        }
        let id = uuid_like();
        let rule = if prefix.is_empty() {
            "{}".to_owned()
        } else {
            Value::Object(serde_json::Map::from_iter([(
                "prefix".to_owned(),
                Value::String(prefix.to_owned()),
            )]))
            .to_string()
        };
        self.store
            .add_permission_rule(
                &id,
                session_id,
                scope,
                &rule,
                if allow { "allow" } else { "deny" },
            )
            .await
    }
}

/// Scope and target of a call for the gate (NX-032, P0-E) — single source,
/// shared by the engine (`nexum-core`), ACP and the tests:
/// - `shell` → target = **full command** normalized (trim + collapse of
///   inner whitespaces) — no longer the first word alone: a rule `git push`
///   must be able to deny `git push --force` without touching `git pull`;
///   newlines (`\r\n`, `\n`, `\r`) are replaced by `"; "` BEFORE the
///   collapse (H1): the PTY executes them as a real command separator, the
///   target must stay faithful to what the shell executes and
///   [`is_compound_shell`] must see the composition (`\n` → space would be
///   an invisible composition);
/// - `fs` → `fs:<op>` + path (unchanged);
/// - other → name alone.
#[must_use]
pub fn scope_and_target(name: &str, args: &serde_json::Value) -> (String, String) {
    match name {
        "shell" => {
            let cmd = args
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            // H1: `\n` (and `\r\n`, `\r`) is a real command separator for
            // the shell (the PTY executes each line); replaced by `"; "`
            // BEFORE the whitespace collapse, otherwise it would become a
            // space and the composition would be invisible to
            // `is_compound_shell` (`echo x\nrm -rf /` would be judged
            // simple). Ordered replacement (not a
            // `replace(['\r', '\n'], …)` in a single pass): a CRLF must
            // produce ONE separator, not two.
            let mut flattened = cmd.to_owned();
            for sep in ["\r\n", "\n", "\r"] {
                flattened = flattened.replace(sep, "; ");
            }
            let normalized = flattened.split_whitespace().collect::<Vec<_>>().join(" ");
            ("shell".to_owned(), normalized)
        }
        "fs" => {
            let op = args
                .get("op")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("read");
            let path = args
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            (format!("fs:{op}"), path.to_owned())
        }
        other => (other.to_owned(), String::new()),
    }
}

/// True if the command contains a composition operator (`&&`, `||`, `|`,
/// `;`, `&`, backtick, `$(`) or a redirection (`>`, `<` — H2: a redirection
/// is a mutation outside the fs gate, the command must not be judged
/// "simple") — best-effort without a parser (NX-033), false positives
/// (operator quoted in a string) are fail-closed.
#[must_use]
pub fn is_compound_shell(cmd: &str) -> bool {
    cmd.contains('|')
        || cmd.contains(';')
        || cmd.contains('&')
        || cmd.contains('`')
        || cmd.contains("$(")
        || cmd.contains('>')
        || cmd.contains('<')
}

/// JSON pattern: `{ "prefix": "…" }` (prefix of `target`); `{}` = all.
///
/// The rule prefix is normalized at match time (trim + collapse of inner
/// whitespaces): old rules (1st word, possibly suffixed with a space) stay
/// functional. `word_boundary` (scope `shell`, P0-E) requires the match to
/// stop on a whitespace, a `;` (composition separator produced by the
/// newline normalization, H1: `git push` must match `git push; echo hi`) or
/// the end: `git` matches neither `gitk` nor `gitlab`. An empty prefix (or
/// whitespace only) stays "all". Paths (fs) pass with
/// `word_boundary = false`: simple `starts_with`, a word boundary has no
/// object on a path.
fn matches_rule(rule_json: &str, target: &str, word_boundary: bool) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(rule_json) else {
        return false;
    };
    let Some(p) = v.get("prefix").and_then(Value::as_str) else {
        return true;
    };
    let p = p.split_whitespace().collect::<Vec<_>>().join(" ");
    if p.is_empty() {
        return true;
    }
    if !target.starts_with(&p) {
        return false;
    }
    !word_boundary
        || target.len() == p.len()
        || target[p.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == ';')
}

/// Unique rule identifier (nanos + counter + pid; no `uuid` dependency to
/// stay light here).
fn uuid_like() -> String {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut hasher);
    COUNTER.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    format!("{:016x}-{:04x}", hasher.finish(), std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(100);

    /// P0-E #5: tests produce targets through the production path
    /// (`scope_and_target`), never artificial targets.
    fn shell_target(cmd: &str) -> String {
        scope_and_target("shell", &serde_json::json!({ "command": cmd })).1
    }

    async fn gate() -> PermissionGate {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("nexum-perm-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        PermissionGate::new(Store::open(&path).await.unwrap())
    }

    #[tokio::test]
    async fn default_is_ask() {
        let g = gate().await;
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("git status")).await,
            PermissionAction::Ask
        );
    }

    /// P0-E: the `shell` target is the full normalized command; a rule
    /// `git` (AllowAlways) keeps `git status` but catches neither `gitk`
    /// nor `gitlab` (word boundary).
    #[tokio::test]
    async fn rule_git_does_not_match_gitk_nor_gitlab() {
        // Normalization: trim + collapse of inner whitespaces.
        assert_eq!(shell_target("   echo    x  "), "echo x");
        // A compound command stays a full target (the persistence refusal
        // is elsewhere: core guard + absent ACP option).
        assert_eq!(shell_target("echo x && rm -rf /"), "echo x && rm -rf /");

        let g = gate().await;
        g.remember(Some("s1"), "shell", &shell_target("git"), true)
            .await
            .unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("git status")).await,
            PermissionAction::Allow
        );
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("gitk")).await,
            PermissionAction::Ask
        );
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("gitlab ci")).await,
            PermissionAction::Ask
        );
    }

    /// P0-E: deny/allow priority on production targets — a rule `git push`
    /// (deny) refuses `git push --force` without touching `git pull`.
    #[tokio::test]
    async fn deny_beats_allow() {
        let g = gate().await;
        g.remember(Some("s1"), "shell", &shell_target("git"), true)
            .await
            .unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("git status")).await,
            PermissionAction::Allow
        );
        g.remember(Some("s1"), "shell", &shell_target("git push"), false)
            .await
            .unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("git push --force"))
                .await,
            PermissionAction::Deny
        );
        // The broader rule remains effective on other targets.
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("git pull")).await,
            PermissionAction::Allow
        );
    }

    /// C7 (defense in depth): a prefix containing a secret (fictitious
    /// marker, bearer family) is NEVER persisted — no row in the database,
    /// Ok return (the AllowOnce decision is already applied upstream in
    /// that case) and `Ask` decision afterwards (the log carries no
    /// content, rule 6).
    #[tokio::test]
    async fn remember_with_secret_persists_nothing() {
        let g = gate().await;
        let target = shell_target("curl -H 'Authorization: Bearer abcdef123456789' api");
        g.remember(Some("s1"), "shell", &target, true)
            .await
            .unwrap();
        assert!(
            g.store.permission_rules("s1").await.unwrap().is_empty(),
            "aucune règle ne doit être persistée (secret dans la cible)"
        );
        // Without a persisted rule, the same target goes back through the
        // vote (Ask).
        assert_eq!(
            g.evaluate("s1", "shell", &target).await,
            PermissionAction::Ask
        );
    }

    /// C7: an ordinary prefix is persisted VERBATIM (no over-redaction by
    /// the guard) and remains functional.
    #[tokio::test]
    async fn remember_ordinary_prefix_persists_verbatim() {
        let g = gate().await;
        let target = shell_target("git status");
        g.remember(Some("s1"), "shell", &target, true)
            .await
            .unwrap();
        let rules = g.store.permission_rules("s1").await.unwrap();
        assert_eq!(rules.len(), 1, "la règle ordinaire est persistée");
        let expected = serde_json::json!({ "prefix": "git status" }).to_string();
        assert_eq!(
            rules[0].rule, expected,
            "persistée verbatim : {:?}",
            rules[0].rule
        );
        assert_eq!(
            g.evaluate("s1", "shell", &target).await,
            PermissionAction::Allow
        );
    }

    /// C7 (fail-closed): a `deny` rule redacted by the v4 migration is
    /// INERT at matching — its original target is no longer recognized:
    /// neither `Allow` (no allow rule) nor `Deny` (the redacted deny no
    /// longer matches the original target) → `Ask`.
    #[tokio::test]
    async fn redacted_deny_rule_is_inert_fail_closed() {
        let g = gate().await;
        // Simulated post-migration state: the deny as redacted in the
        // database (the fictitious marker replaced by the redaction
        // marker).
        g.store
            .add_permission_rule(
                "r1",
                Some("s1"),
                "shell",
                r#"{"prefix":"curl -H X: [REDACTED]"}"#,
                "deny",
            )
            .await
            .unwrap();
        // The original target (with the fictitious marker) is no longer
        // recognized.
        let target = shell_target("curl -H X: Bearer abcdef123456789");
        assert_eq!(
            g.evaluate("s1", "shell", &target).await,
            PermissionAction::Ask,
            "la deny redigée doit être inerte : Ask, pas Allow ni Deny"
        );
    }

    /// M4/H1: fail-closed — a compound shell command can NEVER be
    /// silently authorized: the `allow` rules (including old ones,
    /// target = 1st word) do not apply to it → `Ask`; the `deny` rules
    /// stay prioritary. Consistency with the persistence guard: neither a
    /// new rule nor an old one authorizes a compound (core guard + absent
    /// ACP option). False positives (quoted operator) → prompt: acceptable
    /// cost, fail-closed.
    #[tokio::test]
    async fn compound_shell_allow_rules_are_ignored_fail_closed() {
        let g = gate().await;
        // Old allow rule (target = 1st word `echo`): before the fix,
        // `echo x && curl evil` passed as Allow without a prompt.
        g.remember(Some("s1"), "shell", &shell_target("echo"), true)
            .await
            .unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("echo x && curl evil"))
                .await,
            PermissionAction::Ask
        );
        // Same channel through a newline composition (H1): the target is
        // flattened to `"; "`, so it is seen as compound.
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("echo x\nrm -rf /"))
                .await,
            PermissionAction::Ask
        );
        // A simple command + rule: unchanged.
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("echo x")).await,
            PermissionAction::Allow
        );
        // Deny priority kept on a compound: a single `deny` rule always
        // wins.
        g.remember(Some("s1"), "shell", &shell_target("git push"), false)
            .await
            .unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("git push; echo hi"))
                .await,
            PermissionAction::Deny
        );
    }

    #[tokio::test]
    async fn rules_survive_restart() {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nexum-perm-restart-{}-{n}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let g = PermissionGate::new(Store::open(&path).await.unwrap());
            g.remember(Some("s1"), "fs:write", "docs/", true)
                .await
                .unwrap();
        }
        // "Restart": new gate, same database.
        let g = PermissionGate::new(Store::open(&path).await.unwrap());
        assert_eq!(
            g.evaluate("s1", "fs:write", "docs/readme.md").await,
            PermissionAction::Allow
        );
        assert_eq!(
            g.evaluate("s1", "fs:write", "src/main.rs").await,
            PermissionAction::Ask
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Prefix matching according to the word boundary: `word_boundary =
    /// true` (shell scope) requires a whitespace or the end; `false` (fs,
    /// paths) stays a simple `starts_with`. Both directions are covered.
    #[test]
    fn rule_prefix_matching() {
        // Without boundary (fs): `starts_with` alone.
        assert!(matches_rule("{}", "n'importe", false));
        assert!(matches_rule(r#"{"prefix":""}"#, "x", false));
        assert!(matches_rule(r#"{"prefix":"git"}"#, "gitk", false));
        assert!(matches_rule(
            r#"{"prefix":"docs/"}"#,
            "docs/readme.md",
            false
        ));
        assert!(!matches_rule(r#"{"prefix":"docs/"}"#, "src/main.rs", false));
        assert!(!matches_rule("pas-du-json", "x", false));

        // With boundary (shell): `git` does not match `gitk`.
        assert!(matches_rule(r#"{"prefix":"git"}"#, "git", true));
        assert!(matches_rule(r#"{"prefix":"git"}"#, "git status", true));
        assert!(!matches_rule(r#"{"prefix":"git"}"#, "gitk", true));
        assert!(!matches_rule(r#"{"prefix":"git"}"#, "gitlab", true));
        // H1: the composition `;` (flattened newlines) is a valid boundary
        // — `git push` matches `git push; echo hi`.
        assert!(matches_rule(
            r#"{"prefix":"git push"}"#,
            "git push; echo hi",
            true
        ));
        assert!(!matches_rule(r#"{"prefix":"git push"}"#, "git pushx", true));
        // Old rule (1st word, suffixed with a space): normalized at match
        // time, so always functional.
        assert!(matches_rule(r#"{"prefix":"git "}"#, "git status", true));
        assert!(!matches_rule(r#"{"prefix":"git "}"#, "gitk", true));
        // Prefix with irregular whitespaces: normalized (trim + collapse).
        assert!(matches_rule(
            r#"{"prefix":"  git   status "}"#,
            "git status",
            true
        ));
        // Whitespace-only prefix = all.
        assert!(matches_rule(r#"{"prefix":"   "}"#, "x", true));
        // Invalid JSON: fail-closed in both directions.
        assert!(!matches_rule("pas-du-json", "x", true));
    }

    /// P0-E: best-effort detection of compound commands (no parser,
    /// NX-033); false positives are fail-closed.
    #[test]
    fn is_compound_shell_detects_composition_operators() {
        for cmd in [
            "echo x && rm -rf /",
            "echo x || y",
            "echo x | wc -l",
            "echo x ; y",
            "echo x &",
            "echo `whoami`",
            "echo $(whoami)",
        ] {
            assert!(is_compound_shell(cmd), "composée attendue : {cmd}");
        }
        for cmd in ["echo hello", "git status", "echo \"a b\""] {
            assert!(!is_compound_shell(cmd), "simple attendue : {cmd}");
        }
        // Documented false positive: an operator quoted in a string is
        // treated as a composition (fail-closed).
        assert!(is_compound_shell("echo \"a|b\""));
    }

    /// H1: the newlines of the shell target are replaced by `"; "` BEFORE
    /// the normalization — the PTY executes each line (`\n` is a real
    /// command separator); the target must therefore be seen as compound
    /// by `is_compound_shell` (persistence guard + fail-closed `evaluate`
    /// close the channel).
    #[test]
    fn shell_target_flattens_newlines_into_compound() {
        let t = shell_target("echo x\nrm -rf /");
        assert_eq!(t, "echo x; rm -rf /", "cible : {t:?}");
        assert!(t.contains(';'), "cible : {t:?}");
        assert!(is_compound_shell(&t), "composée attendue : {t:?}");
        // `\r\n` (CRLF) and `\r` alone: same treatment.
        let t2 = shell_target("echo a\r\nrm x");
        assert!(t2.contains(';'), "cible : {t2:?}");
        assert!(is_compound_shell(&t2), "composée attendue : {t2:?}");
        let t3 = shell_target("echo a\rb x");
        assert!(t3.contains(';'), "cible : {t3:?}");
        assert!(is_compound_shell(&t3), "composée attendue : {t3:?}");
    }

    /// H2: redirections (`>`, `<`) are detected operators — `echo x >
    /// ~/.bashrc` is a mutation outside the fs gate; judged "simple", it
    /// would receive an allow_always persistable for the life of the
    /// session.
    #[test]
    fn is_compound_shell_detects_redirections() {
        assert!(is_compound_shell("echo x > f"));
        assert!(is_compound_shell("sort < in.txt"));
        // No `>`, no `<`, no other operator: simple.
        assert!(!is_compound_shell("echo a-b"));
        // Accepted false positive (fail-closed): a `>` quoted in a string
        // is treated as a redirection → prompt, acceptable cost.
        assert!(is_compound_shell("grep \"x>y\" f"));
    }
}
