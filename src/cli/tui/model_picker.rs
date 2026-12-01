use std::io::{Result, stdout};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal, backend::CrosstermBackend};
use unicode_width::UnicodeWidthStr;

use super::transcript::one_line;
use super::{Draft, TerminalMode};

pub(super) enum PickerAction {
    Continue,
    Cancel,
    Select(String),
}

pub(super) struct ModelPicker {
    models: Vec<String>,
    selected: usize,
    custom: Option<Draft>,
}

impl ModelPicker {
    pub fn new(models: Vec<String>) -> Self {
        Self {
            models,
            selected: 0,
            custom: None,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(custom) = &mut self.custom {
            custom.insert(&one_line(text));
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> PickerAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return PickerAction::Cancel;
        }
        if let Some(custom) = &mut self.custom {
            match key.code {
                KeyCode::Esc => self.custom = None,
                KeyCode::Enter if !custom.text.trim().is_empty() => {
                    return PickerAction::Select(custom.text.trim().to_owned());
                }
                _ => {
                    custom.key(key);
                }
            }
            return PickerAction::Continue;
        }
        match key.code {
            KeyCode::Esc => return PickerAction::Cancel,
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => self.selected = (self.selected + 1).min(self.models.len()),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = self.models.len(),
            KeyCode::Enter => {
                if let Some(model) = self.models.get(self.selected) {
                    return PickerAction::Select(model.clone());
                }
                self.custom = Some(Draft::default());
            }
            _ => {}
        }
        PickerAction::Continue
    }

    pub fn draw(&self, frame: &mut Frame<'_>, accent: Style) {
        let area = frame.area();
        if area.width < 18 || area.height < 6 {
            frame.render_widget(Clear, area);
            frame.render_widget(Paragraph::new("Resize terminal · Esc to close"), area);
            return;
        }
        let inside_rows = if self.custom.is_some() {
            2
        } else {
            self.models.len() + 1
        };
        let h = (inside_rows + 3).min(usize::from(area.height - 1)) as u16;
        let w = (area.width - 2).min(74);
        let panel = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(accent)
            .title(if self.custom.is_some() {
                " Enter model ID "
            } else {
                " Select model "
            });
        frame.render_widget(Clear, panel);
        frame.render_widget(block, panel);
        let content = Rect::new(panel.x + 1, panel.y + 1, panel.width - 2, panel.height - 3);
        let hint = if let Some(custom) = &self.custom {
            let cursor = custom.text[..custom.cursor].width();
            let offset = cursor.saturating_sub(usize::from(content.width - 1));
            frame.render_widget(
                Line::from("model or provider model"),
                Rect::new(content.x, content.y, content.width, 1),
            );
            frame.render_widget(
                Paragraph::new(custom.text.as_str())
                    .scroll((0, offset.min(u16::MAX as usize) as u16)),
                Rect::new(content.x, content.y + 1, content.width, 1),
            );
            frame.set_cursor_position((content.x + (cursor - offset) as u16, content.y + 1));
            "Enter Apply · Esc Back"
        } else {
            let offset = (self.selected + 1).saturating_sub(usize::from(content.height));
            let rows = self
                .models
                .iter()
                .map(String::as_str)
                .chain(["Enter a model ID…"])
                .enumerate()
                .skip(offset)
                .take(usize::from(content.height))
                .map(|(index, model)| {
                    let marker = if index == self.selected { '›' } else { ' ' };
                    let current = if index == 0 { "  (current)" } else { "" };
                    let style = if index == self.selected {
                        accent.add_modifier(Modifier::REVERSED)
                    } else {
                        Style::default()
                    };
                    Line::styled(format!("{marker} {}{current}", one_line(model)), style)
                })
                .collect::<Vec<_>>();
            frame.render_widget(Paragraph::new(rows), content);
            "↑/↓ Select · Enter Apply · Esc Close"
        };
        frame.render_widget(
            Line::styled(hint, Style::default().add_modifier(Modifier::DIM)),
            Rect::new(content.x, panel.bottom() - 2, content.width, 1),
        );
    }
}

pub(in crate::cli) fn pick_model(models: &[String], color: bool) -> Result<Option<String>> {
    let _mode = TerminalMode::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut picker = ModelPicker::new(models.to_vec());
    let accent = if color {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    loop {
        terminal.draw(|frame| picker.draw(frame, accent))?;
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => match picker.key(key) {
                PickerAction::Continue => {}
                PickerAction::Cancel => return Ok(None),
                PickerAction::Select(model) => return Ok(Some(model)),
            },
            Event::Paste(text) => picker.paste(&text),
            _ => {}
        }
    }
}
