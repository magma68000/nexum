//! Métadonnées de modèle : fenêtre de contexte et sortie maximale (backlog NX-023).
//!
//! Source unique du mapping modèle → capacités, conformément à la règle 7
//! (les seuils de compaction lisent ces valeurs dans `nexum-compact`).

/// Capacité d'un modèle de langue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// Nom exact du modèle tel que servi par le provider.
    pub name: String,
    /// Taille de la fenêtre de contexte (tokens).
    pub context_window: u32,
    /// Sortie maximale par complétion (tokens).
    pub max_output_tokens: u32,
}

impl ModelInfo {
    /// Fenêtre par défaut pour un modèle inconnu (borne prudente).
    const DEFAULT_WINDOW: u32 = 131_072;
    /// Sortie maximale par défaut pour un modèle inconnu.
    const DEFAULT_MAX_OUTPUT: u32 = 8_192;

    /// Recherche un modèle connu dans la table du §7.2.
    #[must_use]
    pub fn known(name: &str) -> Option<Self> {
        const TABLE: &[(&str, u32, u32)] = &[
            ("gpt-4o", 128_000, 16_384),
            ("gpt-4o-mini", 128_000, 16_384),
            ("gpt-4.1", 1_047_576, 32_768),
            ("gpt-4.1-mini", 1_047_576, 32_768),
            ("gpt-4.1-nano", 1_047_576, 32_768),
            ("o3", 200_000, 100_000),
            ("o4-mini", 200_000, 100_000),
            ("claude-3-5-sonnet-latest", 200_000, 8_192),
            ("claude-sonnet-4-20250514", 200_000, 64_000),
            ("claude-opus-4-20250514", 200_000, 32_000),
            ("gemini-2.0-flash", 1_048_576, 8_192),
            ("gemini-2.5-pro", 1_048_576, 65_536),
            ("gemini-2.5-flash", 1_048_576, 65_536),
        ];
        TABLE
            .iter()
            .find(|(n, _, _)| *n == name)
            .map(|(n, window, max_out)| Self {
                name: (*n).to_owned(),
                context_window: *window,
                max_output_tokens: *max_out,
            })
    }

    /// Capacités supposées pour un modèle non répertorié (borne prudente).
    #[must_use]
    pub fn assumed(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            context_window: Self::DEFAULT_WINDOW,
            max_output_tokens: Self::DEFAULT_MAX_OUTPUT,
        }
    }

    /// Capacité connue, sinon supposée.
    #[must_use]
    pub fn for_model(name: &str) -> Self {
        Self::known(name).unwrap_or_else(|| Self::assumed(name))
    }

    /// Borne la sortie demandée à la capacité du modèle.
    #[must_use]
    pub fn clamp_max_output(&self, requested: u32) -> u32 {
        requested.min(self.max_output_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::ModelInfo;

    #[test]
    fn known_models_are_found() {
        let info = ModelInfo::for_model("gpt-4o-mini");
        assert_eq!(info.context_window, 128_000);
        assert_eq!(info.max_output_tokens, 16_384);
        assert!(ModelInfo::known("gpt-4o-mini").is_some());
    }

    #[test]
    fn unknown_models_fall_back_to_assumed() {
        let info = ModelInfo::for_model("modele-invente-x9");
        assert_eq!(info.name, "modele-invente-x9");
        assert_eq!(info.context_window, ModelInfo::DEFAULT_WINDOW);
        assert!(ModelInfo::known("modele-invente-x9").is_none());
    }

    #[test]
    fn clamp_bounds_requested_output() {
        let info = ModelInfo::for_model("gpt-4o");
        assert_eq!(info.clamp_max_output(1_000), 1_000);
        assert_eq!(info.clamp_max_output(999_999), 16_384);
    }
}
