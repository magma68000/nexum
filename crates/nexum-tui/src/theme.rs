//! Thèmes de la TUI (backlog NX-117) : Dark, Solarized Dark, Solarized Light
//! et défaut du terminal.

use ratatui::style::Color;

/// Thème sélectionné.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    /// Fond sombre neutre, accent bleu.
    Dark,
    /// Solarized sombre (base03).
    SolarizedDark,
    /// Solarized clair (base3).
    SolarizedLight,
    /// Couleurs du terminal (aucune couleur forcée).
    Terminal,
}

impl Theme {
    /// Tous les thèmes, dans l'ordre de `/theme`.
    pub const ALL: [Theme; 4] = [
        Theme::Dark,
        Theme::SolarizedDark,
        Theme::SolarizedLight,
        Theme::Terminal,
    ];

    /// Nom court (message de `/theme`, option `--theme`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::SolarizedDark => "solarized-dark",
            Self::SolarizedLight => "solarized-light",
            Self::Terminal => "terminal",
        }
    }

    /// Thème suivant dans le cycle de `/theme`.
    #[must_use]
    pub fn next(&self) -> Self {
        let rank = Self::ALL
            .iter()
            .position(|t| t == self)
            .map_or(0, |i| (i + 1) % Self::ALL.len());
        Self::ALL[rank]
    }

    /// Reconstruit un thème depuis son nom (`--theme`) ; `-` et `_` sont
    /// équivalents, la casse est ignorée.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let wanted = name.trim().to_ascii_lowercase().replace('_', "-");
        Self::ALL.into_iter().find(|t| t.as_str() == wanted)
    }

    /// Palette du thème.
    #[must_use]
    pub fn palette(&self) -> Palette {
        match self {
            Self::Dark => Palette {
                bg: Color::Rgb(17, 17, 27),
                fg: Color::Rgb(203, 208, 225),
                accent: Color::Rgb(137, 180, 250),
                dim: Color::Rgb(108, 112, 134),
                ok: Color::Rgb(166, 227, 161),
                warn: Color::Rgb(249, 226, 175),
                err: Color::Rgb(243, 139, 168),
            },
            Self::SolarizedDark => Palette {
                bg: Color::Rgb(0, 43, 54),
                fg: Color::Rgb(238, 232, 213),
                accent: Color::Rgb(38, 139, 210),
                dim: Color::Rgb(88, 110, 117),
                ok: Color::Rgb(133, 153, 0),
                warn: Color::Rgb(181, 137, 0),
                err: Color::Rgb(220, 50, 47),
            },
            Self::SolarizedLight => Palette {
                bg: Color::Rgb(253, 246, 227),
                fg: Color::Rgb(7, 54, 66),
                accent: Color::Rgb(38, 139, 210),
                dim: Color::Rgb(147, 161, 161),
                ok: Color::Rgb(133, 153, 0),
                warn: Color::Rgb(181, 137, 0),
                err: Color::Rgb(220, 50, 47),
            },
            Self::Terminal => Palette {
                bg: Color::Reset,
                fg: Color::Reset,
                accent: Color::Reset,
                dim: Color::DarkGray,
                ok: Color::Reset,
                warn: Color::Reset,
                err: Color::Reset,
            },
        }
    }
}

/// Jeu de couleurs d'un thème.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// Fond de l'écran.
    pub bg: Color,
    /// Texte courant.
    pub fg: Color,
    /// Accent (saisie, outil en cours, sélections).
    pub accent: Color,
    /// Texte atténué (statut, détails d'outil).
    pub dim: Color,
    /// Réussite.
    pub ok: Color,
    /// Avertissement, refus, note système.
    pub warn: Color,
    /// Échec.
    pub err: Color,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_and_the_cycle_is_closed() {
        for theme in Theme::ALL {
            assert_eq!(Theme::parse(theme.as_str()), Some(theme));
            assert_eq!(Theme::parse(&theme.as_str().replace('-', "_")), Some(theme));
        }
        assert_eq!(Theme::Dark.next(), Theme::SolarizedDark);
        assert_eq!(Theme::Terminal.next(), Theme::Dark);
        assert_eq!(Theme::parse("inconnu"), None);
    }

    #[test]
    fn the_terminal_theme_forces_no_color() {
        let pal = Theme::Terminal.palette();
        assert_eq!(pal.bg, Color::Reset);
        assert_eq!(pal.fg, Color::Reset);
    }
}
