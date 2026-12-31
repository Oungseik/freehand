use crate::{commands, model_catalog};
use anyhow::{Context, Result, bail, ensure};
use freehand_core::config::ConversationPreferences;
use freehand_core::context::{COMMANDS, Project};
use freehand_core::{Config, Event, Prompt, Record, Run, Session, Status, Summary, auth};
use freehand_openai::Client;
use freehand_tui::{Action, Entry, SessionChoice, Update, View};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io::Write, path::Path, time::Duration};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

fn view(s: &Session, ask: bool, settings: &Value) -> Result<View> {
    let project = Project::with_settings(&s.home, &s.config.workdir, settings)?;
    let commands = project.commands(s.config.project_instructions);
    let skills = commands
        .iter()
        .filter(|(_, c)| c.skill)
        .map(|(k, _)| k.clone())
        .collect();
    let mut cmds: BTreeMap<_, _> = commands
        .into_iter()
        .map(|(k, c)| (k, c.description))
        .collect();
    for &(k, d) in COMMANDS {
        cmds.insert(k.into(), d.into());
    }
    let mut history: Vec<_> = s
        .history
        .iter()
        .map(|entry| match entry {
            Record::Questions {
                description,
                result,
            } => Entry::Notice(freehand_core::questions::receipt(description, result)),
            Record::User {
                text,
                images,
                literal,
            } => Entry::User {
                text: text.clone(),
                images: *images,
                literal: *literal,
            },
            Record::Assistant { text } => Entry::Assistant(text.clone()),
            Record::Tool {
                command,
                description,
                result,
            } => Entry::Tool {
                command: command.clone(),
                description: description.clone(),
                result: result.clone(),
            },
        })
        .collect();
    // Saved diagnostics may include provider text, local paths or credentials.
    let failure = match s.meter.status.as_str() {
        "error" if s.can_retry() => {
            Some("Last request failed. Use /retry to continue from the saved conversation.")
        }
        "error" => Some("Last turn failed. Review the conversation before continuing."),
        "context_full" => {
            Some("Last turn ran out of context. Shorten the history or start a new session.")
        }
        _ => None,
    };
    if let Some(message) = failure {
        history.push(Entry::Notice(message.into()));
    }
    Ok(View {
        id: s.id.clone(),
        cwd: s.config.workdir.display().to_string(),
        model: s.config.api.model.clone(),
        effort: s.config.api.reasoning_effort.clone().unwrap_or_default(),
        fast: s.config.is_fast(),
        image_limit: s.config.image_limit(),
        meter: s.meter.display(&s.config),
        history,
        commands: cmds.into_iter().collect(),
        skills,
        file_roots: project.file_roots(settings),
        theme: settings["theme"].as_str().unwrap_or("auto").to_owned(),
        warning: auth::problem(&s.home)?.map(|_| "Type /login to sign in with ChatGPT.".into()),
        trust: (ask && project.trust.is_none()).then(|| project.root.display().to_string()),
    })
}

fn session_choice(row: Summary, preview: Option<String>, all: bool) -> SessionChoice {
    let label = if row.bookmark.is_some() {
        format!("★ {}", row.title)
    } else {
        row.title
    };
    let mut detail = preview.or(row.bookmark).unwrap_or_default();
    if all {
        if !detail.is_empty() {
            detail.push_str("  ·  ");
        }
        detail.push_str(&row.cwd.display().to_string());
    }
    SessionChoice {
        id: row.id,
        label,
        detail,
    }
}

fn file_count(count: usize) -> String {
    let unit = if count == 1 { "file" } else { "files" };
    format!("{count} {unit}")
}

fn entries(options: &[&str]) -> Vec<(String, String)> {
    options
        .iter()
        .map(|s| (s.to_string(), String::new()))
        .collect()
}

