//! Model metadata: context window and maximum output (backlog NX-023).
//!
//! Single source of the model → capabilities mapping, in accordance with
//! rule 7 (the compaction thresholds read these values in `nexum-compact`).

/// Capability of a language model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// Exact name of the model as served by the provider.
    pub name: String,
    /// Context window size (tokens).
    pub context_window: u32,
    /// Maximum output per completion (tokens).
    pub max_output_tokens: u32,
}

impl ModelInfo {
    /// Default window for an unknown model (cautious bound).
    const DEFAULT_WINDOW: u32 = 131_072;
    /// Default maximum output for an unknown model.
    const DEFAULT_MAX_OUTPUT: u32 = 8_192;

    /// Looks up a known model in the §7.2 table.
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

    /// Assumed capabilities for an unlisted model (cautious bound).
    #[must_use]
    pub fn assumed(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            context_window: Self::DEFAULT_WINDOW,
            max_output_tokens: Self::DEFAULT_MAX_OUTPUT,
        }
    }

    /// Known capability, otherwise assumed.
    #[must_use]
    pub fn for_model(name: &str) -> Self {
        Self::known(name).unwrap_or_else(|| Self::assumed(name))
    }

    /// Bounds the requested output to the model capability.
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
