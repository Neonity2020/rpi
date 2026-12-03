use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::transcript::{clean, line_ranges, one_line, wrapped};
use super::{Draft, PendingApproval, State};

const FAINT: Style = Style::new().add_modifier(Modifier::DIM);
const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
const SEPARATOR: &str = " · ";

pub(super) fn draw(frame: &mut Frame<'_>, state: &mut State) {
    let area = frame.area();
    if area.width < 22 || area.height < 9 {
        frame.render_widget(Paragraph::new("Enlarge terminal (22 × 9 minimum)"), area);
        return;
    }

    let area = Rect::new(area.x + 1, area.y, area.width - 2, area.height);
    let accent = color(state.color, Color::Cyan);
    frame.render_widget(
        Line::from(vec![
            Span::styled("◆ ", accent),
            Span::styled("rpi", BOLD),
            Span::styled(concat!("  v", env!("CARGO_PKG_VERSION")), FAINT),
        ]),
        row(area, 0),
    );
    frame.render_widget(
        Line::styled(
            format!(
                "  {}",
                shorten(&one_line(&state.cwd), usize::from(area.width - 2), true)
            ),
            FAINT,
        ),
        row(area, 1),
    );

    // Keep the last cell free so a cursor at the end of a full row stays on that row.
    let input_width = usize::from(area.width - 4);
    if state.draft_width != input_width {
        state.draft_width = input_width;
        state.draft.preferred_column = None;
    }
    let input = line_ranges(&state.draft.text, input_width);
    let cursor_row = input
        .iter()
        .rposition(|range| range.start <= state.draft.cursor)
        .unwrap_or(0);
    let cursor_col = state.draft.text[input[cursor_row].start..state.draft.cursor].width();
    let input_rows = input
        .len()
        .min(usize::from((area.height - 7).min(area.height / 3)))
        .min(6);
    let input_top = state.draft_top.clamp(
        (cursor_row + 1).saturating_sub(input_rows),
        cursor_row.min(input.len() - input_rows),
    );
    state.draft_top = input_top;
    let input_area = Rect::new(
        area.x,
        area.bottom() - input_rows as u16 - 4,
        area.width,
        input_rows as u16 + 2,
    );
    let matches = state.matches();
    let menu_rows = matches
        .len()
        .min(5)
        .min(usize::from(input_area.y - area.y - 3));
    let menu_y = input_area.y - menu_rows as u16;
    let transcript = Rect::new(area.x + 1, area.y + 2, area.width - 2, menu_y - area.y - 2);
    let lines = state
        .transcript
        .visible(
            usize::from(transcript.width),
            usize::from(transcript.height),
            state.color,
        )
        .cloned()
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), transcript);

    if menu_rows > 0 {
        let selected = state.menu_index.min(matches.len() - 1);
        let start = (selected + 1).saturating_sub(menu_rows);
        for (offset, (name, hint)) in matches.iter().skip(start).take(menu_rows).enumerate() {
            let is_selected = start + offset == selected;
            let marker = if is_selected { "›" } else { " " };
            let style = if is_selected {
                accent.patch(BOLD)
            } else {
                FAINT
            };
            frame.render_widget(
                Line::from(vec![
                    Span::styled(format!(" {marker} {name:<13} "), style),
                    Span::styled(*hint, FAINT),
                ]),
                Rect::new(area.x, menu_y + offset as u16, area.width, 1),
            );
        }
    }

    let input_lines = input
        .iter()
        .skip(input_top)
        .take(input_rows)
        .map(|range| &state.draft.text[range.clone()]);
    composer(
        frame,
        input_area,
        &state.draft,
        input_lines,
        state.busy,
        state.color,
    );
    if input_top > 0 {
        frame.render_widget(Line::styled("↑", FAINT).right_aligned(), row(input_area, 0));
    }
    if input_top + input_rows < input.len() {
        frame.render_widget(
            Line::styled("↓", FAINT).right_aligned(),
            row(input_area, input_area.height - 1),
        );
    }
    footer(frame, area, state, menu_rows > 0);

    if let Some((picker, _)) = &state.model_picker {
        picker.draw(frame, accent);
    } else if let Some(pending) = &mut state.pending {
        approval(
            frame,
            frame.area(),
            pending,
            color(state.color, Color::LightYellow),
        );
    } else if let Some(scroll) = &mut state.shortcuts_scroll {
        shortcuts(frame, area, scroll, accent);
    } else {
        frame.set_cursor_position((
            input_area.x + 3 + cursor_col as u16,
            input_area.y + 1 + (cursor_row - input_top) as u16,
        ));
    }
}