async fn copy(s: &Session, arg: &str) -> Result<String> {
    let index = if arg.is_empty() || arg == "code" {
        1
    } else {
        arg.parse::<usize>()?
    };
    let reply = s
        .history
        .iter()
        .rev()
        .filter_map(|r| {
            if let Record::Assistant { text } = r {
                Some(text.as_str())
            } else {
                None
            }
        })
        .nth(index.checked_sub(1).context("Number replies from 1")?)
        .context("No such reply")?;
    let data = if arg == "code" {
        reply
            .split("```")
            .nth(1)
            .and_then(|s| s.split_once('\n'))
            .map(|(_, s)| s)
            .context("No fenced code block")?
    } else {
        reply
    };
    freehand_tui::copy_text(data).await?;
    Ok("Copied to clipboard".into())
}

fn event(tx: &UnboundedSender<Update>, e: Event) {
    let update = match e {
        Event::Ask { request } => Update::Ask(request),
        Event::WaitForInput { id } => Update::WaitForInput(id),
        Event::CompactionStart { .. } => Update::Notice("Summarizing earlier context…".into()),
        Event::CompactionFailed { error } => {
            Update::Notice(format!("Summary unavailable · {error}"))
        }
        Event::Compaction {
            old_items,
            new_items,
            ..
        } => Update::Notice(format!(
            "Context summarized · {old_items} → {new_items} items"
        )),
        Event::ModelCall { .. } => return,
        Event::Text { delta } => Update::Delta(delta),
        Event::DiscardText => Update::DiscardText,
        Event::Assistant { text } => Update::Append(Entry::Assistant(text)),
        Event::ToolStart { args, output, .. } => Update::ToolStart {
            command: args["command"].as_str().unwrap_or("").into(),
            description: args["description"].as_str().unwrap_or("").into(),
            output,
        },
        Event::ToolEnd { result, .. } => Update::ToolEnd(result),
        Event::Meter { display } => Update::Meter(display),
        Event::Delivered {
            text,
            images,
            literal,
        } => Update::Append(Entry::User {
            text,
            images,
            literal,
        }),
        Event::Notice { text } => Update::Notice(text),
        Event::Retry { reason } => Update::Notice(format!("Retrying · {reason}")),
        Event::Reconnected => Update::Reconnected,
        Event::Reconnect {
            attempt, wait_ms, ..
        } => Update::Reconnect {
            attempt,
            wait: Duration::from_millis(wait_ms),
        },
        Event::ContextEdit { before, after, .. } => {
            Update::Notice(format!("Context edited · {before} → {after} items"))
        }
    };
    let _ = tx.send(update);
}

fn unsent(updates: &UnboundedSender<Update>, prompt: Prompt) {
    // The controller reopens unrecorded question forms separately, by ID.
    if prompt.reply_id.is_none() {
        let _ = updates.send(Update::Unsent(prompt));
    }
}

fn submit_while_busy(
    message: Prompt,
    can_queue: bool,
    queue: &UnboundedSender<Prompt>,
    updates: &UnboundedSender<Update>,
) {
    if !can_queue || (!message.literal && message.text.starts_with(['!', '/'])) {
        let _ = updates.send(Update::Notice(
            "Wait for the running turn to finish, or press Esc to stop.".into(),
        ));
        unsent(updates, message);
        return;
    }
    // The receiver stays with the controller until the work future is dropped.
    if let Err(e) = queue.send(message) {
        unsent(updates, e.0);
    } else {
        let _ = updates.send(Update::Notice("Queued for the next model call".into()));
    }
}

struct Controller {
    session: Session,
    updates: UnboundedSender<Update>,
    actions: UnboundedReceiver<Action>,
    questions: freehand_core::questions::Pending,
    client: Client,
    search: freehand_core::session::SearchCache,
}

