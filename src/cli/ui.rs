//! Terminal presentation.
//!
//! The agent loop never formats anything itself: it emits events to a [`Ui`]
//! implementation. `StreamUi` renders for humans, `PlainUi` is for scripts, and
//! tests use a recording implementation.

use std::io::{IsTerminal, Write};
use std::time::Duration;

use serde_json::Value;

use crate::approval::{ApprovalDecision, ApprovalRequest};
use crate::tools::ToolOutcome;

pub(super) const MODEL_USAGE: &str =
    "usage: /model [<model> | <provider> <model>] (openai, anthropic, mimo, deepseek)";

/// What the agent reports while working.
pub trait Ui {
    /// A turn or explicit compaction is starting after cancellation was reset.
    fn on_turn_start(&mut self) {}

    /// Incremental assistant text.
    fn on_text(&mut self, _chunk: &str) {}

    /// Incremental reasoning text (already delimited by the caller).
    fn on_thinking(&mut self, _chunk: &str) {}

    /// The current assistant message finished streaming.
    fn on_assistant_end(&mut self) {}

    /// A tool call is about to run.
    fn on_tool_start(&mut self, _name: &str, _input: &Value) {}

    /// A tool call finished.
    fn on_tool_result(&mut self, _name: &str, _outcome: &ToolOutcome, _elapsed: Duration) {}

    /// Informational line (commands, warnings, summaries).
    fn on_notice(&mut self, _message: &str) {}

    /// Choose a model for this session. The first item is the current model.
    fn pick_model(&mut self, models: &[String]) -> Option<String> {
        show_model_usage(self, models);
        None
    }

    /// Prompt the user to approve a mutating tool call when `approval = ask`.
    fn confirm_tool(&mut self, _request: &ApprovalRequest) -> ApprovalDecision {
        ApprovalDecision::Deny(Some("interactive confirmation unavailable".to_string()))
    }
}

fn show_model_usage(ui: &mut (impl Ui + ?Sized), models: &[String]) {
    if let Some((provider, model)) = models.first().and_then(|item| item.split_once(' ')) {
        ui.on_notice(&format!("model: {model} via {provider}"));
    }
    ui.on_notice(MODEL_USAGE);
}

/// ANSI styling that degrades to plain text when colours are unwanted.
#[derive(Clone, Copy, Debug)]
pub struct Style {
    pub color: bool,
}

impl Style {
    /// Enable colour only for an interactive terminal that did not opt out.
    pub fn detect(no_color: bool) -> Self {
        let interactive = std::io::stdout().is_terminal() || std::io::stderr().is_terminal();
        Style {
            color: !no_color && interactive && std::env::var_os("NO_COLOR").is_none(),
        }
    }

    pub fn plain() -> Self {
        Style { color: false }
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint("2", text)
    }

    pub fn bold(&self, text: &str) -> String {
        self.paint("1", text)
    }

    pub fn cyan(&self, text: &str) -> String {
        self.paint("36", text)
    }

    pub fn green(&self, text: &str) -> String {
        self.paint("32", text)
    }

    pub fn red(&self, text: &str) -> String {
        self.paint("31", text)
    }

    pub fn yellow(&self, text: &str) -> String {
        self.paint("33", text)
    }

    pub fn magenta(&self, text: &str) -> String {
        self.paint("35", text)
    }
}

/// Interactive renderer: streams tokens in place, then prints tool activity.
pub struct StreamUi {
    style: Style,
    line_open: bool,
    in_thinking: bool,
}

impl StreamUi {
    pub fn new(style: Style) -> Self {
        StreamUi {
            style,
            line_open: false,
            in_thinking: false,
        }
    }

    /// Styling used for banners and command output.
    pub fn style(&self) -> Style {
        self.style
    }

    fn ensure_newline(&mut self) {
        if self.line_open {
            println!();
            self.line_open = false;
        }
    }

    fn end_thinking(&mut self) {
        if self.in_thinking {
            println!();
            self.in_thinking = false;
            self.line_open = false;
        }
    }
}

