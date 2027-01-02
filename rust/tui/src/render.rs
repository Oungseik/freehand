mod myanmar;

use std::{collections::HashSet, ops::Range};

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Position, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Text},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use ratatui_textarea::{DataCursor, TextArea};
use tui_markdown::{Options, StyleSheet};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    Entry,
    input::{Clipboard, Kind, Menu, Snapshot, State, ToolId},
    output::Gutter,
};

#[derive(Clone, Copy)]
struct Palette {
    accent: Color,
    prompt_bg: Color,
    prompt_fg: Color,
    dim: Color,
    rule: Color,
    shell: Color,
    code: Color,
    ok: Color,
    error: Color,
    warning: Color,
}

impl Palette {
    fn resolve(name: &str) -> Self {
        let light = name == "light"
            || (name != "dark"
                && std::env::var("COLORFGBG")
                    .is_ok_and(|s| matches!(s.rsplit(';').next(), Some("7" | "15"))));
        let color = |dark, day| Color::from_u32(if light { day } else { dark });
        Self {
            accent: color(0xa48bff, 0x6b3ff2),
            prompt_bg: color(0x2c2843, 0xeeeaff),
            prompt_fg: color(0xeeeaff, 0x2c2843),
            dim: color(0x9c9ca1, 0x66666b),
            rule: color(0x55555c, 0xb4b4ae),
            shell: color(0xff4d8d, 0xd92a5e),
            code: color(0x8fb6ff, 0x2a5fd1),
            ok: color(0x5cc98b, 0x1a7f37),
            error: color(0xff6b6b, 0xcf222e),
            warning: color(0xf2b84b, 0x8f5f00),
        }
    }
}

impl StyleSheet for Palette {
    fn heading(&self, _: u8) -> Style {
        Style::new().bold().fg(self.accent)
    }
    fn heading_marker(&self, _: u8) -> &str {
        ""
    }
    fn code(&self) -> Style {
        Style::new().fg(self.code)
    }
    fn link(&self) -> Style {
        Style::new().fg(self.code).underlined()
    }
    fn blockquote(&self) -> Style {
        Style::new().italic().fg(self.dim)
    }
}

fn inset(area: Rect, horizontal: u16) -> Rect {
    area.inner(Margin {
        horizontal,
        vertical: 0,
    })
}

fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(area.x, area.y.saturating_add(offset), area.width, 1).intersection(area)
}

fn input_cursor(area: Rect, col: usize, row: usize) -> Option<Position> {
    // Both inputs have a right margin for the caret after a completely full line.
    (col <= usize::from(area.width) && row < usize::from(area.height))
        .then(|| Position::new(area.x + col as u16, area.y + row as u16))
}

fn editor_size(editor: &TextArea, available: u16, previous_width: u16) -> (u16, u16) {
    use ratatui::{buffer::Buffer, widgets::Widget};

    // TextArea wraps by scalar. An emoji presentation selector can make a
    // one-cell scalar into a two-cell glyph. Leave room for the extra cells.
    let extra = editor
        .lines()
        .iter()
        .filter(|line| line.len() >= usize::from(available) || line.contains('\t'))
        .map(|line| {
            let selectors = line.matches('\u{fe0f}').count();
            // Crossing a tab stop can expand a single extra cell to a full tab.
            if line.contains('\t') {
                selectors * usize::from(editor.tab_length())
            } else {
                selectors
            }
        })
        .max()
        .unwrap_or(0)
        .min(usize::from(available.div_ceil(2)));
    let width = available - extra as u16;
    if editor.lines().len() >= 10 {
        return (width, 10);
    }
    // Use the editor's actual soft breaks, not a second wrap algorithm. Its
    // map is refreshed on edits, but a new width is applied only on render.
    if previous_width != width && !editor.is_empty() {
        let area = Rect::new(0, 0, width, 1);
        editor.render(area, &mut Buffer::empty(area));
    }
    // Rows beyond the end map to the last display row.
    let last = editor.screen_to_data(9, 0);
    let count = (0..9)
        .take_while(|&i| editor.screen_to_data(i, 0) != last)
        .count();
    (width, count as u16 + 1)
}

fn editor_cursor(frame: &mut Frame, area: Rect, editor: &mut TextArea) -> Option<Position> {
    let caret = editor.screen_cursor();
    let top = usize::from(editor.scroll_offset().0);
    let mut pos = input_cursor(area, caret.col, caret.row.checked_sub(top)?)?;
    let selection = editor.selection_range().filter(|(a, b)| a < b);
    let highlight = editor.selection_style();
    let tab = u16::from(editor.tab_length().max(1));
    let mut previous = None;
    for y in 0..area.height {
        let index = top + usize::from(y);
        let start = editor.screen_to_data(index, 0);
        if previous == Some(start) {
            break;
        }
        previous = Some(start);
        let DataCursor(line, mut at) = start;
        let text = &editor.lines()[line];
        if text.is_ascii() || (index != caret.row && !text.contains('\u{fe0f}')) {
            continue;
        }
        // TextArea puts the scalar under the caret in its own span. That can
        // split a glyph and shift later cells. Preserve the editor's soft
        // breaks, including conjuncts crossing a row boundary.
        let DataCursor(_, end) = editor.screen_to_data(index, usize::MAX);
        let fragment: String = text.chars().take(end).skip(at).collect();
        if !fragment.graphemes(true).any(|g| g.chars().nth(1).is_some()) {
            continue;
        }
        let row = row(area, y);
        frame.render_widget(Clear, row);
        let buf = frame.buffer_mut();
        let mut x = row.x;
        if index == caret.row {
            pos.x = x;
        }
        for glyph in fragment.graphemes(true) {
            let next = at + glyph.chars().count();
            let selected = selection.is_some_and(|(a, b)| a < (line, next) && (line, at) < b);
            let style = if selected { highlight } else { Style::new() };
            if glyph == "\t" {
                let width = (tab - (x - row.x) % tab).min(row.right() - x);
                buf.set_style(Rect::new(x, row.y, width, 1), style);
                x += width;
            } else {
                (x, _) = buf.set_stringn(x, row.y, glyph, usize::from(row.right() - x), style);
            }
            if index == caret.row && next <= editor.cursor().1 {
                pos.x = x;
            }
            at = next;
        }
    }
    Some(pos)
}

