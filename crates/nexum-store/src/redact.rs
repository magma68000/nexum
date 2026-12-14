//! Redaction des secrets — filtre partagé (spec §10.3, règle 6).
//!
//! Catalogue de motifs **versionné** ([`CATALOG_VERSION`]) et **testé par
//! famille** (`NX-083`) : chaque famille porte un échantillon de secret qui
//! DOIT disparaître après [`redact`] ; une famille dont le motif est cassé ou
//! absent échoue au test. Appliqué avant toute persistance (traces, store,
//! artifacts) et avant tout retour d'outil au modèle. **P0-G** : toutes les
//! écritures de contenu du store (`messages.content`, `tool_calls.args` /
//! `result`, `memories.content`, `compactions.summary`, `board_posts.body`)
//! passent par ce filtre à leur frontière — voir [`crate::Store`].
//!
//! Colonnes volontairement non redigées : identifiants et chemins de
//! contrôle (`memories.key`, `sessions.cwd`, `file_locks.path`,
//! `sessions.config`) — pas de contenu libre ; toute évolution vers du
//! contenu libre exigera une frontière de redaction. `permission_rules.rule`
//! y figurait jusqu'à la v4 (C7) : l'hypothèse « pas de contenu libre » y
//! était invalide (le préfixe d'une commande shell votée « toujours » est du
//! contenu libre) — la colonne est désormais redigée à sa frontière de
//! persistance (gardes côté moteur et gate) et rétroactivement (migration v4
//! du store).
//!
//! Limite : `raw_input` des événements moteur est affiché brut dans les
//! interfaces (TUI live, ACP `session/update`, `session/request_permission`)
//! — l'approbation humaine exige de voir les args ; la persistance, elle,
//! est toujours redigée.
//!
//! # NX-FU-03 — Politique de logs (v1)
//!
//! Aucun subscriber `tracing` n'est initialisé dans les entry points — les
//! événements sont émus mais non journalisés ; la garantie de redaction porte
//! sur la persistance (store), les artefacts et ce qui est retourné au modèle.
//! Ne pas ajouter de subscriber sans filtre de redaction partagé avec ce
//! module.

use std::sync::OnceLock;

use regex::Regex;

/// Marqueur de remplacement.
const REDACTED: &str = "[REDACTED]";

/// Version du catalogue de motifs (`NX-083`) : chaque extension incrémente et
/// est couverte par un test de famille. v2 : valeurs citées simples/doubles,
/// y compris échappées JSON. v3 : rattrapage fail-closed des valeurs citées
/// non fermées (contenus tronqués/coupés). v4 : famille `url-credentials`
/// (userinfo d'URL `scheme://utilisateur:motdepasse@hôte`, C7) et
/// `contains_secret` pour les décisions de persistance.
pub const CATALOG_VERSION: u32 = 4;

