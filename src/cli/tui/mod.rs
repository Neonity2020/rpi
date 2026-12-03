//! Interactive terminal frontend. Only the UI thread reads or writes the TTY.

mod markdown;
mod model_picker;
mod transcript;
mod view;
mod worker;

use std::io::{Stdout, stdout};
use std::sync::mpsc::{Sender, TryRecvError, channel};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::{Terminal, backend::CrosstermBackend};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::agent::Agent;
use crate::approval::{ApprovalDecision, ApprovalMode, ApprovalRequest};
use crate::cli::conversation::Conversation;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::ui::format_duration;

pub(super) use model_picker::pick_model;
use model_picker::{ModelPicker, PickerAction};
use transcript::{Kind, Transcript, clean};
use worker::{Cancellation, Event, Job};

const COMMANDS: &[(&str, &str)] = &[
    ("/help", "List commands"),
    ("/model", "Choose a model"),
    ("/approval", "Show or change approval mode"),
    ("/undo", "Roll back a file change"),
    ("/tools", "List enabled tools"),
    ("/session", "Show this session"),
    ("/sessions", "List saved sessions"),
    ("/resume", "Open a saved session"),
    ("/usage", "Show token usage"),
    ("/context", "Show context budget"),
    ("/compact", "Compact conversation history"),
    ("/conventions", "Show project conventions"),
    ("/system", "Show system instructions"),
    ("/config", "Show effective configuration"),
    ("/clear", "Start a fresh conversation"),
    ("/exit", "Return to the shell"),
];

pub(super) fn run(
    agent: Agent,
    conversation: Conversation,
    config: Config,
    color: bool,
) -> Result<()> {
    let tty = TerminalMode::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout()))?;
    let initial_stats = agent.context_stats();
    let mut state = State {
        cwd: display_cwd(&conversation.cwd),
        model: agent.model().to_owned(),
        mode: agent.approval_mode(),
        color,
        total_tokens: agent.usage().total(),
        context_pct: initial_stats.utilization_pct(),
        history: History::load(),
        ..State::default()
    };
    state.transcript.restore(agent.messages());
    let cancel = Cancellation::new(&agent);
    let worker_cancel = cancel.clone();
    let (submit, jobs) = channel();
    let (events, receive) = channel();
    let worker = thread::Builder::new()
        .name("rpi-tui-agent".into())
        .spawn(move || {
            worker::run(agent, conversation, config, jobs, events, worker_cancel);
        })?;
    let result = (|| -> Result<()> {
        let mut redraw = true;
        let mut last_tick = Instant::now();
        loop {
            for _ in 0..512 {
                match receive.try_recv() {
                    Ok(Event::Exit) => return Ok(()),
                    Ok(update) => {
                        state.update(update);
                        redraw = true;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        return Err(Error::Config("terminal worker disconnected".into()));
                    }
                }
            }
            if state.busy && last_tick.elapsed() >= Duration::from_millis(120) {
                state.tick = state.tick.wrapping_add(1);
                last_tick = Instant::now();
                redraw = true;
            }
            if redraw {
                terminal.draw(|frame| view::draw(frame, &mut state))?;
                redraw = false;
            }
            if event::poll(Duration::from_millis(25))? {
                redraw = true;
                match event::read()? {
                    Input::Key(key) if key.kind != KeyEventKind::Release => {
                        if !state.key(key, &submit, &cancel)? {
                            return Ok(());
                        }
                    }
                    Input::Paste(text) => state.paste(&text),
                    Input::Mouse(mouse) => redraw = state.mouse_scroll(mouse.kind),
                    _ => {}
                }
            }
        }
    })();
    cancel.cancel();
    drop(state);
    drop(submit);
    drop(receive);
    drop(terminal);
    drop(tty);
    let joined = worker
        .join()
        .map_err(|_| Error::Config("terminal worker panicked".into()));
    result.and(joined)
}

struct TerminalMode {
    output: Stdout,
}

impl TerminalMode {
    fn enter() -> std::io::Result<Self> {
        enable_raw_mode()?;
        let mut mode = Self { output: stdout() };
        execute!(
            mode.output,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture,
            Hide
        )?;
        Ok(mode)
    }
}

impl Drop for TerminalMode {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.output,
            DisableMouseCapture,
            DisableBracketedPaste,
            LeaveAlternateScreen,
            Show
        );
    }
}