fn pair(frame: &mut Frame, area: Rect, left: Line, right: Line) {
    if left.width() + right.width() + 2 <= usize::from(area.width) {
        frame.render_widget(right.right_aligned(), area);
    }
    frame.render_widget(left, area);
}

fn compact(text: &str, max: u16) -> String {
    let max = usize::from(max);
    if text.width() <= max {
        return text.to_owned();
    }
    let mut start = text.len();
    let mut width = 1;
    for (i, c) in text.char_indices().rev() {
        width += unicode_width::UnicodeWidthChar::width(c).unwrap_or_default();
        if width > max {
            break;
        }
        start = i;
    }
    format!("…{}", &text[start..])
}

fn welcome(frame: &mut Frame, area: Rect, state: &State, p: Palette) {
    // The braille mark and sunset palette come from FreeHand's brand.py and style.py.
    const MARK: [&str; 6] = ["   ⢰⠋⢳", "   ⢸ ⡼", "   ⣼⠞⠁", "⣠⠴⠚⣇⣠⠤⠖⠒⠂", " ⡴⢋⡇", " ⢧⡼"];
    const COLORS: [u32; 6] = [0xff8a2a, 0xff4a4a, 0xff4d8d, 0xd43dd0, 0x7a4dff, 0x3a78ff];
    let view = &state.view;
    let logo = area.width >= 45 && area.height >= 12;
    let mut lines = Vec::new();
    let version = concat!("  v", env!("CARGO_PKG_VERSION"));
    if logo {
        lines.push(Line::default());
        lines.push(Line::from(vec!["Freehand".bold(), version.fg(p.dim)]));
        lines.push(Line::from("Give the model a freehand!").italic().fg(p.dim));
        lines.push(Line::default());
    }
    if let Some(path) = &view.trust {
        lines.push(Line::from("Trust this folder?").bold().fg(p.accent));
        lines.push(Line::raw(path.as_str()));
    } else {
        lines.push(Line::from(vec![
            view.model.as_str().fg(p.accent),
            format!("   {}", view.effort).fg(p.dim),
        ]));
        lines.push(Line::from("ChatGPT · WebSocket").fg(p.dim));
    }
    if logo {
        for (line, (mark, color)) in lines.iter_mut().zip(MARK.into_iter().zip(COLORS)) {
            line.spans
                .insert(0, format!("{mark:<12}").fg(Color::from_u32(color)));
        }
    }
    lines.push(Line::default());
    if view.trust.is_some() && logo {
        lines.push(Line::raw(
            "Trust loads project instructions, skills and commands.",
        ));
        lines.push(Line::raw("Choose No to skip them and continue."));
        lines.push(Line::default());
    } else if view.trust.is_some() {
        lines.push(Line::raw(
            "Trust loads local instructions, skills and commands.",
        ));
    } else if area.height >= 16 && area.width >= 45 && view.warning.is_none() {
        for (key, help) in [
            ("/", "Commands"),
            ("@", "Mention a file"),
            ("!", "Run a shell command"),
        ] {
            lines.push(Line::from(vec![
                format!(" {key}   ").fg(p.accent).bold(),
                help.fg(p.dim),
            ]));
        }
        lines.push(Line::default());
    }
    lines.push(Line::from(vec![
        "No sandbox".fg(p.warning),
        "   Bash runs as you.".fg(p.dim),
    ]));
    if let Some(warning) = &view.warning
        && view.trust.is_none()
    {
        if area.height > 16 {
            lines.push(Line::default());
        }
        lines.extend(
            Text::raw(warning.as_str())
                .lines
                .into_iter()
                .map(|line| line.fg(p.warning)),
        );
    }
    let panel = inset(area, area.width.saturating_sub(64) / 2);
    let widget = Paragraph::new(lines).wrap(Wrap { trim: false });
    let top = area
        .height
        .saturating_sub(widget.line_count(panel.width) as u16)
        / 3;
    frame.render_widget(
        widget,
        Rect {
            y: panel.y + top,
            height: panel.height - top,
            ..panel
        },
    );
}

fn reply(text: &str, p: Palette, width: u16) -> Text<'_> {
    let options = Options::new(p).table_width(width);
    tui_markdown::from_str_with_options(text, &options)
}

fn wrapped<'a>(text: impl Into<Text<'a>>) -> Paragraph<'a> {
    Paragraph::new(text).wrap(Wrap { trim: false })
}

// Keep a cell between the rule and the prompt. Reclaim the right inset in
// narrow panes so even an image label can fit on one row.
fn prompt_columns(width: u16) -> Range<u16> {
    2..width - u16::from(width >= 24)
}

