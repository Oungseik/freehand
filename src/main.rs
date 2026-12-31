//! Freehand's Linux entry point. Both modes use the same agent.
#[cfg(not(target_os = "linux"))]
compile_error!("Freehand targets Linux only.");

mod commands;
mod interactive;
mod mcp;
mod model_catalog;

use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use freehand_core::config::ConversationPreferences;
use freehand_core::{Config, Event, Home, Overrides, Run, Session, Status, auth, context::Project};
use freehand_openai::Client;
use serde_json::json;
use std::{
    env,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    process::ExitCode,
};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(
    version,
    about = "A terminal coding agent with one Bash tool and editable context",
    after_help = "Run without a command for Ratatui. Bash runs with your permissions, without a sandbox or confirmation. Use a container or VM for untrusted work.",
    subcommand_precedence_over_arg = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// First interactive message
    #[arg(value_name = "MESSAGE", conflicts_with = "task")]
    message: Option<String>,
    /// Run without the UI. Use - to read the task from standard input
    #[arg(short = 'p', long = "print", value_name = "TASK")]
    task: Option<String>,
    /// Stream JSON events, ending with one result
    #[arg(long, requires = "task")]
    json: bool,
    /// Continue the last session in this directory
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    latest: bool,
    /// Resume a session by unique ID prefix, or open the picker
    #[arg(long,num_args=0..=1,default_missing_value="",value_name="ID")]
    resume: Option<String>,
    /// Copy a resumed session before continuing it
    #[arg(long, alias = "fork-session")]
    fork: bool,
    #[command(flatten)]
    endpoint: Endpoint,
}

#[derive(ValueEnum, Clone, Copy)]
enum Effort {
    None,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Args)]
