//! Tronquage des sorties d'outils (backlog NX-026).
//!
//! Une sortie > `max_chars` est tronquée (tête + queue) avec un marqueur
//! explicite ; la version complète est conservée dans
//! `.nexum/artifacts/<session>/` (jamais perdue, jamais renvoyée telle
//! quelle au modèle).
//!
//! # Artefacts : effets internes privilégiés (NX-FU-04)
//!
//! Les artefacts sont des effets **internes privilégiés** du harness —
//! jamais déclenchés par un appel modèle direct : pas de gate de
//! permission. En contrepartie, l'appelant (le moteur, `run_tool`) valide
//! le chemin **avant** écriture via le composant de confinement
//! ([`crate::confinement`] : canonicalisation + sous-root,
//! `deny_nexum = false`) et assainit le nom de fichier
//! (`confinement::sanitize_filename`). Un chemin refusé → pas d'artefact
//! (`artifact_path = None`) : le marqueur signale une sortie tronquée sans
//! version complète, sans faire échouer l'opération d'outil.
//!
//! Limite TOCTOU : canonicaliser avant le syscall n'élimine pas une
//! substitution de lien entre les deux — résiduel assumé, hors sandbox
//! complète (doc de module `confinement`).

use std::path::Path;

/// Politique de tronquage.
#[derive(Debug, Clone, Copy)]
pub struct TruncationPolicy {
    /// Seuil en caractères (au-delà : tronquage + artefact).
    pub max_chars: u32,
}

impl Default for TruncationPolicy {
    fn default() -> Self {
        Self { max_chars: 20_000 }
    }
}

impl TruncationPolicy {
    /// Tranche la sortie ; renvoie `(texte_pour_le_modele, tronque)`.
    ///
    /// - `artifact_path` : où écrire la version complète (créée si besoin).
    ///   En cas d'échec d'écriture, le marqueur l'indique sans faire échouer
    ///   l'opération.
    pub fn truncate(&self, output: String, artifact_path: Option<&Path>) -> (String, bool) {
        let chars = output.chars().count() as u32;
        if chars <= self.max_chars {
            return (output, false);
        }

        // Tête (2/3) et queue (1/3), coupées aux frontières de caractères.
        let head_len = (self.max_chars * 2 / 3) as usize;
        let tail_len = (self.max_chars / 3) as usize;
        let total = output.chars().count();
        let head: String = output.chars().take(head_len).collect();
        let tail: String = output.chars().skip(total - tail_len).collect();

        // Version complète en artefact.
        let mut artifact_note = String::new();
        if let Some(path) = artifact_path {
            match write_artifact(path, &output) {
                Ok(()) => artifact_note = format!(" — version complète : {}", path.display()),
                Err(e) => artifact_note = format!(" (artefact non écrit : {e})"),
            }
        }

        let marker = format!(
            "\n\n… [sortie tronquée : {total} caractères, seuil {}{artifact_note}] …\n\n",
            self.max_chars
        );
        let truncated = format!("{head}{marker}{tail}");
        (truncated, true)
    }
}

/// Écrit un artefact (NX-FU-04) : effet **interne privilégié** du harness
/// (jamais déclenché par un appel modèle direct) — pas de gate de
/// permission, mais l'appelant valide le chemin via le composant de
/// confinement ([`crate::confinement`], canonicalisation + sous-root,
/// `deny_nexum = false`) et assainit le nom de fichier avant cet appel.
///
/// Limite TOCTOU : canonicaliser avant le syscall n'élimine pas une
/// substitution de lien entre les deux — résiduel assumé, hors sandbox
/// complète.
fn write_artifact(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_output_is_untouched() {
        let p = TruncationPolicy::default();
        let (out, truncated) = p.truncate("petite sortie".to_owned(), None);
        assert_eq!(out, "petite sortie");
        assert!(!truncated);
    }

    #[test]
    fn long_output_is_truncated_with_marker_and_artifact() {
        let p = TruncationPolicy { max_chars: 100 };
        let long: String = (0..500).map(|i| format!("l{i:03} ")).collect();
        let dir = std::env::temp_dir().join(format!("nexum-trunc-{}", std::process::id()));
        let artifact = dir.join("full.txt");
        let (out, truncated) = p.truncate(long.clone(), Some(&artifact));

        assert!(truncated);
        assert!(out.contains("tronquée"));
        assert!(out.starts_with("l000"));
        assert!(out.trim_end().ends_with("l499"));
        assert!(out.len() < long.len());
        // La version complète est en artefact.
        let saved = std::fs::read_to_string(&artifact).unwrap();
        assert_eq!(saved, long);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn artifact_failure_does_not_fail_truncation() {
        let p = TruncationPolicy { max_chars: 20 };
        let long = "a".repeat(100);
        let impossible = std::path::Path::new("/non/existant/xyz/full.txt")
            .join("..")
            .join("x");
        let (out, truncated) = p.truncate(long, Some(&impossible));
        assert!(truncated);
        assert!(out.contains("artefact non écrit") || out.contains("version complète"));
    }
}