// Paint the full visible band, but return just the visible text area. A
// scrolled prompt may have one or both of its padding rows off screen.
fn prompt_band(frame: &mut Frame, area: Rect, p: Palette, first: bool, last: bool) -> Rect {
    let columns = prompt_columns(area.width);
    let buf = frame.buffer_mut();
    buf.set_style(area, Style::new().bg(p.prompt_bg).fg(p.prompt_fg));
    for y in area.y..area.bottom() {
        buf[(area.x, y)].set_symbol("▍").set_fg(p.accent);
    }
    Rect {
        x: area.x + columns.start,
        y: area.y + u16::from(first),
        width: columns.len() as u16,
        height: area
            .height
            .saturating_sub(u16::from(first) + u16::from(last)),
    }
}

#[derive(Default)]
struct Message<'a> {
    body: Text<'a>,
    gutter: Gutter,
    header: Option<ToolId>,
}

#[derive(Default)]
struct Widget<'a> {
    paragraph: Paragraph<'a>,
    header: Option<(ToolId, Line<'a>)>,
}

impl<'a> Message<'a> {
    fn widget(self) -> Widget<'a> {
        Widget {
            header: self
                .header
                .and_then(|id| self.body.lines.first().cloned().map(|line| (id, line))),
            paragraph: wrapped(self.body),
        }
    }

    fn plain(text: Text<'a>) -> Self {
        Self {
            body: text,
            ..Self::default()
        }
    }
}

fn tool<'a>(
    command: &'a str,
    description: &'a str,
    result: &'a str,
    id: Option<ToolId>,
    tools: &HashSet<ToolId>,
    p: Palette,
) -> Message<'a> {
    let expanded = id.is_none_or(|id| tools.contains(&id));
    let tail = result.lines().next_back().unwrap_or_default();
    let success = tail.starts_with("[exit 0,") || tail == "[exit 0]";
    let failed = !success
        && (tail.starts_with("[exit ")
            || tail.starts_with("[killed")
            || tail.starts_with("bash:")
            || tail.starts_with("unknown tool ")
            || tail.contains("tool call failed"));
    let mut lines = vec![];
    let described = !description.is_empty() && description != command;
    if described {
        lines.push(Line::from(description.fg(p.dim)));
    }
    if expanded || !described || failed {
        for (i, line) in command.lines().enumerate() {
            let sign = if i == 0 { "$ " } else { "  " };
            lines.push(Line::from(vec![sign.fg(p.shell), line.fg(p.dim)]));
            if !expanded {
                break;
            }
        }
    }
    if expanded || failed {
        let skip = if expanded {
            0
        } else {
            result.lines().count().saturating_sub(6)
        };
        for line in result.lines().skip(skip) {
            let color = if line.starts_with("[exit ") || line.starts_with("[killed") {
                if failed { p.error } else { p.ok }
            } else {
                p.dim
            };
            lines.push(Line::from(vec!["│ ".fg(p.rule), line.fg(color)]));
        }
    } else if success && let Some(line) = lines.last_mut() {
        line.push_span("  ✓".fg(p.ok));
    }
    if let Some(header) = lines.first_mut() {
        if id.is_some() {
            let marker = if expanded { "▾ " } else { "▸ " };
            header.spans.insert(0, marker.fg(p.accent));
        } else if described {
            header.spans.insert(0, "$ ".fg(p.shell));
        }
    }
    Message {
        header: id,
        gutter: Gutter::Tool {
            first_span: if !described && id.is_some() { 2 } else { 1 },
        },
        body: lines.into(),
    }
}

