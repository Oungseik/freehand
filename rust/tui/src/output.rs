//! Read-only conversation navigation. Byte offsets are local to one layout;
//! bookmarks survive relayout. Soft wraps never become clipboard newlines.
use std::ops::Range;

use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers};
use linkify::{LinkFinder, LinkKind};
use ratatui::{
    Frame,
    buffer::CellWidth,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::Text,
};
use unicode_segmentation::UnicodeSegmentation;
use url::Url;

use crate::input::Effect;

#[derive(Default, Clone, Copy)]
pub(crate) enum Gutter {
    #[default]
    None,
    Prompt,
    // Each tool line contains one content span, plus a prompt, fold arrow or status.
    Tool {
        first_span: usize,
    },
}

struct MarkdownLink {
    label: Range<usize>,
    destination: Range<usize>,
}

enum Padding {
    Top,
    Bottom,
}

#[derive(Default)]
struct Row {
    bytes: Range<usize>,
    indent: usize,
    // Visual padding occupies a screen row but has no bytes or cursor stop.
    padding: Option<Padding>,
}

impl Row {
    fn padding(at: usize, edge: Padding) -> Self {
        Self {
            bytes: at..at,
            padding: Some(edge),
            ..Self::default()
        }
    }
}

// Messages before the cursor may fold. Even inside one message, reformatting a
// Markdown table can move a later line. Keep the line as well as its old offset.
struct Bookmark {
    message: usize,
    start: usize,
    line: String,
    column: usize,
}

#[derive(Default)]
pub(crate) struct Output {
    text: String,
    rows: Vec<Row>,
    links: Vec<MarkdownLink>,
    starts: Vec<usize>,
    // Message indices, not byte offsets, so a multiline prompt is one stop.
    prompts: Vec<usize>,
    restore: Option<Bookmark>,
    cursor: usize,
    initialized: bool,
    click: Option<(usize, usize)>,
    column: Option<usize>,
    anchor: Option<usize>,
    linewise: bool,
    pending: Option<char>,
}

// Ratatui hides tabs. Keep their bytes for copying, but never pass them to
// CellWidth (which expects control characters to have already been removed).
fn cells(grapheme: &str) -> usize {
    if grapheme == "\t" {
        0
    } else {
        usize::from(grapheme.cell_width())
    }
}

pub(super) fn width(text: &str) -> usize {
    text.graphemes(true).map(cells).sum()
}

// Paragraph's non-trimming word wrap can consume spaces between two display rows.
// Track the byte boundaries of the last complete word and the pending word without
// deleting those spaces from the logical line.
fn wrap(line: &str, limit: usize, mut emit: impl FnMut(Range<usize>)) {
    // A hidden tab after a wrap boundary cannot create another display row.
    let line = line.trim_end_matches('\t');
    let (mut start, mut end, mut word) = (0, 0, 0);
    let (mut used, mut spaces, mut letters) = (0, 0, 0);
    let mut in_word = false;
    for (i, g) in line.grapheme_indices(true) {
        if g == "\t" {
            continue;
        }
        let space = g == "\u{200b}" || (g != "\u{a0}" && g.chars().all(char::is_whitespace));
        let size = usize::from(g.cell_width());
        if (in_word && space) || (start == end && spaces + letters + size > limit) {
            used += spaces + letters;
            end = i;
            word = i;
            spaces = 0;
            letters = 0;
        }
        if used >= limit || (size > 0 && used + spaces + letters >= limit) {
            emit(start..end);
            start = end;
            for s in line[end..word].graphemes(true) {
                let w = cells(s);
                if used + w > limit {
                    break;
                }
                used += w;
                spaces -= w;
                start += s.len();
            }
            used = 0;
            if space && start == word {
                start = i + g.len();
                word = start;
                letters = 0;
                end = start;
                continue;
            }
            end = start;
        }
        in_word = !space;
        if space {
            spaces += size;
            word = i + g.len();
        } else {
            letters += size;
        }
    }
    if start < line.len() || line.is_empty() {
        emit(start..line.len());
    }
}

impl Output {
    pub fn message_count(&self) -> usize {
        self.starts.len()
    }

    pub fn reset_motion(&mut self) {
        self.clear_selection();
        self.column = None;
    }

    pub fn selecting(&self) -> bool {
        self.anchor.is_some()
    }