struct Endpoint {
    /// Supported ChatGPT model ID (see `freehand models`)
    #[arg(long, global = true)]
    model: Option<String>,
    /// Override reasoning effort
    #[arg(long, global = true, value_enum)]
    effort: Option<Effort>,
}
impl Endpoint {
    fn overrides(&self) -> Overrides {
        Overrides {
            model: self.model.clone(),
            effort: self
                .effort
                .and_then(|e| e.to_possible_value())
                .map(|v| v.get_name().into()),
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Sign in with ChatGPT to use your plan
    Login(commands::Login),
    /// Sign out and revoke the ChatGPT refresh token
    Logout,
    /// Show ChatGPT sign-in status
    Status,
    /// List supported models available to your ChatGPT account
    Models {
        #[arg(long)]
        sync: bool,
    },
    /// Send a small live request to verify connectivity and authentication
    Check,
    /// Show the skills available to this folder
    Skills,
    /// List, export or move a session to trash
    Sessions {
        #[arg(value_enum, default_value = "list")]
        action: SessionAction,
        id: Option<String>,
        #[arg(long)]
        all: bool,
        /// Only list bookmarked conversations, including their notes
        #[arg(long, conflicts_with = "id")]
        bookmarked: bool,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        html: bool,
        #[arg(short, long)]
        yes: bool,
    },
    /// Find sessions containing this text in the current directory
    Search { query: String },
    /// Inspect recorded model requests or verify their hashes
    Trace {
        id: Option<String>,
        #[arg(long, conflicts_with = "verify")]
        request: Option<u64>,
        #[arg(long)]
        verify: bool,
        #[arg(short, long, requires = "request")]
        output: Option<PathBuf>,
    },
    /// Manage and call Model Context Protocol servers
    Mcp(mcp::Mcp),
    /// Aggregate local session usage
    Stats {
        #[arg(long, default_value_t = 7.)]
        days: f64,
        #[arg(long)]
        by_model: bool,
    },
    /// Check the local environment without making API calls
    Doctor,
    /// Remove unused file snapshots and expired session trash
    Gc {
        /// Minimum age of trash entries only; undo checkpoints never expire by age
        #[arg(long, default_value_t = 30.)]
        days: f64,
        /// Preview cleanup without removing anything
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum SessionAction {
    List,
    Export,
    Rm,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Cli::parse();
    match run(args).await {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn usage_error(text: &str, json: bool) -> u8 {
    eprintln!("{text}");
    if json {
        println!(
            "{}",
            json!({"type":"result","status":"error","summary":text})
        );
    }
    2
}

async fn run(args: Cli) -> Result<u8> {
    let home = Home::resolve()?;
    let settings = match home.settings() {
        Ok(v) => v,
        Err(e) => return Ok(usage_error(&format!("{e:#}"), args.json)),
    };
    let overrides = args.endpoint.overrides();
    if let Some(command) = args.command {
        ensure!(
            args.task.is_none() && args.message.is_none(),
            "Give a command or a message"
        );
        return commands::execute(&home, command, overrides).await;
    }
    if args.fork && !args.latest && args.resume.is_none() {
        return Ok(usage_error(
            "--fork requires --resume or --continue",
            args.json,
        ));
    }
    let mut task = args.task;
    if let Some(text) = task.as_mut() {
        if text.trim() == "-" {
            text.clear();
            io::stdin().read_to_string(text)?;
        }
        *text = text.trim().to_owned();
        if text.is_empty() {
            return Ok(usage_error(
                "No task: give it after -p, or use `-p -` and write it to standard input.",
                args.json,
            ));
        }
    } else if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(usage_error(
            "Interactive mode requires a terminal. Use freehand -p TASK or freehand -p -.",
            false,
        ));
    }
    // Validate before creating a session or copying an existing conversation.
    let preferences = if task.is_none() {
        match ConversationPreferences::read(&settings, None) {
            Ok(prefs) => prefs,
            Err(e) => return Ok(usage_error(&format!("{e:#}"), false)),
        }
    } else {
        ConversationPreferences::default()
    };
    let cwd = env::current_dir()?;
    let pick = args.resume.as_deref() == Some("") && task.is_none();
    let previous = if let Some(prefix) = args.resume.as_deref().filter(|s| !s.is_empty()) {
        let Some(row) = home.find(prefix)? else {
            return Ok(usage_error(
                &format!("No single session matches '{prefix}' (see `freehand sessions --all`)."),
                args.json,
            ));
        };
        Some(row)
    } else if args.latest || args.resume.is_some() {
        let row = home
            .list(Some(&cwd))?
            .into_iter()
            .find(freehand_core::Summary::can_resume);
        if row.is_none() {
            eprintln!("No earlier session in this directory; starting a new one.");
        }
        row
    } else {
        None
    };
    let resumed = previous.is_some();
    let mut session = if let Some(row) = previous {
        let mut s = Session::open(&home, &row.id)?;
        if let Some(model) = overrides.model {
            s.change_model(&model)?;
        }
        if let Some(effort) = overrides.effort {
            s.config.api.reasoning_effort = Some(effort);
        }
        if args.fork { s.fork()? } else { s }
    } else {
        let project = Project::with_settings(&home, &cwd, &settings)?;
        let mut cfg = match Config::new(&cwd, &settings, &overrides, task.is_none()) {
            Ok(cfg) => cfg,
            Err(e) => return Ok(usage_error(&format!("{e:#}"), args.json)),
        };
        cfg.project_instructions = project.trust == Some(true);
        if task.is_some() {
            if !cfg.project_instructions && project.has_local_context() {
                eprintln!(
                    "This folder is not trusted, so its AGENTS.md and project skills are left out. To load them, run `freehand` here once and trust the folder."
                );
            }
            if let Some(problem) = auth::problem(&home)? {
                return Ok(usage_error(&problem, args.json));
            }
        }
        Session::create(&home, cfg, task.is_none())?
    };
    if let Some(task) = task {
        headless(&mut session, &task, args.json, resumed).await
    } else {
        session.enter_terminal(preferences);
        interactive::start(session, args.message, pick, !resumed, &settings).await?;
        Ok(0)
    }
}

fn print_event(event: Event, json: bool) {
    if json {
        if !matches!(event, Event::Assistant { .. } | Event::Meter { .. }) {
            println!(
                "{}",
                serde_json::to_string(&event).expect("serializable agent event")
            );
            let _ = io::stdout().flush();
        }
    } else {
        match event {
            Event::ToolStart { name, args, .. } => eprintln!(
                "{name}  {}",
                args["description"]
                    .as_str()
                    .or_else(|| args["command"].as_str())
                    .unwrap_or("")
                    .escape_default()
            ),
            Event::ToolEnd { result, .. } => {
                eprintln!("  {}", result.lines().last().unwrap_or("").escape_default())
            }
            Event::ContextEdit { before, after, .. } => {
                eprintln!("Context edited · {before} → {after} items")
            }
            Event::CompactionStart { .. } => eprintln!("Summarizing earlier context"),
            Event::Compaction {
                old_items,
                new_items,
                ..
            } => eprintln!("Context summarized · {old_items} → {new_items} items"),
            Event::CompactionFailed { error } => eprintln!("Summary unavailable · {error}"),
            Event::Retry { reason } => eprintln!("Retrying · {reason}"),
            Event::Reconnected => eprintln!("Reconnected"),
            Event::Reconnect {
                attempt,
                wait_ms,
                reason,
            } => {
                eprintln!(
                    "Reconnecting in {}s · attempt {attempt} · {reason}",
                    wait_ms as f64 / 1000.0
                )
            }
            Event::Notice { text } => eprintln!("{text}"),
            Event::ModelCall { turn } => eprintln!("Turn {turn}"),
            _ => {}
        }
    }
}

async fn headless(session: &mut Session, task: &str, json: bool, resumed: bool) -> Result<u8> {
    let mut client = Client::default();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let signal = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            stop.cancel();
        }
    });
    if json {
        println!(
            "{}",
            json!({"type":"session","schema":1,"id":session.id,"path":session.path,"version":env!("CARGO_PKG_VERSION"),"resumed":resumed})
        );
    }
    let (status, summary) = session
        .submit(
            &mut Some(task.into()),
            Run {
                client: &mut client,
                cancel: &cancel,
                incoming: None,
                emit: &|e| print_event(e, json),
                resumed,
            },
        )
        .await
        .unwrap_or_else(|e| (Status::Error, format!("{e:#}")));
    signal.abort();
    if json {
        println!(
            "{}",
            json!({"type":"result","status":status,"summary":summary,"session":session.path,"model":session.config.api.model,"usage":session.meter.usage()})
        );
    } else {
        eprintln!(
            "{} · {} · session {}",
            session.meter.display(&session.config),
            status.name(),
            session.path.display()
        );
        if status.exit_code() == 0 {
            println!("{summary}");
        } else {
            eprintln!("{summary}");
        }
    }
    Ok(status.exit_code())
}