fn image_labels(count: usize, width: usize) -> String {
    if count > (width + 1) / "[Image #1] ".len() {
        return format!("[{count} images]");
    }
    (1..=count)
        .map(|i| format!("[Image #{i}]"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn message<'a>(
    entry: &'a Entry,
    index: usize,
    p: Palette,
    width: u16,
    tools: &HashSet<ToolId>,
) -> Message<'a> {
    let text = match entry {
        Entry::User { text, images, .. } => {
            let mut body = Text::default();
            if *images > 0 {
                let labels = image_labels(*images, prompt_columns(width).len());
                body.push_line(Line::from(labels).fg(p.accent));
            }
            body.extend(text.lines());
            if body.lines.is_empty() {
                body.push_line("");
            }
            return Message {
                body: body.bold(),
                gutter: Gutter::Prompt,
                header: None,
            };
        }
        Entry::Assistant(text) => reply(text, p, width),
        Entry::Shell {
            command,
            description,
            result,
        }
        | Entry::Tool {
            command,
            description,
            result,
        } => {
            let id = matches!(entry, Entry::Tool { .. }).then_some(ToolId::History(index));
            return tool(command, description, result, id, tools, p);
        }
        Entry::Notice(text) => Text::raw(text.as_str()).fg(p.dim),
    };
    Message::plain(text)
}

fn conversation(frame: &mut Frame, area: Rect, state: &mut State, p: Palette) -> Option<Position> {
    if area.is_empty() {
        return None;
    }
    let scroll = &mut state.scroll;
    // Deltas may arrive between a draw and the next keystroke. Freeze what was
    // actually painted, including the logical table layout. Paragraph still
    // rewraps those lines to fit the current terminal during Visual mode.
    let mut follow = None;
    if let Some(output) = &scroll.output
        && !output.selecting()
    {
        let next = Snapshot {
            width: area.width,
            count: state.view.history.len(),
            stream: state.stream.clone(),
            running: state.running.clone(),
            expanded_tools: state.expanded_tools.clone(),
        };
        // Follow incoming content, not a resize or a manually expanded tool.
        if scroll.snapshot.as_ref().is_some_and(|old| {
            old.count != next.count || old.stream != next.stream || old.running != next.running
        }) {
            follow = output.tail_column();
        }
        scroll.snapshot = Some(next);
    }
    let (width, count, stream, running, tools) = match &scroll.snapshot {
        Some(s) => (s.width, s.count, &s.stream, &s.running, &s.expanded_tools),
        None => (
            area.width,
            state.view.history.len(),
            &state.stream,
            &state.running,
            &state.expanded_tools,
        ),
    };
    if scroll.widths != (area.width, width) {
        scroll.ends.clear();
        scroll.widths = (area.width, width);
    }
    // Only remeasure committed messages when the width or expansion changes.
    let mut total = scroll.ends.last().copied().unwrap_or(0);
    // Invalidate hidden rows too, but only build new ones while focused.
    if let Some(output) = scroll.output.as_mut().or(scroll.saved.as_mut()) {
        output.truncate(scroll.ends.len());
    }
    let history = &state.view.history[..count];
    for (i, entry) in history.iter().enumerate().skip(scroll.ends.len()) {
        let msg = message(entry, i, p, width, tools);
        let (columns, padding) = match msg.gutter {
            Gutter::Prompt => (prompt_columns(area.width), 2),
            _ => (0..area.width, 0),
        };
        let body_width = columns.len() as u16;
        if let Some(output) = &mut scroll.output {
            output.append(&msg.body, msg.gutter, columns);
        }
        total += wrapped(msg.body).line_count(body_width) + padding + 1;
        scroll.ends.push(total);
    }
    if let Some(index) = scroll.jump.take() {
        let mut start = scroll.ends[..index.min(history.len())]
            .last()
            .copied()
            .unwrap_or(0);
        // Keep the top of the band in view unless it would hide the first
        // prompt text row. Attachment labels can themselves wrap.
        if let Some(Entry::User { images, text, .. }) = history.get(index) {
            let labels = if *images > 0 && !text.is_empty() {
                let width = prompt_columns(area.width).len();
                wrapped(image_labels(*images, width)).line_count(width as u16)
            } else {
                0
            };
            start += (2 + labels).saturating_sub(usize::from(area.height));
        }
        scroll.top = Some(start);
    }
    let mut live = Vec::new();
    for msg in [
        (!stream.is_empty()).then(|| Message::plain(reply(stream, p, width))),
        running.as_ref().map(|job| {
            let id = job.output.as_ref().map(|_| ToolId::Running);
            tool(&job.command, &job.description, &job.tail, id, tools, p)
        }),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(output) = &mut scroll.output {
            output.append(&msg.body, msg.gutter, 0..area.width);
        }
        let widget = msg.widget();
        total += widget.paragraph.line_count(area.width) + 1;
        scroll.ends.push(total);
        live.push(widget);
    }
    // In very short panes, show the last text row rather than only the
    // message spacer and (for a prompt) bottom padding.
    let ends_in_prompt = live.is_empty() && matches!(history.last(), Some(Entry::User { .. }));
    let min_tail = if ends_in_prompt { 3 } else { 2 };
    scroll.bottom = total.saturating_sub(usize::from(area.height).max(min_tail));
    scroll.page = area.height.saturating_sub(2).max(1) as isize;
    if follow.is_some() {
        scroll.top = None;
    }
    let mut top = scroll.top.unwrap_or(scroll.bottom).min(scroll.bottom);
    if let Some(output) = &mut scroll.output {
        top = output
            .viewport(top, area.height.into(), follow)
            .min(scroll.bottom);
        scroll.top = Some(top);
    } else if top == scroll.bottom {
        scroll.top = None;
    }
    // Exclude the final message spacer and any unused space below the conversation.
    scroll.body = Rect {
        height: total.saturating_sub(top + 1).min(area.height.into()) as u16,
        ..area
    };
    let first = scroll.ends.partition_point(|&end| end <= top);
    let mut position = scroll.ends[..first].last().copied().unwrap_or(0);
    for (i, &end) in scroll.ends.iter().enumerate().skip(first) {
        let start = position;
        let height = end - start;
        position = end;
        let offset = start.saturating_sub(top);
        if offset >= usize::from(area.height) {
            break;
        }
        let mut skipped = top.saturating_sub(start);
        let lines = height
            .saturating_sub(1 + skipped)
            .min(usize::from(area.height) - offset);
        let mut bounds = Rect::new(area.x, area.y + offset as u16, area.width, lines as u16);
        let msg = if let Some(entry) = history.get(i) {
            let msg = message(entry, i, p, width, tools);
            if matches!(msg.gutter, Gutter::Prompt) {
                bounds = prompt_band(
                    frame,
                    bounds,
                    p,
                    skipped == 0,
                    skipped + lines + 1 == height,
                );
                skipped = skipped.saturating_sub(1);
                if state.kitty {
                    scroll.prompt_bodies.push(bounds);
                }
            }
            msg.widget()
        } else {
            std::mem::take(&mut live[i - history.len()])
        };
        if let Some((id, header)) = msg.header {
            // Only the visible, wrapped title toggles. Leave output and spacers alone.
            let rows = wrapped(header).line_count(area.width);
            let height = rows.saturating_sub(skipped).min(lines) as u16;
            if height > 0 {
                scroll.headers.push((Rect { height, ..bounds }, id));
            }
        }
        frame.render_widget(msg.paragraph.scroll((skipped as u16, 0)), bounds);
    }
    let cursor = scroll
        .output
        .as_ref()
        .and_then(|output| output.paint(frame, area, top));
    scroll.cursor_tool = cursor.and_then(|pos| scroll.tool_at(pos));
    // Live text can grow before the next draw; only committed offsets are stable.
    scroll.ends.truncate(history.len());
    cursor
}

fn file_preview(m: &Menu) -> Option<&freehand_core::RestorePreview> {
    if let Kind::Confirm { actions, .. } = &m.kind
        && let Some(crate::Action::Rewind { files, .. }) = actions.first()
    {
        return files.as_ref();
    }
    None
}

fn menu_row_height(m: &Menu) -> usize {
    if matches!(m.kind, Kind::Sessions { .. })
        && m.options.iter().any(|(_, detail)| !detail.is_empty())
    {
        2
    } else {
        1
    }
}

// Keep the selected title and ID in place while paging through a long match.
fn session_detail<'a>(text: &'a str, width: u16, page: &mut usize, p: Palette) -> Line<'a> {
    use ratatui::buffer::CellWidth;

    if crate::output::width(text) + 2 <= usize::from(width) {
        *page = 0;
        return Line::from(vec!["  ".into(), text.fg(p.dim)]);
    }
    let limit = usize::from(width.saturating_sub(4));
    let (mut start, mut used, mut current) = (0, 0, 0);
    let mut end = text.len();
    for (i, g) in text.grapheme_indices(true) {
        let cells = usize::from(g.cell_width());
        if used + cells > limit {
            if current == *page {
                end = i;
                break;
            }
            current += 1;
            start = i;
            used = 0;
        }
        used += cells;
    }
    *page = current;
    let left = if start > 0 { "← " } else { "  " };
    let right = if end < text.len() { " →" } else { "" };
    Line::from(vec![
        left.fg(p.accent),
        text[start..end].fg(p.dim),
        right.fg(p.accent),
    ])
}

