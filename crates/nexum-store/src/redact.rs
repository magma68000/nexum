//! Secret redaction — shared filter (spec §10.3, rule 6).
//!
//! **Versioned** ([`CATALOG_VERSION`]) and **per-family tested** (`NX-083`)
//! pattern catalog: each family carries a secret sample that MUST
//! disappear after [`redact`]; a family whose pattern is broken or missing
//! fails the test. Applied before any persistence (traces, store,
//! artifacts) and before any tool return to the model. **P0-G**: every
//! store content write (`messages.content`, `tool_calls.args` /
//! `result`, `memories.content`, `compactions.summary`, `board_posts.body`)
//! passes through this filter at its boundary — see [`crate::Store`].
//!
//! Deliberately non-redacted columns: control identifiers and paths
//! (`memories.key`, `sessions.cwd`, `file_locks.path`,
//! `sessions.config`) — no free content; any evolution toward free content
//! will require a redaction boundary. `permission_rules.rule` was listed
//! there until v4 (C7): the "no free content" assumption was invalid there
//! (the prefix of a shell command voted "always" is free content) — the
//! column is now redacted at its persistence boundary (guards on the
//! engine side and the gate) and retroactively (store migration v4).
//!
//! Limit: `raw_input` of engine events is displayed raw in the
//! interfaces (TUI live, ACP `session/update`, `session/request_permission`)
//! — human approval requires seeing the args; persistence, on the other
//! hand, is always redacted.
//!
//! # NX-FU-03 — Log policy (v1)
//!
//! No `tracing` subscriber is initialized in the entry points — events
//! are emitted but not logged; the redaction guarantee covers persistence
//! (store), artifacts, and what is returned to the model. Do not add a
//! subscriber without a redaction filter shared with this module.

use std::sync::OnceLock;

use regex::Regex;

/// Replacement marker.
const REDACTED: &str = "[REDACTED]";

/// Pattern catalog version (`NX-083`): each extension increments it and is
/// covered by a family test. v2: single/double-quoted values, including
/// JSON-escaped. v3: fail-closed catch-up for unclosed quoted values
/// (truncated/cut content). v4: `url-credentials` family (URL userinfo
/// `scheme://user:password@host`, C7) and `contains_secret` for
/// persistence decisions.
pub const CATALOG_VERSION: u32 = 4;

/// Replacement policy of a family.
#[derive(Clone, Copy)]
enum Replacement {
    /// The whole pattern is replaced by the fixed marker (token families).
    Marker(&'static str),
    /// `(key, separator, value)` groups: key and separator kept, the value
    /// is redacted with its quote decor ("named key" family).
    KeyedValue,
    /// URL with userinfo: `(origin, user:, password, @host)` groups — only
    /// the password is redacted (`url-credentials` family).
    UrlPassword,
}

/// A pattern family: name, regex, replacement, and a sample.
///
/// `sample` contains `secret`; after [`redact`], `secret` must have
/// disappeared and `[REDACTED]` be present. This is the per-family test.
struct Family {
    /// Family name (traceability).
    name: &'static str,
    /// Regex pattern.
    pattern: &'static str,
    /// Replacement policy (see [`Replacement`]).
    replacement: Replacement,
    /// Sample text containing a secret of the family (test fixture).
    #[allow(dead_code)]
    sample: &'static str,
    /// The exact secret that must disappear (test fixture).
    #[allow(dead_code)]
    secret: &'static str,
}

/// Catalog of families, from the most specific to the most general.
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
    // C7: URL userinfo (`scheme://user:password@host`). Only the password
    // is redacted — scheme, user and host are kept (the target stays
    // diagnosable). The scheme is generic (RFC 3986: letters then
    // letters/digits/`+`/`.`/`-`): http, https, redis, postgresql…
    // covered. The password is anything but whitespace and `@`
    // (fail-closed: a literal `@` in a password is ambiguous, the capture
    // stops at the first one); a URL without `user:password@` (port only,
    // bare host) does not match — no over-redaction. Placed BEFORE
    // `keyed-env`: more specific, it finely redacts a value carried by a
    // named key before the coarse catch-up of the latter.
    Family {
        name: "url-credentials",
        pattern: r"\b([a-zA-Z][a-zA-Z0-9+.-]{1,15}://[^\s:/@]{1,64}:)([^\s@]+)(@\S+)",
        replacement: Replacement::UrlPassword,
        sample: "git clone https://deploy:s3cr3tpw@example.com/repo.git",
        secret: "s3cr3tpw",
    },
    // "Named key: value" secrets and environment variables (AWS_SECRET_*,
    // OPENAI_API_KEY, DB_PASSWORD…): the key is kept, the value redacted
    // (conditional replacement, [`value_decor`]).
    //
    // Six value alternatives, by priority: the escaped double-quoted
    // (`\"…\"`) first — otherwise the plain capture would only take the
    // backslash and the secret would remain — then the double-quoted
    // (`"…"`), the single-quoted (`'…'`), and finally three
    // **fail-closed** catch-up alternatives (v3) for NON-closed quoted
    // values (truncated/cut content): `\"…` escaped unclosed, `["']…`
    // quoted unclosed, then the raw one. They come AFTER the closed forms
    // (the order of alternatives prevails); an unclosed value is redacted
    // without suffix. Group 2 accepts the closing quote of a quoted JSON
    // key (`"api_key": "…"`) ; it is re-emitted as-is.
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
        // Constant valid patterns: a compilation failure is a bug.
        #[allow(clippy::expect_used)]
        let compile = |p: &str| Regex::new(p).expect("motif de redaction valide");
        let families = FAMILIES
            .iter()
            .map(|f| (f.name, compile(f.pattern), f.replacement))
            .collect();
        Compiled { families }
    })
}

