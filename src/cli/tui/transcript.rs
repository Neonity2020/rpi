use std::collections::HashMap;
use std::ops::Range;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::markdown::{MarkdownStreamCollector, MarkdownStyles, render_markdown};
use crate::model::{ContentBlock, Message, Role};
use crate::tools::ToolOutcome;
use crate::ui::preview_args;

const COLLAPSED_PREVIEW_LINES: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    User,
    Thinking,
    Reply,
    Tool,
    Notice,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolStatus {
    Running,
    Done,
    Failed,
    Interrupted,
}

struct ToolEntry {
    name: String,
    target: String,
    status: ToolStatus,
    timing: Option<String>,
    output: Option<String>,
    diff: Option<String>,
}

impl ToolEntry {
    fn from_call(name: &str, input: &Value) -> Self {
        Self {
            name: name.to_owned(),
            target: format_tool_target(name, input),
            status: ToolStatus::Running,
            timing: None,
            output: None,
            diff: None,
        }
    }

    fn verb(&self) -> &'static str {
        match (self.name.as_str(), self.status == ToolStatus::Running) {
            ("bash", true) => "Running",
            ("bash", false) => "Ran",
            ("read", true) => "Reading",
            ("read", false) => "Read",
            ("write", true) => "Writing",
            ("write", false) => "Wrote",
            ("edit", true) => "Editing",
            ("edit", false) => "Edited",
            ("ls", true) => "Listing",
            ("ls", false) => "Listed",
            ("grep", true) => "Searching",
            ("grep", false) => "Searched",
            ("find", true) => "Finding",
            ("find", false) => "Found",
            (_, true) => "Running",
            (_, false) => "Ran",
        }
    }
}

struct Entry {
    kind: Kind,
    text: String,
    tool: Option<ToolEntry>,
    stream: Option<MarkdownStreamCollector>,
    lines: Vec<Line<'static>>,
}

impl Entry {
    fn refresh(&mut self, width: usize, color: bool, tools_expanded: bool) {
        if !self.lines.is_empty() {
            return;
        }
        match self.kind {
            Kind::Reply => {
                let styles = MarkdownStyles::new(color);
                let label_style = Style::default().add_modifier(Modifier::BOLD | Modifier::DIM);
                self.lines.push(Line::styled("rpi", label_style));
                if let Some(stream) = &mut self.stream {
                    self.lines.extend(stream.render(width, styles));
                } else {
                    self.lines
                        .extend(render_markdown(&self.text, width, styles));
                }
            }
            Kind::Tool => {
                if let Some(tool) = &self.tool {
                    self.lines = render_tool(tool, tools_expanded, width, color);
                }
            }
            kind => {
                let style = entry_style(kind, color);
                self.lines = wrapped(&self.text, width)
                    .into_iter()
                    .map(|line| Line::styled(line, style))
                    .collect();
            }
        }
        self.lines.push(Line::default());
    }
}

fn entry_style(kind: Kind, color: bool) -> Style {
    match kind {
        Kind::User if color => Style::default().fg(Color::Cyan),
        Kind::Thinking => Style::default().add_modifier(Modifier::DIM | Modifier::ITALIC),
        Kind::Tool if color => Style::default().fg(Color::LightYellow),
        _ => Style::default(),
    }
}

#[derive(Default)]
pub(super) struct Transcript {
    entries: Vec<Entry>,
    thinking: Option<usize>,
    reply: Option<usize>,
    tool: Option<usize>,
    tools_expanded: bool,
    width: usize,
    color: Option<bool>,
    anchor: Option<usize>,
    pending_anchor_entry: Option<usize>,
    top: usize,
    height: usize,
    bottom: usize,
}

