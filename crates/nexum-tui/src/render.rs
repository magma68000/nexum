//! Rendu de la TUI (backlog NX-117) : pur sur l'état, vérifiable sur le
//! backend de test de ratatui (sans terminal).
//!
//! Organisation de l'écran, de haut en bas : conversation défilante, ligne
//! de notification, panneau de permission, saisie, barre de statut. Un écran
//! superposé (aide, contexte, usage) se dessine par-dessus.

use nexum_core::ToolStatus;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Paragraph, Wrap};

use crate::state::{AppState, Overlay, TransItem, TurnPhase};
use crate::theme::Palette;

/// Hauteur du panneau de permission (bordures comprises) : cible, portée,
/// mention « décision ponctuelle », choix.
const PERM_H: u16 = 6;
/// Largeur maximale d'un écran superposé.
const OVERLAY_W: u16 = 80;

/// Lignes de l'écran d'aide (`/help`).
#[must_use]
pub fn help_lines() -> Vec<String> {
    [
        "Commandes",
        "  /help      cette aide",
        "  /context   contexte injecté au modèle, puis budget",
        "  /usage     budgets et consommation",
        "  /theme     changer de thème",
        "  /clear     nouvelle conversation",
        "  /exit      quitter",
        "",
        "Touches",
        "  Entrée          envoyer",
        "  Maj+Entrée      saut de ligne (aussi Ctrl+J, ou \\ en fin de ligne)",
        "  Échap           interrompre le tour, fermer un panneau,",
        "                  ou effacer la saisie",
        "  Ctrl+O          déplier ou replier le dernier appel d'outil",
        "  Ctrl+C          interrompre le tour ; deux fois au repos : quitter",
        "  Ctrl+D          quitter",
        "  PgUp, PgDn      défiler la conversation",
    ]
    .iter()
    .map(|line| (*line).to_owned())
    .collect()
}

/// Dessine un écran complet pour `state`.
pub fn draw(frame: &mut Frame<'_>, state: &AppState) {
    let palette = state.theme.palette();
    let area = frame.area();
    frame
        .buffer_mut()
        .set_style(area, Style::default().bg(palette.bg).fg(palette.fg));

    let input_h = line_count(&state.input);
    let notice_h = u16::from(state.notice.is_some());
    let perm_h = u16::from(!state.pending_perms.is_empty()) * PERM_H;
    let bottom = input_h
        .saturating_add(notice_h)
        .saturating_add(perm_h)
        .saturating_add(1);
    let transcript_h = area.height.saturating_sub(bottom);

    let mut y = area.y;
    let transcript = Rect::new(area.x, y, area.width, transcript_h);
    render_transcript(frame, state, palette, transcript);
    y = y.saturating_add(transcript_h);

    if let Some(notice) = &state.notice {
        let line = Line::from(Span::styled(
            notice.clone(),
            Style::default().fg(palette.dim),
        ));
        frame.render_widget(Paragraph::new(line), Rect::new(area.x, y, area.width, 1));
        y = y.saturating_add(1);
    }

    if !state.pending_perms.is_empty() {
        let panel = Rect::new(area.x, y, area.width, PERM_H);
        render_permission(frame, state, palette, panel);
        y = y.saturating_add(PERM_H);
    }

    let input = Rect::new(area.x, y, area.width, input_h);
    render_input(frame, state, palette, input);
    y = y.saturating_add(input_h);
    let status = Rect::new(area.x, y, area.width, 1);
    render_status(frame, state, palette, status);

    if let Some(overlay) = &state.overlay {
        render_overlay(frame, overlay, palette, area);
    }
}

/// Nombre de lignes d'affichage d'un texte (au moins une).
fn line_count(text: &str) -> u16 {
    u16::try_from(text.split('\n').count()).unwrap_or(u16::MAX)
}

/// Coupe `text` en lignes d'au plus `width` caractères, au dernier espace ;
/// un mot plus large que la ligne est coupé brutalement. L'indentation est
/// conservée sur la première ligne. Un texte vide rend une ligne vide.
#[must_use]
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_owned()];
    }
    let body = text.trim_start_matches(' ');
    let indent = text.len() - body.len();
    let mut lines = wrap_words(body, width.saturating_sub(indent).max(1), width);
    if let Some(first) = lines.first_mut() {
        first.insert_str(0, &" ".repeat(indent));
    }
    lines
}