impl Controller {
    fn update(&self, msg: Update) {
        let _ = self.updates.send(msg);
    }
    fn notice(&self, text: impl Into<String>) {
        self.update(Update::Notice(text.into()));
    }
    fn refresh(&self) -> Result<()> {
        let settings = self.session.home.settings()?;
        self.update(Update::Reset(view(&self.session, false, &settings)?));
        Ok(())
    }
    fn switch_session(&mut self, open: impl FnOnce(&Session) -> Result<Session>) -> Result<()> {
        let settings = self.session.home.settings()?;
        let preferences = ConversationPreferences::read(&settings, None)?;
        let mut next = open(&self.session)?;
        next.enter_terminal(preferences);
        // A saved project can have moved or been deleted. Never leave the
        // controller pointing at a different chat than the one on screen.
        let next_view = view(&next, false, &settings).with_context(|| {
            format!(
                "Cannot open session {} in {}",
                next.id,
                next.config.workdir.display()
            )
        })?;
        if next.id != self.session.id {
            self.questions = Default::default();
        }
        self.session = next;
        self.client.reset();
        self.update(Update::Reset(next_view));
        Ok(())
    }
    fn picker(&self, command: &str, options: Vec<(String, String)>) {
        if options.is_empty() {
            self.notice("No entries available.");
        } else {
            self.update(Update::Pick {
                command: command.into(),
                options,
            });
        }
    }

    async fn process(&mut self, mut initial: Option<String>, pick: bool, ask: bool) -> Result<()> {
        if ask {
            let Some(Action::Trust(trust)) = self.actions.recv().await else {
                return Ok(());
            };
            self.session.project()?.set_trust(trust)?;
            self.session.config.project_instructions = trust;
            self.session.persist_config()?;
            self.refresh()?;
        }
        if pick {
            self.slash("resume", "").await?;
        }
        loop {
            let action = if let Some(msg) = initial.take() {
                Action::Submit(msg.into())
            } else {
                let Some(action) = self.actions.recv().await else {
                    break;
                };
                action
            };
            let result = self.handle(action).await;
            for reply in self.questions.reopen_unsent() {
                self.update(Update::Reopen(reply));
            }
            match result {
                Ok(true) => break,
                Ok(false) => {}
                Err(e) => self.notice(format!("{e:#}")),
            }
        }
        Ok(())
    }

    async fn handle(&mut self, action: Action) -> Result<bool> {
        let prompt = match action {
            Action::Quit => return Ok(true),
            Action::Submit(prompt) => prompt,
            Action::Answer {
                session,
                id,
                answers,
            } if session == self.session.id => {
                let Some(prompt) = self.questions.respond(&id, answers) else {
                    return Ok(false);
                };
                prompt
            }
            Action::PreviewRewind {
                number,
                conversation,
            } => {
                let files = self.session.preview_rewind(number)?;
                let count = files.files().len();
                if count == 0 {
                    self.notice("No file changes to restore.");
                    if !conversation {
                        return Ok(false);
                    }
                }
                let label = match (conversation, count) {
                    (false, _) => "Restore files only",
                    (true, 0) => "Rewind conversation only",
                    (true, _) => "Rewind conversation and files",
                };
                self.update(Update::Confirm {
                    title: format!("Rewind #{number} · {}", file_count(count)),
                    choices: vec![(
                        label,
                        "",
                        Action::Rewind {
                            number,
                            conversation,
                            files: Some(files),
                        },
                    )],
                });
                return Ok(false);
            }
            Action::Rewind {
                number,
                conversation,
                files,
            } => {
                // Check the settings needed to redraw before changing history or files.
                let settings = conversation
                    .then(|| self.session.home.settings())
                    .transpose()?;
                let (draft, count) = self.session.rewind(number, conversation, files.as_ref())?;
                if let Some(settings) = settings {
                    self.questions = Default::default();
                    self.client.invalidate_context();
                    self.update(Update::Rewound {
                        view: view(&self.session, false, &settings)?,
                        draft,
                    });
                }
                let scope = if count > 0 {
                    format!("Restored {}", file_count(count))
                } else {
                    "Files unchanged".into()
                };
                self.notice(if conversation {
                    format!("Rewound · {scope}")
                } else {
                    scope
                });
                return Ok(false);
            }
            Action::AccountChanged { login } => {
                self.client.reset();
                if login && self.session.history.is_empty() {
                    let settings = self.session.home.settings()?;
                    let mut new = Config::new(
                        &self.session.config.workdir,
                        &settings,
                        &Default::default(),
                        true,
                    )?;
                    new.project_instructions = self.session.config.project_instructions;
                    self.session.config = new;
                    self.session.persist_config()?;
                }
                self.refresh()?;
                self.notice(if login {
                    "Signed in with ChatGPT."
                } else {
                    "Signed out of ChatGPT."
                });
                return Ok(false);
            }
            _ => return Ok(false),
        };
        let text = prompt.text.as_str();
        if !prompt.literal
            && let Some(input) = text.strip_prefix('/')
        {
            let (cmd, args) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
            if matches!(cmd, "quit" | "exit") {
                return Ok(true);
            }
            if cmd == "retry" {
                if !args.trim().is_empty() || !prompt.images.is_empty() {
                    self.update(Update::Prefill(prompt));
                    bail!("Use /retry without text or images.");
                }
                return self.work(None).await;
            }
            if self.slash(cmd, args.trim()).await? {
                return Ok(false);
            }
            let s = &self.session;
            let project = match Project::discover(&s.home, &s.config.workdir) {
                Ok(project) => project,
                Err(error) => {
                    self.update(Update::Prefill(prompt));
                    return Err(error);
                }
            };
            if !project
                .commands(s.config.project_instructions)
                .contains_key(&cmd.to_lowercase())
            {
                self.notice(format!(
                    "Unknown command /{cmd}. Type /help to see the commands."
                ));
                self.update(Update::Prefill(prompt));
                return Ok(false);
            }
        }
        self.work(Some(prompt)).await
    }

