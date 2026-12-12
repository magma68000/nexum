//! Redaction des secrets — filtre partagé (spec §10.3, règle 6).
//!
//! Appliqué avant toute persistance (traces, store, artifacts) et avant tout
//! retour d'outil au modèle. Les motifs sont versionnés ici ; l'extension du
//! catalogue est tracée par `NX-083`.

use std::sync::OnceLock;

use regex::Regex;

/// Marqueur de remplacement.
const REDACTED: &str = "[REDACTED]";

/// Motifs « format de clé connu » : le match complet est remplacé.
const FULL_PATTERNS: &[&str] = &[
    r"(?i)\bBearer\s+[A-Za-z0-9._-]{8,}",
    r"\bsk-[A-Za-z0-9_-]{16,}\b",
    r"\bgh[psro]_[A-Za-z0-9]{16,}\b",
    r"\bgithub_pat_[A-Za-z0-9_]{16,}\b",
    r"\bAKIA[0-9A-Z]{16}\b",
    r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
    r"\bAIza[0-9A-Za-z_-]{30,}\b",
];

/// Motifs « clé : valeur » / « clé = valeur » : la clé est conservée,
/// la valeur seule est remplacée.
const KEYED_PATTERN: &str = r#"(?i)\b(api[_-]?key|secret|token|password|passwd|authorization|bearer)\b(\s*[:=]\s*)[^\s"',;]+"#;
const KEYED_REPLACEMENT: &str = "$1$2[REDACTED]";

struct Patterns {
    full: Vec<Regex>,
    keyed: (Regex, &'static str),
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        // Motifs constants valides : un échec de compilation de regex est un bug.
        #[allow(clippy::expect_used)]
        let compile = |p: &str| Regex::new(p).expect("motif de redaction valide");
        let full = FULL_PATTERNS.iter().copied().map(&compile).collect();
        let keyed = compile(KEYED_PATTERN);
        Patterns {
            full,
            keyed: (keyed, KEYED_REPLACEMENT),
        }
    })
}

/// Redige les secrets d'une chaîne (fichier, sortie d'outil, span).
///
/// Le texte non concerné est laissé inchangé.
pub fn redact(input: &str) -> String {
    let p = patterns();
    let mut out = input.to_owned();
    for re in &p.full {
        out = re.replace_all(&out, REDACTED).into_owned();
    }
    out = p.keyed.0.replace_all(&out, p.keyed.1).into_owned();
    out
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn redacts_known_key_formats() {
        let cases = [
            ("key=sk-abcDEF1234567890xyz", "sk-abcDEF1234567890xyz"),
            ("token ghp_ABCDEF1234567890", "ghp_ABCDEF1234567890"),
            ("aws AKIA1234567890ABCDEF", "AKIA1234567890ABCDEF"),
            ("slack xoxb-1234567890-abcdef", "xoxb-1234567890-abcdef"),
            (
                "google AIzaSyA1234567890123456789012345678",
                "AIzaSyA1234567890123456789012345678",
            ),
        ];
        for (input, secret) in cases {
            let out = redact(input);
            assert!(
                !out.contains(secret),
                "secret visible dans {out:?} (input {input:?})"
            );
            assert!(out.contains("[REDACTED]"), "marqueur absent dans {out:?}");
        }
    }

    #[test]
    fn redacts_key_value_pairs_and_keeps_key() {
        let out = redact("api_key: supersecretvalue");
        assert!(!out.contains("supersecretvalue"));
        assert!(out.contains("api_key"));
        assert!(out.contains("[REDACTED]"));

        let out = redact("Authorization: Bearer abcdef123456789");
        assert!(!out.contains("abcdef123456789"));
        assert!(out.contains("Authorization"));
    }

    #[test]
    fn leaves_normal_text_untouched() {
        assert_eq!(redact("hello world, 1234"), "hello world, 1234");
        assert_eq!(redact("token budget : 12"), "token budget : 12");
        assert_eq!(redact("rien à rediger ici"), "rien à rediger ici");
    }
}
