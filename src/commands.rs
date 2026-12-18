use super::{Command, SessionAction, mcp, model_catalog};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local};
use freehand_core::{
    Config, Home, Overrides, Session, auth, config::SERVICES, context::Project, now, read_json,
};
use freehand_providers::{Client, Provider, Request};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, IsTerminal, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

#[derive(clap::Args)]
pub struct Login {
    /// chatgpt, openai, anthropic or an OpenAI-compatible service preset
    #[arg(default_value = "chatgpt")]
    service: String,
    /// Save a key for a named environment variable
    #[arg(long)]
    key_env: Option<String>,
    /// Use this service for new sessions
    #[arg(long)]
    default: bool,
    #[arg(long, default_value_t = 1455)]
    port: u16,
    #[arg(long)]
    new_account: bool,
    #[arg(long)]
    no_browser: bool,
    #[arg(long)]
    region: Option<String>,
    #[arg(long)]
    resource: Option<String>,
    #[arg(long)]
    deployment: Option<String>,
}

fn key_name<'a>(service: &str, key_env: Option<&'a str>) -> Result<&'a str> {
    key_env
        .or_else(|| SERVICES[service]["api_key_env"].as_str())
        .context("Unknown service. Use login openai, login anthropic or login --key-env NAME.")
}

fn default_service(home: &Home, preset: &Value) -> Result<()> {
    home.update(|v| {
        let obj = v
            .as_object_mut()
            .context("Expected a configuration object")?;
        for k in [
            "gateway",
            "api_base",
            "api_key_env",
            "model",
            "auth",
            "request_extra",
            "service_tier",
            "context_window",
            "model_options",
            "max_output_tokens",
        ] {
            obj.remove(k);
        }
        for k in ["provider", "model", "api_base", "api_key_env", "auth"] {
            if let Some(value) = preset.get(k) {
                obj.insert(k.into(), value.clone());
            }
        }
        Ok(())
    })
}

async fn login(home: &Home, options: Login) -> Result<()> {
    let service = options.service.as_str();
    if service == "chatgpt" && options.key_env.is_none() {
        auth::login(home, options.port, options.no_browser, options.new_account).await?;
        let current = home.settings()?;
        let can_use_plan = current["provider"].as_str().unwrap_or("openai-responses")
            == "openai-responses"
            && current["gateway"]["api_base"].is_null()
            && current["api_base"]
                .as_str()
                .is_none_or(|base| base.trim_end_matches('/') == Provider::Responses.api_base())
            && matches!(current["auth"].as_str(), None | Some("chatgpt" | "auto"))
            && current["api_key_env"]
                .as_str()
                .is_none_or(|name| name == "OPENAI_API_KEY");
        if !options.default && !can_use_plan {
            eprintln!(
                "New sessions still use the configured connection. Use `freehand login --default` to select the ChatGPT plan."
            );
            return Ok(());
        }
        let mut preset = json!({"provider":"openai-responses","auth":"chatgpt"});
        let cfg = Config::new(&env::current_dir()?, &preset, &Overrides::default(), false)?;
        match model_catalog::fetch(home, &cfg).await {
            Ok(choices) => {
                let selected = choices
                    .iter()
                    .find(|m| current["model"] == m.id)
                    .unwrap_or(&choices[0]);
                println!("ChatGPT model · {} ({})", selected.label, selected.id);
                preset["model"] = json!(selected.id);
            }
            Err(err) => {
                eprintln!("Could not load ChatGPT models. Retry with `freehand models`. {err}")
            }
        }
        if options.default && !can_use_plan {
            default_service(home, &preset)?;
        } else {
            home.update(|v| {
                v["auth"] = json!("chatgpt");
                if !preset["model"].is_null() && v["model"] != preset["model"] {
                    v["model"] = preset["model"].clone();
                    v.as_object_mut().unwrap().remove("context_window");
                }
                Ok(())
            })?;
        }
        return Ok(());
    }
    let name = key_name(service, options.key_env.as_deref())?;
    let mut preset = SERVICES[service].clone();
    let existing = home.settings()?;
    let first = [
        "provider",
        "gateway",
        "model",
        "api_base",
        "api_key_env",
        "active_connection",
    ]
    .iter()
    .all(|key| existing.get(*key).is_none());
    if let Some(url) = preset["api_base"].as_str() {
        let mut url = url.to_owned();
        for (field, value) in [
            ("region", options.region.as_deref().or(Some("us-east-1"))),
            ("resource", options.resource.as_deref()),
        ] {
            let placeholder = format!("{{{field}}}");
            if url.contains(&placeholder) {
                let value = value.with_context(|| format!("Provide --{field}"))?;
                ensure!(
                    !value.is_empty()
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                    "Invalid {field}"
                );
                url = url.replace(&placeholder, value);
            }
        }
        preset["api_base"] = json!(url);
        if preset["deployment"] == true {
            preset["model"] = json!(options.deployment.context("Provide --deployment")?);
        }
    }
    let key = if io::stdin().is_terminal() {
        rpassword::prompt_password(format!("{name} (hidden): "))?
    } else {
        let mut key = String::new();
        io::stdin().read_line(&mut key)?;
        key
    };
    ensure!(!key.trim().is_empty(), "No API key entered");
    auth::set_key(home, name, Some(key.trim()))?;
    if preset.is_object() && (options.default || first) && options.key_env.is_none() {
        preset["auth"] = json!("api_key");
        default_service(home, &preset)?;
    }
    println!("Saved {name} in {}", home.0.join("auth.json").display());
    Ok(())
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
        lines.push("No skills. A skill is a directory with a SKILL.md that opens with `name:` and `description:`, in:".to_owned());
        for d in project.skill_dirs(trusted) {
            lines.push(format!("  {}", d.display()));
        }
    }
    if !trusted {
        lines.push("This folder is not trusted, so its own skills are left out.".into());
    }
    lines.join("\n")
}

