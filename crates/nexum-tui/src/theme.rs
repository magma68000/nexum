//! TUI themes (backlog NX-117): Dark, Solarized Dark, Solarized Light and
//! the terminal default.

use ratatui::style::Color;

/// Selected theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    /// Neutral dark background, blue accent.
    Dark,
    /// Solarized dark (base03).
    SolarizedDark,
    /// Solarized light (base3).
    SolarizedLight,
    /// Terminal colors (no forced color).
    Terminal,
}

impl Theme {
    /// All themes, in `/theme` order.
    pub const ALL: [Theme; 4] = [
        Theme::Dark,
        Theme::SolarizedDark,
        Theme::SolarizedLight,
        Theme::Terminal,
    ];

    /// Short name (`/theme` message, `--theme` option).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::SolarizedDark => "solarized-dark",
            Self::SolarizedLight => "solarized-light",
            Self::Terminal => "terminal",
        }
    }

    /// Next theme in the `/theme` cycle.
    #[must_use]
    pub fn next(&self) -> Self {
        let rank = Self::ALL
            .iter()
            .position(|t| t == self)
            .map_or(0, |i| (i + 1) % Self::ALL.len());
        Self::ALL[rank]
    }

    /// Rebuilds a theme from its name (`--theme`); `-` and `_` are
    /// equivalent, case is ignored.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        let wanted = name.trim().to_ascii_lowercase().replace('_', "-");
        Self::ALL.into_iter().find(|t| t.as_str() == wanted)
    }

    /// The theme's palette.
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

/// A theme's color set.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    /// Screen background.
    pub bg: Color,
    /// Current text.
    pub fg: Color,
    /// Accent (input, running tool, selections).
    pub accent: Color,
    /// Dimmed text (status, tool details).
    pub dim: Color,
    /// Success.
    pub ok: Color,
    /// Warning, denial, system note.
    pub warn: Color,
    /// Failure.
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
        assert_eq!(Theme::parse("unknown"), None);
    }

    #[test]
    fn the_terminal_theme_forces_no_color() {
        let pal = Theme::Terminal.palette();
        assert_eq!(pal.bg, Color::Reset);
        assert_eq!(pal.fg, Color::Reset);
    }
}