fn composer<'a>(
    frame: &mut Frame<'_>,
    area: Rect,
    draft: &Draft,
    lines: impl Iterator<Item = &'a str>,
    busy: bool,
    colored: bool,
) {
    let accent = color(colored, Color::Cyan);
    let mut content = vec![Line::styled("▎", accent)];
    for (index, line) in lines.enumerate() {
        let text = if draft.text.is_empty() {
            let placeholder = if busy {
                "Draft next prompt"
            } else {
                "Write a prompt or type /"
            };
            Span::styled(
                shorten(placeholder, usize::from(area.width - 4), false),
                FAINT,
            )
        } else {
            Span::raw(line)
        };
        let marker = if index == 0 { "› " } else { "  " };
        content.push(Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(marker, BOLD),
            text,
        ]));
    }
    content.push(Line::styled("▎", accent));
    frame.render_widget(Paragraph::new(content), area);
}

fn footer(frame: &mut Frame<'_>, area: Rect, state: &State, has_menu: bool) {
    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let phase = if state.model_picker.is_some() {
        "Choosing model".to_owned()
    } else if state.pending.is_some() {
        "Awaiting approval".to_owned()
    } else if state.cancelling {
        "Cancelling".to_owned()
    } else if state.busy {
        let icon = spinner[state.tick % spinner.len()];
        let elapsed = state
            .turn_started
            .map(|started| format!(" {:.1}s", started.elapsed().as_secs_f64()))
            .unwrap_or_default();
        format!("Working {icon}{elapsed}")
    } else {
        "Ready".to_owned()
    };
    let phase_style = if state.pending.is_some() || state.cancelling {
        color(state.color, Color::LightYellow).patch(BOLD)
    } else if state.busy {
        color(state.color, Color::Cyan)
    } else {
        FAINT
    };

    let width = usize::from(area.width);
    let mode = state.mode.to_string();
    let model = one_line(&state.model);
    let phase_width = phase.width();
    let mut status = Vec::new();
    let mode_width = mode.width() + SEPARATOR.width();
    let model_budget = width.saturating_sub(phase_width + mode_width + SEPARATOR.width());
    if model_budget >= 4 && !model.is_empty() {
        status.push(Span::styled(shorten(&model, model_budget, false), BOLD));
        status.push(Span::styled(SEPARATOR, FAINT));
    }
    if phase_width + mode_width <= width {
        status.push(Span::styled(mode, FAINT));
        status.push(Span::styled(SEPARATOR, FAINT));
    }
    status.push(Span::styled(phase, phase_style));
    frame.render_widget(Line::from(status), row(area, area.height - 2));

    let tool_hint = if state.transcript.tools_expanded() {
        "Ctrl+T Collapse tools"
    } else {
        "Ctrl+T Expand tools"
    };
    let hints: &[&str] = if state.transcript.is_scrolled() {
        &["Ctrl+End Live", "PgUp/PgDn Scroll", tool_hint, "F1 Keys"]
    } else if has_menu {
        &["↑/↓ Select", "Tab Complete", "Esc Close", "F1 Keys"]
    } else if state.busy {
        &["Esc Cancel", "F1 Keys", tool_hint]
    } else {
        &["F1 Keys", "/ Commands", tool_hint, "PgUp/PgDn Scroll"]
    };
    let mut hint = String::new();
    for item in hints {
        if !hint.is_empty() {
            if hint.width() + SEPARATOR.width() + item.width() > width {
                break;
            }
            hint.push_str(SEPARATOR);
        }
        hint.push_str(item);
    }
    let hint_width = hint.width();
    let hint_area = row(area, area.height - 1);
    frame.render_widget(Line::styled(hint, FAINT), hint_area);
    if state.total_tokens > 0 || state.context_pct >= 0.1 {
        let metrics = format!(
            "{:.0}% ctx  {} tok",
            state.context_pct,
            format_tokens(state.total_tokens)
        );
        if hint_width + 2 + metrics.width() <= width {
            frame.render_widget(Line::styled(metrics, FAINT).right_aligned(), hint_area);
        }
    }
}

