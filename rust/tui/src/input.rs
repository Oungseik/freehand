use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{
    KeyCode::*, KeyEvent, KeyModifiers as Mods, MouseButton, MouseEvent, MouseEventKind,
};
use freehand_core::{Attachment, Prompt};
use ratatui::layout::{Position, Rect};
use ratatui_textarea::{CursorMove, DataCursor, TextArea, WrapMode};
use unicode_segmentation::UnicodeSegmentation;

use crate::output::Output;
use crate::{Action, Entry, External, Update, View, files::FileIndex};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Effect {
    None,
    Send(Action),
    Copy(String),
    OpenLink(Option<url::Url>),
    SelectPane(u32, &'static str),
    External(External),
    Clear,
    Quit,
}

#[derive(Clone, PartialEq)]
pub(crate) struct Running {
    pub command: String,
    pub description: String,
    pub tail: String,
    pub output: Option<PathBuf>,
}

impl Running {
    // Watch only a bounded tail, even if the process is writing megabytes per second.
    fn tail(&self) -> Option<String> {
        let path = self.output.as_ref()?;
        let metadata = path.symlink_metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let mut file = File::open(path).ok()?;
        file.seek(SeekFrom::Start(metadata.len().saturating_sub(8192)))
            .ok()?;
        let mut bytes = Vec::new();
        file.take(8192).read_to_end(&mut bytes).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        let body = text
            .strip_prefix(&format!("$ {}\n", self.command))
            .unwrap_or(&text);
        Some(body.to_owned())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ToolId {
    History(usize),
    Running,
}

/// Last painted output. History is append-only until reset, so only the mutable
/// tail and the presentation settings need to be retained for Visual mode.
pub(crate) struct Snapshot {
    pub width: u16,
    pub count: usize,
    pub stream: String,
    pub running: Option<Running>,
    pub expanded_tools: HashSet<ToolId>,
}

#[derive(Default)]
pub(crate) struct Scroll {
    pub output: Option<Output>,
    pub snapshot: Option<Snapshot>,
    // Keep the committed index between pane switches, until the draft is sent
    // or the user scrolls elsewhere. Only one of output and saved is populated.
    pub saved: Option<Output>,
    pub body: Rect,
    /// Inset text bounds for Kitty’s handling of marks across soft wraps.
    pub prompt_bodies: Vec<Rect>,
    pub input: Rect,
    pub editor_width: u16,
    /// Each entry is a terminal cell that absorbed an extra layout column.
    pub joined: Vec<Position>,
    drag_position: Option<Position>,
    pub headers: Vec<(Rect, ToolId)>,
    pub cursor_tool: Option<ToolId>,
    pub top: Option<usize>,
    pub jump: Option<usize>,
    pub page: isize,
    pub bottom: usize,
    /// Wrapping width and width used to format Markdown tables and image labels.
    pub widths: (u16, u16),
    /// Exclusive end row of each committed message, including its spacer.
    pub ends: Vec<usize>,
}

impl Scroll {
    pub fn tool_at(&self, position: Position) -> Option<ToolId> {
        self.headers
            .iter()
            .find_map(|(area, id)| area.contains(position).then_some(*id))
    }

    pub fn selecting(&self) -> bool {
        self.output.as_ref().is_some_and(Output::selecting)
    }

    fn output_cell(&self, pos: Position) -> (usize, usize) {
        let y = pos.y.clamp(self.body.y, self.body.bottom() - 1);
        let row = self.top.unwrap_or(self.bottom) + usize::from(y - self.body.y);
        let extra = self
            .joined
            .iter()
            .filter(|p| p.y == y && p.x < pos.x)
            .count();
        (row, usize::from(pos.x.saturating_sub(self.body.x)) + extra)
    }

    fn focus_input(&mut self) {
        if let Some(mut output) = self.output.take() {
            output.reset_motion();
            self.saved = Some(output);
            self.snapshot = None;
            if self.top == Some(self.bottom) {
                self.top = None;
            }
        }
    }

    fn shift(&mut self, rows: isize) {
        self.saved = None;
        let top = self.top.unwrap_or(self.bottom).saturating_add_signed(rows);
        // In output, the cursor determines whether to follow, not the scroll offset.
        if let Some(output) = &mut self.output {
            output.vertical(rows);
            self.top = Some(top.min(self.bottom));
        } else {
            self.top = (top < self.bottom).then_some(top);
        }
    }
}

pub(crate) enum Kind {
    Commands,
    Skills(usize),
    Files(String),
    Pick(String),
    Sessions {
        title: &'static str,
        ids: Vec<String>,
    },
    Confirm {
        title: String,
        actions: Vec<Action>,
    },
    History,
    Find,
}

pub(crate) struct Menu {
    pub kind: Kind,
    pub query: String,
    pub options: Vec<(String, String)>,
    pub selected: usize,
    pub page: usize,
}

impl Menu {
    fn new(kind: Kind, options: Vec<(String, String)>) -> Self {
        Self {
            kind,
            options,
            selected: 0,
            page: 0,
            query: String::new(),
        }
    }

    pub fn matches(&self) -> Vec<(usize, &(String, String))> {
        let query = self.query.to_lowercase();
        self.options
            .iter()
            .enumerate()
            .filter(|(i, (name, about))| {
                query.is_empty()
                    || name.to_lowercase().contains(&query)
                    || about.to_lowercase().contains(&query)
                    || matches!(&self.kind, Kind::Sessions { ids, .. } if ids[*i].contains(&query))
            })
            .collect()
    }

    pub fn completing(&self) -> bool {
        matches!(self.kind, Kind::Commands | Kind::Skills(_) | Kind::Files(_))
    }

    fn reset_filter(&mut self) {
        self.selected = 0;
        self.page = 0;
    }

    fn cycle(&mut self, previous: bool) {
        if matches!(self.kind, Kind::Sessions { .. }) {
            self.page = 0;
        }
        let n = self.matches().len().max(1);
        self.selected = (self.selected + if previous { n - 1 } else { 1 }) % n;
    }
}

type ClipboardTask<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;

pub(crate) enum ReturnedDraft {
    Prefill(Prompt),
    Unsent(Prompt),
    Rewind(Prompt),
}

pub(crate) enum Clipboard {
    Image {
        read: ClipboardTask<Vec<u8>>,
        returned: Vec<ReturnedDraft>,
    },
    Copy(ClipboardTask<()>),
}

pub(crate) struct State {
    pub view: View,
    pub tmux_pane: Option<u32>,
    pub kitty: bool,
    pub editor: TextArea<'static>,
    pub menu: Option<Menu>,
    pub busy: Option<Instant>,
    pub reconnect: Option<(Instant, Duration, u64)>,
    pub stream: String,
    pub running: Option<Running>,
    pub expanded_tools: HashSet<ToolId>,
    pub shortcuts: bool,
    pub scroll: Scroll,
    pub flash: Option<(Instant, &'static str)>,
    pub clipboard: Option<Clipboard>,
    pub images: Vec<Attachment>,
    pub questions: VecDeque<crate::questions::Pending>,
    files: FileIndex,
    unsent: VecDeque<Prompt>,
    literal: bool,
    previous: Vec<(String, bool)>,
    // A delivered answer can append to history while browsing. Keep the original end.
    recall: Option<(usize, usize, Prompt)>,
}

impl State {
    fn input_history(view: &View) -> Vec<(String, bool)> {
        view.history
            .iter()
            .filter_map(|item| match item {
                Entry::User { text, literal, .. } if !text.trim().is_empty() => {
                    Some((text.clone(), *literal))
                }
                _ => None,
            })
            .collect()
    }

    pub fn new(view: View, tmux_pane: Option<u32>) -> Self {
        let previous = Self::input_history(&view);
        let mut editor = TextArea::default();
        editor.set_wrap_mode(WrapMode::WordOrGlyph);
        Self {
            view,
            tmux_pane,
            kitty: std::env::var("TERM").is_ok_and(|term| term == "xterm-kitty"),
            editor,
            literal: false,
            previous,
            questions: VecDeque::new(),
            files: FileIndex::default(),
            unsent: VecDeque::new(),
            images: Vec::new(),
            clipboard: None,
            menu: None,
            busy: None,
            reconnect: None,
            running: None,
            flash: None,
            recall: None,
            expanded_tools: HashSet::new(),
            shortcuts: false,
            stream: String::new(),
            scroll: Scroll::default(),
        }
    }

    fn reset_view(&mut self, view: View) {
        self.view = view;
        self.expanded_tools.clear();
        self.scroll = Scroll::default();
        self.menu = None;
    }

    pub fn update(&mut self, update: Update) -> Effect {
        match update {
            Update::Ask(request) => self.ask(request, None),
            Update::Reopen(reply) => {
                self.ask(reply.form, reply.answers);
                self.view.history.push(Entry::Notice(
                    "Reply not sent. Press F2 to review your answers.".into(),
                ));
            }
            Update::WaitForInput(id) => self.wait_for_input(&id),
            Update::DiscardTurnQuestions => self.questions.retain(|q| q.from_prior_turn),
            Update::FileRoots(roots) => {
                self.view.file_roots = roots;
                self.files = FileIndex::default();
            }
            Update::Reset(view) if view.id == self.view.id && self.view.trust.is_none() => {
                // Keep drafts across an Alt-P model switch within this session.
                self.reset_view(view);
            }
            Update::Reset(view) => *self = Self::new(view, self.tmux_pane),
            Update::Rewound { view, draft } => {
                // Forget the discarded conversation, not the unpublished drafts.
                self.questions.clear();
                if let Some((index, _, original)) = self.recall.take() {
                    let unchanged = self.images.is_empty()
                        && !matches!(self.clipboard, Some(Clipboard::Image { .. }))
                        && self.draft() == self.previous[index].0;
                    if unchanged {
                        self.prefill(original);
                    } else if !original.text.is_empty() || !original.images.is_empty() {
                        self.unsent.push_front(original);
                    }
                }
                self.previous = Self::input_history(&view);
                self.reset_view(view);
                self.restore_draft(ReturnedDraft::Rewind(draft));
            }
            Update::Confirm { title, choices } => {
                let (mut options, actions): (Vec<_>, _) = choices
                    .into_iter()
                    .map(|(label, detail, action)| ((label.into(), detail.into()), action))
                    .unzip();
                options.push(("Cancel".into(), String::new()));
                self.menu = Some(Menu::new(Kind::Confirm { title, actions }, options));
            }
            Update::Append(item) => {
                if let Entry::User {
                    text,
                    literal: true,
                    ..
                } = &item
                {
                    self.remember(text, true);
                }
                if matches!(item, Entry::Assistant(_)) {
                    self.stream.clear();
                }
                self.view.history.push(item);
            }
            Update::Reconnected => self.reconnect = None,
            Update::Reconnect { attempt, wait } => {
                if !self.stream.is_empty() {
                    self.stream.clear();
                    self.view.history.push(Entry::Notice(
                        "Connection lost. Restarting the reply.".into(),
                    ));
                }
                self.reconnect = Some((Instant::now(), wait, attempt));
            }
            Update::DiscardText => self.stream.clear(),
            Update::Delta(text) => {
                self.reconnect = None;
                self.stream.push_str(&text);
            }
            Update::ToolStart {
                command,
                description,
                output,
            } => {
                self.running = Some(Running {
                    command,
                    description,
                    output,
                    tail: String::new(),
                });
            }
            Update::ToolEnd(result) => {
                if let Some(Running {
                    command,
                    description,
                    output,
                    ..
                }) = self.running.take()
                {
                    if self.expanded_tools.remove(&ToolId::Running) {
                        self.expanded_tools
                            .insert(ToolId::History(self.view.history.len()));
                    }
                    self.view.history.push(if output.is_none() {
                        Entry::Shell {
                            command,
                            description,
                            result,
                        }
                    } else {
                        Entry::Tool {
                            command,
                            description,
                            result,
                        }
                    });
                } else {
                    self.view.history.push(Entry::Notice(result));
                }
            }
            Update::Busy(active) => {
                self.busy = active.then(Instant::now);
                if !active {
                    // Successful non-blocking questions may still be answered later.
                    for question in &mut self.questions {
                        // Interrupting a later wait must not discard an earlier turn's draft.
                        question.request.blocking = false;
                        question.from_prior_turn = true;
                    }
                    self.running = None;
                    self.expanded_tools.remove(&ToolId::Running);
                    self.reconnect = None;
                    self.stream.clear();
                }
            }
            Update::Meter(value) => {
                self.reconnect = None;
                self.view.meter = value;
            }
            Update::Notice(text) => self.view.history.push(Entry::Notice(text)),
            Update::Theme(theme) => self.view.theme = theme,
            Update::Prefill(prompt) => self.restore_draft(ReturnedDraft::Prefill(prompt)),
            Update::Unsent(prompt) => self.restore_draft(ReturnedDraft::Unsent(prompt)),
            Update::Sessions { title, choices } => {
                let (ids, options) = choices
                    .into_iter()
                    .map(|s| (s.id, (s.label, s.detail.replace(char::is_control, " "))))
                    .unzip();
                self.menu = Some(Menu::new(Kind::Sessions { title, ids }, options));
            }
            Update::Pick { command, options } => {
                self.menu = Some(Menu::new(
                    Kind::Pick(command.trim_start_matches('/').into()),
                    options,
                ));
            }
            Update::Edit { path } => return Effect::External(External::Edit(Some(path))),
            Update::Account { login } => {
                return Effect::External(External::Account { login });
            }
            Update::Quit => return Effect::Quit,
        }
        Effect::None
    }

    pub fn feedback(&mut self, message: &'static str) {
        self.flash = Some((Instant::now() + Duration::from_secs(2), message));
    }

    pub fn ticking(&self) -> bool {
        self.busy.is_some() || self.running.is_some() || self.flash.is_some()
    }

    pub fn tick(&mut self) -> bool {
        if let Some(job) = &mut self.running
            && self.expanded_tools.contains(&ToolId::Running)
            && let Some(output) = job.tail()
        {
            job.tail = output;
        }
        if self.flash.is_some_and(|(until, _)| Instant::now() > until) {
            self.flash = None;
            return true;
        }
        self.busy.is_some() || self.running.is_some()
    }

    // TextArea moves and deletes one scalar at a time. Extend a deletion
    // into a single selection so undo restores the entire grapheme.
    fn edit(&mut self, key: KeyEvent) {
        let DataCursor(row, col) = self.editor.cursor();
        if !key.modifiers.contains(Mods::ALT)
            && self.editor.selection_range().is_none_or(|(a, b)| a == b)
        {
            match (key.code, key.modifiers.contains(Mods::CONTROL)) {
                (Backspace, false) | (Char('h'), true) => {
                    self.finish_glyph(col.saturating_sub(1), false, true)
                }
                (Delete, false) | (Char('d'), true) => self.finish_glyph(col + 1, true, true),
                _ => (),
            }
        }
        if !self.editor.input(key) {
            let DataCursor(r, c) = self.editor.cursor();
            if (r, c) != (row, col) {
                // Moving left onto the previous line can land just before a
                // trailing combining mark, at the same cell as end-of-line.
                let forward = if r == row {
                    c > col
                } else {
                    r < row && col == 0
                };
                self.finish_glyph(c, forward, false);
            }
        }
    }

    fn finish_glyph(&mut self, col: usize, forward: bool, select: bool) {
        let DataCursor(row, current) = self.editor.cursor();
        let line = &self.editor.lines()[row];
        if col == 0 || line.is_ascii() {
            return;
        }
        let mut start = 0;
        for glyph in line.graphemes(true) {
            let end = start + glyph.chars().count();
            if end == col {
                return;
            }
            if end > col {
                let at_end = forward && end == line.chars().count();
                if select {
                    self.editor.start_selection();
                }
                let to = if forward { end } else { start };
                if at_end {
                    self.editor.move_cursor(CursorMove::End);
                } else if let (Ok(row), Ok(to)) = (row.try_into(), to.try_into()) {
                    self.editor.move_cursor(CursorMove::Jump(row, to));
                } else {
                    // Jump takes u16 coordinates, unlike the underlying data cursor.
                    let step = if forward {
                        CursorMove::Forward
                    } else {
                        CursorMove::Back
                    };
                    for _ in 0..current.abs_diff(to) {
                        self.editor.move_cursor(step);
                    }
                }
                return;
            }
            start = end;
        }
    }

    pub fn draft(&self) -> String {
        self.editor.lines().join("\n")
    }

    fn restore_draft(&mut self, draft: ReturnedDraft) {
        // Only defer drafts, never the view reset or unrelated controller actions.
        if let Some(Clipboard::Image { returned, .. }) = &mut self.clipboard {
            returned.push(draft);
            return;
        }
        let empty = self.editor.is_empty() && self.images.is_empty();
        match draft {
            ReturnedDraft::Rewind(prompt) => {
                if !empty {
                    let current = self.take_prompt();
                    self.unsent.push_front(current);
                }
                self.prefill(prompt);
            }
            ReturnedDraft::Prefill(prompt) if empty => self.prefill(prompt),
            ReturnedDraft::Prefill(prompt) | ReturnedDraft::Unsent(prompt) => {
                let notice = if empty {
                    self.prefill(prompt);
                    "Restored unsent message. Press Enter to send."
                } else {
                    self.unsent.push_back(prompt);
                    "Kept unsent message. Send or clear your draft to review it."
                };
                self.view.history.push(Entry::Notice(notice.into()));
            }
        }
    }

    fn prefill(&mut self, prompt: Prompt) {
        self.files = FileIndex::default();
        self.images = prompt.images;
        self.literal = prompt.literal;
        self.replace_text(&prompt.text);
    }

    pub fn replace_text(&mut self, text: &str) {
        self.scroll.editor_width = 0;
        self.editor = TextArea::default();
        self.editor.set_wrap_mode(WrapMode::WordOrGlyph);
        self.editor.insert_str(text);
        self.menu = None;
        self.recall = None;
        self.shortcuts = false;
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(q) = self.questions.front_mut().filter(|q| q.open) {
            q.insert(text);
            return;
        }
        if self.view.trust.is_some() || (self.scroll.output.is_some() && self.menu.is_none()) {
            return;
        }
        // An empty bracketed paste can mean a screenshot. Inserting an empty
        // string in the editor would delete the current selection.
        if text.is_empty() {
            if self.scroll.output.is_none()
                && !self.editor.is_selecting()
                && self.menu.as_ref().is_none_or(Menu::completing)
            {
                self.paste_image(true);
            }
            return;
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(menu) = &mut self.menu
            && !menu.completing()
        {
            if matches!(menu.kind, Kind::Confirm { .. }) {
                return;
            }
            menu.query.push_str(&text.replace('\n', " "));
            menu.reset_filter();
        } else {
            self.editor.insert_str(text);
            self.menu = None;
            self.shortcuts = false;
        }
    }

    fn paste_image(&mut self, empty_paste: bool) {
        self.flash = None;
        self.menu = None;
        if self.images.len() >= 8 {
            self.update(Update::Notice("Attach up to 8 images per message".into()));
            return;
        }
        let limit = self.view.image_limit;
        self.clipboard = Some(Clipboard::Image {
            read: Box::pin(async move {
                let image = crate::clipboard::paste(limit).await;
                if empty_paste {
                    image.context("No text pasted")
                } else {
                    image
                }
            }),
            returned: Vec::new(),
        });
    }

    pub async fn finish_clipboard(&mut self) {
        // Poll by reference: an update can win the select while the helper runs.
        match self.clipboard.as_mut().unwrap() {
            Clipboard::Image { read, returned } => {
                let result = read.await;
                let returned = std::mem::take(returned);
                self.clipboard = None;
                if let Err(e) = result.and_then(|bytes| self.attach(bytes)) {
                    self.update(Update::Notice(format!("{e:#}")));
                }
                for draft in returned {
                    self.restore_draft(draft);
                }
            }
            Clipboard::Copy(copy) => {
                let result = copy.await;
                self.clipboard = None;
                self.feedback(if result.is_ok() {
                    "Copied to clipboard"
                } else {
                    "Copy failed · wl-copy/xclip"
                });
            }
        }
    }

    pub fn attach(&mut self, bytes: Vec<u8>) -> Result<()> {
        self.images.push(Attachment::new(bytes)?);
        self.shortcuts = false;
        Ok(())
    }

    fn take_prompt(&mut self) -> Prompt {
        Prompt {
            text: self.draft(),
            literal: self.literal,
            images: std::mem::take(&mut self.images),
            ..Default::default()
        }
    }

    fn suggest(&mut self) {
        self.menu = None;
        let lines = self.editor.lines();
        let DataCursor(row, col) = self.editor.cursor();
        let line = &lines[row];
        let (left, right) =
            line.split_at(line.char_indices().nth(col).map_or(line.len(), |(i, _)| i));
        let token = left.rsplit(char::is_whitespace).next().unwrap_or("");
        let at_end = row + 1 == lines.len() && right.is_empty();
        if let Some(prefix) = token.strip_prefix('/') {
            if self.literal
                || lines[0].starts_with('!')
                || right.starts_with(|c: char| !c.is_whitespace())
            {
                return;
            }
            let leading = at_end && row == 0 && token == left;
            let mut before = lines[..row].join("\n");
            if row > 0 {
                before.push('\n');
            }
            before.push_str(left);
            let mut mentions = freehand_core::context::skill_mentions(&before);
            if !leading && mentions.pop() != Some(prefix) {
                return;
            }
            let prefix = prefix.to_lowercase();
            let options: Vec<_> = self
                .view
                .commands
                .iter()
                .filter(|(name, _)| {
                    name.starts_with(&prefix)
                        && (leading
                            || (self.view.skills.contains(name)
                                && !mentions.iter().any(|m| m.eq_ignore_ascii_case(name))))
                })
                .map(|(name, description)| (format!("/{name}"), description.clone()))
                .collect();
            if !options.is_empty()
                && !options
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(token))
            {
                let kind = if leading {
                    Kind::Commands
                } else {
                    Kind::Skills(token.chars().count())
                };
                self.menu = Some(Menu::new(kind, options));
            }
        } else if at_end
            && let Some(prefix) = token.strip_prefix('@')
            && let Some(options) = self
                .files
                .matches(&self.view.cwd, &self.view.file_roots, prefix)
        {
            let mut base = self.draft();
            base.truncate(base.len() - token.len());
            self.menu = Some(Menu::new(Kind::Files(base), options));
        }
    }

    fn recall_prompt(&mut self, index: usize) {
        let (text, literal) = self.previous[index].clone();
        self.prefill(Prompt {
            text,
            literal,
            ..Default::default()
        });
    }

    fn history(&mut self, older: bool) {
        let count = self.previous.len();
        if self.recall.is_none() && (!older || count == 0) {
            return;
        }
        let (pos, count, draft) = self
            .recall
            .take()
            .unwrap_or_else(|| (count, count, self.take_prompt()));
        let next = if older {
            pos.saturating_sub(1)
        } else {
            (pos + 1).min(count)
        };
        if next < count {
            self.recall_prompt(next);
            self.recall = Some((next, count, draft));
        } else {
            self.prefill(draft);
        }
    }

    fn next_draft(&mut self) {
        let next = self.unsent.pop_front().unwrap_or_default();
        self.prefill(next);
    }

    fn remember(&mut self, text: &str, literal: bool) {
        if !text.trim().is_empty() {
            let entry = (text.to_owned(), literal);
            if self.previous.last() != Some(&entry) {
                self.previous.push(entry);
            }
        }
    }

    fn submit(&mut self) -> Effect {
        let first = &self.editor.lines()[0];
        let skill = first
            .split_whitespace()
            .next()
            .and_then(|s| s.strip_prefix('/'))
            .is_some_and(|s| self.view.skills.contains(&s.to_lowercase()));
        if !self.literal && !self.images.is_empty() && first.starts_with(['!', '/']) && !skill {
            return self.update(Update::Notice(
                "Remove images before running a command.".into(),
            ));
        }
        let prompt = self.take_prompt();
        if prompt.is_empty() {
            return Effect::None;
        }
        self.remember(&prompt.text, prompt.literal);
        self.next_draft();
        self.scroll.top = None;
        self.scroll.saved = None;
        Effect::Send(Action::Submit(prompt))
    }

    fn choose(&mut self, menu: Menu, tab: bool) -> Effect {
        if let Kind::Confirm { actions, .. } = menu.kind {
            // The final (Cancel) row has no action.
            return actions
                .into_iter()
                .nth(menu.selected)
                .map_or(Effect::None, Effect::Send);
        }
        let matches = menu.matches();
        let selected = matches
            .get(menu.selected)
            .map(|(_, (name, _))| name.clone());
        match (&menu.kind, selected) {
            (Kind::History, Some(_)) => {
                // A queued answer can enter history while this menu is open.
                self.recall_prompt(menu.options.len() - 1 - matches[menu.selected].0)
            }
            (Kind::Find, Some(index)) => {
                self.scroll.saved = None;
                self.scroll.jump = index.parse().ok();
            }
            (Kind::Commands, Some(name)) => {
                self.replace_text(&name);
                if self.view.skills.contains(&name[1..])
                    || matches!(name.as_str(), "/rename" | "/add-dir" | "/search")
                {
                    self.editor.insert_char(' ');
                } else if !tab {
                    return self.submit();
                }
            }
            (Kind::Skills(chars), Some(name)) => {
                for _ in 0..*chars {
                    self.editor.delete_char();
                }
                self.editor.insert_str(name);
                let DataCursor(row, col) = self.editor.cursor();
                if self.editor.lines()[row].chars().nth(col).is_none() {
                    self.editor.insert_char(' ');
                }
            }
            (Kind::Files(base), Some(path)) => {
                self.replace_text(&format!("{base}{path}"));
                if path.ends_with('/') {
                    self.suggest();
                } else {
                    self.editor.insert_char(' ');
                }
            }
            (Kind::Sessions { ids, .. }, Some(_)) => {
                let id = &ids[matches[menu.selected].0];
                return Effect::Send(Action::Submit(format!("/resume {id}").into()));
            }
            (Kind::Pick(command), Some(name)) => {
                return Effect::Send(Action::Submit(format!("/{command} {name}").into()));
            }
            _ => self.menu = Some(menu),
        }
        Effect::None
    }

    fn toggle_tool(&mut self, id: ToolId) {
        if !self.expanded_tools.insert(id) {
            self.expanded_tools.remove(&id);
        }
        if let ToolId::History(index) = id {
            self.scroll.ends.truncate(index);
        }
        // Pin the current view before the new tool height moves the bottom.
        self.scroll.top.get_or_insert(self.scroll.bottom);
    }

    fn focus_output(&mut self) -> &mut Output {
        self.shortcuts = false;
        let scroll = &mut self.scroll;
        scroll.output.get_or_insert_with(|| {
            let output = scroll.saved.take().unwrap_or_default();
            scroll.ends.truncate(output.message_count());
            output
        })
    }

    pub fn mouse(&mut self, event: MouseEvent) -> bool {
        let scroll = &mut self.scroll;
        let previous = scroll.drag_position;
        if matches!(event.kind, MouseEventKind::Down(_) | MouseEventKind::Up(_)) {
            scroll.drag_position = None;
        }
        if self.view.trust.is_some()
            || self.menu.is_some()
            || self.questions.front().is_some_and(|q| q.open)
        {
            return false;
        }
        let pos = Position::new(event.column, event.row);
        let rows = match event.kind {
            MouseEventKind::Down(MouseButton::Left) if event.modifiers.is_empty() => {
                if let Some(id) = scroll.tool_at(pos)
                    && !scroll.selecting()
                {
                    self.toggle_tool(id);
                } else if scroll.body.contains(pos) {
                    let (row, col) = scroll.output_cell(pos);
                    scroll.drag_position = Some(pos);
                    self.focus_output().click(row, col);
                } else if scroll.input.contains(pos) && scroll.output.is_some() {
                    scroll.focus_input();
                } else {
                    return false;
                }
                self.flash = None;
                return true;
            }
            // The terminal may coalesce motion events, even the entire drag.
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left)
                if previous.is_some_and(|last| last != pos) && !scroll.body.is_empty() =>
            {
                if matches!(event.kind, MouseEventKind::Drag(_)) {
                    scroll.drag_position = Some(pos);
                }
                let (row, col) = scroll.output_cell(pos);
                if let Some(output) = &mut scroll.output {
                    output.drag(row, col);
                }
                return true;
            }
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return false,
        };
        let previous = scroll.top;
        scroll.shift(rows);
        scroll.output.is_some() || scroll.top != previous
    }

    pub fn key(&mut self, key: KeyEvent) -> Effect {
        self.scroll.drag_position = None;
        if self
            .questions
            .front()
            .is_some_and(|q| q.open || matches!(key.code, F(2) | F(3)))
        {
            return self.question_key(key);
        }
        let ctrl = key.modifiers.contains(Mods::CONTROL);
        let alt = key.modifiers.contains(Mods::ALT);
        let has_output =
            !self.view.history.is_empty() || !self.stream.is_empty() || self.running.is_some();
        // vim-tmux-navigator forwards all four directions. Keep vertical moves
        // inside menus and between Freehand panes; delegate only at the edges.
        if key.modifiers == Mods::CONTROL
            && let Some(pane) = self.tmux_pane
        {
            let output = self.scroll.output.is_some();
            match key.code {
                Char('h') => return Effect::SelectPane(pane, "-L"),
                Char('l') => return Effect::SelectPane(pane, "-R"),
                Char('j') if self.menu.is_none() && !output => {
                    return Effect::SelectPane(pane, "-D");
                }
                Char('k') if self.menu.is_none() && (output || !has_output) => {
                    return Effect::SelectPane(pane, "-U");
                }
                _ => (),
            }
        }
        let last = self
            .flash
            .take()
            .filter(|(until, _)| *until > Instant::now())
            .map(|(_, msg)| msg);
        if self.view.trust.is_some() {
            return match key.code {
                Char('y' | 'Y') if !ctrl && !alt => Effect::Send(Action::Trust(true)),
                Char('n' | 'N') | Esc if !ctrl && !alt => Effect::Send(Action::Trust(false)),
                Char('c' | 'd') if ctrl => Effect::Send(Action::Quit),
                _ => Effect::None,
            };
        }

        if let Some(mut menu) = self.menu.take() {
            match key.code {
                Esc => return Effect::None,
                Char('c') if ctrl && !menu.completing() => return Effect::None,
                Up | Down => menu.cycle(key.code == Up),
                Char('j' | 'n') if ctrl => menu.cycle(false),
                Char('k' | 'p') if ctrl => menu.cycle(true),
                Char('u') if ctrl && !menu.completing() => {
                    menu.query.clear();
                    menu.reset_filter();
                }
                Left | PageUp
                    if matches!(menu.kind, Kind::Confirm { .. } | Kind::Sessions { .. }) =>
                {
                    menu.page = menu.page.saturating_sub(1);
                }
                Right | PageDown
                    if matches!(menu.kind, Kind::Confirm { .. } | Kind::Sessions { .. }) =>
                {
                    menu.page = menu.page.saturating_add(1);
                }
                Tab if matches!(menu.kind, Kind::Confirm { .. }) => (),
                Tab | Enter if !alt => return self.choose(menu, key.code == Tab),
                _ if matches!(menu.kind, Kind::Confirm { .. }) => (),
                Char(c) if !menu.completing() && !ctrl => {
                    menu.query.push(c);
                    menu.reset_filter();
                }
                Backspace if !menu.completing() => {
                    menu.query.pop();
                    menu.reset_filter();
                }
                _ if menu.completing() => return self.key(key),
                _ => (),
            }
            self.menu = Some(menu);
            return Effect::None;
        }

        const QUIT: &str = "Press Ctrl-C again to quit";
        const STOP: &str = "Press Ctrl-D again to stop and quit";
        const CLEAR: &str = "Press Esc again to clear";
        const REWIND: &str = "Press Esc again to rewind";
        let empty = self.editor.is_empty() && self.images.is_empty();
        let busy = self.busy.is_some() || self.running.is_some();
        let until = Instant::now() + Duration::from_secs(2);
        if ctrl && key.code == Char('c') {
            if busy {
                return Effect::Send(Action::Cancel);
            }
            if self.scroll.output.is_none() && !empty {
                self.next_draft();
            } else if last == Some(QUIT) {
                return Effect::Send(Action::Quit);
            } else {
                self.flash = Some((until, QUIT));
            }
            return Effect::None;
        }
        let scroll = &mut self.scroll;
        if ctrl && key.code == Char('l') {
            return Effect::Clear;
        }
        let switch = key.code == BackTab || (key.code == Tab && key.modifiers == Mods::SHIFT);
        if let Some(output) = &mut scroll.output {
            if switch
                || (ctrl && key.code == Char('j'))
                || (!output.selecting() && key.code == Char('i') && !ctrl && !alt)
            {
                scroll.focus_input();
                return Effect::None;
            }
            if matches!(key.code, Tab | Enter)
                && key.modifiers.is_empty()
                && !output.selecting()
                && let Some(id) = scroll.cursor_tool
            {
                output.reset_motion();
                self.toggle_tool(id);
                return Effect::None;
            }
            let half = scroll.page / 2 + 1;
            match key.code {
                Char('u') if ctrl => scroll.shift(-half),
                Char('d') if ctrl => scroll.shift(half),
                PageUp => scroll.shift(-scroll.page),
                PageDown => scroll.shift(scroll.page),
                _ => return output.key(key, &mut scroll.jump),
            }
            return Effect::None;
        } else if switch || (ctrl && key.code == Char('k')) {
            if has_output {
                self.focus_output();
            }
            return Effect::None;
        }
        match key.code {
            Esc if self.shortcuts => self.shortcuts = false,
            Esc if busy => return Effect::Send(Action::Cancel),
            Esc if !empty && last == Some(CLEAR) => self.next_draft(),
            Esc if !empty => self.flash = Some((until, CLEAR)),
            Esc if last == Some(REWIND) => return Effect::Send(Action::Submit("/rewind".into())),
            Esc => {
                scroll.top = None;
                if !self.view.history.is_empty() {
                    self.flash = Some((until, REWIND));
                }
            }
            Char('d') if ctrl && empty => {
                if !busy || last == Some(STOP) {
                    return Effect::Send(Action::Quit);
                }
                self.flash = Some((until, STOP));
            }
            Char('?') if empty => self.shortcuts = !self.shortcuts,
            Backspace
                if key.modifiers.is_empty()
                    && self.editor.cursor() == (0, 0)
                    && !self.editor.is_selecting() =>
            {
                self.images.pop();
            }
            Char('v') if ctrl && !alt => self.paste_image(false),
            Char('u') if ctrl => {
                // At column zero, delete_line_by_head would join the previous line.
                if self.editor.cursor().1 > 0 {
                    self.editor.delete_line_by_head();
                }
            }
            Char('g') if ctrl => return Effect::External(External::Edit(None)),
            Char('p' | 'P') if alt => return Effect::Send(Action::Submit("/model".into())),
            Char('r') if ctrl => {
                let choices = self
                    .previous
                    .iter()
                    .rev()
                    .map(|(text, _)| (text.clone(), String::new()))
                    .collect();
                self.menu = Some(Menu::new(Kind::History, choices));
            }
            Char('f') if ctrl => {
                let choices = self
                    .view
                    .history
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(i, entry)| {
                        let text = match entry {
                            Entry::User { text: s, .. }
                            | Entry::Assistant(s)
                            | Entry::Notice(s) => s.clone(),
                            Entry::Shell {
                                command, result, ..
                            }
                            | Entry::Tool {
                                command, result, ..
                            } => format!("$ {command} {result}"),
                        };
                        (i.to_string(), text)
                    })
                    .collect();
                self.menu = Some(Menu::new(Kind::Find, choices));
            }
            PageUp => scroll.shift(-scroll.page),
            PageDown => scroll.shift(scroll.page),
            End if scroll.top.is_some() => {
                scroll.top = None;
                scroll.saved = None;
            }
            Up | Down if key.modifiers.is_empty() => {
                // Navigate soft wraps and multiline drafts before leaving the editor.
                let cursor = self.editor.cursor();
                self.edit(key);
                if self.editor.cursor() == cursor {
                    self.history(key.code == Up);
                }
            }
            Enter if alt || key.modifiers.contains(Mods::SHIFT) => self.editor.insert_newline(),
            Char('j') if ctrl => self.editor.insert_newline(),
            Enter => {
                let DataCursor(row, col) = self.editor.cursor();
                if col > 0 && self.editor.lines()[row].chars().nth(col - 1) == Some('\\') {
                    self.editor.delete_char();
                    self.editor.insert_newline();
                } else {
                    return self.submit();
                }
            }
            _ => {
                self.shortcuts = false;
                self.edit(key);
                self.suggest();
            }
        }
        Effect::None
    }
}
