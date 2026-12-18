//! Interactive terminal for Freehand. The controller owns the agent and all persistent state.

mod input;
mod render;

use std::io::{self, Write, stdout};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use crossterm::{
    cursor::Show,
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, enable_raw_mode},
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use input::{Effect, State};

#[derive(Debug, Default)]
pub struct View {
    pub id: String,
    pub cwd: String,
    pub model: String,
    pub provider: String,
    pub effort: String,
    pub meter: String,
    pub history: Vec<Entry>,
    pub commands: Vec<(String, String)>,
    pub warning: Option<String>,
    pub theme: String,
    pub trust: Option<String>,
}

#[derive(Debug)]
pub enum Entry {
    User(String),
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
pub enum Update {
    Reset(View),
    Append(Entry),
    Busy(bool),
    Meter(String),
    Delta(String),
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
    Edit {
        path: PathBuf,
    },
    Account {
        login: bool,
        service: String,
    },
    Prefill(String),
    Theme(String),
    Quit,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Submit(String),
    Trust(bool),
    AccountChanged { login: bool, service: String },
    Cancel,
    Quit,
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = execute!(stdout(), DisableBracketedPaste, Show);
        ratatui::restore();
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
        state.prefill(text.trim_end_matches('\n'));
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum External {
    Edit(Option<PathBuf>),
    Account { login: bool, service: String },
}

impl External {
    async fn run(self, state: &mut State) -> Result<Option<Action>> {
        match self {
            Self::Edit(path) => {
                edit(path.as_deref(), state).await?;
                Ok(None)
            }
            Self::Account { login, service } => {
                // The normal CLI handles hidden input. Neither credentials nor output
                // from the account process enter this terminal's conversation.
                let mut command = account_command(login, &service)?;
                let success = command.status().await.is_ok_and(|s| s.success());
                ensure!(
                    success,
                    "Account command failed. Check the terminal for details."
                );
                Ok(Some(Action::AccountChanged { login, service }))
            }
        }
    }
}

fn account_command(login: bool, service: &str) -> Result<tokio::process::Command> {
    ensure!(
        !service.is_empty()
            && !service.starts_with('-')
            && service
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "Invalid account service"
    );
    let mut command = tokio::process::Command::new(std::env::current_exe()?);
    command
        .arg(if login { "login" } else { "logout" })
        .arg(service)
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
            while !tx.is_closed() {
                let event = match event::poll(Duration::from_millis(30)) {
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
    execute!(stdout(), EnableBracketedPaste)?;
    let mut input = Input::start();
    let mut state = State::new(initial);
    let mut ticks = tokio::time::interval(Duration::from_millis(60));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut redraw = true;
    loop {
        if redraw {
            terminal.draw(|f| state.render(f))?;
        }
        redraw = true;
        let effect = tokio::select! {
            event = input.events.recv() => match event.transpose()? {
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => state.key(key),
                Some(Event::Paste(text)) => { state.paste(&text); Effect::None }
                Some(_) => Effect::None,
                None => Effect::Send(Action::Quit),
            },
            update = updates.recv() => {
                let Some(update) = update else { break };
                let mut effect = state.update(update);
                // Coalesce bursts of model tokens without starving the keyboard.
                for _ in 0..128 {
                    if !matches!(effect, Effect::None) { break; }
                    let Ok(next) = updates.try_recv() else { break };
                    effect = state.update(next);
                }
                effect
            },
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
            Effect::External(program) => {
                // Stop the background event reader before handing the TTY to the child.
                input.stop().await?;
                execute!(stdout(), DisableBracketedPaste, Show)?;
                ratatui::try_restore()?;
                let outcome = program.run(&mut state).await;
                enable_raw_mode()?;
                execute!(stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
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