    async fn work(&mut self, mut pending: Option<Prompt>) -> Result<bool> {
        self.update(Update::Busy(true));
        let cancel = CancellationToken::new();
        let (queue, mut incoming) = unbounded_channel();
        let tx = &self.updates;
        let s = &mut self.session;
        let id = s.id.clone();
        let mut closing = false;
        let shell = pending
            .as_ref()
            .is_some_and(|p| !p.literal && p.text.starts_with('!'));
        let future = async {
            if shell {
                // A local command might already have run. Never offer to replay it.
                let prompt = pending.take().unwrap();
                let line = &prompt.text[1..];
                let share = !line.starts_with('!');
                let cmd = line.strip_prefix('!').unwrap_or(line).trim();
                ensure!(!cmd.is_empty(), "Add a command after !");
                let _ = tx.send(Update::ToolStart {
                    command: cmd.into(),
                    description: if share {
                        "Shared shell"
                    } else {
                        "Private shell"
                    }
                    .into(),
                    output: None,
                });
                let output = s.local_shell(cmd, share, &cancel).await?;
                let _ = tx.send(Update::ToolEnd(output));
            } else {
                let emit = |e| event(tx, e);
                let (status, summary) = s
                    .submit(
                        &mut pending,
                        Run {
                            client: &mut self.client,
                            cancel: &cancel,
                            incoming: Some(freehand_core::engine::InteractiveInput {
                                prompts: &mut incoming,
                                questions: &self.questions,
                            }),
                            emit: &emit,
                            resumed: true,
                        },
                    )
                    .await?;
                if !matches!(status, Status::Done | Status::Replied) {
                    let _ = tx.send(Update::Notice(summary));
                    if s.can_retry() {
                        let _ = tx.send(Update::Notice(
                            "Use /retry to continue from the saved conversation.".into(),
                        ));
                    }
                    return Ok(false);
                }
            }
            Ok::<_, anyhow::Error>(true)
        };
        let result = {
            tokio::pin!(future);
            loop {
                tokio::select! {
                    done = &mut future => break done,
                    action = self.actions.recv(), if !closing => match action {
                        None | Some(Action::Quit) => {
                            closing = true;
                            cancel.cancel();
                        }
                        Some(Action::Cancel) => cancel.cancel(),
                        Some(Action::Answer {session, id: question, answers}) if session == id => {
                            if let Some(prompt) = self.questions.respond(&question, answers) {
                                submit_while_busy(prompt, !shell && !cancel.is_cancelled(), &queue, tx);
                            }
                        }
                        Some(Action::Submit(message)) => {
                            submit_while_busy(message, !shell && !cancel.is_cancelled(), &queue, tx);
                        }
                        _ => {}
                    }
                }
            }
        };
        let success = !cancel.is_cancelled() && matches!(result, Ok(true));
        self.questions.finish_turn(success);
        if !success {
            self.update(Update::DiscardTurnQuestions);
        }
        // Esc, errors and turn limits can all end work before the next model call.
        if let Some(prompt) = pending {
            unsent(&self.updates, prompt);
        }
        while let Ok(prompt) = incoming.try_recv() {
            unsent(&self.updates, prompt);
        }
        self.update(Update::Busy(false));
        result?;
        Ok(closing)
    }

