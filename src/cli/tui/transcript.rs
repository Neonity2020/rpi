use std::collections::HashMap;
use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::model::{ContentBlock, Message, Role};
use crate::tools::ToolOutcome;
use crate::ui::preview_args;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    User,
    Reply,
    Tool,
    Notice,
}

struct Entry {
    kind: Kind,
    text: String,
    detail: Option<String>,
    expanded: bool,
    lines: Vec<String>,
}

impl Entry {
    fn refresh(&mut self, width: usize) {
        if !self.lines.is_empty() {
            return;
        }
        self.lines = wrapped(&self.text, width);
        if self.expanded
            && let Some(detail) = &self.detail
        {
            self.lines.extend(wrapped(detail, width));
        }
        self.lines.push(String::new());
    }
}

#[derive(Default)]
pub(super) struct Transcript {
    entries: Vec<Entry>,
    reply: Option<usize>,
    tool: Option<usize>,
    width: usize,
    anchor: Option<usize>,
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
                        let index =
                            self.push(Kind::Tool, &format!("{name} {}", preview_args(input)));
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
            Kind::Reply => "rpi  ",
            Kind::Tool => "Tool  ",
            Kind::Notice => "",
        };
        let index = self.entries.len();
        self.entries.push(Entry {
            kind,
            text: format!("{prefix}{}", clean(text)),
            detail: None,
            expanded: false,
            lines: Vec::new(),
        });
        index
    }

    pub fn text(&mut self, chunk: &str) {
        if let Some(index) = self.reply {
            self.entries[index].text.push_str(&clean(chunk));
            self.entries[index].lines.clear();
        } else {
            self.reply = Some(self.push(Kind::Reply, chunk));
        }
    }

    pub fn end_reply(&mut self) {
        self.reply = None;
    }

    pub fn end_tool(&mut self) {
        if let Some(index) = self.tool.take() {
            let entry = &mut self.entries[index];
            entry.text.push_str("\n  Interrupted");
            entry.lines.clear();
        }
    }

    pub fn tool_start(&mut self, name: &str, arguments: &str) {
        self.tool = Some(self.push(Kind::Tool, &format!("{name} {arguments}")));
    }

    pub fn tool_result(&mut self, outcome: &ToolOutcome, timing: &str) {
        if let Some(index) = self.tool.take() {
            self.set_result(index, outcome, Some(timing));
        }
    }

    fn set_result(&mut self, index: usize, outcome: &ToolOutcome, timing: Option<&str>) {
        let entry = &mut self.entries[index];
        let status = if outcome.is_error { "Failed" } else { "Done" };
        let timing = timing.map_or(String::new(), |value| format!(" · {value}"));
        entry.text.push_str(&format!(
            "\n  {status}{timing}  {}",
            clean(&outcome.summary(120))
        ));
        let mut detail = clean(&outcome.content);
        if let Some(diff) = &outcome.diff {
            detail.push('\n');
            detail.push_str(&clean(diff));
        }
        entry.detail = Some(detail);
        entry.lines.clear();
    }

    pub fn toggle_tool(&mut self) {
        if let Some(entry) = self.entries[..self.bottom]
            .iter_mut()
            .rev()
            .find(|entry| entry.detail.is_some())
        {
            entry.expanded = !entry.expanded;
            entry.lines.clear();
        }
    }

    pub fn page(&mut self, down: bool) {
        let step = self.height.saturating_sub(1).max(1);
        self.anchor = Some(if down {
            self.top.saturating_add(step)
        } else {
            self.top.saturating_sub(step)
        });
    }

    pub fn follow(&mut self) {
        self.anchor = None;
    }

    pub fn visible(&mut self, width: usize, height: usize) -> impl Iterator<Item = (Kind, &str)> {
        if self.width != width {
            self.width = width;
            for entry in &mut self.entries {
                entry.lines.clear();
            }
        }
        self.height = height;
        let mut total = 0;
        for entry in &mut self.entries {
            entry.refresh(width);
            total += entry.lines.len();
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
                visible_rows.push((entry.kind, line.as_str()));
                if visible_rows.len() >= height {
                    return visible_rows.into_iter();
                }
            }
            row += entry.lines.len();
        }
        visible_rows.into_iter()
    }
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
        transcript.visible(10, 3).count();
        transcript.page(false);
        let earlier: Vec<_> = transcript
            .visible(10, 3)
            .map(|(_, text)| text.to_owned())
            .collect();
        transcript.push(Kind::Notice, "five");
        let anchored: Vec<_> = transcript
            .visible(10, 3)
            .map(|(_, text)| text.to_owned())
            .collect();
        assert_eq!(anchored, earlier);
        transcript.follow();
        assert!(transcript.visible(10, 3).any(|(_, text)| text == "five"));
    }
}
