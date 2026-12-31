//! Interactive terminal for Freehand. The controller owns the agent and all persistent state.

mod clipboard;
mod files;
mod input;
mod output;
mod questions;
mod render;

pub use clipboard::copy_text;

use std::io::{self, IsTerminal, Write, stdout};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use crossterm::{
    cursor::Show,
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, enable_raw_mode},
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, sleep_until};

use freehand_core::Prompt;
use input::{Clipboard, Effect, State};

#[derive(Debug, Default)]
pub struct View {
    pub id: String,
    pub cwd: String,
    pub model: String,
    pub effort: String,
    pub fast: bool,
    pub image_limit: u64,
    pub meter: String,
    pub history: Vec<Entry>,
    pub commands: Vec<(String, String)>,
    pub skills: std::collections::HashSet<String>,
    pub file_roots: Vec<PathBuf>,
    pub warning: Option<String>,
    pub theme: String,
    pub trust: Option<String>,
}

#[derive(Debug)]
pub enum Entry {
    User {
        text: String,
        images: usize,
        literal: bool,
    },
    Assistant(String),
    Tool {
        command: String,
        description: String,
        result: String,
    },
    /// A shell command entered by the person. Show its output immediately.
    Shell {
        command: String,
        description: String,
        result: String,
    },
    Notice(String),
}

#[derive(Debug)]
pub struct SessionChoice {
    pub id: String,
    pub label: String,
    pub detail: String,
}

#[derive(Debug)]
pub enum Update {
    Ask(freehand_core::questions::Questions),
    Reopen(freehand_core::questions::Reply),
    WaitForInput(String),
    DiscardTurnQuestions,
    Reset(View),
    FileRoots(Vec<PathBuf>),
    Append(Entry),
    Busy(bool),
    Meter(String),
    Delta(String),
    DiscardText,
    Reconnected,
    Reconnect {
        attempt: u64,
        wait: Duration,
    },
    ToolStart {
        command: String,
        description: String,
        /// Model commands have an output log. Local ! and !! commands use None.
        output: Option<PathBuf>,
    },
    ToolEnd(String),
    Notice(String),
    Pick {
        command: String,
        options: Vec<(String, String)>,
    },
    Sessions {
        title: &'static str,
        choices: Vec<SessionChoice>,
    },
    Confirm {
        title: String,
        choices: Vec<(&'static str, &'static str, Action)>,
    },
    Rewound {
        view: View,
        draft: Prompt,
    },
    Edit {
        path: PathBuf,
    },
    Account {
        login: bool,
    },
    Prefill(Prompt),
    Unsent(Prompt),
    Theme(String),
    Quit,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Answer {
        session: String,
        id: String,
        answers: Option<Vec<freehand_core::questions::Answer>>,
    },
    Submit(Prompt),
    PreviewRewind {
        number: usize,
        conversation: bool,
    },
    Rewind {
        number: usize,
        conversation: bool,
        files: Option<freehand_core::RestorePreview>,
    },
    Trust(bool),
    AccountChanged {
        login: bool,
    },
    Cancel,
    Quit,
}

struct Restore;

fn enable_input() -> io::Result<()> {
    execute!(stdout(), EnableMouseCapture, EnableBracketedPaste)
}

fn disable_input() -> io::Result<()> {
    execute!(stdout(), DisableMouseCapture, DisableBracketedPaste, Show)
}

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = disable_input();
        let _ = ratatui::try_restore();
    }
}