#[derive(Default)]
struct State {
    transcript: Transcript,
    draft: Draft,
    history: History,
    pending: Option<PendingApproval>,
    model_picker: Option<(ModelPicker, Sender<String>)>,
    shortcuts_scroll: Option<usize>,
    busy: bool,
    cancelling: bool,
    turn_started: Option<Instant>,
    tick: usize,
    total_tokens: u64,
    context_pct: f64,
    last_interrupt: Option<Instant>,
    menu_index: usize,
    hide_menu: bool,
    draft_width: usize,
    draft_top: usize,
    cwd: String,
    model: String,
    mode: ApprovalMode,
    color: bool,
}

struct PendingApproval {
    request: ApprovalRequest,
    arguments: String,
    reply: Sender<ApprovalDecision>,
    scroll: usize,
    page_height: usize,
}

impl State {
    fn mouse_scroll(&mut self, kind: MouseEventKind) -> bool {
        if self.pending.is_some() || self.model_picker.is_some() || self.shortcuts_scroll.is_some()
        {
            return false;
        }
        let down = match kind {
            MouseEventKind::ScrollUp => false,
            MouseEventKind::ScrollDown => true,
            _ => return false,
        };
        self.transcript.scroll(down, 3);
        true
    }

    fn update(&mut self, event: Event) {
        match event {
            Event::Text(chunk) => self.transcript.text(&chunk),
            Event::Thinking(chunk) => self.transcript.thinking(&chunk),
            Event::AssistantEnd => self.transcript.end_reply(),
            Event::ToolStart { name, input } => self.transcript.tool_start(&name, &input),
            Event::ToolResult { outcome, elapsed } => self
                .transcript
                .tool_result(&outcome, &format_duration(elapsed)),
            Event::Notice(message) => {
                self.transcript.push(Kind::Notice, &message);
            }
            Event::ModelPicker { models, reply } if !self.cancelling => {
                self.shortcuts_scroll = None;
                self.model_picker = Some((ModelPicker::new(models), reply));
            }
            Event::ModelPicker { .. } => {}
            Event::Approval { request, reply, .. } if self.cancelling => {
                let _ = reply.send(ApprovalDecision::Cancel);
                self.transcript.push(
                    Kind::Notice,
                    &format!("Cancelled approval for {}", request.tool),
                );
            }
            Event::Approval {
                request,
                arguments,
                reply,
            } => {
                self.shortcuts_scroll = None;
                self.pending = Some(PendingApproval {
                    request,
                    arguments,
                    reply,
                    scroll: 0,
                    page_height: 1,
                });
            }
            Event::Transcript(messages) => self.transcript.restore(&messages),
            Event::Finished {
                model,
                approval,
                total_tokens,
                context_pct,
            } => {
                self.pending = None;
                self.model_picker = None;
                self.busy = false;
                self.cancelling = false;
                self.turn_started = None;
                self.model = model;
                self.mode = approval;
                self.total_tokens = total_tokens;
                self.context_pct = context_pct;
                self.transcript.end_reply();
                self.transcript.end_tool();
            }
            Event::Exit => {}
        }
    }

    fn paste(&mut self, text: &str) {
        if let Some((picker, _)) = &mut self.model_picker {
            picker.paste(text);
        } else if self.pending.is_none() && self.shortcuts_scroll.is_none() {
            self.draft.insert(&clean(text));
            self.menu_index = 0;
            self.hide_menu = false;
        }
    }

    fn matches(&self) -> Vec<(&'static str, &'static str)> {
        if self.hide_menu
            || !self.draft.text.starts_with('/')
            || self.draft.text.contains(char::is_whitespace)
        {
            return Vec::new();
        }
        COMMANDS
            .iter()
            .copied()
            .filter(|(name, _)| name.starts_with(&self.draft.text))
            .collect()
    }