impl Ui for StreamUi {
    fn pick_model(&mut self, models: &[String]) -> Option<String> {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            show_model_usage(self, models);
            return None;
        }
        match crate::cli::tui::pick_model(models, self.style.color) {
            Ok(selected) => selected,
            Err(error) => {
                self.on_notice(&format!("model picker unavailable: {error}"));
                show_model_usage(self, models);
                None
            }
        }
    }

    fn on_text(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.end_thinking();
        print!("{chunk}");
        let _ = std::io::stdout().flush();
        self.line_open = !chunk.ends_with('\n');
    }

    fn on_thinking(&mut self, chunk: &str) {
        if !self.in_thinking {
            self.ensure_newline();
            let label = self.style.dim("thinking: ");
            print!("{label}");
            self.in_thinking = true;
        }
        let painted = self.style.dim(chunk);
        print!("{painted}");
        let _ = std::io::stdout().flush();
    }

    fn on_assistant_end(&mut self) {
        self.end_thinking();
        self.ensure_newline();
    }

    fn on_tool_start(&mut self, name: &str, input: &Value) {
        self.end_thinking();
        self.ensure_newline();
        let line = format!("⏺ {name} {}", preview_args(input));
        println!("{}", self.style.cyan(&line));
        let _ = std::io::stdout().flush();
    }

    fn on_tool_result(&mut self, name: &str, outcome: &ToolOutcome, elapsed: Duration) {
        let summary = outcome.summary(120);
        let marker = if outcome.is_error { "✗" } else { "⎿" };
        let timing = format_duration(elapsed);
        let text = format!("  {marker} {name}: {summary} ({timing})");
        let painted = if outcome.is_error {
            self.style.red(&text)
        } else {
            self.style.dim(&text)
        };
        println!("{painted}");
        if !outcome.is_error
            && let Some(diff) = &outcome.diff
        {
            print!("{}", render_diff_lines(diff, self.style));
        }
        let _ = std::io::stdout().flush();
    }

    fn on_notice(&mut self, message: &str) {
        self.end_thinking();
        self.ensure_newline();
        for line in message.lines() {
            println!("{}", self.style.dim(line));
        }
    }

    fn confirm_tool(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
        self.end_thinking();
        self.ensure_newline();
        println!(
            "{}",
            self.style
                .cyan(&format!("? approve {} {}", request.tool, request.summary))
        );
        if let Some(diff) = &request.diff {
            print!("{}", render_diff_lines(diff, self.style));
        }
        for warning in &request.warnings {
            println!("{}", self.style.red(&format!("  ! {warning}")));
        }
        let prompt = if request.high_risk {
            "  allow? [y]es / [n]o (high-risk requires explicit confirmation): "
        } else {
            "  allow? [y]es / [n]o / [a]lways: "
        };
        let styled_prompt = self.style.yellow(prompt);
        if std::io::stdin().is_terminal()
            && let Ok(mut editor) = rustyline::DefaultEditor::new()
        {
            return match editor.readline(&styled_prompt) {
                Ok(line) => parse_approval_input(&line, request.high_risk),
                Err(rustyline::error::ReadlineError::Interrupted) => {
                    println!();
                    ApprovalDecision::Cancel
                }
                Err(_) => {
                    println!();
                    ApprovalDecision::Deny(None)
                }
            };
        }
        print!("{styled_prompt}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return ApprovalDecision::Deny(None);
        }
        parse_approval_input(&line, request.high_risk)
    }
}

fn render_diff_lines(diff: &str, style: Style) -> String {
    let mut out = String::new();
    for line in diff.lines() {
        let indented = format!("    {line}");
        let painted = if line.starts_with('+') && !line.starts_with("+++") {
            style.green(&indented)
        } else if line.starts_with('-') && !line.starts_with("---") {
            style.red(&indented)
        } else if line.starts_with("@@") {
            style.cyan(&indented)
        } else {
            style.dim(&indented)
        };
        out.push_str(&painted);
        out.push('\n');
    }
    out
}

fn parse_approval_input(raw: &str, high_risk: bool) -> ApprovalDecision {
    match raw.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalDecision::AllowOnce,
        "a" | "always" if !high_risk => ApprovalDecision::AllowToolForSession,
        _ => ApprovalDecision::Deny(None),
    }
}