/// Politique de remplacement d'une famille.
#[derive(Clone, Copy)]
enum Replacement {
    /// Tout le motif est remplacé par le marqueur fixe (familles de tokens).
    Marker(&'static str),
    /// Groupes `(clé, séparateur, valeur)` : clé et séparateur conservés, la
    /// valeur est redigée avec son décor de citation (famille « clé nommée »).
    KeyedValue,
    /// URL avec userinfo : groupes `(origine, utilisateur:, mot de passe,
    /// @hôte)` — seul le mot de passe est redigé (famille `url-credentials`).
    UrlPassword,
}

/// Une famille de motifs : nom, regex, remplacement, et un échantillon.
///
/// `sample` contient `secret` ; après [`redact`], `secret` doit avoir
/// disparu et `[REDACTED]` être présent. C'est le test par famille.
struct Family {
    /// Nom de la famille (tracabilité).
    name: &'static str,
    /// Motif regex.
    pattern: &'static str,
    /// Politique de remplacement (voir [`Replacement`]).
    replacement: Replacement,
    /// Texte d'exemple contenant un secret de la famille (fixture de test).
    #[allow(dead_code)]
    sample: &'static str,
    /// Le secret exact qui doit disparaître (fixture de test).
    #[allow(dead_code)]
    secret: &'static str,
}

/// Catalogue des familles, de la plus spécifique à la plus générale.
const FAMILIES: &[Family] = &[
    Family {
        name: "bearer",
        pattern: r"(?i)\bBearer\s+[A-Za-z0-9._-]{8,}",
        replacement: Replacement::Marker(REDACTED),
        sample: "Authorization: Bearer abcdef123456789",
        secret: "Bearer abcdef123456789",
    },
    Family {
        name: "openai",
        pattern: r"\bsk-[A-Za-z0-9_-]{16,}\b",
        replacement: Replacement::Marker(REDACTED),
        sample: "key=sk-abcDEF1234567890xyz",
        secret: "sk-abcDEF1234567890xyz",
    },
    Family {
        name: "github",
        pattern: r"\bgh[psro]_[A-Za-z0-9]{16,}\b|\bgithub_pat_[A-Za-z0-9_]{16,}\b",
        replacement: Replacement::Marker(REDACTED),
        sample: "token ghp_ABCDEF1234567890",
        secret: "ghp_ABCDEF1234567890",
    },
    Family {
        name: "aws-access-key",
        pattern: r"\bAKIA[0-9A-Z]{16}\b",
        replacement: Replacement::Marker(REDACTED),
        sample: "aws AKIA1234567890ABCDEF",
        secret: "AKIA1234567890ABCDEF",
    },
    Family {
        name: "slack",
        pattern: r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
        replacement: Replacement::Marker(REDACTED),
        sample: "slack xoxb-1234567890-abcdef",
        secret: "xoxb-1234567890-abcdef",
    },
    Family {
        name: "google",
        pattern: r"\bAIza[0-9A-Za-z_-]{30,}\b",
        replacement: Replacement::Marker(REDACTED),
        sample: "google AIzaSyA1234567890123456789012345678",
        secret: "AIzaSyA1234567890123456789012345678",
    },
    // C7 : userinfo d'URL (`scheme://utilisateur:motdepasse@hôte`). Seul le
    // mot de passe est redigé — schéma, utilisateur et hôte sont conservés
    // (la cible reste diagnostiquable). Le schéma est générique (RFC 3986 :
    // lettres puis lettres/chiffres/`+`/`.`/`-`) : http, https, redis,
    // postgresql… couverts. Le mot de passe est tout sauf blancs et `@`
    // (fail-closed : un `@` littéral dans un mot de passe est ambigu, la
    // capture s'arrête au premier) ; une URL sans `utilisateur:motdepasse@`
    // (port seul, hôte nu) ne matche pas — pas de sur-redaction. Passé AVANT
    // `keyed-env` : plus spécifique, il redige finement une valeur portée
    // par une clé nommée avant le rattrapage grossier de celle-ci.
    Family {
        name: "url-credentials",
        pattern: r"\b([a-zA-Z][a-zA-Z0-9+.-]{1,15}://[^\s:/@]{1,64}:)([^\s@]+)(@\S+)",
        replacement: Replacement::UrlPassword,
        sample: "git clone https://deploy:s3cr3tpw@example.com/repo.git",
        secret: "s3cr3tpw",
    },
    // Secrets « clé nommée : valeur » et variables d'env (AWS_SECRET_*,
    // OPENAI_API_KEY, DB_PASSWORD…) : la clé est conservée, la valeur redigée
    // (remplacement conditionnel, [`value_decor`]).
    //
    // Six alternatives de valeur, par priorité : la citée-double échappée
    // (`\"…\"`) d'abord — sinon la simple capture le backslash seul et le
    // secret resterait — puis la citée-double (`"…"`), la citée-simple
    // (`'…'`), et enfin trois alternatives de rattrapage **fail-closed**
    // (v3) pour les valeurs citées NON fermées (contenus tronqués/coupés) :
    // `\"…` échappé non fermé, `["']…` cité non fermé, puis le brut. Elles
    // passent APRÈS les formes fermées (l'ordre des alternatives prime) ;
    // une valeur non fermée est redigée sans suffixe. Le groupe 2 accepte le
    // guillemet fermant d'une clé JSON citée (`"api_key": "…"`) ; il est
    // réémis tel quel.
    Family {
        name: "keyed-env",
        pattern: r#"(?i)\b(\w*(?:api[_-]?key|apikey|secret|token|password|passwd|access[_-]?key|authorization|bearer)\w*)(\s*"?\s*[:=]\s*)(\\"(?:[^"\\]|\\.)*\\"|"(?:[^"\\]|\\.)*"|'[^']*'|\\"[^\s"',;]+|["'][^\s"',;]+|[^\s"',;]+)"#,
        replacement: Replacement::KeyedValue,
        sample: "AWS_SECRET_ACCESS_KEY=syntheticawskey9999Xyz",
        secret: "syntheticawskey9999Xyz",
    },
];

struct Compiled {
    families: Vec<(&'static str, Regex, Replacement)>,
}

fn patterns() -> &'static Compiled {
    static PATTERNS: OnceLock<Compiled> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        // Motifs constants valides : un échec de compilation est un bug.
        #[allow(clippy::expect_used)]
        let compile = |p: &str| Regex::new(p).expect("motif de redaction valide");
        let families = FAMILIES
            .iter()
            .map(|f| (f.name, compile(f.pattern), f.replacement))
            .collect();
        Compiled { families }
    })
}