/// Coupe un texte sans indentation ; la première ligne dispose de
/// `first_width` colonnes, les suivantes de `width`.
fn wrap_words(text: &str, first_width: usize, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut limit = first_width;
    for word in text.split(' ') {
        let word_len = word.chars().count();
        if !current.is_empty() && current.chars().count() + 1 + word_len > limit {
            lines.push(std::mem::take(&mut current));
            limit = width;
        }
        if current.is_empty() && word_len > limit {
            let letters: Vec<char> = word.chars().collect();
            let mut start = 0;
            let mut piece = limit;
            while start < letters.len() {
                let end = (start + piece).min(letters.len());
                lines.push(letters[start..end].iter().collect());
                start = end;
                piece = width;
            }
            limit = width;
            continue;
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// Libellé et couleur d'une ligne d'outil selon son statut.
fn tool_status(status: Option<ToolStatus>, palette: Palette) -> (&'static str, Color) {
    match status {
        None => ("en cours", palette.accent),
        Some(ToolStatus::Completed) => ("terminé", palette.ok),
        Some(ToolStatus::Failed) => ("échec", palette.err),
        Some(ToolStatus::Denied) => ("refusé", palette.warn),
        Some(ToolStatus::Cancelled) => ("annulé", palette.dim),
    }
}

/// Lignes de la conversation, chacune avec son style.
fn transcript_lines(state: &AppState, palette: Palette) -> Vec<(Style, String)> {
    let plain = Style::default().fg(palette.fg);
    let dim = Style::default().fg(palette.dim);
    let user = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let mut lines: Vec<(Style, String)> = Vec::new();

    for item in &state.trans {
        match item {
            TransItem::User(text) => {
                for (rank, part) in text.split('\n').enumerate() {
                    let line = if rank == 0 {
                        format!("› {part}")
                    } else {
                        format!("  {part}")
                    };
                    lines.push((user, line));
                }
            }
            TransItem::Assistant(text) => {
                // Bloc encore vide : le tour vient de démarrer.
                if text.is_empty() {
                    lines.push((dim, "…".to_owned()));
                }
                for part in text.split('\n') {
                    lines.push((plain, part.to_owned()));
                }
            }
            TransItem::Tool(index) => {
                if let Some(entry) = state.tools.get(*index) {
                    let (label, color) = tool_status(entry.status, palette);
                    let title = format!("▸ {} {} [{label}]", entry.name, entry.title);
                    lines.push((Style::default().fg(color), title));
                    if entry.expanded {
                        lines.push((dim, format!("  args : {}", entry.raw_input)));
                        for part in entry.output.split('\n') {
                            lines.push((dim, format!("  {part}")));
                        }
                    }
                }
            }
            TransItem::Note(note) => lines.push((Style::default().fg(palette.warn), note.clone())),
        }
        // Une ligne vide sépare les entrées.
        lines.push((plain, String::new()));
    }
    lines
}

/// La conversation, ancrée en bas ; `state.scroll` la remonte de n lignes.
fn render_transcript(frame: &mut Frame<'_>, state: &AppState, palette: Palette, area: Rect) {
    if area.area() == 0 {
        return;
    }
    let width = usize::from(area.width);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for (style, text) in transcript_lines(state, palette) {
        for piece in wrap(&text, width) {
            lines.push(Line::from(Span::styled(piece, style)));
        }
    }
    let visible = usize::from(area.height);
    let max_offset = lines.len().saturating_sub(visible);
    let offset = max_offset.saturating_sub(usize::from(state.scroll));
    let end = (offset + visible).min(lines.len());
    // Contenu plus court que la zone : il reste collé à la saisie.
    let shown = u16::try_from(end - offset).unwrap_or(u16::MAX);
    let lift = area.height.saturating_sub(shown);
    let anchored = Rect::new(area.x, area.y.saturating_add(lift), area.width, shown);
    frame.render_widget(Paragraph::new(lines[offset..end].to_vec()), anchored);
}

fn render_input(frame: &mut Frame<'_>, state: &AppState, palette: Palette, area: Rect) {
    let prompt = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let text_style = Style::default().fg(palette.fg);
    let lines: Vec<Line<'static>> = state
        .input
        .split('\n')
        .enumerate()
        .map(|(rank, part)| {
            let prefix = if rank == 0 {
                Span::styled("› ", prompt)
            } else {
                Span::styled("  ", text_style)
            };
            Line::from(vec![prefix, Span::styled(part.to_owned(), text_style)])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_status(frame: &mut Frame<'_>, state: &AppState, palette: Palette, area: Rect) {
    let running = state.turn == TurnPhase::Running;
    let left = if running {
        format!("{} · en cours", state.model)
    } else {
        state.model.clone()
    };
    // C26 : session perdue — le segment reste visible tant que la session
    // n'est pas re-créée (`/clear`).
    let mut left_spans = vec![Span::styled(left, Style::default().fg(palette.fg))];
    if state.lease_lost {
        left_spans.push(Span::styled(
            " · lease perdu",
            Style::default().fg(palette.err),
        ));
    }
    let counters = format!(
        "mode:{} · ↑{} ↓{} tok",
        state.mode, state.tokens_in, state.tokens_out
    );
    let right = match (state.context_est, state.context_warn) {
        (Some(estimated), Some(warn)) => format!("{counters} · ctx {estimated}/{warn}"),
        _ => counters,
    };
    let used: usize = left_spans
        .iter()
        .map(|span| span.content.chars().count())
        .sum::<usize>()
        + right.chars().count();
    let padding = usize::from(area.width).saturating_sub(used);
    left_spans.push(Span::raw(" ".repeat(padding)));
    left_spans.push(Span::styled(right, Style::default().fg(palette.dim)));
    frame.render_widget(Paragraph::new(Line::from(left_spans)), area);
}

fn render_permission(frame: &mut Frame<'_>, state: &AppState, palette: Palette, area: Rect) {
    // Seule la demande de tête est affichée : la file déroule dans l'ordre
    // des demandes (C1). Un compteur signale les demandes restantes.
    let Some(perm) = state.pending_perms.front() else {
        return;
    };
    let warn = Style::default().fg(palette.warn);
    let title = match state.pending_perms.len() {
        0 | 1 => String::from(" permission "),
        n => format!(" permission (1/{n}) "),
    };
    let block = Block::bordered()
        .border_style(warn)
        .title(Span::styled(title, warn));
    let inner = block.inner(area);
    let choice = Style::default()
        .fg(palette.accent)
        .add_modifier(Modifier::BOLD);
    let text = vec![
        Line::from(Span::styled(
            format!("{} — {}", perm.tool, perm.title),
            Style::default().fg(palette.fg),
        )),
        Line::from(Span::styled(
            perm.target.clone(),
            Style::default().fg(palette.dim),
        )),
        // La TUI ne propose qu'une décision ponctuelle : aucune règle n'est
        // persistée (P0-E — l'ACP seul propose le vote « toujours »).
        Line::from(Span::styled(
            "décision ponctuelle — aucune règle persistée",
            Style::default().fg(palette.dim),
        )),
        Line::from(Span::styled("[y] accepter    [n] refuser", choice)),
    ];
    frame.render_widget(block, area);
    frame.render_widget(Paragraph::new(text), inner);
}

fn render_overlay(frame: &mut Frame<'_>, overlay: &Overlay, palette: Palette, area: Rect) {
    let (title, lines): (&str, Vec<String>) = match overlay {
        Overlay::Help => (" aide — Échap pour fermer ", help_lines()),
        Overlay::Context(lines) => (" contexte — Échap pour fermer ", lines.clone()),
        Overlay::Usage(lines) => (" usage — Échap pour fermer ", lines.clone()),
    };
    let wanted = u16::try_from(lines.len()).unwrap_or(u16::MAX);
    let height = area.height.min(wanted.saturating_add(2));
    let width = area.width.min(OVERLAY_W);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let block = Block::bordered()
        .border_style(Style::default().fg(palette.accent))
        .style(Style::default().bg(palette.bg).fg(palette.fg))
        .title(title);
    let text: Vec<Line<'static>> = lines.into_iter().map(Line::raw).collect();
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let paragraph = Paragraph::new(Text::from(text)).wrap(Wrap { trim: false });
    frame.render_widget(paragraph, inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use crate::state::{Action, ToolEntry, reduce};
    use crate::theme::Theme;
    use nexum_core::ToolKind;

    /// Rendu de `state` sur un terminal de test de 60 colonnes ; une chaîne
    /// par ligne.
    fn screen(state: &AppState, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(60, height)).expect("terminal de test");
        terminal.draw(|f| draw(f, state)).expect("rendu");
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn shows(rows: &[String], needle: &str) -> bool {
        rows.iter().any(|row| row.contains(needle))
    }

    fn idle() -> AppState {
        AppState::new("mock".to_owned(), Theme::Dark)
    }

    fn conversation() -> AppState {
        let mut s = idle();
        s.trans = vec![
            TransItem::User("bonjour".to_owned()),
            TransItem::Assistant("salut, voici le fichier".to_owned()),
            TransItem::Tool(0),
        ];
        s.tools.push(ToolEntry {
            id: "c1".to_owned(),
            name: "fs".to_owned(),
            title: "read a.txt".to_owned(),
            kind: ToolKind::Read,
            raw_input: r#"{"op":"read"}"#.to_owned(),
            status: Some(ToolStatus::Completed),
            output: "contenu".to_owned(),
            expanded: false,
        });
        reduce(
            &mut s,
            Action::Usage {
                input: 120,
                output: 34,
            },
        );
        s
    }

    #[test]
    fn wrap_breaks_at_spaces_and_hard_cuts_long_words() {
        assert_eq!(wrap("hello world foo", 6), ["hello", "world", "foo"]);
        assert_eq!(wrap("abcdefgh", 4), ["abcd", "efgh"]);
        assert_eq!(wrap("abc def", 20), ["abc def"]);
        assert_eq!(wrap("", 4), [""]);
        assert_eq!(wrap("abc", 0), ["abc"]);
        // L'indentation reste sur la première ligne, qui en dispose moins.
        assert_eq!(wrap("  contenu", 60), ["  contenu"]);
        assert_eq!(wrap("   ", 60), ["   "]);
        assert_eq!(wrap("  aa bb cc", 7), ["  aa bb", "cc"]);
        assert_eq!(wrap("  abcdef", 5), ["  abc", "def"]);
    }

    #[test]
    fn a_short_conversation_sits_just_above_the_input() {
        let mut s = conversation();
        let rows = screen(&s, 12);
        assert!(rows[0].trim().is_empty(), "{rows:?}");
        assert!(rows[8].starts_with("▸ fs"), "{rows:?}");
        assert!(rows[10].starts_with("› "), "{rows:?}");
        // Un message de plus : l'ensemble remonte d'une ligne.
        reduce(&mut s, Action::Note("encore".to_owned()));
        let rows = screen(&s, 12);
        assert!(rows[8].trim_end() == "encore", "{rows:?}");
        assert!(rows[6].starts_with("▸ fs"), "{rows:?}");
    }

    #[test]
    fn a_conversation_shows_messages_tool_calls_and_the_status_bar() {
        let rows = screen(&conversation(), 12);
        assert!(shows(&rows, "› bonjour"), "{rows:?}");
        assert!(shows(&rows, "salut, voici le fichier"), "{rows:?}");
        assert!(shows(&rows, "▸ fs read a.txt [terminé]"), "{rows:?}");
        // Dernière ligne : barre de statut ; juste au-dessus : la saisie.
        assert!(rows[11].contains("mock"), "{rows:?}");
        assert!(rows[11].contains("mode:default · ↑120 ↓34 tok"), "{rows:?}");
        assert!(rows[10].starts_with("› "));
    }

    #[test]
    fn ctrl_o_reveals_then_hides_the_details_of_the_last_tool() {
        let mut s = conversation();
        reduce(&mut s, Action::ToggleTool);
        let rows = screen(&s, 12);
        assert!(shows(&rows, r#"args : {"op":"read"}"#), "{rows:?}");
        assert!(shows(&rows, "  contenu"), "{rows:?}");
        reduce(&mut s, Action::ToggleTool);
        assert!(!shows(&screen(&s, 12), "args :"));
    }

    #[test]
    fn a_running_turn_shows_an_ellipsis_and_the_running_flag() {
        let mut s = idle();
        reduce(&mut s, Action::TurnStarted);
        let rows = screen(&s, 6);
        assert!(shows(&rows, "…"), "{rows:?}");
        assert!(rows[5].contains("mock · en cours"), "{rows:?}");
    }

    #[test]
    fn a_pending_permission_takes_the_panel_above_the_input() {
        let mut s = conversation();
        reduce(
            &mut s,
            Action::PermAsked {
                seq: 1,
                tool: "shell".to_owned(),
                title: "cargo test".to_owned(),
                target: "shell · cargo test".to_owned(),
            },
        );
        let rows = screen(&s, 12);
        assert!(shows(&rows, "shell — cargo test"), "{rows:?}");
        assert!(shows(&rows, "shell · cargo test"), "{rows:?}");
        // P0-E : le prompt annonce explicitement la nature ponctuelle de la
        // décision (la TUI ne persiste aucune règle).
        assert!(
            shows(&rows, "décision ponctuelle — aucune règle persistée"),
            "{rows:?}"
        );
        assert!(shows(&rows, "[y] accepter    [n] refuser"), "{rows:?}");
        // Le panneau borde la saisie, qui reste au-dessus de la barre de statut.
        assert!(rows[4].contains("permission"), "{rows:?}");
        assert!(rows[10].starts_with("› "), "{rows:?}");
        assert!(rows[11].contains("mock"));
    }

    /// C1 : avec plusieurs demandes en file, le panneau affiche le front et
    /// un compteur ; les demandes suivantes restent masquées.
    #[test]
    fn several_pending_permissions_show_a_counter_on_the_front_panel() {
        let mut s = conversation();
        reduce(
            &mut s,
            Action::PermAsked {
                seq: 1,
                tool: "fs".to_owned(),
                title: "read a.txt".to_owned(),
                target: "fs:read · a.txt".to_owned(),
            },
        );
        reduce(
            &mut s,
            Action::PermAsked {
                seq: 2,
                tool: "fs".to_owned(),
                title: "read b.txt".to_owned(),
                target: "fs:read · b.txt".to_owned(),
            },
        );
        let rows = screen(&s, 12);
        assert!(shows(&rows, "permission (1/2)"), "{rows:?}");
        assert!(shows(&rows, "fs — read a.txt"), "{rows:?}");
        assert!(
            !shows(&rows, "b.txt"),
            "seul le front est affiché : {rows:?}"
        );
    }

    #[test]
    fn a_multiline_input_spans_several_rows() {
        let mut s = idle();
        reduce(&mut s, Action::Char('a'));
        reduce(&mut s, Action::Newline);
        reduce(&mut s, Action::Char('b'));
        let rows = screen(&s, 8);
        assert!(rows[5].starts_with("› a"), "{rows:?}");
        assert!(rows[6].starts_with("  b"), "{rows:?}");
        assert!(rows[7].contains("mock"));
    }

    #[test]
    fn the_conversation_sticks_to_the_bottom_until_scrolled() {
        let mut s = idle();
        for rank in 0..40 {
            reduce(&mut s, Action::Note(format!("ligne {rank}")));
        }
        let rows = screen(&s, 12);
        assert!(shows(&rows, "ligne 39"), "{rows:?}");
        assert!(!shows(&rows, "ligne 0"), "{rows:?}");

        reduce(&mut s, Action::ScrollUp);
        reduce(&mut s, Action::ScrollUp);
        let rows = screen(&s, 12);
        assert!(!shows(&rows, "ligne 39"), "{rows:?}");
        assert!(shows(&rows, "ligne 35"), "{rows:?}");

        reduce(&mut s, Action::ScrollBottom);
        assert!(shows(&screen(&s, 12), "ligne 39"));
    }

    #[test]
    fn long_lines_are_wrapped_to_the_width_of_the_screen() {
        let mut s = idle();
        let long = "aaa bbb ccc ddd eee fff ggg hhh iii jjj kkk lll mmm nnn ooo ppp";
        reduce(&mut s, Action::Note(long.to_owned()));
        let rows = screen(&s, 6);
        // 63 caractères sur 60 colonnes : le dernier mot passe à la ligne.
        assert!(rows.iter().any(|row| row.trim_end() == "ppp"), "{rows:?}");
        assert!(rows.iter().all(|row| row.trim_end().chars().count() <= 60));

        reduce(&mut s, Action::Note("x".repeat(150)));
        let rows = screen(&s, 12);
        // Mot de 150 caractères : morceaux de 60 colonnes pour la dernière.
        let pieces: Vec<usize> = rows
            .iter()
            .map(|row| row.chars().filter(|c| *c == 'x').count())
            .filter(|count| *count > 0)
            .collect();
        assert_eq!(pieces, [60, 60, 30], "{rows:?}");
    }

    #[test]
    fn overlays_are_drawn_over_the_rest_of_the_screen() {
        let mut s = conversation();
        reduce(&mut s, Action::OpenOverlay(Overlay::Help));
        let rows = screen(&s, 24);
        assert!(shows(&rows, "/context"), "{rows:?}");
        assert!(shows(&rows, "Ctrl+O"), "{rows:?}");
        assert!(!shows(&rows, "› bonjour"), "{rows:?}");
    }

    #[test]
    fn a_lost_lease_is_signalled_in_the_status_bar() {
        let mut s = idle();
        reduce(&mut s, Action::LeaseLost);
        let rows = screen(&s, 6);
        // C26 : segment dédié, à côté du modèle, tant que la session n'est
        // pas re-créée.
        assert!(shows(&rows, "lease perdu"), "{rows:?}");
        assert!(shows(&rows, "session perdue"), "{rows:?}");
        // La colonne de droite reste en place.
        assert!(rows.last().is_some_and(|row| row.contains("mode:default")));
    }

    #[test]
    fn a_notice_occupies_its_own_line() {
        let mut s = idle();
        reduce(&mut s, Action::Notice("coucou".to_owned()));
        let rows = screen(&s, 4);
        assert!(rows[1].contains("coucou"), "{rows:?}");
        assert!(rows[2].starts_with("› "));
        assert!(rows[3].contains("mock"));
    }
}