    pub fn mode(&self) -> &'static str {
        match (self.selecting(), self.linewise) {
            (false, _) => "NORMAL",
            (true, true) => "VISUAL LINE",
            (true, false) => "VISUAL",
        }
    }

    fn current_message(&self) -> Option<usize> {
        self.starts
            .partition_point(|&i| i <= self.cursor)
            .checked_sub(1)
    }

    fn adjacent_prompt(&self, next: bool) -> Option<usize> {
        let current = self.current_message()?;
        let index = if next {
            self.prompts.partition_point(|&i| i <= current)
        } else {
            self.prompts
                .partition_point(|&i| i < current)
                .checked_sub(1)?
        };
        self.prompts.get(index).copied()
    }

    fn bookmark(&self) -> Option<Bookmark> {
        let message = self.current_message()?;
        let line = self.line(self.cursor);
        Some(Bookmark {
            message,
            start: line.start - self.starts[message],
            column: self.cursor - line.start,
            line: self.text[line.start..=line.end].to_owned(),
        })
    }

    fn resolve(&self, mark: Bookmark) -> usize {
        let Some(&base) = self.starts.get(mark.message) else {
            return self.previous(self.rows[self.last()].bytes.end);
        };
        let end = self
            .starts
            .get(mark.message + 1)
            .copied()
            .unwrap_or(self.text.len());
        let message = &self.text[base..end];
        let same_line = |i: usize| i == 0 || message.as_bytes().get(i - 1) == Some(&b'\n');
        let start = if same_line(mark.start)
            && message
                .get(mark.start..)
                .is_some_and(|s| s.starts_with(&mark.line))
        {
            mark.start
        } else {
            message
                .match_indices(&mark.line)
                .map(|(i, _)| i)
                .filter(|&i| same_line(i))
                .min_by_key(|&i| i.abs_diff(mark.start))
                .unwrap_or(mark.start)
        };
        // A changing live line or a collapsed tool may no longer have this column.
        (base + start + mark.column).min(end - 1)
    }

    // Retain committed messages across frames, exactly as Scroll::ends does.
    pub fn truncate(&mut self, messages: usize) {
        if let Some(&start) = self.starts.get(messages) {
            // Visual mode freezes the logical text; only its screen rows change.
            if !self.selecting() && self.restore.is_none() && self.cursor >= start {
                self.restore = self.bookmark();
            }
            self.text.truncate(start);
            self.rows
                .truncate(self.rows.partition_point(|r| r.bytes.start < start));
            self.links.truncate(
                self.links
                    .partition_point(|link| link.destination.end <= start),
            );
            self.starts.truncate(messages);
            self.prompts
                .truncate(self.prompts.partition_point(|&i| i < messages));
        }
    }

    pub fn append(&mut self, body: &Text, gutter: Gutter, columns: Range<u16>) {
        if matches!(gutter, Gutter::Prompt) {
            self.prompts.push(self.starts.len());
            self.rows.push(Row::padding(self.text.len(), Padding::Top));
        }
        self.starts.push(self.text.len());
        for (n, line) in body.lines.iter().enumerate() {
            let (skip, take) = match gutter {
                Gutter::Tool { first_span } => (if n == 0 { first_span } else { 1 }, 1),
                _ => (0, usize::MAX),
            };
            let base = self.text.len();
            let mut underline = None;
            let mut label = None;
            let mut raw = String::new();
            let mut content = 0..0;
            for (i, span) in line.spans.iter().enumerate() {
                if i == skip {
                    content.start = raw.len();
                }
                let before = raw.len();
                raw.extend(
                    span.content
                        .chars()
                        .filter(|c| *c == '\t' || !c.is_control()),
                );
                // tui-markdown emits underlined label spans, " (", the underlined
                // destination and ")". Keep that association before soft wrapping.
                if span.style.add_modifier.contains(Modifier::UNDERLINED) {
                    underline.get_or_insert(base + before);
                    if let Some(label) = label.take() {
                        self.links.push(MarkdownLink {
                            label,
                            destination: base + before..base + raw.len(),
                        });
                    }
                } else {
                    label = underline
                        .take()
                        .filter(|_| span.content == " (")
                        .map(|start| start..base + before);
                }
                if i < skip.saturating_add(take) {
                    content.end = raw.len();
                }
            }
            self.text.push_str(&raw[content.clone()]);
            self.text.push('\n');
            wrap(&raw, columns.len(), |bytes| {
                let start = bytes.start.clamp(content.start, content.end);
                let end = bytes.end.clamp(content.start, content.end);
                self.rows.push(Row {
                    indent: usize::from(columns.start)
                        + width(&raw[bytes.start..start.max(bytes.start)]),
                    bytes: base + start - content.start..base + end - content.start,
                    ..Row::default()
                });
            });
        }
        let end = self.text.len();
        if matches!(gutter, Gutter::Prompt) {
            self.rows.push(Row::padding(end, Padding::Bottom));
        }
        self.rows.push(Row {
            bytes: end..end,
            ..Row::default()
        });
        self.text.push('\n');
    }

    fn row(&self, at: usize) -> usize {
        self.rows
            .partition_point(|r| r.bytes.start <= at)
            .saturating_sub(1)
    }

    fn last(&self) -> usize {
        self.rows
            .iter()
            .rposition(|r| !r.bytes.is_empty())
            .unwrap_or(0)
    }

    fn line(&self, at: usize) -> Range<usize> {
        let start = self.text[..at].rfind('\n').map_or(0, |i| i + 1);
        let end = at + self.text[at..].find('\n').unwrap_or(self.text.len() - at);
        start..end
    }

    fn web_link(&self, line: Range<usize>) -> Option<Url> {
        let idx = self
            .links
            .partition_point(|link| link.destination.end <= self.cursor);
        let target = if let Some(link) = self.links.get(idx).filter(|link| {
            link.label.contains(&self.cursor) || link.destination.contains(&self.cursor)
        }) {
            &self.text[link.destination.clone()]
        } else {
            let offset = self.cursor - line.start;
            LinkFinder::new()
                .kinds(&[LinkKind::Url])
                .links(&self.text[line])
                .find(|link| (link.start()..link.end()).contains(&offset))?
                .as_str()
        };
        let (scheme, _) = target.split_once("://")?;
        let url = Url::parse(target).ok()?;
        (matches!(url.scheme(), "http" | "https") && scheme.eq_ignore_ascii_case(url.scheme()))
            .then_some(url)
    }

    // The separator on an empty line is its only copyable character.
    fn whole_lines(&self, from: usize, to: usize) -> Range<usize> {
        let start = self.line(from).start;
        let end = self.line(to).end;
        start..end.max(start + 1)
    }

    fn previous(&self, at: usize) -> usize {
        self.text[..at]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self, at: usize) -> usize {
        at + self.text[at..].graphemes(true).next().map_or(0, str::len)
    }

    fn range(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        let start = anchor.min(self.cursor);
        let end = anchor.max(self.cursor);
        Some(if self.linewise {
            self.whole_lines(start, end)
        } else {
            start..self.next(end)
        })
    }

    fn clamp(&self, at: usize) -> usize {
        self.text
            .floor_char_boundary(at.min(self.text.len().saturating_sub(1)))
    }

    // Check the last content row before the live rows are rebuilt. A pending
    // click targets the old viewport and takes precedence over following.
    pub fn tail_column(&self) -> Option<usize> {
        let last = self.last();
        if self.click.is_some() || self.row(self.cursor) != last {
            return None;
        }
        let row = self.rows.get(last)?;
        Some(row.indent + width(&self.text[row.bytes.start..self.cursor]))
    }

    pub fn viewport(&mut self, top: usize, height: usize, follow: Option<usize>) -> usize {
        if self.rows.is_empty() {
            return top;
        }
        if let Some((row, col)) = self
            .click
            .take()
            .or_else(|| follow.map(|col| (self.last(), col)))
        {
            self.restore = None;
            self.cursor = self.at_column(row, col);
        } else if let Some(mark) = self.restore.take() {
            self.cursor = self.resolve(mark);
        } else if !self.initialized {
            let bottom = (top + height).min(self.rows.len());
            let visible = &self.rows[top.min(bottom)..bottom];
            let row = visible
                .iter()
                .rfind(|r| !self.text[r.bytes.clone()].trim().is_empty());
            self.cursor = row.map_or_else(|| self.at_column(top, 0), |r| r.bytes.start);
        }
        self.initialized = true;
        // A live tool tail or Markdown table may have changed since the last paint.
        self.cursor = self.clamp(self.cursor);
        if !self.selecting() {
            self.align_cursor();
        }
        self.anchor = self.anchor.map(|i| self.clamp(i));
        let row = self.row(self.cursor);
        top.min(row).max((row + 1).saturating_sub(height))
    }

    pub fn paint(&self, frame: &mut Frame, area: Rect, top: usize) -> Option<Position> {
        let mut cursor = None;
        let selection = self.range();
        let cursor_row = self.row(self.cursor);
        for (y, row) in self
            .rows
            .iter()
            .enumerate()
            .skip(top)
            .take(area.height.into())
        {
            if row.padding.is_some() {
                continue;
            }
            let screen_y = area.y + (y - top) as u16;
            let col = |offset: usize| {
                let offset = offset.clamp(row.bytes.start, row.bytes.end);
                (row.indent + width(&self.text[row.bytes.start..offset])).min(area.width.into())
                    as u16
            };
            if let Some(sel) = &selection {
                let x = col(sel.start);
                let mut end = col(sel.end);
                if row.bytes.is_empty() && sel.contains(&row.bytes.start) {
                    end = x + 1;
                }
                if end > x {
                    frame.buffer_mut().set_style(
                        Rect::new(area.x + x, screen_y, end - x, 1),
                        Style::new().reversed(),
                    );
                }
            }
            if y == cursor_row {
                cursor = Some(Position::new(
                    area.x + col(self.cursor).min(area.width - 1),
                    screen_y,
                ));
            }
        }
        cursor
    }

    pub fn vertical(&mut self, delta: isize) {
        self.pending = None;
        let Some(row) = self.rows.get(self.row(self.cursor)) else {
            return;
        };
        let col = *self
            .column
            .get_or_insert_with(|| row.indent + width(&self.text[row.bytes.start..self.cursor]));
        let mut target = self
            .row(self.cursor)
            .saturating_add_signed(delta)
            .min(self.last());
        if self.rows[target].padding.is_some() {
            target = if target == 0 {
                1
            } else {
                target.saturating_add_signed(delta.signum())
            };
        }
        self.cursor = self.at_column(target, col);
    }

    pub fn click(&mut self, row: usize, col: usize) {
        self.reset_motion();
        // The first click can focus output before its rows have been indexed.
        self.click = Some((row, col));
    }

    pub fn drag(&mut self, row: usize, col: usize) {
        let target = self.at_column(row, col);
        if target != self.cursor {
            self.anchor.get_or_insert(self.cursor);
            self.cursor = target;
        }
    }

    fn at_column(&self, y: usize, col: usize) -> usize {
        let Some(row) = self.rows.get(y) else {
            return self.cursor;
        };
        // A click or drag into padding stops at the prompt boundary, never
        // the separator after it. Use the same grapheme stops as a text hit.
        let (row, col) = match row.padding {
            Some(Padding::Top) => (&self.rows[y + 1], 0),
            Some(Padding::Bottom) => (&self.rows[y - 1], usize::MAX),
            None => (row, col),
        };
        let mut at = row.bytes.start;
        let mut x = row.indent;
        for (i, g) in self.text[row.bytes.clone()].grapheme_indices(true) {
            let size = cells(g);
            if size == 0 {
                continue;
            }
            at = row.bytes.start + i;
            x += size;
            if x > col {
                break;
            }
        }
        at
    }

    // Hidden tabs and spaces consumed by wrapping belong in a range spanning
    // them, but do not have cells of their own. Empty lines have a single stop.
    fn visible(&self, at: usize) -> bool {
        let row = &self.rows[self.row(at)];
        row.bytes.is_empty() || (at < row.bytes.end && cells(&self.text[at..self.next(at)]) > 0)
    }

    fn horizontal(&mut self, line: Range<usize>, right: bool) {
        let mut at = self.cursor;
        while right || at > line.start {
            at = if right {
                self.next(at)
            } else {
                self.previous(at)
            };
            if !line.contains(&at) {
                break;
            }
            if self.visible(at) {
                self.cursor = at;
                break;
            }
        }
    }

    fn align_cursor(&mut self) {
        if !self.visible(self.cursor) {
            let line = self.line(self.cursor);
            self.horizontal(line.clone(), true);
            if !self.visible(self.cursor) {
                self.horizontal(line, false);
            }
        }
    }

    fn word(&mut self, motion: char) {
        let class = |i| match self.text[i..].chars().next() {
            None => 0,
            Some(c) if c.is_whitespace() => 0,
            Some(c) if c.is_alphanumeric() || c == '_' => 1,
            _ => 2,
        };
        let mut i = self.cursor;
        if motion == 'b' {
            i = self.previous(i);
            while i > 0 && class(i) == 0 {
                i = self.previous(i);
            }
            while i > 0 && class(self.previous(i)) == class(i) {
                i = self.previous(i);
            }
        } else {
            if motion == 'w' {
                while class(i) != 0 && class(i) == class(self.next(i)) {
                    i = self.next(i);
                }
            }
            i = self.next(i);
            while i < self.text.len() && class(i) == 0 {
                i = self.next(i);
            }
            if i == self.text.len() {
                return;
            }
            if motion == 'e' {
                while class(self.next(i)) == class(i) {
                    i = self.next(i);
                }
            }
        }
        self.cursor = i;
    }

    // A small, same-line subset of vi…; pair delimiters nest, quotes do not.
    fn inside(&mut self, delimiter: char) {
        let (left, right) = match delimiter {
            '(' | ')' => ('(', ')'),
            '[' | ']' => ('[', ']'),
            '{' | '}' => ('{', '}'),
            '\'' | '"' | '`' => (delimiter, delimiter),
            _ => return,
        };
        let line = self.line(self.cursor);
        let mut stack = Vec::new();
        let mut escaped = false;
        for (offset, c) in self.text[line.clone()].char_indices() {
            let at = line.start + offset;
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == left && (left != right || stack.is_empty()) {
                stack.push(at);
            } else if c == right
                && let Some(start) = stack.pop()
                && (start..=at).contains(&self.cursor)
            {
                if start + 1 < at {
                    self.anchor = Some(start + 1);
                    self.cursor = self.previous(at);
                    self.linewise = false;
                }
                return;
            }
        }
    }

    fn clear_selection(&mut self) {
        self.anchor = None;
        self.linewise = false;
        self.pending = None;
    }

    pub fn key(&mut self, key: KeyEvent, jump: &mut Option<usize>) -> Effect {
        let pending = self.pending.take();
        if self.rows.is_empty()
            || key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Effect::None;
        }
        match key.code {
            Esc => self.clear_selection(),
            Char(c) if pending == Some('i') => self.inside(c),
            Char('j') | Down => self.vertical(1),
            Char('k') | Up => self.vertical(-1),
            code => {
                self.column = None;
                let line = self.line(self.cursor);
                match code {
                    Char('h') | Left => self.horizontal(line, false),
                    Char('l') | Right => self.horizontal(line, true),
                    Char('0') | Home => self.cursor = line.start,
                    Char('^') => {
                        self.cursor = self.text[line.clone()]
                            .find(|c: char| !c.is_whitespace())
                            .map_or(line.start, |i| line.start + i)
                    }
                    Char('$') => self.cursor = self.previous(line.end).max(line.start),
                    Char('g') if pending == Some('g') => self.cursor = 0,
                    Char(c @ ('[' | ']')) => {
                        if let Some(message) = self.adjacent_prompt(c == ']') {
                            self.cursor = self.starts[message];
                            *jump = Some(message);
                        }
                    }
                    Char('x') if pending == Some('g') && !self.selecting() => {
                        return Effect::OpenLink(self.web_link(line));
                    }
                    Char('G') | End => {
                        self.cursor = self.previous(self.rows[self.last()].bytes.end)
                    }
                    Char(c @ ('w' | 'e' | 'b')) => self.word(c),
                    Char(c @ ('v' | 'V')) => {
                        if self.selecting() && self.linewise == (c == 'V') {
                            self.clear_selection();
                        } else {
                            self.linewise = c == 'V';
                            self.anchor.get_or_insert(self.cursor);
                        }
                    }
                    Char('y') if self.selecting() || pending == Some('y') => {
                        let range = self
                            .range()
                            .unwrap_or_else(|| self.whole_lines(self.cursor, self.cursor));
                        self.clear_selection();
                        self.cursor = range.start;
                        self.align_cursor();
                        return Effect::Copy(self.text[range].to_owned());
                    }
                    Char(c @ ('g' | 'i' | 'y')) => self.pending = Some(c),
                    _ => (),
                }
                self.align_cursor();
            }
        }
        Effect::None
    }
}