/// Non-interactive renderer: assistant text on stdout, activity on stderr.
pub struct PlainUi {
    style: Style,
    line_open: bool,
}

impl PlainUi {
    pub fn new(style: Style) -> Self {
        PlainUi {
            style,
            line_open: false,
        }
    }
}

impl Ui for PlainUi {
    fn on_text(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        print!("{chunk}");
        let _ = std::io::stdout().flush();
        self.line_open = !chunk.ends_with('\n');
    }

    fn on_assistant_end(&mut self) {
        if self.line_open {
            println!();
            self.line_open = false;
        }
    }

    fn on_tool_start(&mut self, name: &str, input: &Value) {
        eprintln!(
            "{}",
            self.style
                .dim(&format!("[tool] {name} {}", preview_args(input)))
        );
    }

    fn on_tool_result(&mut self, name: &str, outcome: &ToolOutcome, elapsed: Duration) {
        let status = if outcome.is_error { "error" } else { "ok" };
        eprintln!(
            "{}",
            self.style.dim(&format!(
                "[{status}] {name}: {} ({})",
                outcome.summary(160),
                format_duration(elapsed)
            ))
        );
    }

    fn on_notice(&mut self, message: &str) {
        eprintln!("{}", self.style.dim(message));
    }
}

/// One-line argument preview for tool call headers.
pub fn preview_args(input: &Value) -> String {
    let compact = match input {
        Value::Object(map) if map.is_empty() => return String::new(),
        other => other.to_string(),
    };
    let mut preview: String = compact.chars().take(140).collect();
    if compact.chars().count() > 140 {
        preview.push('…');
    }
    preview
}

/// Human-friendly duration: `0.4s`, `12ms`.
pub fn format_duration(elapsed: Duration) -> String {
    let millis = elapsed.as_millis();
    if millis < 1000 {
        format!("{millis}ms")
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preview_skips_empty_objects() {
        assert_eq!(preview_args(&json!({})), "");
        assert_eq!(preview_args(&json!({"path": "a"})), "{\"path\":\"a\"}");
    }

    #[test]
    fn preview_is_bounded() {
        let long = json!({"command": "x".repeat(500)});
        assert!(preview_args(&long).chars().count() <= 141);
    }

    #[test]
    fn plain_style_never_emits_escapes() {
        let style = Style::plain();
        assert_eq!(style.red("boom"), "boom");
        assert_eq!(style.dim("hint"), "hint");
    }

    #[test]
    fn durations_switch_unit_at_one_second() {
        assert_eq!(format_duration(Duration::from_millis(12)), "12ms");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.5s");
    }

    #[test]
    fn summary_reports_extra_lines() {
        let outcome = ToolOutcome::ok("first\nsecond\nthird");
        assert!(outcome.summary(50).contains("+2 lines"));
    }

    #[test]
    fn plain_ui_tracks_open_lines_across_turns() {
        let mut ui = PlainUi::new(Style::plain());
        assert!(!ui.line_open);

        // Tool-only turn with no text must leave no dangling open line.
        ui.on_assistant_end();
        assert!(!ui.line_open);

        ui.on_text("");
        assert!(!ui.line_open);

        ui.on_text("hi");
        assert!(ui.line_open);

        ui.on_assistant_end();
        assert!(!ui.line_open);

        ui.on_text("hi\n");
        assert!(!ui.line_open);
    }

    #[test]
    fn approval_input_respects_high_risk_guard() {
        assert_eq!(
            parse_approval_input("y\n", false),
            ApprovalDecision::AllowOnce
        );
        assert_eq!(
            parse_approval_input("always\n", false),
            ApprovalDecision::AllowToolForSession
        );
        assert_eq!(
            parse_approval_input("always\n", true),
            ApprovalDecision::Deny(None)
        );
        assert_eq!(
            parse_approval_input("n\n", false),
            ApprovalDecision::Deny(None)
        );
    }

    #[test]
    fn render_diff_lines_indents_plain_diff() {
        let rendered = render_diff_lines("--- a/x\n+++ b/x\n-old\n+new\n", Style::plain());
        assert!(rendered.contains("    -old\n"));
        assert!(rendered.contains("    +new\n"));
    }
}