async fn edit(path: Option<&Path>, state: &mut State) -> Result<()> {
    let scratch;
    let target = if let Some(path) = path {
        path
    } else {
        scratch = tempfile::Builder::new().suffix(".md").tempfile()?;
        scratch.as_file().write_all(state.draft().as_bytes())?;
        scratch.path()
    };
    let command = ["VISUAL", "EDITOR"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "vi".into());
    let parts = shell_words::split(&command)?;
    let program = parts.first().context("Empty editor command")?;
    let status = tokio::process::Command::new(program)
        .args(&parts[1..])
        .arg(target)
        .status()
        .await
        .with_context(|| format!("Could not start {program}"))?;
    ensure!(status.success(), "Editor returned {status}");
    if path.is_none() {
        let text = std::fs::read_to_string(target)?;
        state.replace_text(text.trim_end_matches('\n'));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum External {
    Edit(Option<PathBuf>),
    Account { login: bool },
}

impl External {
    async fn run(self, state: &mut State) -> Result<Option<Action>> {
        match self {
            Self::Edit(path) => {
                edit(path.as_deref(), state).await?;
                Ok(None)
            }
            Self::Account { login } => {
                // The normal CLI handles hidden input. Neither credentials nor output
                // from the account process enter this terminal's conversation.
                let mut command = account_command(login)?;
                let success = command.status().await.is_ok_and(|s| s.success());
                ensure!(
                    success,
                    "Account command failed. Check the terminal for details."
                );
                Ok(Some(Action::AccountChanged { login }))
            }
        }
    }
}

fn account_command(login: bool) -> Result<tokio::process::Command> {
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .arg(if login { "login" } else { "logout" })
        .kill_on_drop(true);
    Ok(command)
}

// Keep poll and read on the same thread. Wait for it to exit before passing the
// terminal to another program, especially one reading a password.
struct Input {
    events: mpsc::Receiver<io::Result<Event>>,
    reader: tokio::task::JoinHandle<()>,
}

impl Input {
    fn start() -> Self {
        let (tx, events) = mpsc::channel(32);
        let reader = tokio::task::spawn_blocking(move || {
            // Crossterm's tty backend rounds the remaining wait down to whole
            // milliseconds, then spins until the deadline. Allow a little setup
            // time so poll(2) sleeps for 30 ms instead of 29 ms on idle TTYs.
            let timeout = Duration::from_millis(30) + Duration::from_micros(50);
            while !tx.is_closed() {
                let event = match event::poll(timeout) {
                    // On Linux a hung-up PTY stops being a terminal. Closing
                    // the event channel follows the normal quit path.
                    Ok(false) if !io::stdin().is_terminal() => break,
                    Ok(false) => continue,
                    Ok(true) => event::read(),
                    Err(e) => Err(e),
                };
                if tx.blocking_send(event).is_err() {
                    break;
                }
            }
        });
        Self { events, reader }
    }

    async fn stop(mut self) -> Result<()> {
        self.events.close();
        self.reader.await?;
        Ok(())
    }
}

/// The controller sends updates from the agent and receives actions from the keyboard.
pub async fn run(
    initial: View,
    actions: UnboundedSender<Action>,
    mut updates: UnboundedReceiver<Update>,
) -> Result<()> {
    let _restore = Restore;
    let mut terminal = ratatui::try_init()?;
    enable_input()?;
    let mut input = Input::start();
    let tmux_pane = std::env::var_os("TMUX")
        .filter(|value| !value.is_empty())
        .and_then(|_| {
            std::env::var("TMUX_PANE")
                .ok()?
                .strip_prefix('%')?
                .parse()
                .ok()
        });
    let mut state = State::new(initial, tmux_pane);
    let mut openers = tokio::task::JoinSet::new();
    let mut ticks = tokio::time::interval(Duration::from_millis(60));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut redraw = true;
    let mut pending = false;
    let mut next_frame = Instant::now();
    loop {
        if redraw {
            next_frame = Instant::now() + Duration::from_millis(33);
            pending = false;
            // A redraw can notice a hangup before the input reader does.
            match terminal.draw(|f| state.render(f)) {
                Ok(_) => (),
                Err(_) if !stdout().is_terminal() => break,
                Err(error) => return Err(error.into()),
            }
        }
        redraw = true;
        let effect = tokio::select! {
            // Preserve key order (including an immediate Enter) while the clipboard
            // is in use, but keep draining model updates and rendering the terminal.
            result = async { state.clipboard.as_mut().unwrap().await }, if state.clipboard.is_some() => {
                state.clipboard = None;
                match result {
                    Clipboard::Image(image) => if let Err(e) = image.and_then(|bytes| state.attach(bytes)) {
                        state.update(Update::Notice(e.to_string()));
                    },
                    Clipboard::Copy(result) => state.feedback(if result.is_ok() {
                        "Copied to clipboard"
                    } else {
                        "Copy failed · wl-copy/xclip"
                    }),
                }
                Effect::None
            }
            result = openers.join_next(), if !openers.is_empty() => {
                // A slow opener must not replace a newer notice or input prompt.
                if state.scroll.output.is_some() && state.flash.is_none() {
                    state.feedback(if matches!(result, Some(Ok(true))) {
                        "Opened link"
                    } else {
                        "Could not open link · xdg-open"
                    });
                }
                Effect::None
            }
            event = input.events.recv(), if state.clipboard.is_none() => match event.transpose()? {
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => state.key(key),
                Some(Event::Mouse(mouse)) => {
                    redraw = state.mouse(mouse);
                    Effect::None
                }
                Some(Event::Paste(text)) => { state.paste(&text); Effect::None }
                Some(_) => Effect::None,
                None => Effect::Send(Action::Quit),
            },
            update = updates.recv() => {
                let Some(update) = update else { break };
                // Only defer paints for consecutive deltas. Apply every update
                // immediately, including the first token, input and completion.
                let mut streaming = matches!(update, Update::Delta(_)) && !state.stream.is_empty();
                let mut effect = state.update(update);
                // Coalesce bursts of model tokens without starving the keyboard.
                for _ in 0..128 {
                    if !matches!(effect, Effect::None) { break; }
                    let Ok(next) = updates.try_recv() else { break };
                    streaming &= matches!(next, Update::Delta(_));
                    effect = state.update(next);
                }
                if streaming && Instant::now() < next_frame {
                    pending = true;
                    redraw = false;
                }
                effect
            },
            _ = sleep_until(next_frame), if pending => Effect::None,
            _ = ticks.tick(), if state.ticking() => {
                redraw = state.tick();
                Effect::None
            },
        };
        match effect {
            Effect::Send(action) => {
                let quit = action == Action::Quit;
                if actions.send(action).is_err() || quit {
                    break;
                }
            }
            Effect::Copy(text) => {
                state.clipboard = Some(Box::pin(
                    async move { Clipboard::Copy(copy_text(&text).await) },
                ));
            }
            Effect::SelectPane(pane, direction) => {
                // Target the originating pane, even if another client moved focus.
                let status = tokio::process::Command::new("tmux")
                    .args(["select-pane", "-t", &format!("%{pane}"), direction])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .status();
                let result = tokio::time::timeout(Duration::from_millis(500), status).await;
                if !matches!(result, Ok(Ok(status)) if status.success()) {
                    state.feedback("Could not switch tmux pane");
                }
            }
            Effect::OpenLink(None) => state.feedback("No link under cursor"),
            Effect::OpenLink(Some(url)) => {
                // xdg-open may live as long as the browser. Never hand off the TTY
                // or block navigation while we wait for its exit status.
                openers.spawn(async move {
                    tokio::process::Command::new("xdg-open")
                        .arg(url.as_str())
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .await
                        .is_ok_and(|status| status.success())
                });
            }
            Effect::External(program) => {
                // Stop the background event reader before handing the TTY to the child.
                input.stop().await?;
                disable_input()?;
                ratatui::try_restore()?;
                let outcome = program.run(&mut state).await;
                enable_raw_mode()?;
                execute!(stdout(), EnterAlternateScreen)?;
                enable_input()?;
                input = Input::start();
                // Fullscreen resize resets Ratatui's buffers without a cursor-position
                // query. Such a query would compete with the keyboard for terminal input.
                terminal.resize(terminal.size()?.into())?;
                match outcome {
                    Ok(Some(action)) => {
                        if actions.send(action).is_err() {
                            break;
                        }
                    }
                    Ok(None) => (),
                    Err(error) => {
                        state.update(Update::Notice(format!("{error:#}")));
                    }
                }
            }
            Effect::Clear => terminal.resize(terminal.size()?.into())?,
            Effect::None => (),
            Effect::Quit => break,
        }
    }
    input.stop().await
}

#[cfg(test)]
mod tests;