/// Quote decor of the captured value: (prefix, suffix) re-emitted around
/// `[REDACTED]` to preserve the structure of the host document.
///
/// The `\"` prefix (backslash + quote, JSON-escaped) is handled: re-emitted
/// as-is. For the **unclosed** forms (v3 catch-up: `\"secret123`, `"secret`,
/// `'secret`), no suffix — the catch-up class excludes quotes, so the
/// captured value cannot end with a quote and the conditional suffix below
/// stays empty.
fn value_decor(value: &str) -> (&'static str, &'static str) {
    let prefix = if value.starts_with("\\\"") {
        // JSON-escaped quotes (`\"secret\"`): re-emitted as-is, the validity
        // of the host document is preserved.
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

/// Redacts the secrets of a string (file, tool output, span).
///
/// Unaffected text is left unchanged; the function is idempotent
/// (`redact(redact(x)) == redact(x)`, tested).
pub fn redact(input: &str) -> String {
    let p = patterns();
    let mut out = input.to_owned();
    for (_, re, replacement) in &p.families {
        match replacement {
            Replacement::Marker(rep) => out = re.replace_all(&out, *rep).into_owned(),
            // keyed-env: the key and its separator are kept, the value
            // redacted with its quote decor (host document parseable).
            Replacement::KeyedValue => {
                out = re
                    .replace_all(&out, |caps: &regex::Captures| {
                        let part = |i: usize| caps.get(i).map_or("", |m| m.as_str());
                        let (prefix, suffix) = value_decor(part(3));
                        format!("{}{}{prefix}{REDACTED}{suffix}", part(1), part(2))
                    })
                    .into_owned();
            }
            // url-credentials: origin and `@host` kept, only the password
            // becomes the marker. Idempotent by construction: the marker
            // re-matches as password and is re-emitted identically.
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

/// Indicates whether a string contains a secret detected by the catalog.
///
/// Cost: a full pass of [`redact`] (all families). Intended usage: rare
/// **persistence** decisions (an "always" vote on a permission rule,
/// retroactive data migration) — NEVER on a hot matching path: permission
/// rule matching does not consult this function (C7).
#[must_use]
pub fn contains_secret(input: &str) -> bool {
    redact(input) != input
}

/// Lists the family names of the catalog (traceability / `audit`).
#[must_use]
pub fn family_names() -> Vec<&'static str> {
    FAMILIES.iter().map(|f| f.name).collect()
}

#[cfg(test)]
mod tests {
    use super::{FAMILIES, REDACTED, contains_secret, family_names, redact};

    /// Per-family test (`NX-083`): the secret of each family MUST disappear
    /// and the marker be present. A family whose pattern does not work
    /// fails here.
    #[test]
    fn catalog_per_family() {
        for f in FAMILIES {
            let out = redact(f.sample);
            assert!(
                !out.contains(f.secret),
                "family \"{}\": secret visible in {out:?} (sample {})",
                f.name,
                f.sample
            );
            assert!(
                out.contains(REDACTED),
                "family \"{}\": marker absent in {out:?}",
                f.name
            );
        }
    }

    /// The catalog is non-empty and versioned.
    #[test]
    fn catalog_versioned_and_nonempty() {
        const { assert!(super::CATALOG_VERSION >= 1) };
        assert!(!family_names().is_empty());
        // Each family has a distinct name (no silent duplicate).
        let names = family_names();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(names.len(), sorted.len(), "duplicate family names");
    }

    /// Key kept, value redacted (named family).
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

    /// Double-quoted value: `API_KEY="secret"` →
    /// `API_KEY="[REDACTED]"` (decor preserved).
    #[test]
    fn keyed_double_quoted_value() {
        assert_eq!(redact("API_KEY=\"secret\""), "API_KEY=\"[REDACTED]\"");
    }

    /// Single-quoted value: `API_KEY='secret'` →
    /// `API_KEY='[REDACTED]'`.
    #[test]
    fn keyed_single_quoted_value() {
        assert_eq!(redact("API_KEY='secret'"), "API_KEY='[REDACTED]'");
    }

    /// Top-level JSON document: the secret disappears, `api_key` is kept
    /// and the document remains parseable.
    #[test]
    fn keyed_json_document_stays_parseable() {
        let doc = r#"{"api_key": "secret123"}"#;
        let out = redact(doc);
        assert!(!out.contains("secret123"));
        assert!(out.contains("api_key"));
        assert!(out.contains(REDACTED));
        serde_json::from_str::<serde_json::Value>(&out)
            .expect("redacted document must remain valid JSON");
    }

    /// NON-closed quoted value (v3, fail-closed): `api_key="secret123` →
    /// the secret disappears, the key and the `"` prefix are kept.
    #[test]
    fn keyed_unclosed_double_quoted() {
        let out = redact("api_key=\"secret123");
        assert!(!out.contains("secret123"), "out : {out:?}");
        assert!(out.contains("api_key"));
        assert!(out.contains("api_key=\"[REDACTED]"), "out : {out:?}");
    }

    /// Single-quoted NON-closed quoted value (v3): `api_key='secret123`.
    #[test]
    fn keyed_unclosed_single_quoted() {
        let out = redact("api_key='secret123");
        assert!(!out.contains("secret123"), "out : {out:?}");
        assert!(out.contains("api_key"));
        assert!(out.contains("api_key='[REDACTED]"), "out : {out:?}");
    }

    /// Truncated JSON (v3, fail-closed): `{"note":"api_key=\"secret123` — the
    /// secret disappears and the escaped decor `\"` is re-emitted as prefix.
    /// No parseability assert: the host document is truncated by
    /// construction.
    #[test]
    fn keyed_unclosed_json_escaped() {
        let out = redact(r#"{"note":"api_key=\"secret123"#);
        assert!(!out.contains("secret123"), "out : {out:?}");
        assert!(out.contains("api_key"));
        assert!(out.contains(r#"api_key=\"[REDACTED]"#), "out : {out:?}");
    }

    /// Catch-up idempotence (v3): `api_key="[REDACTED]` re-matched by the
    /// `["']…` alternative → re-emitted identically (prefix + marker).
    #[test]
    fn keyed_unclosed_idempotent() {
        assert_eq!(redact("api_key=\"[REDACTED]"), "api_key=\"[REDACTED]");
        assert_eq!(redact(r#"api_key=\"[REDACTED]"#), r#"api_key=\"[REDACTED]"#);
    }

    /// JSON-escaped case: a host document whose string value contains
    /// `api_key=\"secret123\"` — the secret disappears and the host document
    /// remains parseable (the suffix `\"` is re-emitted).
    #[test]
    fn keyed_json_escaped_value_stays_parseable() {
        let doc = r#"{"note":"api_key=\"secret123\""}"#;
        let out = redact(doc);
        assert!(!out.contains("secret123"), "secret visible in {out:?}");
        assert!(out.contains("api_key"));
        // Escaped decor re-emitted (prefix and suffix `\"`).
        assert!(
            out.contains("api_key=\\\"[REDACTED]\\\""),
            "output: {out:?}"
        );
        serde_json::from_str::<serde_json::Value>(&out)
            .expect("redacted host document must remain valid JSON");
    }

    /// Idempotence: `redact(redact(x)) == redact(x)` on a sample covering
    /// the 3 quoted forms + the raw one + the token families, including the
    /// unclosed forms (v3 catch-up) and the URL userinfo (v4).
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
            assert_eq!(once, twice, "redact not idempotent on {s:?}");
        }
    }

    /// Normal text is not modified (no over-redaction).
    #[test]
    fn leaves_normal_text_untouched() {
        assert_eq!(redact("hello world, 1234"), "hello world, 1234");
        assert_eq!(redact("token budget : 12"), "token budget : 12");
        assert_eq!(redact("nothing to redact here"), "nothing to redact here");
        // URLs WITHOUT userinfo (v4): untouched — a port or a bare host
        // is not enough to trigger the `url-credentials` family.
        assert_eq!(
            redact("https://example.com/a/b?x=1"),
            "https://example.com/a/b?x=1"
        );
        assert_eq!(
            redact("http://localhost:8080/health"),
            "http://localhost:8080/health"
        );
    }

    /// `url-credentials` family (v4, C7): generic scheme (http, https,
    /// redis) — scheme, user and host kept, only the password redacted;
    /// idempotence of the redacted form.
    #[test]
    fn url_credentials_family() {
        // https
        let out = redact("git clone https://deploy:s3cr3tpw@example.com/repo.git");
        assert!(!out.contains("s3cr3tpw"), "out : {out:?}");
        assert!(
            out.contains("https://deploy:[REDACTED]@example.com/repo.git"),
            "out : {out:?}"
        );
        // http + port + literal address
        let out = redact("http://admin:pw1234@10.0.0.1:8080/admin");
        assert!(!out.contains("pw1234"), "out : {out:?}");
        assert!(
            out.contains("http://admin:[REDACTED]@10.0.0.1:8080/admin"),
            "out : {out:?}"
        );
        // Generic scheme (RFC 3986) outside http(s)
        let out = redact("redis://cache:k311@redis.internal:6379/0");
        assert!(!out.contains("k311"), "out : {out:?}");
        assert!(
            out.contains("redis://cache:[REDACTED]@redis.internal:6379/0"),
            "out : {out:?}"
        );
        // The redacted form is stable (the marker re-matches as password
        // and is re-emitted identically).
        let once = redact("https://u:pw1234@examplehost/p");
        assert_eq!(once, redact(&once), "redact non idempotent : {once:?}");
    }

    /// `contains_secret` (v4, C7): detects the known families (bearer,
    /// named key, URL userinfo) and sees no secret in ordinary text —
    /// usage: persistence decision, never matching.
    #[test]
    fn contains_secret_detects_known_families() {
        // bearer family (synthetic marker).
        assert!(contains_secret("Authorization: Bearer abcdef123456789"));
        // named-key family (synthetic marker).
        assert!(contains_secret(
            "AWS_SECRET_ACCESS_KEY=syntheticawskey9999Xyz"
        ));
        // url-credentials family (synthetic marker).
        assert!(contains_secret(
            "https://deploy:s3cr3tpw@example.com/repo.git"
        ));
        // Ordinary text: negative (no over-detection).
        assert!(!contains_secret("git status && cargo test --workspace"));
        assert!(!contains_secret("hello world, 1234"));
        assert!(!contains_secret(""));
    }
}
