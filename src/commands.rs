use super::{Command, SessionAction, mcp, model_catalog};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Local};
use freehand_core::{Config, Home, Overrides, Session, auth, context::Project, now, read_json};
use freehand_openai::{Client, Request};
use serde_json::json;
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

#[derive(clap::Args)]
pub struct Login {
    // Retain compatibility with the previous ChatGPT setup command.
    #[arg(long, hide = true)]
    default: bool,
    #[arg(long, default_value_t = 1455)]
    port: u16,
    #[arg(long)]
    new_account: bool,
    #[arg(long)]
    no_browser: bool,
}

async fn login(home: &Home, options: Login) -> Result<()> {
    auth::login(home, options.port, options.no_browser, options.new_account).await?;
    let choices = match model_catalog::fetch(home).await {
        Ok(models) => models,
        Err(e) => {
            eprintln!("Could not load ChatGPT models. Retry with `freehand models --sync`. {e}");
            Vec::new()
        }
    };
    home.update(|v| {
        v["auth"] = json!("chatgpt");
        if let Some(selected) = model_catalog::sync(v, &choices) {
            println!("ChatGPT model · {} ({})", selected.label, selected.id);
        }
        Ok(())
    })
}

pub fn skills(project: &Project, trusted: bool) -> String {
    let found = project.skills(trusted);
    let mut lines = Vec::new();
    for s in &found {
        lines.push(format!(
            "{}  {}\n    {}",
            s.name,
            s.description.chars().take(100).collect::<String>(),
            s.path.display()
        ));
    }
    if found.is_empty() {
        lines.push("No skills found. Add NAME/SKILL.md under one of these directories.".to_owned());
        for d in project.skill_dirs(trusted) {
            lines.push(format!("  {}", d.display()));
        }
    }
    if !trusted {
        lines.push("This folder is not trusted, so its own skills are left out.".into());
    }
    lines.join("\n")
}

async fn models(home: &Home, sync: bool) -> Result<()> {
    let models = model_catalog::fetch(home).await?;
    for m in &models {
        println!("{}", m.id);
    }
    if sync {
        home.update(|v| {
            model_catalog::sync(v, &models);
            Ok(())
        })?;
    }
    Ok(())
}

fn doctor(home: &Home, cwd: &Path) -> Result<()> {
    let project = Project::load(home, cwd)?;
    let bash = std::process::Command::new("bash")
        .arg("--version")
        .output()?
        .status
        .success();
    let private = home.0.metadata()?.permissions().mode() & 0o077 == 0;
    let cfg = Config::new(cwd, &home.settings()?, &Overrides::default(), false)?;
    println!(
        "Freehand {} · Linux {}\nHome  {}\nBash  {}\nWorking directory  {}\nProject instructions  {}\nModel  ChatGPT · {}",
        env!("CARGO_PKG_VERSION"),
        env::consts::ARCH,
        home.0.display(),
        if bash { "available" } else { "missing" },
        cwd.display(),
        if project.trust == Some(true) {
            "trusted"
        } else {
            "disabled"
        },
        cfg.api.model
    );
    if !private {
        println!("Warning: Freehand home is accessible to other users. Set permissions to 0700.");
    }
    if let Some(reason) = auth::problem(home)? {
        println!("{reason}");
    }
    println!("Bash runs without a sandbox or approval prompts.");
    Ok(())
}

fn gc(home: &Home, days: f64, dry: bool) -> Result<()> {
    ensure!(days.is_finite() && days >= 0., "--days must be nonnegative");
    let root = home.0.join("trash");
    ensure!(!root.is_symlink(), "Refusing a symlinked trash directory");
    for entry in fs::read_dir(home.0.join("sessions"))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(id) = name.to_str() else { continue };
        match home.collect_snapshots(id, dry) {
            Ok(Some(report)) if report.checkpoints > 0 || report.blobs > 0 => println!(
                "{id} · {} · old checkpoints: {}, unused snapshot blobs: {} ({} bytes)",
                if dry { "Would remove" } else { "Removed" },
                report.checkpoints,
                report.blobs,
                report.bytes,
            ),
            Err(e) => eprintln!("Skipped snapshots for {id}: {e}"),
            _ => (),
        }
    }
    if !root.exists() {
        println!("Trash is empty.");
        return Ok(());
    }
    for dir in fs::read_dir(root)? {
        let dir = dir?;
        if !dir.file_type()?.is_dir() {
            continue;
        }
        let marker = dir.path().join(".trashed");
        if !marker.symlink_metadata().is_ok_and(|m| m.is_file()) {
            continue;
        }
        if marker
            .metadata()?
            .modified()?
            .elapsed()
            .unwrap_or_default()
            .as_secs_f64()
            >= days * 86400.
        {
            if !dry {
                fs::remove_dir_all(dir.path())?;
            }
            println!(
                "{} {}",
                if dry { "Would remove" } else { "Removed" },
                dir.path().display()
            );
        }
    }
    Ok(())
}