fn menu(frame: &mut Frame, area: Rect, m: &mut Menu, p: Palette) -> Option<Position> {
    // Leave both choices visible while paging through the affected files.
    let total = file_preview(m).map_or(0, |f| f.files().len());
    let rows = total.min(usize::from(area.height.saturating_sub(3)));
    let pages = total.div_ceil(rows.max(1));
    if matches!(m.kind, Kind::Confirm { .. }) {
        m.page = m.page.min(pages.saturating_sub(1));
    }
    let mut page = m.page;
    let options = m.matches();
    let height = if area.height >= 3 {
        menu_row_height(m)
    } else {
        1
    };
    let room = (usize::from(area.height.saturating_sub(1)) - rows) / height;
    let start = m
        .selected
        .saturating_sub(room / 2)
        .min(options.len().saturating_sub(room));
    let title = match &m.kind {
        Kind::Commands => "Commands",
        Kind::Skills(_) => "Skills",
        Kind::Files(_) => "Files",
        Kind::Pick(cmd) if cmd == "rewind" => "Rewind to prompt",
        Kind::Pick(cmd) => cmd,
        Kind::Sessions { title, .. } => title,
        Kind::Confirm { title, .. } => title,
        Kind::Find => "Find in conversation",
        Kind::History => "Input history",
    };
    let hint = if matches!(m.kind, Kind::Confirm { .. }) {
        "↑↓ select   Enter confirm   Esc cancel"
    } else if matches!(m.kind, Kind::Sessions { .. }) {
        "↑↓ select   Enter resume   Esc close"
    } else if m.completing() {
        "↑↓ select   Tab complete   Esc close"
    } else {
        "↑↓ select   Enter choose   Esc close"
    };
    let suffix = if pages > 1 && rows > 0 {
        format!("  ← {}/{} →", m.page + 1, pages)
    } else {
        format!("  {}", m.query)
    };
    let heading = Line::from(vec![title.bold().fg(p.accent), suffix.into()]);
    let cursor = if !m.completing() && !matches!(m.kind, Kind::Confirm { .. }) {
        input_cursor(area, heading.width(), 0)
    } else {
        None
    };
    pair(frame, row(area, 0), heading, Line::from(hint).fg(p.dim));
    if options.is_empty() {
        frame.render_widget(Line::from("No matches").fg(p.dim), row(area, 1));
        return cursor;
    }
    if let Some(preview) = file_preview(m) {
        let files = preview.files().skip(rows * m.page).take(rows);
        for (i, (path, remove)) in files.enumerate() {
            let verb = if remove {
                "Delete   ".fg(p.warning)
            } else {
                "Restore  ".fg(p.dim)
            };
            let name = compact(&format!("{path:?}"), area.width.saturating_sub(11));
            let line = Line::from(vec!["  ".into(), verb, name.into()]);
            frame.render_widget(line, row(area, (i + 1) as u16));
        }
    }
    let label_width = options
        .iter()
        .map(|(_, (name, _))| name.width())
        .max()
        .unwrap_or(0)
        .min(28);
    for (i, (index, (name, detail))) in options.into_iter().skip(start).take(room).enumerate() {
        let active = m.selected == start + i;
        let prompt = if active { "› " } else { "  " };
        let mut line = Line::from(vec![prompt.fg(p.accent), name.replace('\n', " ").into()]);
        if let Kind::Sessions { ids, .. } = &m.kind {
            let y = (i * height + 1) as u16;
            if active {
                line = line.fg(p.accent).bold();
            }
            // Reserve space for the ID even when duplicate titles fill the row.
            // On narrow terminals keep the time and random suffix when possible.
            let slot = row(area, y);
            let id = compact(
                &ids[index],
                slot.width.saturating_sub(18).max(7).min(slot.width),
            );
            let width = slot.width.saturating_sub(id.width() as u16 + 1);
            frame.render_widget(line, Rect { width, ..slot });
            frame.render_widget(Line::from(id).right_aligned().fg(p.dim), slot);
            if height > 1 {
                let line = if active {
                    session_detail(detail, area.width, &mut page, p)
                } else {
                    Line::from(format!("  {detail}")).fg(p.dim)
                };
                frame.render_widget(line, row(area, y + 1));
            }
            continue;
        }
        if !detail.is_empty()
            && (!matches!(m.kind, Kind::Confirm { .. })
                || label_width + detail.width() + 5 <= usize::from(area.width))
        {
            line.push_span(" ".repeat(label_width.saturating_sub(name.width()) + 3));
            line.push_span(detail.replace('\n', " ").fg(p.dim));
        }
        if active {
            line = line.fg(p.accent).bold();
        }
        frame.render_widget(line, row(area, (i + rows + 1) as u16));
    }
    m.page = page;
    cursor
}