impl Transcript {
    pub fn restore(&mut self, messages: &[Message]) {
        *self = Self::default();
        let mut tools = HashMap::new();
        for message in messages {
            let text = message.text();
            if !text.is_empty() {
                let kind = if message.role == Role::User {
                    Kind::User
                } else {
                    Kind::Reply
                };
                self.push(kind, &text);
            }
            for block in &message.blocks {
                match block {
                    ContentBlock::ToolUse { id, name, input } => {
                        let index = self.push_tool(name, input);
                        tools.insert(id, index);
                    }
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => {
                        let outcome = ToolOutcome {
                            content: content.clone(),
                            is_error: *is_error,
                            diff: None,
                        };
                        if let Some(index) = tools.remove(tool_use_id) {
                            self.set_result(index, &outcome, None);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn push(&mut self, kind: Kind, text: &str) -> usize {
        let prefix = match kind {
            Kind::User => "You  ",
            Kind::Thinking => "Thinking  ",
            Kind::Reply => "",
            Kind::Tool => "Tool  ",
            Kind::Notice => "",
        };
        let index = self.entries.len();
        self.entries.push(Entry {
            kind,
            text: format!("{prefix}{}", clean(text)),
            tool: None,
            stream: None,
            lines: Vec::new(),
        });
        index
    }

    fn push_tool(&mut self, name: &str, input: &Value) -> usize {
        let index = self.entries.len();
        self.entries.push(Entry {
            kind: Kind::Tool,
            text: String::new(),
            tool: Some(ToolEntry::from_call(name, input)),
            stream: None,
            lines: Vec::new(),
        });
        index
    }

    pub fn thinking(&mut self, chunk: &str) {
        if let Some(index) = self.thinking {
            self.entries[index].text.push_str(&clean(chunk));
            self.entries[index].lines.clear();
        } else {
            self.thinking = Some(self.push(Kind::Thinking, chunk));
        }
    }

    pub fn text(&mut self, chunk: &str) {
        self.thinking = None;
        let cleaned = clean(chunk);
        if let Some(index) = self.reply {
            let entry = &mut self.entries[index];
            entry.text.push_str(&cleaned);
            if let Some(stream) = &mut entry.stream {
                stream.push_delta(&cleaned);
            }
            entry.lines.clear();
        } else {
            let mut collector = MarkdownStreamCollector::default();
            collector.push_delta(&cleaned);
            let index = self.entries.len();
            self.entries.push(Entry {
                kind: Kind::Reply,
                text: cleaned,
                tool: None,
                stream: Some(collector),
                lines: Vec::new(),
            });
            self.reply = Some(index);
        }
    }

    pub fn end_reply(&mut self) {
        self.thinking = None;
        if let Some(index) = self.reply.take() {
            let entry = &mut self.entries[index];
            entry.stream = None;
            entry.lines.clear();
        }
    }

    pub fn end_tool(&mut self) {
        if let Some(index) = self.tool.take() {
            let entry = &mut self.entries[index];
            if let Some(tool) = &mut entry.tool {
                tool.status = ToolStatus::Interrupted;
            }
            entry.lines.clear();
        }
    }

    pub fn tool_start(&mut self, name: &str, input: &Value) {
        self.thinking = None;
        self.tool = Some(self.push_tool(name, input));
    }

    pub fn tool_result(&mut self, outcome: &ToolOutcome, timing: &str) {
        if let Some(index) = self.tool.take() {
            self.set_result(index, outcome, Some(timing));
        }
    }

    fn set_result(&mut self, index: usize, outcome: &ToolOutcome, timing: Option<&str>) {
        let entry = &mut self.entries[index];
        if let Some(tool) = &mut entry.tool {
            tool.status = if outcome.is_error {
                ToolStatus::Failed
            } else {
                ToolStatus::Done
            };
            tool.timing = timing.map(ToOwned::to_owned);
            tool.output = Some(clean(&outcome.content));
            tool.diff = outcome.diff.as_deref().map(clean);
        }
        entry.lines.clear();
    }

    pub fn toggle_tools(&mut self) {
        if !self.entries.iter().any(|entry| entry.kind == Kind::Tool) {
            return;
        }
        if self.anchor.is_some() {
            self.pending_anchor_entry = self.entry_at_row(self.top);
        }
        self.tools_expanded = !self.tools_expanded;
        for entry in &mut self.entries {
            if entry.kind == Kind::Tool {
                entry.lines.clear();
            }
        }
    }

    pub fn tools_expanded(&self) -> bool {
        self.tools_expanded
    }

    fn entry_at_row(&self, target_row: usize) -> Option<usize> {
        let mut row = 0;
        for (index, entry) in self.entries.iter().enumerate() {
            let next = row + entry.lines.len();
            if next > target_row {
                return Some(index);
            }
            row = next;
        }
        None
    }

    pub fn page(&mut self, down: bool) {
        self.scroll(down, self.height.saturating_sub(1).max(1));
    }

    pub fn scroll(&mut self, down: bool, rows: usize) {
        self.pending_anchor_entry = None;
        self.anchor = Some(if down {
            self.top.saturating_add(rows)
        } else {
            self.top.saturating_sub(rows)
        });
    }

    pub fn follow(&mut self) {
        self.pending_anchor_entry = None;
        self.anchor = None;
    }

    pub fn is_scrolled(&self) -> bool {
        self.anchor.is_some()
    }

    pub fn visible(
        &mut self,
        width: usize,
        height: usize,
        color: bool,
    ) -> impl Iterator<Item = &Line<'static>> {
        if self.width != width || self.color != Some(color) {
            self.width = width;
            self.color = Some(color);
            for entry in &mut self.entries {
                entry.lines.clear();
            }
        }
        self.height = height;
        let mut total = 0;
        let tools_expanded = self.tools_expanded;
        for entry in &mut self.entries {
            entry.refresh(width, color, tools_expanded);
            total += entry.lines.len();
        }
        if let Some(entry_index) = self.pending_anchor_entry.take() {
            let anchored_row = self
                .entries
                .iter()
                .take(entry_index)
                .map(|entry| entry.lines.len())
                .sum();
            self.anchor = Some(anchored_row);
        }
        let end = total.saturating_sub(height);
        self.top = self.anchor.unwrap_or(end).min(end);
        if self.anchor.is_some_and(|row| row >= end) {
            self.follow();
        }
        let mut start = 0;
        let mut row = 0;
        for (index, entry) in self.entries.iter().enumerate() {
            let next = row + entry.lines.len();
            if next > self.top {
                start = index;
                break;
            }
            row = next;
        }
        self.bottom = start;
        let mut visible_rows = Vec::new();
        for entry in &self.entries[start..] {
            self.bottom += 1;
            for line in entry.lines.iter().skip(self.top.saturating_sub(row)) {
                visible_rows.push(line);
                if visible_rows.len() >= height {
                    return visible_rows.into_iter();
                }
            }
            row += entry.lines.len();
        }
        visible_rows.into_iter()
    }
}

fn format_tool_target(name: &str, input: &Value) -> String {
    match name {
        "bash" => {
            let cmd = str_arg(input, "command").unwrap_or_else(|| one_line(&preview_args(input)));
            if let Some(cwd) = str_arg(input, "cwd") {
                format!("{cmd} (in {cwd})")
            } else {
                cmd
            }
        }
        "read" => {
            let path = str_arg(input, "path").unwrap_or_else(|| one_line(&preview_args(input)));
            match (u64_arg(input, "offset"), u64_arg(input, "limit")) {
                (Some(offset), Some(limit)) => format!("{path}:{offset}+{limit}"),
                (Some(offset), None) => format!("{path}:{offset}"),
                _ => path,
            }
        }
        "write" | "edit" => {
            str_arg(input, "path").unwrap_or_else(|| one_line(&preview_args(input)))
        }
        "ls" => str_arg(input, "path").unwrap_or_else(|| ".".to_owned()),
        "grep" => {
            let pattern = str_arg(input, "pattern");
            let path = str_arg(input, "path");
            let glob = str_arg(input, "glob");
            match pattern {
                Some(pattern) => {
                    let mut out = format!("\"{pattern}\"");
                    if let Some(path) = path {
                        out.push_str(&format!(" in {path}"));
                    }
                    if let Some(glob) = glob {
                        out.push_str(&format!(" ({glob})"));
                    }
                    out
                }
                None => one_line(&preview_args(input)),
            }
        }
        "find" => {
            let pattern = str_arg(input, "pattern");
            let path = str_arg(input, "path");
            match (pattern, path) {
                (Some(pattern), Some(path)) => format!("{pattern} in {path}"),
                (Some(pattern), None) => pattern,
                _ => one_line(&preview_args(input)),
            }
        }
        _ => {
            let args = one_line(&preview_args(input));
            if args.is_empty() {
                name.to_owned()
            } else {
                format!("{name} {args}")
            }
        }
    }
}

fn str_arg(input: &Value, key: &str) -> Option<String> {
    let raw = input.get(key)?.as_str()?;
    let collapsed = collapse_spaces(&one_line(raw));
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

fn u64_arg(input: &Value, key: &str) -> Option<u64> {
    match input.get(key)? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn render_tool(tool: &ToolEntry, expanded: bool, width: usize, color: bool) -> Vec<Line<'static>> {
    let width = width.max(1);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let dot_style = match tool.status {
        ToolStatus::Running if color => Style::default().fg(Color::Cyan),
        ToolStatus::Done if color => Style::default().fg(Color::Green),
        ToolStatus::Failed if color => Style::default().fg(Color::Red),
        ToolStatus::Interrupted if color => Style::default().fg(Color::LightYellow),
        _ => Style::default(),
    };
    let target_style = if color {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let error_style = if color {
        Style::default().fg(Color::Red)
    } else {
        dim
    };

    let verb = tool.verb();
    let timing = tool
        .timing
        .as_deref()
        .map(|value| format!(" · {value}"))
        .unwrap_or_default();

    let mut lines = Vec::new();
    let mut header_truncated = false;

    if expanded {
        let prefix = format!("• {verb}");
        let prefix_width = prefix.width();
        let target_text = if tool.target.is_empty() {
            timing.clone()
        } else {
            format!("{}{}", tool.target, timing)
        };
        if target_text.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("• ", dot_style),
                Span::styled(verb.to_owned(), bold),
            ]));
        } else {
            let first_budget = width.saturating_sub(prefix_width + 1).max(1);
            let target_chunks =
                wrap_with_first_width(&tool.target, first_budget, width.saturating_sub(2).max(1));
            for (index, chunk) in target_chunks.iter().enumerate() {
                let is_last = index + 1 == target_chunks.len();
                let mut spans = if index == 0 {
                    vec![
                        Span::styled("• ", dot_style),
                        Span::styled(verb.to_owned(), bold),
                        Span::raw(" "),
                    ]
                } else {
                    vec![Span::raw("  ")]
                };
                if !chunk.is_empty() {
                    spans.push(Span::styled(chunk.clone(), target_style));
                }
                if is_last && !timing.is_empty() {
                    spans.push(Span::styled(timing.clone(), dim));
                }
                lines.push(Line::from(spans));
            }
        }
    } else {
        let mut spans = vec![
            Span::styled("• ", dot_style),
            Span::styled(verb.to_owned(), bold),
        ];
        let used = 2 + verb.width();
        if !tool.target.is_empty() {
            let show_timing = !timing.is_empty() && used + 1 + 8 + timing.width() <= width;
            let reserved = used + 1 + if show_timing { timing.width() } else { 0 };
            let target_budget = width.saturating_sub(reserved);
            if target_budget > 0 {
                let (shown, truncated) = truncate_line(&tool.target, target_budget);
                header_truncated = truncated;
                spans.push(Span::raw(" "));
                spans.push(Span::styled(shown, target_style));
            } else {
                header_truncated = true;
            }
            if show_timing {
                spans.push(Span::styled(timing.clone(), dim));
            }
        } else if !timing.is_empty() && used + timing.width() <= width {
            spans.push(Span::styled(timing.clone(), dim));
        }
        lines.push(Line::from(spans));
    }

    match tool.status {
        ToolStatus::Running => return lines,
        ToolStatus::Interrupted => {
            lines.push(Line::from(vec![
                Span::styled("  └ ", dim),
                Span::styled("Interrupted", dot_style),
            ]));
            return lines;
        }
        ToolStatus::Done | ToolStatus::Failed => {}
    }

    let is_error = tool.status == ToolStatus::Failed;
    let output_lines = trim_trailing_empty(tool.output.as_deref().unwrap_or(""));
    let diff_lines = tool
        .diff
        .as_deref()
        .map(trim_trailing_empty)
        .unwrap_or_default();
    let body_width = width.saturating_sub(4).max(1);

    if expanded {
        let mut first_body = true;
        let text_style = if is_error {
            error_style
        } else {
            Style::default()
        };
        for raw in &output_lines {
            for segment in wrapped(raw, body_width) {
                let leader = if first_body { "  └ " } else { "    " };
                first_body = false;
                lines.push(Line::from(vec![
                    Span::styled(leader, dim),
                    Span::styled(segment, text_style),
                ]));
            }
        }
        for raw in &diff_lines {
            let style = diff_line_style(raw, color);
            for segment in wrapped(raw, body_width) {
                let leader = if first_body { "  └ " } else { "    " };
                first_body = false;
                lines.push(Line::from(vec![
                    Span::styled(leader, dim),
                    Span::styled(segment, style),
                ]));
            }
        }
        if first_body && is_error {
            lines.push(Line::from(vec![
                Span::styled("  └ ", dim),
                Span::styled("(no output)", error_style),
            ]));
        }
        if !output_lines.is_empty() || !diff_lines.is_empty() || header_truncated {
            lines.push(Line::styled("  (^t to collapse)", dim));
        }
        return lines;
    }

    // Collapsed Codex-style preview.
    if !is_error && !diff_lines.is_empty() {
        let preview_source: Vec<&str> = diff_lines
            .iter()
            .copied()
            .filter(|line| !line.starts_with("--- ") && !line.starts_with("+++ "))
            .collect();
        let source = if preview_source.is_empty() {
            &diff_lines[..]
        } else {
            &preview_source[..]
        };
        let shown_count = source.len().min(COLLAPSED_PREVIEW_LINES);
        let mut any_truncated = header_truncated;
        for (index, raw) in source[..shown_count].iter().enumerate() {
            let (shown, truncated) = truncate_line(raw, body_width);
            any_truncated |= truncated;
            let leader = if index == 0 { "  └ " } else { "    " };
            lines.push(Line::from(vec![
                Span::styled(leader, dim),
                Span::styled(shown, diff_line_style(raw, color)),
            ]));
        }
        let hidden = diff_lines.len().saturating_sub(shown_count);
        push_expand_hint(&mut lines, hidden, any_truncated, dim);
        return lines;
    }

    if !is_error && tool.name == "read" && output_lines.len() > 1 {
        let hint = format!("{} lines (^t to expand)", output_lines.len());
        let (shown, _) = truncate_line(&hint, body_width);
        lines.push(Line::from(vec![
            Span::styled("  └ ", dim),
            Span::styled(shown, dim),
        ]));
        return lines;
    }

    if output_lines.is_empty() {
        if is_error {
            lines.push(Line::from(vec![
                Span::styled("  └ ", dim),
                Span::styled("(no output)", error_style),
            ]));
        } else if header_truncated {
            lines.push(Line::styled("  (^t to expand)", dim));
        }
        return lines;
    }

    let total = output_lines.len();
    let tail_mode = tool.name == "bash" || is_error;
    let preview = if total > COLLAPSED_PREVIEW_LINES && tail_mode {
        &output_lines[total - COLLAPSED_PREVIEW_LINES..]
    } else {
        &output_lines[..total.min(COLLAPSED_PREVIEW_LINES)]
    };
    let line_style = if is_error { error_style } else { dim };
    let mut any_truncated = header_truncated;
    for (index, raw) in preview.iter().enumerate() {
        let (shown, truncated) = truncate_line(raw, body_width);
        any_truncated |= truncated;
        let leader = if index == 0 { "  └ " } else { "    " };
        lines.push(Line::from(vec![
            Span::styled(leader, dim),
            Span::styled(shown, line_style),
        ]));
    }
    let hidden = total.saturating_sub(preview.len());
    push_expand_hint(&mut lines, hidden, any_truncated, dim);
    lines
}

fn push_expand_hint(lines: &mut Vec<Line<'static>>, hidden: usize, truncated: bool, dim: Style) {
    if hidden > 0 {
        let noun = if hidden == 1 { "line" } else { "lines" };
        lines.push(Line::styled(
            format!("  + {hidden} {noun} (^t to expand)"),
            dim,
        ));
    } else if truncated {
        lines.push(Line::styled("  (^t to expand)", dim));
    }
}

fn diff_line_style(line: &str, color: bool) -> Style {
    if !color {
        return Style::default().add_modifier(Modifier::DIM);
    }
    if line.starts_with('+') && !line.starts_with("+++") {
        Style::default().fg(Color::Green)
    } else if line.starts_with('-') && !line.starts_with("---") {
        Style::default().fg(Color::Red)
    } else if line.starts_with("@@") {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

fn trim_trailing_empty(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.lines().collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines
}

fn truncate_line(text: &str, width: usize) -> (String, bool) {
    if width == 0 {
        return (String::new(), !text.is_empty());
    }
    if text.width() <= width {
        return (text.to_owned(), false);
    }
    let mut budget = width.saturating_sub(1);
    let mut out = String::new();
    for grapheme in text.graphemes(true) {
        let size = grapheme.width();
        if size > budget {
            break;
        }
        budget -= size;
        out.push_str(grapheme);
    }
    out.push('…');
    (out, true)
}

fn wrap_with_first_width(text: &str, first_width: usize, rest_width: usize) -> Vec<String> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut cells = 0;
    let mut limit = first_width.max(1);
    for (index, grapheme) in text.grapheme_indices(true) {
        if grapheme == "\n" {
            result.push(text[start..index].to_owned());
            start = index + 1;
            cells = 0;
            limit = rest_width.max(1);
            continue;
        }
        let size = grapheme.width();
        if cells > 0 && cells + size > limit {
            result.push(text[start..index].to_owned());
            start = index;
            cells = 0;
            limit = rest_width.max(1);
        }
        cells += size;
    }
    result.push(text[start..].to_owned());
    result
}

pub(super) fn clean(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let mut clean = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\t' => clean.push_str("    "),
            '\n' => clean.push(ch),
            ch if !ch.is_control() => clean.push(ch),
            _ => {}
        }
    }
    clean
}

pub(super) fn one_line(text: &str) -> String {
    clean(text).replace('\n', " ")
}

pub(super) fn wrapped(text: &str, width: usize) -> Vec<String> {
    line_ranges(text, width)
        .into_iter()
        .map(|range| text[range].to_owned())
        .collect()
}

pub(super) fn line_ranges(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut cells = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        if grapheme == "\n" {
            ranges.push(start..index);
            start = index + 1;
            cells = 0;
            continue;
        }
        let size = grapheme.width();
        if cells > 0 && cells + size > width {
            ranges.push(start..index);
            start = index;
            cells = 0;
        }
        cells += size;
    }
    ranges.push(start..text.len());
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wraps_at_display_width_without_splitting_graphemes() {
        let text = "你好e\u{301}界\n";
        assert_eq!(wrapped(text, 3), ["你", "好e\u{301}", "界", ""]);
    }

    #[test]
    fn new_output_keeps_a_scrolled_view_anchored_until_followed_again() {
        let mut transcript = Transcript::default();
        for text in ["one", "two", "three", "four"] {
            transcript.push(Kind::Notice, text);
        }
        transcript.visible(10, 3, true).count();
        transcript.page(false);
        let earlier: Vec<_> = transcript
            .visible(10, 3, true)
            .map(ToString::to_string)
            .collect();
        transcript.push(Kind::Notice, "five");
        let anchored: Vec<_> = transcript
            .visible(10, 3, true)
            .map(ToString::to_string)
            .collect();
        assert_eq!(anchored, earlier);
        transcript.follow();
        assert!(
            transcript
                .visible(10, 3, true)
                .any(|line| line.to_string() == "five")
        );
    }

    #[test]
    fn reply_renders_markdown_while_streaming_and_after_finalizing() {
        let mut transcript = Transcript::default();
        transcript.text("# Title\n\nRun `cargo");
        let mid: Vec<_> = transcript
            .visible(40, 10, true)
            .map(ToString::to_string)
            .collect();
        assert!(mid.iter().any(|line| line == "rpi"));
        assert!(mid.iter().any(|line| line == "# Title"));
        assert!(mid.iter().any(|line| line.contains("Run `cargo")));

        transcript.text(" test` now.\n");
        transcript.end_reply();
        let done: Vec<_> = transcript.visible(40, 10, true).cloned().collect();
        let code_line = done
            .iter()
            .find(|line| line.to_string() == "Run cargo test now.")
            .expect("rendered inline code line");
        assert!(
            code_line
                .spans
                .iter()
                .any(|span| span.content == "cargo test" && span.style.fg == Some(Color::Cyan))
        );
    }

    #[test]
    fn bash_tool_collapses_to_tail_preview_and_expands_on_toggle() {
        let mut transcript = Transcript::default();
        transcript.tool_start("bash", &json!({"command": "git status -sb"}));
        let output = (1..=12)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        transcript.tool_result(&ToolOutcome::ok(output), "18ms");

        let collapsed: Vec<_> = transcript
            .visible(60, 20, true)
            .map(ToString::to_string)
            .collect();
        assert_eq!(collapsed[0], "• Ran git status -sb · 18ms");
        assert_eq!(collapsed[1], "  └ line 10");
        assert_eq!(collapsed[2], "    line 11");
        assert_eq!(collapsed[3], "    line 12");
        assert_eq!(collapsed[4], "  + 9 lines (^t to expand)");

        transcript.toggle_tools();
        assert!(transcript.tools_expanded());
        let expanded: Vec<_> = transcript
            .visible(60, 20, true)
            .map(ToString::to_string)
            .collect();
        assert!(expanded.iter().any(|line| line == "  └ line 1"));
        assert!(expanded.iter().any(|line| line == "    line 12"));
        assert!(expanded.iter().any(|line| line == "  (^t to collapse)"));

        transcript.toggle_tools();
        assert!(!transcript.tools_expanded());
        let recollapsed: Vec<_> = transcript
            .visible(60, 20, true)
            .map(ToString::to_string)
            .collect();
        assert_eq!(recollapsed, collapsed);
    }

    #[test]
    fn read_tool_collapses_to_compact_line_count() {
        let mut transcript = Transcript::default();
        transcript.tool_start("read", &json!({"path": "src/cli/tui/view.rs"}));
        transcript.tool_result(&ToolOutcome::ok("line 1\nline 2\nline 3\nline 4"), "2ms");

        let collapsed: Vec<_> = transcript
            .visible(60, 10, true)
            .map(ToString::to_string)
            .collect();
        assert_eq!(collapsed[0], "• Read src/cli/tui/view.rs · 2ms");
        assert_eq!(collapsed[1], "  └ 4 lines (^t to expand)");
    }

    #[test]
    fn edit_tool_previews_colored_diff_and_respects_no_color() {
        let mut transcript = Transcript::default();
        transcript.tool_start("edit", &json!({"path": "src/lib.rs"}));
        let diff = "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n ctx\n";
        transcript.tool_result(
            &ToolOutcome::ok("edited src/lib.rs").with_diff(Some(diff.to_owned())),
            "4ms",
        );

        let colored: Vec<_> = transcript.visible(60, 10, true).cloned().collect();
        assert_eq!(colored[0].to_string(), "• Edited src/lib.rs · 4ms");
        assert!(colored.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content == "-old" && span.style.fg == Some(Color::Red))
        }));
        assert!(colored.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content == "+new" && span.style.fg == Some(Color::Green))
        }));
        assert!(
            colored
                .iter()
                .any(|line| line.to_string().contains("(^t to expand)"))
        );

        let plain: Vec<_> = transcript.visible(60, 10, false).cloned().collect();
        assert!(
            plain
                .iter()
                .all(|line| line.spans.iter().all(|span| span.style.fg.is_none()))
        );
    }

    #[test]
    fn long_command_truncates_to_single_line_without_splitting_cjk() {
        let mut transcript = Transcript::default();
        transcript.tool_start(
            "bash",
            &json!({"command": "echo 你好世界非常长的一条命令用于测试单行截断效果"}),
        );
        transcript.tool_result(&ToolOutcome::ok("ok"), "1ms");

        let lines: Vec<_> = transcript
            .visible(28, 10, true)
            .map(ToString::to_string)
            .collect();
        assert!(lines[0].starts_with("• Ran echo "));
        assert!(lines[0].contains('…'));
        assert!(lines[0].ends_with(" · 1ms"));
        assert!(lines[0].width() <= 28);
        assert_eq!(lines[1], "  └ ok");
        assert_eq!(lines[2], "  (^t to expand)");
    }

    #[test]
    fn toggle_tools_preserves_scroll_anchor_when_scrolled_up() {
        let mut transcript = Transcript::default();
        transcript.tool_start("bash", &json!({"command": "echo first"}));
        transcript.tool_result(&ToolOutcome::ok("a\nb\nc\nd\ne\nf"), "2ms");
        transcript.push(Kind::Notice, "marker-entry");
        transcript.tool_start("bash", &json!({"command": "echo second"}));
        transcript.tool_result(&ToolOutcome::ok("1\n2\n3\n4\n5\n6"), "3ms");

        // Scroll up to the first tool entry, then expand tools.
        transcript.visible(40, 4, true).count();
        transcript.scroll(false, 20);
        assert!(transcript.is_scrolled());
        let before: Vec<_> = transcript
            .visible(40, 4, true)
            .map(ToString::to_string)
            .collect();
        assert_eq!(before[0], "• Ran echo first · 2ms");

        transcript.toggle_tools();
        let after: Vec<_> = transcript
            .visible(40, 4, true)
            .map(ToString::to_string)
            .collect();
        assert_eq!(after[0], "• Ran echo first · 2ms");
        assert_eq!(after[1], "  └ a");
    }

    #[test]
    fn restore_renders_persisted_tools_in_codex_format() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                blocks: vec![ContentBlock::ToolUse {
                    id: "call_1".into(),
                    name: "grep".into(),
                    input: json!({"pattern": "toggle_tools", "path": "src"}),
                }],
            },
            Message {
                role: Role::User,
                blocks: vec![ContentBlock::ToolResult {
                    tool_use_id: "call_1".into(),
                    content: "a\nb\nc\nd\ne".into(),
                    is_error: false,
                }],
            },
        ];
        let mut transcript = Transcript::default();
        transcript.restore(&messages);

        let lines: Vec<_> = transcript
            .visible(60, 10, true)
            .map(ToString::to_string)
            .collect();
        assert_eq!(lines[0], "• Searched \"toggle_tools\" in src");
        assert_eq!(lines[1], "  └ a");
        assert_eq!(lines[2], "    b");
        assert_eq!(lines[3], "    c");
        assert_eq!(lines[4], "  + 2 lines (^t to expand)");
    }
}