    fn key(&mut self, key: KeyEvent, submit: &Sender<Job>, cancel: &Cancellation) -> Result<bool> {
        if let Some((picker, reply)) = &mut self.model_picker {
            match picker.key(key) {
                PickerAction::Continue => {}
                PickerAction::Cancel => self.model_picker = None,
                PickerAction::Select(model) => {
                    let _ = reply.send(model);
                    self.model_picker = None;
                }
            }
            return Ok(true);
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            if self.shortcuts_scroll.take().is_some() && !self.busy {
                return Ok(true);
            }
            if self.busy {
                self.cancelling = true;
                cancel.cancel();
                if let Some(pending) = self.pending.take() {
                    let _ = pending.reply.send(ApprovalDecision::Cancel);
                }
            } else if !self.draft.text.is_empty() {
                self.draft = Draft::default();
                self.last_interrupt = None;
            } else {
                let now = Instant::now();
                if self
                    .last_interrupt
                    .is_some_and(|previous| now.duration_since(previous) < Duration::from_secs(2))
                {
                    return Ok(false);
                }
                self.last_interrupt = Some(now);
                self.transcript
                    .push(Kind::Notice, "Press Ctrl+C again to exit");
            }
            return Ok(true);
        }
        self.last_interrupt = None;

        if let Some(pending) = &mut self.pending {
            let response = match key.code {
                KeyCode::Char('y') if key.modifiers.is_empty() => ApprovalDecision::AllowOnce,
                KeyCode::Char('a') if key.modifiers.is_empty() && !pending.request.high_risk => {
                    ApprovalDecision::AllowToolForSession
                }
                KeyCode::Char('n') if key.modifiers.is_empty() => ApprovalDecision::Deny(None),
                KeyCode::Esc => {
                    self.cancelling = true;
                    cancel.cancel();
                    ApprovalDecision::Cancel
                }
                KeyCode::PageUp | KeyCode::Up => {
                    let step = if key.code == KeyCode::Up {
                        1
                    } else {
                        pending.page_height
                    };
                    pending.scroll = pending.scroll.saturating_sub(step);
                    return Ok(true);
                }
                KeyCode::PageDown | KeyCode::Down => {
                    let step = if key.code == KeyCode::Down {
                        1
                    } else {
                        pending.page_height
                    };
                    pending.scroll = pending.scroll.saturating_add(step);
                    return Ok(true);
                }
                _ => return Ok(true),
            };
            let _ = pending.reply.send(response);
            self.pending = None;
            return Ok(true);
        }

        if let Some(scroll) = &mut self.shortcuts_scroll {
            match key.code {
                KeyCode::Esc | KeyCode::F(1) => self.shortcuts_scroll = None,
                KeyCode::Up | KeyCode::PageUp => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::PageDown => *scroll = scroll.saturating_add(1),
                _ => {}
            }
            return Ok(true);
        }
        if self.busy && key.code == KeyCode::Esc {
            self.cancelling = true;
            cancel.cancel();
            return Ok(true);
        }
        if control && key.code == KeyCode::Char('d') && self.draft.text.is_empty() {
            return Ok(false);
        }
        let matches = self.matches();
        match key.code {
            KeyCode::Up | KeyCode::Down if key.modifiers == KeyModifiers::ALT => {
                self.draft
                    .vertical(key.code == KeyCode::Down, self.draft_width.max(2));
            }
            KeyCode::Up if !matches.is_empty() => {
                self.menu_index = self.menu_index.saturating_sub(1)
            }
            KeyCode::Down if !matches.is_empty() => {
                self.menu_index = (self.menu_index + 1).min(matches.len() - 1)
            }
            KeyCode::Up | KeyCode::Down => {
                let replacement = if key.code == KeyCode::Down {
                    self.history.next()
                } else {
                    self.history.previous(&self.draft.text)
                };
                if let Some(entry) = replacement {
                    self.draft = Draft::new(entry);
                    self.menu_index = 0;
                    self.hide_menu = true;
                }
            }
            KeyCode::Tab if !matches.is_empty() => {
                self.draft = Draft::new(format!(
                    "{} ",
                    matches[self.menu_index.min(matches.len() - 1)].0
                ));
            }
            KeyCode::Esc => self.hide_menu = true,
            KeyCode::PageUp => self.transcript.page(false),
            KeyCode::PageDown => self.transcript.page(true),
            KeyCode::End if control => self.transcript.follow(),
            KeyCode::F(1) => self.shortcuts_scroll = Some(0),
            KeyCode::Char('t') if control => self.transcript.toggle_tools(),
            KeyCode::F(2) => self.transcript.toggle_tools(),
            KeyCode::Enter
                if control
                    || key
                        .modifiers
                        .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.draft.insert("\n")
            }
            KeyCode::Enter if !self.busy => {
                let text = self.draft.text.trim();
                if text.is_empty() {
                    return Ok(true);
                }
                let is_command = text.starts_with('/') && !text.contains('\n');
                let text = if is_command && !matches.is_empty() {
                    matches[self.menu_index.min(matches.len() - 1)].0.to_owned()
                } else {
                    text.to_owned()
                };
                if !is_command {
                    self.transcript.push(Kind::User, &text);
                    self.transcript.follow();
                }
                self.history.push(&text);
                cancel.reset();
                submit
                    .send(Job { text, is_command })
                    .map_err(|_| Error::Config("terminal worker disconnected".into()))?;
                self.draft = Draft::default();
                self.busy = true;
                self.turn_started = Some(Instant::now());
                self.menu_index = 0;
                self.hide_menu = false;
            }
            _ => {
                if self.draft.key(key) {
                    self.menu_index = 0;
                    self.hide_menu = false;
                }
            }
        }
        Ok(true)
    }
}