fn shortcuts(frame: &mut Frame<'_>, area: Rect, scroll: &mut usize, accent: Style) {
    let keys = [
        ("Enter", "Send prompt"),
        ("Alt+Enter", "Insert newline"),
        ("↑ / ↓", "Previous / next prompt"),
        ("Alt+↑ / Alt+↓", "Move between draft lines"),
        ("↑ / ↓", "Move in draft or browse history"),
        ("/", "Browse commands"),
        ("Tab", "Complete selected command"),
        ("Mouse wheel", "Scroll transcript"),
        ("PgUp / PgDn", "Scroll transcript by page"),
        ("Ctrl+End", "Follow live output"),
        ("Ctrl+T / F2", "Expand or collapse tool output"),
        ("Esc", "Cancel turn or close panel"),
        ("Ctrl+C", "Cancel turn or clear draft"),
        ("Ctrl+D", "Exit from an empty draft"),
    ];
    let width = area.width.min(54);
    let content_width = usize::from(width - 4);
    let lines = keys
        .iter()
        .flat_map(|(key, action)| {
            if 14 + action.width() <= content_width {
                vec![Line::from(vec![
                    Span::styled(format!("{key:<14}"), BOLD),
                    Span::raw(*action),
                ])]
            } else {
                let mut lines = vec![Line::styled(*key, BOLD)];
                lines.extend(wrapped(action, content_width).into_iter().map(Line::from));
                lines
            }
        })
        .collect::<Vec<_>>();
    let height = (lines.len() as u16 + 3).min(area.height);
    let panel = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, panel);
    frame.render_widget(
        Block::bordered().border_style(accent).title(" Shortcuts "),
        panel,
    );
    let visible = usize::from(height - 3);
    *scroll = (*scroll).min(lines.len().saturating_sub(visible));
    let hint = if visible < lines.len() {
        "↑↓ Scroll · Esc"
    } else {
        "Esc Close"
    };
    frame.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .skip(*scroll)
                .take(visible)
                .collect::<Vec<_>>(),
        ),
        Rect::new(panel.x + 2, panel.y + 1, width - 4, height - 3),
    );
    frame.render_widget(
        Line::styled(hint, FAINT),
        Rect::new(panel.x + 2, panel.bottom() - 2, width - 4, 1),
    );
}

fn shorten(text: &str, width: usize, keep_end: bool) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut budget = width - 1; // The ellipsis takes one terminal cell.
    let fits = |part: &&str| {
        let size = part.width();
        if size > budget {
            return false;
        }
        budget -= size;
        true
    };
    let graphemes = text.graphemes(true);
    if keep_end {
        let mut tail = graphemes.rev().take_while(fits).collect::<Vec<_>>();
        tail.reverse();
        format!("…{}", tail.concat())
    } else {
        format!("{}…", graphemes.take_while(fits).collect::<String>())
    }
}

