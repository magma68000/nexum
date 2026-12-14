//! Truncation of tool outputs (backlog NX-026).
//!
//! An output > `max_chars` is truncated (head + tail) with an explicit
//! marker; the full version is kept in
//! `.nexum/artifacts/<session>/` (never lost, never returned as-is to the
//! model).
//!
//! # Artifacts: privileged internal effects (NX-FU-04)
//!
//! Artifacts are **privileged internal effects** of the harness — never
//! triggered by a direct model call: no permission gate. In return, the
//! caller (the engine, `run_tool`) validates the path **before** writing
//! via the confinement component ([`crate::confinement`]: canonicalization
//! and sub-root, `deny_nexum = false`) and sanitizes the filename
//! (`confinement::sanitize_filename`). A refused path → no artifact
//! (`artifact_path = None`): the marker signals a truncated output without
//! a full version, without failing the tool operation.
//!
//! TOCTOU limits and confinement invariants: see `nexum_tools::confinement`
//! module docs (NX-FU-04).

use std::path::Path;

/// Truncation policy.
#[derive(Debug, Clone, Copy)]
pub struct TruncationPolicy {
    /// Threshold in characters (beyond: truncation + artifact).
    pub max_chars: u32,
}

impl Default for TruncationPolicy {
    fn default() -> Self {
        Self { max_chars: 20_000 }
    }
}

impl TruncationPolicy {
    /// Slices the output; returns `(text_for_the_model, truncated)`.
    ///
    /// - `artifact_path`: where to write the full version (created if
    ///   needed). On write failure, the marker indicates it without failing
    ///   the operation.
    pub fn truncate(&self, output: String, artifact_path: Option<&Path>) -> (String, bool) {
        let total = output.chars().count();
        if (total as u32) <= self.max_chars {
            return (output, false);
        }

        // Head (2/3) and tail (1/3), cut at character boundaries.
        let head_len = (self.max_chars * 2 / 3) as usize;
        let tail_len = (self.max_chars / 3) as usize;
        let head: String = output.chars().take(head_len).collect();
        let tail: String = output.chars().skip(total - tail_len).collect();

        // Full version as artifact.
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

/// Writes an artifact (NX-FU-04): a **privileged internal effect** of the
/// harness (never triggered by a direct model call) — no permission gate,
/// but the caller validates the path via the confinement component
/// ([`crate::confinement`], canonicalization + sub-root,
/// `deny_nexum = false`) and sanitizes the filename before this call.
///
/// TOCTOU limits and confinement invariants: see `nexum_tools::confinement`
/// module docs (NX-FU-04).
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
        // The full version is in the artifact.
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
