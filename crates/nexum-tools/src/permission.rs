//! Médiation de permissions (backlog NX-032).
//!
//! - **Défaut `ask`** : sans règle, l'appel passe devant l'utilisateur.
//! - **Règles persistées** : `permission_rules` (store), survivent au
//!   redémarrage ; `scope` = famille d'opération (`shell`, `fs:read`,
//!   `fs:write`, `fs:edit`, `fs:list`).
//! - **`deny` > `allow`** : une seule règle `deny` l'emporte.
//! - Chaque voie (fs, shell, terminal client, MCP) passe par ce gate.
//!
//! En cas d'erreur du store : `ask` (fail-closed, jamais d'autorisation
//! silencieuse).

use nexum_store::Store;
use serde_json::Value;

/// Résultat de l'évaluation du gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionAction {
    /// Autorisé par une règle.
    Allow,
    /// Refusé par une règle.
    Deny,
    /// Aucune règle : interroger l'utilisateur.
    Ask,
}

/// Décision de l'utilisateur (ramenée par la voie de vote).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
    /// Autoriser une fois.
    AllowOnce,
    /// Autoriser et mémoriser une règle.
    AllowAlways,
    /// Refuser (une fois ; le refus n'est jamais mémorisé).
    Deny,
}

/// Gate de permissions alimenté par le store.
#[derive(Clone)]
pub struct PermissionGate {
    store: Store,
}

impl PermissionGate {
    /// Construit le gate sur un store existant.
    #[must_use]
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Évalue un appel.
    ///
    /// - `scope` : `shell` ou `fs:<op>`
    /// - `target` : la cible de l'opération (premier mot de la commande,
    ///   chemin du fichier, ...) pour les motifs `prefix`.
    pub async fn evaluate(&self, session_id: &str, scope: &str, target: &str) -> PermissionAction {
        let Ok(rules) = self.store.permission_rules(session_id).await else {
            tracing::warn!(
                scope,
                "gate : store indisponible — décision `ask` (fail-closed)"
            );
            return PermissionAction::Ask;
        };
        let mut allow = false;
        for rule in &rules {
            if rule.scope != scope || !matches_rule(&rule.rule, target) {
                continue;
            }
            match rule.decision.as_str() {
                "deny" => return PermissionAction::Deny,
                "allow" => allow = true,
                _ => {}
            }
        }
        if allow {
            PermissionAction::Allow
        } else {
            PermissionAction::Ask
        }
    }

    /// Mémorise une règle après un vote « toujours » (NX-032).
    pub async fn remember(
        &self,
        session_id: Option<&str>,
        scope: &str,
        prefix: &str,
        allow: bool,
    ) -> Result<(), nexum_store::Error> {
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

/// Motif JSON : `{ "prefix": "…" }` (préfixe de `target`) ; `{}` = tout.
fn matches_rule(rule_json: &str, target: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(rule_json) else {
        return false;
    };
    match v.get("prefix").and_then(Value::as_str) {
        None | Some("") => true,
        Some(p) => target.starts_with(p),
    }
}

/// Identifiant de règle unique (nanos + compteur + pid ; sans dépendance
/// `uuid` pour rester léger ici).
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
            g.evaluate("s1", "shell", "git").await,
            PermissionAction::Ask
        );
    }

    #[tokio::test]
    async fn deny_beats_allow() {
        let g = gate().await;
        g.remember(Some("s1"), "shell", "git ", true).await.unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", "git status").await,
            PermissionAction::Allow
        );
        g.remember(Some("s1"), "shell", "git push", false)
            .await
            .unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", "git push origin").await,
            PermissionAction::Deny
        );
        // La règle plus large reste effective sur d'autres cibles.
        assert_eq!(
            g.evaluate("s1", "shell", "git pull").await,
            PermissionAction::Allow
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
        // « Redémarrage » : nouveau gate, même base.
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

    #[test]
    fn rule_prefix_matching() {
        assert!(matches_rule("{}", "n'importe"));
        assert!(matches_rule(r#"{"prefix":""}"#, "x"));
        assert!(matches_rule(r#"{"prefix":"git "}"#, "git status"));
        assert!(!matches_rule(r#"{"prefix":"git "}"#, "curl http://x"));
        assert!(!matches_rule("pas-du-json", "x"));
    }
}