fn approval(frame: &mut Frame<'_>, area: Rect, pending: &mut PendingApproval, style: Style) {
    let request = &pending.request;
    let body = format!(
        "{}\n{}\n{}",
        request.tool,
        request.warnings.join("\n"),
        pending.arguments
    );
    let mut lines = wrapped(&clean(&body), usize::from(area.width - 4));
    if let Some(diff) = &request.diff {
        lines.push(String::new());
        lines.extend(wrapped(&clean(diff), usize::from(area.width - 4)));
    }
    let keys: &[&str] = match (request.high_risk, area.width >= 44) {
        (true, true) => &[" y Allow   n Deny   Esc Cancel "],
        (false, true) => &[" y Once   a Session   n Deny   Esc Cancel "],
        (true, false) => &["y Allow   n Deny", "Esc Cancel"],
        (false, false) => &["y Once   a Session", "n Deny  Esc Cancel"],
    };
    let key_rows = keys.len() as u16;
    let height = (lines.len() + keys.len() + 2).min(usize::from(area.height - 2)) as u16;
    let modal = Rect::new(
        area.x + 1,
        area.y + (area.height - height) / 2,
        area.width - 2,
        height,
    );
    let section = Block::default()
        .borders(Borders::ALL)
        .border_style(style)
        .title(if request.high_risk {
            " High-risk approval "
        } else {
            " Tool approval "
        });
    frame.render_widget(Clear, modal);
    frame.render_widget(section, modal);
    let content = Rect::new(
        modal.x + 1,
        modal.y + 1,
        modal.width - 2,
        modal.height - 2 - key_rows,
    );
    pending.page_height = usize::from(content.height);
    pending.scroll = pending
        .scroll
        .min(lines.len().saturating_sub(pending.page_height));
    frame.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .skip(pending.scroll)
                .take(pending.page_height)
                .map(Line::from)
                .collect::<Vec<_>>(),
        ),
        content,
    );
    frame.render_widget(
        Paragraph::new(
            keys.iter()
                .map(|key| Line::styled(*key, style))
                .collect::<Vec<_>>(),
        ),
        Rect::new(
            modal.x + 1,
            modal.bottom() - 1 - key_rows,
            modal.width - 2,
            key_rows,
        ),
    );
}

fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(area.x, area.y + offset, area.width, 1)
}

fn color(enabled: bool, color: Color) -> Style {
    if enabled {
        Style::default().fg(color)
    } else {
        Style::default()
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::{Backend, TestBackend};
    use ratatui::layout::Position;

    #[test]
    fn full_width_cjk_draft_keeps_cursor_on_the_current_row() {
        let mut terminal = Terminal::new(TestBackend::new(22, 9)).unwrap();
        let mut state = State {
            draft: Draft::new("你好你好你好你好\nsecond".to_owned()),
            ..State::default()
        };
        state.draft.cursor = "你好你好你好你好".len();

        terminal.draw(|frame| draw(frame, &mut state)).unwrap();

        let backend = terminal.backend_mut();
        assert_eq!(backend.get_cursor_position().unwrap(), Position::new(20, 4));
        assert_eq!(backend.buffer()[(4, 5)].symbol(), "s");
        assert_eq!(backend.buffer()[(20, 4)].bg, Color::Reset);
    }

    #[test]
    fn formats_token_counts_compactly() {
        assert_eq!(format_tokens(420), "420");
        assert_eq!(format_tokens(4_500), "4.5k");
        assert_eq!(format_tokens(1_250_000), "1.2M");
    }

    #[test]
    fn long_draft_scrolls_only_when_cursor_leaves_the_visible_rows() {
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        let mut state = State {
            draft: Draft::new("a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\nl".to_owned()),
            ..State::default()
        };
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        assert_eq!(state.draft_top, 7);
        assert_eq!(terminal.backend().buffer()[(38, 7)].symbol(), "↑");
        assert_eq!(terminal.backend().buffer()[(38, 13)].symbol(), " ");

        state.draft.cursor = "a\nb\nc\nd\ne\nf\ng\n".len();
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        assert_eq!(state.draft_top, 7);
        assert_eq!(
            terminal.backend_mut().get_cursor_position().unwrap(),
            Position::new(4, 8),
        );

        state.draft.cursor -= 2;
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        assert_eq!(state.draft_top, 6);
        assert_eq!(terminal.backend().buffer()[(38, 7)].symbol(), "↑");
        assert_eq!(terminal.backend().buffer()[(38, 13)].symbol(), "↓");
    }

    #[test]
    fn composer_uses_terminal_colors_for_text_and_background() {
        for colored in [false, true] {
            let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
            let mut state = State {
                color: colored,
                draft: Draft::new("hello".to_owned()),
                ..State::default()
            };
            terminal.draw(|frame| draw(frame, &mut state)).unwrap();
            let cell = &terminal.backend().buffer()[(4, 6)];
            assert_eq!(cell.symbol(), "h");
            assert_eq!(cell.fg, Color::Reset);
            assert_eq!(cell.bg, Color::Reset);
        }
    }
}