/// Décor de citation de la valeur capturée : (préfixe, suffixe) réémis
/// autour de `[REDACTED]` pour préserver la structure du document hôte.
///
/// Le préfixe `\"` (backslash + quote, échappé JSON) est géré : réémis tel
/// quel. Pour les formes **non fermées** (rattrapage v3 : `\"secret123`,
/// `"secret`, `'secret`), aucun suffixe — la classe de rattrapage exclut les
/// quotes, donc la valeur capturée ne peut pas se terminer par un quote et
/// le suffixe conditionnel ci-dessous reste vide.
fn value_decor(value: &str) -> (&'static str, &'static str) {
    let prefix = if value.starts_with("\\\"") {
        // Guillemets échappés JSON (`\"secret\"`) : réémis tels quels, la
        // validité du document hôte est préservée.
        "\\\""
    } else if value.starts_with('"') {
        "\""
    } else if value.starts_with('\'') {
        "'"
    } else {
        ""
    };
    let suffix = if value.ends_with("\\\"") {
        "\\\""
    } else if prefix.len() == 1 && value.ends_with(prefix) {
        prefix
    } else {
        ""
    };
    (prefix, suffix)
}

/// Redige les secrets d'une chaîne (fichier, sortie d'outil, span).
///
/// Le texte non concerné est laissé inchangé ; la fonction est idempotente
/// (`redact(redact(x)) == redact(x)`, testé).
pub fn redact(input: &str) -> String {
    let p = patterns();
    let mut out = input.to_owned();
    for (_, re, replacement) in &p.families {
        match replacement {
            Replacement::Marker(rep) => out = re.replace_all(&out, *rep).into_owned(),
            // keyed-env : la clé et son séparateur sont conservés, la valeur
            // redigée avec son décor de citation (document hôte parseable).
            Replacement::KeyedValue => {
                out = re
                    .replace_all(&out, |caps: &regex::Captures| {
                        let part = |i: usize| caps.get(i).map_or("", |m| m.as_str());
                        let (prefix, suffix) = value_decor(part(3));
                        format!("{}{}{prefix}{REDACTED}{suffix}", part(1), part(2))
                    })
                    .into_owned();
            }
            // url-credentials : origine et `@hôte` conservés, seul le mot de
            // passe devient le marqueur. Idempotent par construction : le
            // marqueur re-matche comme mot de passe et est réémis à
            // l'identique.
            Replacement::UrlPassword => {
                out = re
                    .replace_all(&out, |caps: &regex::Captures| {
                        let part = |i: usize| caps.get(i).map_or("", |m| m.as_str());
                        format!("{}{REDACTED}{}", part(1), part(3))
                    })
                    .into_owned();
            }
        }
    }
    out
}

/// Indique si une chaîne contient un secret détecté par le catalogue.
///
/// Coût : une passe complète de [`redact`] (toutes les familles). Usage
/// prévu : décisions de **persistance** rares (vote « toujours » sur une
/// règle de permission, migration rétroactive de données) — JAMAIS sur un
/// chemin chaud de matching : le matching de règles de permission ne
/// consulte pas cette fonction (C7).
#[must_use]
pub fn contains_secret(input: &str) -> bool {
    redact(input) != input
}

/// Liste des noms de familles du catalogue (tracabilité / `audit`).
#[must_use]
pub fn family_names() -> Vec<&'static str> {
    FAMILIES.iter().map(|f| f.name).collect()
}

#[cfg(test)]
mod tests {
    use super::{FAMILIES, REDACTED, contains_secret, family_names, redact};

    /// Test par famille (`NX-083`) : le secret de chaque famille DOIT
    /// disparaître et le marqueur être présent. Une famille sans motif
    /// fonctionnant échoue ici.
    #[test]
    fn catalog_per_family() {
        for f in FAMILIES {
            let out = redact(f.sample);
            assert!(
                !out.contains(f.secret),
                "famille « {} » : secret visible dans {out:?} (sample {})",
                f.name,
                f.sample
            );
            assert!(
                out.contains(REDACTED),
                "famille « {} » : marqueur absent dans {out:?}",
                f.name
            );
        }
    }