async fn models(home: &Home, cfg: &Config, sync: bool) -> Result<()> {
    let base = cfg.api.api_base.trim_end_matches('/');
    let entries: Vec<_> = model_catalog::fetch(home, cfg)
        .await?
        .into_iter()
        .map(|model| model.id)
        .collect();
    for name in &entries {
        println!("{name}");
    }
    if sync {
        home.update(|v| {
            ensure!(
                v["model_lists"].is_null() || v["model_lists"].is_object(),
                "Invalid model_lists setting"
            );
            v["model_lists"][base] = json!(entries);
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
        "Freehand {} · Linux {}\nHome  {}\nBash  {}\nWorking directory  {}\nProject instructions  {}\nModel  {} · {}",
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
        cfg.api.provider,
        cfg.api.model
    );
    if !private {
        println!("Warning: Freehand home is accessible to other users. Set permissions to 0700.");
    }
    if let Some(reason) = auth::problem(home, &cfg)? {
        println!("{reason}");
    }
    println!("Bash runs without a sandbox or approval prompts.");
    Ok(())
}

fn gc(home: &Home, days: f64, dry: bool) -> Result<()> {
    ensure!(days.is_finite() && days >= 0., "--days must be nonnegative");
    let root = home.0.join("trash");
    ensure!(!root.is_symlink(), "Refusing a symlinked trash directory");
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
        Command::Logout { service, key_env } => {
            if service == "chatgpt" && key_env.is_none() {
                auth::logout(home).await?;
            } else {
                let name = key_name(&service, key_env.as_deref())?;
                if auth::set_key(home, name, None)? {
                    println!("Removed the saved {name} key.");
                } else {
                    println!("No {name} key is saved.");
                }
            }
        }
        Command::Doctor => doctor(home, &cwd)?,
        Command::Skills => {
            let p = Project::load(home, &cwd)?;
            println!("{}", skills(&p, p.trust == Some(true)));
        }
        Command::Mcp(opts) => mcp::run(home, opts).await?,
        Command::Models { sync } => {
            models(
                home,
                &Config::new(&cwd, &home.settings()?, &args, false)?,
                sync,
            )
            .await?
        }
        Command::Check => {
            let cfg = Config::new(&cwd, &home.settings()?, &args, false)?;
            if let Some(reason) = auth::problem(home, &cfg)? {
                bail!(reason);
            }
            let client = Client::new()?;
            let mut refresh = false;
            let (reply, plan) = loop {
                let auth::Connection { api, key } = auth::connect(home, &cfg, refresh).await?;
                let result = client
                    .complete(
                        Request {
                            api: &api,
                            key: key.as_deref(),
                            session_id: "freehand-check",
                            prompt: "Reply briefly.",
                            items: &[api.provider.user("Reply with OK.")],
                            tools: &[],
                        },
                        |_| {},
                    )
                    .await;
                match result {
                    Err(e) if api.is_chatgpt() && e.status() == Some(401) && !refresh => {
                        refresh = true
                    }
                    other => break (other?, api.is_chatgpt()),
                }
            };
            ensure!(!reply.text.is_empty(), "The provider returned no text");
            let source = if plan { "ChatGPT plan · " } else { "" };
            println!(
                "{source}{} · {} · {}",
                cfg.api.provider, cfg.api.model, reply.text
            );
        }
        Command::Sessions {
            action: SessionAction::List,
            all,
            limit,
            ..
        } => {
            let rows = home.list((!all).then_some(&cwd))?;
            if rows.is_empty() {
                println!(
                    "{}",
                    if all {
                        "No sessions yet."
                    } else {
                        "No sessions here yet."
                    }
                );
            }
            for r in rows.iter().take(limit) {
                let when = DateTime::from_timestamp(r.updated as i64, 0)
                    .context("Invalid session time")?
                    .with_timezone(&Local);
                let folder = if all {
                    format!("  {}", r.cwd.display())
                } else {
                    String::new()
                };
                println!(
                    "{}  {}  {:>4} calls  {:>6.2}M in  {}{}",
                    r.id,
                    when.format("%Y-%m-%d %H:%M"),
                    r.meter.model_calls,
                    r.meter.input_tokens as f64 / 1e6,
                    r.title.chars().take(60).collect::<String>(),
                    folder
                );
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
            let mut stats = BTreeMap::<String, (u64, u64, u64, u64, f64)>::new();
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
                v.4 += r.meter.cost_usd;
            }
            println!(
                "Freehand · sessions active in the last {days} days · lifetime totals per session"
            );
            for (model, (calls, input, cached, out, cost)) in stats {
                println!(
                    "{model}  {calls} calls  {input} in  {cached} cached  {out} out  ${cost:.4} estimated API cost"
                );
            }
        }
        Command::Gc { days, dry_run } => gc(home, days, dry_run)?,
    }
    Ok(0)
}