fn display_cwd(cwd: &std::path::Path) -> String {
    if let Some(home) = crate::config::home_dir()
        && let Ok(relative) = cwd.strip_prefix(home)
    {
        return std::path::Path::new("~")
            .join(relative)
            .display()
            .to_string();
    }
    cwd.display().to_string()
}

#[derive(Default)]
struct Draft {
    text: String,
    cursor: usize,
    preferred_column: Option<usize>,
}

impl Draft {
    fn new(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
            preferred_column: None,
        }
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.preferred_column = None;
    }

    fn next(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |part| self.cursor + part.len())
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn vertical(&mut self, down: bool, width: usize) -> bool {
        let rows = transcript::line_ranges(&self.text, width);
        let current = rows
            .iter()
            .rposition(|row| row.start <= self.cursor)
            .unwrap_or(0);
        let target = if down {
            current.checked_add(1)
        } else {
            current.checked_sub(1)
        };
        let Some(row) = target.and_then(|index| rows.get(index)) else {
            return false;
        };
        let column = *self
            .preferred_column
            .get_or_insert_with(|| self.text[rows[current].start..self.cursor].width());
        // At a soft wrap, the end offset belongs to the start of the next row.
        let soft_wrap = self
            .text
            .as_bytes()
            .get(row.end)
            .is_some_and(|&b| b != b'\n');
        let mut actual = 0;
        self.cursor = row.start;
        for grapheme in self.text[row.clone()].graphemes(true) {
            actual += grapheme.width();
            let next = self.cursor + grapheme.len();
            if actual > column || (soft_wrap && next == row.end) {
                break;
            }
            self.cursor = next;
        }
        true
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |index| self.cursor + index)
    }

    fn prev_word(&self) -> usize {
        let bytes = &self.text.as_bytes()[..self.cursor];
        let mut index = self.cursor;
        while index > 0 && bytes[index - 1].is_ascii_whitespace() {
            index -= 1;
        }
        while index > 0 && !bytes[index - 1].is_ascii_whitespace() {
            index -= 1;
        }
        while index > 0 && !self.text.is_char_boundary(index) {
            index -= 1;
        }
        index
    }

    fn next_word(&self) -> usize {
        let bytes = self.text.as_bytes();
        let len = bytes.len();
        let mut index = self.cursor;
        while index < len && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        while index < len && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        while index < len && !self.text.is_char_boundary(index) {
            index += 1;
        }
        index
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('a') if control && !alt => self.cursor = self.line_start(),
            KeyCode::Char('e') if control && !alt => self.cursor = self.line_end(),
            KeyCode::Char('u') if control && !alt => {
                let start = self.line_start();
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Char('k') if control && !alt => {
                let end = self.line_end();
                self.text.drain(self.cursor..end);
            }
            KeyCode::Char('w') if control && !alt => {
                let start = self.prev_word();
                self.text.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Char('b') if alt && !control => self.cursor = self.prev_word(),
            KeyCode::Char('f') if alt && !control => self.cursor = self.next_word(),
            KeyCode::Left if alt => self.cursor = self.prev_word(),
            KeyCode::Right if alt => self.cursor = self.next_word(),
            KeyCode::Char(ch) if !ch.is_control() && !control && !alt => {
                let mut encoded = [0; 4];
                self.insert(ch.encode_utf8(&mut encoded));
            }
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Backspace => {
                let previous = self.previous();
                self.text.drain(previous..self.cursor);
                self.cursor = previous;
            }
            KeyCode::Delete => {
                self.text.drain(self.cursor..self.next());
            }
            _ => return false,
        }
        self.preferred_column = None;
        true
    }
}