    /// Le catalogue est non vide et versionné.
    #[test]
    fn catalog_versioned_and_nonempty() {
        assert!(super::CATALOG_VERSION >= 1);
        assert!(!family_names().is_empty());
        // Chaque famille a un nom distinct (pas de doublon silencieux).
        let names = family_names();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names.len(), sorted.len(), "noms de famille en double");
    }

    /// Clé conservée, valeur redigée (famille nommée).
    #[test]
    fn keyed_keeps_key() {
        let out = redact("api_key: supersecretvalue");
        assert!(!out.contains("supersecretvalue"));
        assert!(out.contains("api_key"));
        assert!(out.contains(REDACTED));

        let out = redact("DB_PASSWORD=p@ssw0rd!");
        assert!(!out.contains("p@ssw0rd!"));
        assert!(out.contains("DB_PASSWORD"));
    }

    /// Valeur citée en double quotes : `API_KEY="secret"` →
    /// `API_KEY="[REDACTED]"` (décor préservé).
    #[test]
    fn keyed_double_quoted_value() {
        assert_eq!(redact("API_KEY=\"secret\""), "API_KEY=\"[REDACTED]\"");
    }

    /// Valeur citée en simple quotes : `API_KEY='secret'` →
    /// `API_KEY='[REDACTED]'`.
    #[test]
    fn keyed_single_quoted_value() {
        assert_eq!(redact("API_KEY='secret'"), "API_KEY='[REDACTED]'");
    }

    /// Document JSON de premier niveau : le secret disparaît, `api_key` est
    /// conservé et le document reste parseable.
    #[test]
    fn keyed_json_document_stays_parseable() {
        let doc = r#"{"api_key": "secret123"}"#;
        let out = redact(doc);
        assert!(!out.contains("secret123"));
        assert!(out.contains("api_key"));
        assert!(out.contains(REDACTED));
        serde_json::from_str::<serde_json::Value>(&out)
            .expect("le document redigé doit rester du JSON valide");
    }

    /// Valeur citée NON fermée (v3, fail-closed) : `api_key="secret123` →
    /// le secret disparaît, la clé et le préfixe `"` sont conservés.
    #[test]
    fn keyed_unclosed_double_quoted() {
        let out = redact("api_key=\"secret123");
        assert!(!out.contains("secret123"), "out : {out:?}");
        assert!(out.contains("api_key"));
        assert!(out.contains("api_key=\"[REDACTED]"), "out : {out:?}");
    }

    /// Valeur citée en simple quotes NON fermée (v3) : `api_key='secret123`.
    #[test]
    fn keyed_unclosed_single_quoted() {
        let out = redact("api_key='secret123");
        assert!(!out.contains("secret123"), "out : {out:?}");
        assert!(out.contains("api_key"));
        assert!(out.contains("api_key='[REDACTED]"), "out : {out:?}");
    }

    /// JSON tronqué (v3, fail-closed) : `{"note":"api_key=\"secret123` — le
    /// secret disparaît et le décor échappé `\"` est réémis en préfixe.
    /// Pas d'assert de parseabilité : le document hôte est tronqué par
    /// construction.
    #[test]
    fn keyed_unclosed_json_escaped() {
        let out = redact(r#"{"note":"api_key=\"secret123"#);
        assert!(!out.contains("secret123"), "out : {out:?}");
        assert!(out.contains("api_key"));
        assert!(out.contains(r#"api_key=\"[REDACTED]"#), "out : {out:?}");
    }

    /// Idempotence du rattrapage (v3) : `api_key="[REDACTED]` re-matché par
    /// l'alternative `["']…` → réémis à l'identique (préfixe + marqueur).
    #[test]
    fn keyed_unclosed_idempotent() {
        assert_eq!(redact("api_key=\"[REDACTED]"), "api_key=\"[REDACTED]");
        assert_eq!(redact(r#"api_key=\"[REDACTED]"#), r#"api_key=\"[REDACTED]"#);
    }

    /// Cas échappé JSON : un document hôte dont une valeur string contient
    /// `api_key=\"secret123\"` — le secret disparaît et le document hôte
    /// reste parseable (le suffixe `\"` est réémis).
    #[test]
    fn keyed_json_escaped_value_stays_parseable() {
        let doc = r#"{"note":"api_key=\"secret123\""}"#;
        let out = redact(doc);
        assert!(!out.contains("secret123"), "secret visible dans {out:?}");
        assert!(out.contains("api_key"));
        // Décor échappé réémis (préfixe et suffixe `\"`).
        assert!(out.contains("api_key=\\\"[REDACTED]\\\""), "out : {out:?}");
        serde_json::from_str::<serde_json::Value>(&out)
            .expect("le document hôte redigé doit rester du JSON valide");
    }

    /// Idempotence : `redact(redact(x)) == redact(x)` sur un échantillon
    /// couvrant les 3 formes citées + le brut + les familles de tokens,
    /// y compris les formes non fermées (rattrapage v3) et l'userinfo d'URL
    /// (v4).
    #[test]
    fn redact_is_idempotent() {
        let samples = [
            "API_KEY=\"secret\"",
            "API_KEY='secret'",
            "api_key: supersecretvalue",
            "api_key=\"unclosed123",
            "api_key='unclosed123",
            r#"{"note":"api_key=\"unclosed123"#,
            "Authorization: Bearer abcdef123456789",
            "key=sk-abcDEF1234567890xyz",
            "token ghp_ABCDEF1234567890",
            "aws AKIA1234567890ABCDEF",
            "slack xoxb-1234567890-abcdef",
            "google AIzaSyA1234567890123456789012345678",
            "https://deploy:s3cr3tpw@example.com/repo.git",
            "redis://cache:k311@redis.internal:6379/0",
            r#"{"api_key": "secret123"}"#,
            r#"{"note":"api_key=\"secret123\""}"#,
        ];
        for s in samples {
            let once = redact(s);
            let twice = redact(&once);
            assert_eq!(once, twice, "redact non idempotent sur {s:?}");
        }
    }

    /// Le texte normal n'est pas modifié (pas de sur-redaction).
    #[test]
    fn leaves_normal_text_untouched() {
        assert_eq!(redact("hello world, 1234"), "hello world, 1234");
        assert_eq!(redact("token budget : 12"), "token budget : 12");
        assert_eq!(redact("rien à rediger ici"), "rien à rediger ici");
        // URLs SANS userinfo (v4) : intactes — un port ou un hôte nu ne
        // suffit pas à déclencher la famille `url-credentials`.
        assert_eq!(
            redact("https://example.com/a/b?x=1"),
            "https://example.com/a/b?x=1"
        );
        assert_eq!(
            redact("http://localhost:8080/health"),
            "http://localhost:8080/health"
        );
    }

    /// Famille `url-credentials` (v4, C7) : schéma générique (http, https,
    /// redis) — schéma, utilisateur et hôte conservés, seul le mot de passe
    /// est redigé ; idempotence de la forme redigée.
    #[test]
    fn url_credentials_family() {
        // https
        let out = redact("git clone https://deploy:s3cr3tpw@example.com/repo.git");
        assert!(!out.contains("s3cr3tpw"), "out : {out:?}");
        assert!(
            out.contains("https://deploy:[REDACTED]@example.com/repo.git"),
            "out : {out:?}"
        );
        // http + port + adresse littérale
        let out = redact("http://admin:pw1234@10.0.0.1:8080/admin");
        assert!(!out.contains("pw1234"), "out : {out:?}");
        assert!(
            out.contains("http://admin:[REDACTED]@10.0.0.1:8080/admin"),
            "out : {out:?}"
        );
        // Schéma générique (RFC 3986) hors http(s)
        let out = redact("redis://cache:k311@redis.internal:6379/0");
        assert!(!out.contains("k311"), "out : {out:?}");
        assert!(
            out.contains("redis://cache:[REDACTED]@redis.internal:6379/0"),
            "out : {out:?}"
        );
        // La forme redigée est stable (le marqueur re-matche comme mot de
        // passe et est réémis à l'identique).
        let once = redact("https://u:pw1234@examplehost/p");
        assert_eq!(once, redact(&once), "redact non idempotent : {once:?}");
    }

    /// `contains_secret` (v4, C7) : détecte les familles connues (bearer,
    /// clé nommée, userinfo d'URL) et ne voit pas de secret dans du texte
    /// ordinaire — usage : décision de persistance, jamais le matching.
    #[test]
    fn contains_secret_detects_known_families() {
        // Famille bearer (marqueur factice).
        assert!(contains_secret("Authorization: Bearer abcdef123456789"));
        // Famille clé nommée (marqueur factice).
        assert!(contains_secret(
            "AWS_SECRET_ACCESS_KEY=syntheticawskey9999Xyz"
        ));
        // Famille url-credentials (marqueur factice).
        assert!(contains_secret(
            "https://deploy:s3cr3tpw@example.com/repo.git"
        ));
        // Texte ordinaire : négatif (pas de sur-détection).
        assert!(!contains_secret("git status && cargo test --workspace"));
        assert!(!contains_secret("hello world, 1234"));
        assert!(!contains_secret(""));
    }
}