fn questions(frame: &mut Frame, area: Rect, q: &mut crate::questions::Pending, p: Palette) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let count = q.drafts.len();
    let review = q.current().is_none();
    let progress = if review {
        if header.width >= 14 {
            "Review answers"
        } else {
            "Review"
        }
        .into()
    } else if header.width < 15 {
        format!("Question {}/{}", q.at + 1, count)
    } else {
        format!("Question {} of {}", q.at + 1, count)
    };
    let label = if q.request.blocking {
        "Waiting for you"
    } else {
        "Answer when ready"
    };
    pair(
        frame,
        header,
        Line::from(progress).fg(p.accent).bold(),
        Line::from(label).fg(p.dim),
    );
    let mut lines = Vec::new();
    let mut end = 0;
    let mut missing = None;
    if let Some(question) = q.current() {
        let draft = &q.drafts[q.at];
        lines.push(Line::from(question.title.as_str()).bold());
        lines.push(Line::default());
        let typed = if draft.custom().is_empty() {
            "Type an answer…"
        } else {
            draft.custom()
        };
        for (i, option) in question
            .options
            .iter()
            .map(String::as_str)
            .chain([typed])
            .enumerate()
        {
            let number = if question.options.is_empty() {
                String::new()
            } else {
                format!("{}. ", i + 1)
            };
            let chosen = if draft.answer == freehand_core::questions::Answer::Choice(i) {
                " ✓"
            } else {
                ""
            };
            let line = if draft.selected == i {
                Line::from(format!("› {number}{option}{chosen}"))
                    .fg(p.accent)
                    .bold()
            } else {
                Line::from(format!("  {number}{option}{chosen}"))
            };
            lines.push(line);
            if draft.selected == i {
                end = wrapped(Text::from(lines.clone())).line_count(body.width);
            }
        }
    } else {
        for (i, (question, answer)) in q.answers().enumerate() {
            if i > 0 && body.height >= (count * 3 - 1) as u16 {
                lines.push(Line::default());
            }
            lines.push(Line::from(format!("{}. {}", i + 1, question.title)).bold());
            lines.push(if answer.is_empty() {
                missing.get_or_insert(i + 1);
                Line::from("   Not answered").fg(p.warning)
            } else {
                Line::from(format!("   → {answer}")).fg(p.accent)
            });
        }
    }
    let widget = wrapped(Text::from(lines));
    let max = (widget.line_count(body.width) as u16).saturating_sub(body.height);
    let top = if q.follow {
        (end as u16).saturating_sub(body.height)
    } else {
        q.top
    }
    .min(max);
    frame.render_widget(widget.scroll((top, 0)), body);
    q.top = top;
    let mut hint = if let Some(i) = missing {
        format!("Enter to #{i}")
    } else if review || count == 1 {
        "Enter send".into()
    } else if q.at + 1 == count {
        "Enter review".into()
    } else {
        "Enter next".into()
    };
    let navigate = if review {
        "← or # edit"
    } else if count > 1 {
        "←→ questions"
    } else if q.current().is_some_and(|q| !q.options.is_empty()) {
        "↑↓ choose or type"
    } else {
        "Ctrl-U clear"
    };
    let paging = match (top, max) {
        (_, 0) => "",
        (0, _) => "PgDn",
        _ if top == max => "PgUp",
        _ => "PgUp/Dn",
    };
    if max > 0 && footer.width < 19 {
        hint = format!("Enter {paging}");
    } else {
        for item in [paging, navigate, "F3 skip all", "Esc back"] {
            if !item.is_empty() && hint.width() + item.width() + 3 <= usize::from(footer.width) {
                hint.push_str(" · ");
                hint.push_str(item);
            }
        }
    }
    frame.render_widget(Line::from(hint).fg(p.dim), footer);
}

fn shortcuts(in_tmux: bool) -> [&'static str; 16] {
    [
        "Enter    Send          Alt-Enter    New line",
        "Ctrl-U   Delete back to start of line",
        "Ctrl-J/N Next in menu  Ctrl-K/P     Previous in menu",
        "↑ ↓      History       Ctrl-R       Search input",
        "Ctrl-K   Output        Ctrl-J       Back to input",
        "Shift-Tab Toggle panes · v/V select · y copy",
        "[ ]      Previous / next prompt in output",
        "Click    Focus pane    Drag         Select output",
        "gx       Open link     Ctrl-C twice Quit from output",
        "PgUp/Dn  Scroll        Wheel        Scroll three lines",
        "Ctrl-F   Find in chat  End          Jump to latest",
        "Tab/Enter Toggle tool under output cursor",
        "Ctrl-G   Open editor   Ctrl-V       Paste image",
        if in_tmux {
            "Alt-P    Model         Ctrl-H/J/K/L tmux panes"
        } else {
            "Alt-P    Model         Ctrl-L       Redraw"
        },
        "Esc Esc  Rewind with an empty draft",
        "Esc      Stop/close    Ctrl-D       Quit",
    ]
}

