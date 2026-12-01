//! Markdown-to-Ratatui renderer and newline-gated streaming collector,
//! modeled after OpenAI Codex's TUI markdown pipeline (`pulldown-cmark` -> `Vec<Line>`).

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct MarkdownStyles {
    pub color: bool,
    pub h1: Style,
    pub h2: Style,
    pub h3: Style,
    pub h4: Style,
    pub h5: Style,
    pub h6: Style,
    pub code: Style,
    pub code_block: Style,
    pub code_fence: Style,
    pub emphasis: Style,
    pub strong: Style,
    pub strikethrough: Style,
    pub ordered_list_marker: Style,
    pub unordered_list_marker: Style,
    pub link: Style,
    pub link_url: Style,
    pub blockquote: Style,
    pub rule: Style,
    pub table_border: Style,
    pub table_header: Style,
    pub task_checked: Style,
    pub task_unchecked: Style,
}

impl MarkdownStyles {
    pub fn new(color: bool) -> Self {
        let fg = |c: Color| {
            if color {
                Style::default().fg(c)
            } else {
                Style::default()
            }
        };
        let dim = Style::default().add_modifier(Modifier::DIM);
        Self {
            color,
            h1: fg(Color::Cyan).add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            h2: fg(Color::Cyan).add_modifier(Modifier::BOLD),
            h3: Style::default().add_modifier(Modifier::BOLD | Modifier::ITALIC),
            h4: Style::default().add_modifier(Modifier::ITALIC),
            h5: Style::default().add_modifier(Modifier::ITALIC),
            h6: dim.add_modifier(Modifier::ITALIC),
            code: fg(Color::Cyan),
            code_block: Style::default(),
            code_fence: dim,
            emphasis: Style::default().add_modifier(Modifier::ITALIC),
            strong: Style::default().add_modifier(Modifier::BOLD),
            strikethrough: Style::default().add_modifier(Modifier::CROSSED_OUT),
            ordered_list_marker: fg(Color::LightBlue),
            unordered_list_marker: dim,
            link: fg(Color::Cyan).add_modifier(Modifier::UNDERLINED),
            link_url: dim,
            blockquote: fg(Color::Green),
            rule: dim,
            table_border: dim,
            table_header: Style::default().add_modifier(Modifier::BOLD),
            task_checked: fg(Color::Green).add_modifier(Modifier::BOLD),
            task_unchecked: dim,
        }
    }

    fn heading(&self, level: HeadingLevel) -> Style {
        match level {
            HeadingLevel::H1 => self.h1,
            HeadingLevel::H2 => self.h2,
            HeadingLevel::H3 => self.h3,
            HeadingLevel::H4 => self.h4,
            HeadingLevel::H5 => self.h5,
            HeadingLevel::H6 => self.h6,
        }
    }
}

/// Render a Markdown document into width-wrapped Ratatui lines.
pub(super) fn render_markdown(
    input: &str,
    width: usize,
    styles: MarkdownStyles,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);

    let parser = Parser::new_ext(input, options);
    let mut writer = Writer::new(width, styles);
    writer.run(parser);
    writer.finish()
}

/// Newline-gated streaming collector (following Codex's `MarkdownStreamCollector`).
///
/// Completed lines (up to the last `\n`) are parsed with full Markdown styling and cached.
/// Between newlines, the trailing partial line is appended as a live preview without
/// re-parsing the entire buffer or flickering incomplete inline syntax.
#[derive(Default)]
pub(super) struct MarkdownStreamCollector {
    buffer: String,
    committed_len: usize,
    committed_lines: Vec<Line<'static>>,
    cached_width: usize,
    cached_color: bool,
}

impl MarkdownStreamCollector {
    pub fn push_delta(&mut self, delta: &str) {
        self.buffer.push_str(delta);
    }

    pub fn render(&mut self, width: usize, styles: MarkdownStyles) -> Vec<Line<'static>> {
        let width = width.max(1);
        if self.cached_width != width || self.cached_color != styles.color {
            self.committed_len = 0;
            self.committed_lines.clear();
            self.cached_width = width;
            self.cached_color = styles.color;
        }

        let complete_end = self.buffer.rfind('\n').map_or(0, |idx| idx + 1);
        if complete_end > self.committed_len {
            self.committed_lines = render_markdown(&self.buffer[..complete_end], width, styles);
            self.committed_len = complete_end;
        }