const MAX_HISTORY_ENTRIES: usize = 500;

#[derive(Default)]
struct History {
    entries: Vec<String>,
    cursor: Option<usize>,
    saved_draft: String,
    path: Option<std::path::PathBuf>,
}

impl History {
    fn load() -> Self {
        let path = crate::config::home_dir().map(|home| home.join(".rpi").join("history.txt"));
        let mut entries = Vec::new();
        if let Some(path) = &path
            && let Ok(content) = std::fs::read_to_string(path)
        {
            for line in content.lines() {
                if line.starts_with("#V2") {
                    continue;
                }
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    entries.push(trimmed.replace("\\n", "\n"));
                }
            }
            if entries.len() > MAX_HISTORY_ENTRIES {
                let keep_from = entries.len() - MAX_HISTORY_ENTRIES;
                entries.drain(..keep_from);
            }
        }
        Self {
            entries,
            cursor: None,
            saved_draft: String::new(),
            path,
        }
    }

    fn push(&mut self, text: &str) {
        self.cursor = None;
        self.saved_draft.clear();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.entries.last().map(String::as_str) != Some(trimmed) {
            self.entries.push(trimmed.to_owned());
            if self.entries.len() > MAX_HISTORY_ENTRIES {
                self.entries.remove(0);
            }
            if let Some(path) = &self.path {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    use std::io::Write;
                    let encoded = trimmed.replace('\n', "\\n");
                    let _ = writeln!(file, "{encoded}");
                }
            }
        }
    }

    fn previous(&mut self, current_draft: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let next_index = match self.cursor {
            None => {
                self.saved_draft = current_draft.to_owned();
                self.entries.len() - 1
            }
            Some(0) => return None,
            Some(index) => index - 1,
        };
        self.cursor = Some(next_index);
        self.entries.get(next_index).cloned()
    }

    fn next(&mut self) -> Option<String> {
        let index = self.cursor?;
        if index + 1 < self.entries.len() {
            let next_index = index + 1;
            self.cursor = Some(next_index);
            self.entries.get(next_index).cloned()
        } else {
            self.cursor = None;
            Some(std::mem::take(&mut self.saved_draft))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_movement_visits_short_soft_wrapped_rows() {
        let mut draft = Draft::new("abcd\nabc你好".into());
        draft.cursor = 4;
        assert!(draft.vertical(true, 4));
        assert_eq!(draft.cursor, "abcd\nab".len());
        assert!(draft.vertical(true, 4));
        assert_eq!(draft.cursor, draft.text.len());
        assert!(draft.vertical(false, 4));
        assert_eq!(draft.cursor, "abcd\nab".len());
        assert!(draft.vertical(false, 4));
        assert_eq!(draft.cursor, 4);
    }

    #[test]
    fn vertical_movement_keeps_column_through_short_lines_until_editing() {
        let mut draft = Draft::new("你好呀\nx\nabcdef".into());
        assert!(draft.vertical(false, 12));
        assert_eq!(draft.cursor, "你好呀\nx".len());
        assert!(draft.vertical(false, 12));
        assert_eq!(draft.cursor, "你好呀".len());
        assert!(draft.vertical(true, 12));
        assert!(draft.key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)));
        assert!(draft.vertical(true, 12));
        assert_eq!(draft.cursor, "你好呀\nx\n".len());
    }

    #[test]
    fn draft_readline_shortcuts_edit_words_and_lines() {
        let mut draft = Draft::new("hello world rust".into());
        assert!(draft.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)));
        assert_eq!(draft.text, "hello world ");

        assert!(draft.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)));
        assert_eq!(draft.cursor, 0);

        assert!(draft.key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT)));
        assert_eq!(draft.cursor, 5);

        assert!(draft.key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)));
        assert_eq!(draft.text, "hello");

        assert!(draft.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert_eq!(draft.text, "");
    }

    #[test]
    fn history_navigates_and_restores_unsent_draft() {
        let mut history = History::default();
        history.push("first prompt");
        history.push("second prompt");

        assert_eq!(history.previous("wip"), Some("second prompt".into()));
        assert_eq!(
            history.previous("second prompt"),
            Some("first prompt".into())
        );
        assert_eq!(history.previous("first prompt"), None);
        assert_eq!(history.next(), Some("second prompt".into()));
        assert_eq!(history.next(), Some("wip".into()));
        assert_eq!(history.next(), None);
    }
}