impl State {
    pub fn render(&mut self, frame: &mut Frame) {
        let mut cursor = self.layout(frame);
        self.scroll.joined.clear();
        if self.kitty {
            myanmar::kitty_cells(frame.buffer_mut(), &mut self.scroll, &mut cursor);
        }
        if let Some(pos) = cursor {
            frame.set_cursor_position(pos);
        }
    }

    fn layout(&mut self, frame: &mut Frame) -> Option<Position> {
        let mut cursor = None;
        self.scroll.body = Rect::default();
        self.scroll.input = Rect::default();
        self.scroll.headers.clear();
        self.scroll.prompt_bodies.clear();
        self.scroll.cursor_tool = None;
        let p = Palette::resolve(&self.view.theme);
        let area = frame.area();
        let image_row = u16::from(!self.images.is_empty());
        if area.width < 14 || area.height < 5 + image_row {
            frame.render_widget("Resize terminal", area);
            return None;
        }
        let canvas = inset(area, if area.width > 50 { 2 } else { 1 });
        if let Some(q) = self.questions.front_mut().filter(|q| q.open) {
            questions(frame, canvas, q, p);
            return None;
        }
        let width = usize::from(canvas.width - 2);
        let (editor_width, count) =
            editor_size(&self.editor, canvas.width - 2, self.scroll.editor_width);
        let input_height = count.min((area.height - 5 - image_row).max(1)) + 2 + image_row;
        // Don't let a short terminal or a multiline draft hide the preview.
        if (canvas.height < 11 || canvas.height < input_height + 6)
            && let Some(m) = &mut self.menu
            && matches!(m.kind, Kind::Confirm { .. } | Kind::Sessions { .. })
        {
            return menu(frame, canvas, m, p);
        }
        let top = row(canvas, 0);
        let cwd = compact(&self.view.cwd, top.width.saturating_sub(14));
        let head = Line::from(vec![
            "Freehand".bold().fg(p.accent),
            "   ".into(),
            cwd.fg(p.dim),
        ]);
        let id = self.view.id.rsplit('-').next().unwrap_or_default();
        pair(frame, top, head, Line::from(id).fg(p.dim));
        let footer = row(canvas, area.height - 1);
        if self.view.trust.is_some() {
            let content = Rect::new(canvas.x, canvas.y + 1, canvas.width, canvas.height - 3);
            welcome(frame, content, self, p);
            let choices = Line::from(vec![
                "[Y] ".fg(p.accent).bold(),
                "Trust    ".into(),
                "[N] ".fg(p.accent).bold(),
                if footer.width < 40 {
                    "Skip"
                } else {
                    "Continue without trust"
                }
                .into(),
            ]);
            frame.render_widget(choices.centered(), footer);
            return None;
        }
        let shortcuts = shortcuts(self.tmux_pane.is_some());
        let pop =
            self.menu
                .as_ref()
                .map_or(if self.shortcuts { shortcuts.len() } else { 0 }, |m| {
                    let preview = file_preview(m).map_or(0, |f| f.files().len());
                    (m.matches().len() * menu_row_height(m) + preview).clamp(1, 6) + 1
                });
        let popup_height = (pop as u16).min(area.height.saturating_sub(input_height + 3));
        let [_, body, activity, popup, input, _] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length(popup_height),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .areas(canvas);
        if self.view.history.is_empty()
            && self.stream.is_empty()
            && self.running.is_none()
            && self.scroll.output.is_none()
        {
            if self.menu.is_none() && !self.shortcuts {
                welcome(frame, body, self, p);
            }
        } else {
            cursor = conversation(frame, body, self, p);
        }
        if let Some(m) = &mut self.menu {
            cursor = menu(frame, popup, m, p);
        } else if self.shortcuts {
            for (i, line) in shortcuts.into_iter().enumerate() {
                frame.render_widget(Line::from(line).fg(p.dim), row(popup, i as u16));
            }
        }
        let shell = self.editor.lines()[0].starts_with('!');
        let accent = if shell { p.shell } else { p.accent };
        let block = Block::new()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(if shell { p.shell } else { p.rule });
        let inside = block.inner(input);
        self.scroll.input = inside;
        frame.render_widget(block, input);
        if !self.images.is_empty() {
            let labels = image_labels(self.images.len(), width);
            pair(
                frame,
                row(inside, 0),
                Line::from(format!("  {labels}")).fg(p.accent),
                Line::from("Backspace at start removes last image").fg(p.dim),
            );
        }
        frame.render_widget("› ".fg(accent).bold(), row(inside, image_row));
        let placeholder = if !self.images.is_empty() {
            "Add text"
        } else if self.busy.is_some() {
            "Send a follow-up…"
        } else if inside.width < 48 {
            "Ask anything"
        } else {
            "Ask anything   ·   / commands   ·   @ files"
        };
        self.editor.set_placeholder_text(placeholder);
        self.editor.set_placeholder_style(Style::new().fg(p.dim));
        self.editor.set_cursor_line_style(Style::new());
        self.editor.set_cursor_style(Style::new());
        let editor_area = Rect::new(
            inside.x + 2,
            inside.y + image_row,
            editor_width,
            inside.height.saturating_sub(image_row),
        );
        self.scroll.editor_width = editor_width;
        frame.render_widget(&self.editor, editor_area);
        let expanded = Rect {
            width: canvas.width - 2,
            ..editor_area
        };
        let caret = editor_cursor(frame, expanded, &mut self.editor);
        if self.scroll.output.is_none() && self.menu.as_ref().is_none_or(Menu::completing) {
            cursor = caret;
        }
        if let Some(q) = self.questions.front() {
            let hint = if activity.width >= 42 {
                "F2 answer · F3 skip"
            } else {
                "F2 · F3"
            };
            let title = if q.request.blocking && activity.width >= 60 {
                "Waiting · "
            } else {
                ""
            };
            let line = Line::from(vec![
                hint.bold().fg(p.accent),
                format!(
                    "   {title}{}",
                    q.current().map_or("Review answers", |item| &item.title)
                )
                .into(),
            ]);
            frame.render_widget(line, activity);
        } else if let Some(start) = self.busy {
            let elapsed = start.elapsed();
            let spinner = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
            let glyph = spinner[(elapsed.as_millis() / 90) as usize % spinner.len()];
            let label = if self.running.is_some() {
                "Running Bash"
            } else if self.stream.is_empty() {
                "Working"
            } else {
                "Writing"
            };
            let stop = if self.scroll.output.is_some() {
                "Ctrl-C stop"
            } else {
                "Esc stop"
            };
            let line = if let Some((since, wait, attempt)) = self.reconnect {
                let secs = wait
                    .saturating_sub(since.elapsed())
                    .as_millis()
                    .div_ceil(1000);
                let mut status = format!("{glyph}  Reconnecting");
                if secs > 0 {
                    status.push_str(&format!(" in {secs}s"));
                }
                let mut line = Line::from(status).fg(p.accent);
                if activity.width >= 48 {
                    line.push_span(format!(" · attempt {attempt}").fg(p.dim));
                }
                line
            } else {
                let secs = elapsed.as_secs();
                let timer = if secs < 60 {
                    format!("{secs}s")
                } else {
                    format!("{}m {:02}s", secs / 60, secs % 60)
                };
                let room = usize::from(activity.width).saturating_sub(timer.width());
                let mut prefix = format!("{glyph}  {label}   ");
                // Tighten spacing before pair drops the stop hint. Never clip the timer.
                if prefix.width() + stop.width() + 2 > room {
                    prefix = format!("{glyph} {label} ");
                }
                if prefix.width() > room {
                    prefix = format!("{glyph} ");
                }
                Line::from(vec![prefix.fg(p.accent), timer.fg(p.dim)])
            };
            pair(frame, activity, line, Line::from(stop).fg(p.dim));
        } else if self.scroll.top.is_some() && self.scroll.output.is_none() {
            frame.render_widget(
                Line::from("End   Jump to latest")
                    .right_aligned()
                    .fg(p.accent),
                activity,
            );
        }
        let hint = if let Some(task) = &self.clipboard {
            match task {
                Clipboard::Copy(_) => "Copying…",
                Clipboard::Image { .. } => "Reading clipboard…",
            }
        } else if let Some((_, msg)) = self.flash {
            if self.scroll.output.is_some() && msg.width() > usize::from(footer.width) {
                match msg {
                    "Copied to clipboard" => "Copied",
                    "No link under cursor" => "No link",
                    "Could not open link · xdg-open" => "Open failed",
                    _ => msg.split_once(" · ").map_or(msg, |(brief, _)| brief),
                }
            } else {
                msg
            }
        } else if let Some(output) = &self.scroll.output {
            match (output.selecting(), footer.width) {
                (true, ..=32) => "y copy",
                (true, _) => "y copy · Esc cancel",
                (false, ..=34) if self.scroll.cursor_tool.is_some() => "Tab toggle",
                (false, _) if self.scroll.cursor_tool.is_some() => "Tab/Enter toggle · i input",
                (false, ..=27) => "i input",
                (false, 28..=40) => "v select · i input",
                (false, 41..=51) => "hjkl move · v/V select · i input",
                (false, _) => "hjkl move · v/V select · gx open · i input",
            }
        } else if self.editor.lines()[0].starts_with("!!") {
            "Private shell"
        } else if shell {
            "Output shared with model"
        } else {
            "? shortcuts"
        };
        let mut left = if let Some(output) = &self.scroll.output {
            Line::from(output.mode()).bold().fg(p.accent)
        } else {
            Line::from(self.view.model.as_str()).fg(p.dim)
        };
        if self.view.fast && self.scroll.output.is_none() {
            left.push_span(" · Fast".fg(p.accent));
        }
        let meter = &self.view.meter;
        let mut right = Line::from(meter.as_str()).fg(p.dim);
        if left.width() + right.width() + 2 > usize::from(footer.width)
            && let Some((context, _)) = meter.split_once('·')
        {
            right = Line::from(context.trim()).fg(p.dim);
        }
        if self.flash.is_some()
            || self.scroll.output.is_some()
            || left.width() + hint.width() + right.width() + 5 <= usize::from(footer.width)
        {
            if left.width() + hint.width() + 3 <= usize::from(footer.width) {
                left.push_span(format!("   {hint}").fg(accent));
            } else if self.scroll.output.is_none() || self.flash.is_some() {
                left = Line::from(hint).fg(accent);
            }
        }
        if left.width() + right.width() + 14 < usize::from(footer.width)
            && let Some((ratio, _)) = meter.split_once("% context")
            && let Ok(value) = ratio.parse::<usize>()
        {
            let fill = (value.min(100) + 5) / 10;
            right
                .spans
                .insert(0, format!("{}  ", "━".repeat(10 - fill)).fg(p.rule));
            right.spans.insert(0, "━".repeat(fill).fg(p.accent));
        }
        pair(frame, footer, left, right);
        cursor
    }
}