        let mut out = self.committed_lines.clone();
        let tail = &self.buffer[complete_end..];
        if !tail.is_empty() {
            let in_fence = has_unclosed_fence(&self.buffer[..complete_end]);
            let (prefix, style) = if in_fence {
                (
                    vec![Span::styled("  ", styles.code_fence)],
                    styles.code_block,
                )
            } else {
                (Vec::new(), Style::default())
            };
            let mut spans = prefix.clone();
            spans.push(Span::styled(tail.to_owned(), style));
            out.extend(wrap_styled_line(spans, &prefix, width, in_fence));
        }
        out
    }
}

fn has_unclosed_fence(text: &str) -> bool {
    let mut open: Option<(char, usize)> = None;
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(first) = trimmed.chars().next() else {
            continue;
        };
        if first != '`' && first != '~' {
            continue;
        }
        let count = trimmed.chars().take_while(|&ch| ch == first).count();
        if count < 3 {
            continue;
        }
        match open {
            None => open = Some((first, count)),
            Some((ch, min_len))
                if ch == first && count >= min_len && trimmed[count..].trim().is_empty() =>
            {
                open = None;
            }
            Some(_) => {}
        }
    }
    open.is_some()
}

struct IndentContext {
    prefix: Vec<Span<'static>>,
    marker: Option<Vec<Span<'static>>>,
    is_list: bool,
}

impl IndentContext {
    fn new(prefix: Vec<Span<'static>>, marker: Option<Vec<Span<'static>>>, is_list: bool) -> Self {
        Self {
            prefix,
            marker,
            is_list,
        }
    }
}

struct LinkState {
    url: String,
    label: String,
}

struct TableState {
    alignments: Vec<Alignment>,
    head: Vec<Vec<Span<'static>>>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    current_row: Vec<Vec<Span<'static>>>,
    current_cell: Vec<Span<'static>>,
    in_head: bool,
}

impl TableState {
    fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            head: Vec::new(),
            rows: Vec::new(),
            current_row: Vec::new(),
            current_cell: Vec::new(),
            in_head: false,
        }
    }
}

struct Writer {
    styles: MarkdownStyles,
    width: usize,
    lines: Vec<Line<'static>>,
    current_spans: Vec<Span<'static>>,
    current_continuation: Vec<Span<'static>>,
    has_current_line: bool,
    indent_stack: Vec<IndentContext>,
    inline_styles: Vec<Style>,
    list_indices: Vec<Option<u64>>,
    link_stack: Vec<LinkState>,
    in_code_block: bool,
    needs_newline: bool,
    pending_marker_line: bool,
    table: Option<TableState>,
}

impl Writer {
    fn new(width: usize, styles: MarkdownStyles) -> Self {
        Self {
            styles,
            width,
            lines: Vec::new(),
            current_spans: Vec::new(),
            current_continuation: Vec::new(),
            has_current_line: false,
            indent_stack: Vec::new(),
            inline_styles: Vec::new(),
            list_indices: Vec::new(),
            link_stack: Vec::new(),
            in_code_block: false,
            needs_newline: false,
            pending_marker_line: false,
            table: None,
        }
    }

