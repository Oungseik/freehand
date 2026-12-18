use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Text},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use tui_markdown::{Options, StyleSheet};
use unicode_width::UnicodeWidthStr;

use crate::{
    Entry,
    input::{Kind, Menu, State, ToolFolds, ToolId},
};

#[derive(Clone, Copy)]
struct Palette {
    accent: Color,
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

fn input_cursor(frame: &mut Frame, area: Rect, col: usize, row: usize) {
    // Both inputs have a right margin for the caret after a completely full line.
    if col <= usize::from(area.width) && row < usize::from(area.height) {
        frame.set_cursor_position((area.x + col as u16, area.y + row as u16));
    }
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

#[derive(Default)]
struct Message<'a> {
    paragraph: Paragraph<'a>,
    header: Option<(ToolId, Line<'a>)>,
}

impl<'a> Message<'a> {
    fn plain(text: Text<'a>) -> Self {
        Self {
            paragraph: wrapped(text),
            header: None,
        }
    }
}

fn tool<'a>(
    command: &'a str,
    description: &'a str,
    result: &'a str,
    id: Option<ToolId>,
    tools: &ToolFolds,
    p: Palette,
) -> Message<'a> {
    let expanded = id.is_none_or(|id| tools.expanded(id));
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
        header: id.zip(lines.first().cloned()),
        paragraph: wrapped(lines),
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
    tools: &ToolFolds,
) -> Message<'a> {
    let text = match entry {
        Entry::User(text, images) => {
            let mut text = Text::raw(text.as_str());
            if *images > 0 {
                let labels = image_labels(*images, width.saturating_sub(2).into());
                text.lines.insert(0, Line::from(labels).fg(p.accent));
            }
            if let Some(line) = text.lines.first_mut() {
                line.spans.insert(0, "› ".fg(p.accent));
            }
            text.bold()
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

fn conversation(frame: &mut Frame, area: Rect, state: &mut State, p: Palette) {
    if area.is_empty() {
        return;
    }
    let scroll = &mut state.scroll;
    if area.width != scroll.width {
        scroll.ends.clear();
        scroll.width = area.width;
    }
    // Only remeasure committed messages when the width or expansion changes.
    let history = &state.view.history;
    let mut total = scroll.ends.last().copied().unwrap_or(0);
    for (i, entry) in history.iter().enumerate().skip(scroll.ends.len()) {
        total += message(entry, i, p, area.width, &state.tools)
            .paragraph
            .line_count(area.width)
            + 1;
        scroll.ends.push(total);
    }
    if let Some(index) = scroll.jump.take() {
        scroll.top = Some(
            scroll.ends[..index.min(history.len())]
                .last()
                .copied()
                .unwrap_or(0),
        );
    }
    let live = [
        (!state.stream.is_empty()).then(|| Message::plain(reply(&state.stream, p, area.width))),
        state.running.as_ref().map(|job| {
            let id = job.output.as_ref().map(|_| ToolId::Running);
            tool(
                &job.command,
                &job.description,
                &job.tail,
                id,
                &state.tools,
                p,
            )
        }),
    ];
    let mut live = live.into_iter().flatten().collect::<Vec<_>>();
    for msg in &live {
        total += msg.paragraph.line_count(area.width) + 1;
        scroll.ends.push(total);
    }
    scroll.bottom = total.saturating_sub(usize::from(area.height));
    scroll.page = area.height.saturating_sub(2).max(1) as isize;
    let top = scroll.top.unwrap_or(scroll.bottom).min(scroll.bottom);
    if top == scroll.bottom {
        scroll.top = None;
    }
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
        let lines = height
            .saturating_sub(1 + top.saturating_sub(start))
            .min(usize::from(area.height) - offset);
        let bounds = Rect::new(area.x, area.y + offset as u16, area.width, lines as u16);
        let msg = if let Some(entry) = history.get(i) {
            message(entry, i, p, area.width, &state.tools)
        } else {
            std::mem::take(&mut live[i - history.len()])
        };
        let skipped = top.saturating_sub(start);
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
    // Live text can grow before the next draw; only committed offsets are stable.
    scroll.ends.truncate(history.len());
}

fn menu(frame: &mut Frame, area: Rect, m: &Menu, p: Palette) {
    let options = m.matches();
    let room = usize::from(area.height.saturating_sub(1));
    let start = m
        .selected
        .saturating_sub(room / 2)
        .min(options.len().saturating_sub(room));
    let title = match &m.kind {
        Kind::Commands => "Commands",
        Kind::Files(_) => "Files",
        Kind::Pick(cmd) if cmd == "rewind" => "Rewind to prompt",
        Kind::Pick(cmd) => cmd,
        Kind::Confirm { title, .. } => title,
        Kind::Find => "Find in conversation",
        Kind::History => "Input history",
    };
    let hint = if matches!(m.kind, Kind::Confirm { .. }) {
        "↑↓ select   Enter confirm   Esc cancel"
    } else if m.completing() {
        "↑↓ select   Tab complete   Esc close"
    } else {
        "↑↓ select   Enter choose   Esc close"
    };
    let heading = Line::from(vec![
        title.bold().fg(p.accent),
        format!("  {}", m.query).into(),
    ]);
    if !m.completing() && !matches!(m.kind, Kind::Confirm { .. }) {
        input_cursor(frame, area, heading.width(), 0);
    }
    pair(frame, row(area, 0), heading, Line::from(hint).fg(p.dim));
    if options.is_empty() {
        let label = if matches!(&m.kind,Kind::Pick(cmd) if cmd=="model") && !m.query.is_empty() {
            "Enter to use this model"
        } else {
            "No matches"
        };
        frame.render_widget(Line::from(label).fg(p.dim), row(area, 1));
        return;
    }
    let label_width = options
        .iter()
        .map(|(name, _)| name.width())
        .max()
        .unwrap_or(0)
        .min(28);
    for (i, (name, detail)) in options.into_iter().skip(start).take(room).enumerate() {
        let active = m.selected == start + i;
        let prompt = if active { "› " } else { "  " };
        let mut line = Line::from(vec![prompt.fg(p.accent), name.replace('\n', " ").into()]);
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
        frame.render_widget(line, row(area, i as u16 + 1));
    }
}

const SHORTCUTS: [&str; 11] = [
    "Enter    Send          Alt-Enter    New line",
    "Ctrl-U   Delete back to start of line",
    "Ctrl-J/N Next in menu  Ctrl-K/P     Previous in menu",
    "↑ ↓      History       Ctrl-R       Search input",
    "PgUp/Dn  Scroll        Wheel        Scroll three lines",
    "Ctrl-F   Find in chat  End          Jump to latest",
    "Click    Tool details  Ctrl-O       All tool details",
    "Ctrl-G   Open editor   Ctrl-V       Paste image",
    "Alt-P    Model         Ctrl-L       Redraw",
    "Esc Esc  Rewind with an empty draft",
    "Esc      Stop/close    Ctrl-D       Quit",
];

impl State {
    pub fn render(&mut self, frame: &mut Frame) {
        self.scroll.headers.clear();
        let p = Palette::resolve(&self.view.theme);
        let area = frame.area();
        let image_row = u16::from(!self.images.is_empty());
        if area.width < 14 || area.height < 5 + image_row {
            frame.render_widget("Resize terminal", area);
            return;
        }
        let canvas = inset(area, if area.width > 50 { 2 } else { 1 });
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
            return;
        }
        let width = usize::from(canvas.width - 2);
        let count = self
            .editor
            .lines()
            .iter()
            .take(10)
            .map(|line| line.width() / width + 1)
            .sum::<usize>()
            .min(10) as u16;
        let input_height = count.min((area.height - 5 - image_row).max(1)) + 2 + image_row;
        let pop = self
            .menu
            .as_ref()
            .map_or(if self.shortcuts { SHORTCUTS.len() } else { 0 }, |m| {
                m.matches().len().clamp(1, 6) + 1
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
        if self.view.history.is_empty() && self.stream.is_empty() && self.running.is_none() {
            if self.menu.is_none() && !self.shortcuts {
                welcome(frame, body, self, p);
            }
        } else {
            conversation(frame, body, self, p);
        }
        if let Some(m) = &self.menu {
            menu(frame, popup, m, p);
        } else if self.shortcuts {
            for (i, line) in SHORTCUTS.into_iter().enumerate() {
                frame.render_widget(Line::from(line).fg(p.dim), row(popup, i as u16));
            }
        }
        let shell = self.editor.lines()[0].starts_with('!');
        let accent = if shell { p.shell } else { p.accent };
        let block = Block::new()
            .borders(Borders::TOP | Borders::BOTTOM)
            .border_style(if shell { p.shell } else { p.rule });
        let inside = block.inner(input);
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
            inside.width.saturating_sub(2),
            inside.height.saturating_sub(image_row),
        );
        frame.render_widget(&self.editor, editor_area);
        if self.menu.as_ref().is_none_or(Menu::completing) {
            // Rendering updates wrapping and scroll offsets for the current viewport.
            let cursor = self.editor.screen_cursor();
            let (top, left) = self.editor.scroll_offset();
            let col = cursor.col.saturating_sub(usize::from(left));
            let row = cursor.row.saturating_sub(usize::from(top));
            input_cursor(frame, editor_area, col, row);
        }
        if let Some(start) = self.busy {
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
                Line::from(vec![
                    format!("{glyph}  {label}").fg(p.accent),
                    format!("   {}s", elapsed.as_secs()).fg(p.dim),
                ])
            };
            pair(frame, activity, line, Line::from("Esc stop").fg(p.dim));
        } else if self.scroll.top.is_some() {
            frame.render_widget(
                Line::from("End   Jump to latest")
                    .right_aligned()
                    .fg(p.accent),
                activity,
            );
        }
        let hint = if self.clipboard.is_some() {
            "Reading clipboard…"
        } else if let Some((_, msg)) = self.flash {
            msg
        } else if self.editor.lines()[0].starts_with("!!") {
            "Private shell"
        } else if shell {
            "Output shared with model"
        } else if self.tools.expand_all {
            "Ctrl-O fold output"
        } else {
            "? shortcuts"
        };
        let mut left = Line::from(self.view.model.as_str()).fg(p.dim);
        let meter = &self.view.meter;
        let mut right = Line::from(meter.as_str()).fg(p.dim);
        if left.width() + right.width() + 2 > usize::from(footer.width)
            && let Some((context, _)) = meter.split_once('·')
        {
            right = Line::from(context.trim()).fg(p.dim);
        }
        if self.flash.is_some()
            || left.width() + hint.width() + right.width() + 5 <= usize::from(footer.width)
        {
            if left.width() + hint.width() + 3 <= usize::from(footer.width) {
                left.push_span(format!("   {hint}").fg(accent));
            } else {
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
    }
}
