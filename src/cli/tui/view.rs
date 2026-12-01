use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::transcript::{clean, line_ranges, one_line, wrapped};
use super::{PendingApproval, State};

pub(super) fn draw(frame: &mut Frame<'_>, state: &mut State) {
    let area = frame.area();
    if area.width < 22 || area.height < 9 {
        frame.render_widget(Paragraph::new("Enlarge terminal (22 × 9 minimum)"), area);
        return;
    }

    let accent = color(state.color, Color::Cyan);
    let faint = Style::default().add_modifier(Modifier::DIM);
    frame.render_widget(
        Line::from(vec![
            Span::styled(
                " rpi ",
                accent.add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ),
            Span::styled(format!("  {}", one_line(&state.cwd)), faint),
        ]),
        row(area, 0),
    );

    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let phase = if state.model_picker.is_some() {
        "Choosing model".to_string()
    } else if state.pending.is_some() {
        "Awaiting approval".to_string()
    } else if state.cancelling {
        "Cancelling".to_string()
    } else if state.busy {
        let frame_icon = spinner[state.tick % spinner.len()];
        let elapsed = state
            .turn_started
            .map(|started| format!(" {:.1}s", started.elapsed().as_secs_f64()))
            .unwrap_or_default();
        format!("Working {frame_icon}{elapsed}")
    } else {
        "Ready".to_string()
    };
    let metrics = if state.total_tokens > 0 || state.context_pct >= 0.1 {
        format!(
            "  ·  {:.0}% ctx  {} tok",
            state.context_pct,
            format_tokens(state.total_tokens)
        )
    } else {
        String::new()
    };
    frame.render_widget(
        Line::styled(
            format!(
                " {}  ·  {}  ·  {phase}{metrics}",
                one_line(&state.model),
                state.mode
            ),
            faint,
        ),
        row(area, area.height - 1),
    );

    let input_width = usize::from(area.width - 2);
    state.draft_width = input_width;
    let mut input = line_ranges(&state.draft.text, input_width);
    let mut cursor_row = input
        .iter()
        .rposition(|range| range.start <= state.draft.cursor)
        .unwrap_or(0);
    let mut cursor_col = state.draft.text[input[cursor_row].start..state.draft.cursor].width();
    if cursor_col >= input_width {
        cursor_row += 1;
        cursor_col = 0;
        if cursor_row == input.len() {
            input.push(state.draft.cursor..state.draft.cursor);
        }
    }
    let input_rows = input.len().min(usize::from(area.height / 3)).min(6);
    let input_top = (cursor_row + 1)
        .saturating_sub(input_rows)
        .min(input.len() - input_rows);
    let input_area = Rect::new(
        area.x,
        area.bottom() - input_rows as u16 - 3,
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
    let tool_style = color(state.color, Color::LightYellow);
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
                accent.add_modifier(Modifier::REVERSED)
            } else {
                faint
            };
            frame.render_widget(
                Line::styled(format!(" {marker} {name:<13} {hint}"), style),
                Rect::new(area.x, menu_y + offset as u16, area.width, 1),
            );
        }
    }

    let input_lines = input
        .iter()
        .skip(input_top)
        .take(input_rows)
        .map(|range| Line::from(&state.draft.text[range.clone()]))
        .collect::<Vec<_>>();
    let title = if state.busy {
        " Next prompt · draft "
    } else {
        " Prompt "
    };
    let input_box = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(accent);
    frame.render_widget(Paragraph::new(input_lines).block(input_box), input_area);
    if let Some((picker, _)) = &state.model_picker {
        picker.draw(frame, accent);
    } else if let Some(pending) = &mut state.pending {
        approval(frame, area, pending, tool_style);
    } else {
        frame.set_cursor_position((
            input_area.x + 1 + cursor_col as u16,
            input_area.y + 1 + (cursor_row - input_top) as u16,
        ));
        if !state.busy && state.draft.text.is_empty() {
            frame.render_widget(
                Line::styled(" / Commands   F2 Tool details   PgUp/PgDn Scroll", faint),
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
        }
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

    #[test]
    fn formats_token_counts_compactly() {
        assert_eq!(format_tokens(420), "420");
        assert_eq!(format_tokens(4_500), "4.5k");
        assert_eq!(format_tokens(1_250_000), "1.2M");
    }
}