    fn run<'a>(&mut self, parser: Parser<'a>) {
        for event in parser {
            self.handle_event(event);
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_current_line();
        // Trim trailing empty lines so Transcript controls inter-entry spacing.
        while self
            .lines
            .last()
            .is_some_and(|line| line.spans.iter().all(|span| span.content.is_empty()))
        {
            self.lines.pop();
        }
        self.lines
    }

    fn current_style(&self) -> Style {
        self.inline_styles
            .iter()
            .fold(Style::default(), |acc, style| acc.patch(*style))
    }

    fn handle_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(tag) => self.end_tag(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(code) => self.inline_code(&code),
            Event::SoftBreak => self.soft_break(),
            Event::HardBreak => self.hard_break(),
            Event::Rule => self.rule(),
            Event::TaskListMarker(checked) => self.task_list_marker(checked),
            Event::Html(html) | Event::InlineHtml(html) => self.text(&html),
            Event::FootnoteReference(label) => {
                let style = self.current_style().patch(self.styles.link_url);
                self.push_span(Span::styled(format!("[{label}]"), style));
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                let style = self.current_style().patch(self.styles.code);
                self.push_span(Span::styled(math.into_string(), style));
            }
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                if self.needs_newline {
                    self.push_blank_line();
                }
                self.needs_newline = false;
            }
            Tag::Heading { level, .. } => {
                if self.needs_newline {
                    self.push_blank_line();
                }
                self.needs_newline = false;
                let style = self.styles.heading(level);
                self.inline_styles.push(style);
                let hashes = "#".repeat(heading_level_num(level));
                self.push_span(Span::styled(format!("{hashes} "), style));
            }
            Tag::BlockQuote(_) => {
                if self.needs_newline {
                    self.push_blank_line();
                }
                self.needs_newline = false;
                self.indent_stack.push(IndentContext::new(
                    vec![Span::styled("> ", self.styles.blockquote)],
                    None,
                    false,
                ));
                self.inline_styles.push(self.styles.blockquote);
            }
            Tag::CodeBlock(kind) => {
                if self.needs_newline {
                    self.push_blank_line();
                }
                self.needs_newline = false;
                self.in_code_block = true;
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_owned(),
                    CodeBlockKind::Indented => String::new(),
                };
                if !lang.is_empty() {
                    self.ensure_line_started();
                    self.current_spans
                        .push(Span::styled(format!("─── {lang}"), self.styles.code_fence));
                    self.flush_current_line();
                }
                self.indent_stack.push(IndentContext::new(
                    vec![Span::styled("  ", self.styles.code_fence)],
                    None,
                    false,
                ));
            }
            Tag::List(start) => {
                if self.list_indices.is_empty() && self.needs_newline {
                    self.push_blank_line();
                }
                self.needs_newline = false;
                self.list_indices.push(start);
            }
            Tag::Item => {
                self.flush_current_line();
                let (marker, continuation_width) = match self.list_indices.last_mut() {
                    Some(Some(index)) => {
                        let text = format!("{index}. ");
                        let width = text.width();
                        *index += 1;
                        (
                            vec![Span::styled(text, self.styles.ordered_list_marker)],
                            width,
                        )
                    }
                    _ => (
                        vec![Span::styled("- ", self.styles.unordered_list_marker)],
                        2,
                    ),
                };
                self.indent_stack.push(IndentContext::new(
                    vec![Span::raw(" ".repeat(continuation_width))],
                    Some(marker),
                    true,
                ));
                self.pending_marker_line = true;
                self.needs_newline = false;
            }
            Tag::Emphasis => self.inline_styles.push(self.styles.emphasis),
            Tag::Strong => self.inline_styles.push(self.styles.strong),
            Tag::Strikethrough => self.inline_styles.push(self.styles.strikethrough),
            Tag::Link { dest_url, .. } => {
                self.inline_styles.push(self.styles.link);
                self.link_stack.push(LinkState {
                    url: dest_url.into_string(),
                    label: String::new(),
                });
            }
            Tag::Image { dest_url, .. } => {
                self.inline_styles.push(self.styles.link);
                self.link_stack.push(LinkState {
                    url: dest_url.into_string(),
                    label: String::new(),
                });
            }
            Tag::Table(alignments) => {
                if self.needs_newline {
                    self.push_blank_line();
                }
                self.needs_newline = false;
                self.table = Some(TableState::new(alignments));
            }
            Tag::TableHead => {
                if let Some(table) = &mut self.table {
                    table.in_head = true;
                    table.current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(table) = &mut self.table {
                    table.current_cell.clear();
                }
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.flush_current_line();
                self.needs_newline = true;
            }
            TagEnd::Heading(_) => {
                self.inline_styles.pop();
                self.flush_current_line();
                self.needs_newline = true;
            }
            TagEnd::BlockQuote(_) => {
                self.flush_current_line();
                self.inline_styles.pop();
                self.indent_stack.pop();
                self.needs_newline = true;
            }
            TagEnd::CodeBlock => {
                self.flush_current_line();
                self.in_code_block = false;
                self.indent_stack.pop();
                self.needs_newline = true;
            }
            TagEnd::List(_) => {
                self.flush_current_line();
                self.list_indices.pop();
                if self.list_indices.is_empty() {
                    self.needs_newline = true;
                }
            }
            TagEnd::Item => {
                self.flush_current_line();
                self.indent_stack.pop();
                self.pending_marker_line = false;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.inline_styles.pop();
            }
            TagEnd::Link | TagEnd::Image => {
                self.inline_styles.pop();
                if let Some(link) = self.link_stack.pop() {
                    let url = link.url.trim();
                    let label = link.label.trim();
                    if !url.is_empty() && label != url {
                        let style = self.current_style().patch(self.styles.link_url);
                        self.push_span(Span::styled(format!(" ({url})"), style));
                    }
                }
            }
            TagEnd::TableHead => {
                if let Some(table) = &mut self.table {
                    table.head = std::mem::take(&mut table.current_row);
                    table.in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(table) = &mut self.table {
                    let row = std::mem::take(&mut table.current_row);
                    table.rows.push(row);
                }
            }
            TagEnd::TableCell => {
                if let Some(table) = &mut self.table {
                    let cell = std::mem::take(&mut table.current_cell);
                    table.current_row.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.render_table(table);
                    self.needs_newline = true;
                }
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        if let Some(link) = self.link_stack.last_mut() {
            link.label.push_str(text);
        }

        if self.in_code_block {
            let style = self.current_style().patch(self.styles.code_block);
            let mut parts = text.split('\n').peekable();
            while let Some(part) = parts.next() {
                let has_next = parts.peek().is_some();
                if !part.is_empty() || has_next {
                    self.ensure_line_started();
                    if !part.is_empty() {
                        self.current_spans
                            .push(Span::styled(part.to_owned(), style));
                    }
                    if has_next {
                        self.flush_current_line();
                    }
                }
            }
            return;
        }

        let style = self.current_style();
        self.push_span(Span::styled(text.to_owned(), style));
    }

    fn inline_code(&mut self, code: &str) {
        if let Some(link) = self.link_stack.last_mut() {
            link.label.push_str(code);
        }
        let style = self.current_style().patch(self.styles.code);
        self.push_span(Span::styled(code.to_owned(), style));
    }

    fn soft_break(&mut self) {
        if self.table.is_some() {
            self.push_span(Span::raw(" "));
        } else {
            self.flush_current_line();
        }
    }

    fn hard_break(&mut self) {
        if self.table.is_some() {
            self.push_span(Span::raw(" "));
        } else {
            self.flush_current_line();
        }
    }

    fn rule(&mut self) {
        if self.needs_newline {
            self.push_blank_line();
        }
        self.needs_newline = false;
        self.ensure_line_started();
        let prefix_width = spans_width(&self.current_spans);
        let rule_width = self.width.saturating_sub(prefix_width).max(3);
        self.current_spans
            .push(Span::styled("─".repeat(rule_width), self.styles.rule));
        self.flush_current_line();
        self.needs_newline = true;
    }

    fn task_list_marker(&mut self, checked: bool) {
        let (text, style) = if checked {
            ("[x] ", self.styles.task_checked)
        } else {
            ("[ ] ", self.styles.task_unchecked)
        };
        self.push_span(Span::styled(text, style));
    }

    fn push_span(&mut self, span: Span<'static>) {
        if let Some(table) = &mut self.table {
            table.current_cell.push(span);
            return;
        }
        self.ensure_line_started();
        self.current_spans.push(span);
    }

    fn ensure_line_started(&mut self) {
        if self.has_current_line {
            return;
        }
        self.has_current_line = true;
        self.current_spans.clear();
        self.current_continuation.clear();

        let last_list = self.indent_stack.iter().rposition(|ctx| ctx.is_list);
        for (idx, ctx) in self.indent_stack.iter_mut().enumerate() {
            let use_marker = self.pending_marker_line && Some(idx) == last_list;
            if use_marker && let Some(marker) = ctx.marker.take() {
                self.current_spans.extend(marker);
            } else {
                self.current_spans.extend(ctx.prefix.clone());
            }
            self.current_continuation.extend(ctx.prefix.clone());
        }
        self.pending_marker_line = false;
    }

    fn flush_current_line(&mut self) {
        if !self.has_current_line {
            return;
        }
        let spans = std::mem::take(&mut self.current_spans);
        let continuation = std::mem::take(&mut self.current_continuation);
        self.has_current_line = false;
        self.lines.extend(wrap_styled_line(
            spans,
            &continuation,
            self.width,
            self.in_code_block,
        ));
    }

    fn push_blank_line(&mut self) {
        self.flush_current_line();
        let mut prefix = Vec::new();
        for ctx in &self.indent_stack {
            if !ctx.is_list {
                prefix.extend(ctx.prefix.clone());
            }
        }
        self.lines.push(Line::from(prefix));
    }

    fn render_table(&mut self, table: TableState) {
        let mut cols = table.head.len();
        for row in &table.rows {
            cols = cols.max(row.len());
        }
        if cols == 0 {
            return;
        }

        let prefix = self.continuation_prefix();
        let prefix_width = spans_width(&prefix);
        let avail = self.width.saturating_sub(prefix_width).max(1);

        let mut col_widths = vec![1usize; cols];
        for (i, cell) in table.head.iter().enumerate() {
            col_widths[i] = col_widths[i].max(spans_width(cell));
        }
        for row in &table.rows {
            for (i, cell) in row.iter().enumerate() {
                col_widths[i] = col_widths[i].max(spans_width(cell));
            }
        }

        let sep_total = cols.saturating_sub(1) * 3; // " │ " between columns
        let total_width = col_widths.iter().sum::<usize>() + sep_total;
        if total_width > avail {
            let budget = avail.saturating_sub(sep_total).max(cols);
            shrink_columns(&mut col_widths, budget);
        }

        if !table.head.is_empty() {
            self.emit_table_row(
                &prefix,
                &table.head,
                &col_widths,
                &table.alignments,
                Some(self.styles.table_header),
            );
            let mut sep_spans = prefix.clone();
            for (i, &w) in col_widths.iter().enumerate() {
                if i > 0 {
                    sep_spans.push(Span::styled("─┼─", self.styles.table_border));
                }
                sep_spans.push(Span::styled("─".repeat(w), self.styles.table_border));
            }
            self.lines.push(Line::from(sep_spans));
        }

        for row in &table.rows {
            self.emit_table_row(&prefix, row, &col_widths, &table.alignments, None);
        }
    }

    fn emit_table_row(
        &mut self,
        prefix: &[Span<'static>],
        row: &[Vec<Span<'static>>],
        col_widths: &[usize],
        alignments: &[Alignment],
        extra_style: Option<Style>,
    ) {
        let mut line_spans = prefix.to_vec();
        for (i, &col_width) in col_widths.iter().enumerate() {
            if i > 0 {
                line_spans.push(Span::styled(" │ ", self.styles.table_border));
            }
            let empty = Vec::new();
            let cell = row.get(i).unwrap_or(&empty);
            let clipped = clip_spans(cell, col_width, extra_style);
            let used = spans_width(&clipped);
            let pad = col_width.saturating_sub(used);
            let align = alignments.get(i).copied().unwrap_or(Alignment::None);
            let (left_pad, right_pad) = match align {
                Alignment::Right => (pad, 0),
                Alignment::Center => (pad / 2, pad - pad / 2),
                Alignment::Left | Alignment::None => (0, pad),
            };
            if left_pad > 0 {
                line_spans.push(Span::raw(" ".repeat(left_pad)));
            }
            line_spans.extend(clipped);
            if right_pad > 0 {
                line_spans.push(Span::raw(" ".repeat(right_pad)));
            }
        }
        self.lines.push(Line::from(line_spans));
    }

    fn continuation_prefix(&self) -> Vec<Span<'static>> {
        let mut prefix = Vec::new();
        for ctx in &self.indent_stack {
            prefix.extend(ctx.prefix.clone());
        }
        prefix
    }
}

fn heading_level_num(level: HeadingLevel) -> usize {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

fn shrink_columns(widths: &mut [usize], budget: usize) {
    while widths.iter().sum::<usize>() > budget {
        let Some((idx, &max_w)) = widths.iter().enumerate().max_by_key(|&(_, w)| w) else {
            break;
        };
        if max_w <= 1 {
            break;
        }
        widths[idx] -= 1;
    }
}

fn clip_spans(
    spans: &[Span<'static>],
    max_width: usize,
    extra_style: Option<Style>,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut used = 0;
    for span in spans {
        let style = extra_style.map_or(span.style, |extra| span.style.patch(extra));
        let mut chunk = String::new();
        for grapheme in span.content.graphemes(true) {
            let gw = grapheme.width();
            if used + gw > max_width {
                if !chunk.is_empty() {
                    out.push(Span::styled(chunk, style));
                }
                return out;
            }
            chunk.push_str(grapheme);
            used += gw;
        }
        if !chunk.is_empty() {
            out.push(Span::styled(chunk, style));
        }
    }
    out
}

/// Wrap styled spans into display-width-bounded `Line`s without splitting graphemes.
///
/// For prose (`preserve_whitespace = false`), prefers breaking at whitespace boundaries.
/// For code (`preserve_whitespace = true`), breaks strictly at grapheme boundaries.
fn wrap_styled_line(
    spans: Vec<Span<'static>>,
    continuation: &[Span<'static>],
    width: usize,
    preserve_whitespace: bool,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    if spans.is_empty() {
        return vec![Line::default()];
    }
    if spans_width(&spans) <= width {
        return vec![Line::from(spans)];
    }

    // Flatten into (grapheme, style, width) tokens so wrapping works seamlessly across spans.
    let mut tokens: Vec<(&str, Style, usize)> = Vec::new();
    for span in &spans {
        for grapheme in span.content.graphemes(true) {
            tokens.push((grapheme, span.style, grapheme.width()));
        }
    }

    let cont_width = spans_width(continuation);
    let cont_prefix = if cont_width < width {
        continuation.to_vec()
    } else {
        Vec::new()
    };
    let cont_prefix_width = spans_width(&cont_prefix);

    let mut lines = Vec::new();
    let mut idx = 0;
    let mut is_first = true;

    while idx < tokens.len() {
        let mut line_spans: Vec<Span<'static>> = if is_first {
            Vec::new()
        } else {
            cont_prefix.clone()
        };
        let start_col = if is_first { 0 } else { cont_prefix_width };
        let mut col = start_col;
        let line_start = idx;
        let mut last_space: Option<usize> = None;

        while idx < tokens.len() {
            let (g, _, gw) = tokens[idx];
            if !preserve_whitespace && g.chars().all(char::is_whitespace) {
                last_space = Some(idx);
            }
            if col > start_col && col + gw > width {
                break;
            }
            col += gw;
            idx += 1;
        }

        let end = if idx < tokens.len() && !preserve_whitespace {
            if let Some(space_idx) = last_space.filter(|&s| s > line_start) {
                idx = space_idx + 1;
                // Skip additional spaces at wrap boundary.
                while idx < tokens.len() && tokens[idx].0.chars().all(char::is_whitespace) {
                    idx += 1;
                }
                space_idx
            } else {
                idx
            }
        } else {
            idx
        };

        // Ensure forward progress even if a single grapheme exceeds width.
        if end == line_start && idx == line_start {
            idx += 1;
            push_tokens(&mut line_spans, &tokens[line_start..idx]);
        } else {
            push_tokens(&mut line_spans, &tokens[line_start..end]);
        }
        lines.push(Line::from(line_spans));
        is_first = false;
    }

    if lines.is_empty() {
        lines.push(Line::default());
    }
    lines
}

fn push_tokens(out: &mut Vec<Span<'static>>, tokens: &[(&str, Style, usize)]) {
    let mut current_style: Option<Style> = None;
    let mut buf = String::new();
    for &(g, style, _) in tokens {
        if current_style == Some(style) {
            buf.push_str(g);
        } else {
            if let Some(prev) = current_style.replace(style) {
                out.push(Span::styled(std::mem::take(&mut buf), prev));
            }
            buf.push_str(g);
        }
    }
    if let Some(style) = current_style {
        out.push(Span::styled(buf, style));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_lines(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn renders_headings_and_inline_formatting() {
        let md = "# Heading 1\n\n## Heading 2\n\nHello **bold** *italic* ~~old~~ `code`";
        let lines = render_markdown(md, 60, MarkdownStyles::new(true));
        let text = plain_lines(&lines);
        assert_eq!(
            text,
            vec![
                "# Heading 1",
                "",
                "## Heading 2",
                "",
                "Hello bold italic old code",
            ]
        );
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        let inline = &lines[4].spans;
        assert!(
            inline
                .iter()
                .any(|s| s.content == "bold" && s.style.add_modifier.contains(Modifier::BOLD))
        );
        assert!(
            inline
                .iter()
                .any(|s| s.content == "italic" && s.style.add_modifier.contains(Modifier::ITALIC))
        );
        assert!(
            inline
                .iter()
                .any(|s| s.content == "old" && s.style.add_modifier.contains(Modifier::CROSSED_OUT))
        );
        assert!(
            inline
                .iter()
                .any(|s| s.content == "code" && s.style.fg == Some(Color::Cyan))
        );
    }

    #[test]
    fn respects_no_color_mode() {
        let md = "# Title\n\n> quote with `code`";
        let lines = render_markdown(md, 60, MarkdownStyles::new(false));
        for line in &lines {
            for span in &line.spans {
                assert_eq!(span.style.fg, None);
            }
        }
        assert!(
            lines[0].spans[0]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn renders_links_without_duplicating_bare_urls() {
        let md = "See [docs](https://example.com) and <https://example.com>.";
        let lines = render_markdown(md, 80, MarkdownStyles::new(true));
        assert_eq!(
            plain_lines(&lines),
            vec!["See docs (https://example.com) and https://example.com."]
        );
        let spans = &lines[0].spans;
        assert!(
            spans
                .iter()
                .any(|s| s.content == "docs" && s.style.add_modifier.contains(Modifier::UNDERLINED))
        );
    }

    #[test]
    fn renders_lists_with_wrapping_and_task_markers() {
        let md =
            "- [x] First item that wraps cleanly across lines\n- [ ] Second\n\n1. Alpha\n2. Beta";
        let lines = render_markdown(md, 24, MarkdownStyles::new(true));
        let text = plain_lines(&lines);
        assert!(text[0].starts_with("- [x] First item"));
        assert!(text[1].starts_with("  "));
        assert!(text.iter().any(|l| l == "- [ ] Second"));
        assert!(text.iter().any(|l| l == "1. Alpha"));
        assert!(text.iter().any(|l| l == "2. Beta"));
    }

    #[test]
    fn renders_fenced_code_blocks_preserving_indentation() {
        let md = "```rust\nfn main() {\n    println!(\"hi\");\n}\n```";
        let lines = render_markdown(md, 40, MarkdownStyles::new(true));
        assert_eq!(
            plain_lines(&lines),
            vec![
                "─── rust",
                "  fn main() {",
                "      println!(\"hi\");",
                "  }",
            ]
        );
    }

    #[test]
    fn renders_blockquotes_and_horizontal_rules() {
        let md = "> quoted line that is long enough to wrap\n\n---";
        let lines = render_markdown(md, 20, MarkdownStyles::new(true));
        let text = plain_lines(&lines);
        assert!(text[0].starts_with("> quoted"));
        assert!(text[1].starts_with("> "));
        assert!(text.last().is_some_and(|l| l.chars().all(|c| c == '─')));
    }

    #[test]
    fn renders_gfm_tables_with_alignment_and_cjk() {
        let md = "| Name | Score |\n| :--- | ---: |\n| Alice | 100 |\n| 你好 | 7 |";
        let lines = render_markdown(md, 40, MarkdownStyles::new(true));
        let text = plain_lines(&lines);
        assert_eq!(text.len(), 4);
        assert!(text[0].contains("Name") && text[0].contains("Score"));
        assert!(text[1].contains("─┼─"));
        assert!(text[2].contains("Alice") && text[2].contains("100"));
        assert!(text[3].contains("你好") && text[3].contains("    7"));
    }

    #[test]
    fn wraps_cjk_and_combining_graphemes_without_splitting() {
        let md = "你好e\u{301}世界";
        let lines = render_markdown(md, 4, MarkdownStyles::new(true));
        assert_eq!(plain_lines(&lines), vec!["你好", "e\u{301}世", "界"]);
    }

    #[test]
    fn stream_collector_is_newline_gated_and_handles_open_fences() {
        let styles = MarkdownStyles::new(true);
        let mut collector = MarkdownStreamCollector::default();
        collector.push_delta("```rust\nlet x = ");
        let mid = plain_lines(&collector.render(40, styles));
        assert_eq!(mid, vec!["─── rust", "  let x = "]);

        collector.push_delta("42;\n```\nDone **now**\n");
        let final_lines = collector.render(40, styles);
        assert_eq!(
            plain_lines(&final_lines),
            vec!["─── rust", "  let x = 42;", "", "Done now"]
        );
        assert!(
            final_lines[3]
                .spans
                .iter()
                .any(|s| s.content == "now" && s.style.add_modifier.contains(Modifier::BOLD))
        );
    }
}
