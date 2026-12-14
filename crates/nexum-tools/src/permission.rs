//! Médiation de permissions (backlog NX-032).
//!
//! - **Défaut `ask`** : sans règle, l'appel passe devant l'utilisateur.
//! - **Règles persistées** : `permission_rules` (store), survivent au
//!   redémarrage ; `scope` = famille d'opération (`shell`, `fs:read`,
//!   `fs:write`, `fs:edit`, `fs:list`).
//! - **`deny` > `allow`** : une seule règle `deny` l'emporte.
//! - **Composée → `ask`** (M4, fail-closed) : une commande shell composée
//!   (composition, redirection, retour à la ligne — [`is_compound_shell`])
//!   ne peut jamais être autorisée silencieusement : les règles `allow` ne
//!   s'y appliquent pas (`deny` prioritaire conservé) et elle ne persiste
//!   jamais de règle « toujours ».
//! - Chaque voie (fs, shell, terminal client, MCP) passe par ce gate.
//!
//! En cas d'erreur du store : `ask` (fail-closed, jamais d'autorisation
//! silencieuse).

use nexum_store::{Store, contains_secret};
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
    /// - `scope` : `shell` ou `fs:<op>` (produit par [`scope_and_target`]) ;
    /// - `target` : la cible de l'opération (commande shell complète
    ///   normalisée, chemin du fichier, ...) pour les motifs `prefix`.
    ///
    /// Le matching des préfixes `shell` est borné au mot (P0-E) : une règle
    /// `git` n'autorise ni `gitk` ni `gitlab` ; les chemins (`fs`) restent
    /// un préfixe simple.
    ///
    /// M4/H1 (fail-closed) : pour une commande `shell` **composée**
    /// ([`is_compound_shell`], y compris une composition par retour à la
    /// ligne aplatie en `"; "`), les règles `allow` sont ignorées — les
    /// règles `deny` s'appliquent toujours — et la décision est `ask`.
    /// Cohérence avec la garde de persistance : une composée ne peut JAMAIS
    /// être autorisée silencieusement, ni par une règle récente ni par une
    /// règle ancienne (cible = 1ᵉʳ mot) persistée avant le correctif. Les
    /// faux positifs (opérateur cité) coûtent un prompt : acceptable,
    /// fail-closed.
    pub async fn evaluate(&self, session_id: &str, scope: &str, target: &str) -> PermissionAction {
        let Ok(rules) = self.store.permission_rules(session_id).await else {
            tracing::warn!(
                scope,
                "gate : store indisponible — décision `ask` (fail-closed)"
            );
            return PermissionAction::Ask;
        };
        let word_boundary = scope == "shell";
        // M4 : une commande shell composée ne peut jamais être autorisée
        // silencieusement — `allow` ignoré, `deny` prioritaire conservé.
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

    /// Mémorise une règle après un vote « toujours » (NX-032).
    ///
    /// C7 (défense en profondeur) : un préfixe contenant un secret n'est
    /// JAMAIS persisté — il survivrait au redémarrage en clair dans
    /// `permission_rules.rule`. Quand la garde du moteur dégrade déjà le
    /// vote en AllowOnce, cette voie n'est pas atteinte ; la garde ci-dessous
    /// couvre les voies directes vers `remember`. Retour normal sans écriture
    /// (la décision AllowOnce est déjà appliquée en amont dans ce cas) et
    /// journalisation sans aucun contenu (règle 6).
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

/// Portée et cible d'un appel pour le gate (NX-032, P0-E) — source unique,
/// partagée par le moteur (`nexum-core`), l'ACP et les tests :
/// - `shell` → cible = **commande complète** normalisée (trim + collapse des
///   blancs internes) — plus le premier mot seul : une règle `git push` doit
///   pouvoir refuser `git push --force` sans toucher `git pull` ; les
///   retours à la ligne (`\r\n`, `\n`, `\r`) sont remplacés par `"; "` AVANT
///   le collapse (H1) : le PTY les exécute comme un séparateur de commandes
///   réel, la cible doit rester fidèle à ce que le shell exécute et
///   [`is_compound_shell`] doit voir la composition (`\n` → espace serait
///   une composition invisible) ;
/// - `fs` → `fs:<op>` + chemin (inchangé) ;
/// - autre → nom seul.
#[must_use]
pub fn scope_and_target(name: &str, args: &serde_json::Value) -> (String, String) {
    match name {
        "shell" => {
            let cmd = args
                .get("command")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            // H1 : `\n` (et `\r\n`, `\r`) est un séparateur de commandes
            // réel pour le shell (le PTY exécute chaque ligne) ; remplacé
            // par `"; "` AVANT le collapse des blancs, sinon il deviendrait
            // un espace et la composition serait invisible pour
            // `is_compound_shell` (`echo x\nrm -rf /` serait jugée simple).
            // Remplacement ordonné (pas un `replace(['\r', '\n'], …)` en
            // une seule passe) : un CRLF doit produire UN séparateur, pas deux.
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

/// True si la commande contient un opérateur de composition (`&&`, `||`,
/// `|`, `;`, `&`, backtick, `$(`) ou de redirection (`>`, `<` — H2 : une
/// redirection est une mutation hors gate fs, la commande ne doit pas être
/// jugée « simple ») — best-effort sans parseur (NX-033), les faux positifs
/// (opérateur cité dans une chaîne) sont fail-closed.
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

/// Motif JSON : `{ "prefix": "…" }` (préfixe de `target`) ; `{}` = tout.
///
/// Le préfixe de la règle est normalisé au match (trim + collapse des blancs
/// internes) : les règles anciennes (1ᵉʳ mot, éventuellement suffixées d'un
/// espace) restent fonctionnelles. `word_boundary` (scope `shell`, P0-E)
/// exige que la correspondance s'arrête sur un blanc, un `;` (séparateur de
/// composition produit par la normalisation des retours à la ligne, H1 :
/// `git push` doit matcher `git push; echo hi`) ou la fin : `git` ne matche
/// ni `gitk` ni `gitlab`. Un préfixe vide (ou blancs seuls) reste « tout ».
/// Les chemins (fs) passent en `word_boundary = false` : `starts_with`
/// simple, une frontière de mot n'a pas d'objet sur un chemin.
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

    /// P0-E #5 : les tests produisent les cibles par le chemin de production
    /// (`scope_and_target`), jamais des cibles artificielles.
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

    /// P0-E : la cible `shell` est la commande complète normalisée ; une
    /// règle `git` (AllowAlways) garde `git status` mais n'attrape ni
    /// `gitk` ni `gitlab` (frontière de mot).
    #[tokio::test]
    async fn rule_git_does_not_match_gitk_nor_gitlab() {
        // Normalisation : trim + collapse des blancs internes.
        assert_eq!(shell_target("   echo    x  "), "echo x");
        // Une commande composée reste une cible complète (le refus de
        // persistance est ailleurs : garde core + option ACP absente).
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

    /// P0-E : priorité deny/allow sur des cibles de production — une règle
    /// `git push` (deny) refuse `git push --force` sans toucher `git pull`.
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
        // La règle plus large reste effective sur d'autres cibles.
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("git pull")).await,
            PermissionAction::Allow
        );
    }

    /// C7 (défense en profondeur) : un préfixe contenant un secret (marqueur
    /// factice, famille bearer) n'est JAMAIS persisté — aucune row en base,
    /// retour Ok (la décision AllowOnce est déjà appliquée en amont dans ce
    /// cas) et décision `Ask` ensuite (le journal n'emporte aucun contenu,
    /// règle 6).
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
        // Sans règle persistée, la même cible repasse par le vote (Ask).
        assert_eq!(
            g.evaluate("s1", "shell", &target).await,
            PermissionAction::Ask
        );
    }

    /// C7 : un préfixe ordinaire est persisté À L'IDENTIQUE (pas de
    /// sur-redaction de la garde) et reste fonctionnel.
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

    /// C7 (fail-closed) : une règle `deny` redigée par la migration v4 est
    /// INERTE au matching — sa cible originale n'est plus reconnue : ni
    /// `Allow` (aucune règle allow), ni `Deny` (la deny redigée ne matche
    /// plus la cible originale) → `Ask`.
    #[tokio::test]
    async fn redacted_deny_rule_is_inert_fail_closed() {
        let g = gate().await;
        // État post-migration simulé : la deny telle que redigée en base
        // (le marqueur factice remplacé par le marqueur de redaction).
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
        // La cible originale (avec le marqueur factice) n'est plus reconnue.
        let target = shell_target("curl -H X: Bearer abcdef123456789");
        assert_eq!(
            g.evaluate("s1", "shell", &target).await,
            PermissionAction::Ask,
            "la deny redigée doit être inerte : Ask, pas Allow ni Deny"
        );
    }

    /// M4/H1 : fail-closed — une commande shell composée ne peut JAMAIS être
    /// autorisée silencieusement : les règles `allow` (y compris anciennes,
    /// cible = 1ᵉʳ mot) ne s'y appliquent pas → `Ask` ; les règles `deny`
    /// restent prioritaires. Cohérence avec la garde de persistance : ni une
    /// nouvelle règle ni une ancienne n'autorise une composée (garde core +
    /// option ACP absente). Les faux positifs (opérateur cité) → prompt :
    /// coût acceptable fail-closed.
    #[tokio::test]
    async fn compound_shell_allow_rules_are_ignored_fail_closed() {
        let g = gate().await;
        // Règle allow ancienne (cible = 1ᵉʳ mot `echo`) : avant correctif,
        // `echo x && curl evil` passait en Allow sans prompt.
        g.remember(Some("s1"), "shell", &shell_target("echo"), true)
            .await
            .unwrap();
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("echo x && curl evil"))
                .await,
            PermissionAction::Ask
        );
        // Même canal par une composition par retour à la ligne (H1) :
        // la cible est aplatie en `"; "`, donc vue comme composée.
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("echo x\nrm -rf /"))
                .await,
            PermissionAction::Ask
        );
        // Une commande simple + règle : inchangé.
        assert_eq!(
            g.evaluate("s1", "shell", &shell_target("echo x")).await,
            PermissionAction::Allow
        );
        // Deny prioritaire conservé sur une composée : une seule règle
        // `deny` l'emporte toujours.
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

    /// Matching des préfixes selon la frontière de mot : `word_boundary =
    /// true` (scope shell) exige un blanc ou la fin ; `false` (fs, chemins)
    /// reste un `starts_with` simple. Les deux sens sont couverts.
    #[test]
    fn rule_prefix_matching() {
        // Sans frontière (fs) : `starts_with` seul.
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

        // Avec frontière (shell) : `git` ne matche pas `gitk`.
        assert!(matches_rule(r#"{"prefix":"git"}"#, "git", true));
        assert!(matches_rule(r#"{"prefix":"git"}"#, "git status", true));
        assert!(!matches_rule(r#"{"prefix":"git"}"#, "gitk", true));
        assert!(!matches_rule(r#"{"prefix":"git"}"#, "gitlab", true));
        // H1 : le `;` de composition (retours à la ligne aplatis) est une
        // frontière valide — `git push` matche `git push; echo hi`.
        assert!(matches_rule(
            r#"{"prefix":"git push"}"#,
            "git push; echo hi",
            true
        ));
        assert!(!matches_rule(r#"{"prefix":"git push"}"#, "git pushx", true));
        // Règle ancienne (1ᵉʳ mot, suffixée d'un espace) : normalisée au
        // match, donc toujours fonctionnelle.
        assert!(matches_rule(r#"{"prefix":"git "}"#, "git status", true));
        assert!(!matches_rule(r#"{"prefix":"git "}"#, "gitk", true));
        // Préfixe aux blancs irréguliers : normalisé (trim + collapse).
        assert!(matches_rule(
            r#"{"prefix":"  git   status "}"#,
            "git status",
            true
        ));
        // Préfixe blancs seuls = tout.
        assert!(matches_rule(r#"{"prefix":"   "}"#, "x", true));
        // JSON invalide : fail-closed dans les deux sens.
        assert!(!matches_rule("pas-du-json", "x", true));
    }

    /// P0-E : détection best-effort des commandes composées (sans parseur,
    /// NX-033) ; les faux positifs sont fail-closed.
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
        // Faux positif documenté : un opérateur cité dans une chaîne est
        // traité comme une composition (fail-closed).
        assert!(is_compound_shell("echo \"a|b\""));
    }

    /// H1 : les retours à la ligne de la cible shell sont remplacés par
    /// `"; "` AVANT la normalisation — le PTY exécute chaque ligne (le `\n`
    /// est un séparateur de commandes réel) ; la cible doit donc être vue
    /// comme composée par `is_compound_shell` (garde de persistance +
    /// `evaluate` fail-closed ferment le canal).
    #[test]
    fn shell_target_flattens_newlines_into_compound() {
        let t = shell_target("echo x\nrm -rf /");
        assert_eq!(t, "echo x; rm -rf /", "cible : {t:?}");
        assert!(t.contains(';'), "cible : {t:?}");
        assert!(is_compound_shell(&t), "composée attendue : {t:?}");
        // `\r\n` (CRLF) et `\r` seuls : même traitement.
        let t2 = shell_target("echo a\r\nrm x");
        assert!(t2.contains(';'), "cible : {t2:?}");
        assert!(is_compound_shell(&t2), "composée attendue : {t2:?}");
        let t3 = shell_target("echo a\rb x");
        assert!(t3.contains(';'), "cible : {t3:?}");
        assert!(is_compound_shell(&t3), "composée attendue : {t3:?}");
    }

    /// H2 : les redirections (`>`, `<`) sont des opérateurs détectés —
    /// `echo x > ~/.bashrc` est une mutation hors gate fs ; jugée « simple »,
    /// elle recevrait un allow_always persistable à vie de session.
    #[test]
    fn is_compound_shell_detects_redirections() {
        assert!(is_compound_shell("echo x > f"));
        assert!(is_compound_shell("sort < in.txt"));
        // Ni `>` ni `<` ni autre opérateur : simple.
        assert!(!is_compound_shell("echo a-b"));
        // Faux positif assumé (fail-closed) : un `>` cité dans une chaîne
        // est traité comme une redirection → prompt, coût acceptable.
        assert!(is_compound_shell("grep \"x>y\" f"));
    }
}