    async fn slash(&mut self, cmd: &str, arg: &str) -> Result<bool> {
        let s = &self.session;
        let cfg = &s.config;
        match cmd {
            "help" => self.notice(concat!(
                "Freehand  ·  Enter to send, Alt-Enter for a newline, Esc to interrupt\n",
                "F2 answer questions  ·  F3 skip  ·  Esc return to draft\n",
                "In questions: ↑↓ or number to choose  ·  ←→ to move  ·  Enter to confirm\n",
                "Ctrl-V attaches an image  ·  Backspace at start removes the last one\n",
                "Ctrl-U deletes back to line start  ·  In menus: Ctrl-J/N next, Ctrl-K/P previous\n",
                "Ctrl-K output  ·  Ctrl-J input  ·  Shift-Tab toggle panes\n",
                "In output: hjkl move  ·  v/V select  ·  y copy  ·  i return\n",
                "In output: [ previous prompt  ·  ] next prompt\n",
                "Wheel or PgUp/PgDn to scroll  ·  End to jump to latest  ·  Ctrl-F find\n",
                "Tab/Enter on a tool title toggles its output  ·  Ctrl-R history\n",
                "Esc Esc rewind with an empty draft\n",
                "!command shares output  ·  !!command keeps it private  ·  @ completes paths\n",
                "/add-dir PATH  /remove-dir [PATH]  ·  /skill anywhere in a prompt\n",
                "/model  /effort  /fast  /theme  /login  /logout  /skills  /status  /mcp\n",
                "/init  /review  /context  /diff [all|PATH]  /undo  /retry  /copy [N|code]\n",
                "/bookmark [NOTE]  /unbookmark  /bookmarks [--all] [TEXT]  /search TEXT\n",
                "/new  /resume  /rewind  /rename NAME  /fork  /export [PATH]  /quit"
            )),
            "status" | "usage" => self.notice(format!(
                "ChatGPT WebSocket · {} · {} · {}\n{}\n{}\n{}",
                cfg.api.model,
                if cfg.is_fast() { "Fast" } else { "Standard" },
                s.id,
                s.meter.display(cfg),
                s.path.display(),
                auth::status(&s.home)?.0
            )),
            "add-dir" | "remove-dir" => {
                let project = s.project()?;
                if arg.is_empty() {
                    let roots = project.file_roots(&s.home.settings()?);
                    if cmd == "remove-dir" {
                        let options = roots.iter().map(|p| (p.display().to_string(), String::new()));
                        self.picker(cmd, options.collect());
                    } else {
                        let paths = std::iter::once(&project.cwd).chain(&roots)
                            .map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n");
                        self.notice(format!("/add-dir PATH  ·  @ search directories:\n{paths}"));
                    }
                } else {
                    let add = cmd == "add-dir";
                    let path = project.change_file_root(arg, add)?;
                    self.update(Update::FileRoots(project.file_roots(&s.home.settings()?)));
                    self.notice(format!("{} {}", if add { "Added" } else { "Removed" }, path.display()));
                }
            }
            "skills" => self.notice(commands::skills(&s.project()?, cfg.project_instructions)),
            "mcp" => {
                let settings = s.home.settings()?;
                let names = settings["mcp_servers"]
                    .as_object()
                    .map(|map| map.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                if names.is_empty() {
                    self.notice("No servers. Add one with freehand mcp add NAME -- COMMAND.");
                } else {
                    self.notice(format!(
                        "{}\nUse !freehand mcp tools NAME to list tools.",
                        names.join("\n")
                    ));
                }
            }
            "login" | "logout" => {
                ensure!(
                    arg.is_empty() || arg == "chatgpt",
                    "Freehand only supports ChatGPT. Use /{cmd}."
                );
                self.update(Update::Account {
                    login: cmd == "login",
                });
            }
            "rewind" if arg.is_empty() => self.picker(cmd, s.prompts().rev()
                .map(|(n, text)| (n.to_string(), text.to_owned())).collect()),
            "rewind" => {
                let number = arg.parse().context("Use /rewind to choose a prompt")?;
                let (text, files) = s.rewind_options(number)?;
                let detail = match files {
                    Ok(true) => "Keep file changes",
                    Ok(false) => "No file snapshot",
                    Err(_) => "Unreadable file history",
                };
                let chat = Action::Rewind { number, conversation: true, files: None };
                let mut choices = vec![("Conversation only", detail, chat)];
                if matches!(files, Ok(true)) {
                    let preview = |conversation| Action::PreviewRewind { number, conversation };
                    choices.push(("Conversation and files", "Preview files", preview(true)));
                    choices.push(("Files only", "Preview files", preview(false)));
                }
                self.update(Update::Confirm {
                    title: format!("Rewind before #{number}: {}", text.replace('\n', " ")),
                    choices,
                });
            }
            "context" => {
                let path = s.path.join("transcript.json");
                ensure!(path.is_file(), "Send a message to start the transcript");
                self.update(Update::Edit { path });
            }
            "bookmark" => {
                s.set_bookmark(Some(arg))?;
                self.notice("★ Session bookmarked. Find it in /bookmarks.");
            }
            "unbookmark" => {
                ensure!(arg.is_empty(), "Usage: /unbookmark");
                s.set_bookmark(None)?;
                self.notice("Bookmark removed.");
            }
            "bookmarks" => {
                let (first, rest) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
                let all = first == "--all";
                let query = if all { rest.trim() } else { arg };
                let rows = s.home.bookmarks((!all).then_some(&cfg.workdir), query)?;
                if rows.is_empty() {
                    self.notice(if !query.is_empty() {
                        "No matching bookmarks."
                    } else if all {
                        "No bookmarks yet. Use /bookmark to save a session."
                    } else {
                        "No bookmarks here. Use /bookmark to save a session."
                    });
                } else {
                    self.update(Update::Sessions {
                        title: if all { "All bookmarks" } else { "Bookmarks" },
                        choices: rows.into_iter().map(|r| session_choice(r, None, all)).collect(),
                    });
                }
            }
            "search" => {
                let home = s.home.clone();
                let cwd = cfg.workdir.clone();
                let query = arg.to_owned();
                let mut cache = std::mem::take(&mut self.search);
                let (cache, results) = tokio::task::spawn_blocking(move || {
                    let results = cache.search(&home, &cwd, &query);
                    (cache, results)
                }).await?;
                self.search = cache;
                let results = results?;
                if results.is_empty() {
                    self.notice("No matching messages in this directory.");
                } else {
                    self.update(Update::Sessions {
                        title: "Search results",
                        choices: results.into_iter().map(|(r, preview)| session_choice(r, Some(preview), false)).collect(),
                    });
                }
            }
            "resume" if arg.is_empty() => {
                let choices: Vec<_> = s.home.list(Some(&cfg.workdir))?.into_iter()
                    .filter(Summary::can_resume)
                    .map(|r| session_choice(r, None, false)).collect();
                if choices.is_empty() {
                    self.notice("No sessions here yet.");
                } else {
                    self.update(Update::Sessions { title: "Resume", choices });
                }
            }
            "resume" => {
                let row = s
                    .home
                    .find(arg)?
                    .context("No single session matches that ID")?;
                self.switch_session(|s| Session::open(&s.home, &row.id))?;
            }
            "new" | "clear" => {
                self.switch_session(|s| Session::create(&s.home, s.config.clone(), true))?;
            }
            "rename" => {
                let _guard = s.lock()?;
                s.rename(arg)?;
                self.notice(format!("Renamed to {arg}"));
            }
            "fork" | "branch" => {
                self.switch_session(Session::fork)?;
            }
            "export" => {
                let path = if arg.is_empty() {
                    cfg.workdir.join(format!("freehand-{}.html", s.id))
                } else {
                    cfg.workdir.join(arg)
                };
                let html = matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("html" | "htm")
                );
                fs::File::create_new(&path)?.write_all(s.export(html).as_bytes())?;
                self.notice(format!("Exported to {}", path.display()));
            }
            "copy" => self.notice(copy(s, arg).await?),
            "diff" => {
                let _lock = s.lock()?;
                let path = (!matches!(arg, "" | "all")).then(|| Path::new(arg));
                let diff = s.snapshots().diff(arg == "all", path)?;
                self.notice(if diff.is_empty() {
                    "No changes".into()
                } else {
                    diff
                });
            }
            "undo" => {
                let _lock = s.lock()?;
                self.notice(format!("Restored {}", file_count(s.snapshots().undo()?.len())));
            }
            "model" if arg.is_empty() => {
                let models = model_catalog::fetch(&s.home).await?;
                self.picker(
                    cmd,
                    models
                        .into_iter()
                        .map(|model| {
                            let mut label = model.label;
                            if model.id == cfg.api.model {
                                label.push_str(" · current");
                            }
                            (model.id, label)
                        })
                        .collect(),
                );
            }
            "fast" => {
                let enabled = match arg {
                    "" => !cfg.is_fast(),
                    "on" => true,
                    "off" => false,
                    _ => bail!("Use /fast, /fast on or /fast off"),
                };
                if enabled && !cfg.is_fast() {
                    let models = model_catalog::fetch(&s.home).await?;
                    ensure!(
                        models.iter().any(|m| m.id == cfg.api.model && m.supports_fast),
                        "Fast mode is unavailable for {}.",
                        cfg.api.model
                    );
                }
                self.session.set_fast(enabled)?;
                self.refresh()?;
                self.notice(if enabled {
                    "Fast mode on · Uses more of your plan allowance."
                } else {
                    "Fast mode off · Standard speed."
                });
            }
            "effort" if arg.is_empty() => self.picker(
                cmd,
                entries(&["none", "low", "medium", "high", "xhigh", "max"]),
            ),
            "model" | "effort" => {
                if cmd == "model" {
                    self.session.change_model(arg)?;
                } else {
                    ensure!(
                        matches!(arg, "none" | "low" | "medium" | "high" | "xhigh" | "max"),
                        "Unknown effort"
                    );
                    self.session.config.api.reasoning_effort = Some(arg.into());
                }
                self.session.persist_config()?;
                self.refresh()?;
                self.notice(format!("{cmd} · {arg}"));
            }
            "theme" if arg.is_empty() => self.picker(cmd, entries(&["auto", "dark", "light"])),
            "theme" => {
                ensure!(
                    matches!(arg, "auto" | "dark" | "light"),
                    "Choose auto, dark or light"
                );
                s.home.update(|v| {
                    v["theme"] = json!(arg);
                    Ok(())
                })?;
                self.update(Update::Theme(arg.into()));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

pub async fn start(
    session: Session,
    initial: Option<String>,
    pick: bool,
    new: bool,
    settings: &Value,
) -> Result<()> {
    let initial_view = view(&session, new, settings)?;
    let ask = initial_view.trust.is_some();
    let (tx, actions) = unbounded_channel();
    let (updates, rx) = unbounded_channel();
    let mut controller = Controller {
        session,
        updates,
        actions,
        questions: Default::default(),
        client: Client::default(),
        search: Default::default(),
    };
    let ui = tokio::spawn(freehand_tui::run(initial_view, tx, rx));
    let result = controller.process(initial, pick, ask).await;
    controller.update(Update::Quit);
    ui.await??;
    result?;
    if !controller.session.history.is_empty() {
        // A terminal hangup can also end the session. The hint is best effort.
        let _ = writeln!(
            std::io::stdout(),
            "Resume with freehand --resume {}",
            controller.session.id
        );
    }
    Ok(())
}
