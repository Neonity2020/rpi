//! Interactive terminal frontend. Only the UI thread reads or writes the TTY.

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
    self, DisableBracketedPaste, EnableBracketedPaste, Event as Input, KeyCode, KeyEvent,
    KeyEventKind, KeyModifiers,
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
    let mut state = State {
        cwd: conversation.cwd.display().to_string(),
        model: agent.model().to_owned(),
        mode: agent.approval_mode(),
        color,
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
    pending: Option<PendingApproval>,
    model_picker: Option<(ModelPicker, Sender<String>)>,
    busy: bool,
    cancelling: bool,
    last_interrupt: Option<Instant>,
    menu_index: usize,
    hide_menu: bool,
    draft_width: usize,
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
    fn update(&mut self, event: Event) {
        match event {
            Event::Text(chunk) => self.transcript.text(&chunk),
            Event::AssistantEnd => self.transcript.end_reply(),
            Event::ToolStart { name, arguments } => self.transcript.tool_start(&name, &arguments),
            Event::ToolResult { outcome, elapsed } => self
                .transcript
                .tool_result(&outcome, &format_duration(elapsed)),
            Event::Notice(message) => {
                self.transcript.push(Kind::Notice, &message);
            }
            Event::ModelPicker { models, reply } if !self.cancelling => {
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
                self.pending = Some(PendingApproval {
                    request,
                    arguments,
                    reply,
                    scroll: 0,
                    page_height: 1,
                });
            }
            Event::Transcript(messages) => self.transcript.restore(&messages),
            Event::Finished { model, approval } => {
                self.pending = None;
                self.model_picker = None;
                self.busy = false;
                self.cancelling = false;
                self.model = model;
                self.mode = approval;
                self.transcript.end_reply();
                self.transcript.end_tool();
            }
            Event::Exit => {}
        }
    }

    fn paste(&mut self, text: &str) {
        if let Some((picker, _)) = &mut self.model_picker {
            picker.paste(text);
        } else if self.pending.is_none() {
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

        if control && key.code == KeyCode::Char('d') && self.draft.text.is_empty() {
            return Ok(false);
        }
        let matches = self.matches();
        match key.code {
            KeyCode::Up if !matches.is_empty() => {
                self.menu_index = self.menu_index.saturating_sub(1)
            }
            KeyCode::Down if !matches.is_empty() => {
                self.menu_index = (self.menu_index + 1).min(matches.len() - 1)
            }
            KeyCode::Up | KeyCode::Down => self
                .draft
                .vertical(key.code == KeyCode::Down, self.draft_width.max(2)),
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
            KeyCode::F(2) => self.transcript.toggle_tool(),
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
                cancel.reset();
                submit
                    .send(Job { text, is_command })
                    .map_err(|_| Error::Config("terminal worker disconnected".into()))?;
                self.draft = Draft::default();
                self.busy = true;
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

#[derive(Default)]
struct Draft {
    text: String,
    cursor: usize,
}

impl Draft {
    fn new(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
        }
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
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

    fn vertical(&mut self, down: bool, width: usize) {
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
            return;
        };
        let column = self.text[rows[current].start..self.cursor].width();
        let mut actual = 0;
        self.cursor = row.start;
        for grapheme in self.text[row.clone()].graphemes(true) {
            actual += grapheme.width();
            if actual > column {
                break;
            }
            self.cursor += grapheme.len();
        }
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char(ch)
                if !ch.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let mut encoded = [0; 4];
                self.insert(ch.encode_utf8(&mut encoded));
            }
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => {
                self.cursor = self.text[..self.cursor]
                    .rfind('\n')
                    .map_or(0, |index| index + 1)
            }
            KeyCode::End => {
                self.cursor = self.text[self.cursor..]
                    .find('\n')
                    .map_or(self.text.len(), |index| self.cursor + index)
            }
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
        true
    }
}
