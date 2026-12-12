//! Redaction des secrets — filtre partagé (spec §10.3, règle 6).
//!
//! Catalogue de motifs **versionné** ([`CATALOG_VERSION`]) et **testé par
//! famille** (`NX-083`) : chaque famille porte un échantillon de secret qui
//! DOIT disparaître après [`redact`] ; une famille dont le motif est cassé ou
//! absent échoue au test. Appliqué avant toute persistance (traces, store,
//! artifacts) et avant tout retour d'outil au modèle.

use std::sync::OnceLock;

use regex::Regex;

/// Marqueur de remplacement.
const REDACTED: &str = "[REDACTED]";

/// Version du catalogue de motifs (`NX-083`) : chaque extension incrémente et
/// est couverte par un test de famille.
pub const CATALOG_VERSION: u32 = 1;

/// Une famille de motifs : nom, regex, remplacement, et un échantillon.
///
/// `sample` contient `secret` ; après [`redact`], `secret` doit avoir
/// disparu et `[REDACTED]` être présent. C'est le test par famille.
struct Family {
    /// Nom de la famille (tracabilité).
    name: &'static str,
    /// Motif regex.
    pattern: &'static str,
    /// Remplacement (`[REDACTED]`, ou `$1$2[REDACTED]` pour les clés nommées).
    replacement: &'static str,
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
        replacement: REDACTED,
        sample: "Authorization: Bearer abcdef123456789",
        secret: "Bearer abcdef123456789",
    },
    Family {
        name: "openai",
        pattern: r"\bsk-[A-Za-z0-9_-]{16,}\b",
        replacement: REDACTED,
        sample: "key=sk-abcDEF1234567890xyz",
        secret: "sk-abcDEF1234567890xyz",
    },
    Family {
        name: "github",
        pattern: r"\bgh[psro]_[A-Za-z0-9]{16,}\b|\bgithub_pat_[A-Za-z0-9_]{16,}\b",
        replacement: REDACTED,
        sample: "token ghp_ABCDEF1234567890",
        secret: "ghp_ABCDEF1234567890",
    },
    Family {
        name: "aws-access-key",
        pattern: r"\bAKIA[0-9A-Z]{16}\b",
        replacement: REDACTED,
        sample: "aws AKIA1234567890ABCDEF",
        secret: "AKIA1234567890ABCDEF",
    },
    Family {
        name: "slack",
        pattern: r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b",
        replacement: REDACTED,
        sample: "slack xoxb-1234567890-abcdef",
        secret: "xoxb-1234567890-abcdef",
    },
    Family {
        name: "google",
        pattern: r"\bAIza[0-9A-Za-z_-]{30,}\b",
        replacement: REDACTED,
        sample: "google AIzaSyA1234567890123456789012345678",
        secret: "AIzaSyA1234567890123456789012345678",
    },
    // Secrets « clé nommée : valeur » et variables d'env (AWS_SECRET_*,
    // OPENAI_API_KEY, DB_PASSWORD…) : la clé est conservée, la valeur redigée.
    Family {
        name: "keyed-env",
        pattern: r#"(?i)\b(\w*(?:api[_-]?key|apikey|secret|token|password|passwd|access[_-]?key|authorization|bearer)\w*)(\s*[:=]\s*)([^\s"',;]+)"#,
        replacement: "$1$2[REDACTED]",
        sample: "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG",
        secret: "wJalrXUtnFEMI/K7MDENG",
    },
];

struct Compiled {
    families: Vec<(&'static str, Regex, &'static str)>,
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

/// Redige les secrets d'une chaîne (fichier, sortie d'outil, span).
///
/// Le texte non concerné est laissé inchangé.
pub fn redact(input: &str) -> String {
    let p = patterns();
    let mut out = input.to_owned();
    for (_, re, replacement) in &p.families {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

/// Liste des noms de familles du catalogue (tracabilité / `audit`).
#[must_use]
pub fn family_names() -> Vec<&'static str> {
    FAMILIES.iter().map(|f| f.name).collect()
}

#[cfg(test)]
mod tests {
    use super::{FAMILIES, REDACTED, family_names, redact};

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

    /// Le texte normal n'est pas modifié (pas de sur-redaction).
    #[test]
    fn leaves_normal_text_untouched() {
        assert_eq!(redact("hello world, 1234"), "hello world, 1234");
        assert_eq!(redact("token budget : 12"), "token budget : 12");
        assert_eq!(redact("rien à rediger ici"), "rien à rediger ici");
    }
}