pub async fn execute(home: &Home, cmd: Command, args: Overrides) -> Result<u8> {
    let cwd = env::current_dir()?;
    match cmd {
        Command::Trace {
            id,
            request,
            verify,
            output,
        } => {
            let row = if let Some(id) = id {
                home.find(&id)?
                    .context("No single session matches that ID")?
            } else {
                home.list(Some(&cwd))?
                    .into_iter()
                    .find(|r| r.meter.turn > 0)
                    .context("No session here yet (pass a session ID).")?
            };
            freehand_core::trace::show(home, &row.id, request, verify, output.as_deref())?;
        }
        Command::Status => {
            let (text, any) = auth::status(home)?;
            println!("{text}");
            return Ok(u8::from(!any));
        }
        Command::Login(opts) => login(home, opts).await?,
        Command::Logout => auth::logout(home).await?,
        Command::Doctor => doctor(home, &cwd)?,
        Command::Skills => {
            let p = Project::load(home, &cwd)?;
            println!("{}", skills(&p, p.trust == Some(true)));
        }
        Command::Mcp(opts) => mcp::run(home, opts).await?,
        Command::Models { sync } => models(home, sync).await?,
        Command::Check => {
            let mut cfg = Config::new(&cwd, &home.settings()?, &args, false)?;
            // A diagnostic should report an outage, not wait for it to end.
            cfg.api.retry.unbounded_connection_retries = false;
            let mut client = Client::default();
            let mut refresh = false;
            let reply = loop {
                let access = auth::access(home, refresh).await?;
                let result = client
                    .complete(Request {
                        api: &cfg.api,
                        access: &access,
                        session_id: "freehand-check",
                        prompt: "Reply briefly.",
                        items: &[freehand_openai::user("Reply with OK.")],
                        expand_images: None,
                        tools: &[],
                    })
                    .await;
                match result {
                    Err(err) if err.needs_refresh() && !refresh => refresh = true,
                    other => break other?,
                }
            };
            ensure!(!reply.text.is_empty(), "ChatGPT returned no text");
            println!(
                "ChatGPT plan · WebSocket · {} · {}",
                cfg.api.model, reply.text
            );
        }
        Command::Search { query } => {
            let results = home.search(&cwd, &query)?;
            if results.is_empty() {
                println!("No matching messages in this directory.");
            }
            for (row, preview) in results {
                println!("{}  {}\n  {preview}", row.id, row.title);
            }
        }
        Command::Sessions {
            action: SessionAction::List,
            all,
            bookmarked,
            limit,
            ..
        } => {
            let folder = (!all).then_some(cwd.as_path());
            let rows = if bookmarked {
                home.bookmarks(folder, "")?
            } else {
                home.list(folder)?
            };
            if rows.is_empty() {
                let what = if bookmarked { "bookmarks" } else { "sessions" };
                let scope = if all { "" } else { " here" };
                println!("No {what}{scope} yet.");
            }
            for r in rows.iter().take(limit) {
                let when = DateTime::from_timestamp(r.activity as i64, 0)
                    .context("Invalid session time")?
                    .with_timezone(&Local);
                let folder = if all {
                    format!("  {}", r.cwd.display())
                } else {
                    String::new()
                };
                let mark = if r.bookmark.is_some() { "★ " } else { "" };
                println!(
                    "{}  {}  {:>4} calls  {:>6.2}M in  {mark}{}{}",
                    r.id,
                    when.format("%Y-%m-%d %H:%M"),
                    r.meter.model_calls,
                    r.meter.input_tokens as f64 / 1e6,
                    r.title.chars().take(60).collect::<String>(),
                    folder
                );
                if bookmarked
                    && let Some(note) = &r.bookmark
                    && !note.is_empty()
                {
                    println!("  {note}");
                }
            }
        }
        Command::Sessions {
            action,
            id,
            output,
            html,
            yes,
            ..
        } => {
            let prefix = id.context("Provide a session ID")?;
            let row = home.find(&prefix)?.with_context(|| {
                format!("No single session matches '{prefix}' (see `freehand sessions`).")
            })?;
            if action == SessionAction::Export {
                let s = Session::open(home, &row.id)?;
                let text = s.export(
                    html || output.as_ref().is_some_and(|p| {
                        matches!(p.extension().and_then(|e| e.to_str()), Some("html" | "htm"))
                    }),
                );
                if let Some(path) = output {
                    fs::write(&path, text)?;
                    println!("Exported to {}", path.display());
                } else {
                    println!("{text}");
                }
            } else {
                if !yes {
                    eprint!("Move {} ({}) to trash? [y/N] ", row.id, row.title);
                    io::stderr().flush()?;
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    if !line.trim().eq_ignore_ascii_case("y") {
                        return Ok(1);
                    }
                }
                home.trash(&row.id)?;
                println!("Moved {} to trash.", row.id);
            }
        }
        Command::Stats { days, by_model } => {
            ensure!(days.is_finite() && days >= 0., "--days must be nonnegative");
            let mut stats = BTreeMap::<String, (u64, u64, u64, u64)>::new();
            for r in home
                .list(None)?
                .into_iter()
                .filter(|r| r.updated >= now() - days * 86400.)
            {
                let model = if by_model {
                    read_json(&home.0.join("sessions").join(&r.id).join("config.json"))?["model"]
                        .as_str()
                        .unwrap_or("unknown")
                        .to_owned()
                } else {
                    "All models".into()
                };
                let v = stats.entry(model).or_default();
                v.0 += r.meter.model_calls;
                v.1 += r.meter.input_tokens;
                v.2 += r.meter.cached_tokens;
                v.3 += r.meter.output_tokens;
            }
            println!(
                "Freehand · sessions active in the last {days} days · lifetime totals per session"
            );
            for (model, (calls, input, cached, out)) in stats {
                println!("{model}  {calls} calls  {input} in  {cached} cached  {out} out");
            }
        }
        Command::Gc { days, dry_run } => gc(home, days, dry_run)?,
    }
    Ok(0)
}
