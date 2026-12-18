//! MCP remains a command reachable through bash, never an extra model tool.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Args, Subcommand};
use eventsource_stream2::Eventsource;
use freehand_core::Home;
use futures_util::StreamExt;
use reqwest::{
    Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    env,
    io::Read,
    os::unix::fs::PermissionsExt,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
    time::timeout,
};

const PROTOCOL: &str = "2025-06-18";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_REPLY: usize = 32 * 1024 * 1024;

#[derive(Args)]
pub struct Mcp {
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Show configured servers.
    List,
    /// Register a server with --url URL or -- COMMAND [ARGS...].
    Add {
        #[arg(value_parser = server_name)]
        name: String,
        #[arg(long, conflicts_with_all = ["command", "env"])]
        url: Option<String>,
        /// An HTTP header. Use ${NAME} to read a value at connection time.
        #[arg(long, requires = "url", value_name = "NAME=VALUE", value_parser = pair)]
        header: Vec<(String, String)>,
        /// A server environment variable. Supports ${NAME} placeholders.
        #[arg(long, value_name = "NAME=VALUE", value_parser = pair)]
        env: Vec<(String, String)>,
        #[arg(last = true, required_unless_present = "url", num_args = 1..)]
        command: Vec<String>,
    },
    /// Remove a server from config.json.
    Remove { name: String },
    /// List tools or describe one tool's arguments.
    Tools {
        #[command(flatten)]
        endpoint: Endpoint,
        tool: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Invoke a tool using a JSON object or - for standard input.
    Call {
        #[command(flatten)]
        endpoint: Endpoint,
        tool: String,
        #[arg(default_value = "{}")]
        arguments: String,
    },
}

#[derive(Args)]
struct Endpoint {
    server: String,
    /// Seconds to wait for the server.
    #[arg(long, default_value_t = 120.0)]
    timeout: f64,
}

type Pairs = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Server {
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "Pairs::is_empty")]
        headers: Pairs,
    },
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Pairs::is_empty")]
        env: Pairs,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
}

impl Server {
    fn describe(&self) -> String {
        match self {
            Self::Http { url, .. } => url.clone(),
            Self::Stdio { command, args, .. } => std::iter::once(command.as_str())
                .chain(args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

fn server_name(name: &str) -> Result<String> {
    ensure!(
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')),
        "A server's name is letters, digits, `_`, `.` and `-`."
    );
    Ok(name.into())
}

fn pair(s: &str) -> Result<(String, String)> {
    let (key, value) = s
        .split_once('=')
        .filter(|(key, _)| !key.is_empty())
        .context("Expected NAME=VALUE.")?;
    Ok((key.into(), value.into()))
}

// Expansion applies only to configured headers and environment values. Never
// evaluate shell syntax or substitute secrets into saved settings.
fn expand(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some((prefix, tail)) = rest.split_once("${") {
        out.push_str(prefix);
        if let Some((name, after)) = tail.split_once('}')
            && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            if let Ok(value) = env::var(name) {
                out.push_str(&value);
            }
            rest = after;
        } else {
            out.push_str("${");
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

fn checked_url(url: &str) -> Result<Url> {
    let parsed = Url::parse(url)?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https")
            && parsed.username().is_empty()
            && parsed.password().is_none(),
        "Use an HTTP(S) URL without embedded credentials."
    );
    Ok(parsed)
}

pub async fn run(home: &Home, args: Mcp) -> Result<()> {
    let settings = home.settings()?;
    let known = settings["mcp_servers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| {
            serde_json::from_value::<Server>(value.clone())
                .ok()
                .map(|spec| (name, spec))
        })
        .collect::<Vec<_>>();
    let action = args.action.unwrap_or(Action::List);
    let endpoint = match &action {
        Action::List => {
            if known.is_empty() {
                println!(
                    "No MCP servers. Add one with `freehand mcp add NAME -- COMMAND [ARGS...]` or `freehand mcp add NAME --url URL`."
                );
            }
            for (name, spec) in known {
                println!("{name}  {}", spec.describe());
            }
            return Ok(());
        }
        Action::Add {
            name,
            url,
            header,
            env,
            command,
        } => {
            let spec = if let Some(url) = url {
                checked_url(url)?;
                Server::Http {
                    url: url.clone(),
                    headers: header.iter().cloned().collect(),
                }
            } else {
                let (program, args) = command.split_first().context("Missing server command.")?;
                Server::Stdio {
                    command: program.clone(),
                    args: args.to_vec(),
                    env: env.iter().cloned().collect(),
                    cwd: None,
                }
            };
            home.update(|s| {
                ensure!(
                    s["mcp_servers"].is_null() || s["mcp_servers"].is_object(),
                    "Invalid mcp_servers setting"
                );
                s["mcp_servers"][name] = serde_json::to_value(&spec)?;
                Ok(())
            })?;
            println!(
                "Added {name}: {}\nNew sessions are told about it; `freehand mcp tools {name}` checks that it answers.",
                spec.describe()
            );
            return Ok(());
        }
        Action::Remove { name } => {
            home.update(|s| {
                ensure!(
                    s["mcp_servers"]
                        .as_object_mut()
                        .and_then(|m| m.shift_remove(name))
                        .is_some(),
                    "No MCP server is called '{name}'."
                );
                Ok(())
            })?;
            println!("Removed {name}.");
            return Ok(());
        }
        Action::Tools { endpoint, .. } | Action::Call { endpoint, .. } => endpoint,
    };
    let name = &endpoint.server;
    let spec = known
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, s)| s)
        .with_context(|| {
            let hint = if known.is_empty() {
                "none is set up (`freehand mcp add`)".into()
            } else {
                format!(
                    "there are: {}",
                    known
                        .iter()
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            format!("No MCP server is called '{name}'; {hint}.")
        })?;
    let duration =
        Duration::try_from_secs_f64(endpoint.timeout).context("Expected a positive timeout.")?;
    ensure!(!duration.is_zero(), "Expected a positive timeout.");
    let params = if let Action::Call {
        arguments, tool, ..
    } = &action
    {
        let mut input = String::new();
        let text = if arguments == "-" {
            std::io::stdin().read_to_string(&mut input)?;
            &input
        } else {
            arguments
        };
        let parsed: Value = serde_json::from_str(if text.is_empty() { "{}" } else { text })
            .context("The arguments are not valid JSON")?;
        ensure!(
            parsed.is_object(),
            "The arguments must be a JSON object, e.g. '{{\"path\": \"README.md\"}}'."
        );
        Some(json!({"name":tool,"arguments":parsed}))
    } else {
        None
    };
    let reply = timeout(duration, async {
        let mut client = Client::connect(spec).await?;
        let result = if let Some(params) = params {
            client.request("tools/call", params).await
        } else {
            client.tools().await.map(Value::Array)
        };
        if let Transport::Process { child, .. } = &mut client.transport {
            // wait() closes stdin, giving a well-behaved server time to exit.
            let _ = timeout(Duration::from_millis(200), child.wait()).await;
        }
        result
    })
    .await
    .with_context(|| {
        format!(
            "{name}: no answer from the server in {} seconds",
            endpoint.timeout
        )
    })?
    .map_err(|e| anyhow::anyhow!("{name}: {e:#}"))?;
    if let Action::Tools { tool, json, .. } = &action {
        print_tools(name, &reply, tool.as_deref(), *json)?;
    } else {
        println!("{}", result_text(&reply)?);
        ensure!(reply["isError"] != true, "{name}: tool reported an error");
    }
    Ok(())
}

fn pretty(value: &Value) -> Result<String> {
    let mut bytes = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    value.serialize(&mut serde_json::Serializer::with_formatter(
        &mut bytes, formatter,
    ))?;
    Ok(String::from_utf8(bytes)?)
}

fn print_tools(name: &str, value: &Value, tool: Option<&str>, as_json: bool) -> Result<()> {
    let tools = value.as_array().context("Expected a list of tools")?;
    if as_json {
        println!("{}", pretty(value)?);
    } else if let Some(tool) = tool {
        let item = tools.iter().find(|t| t["name"] == tool).with_context(|| {
            let names = tools
                .iter()
                .filter_map(|t| t["name"].as_str())
                .collect::<Vec<_>>();
            format!("{name} has no tool '{tool}'; it has: {}.", names.join(", "))
        })?;
        println!(
            "{tool}\n{}\n\nInput schema:\n{}",
            item["description"].as_str().unwrap_or("").trim(),
            pretty(item.get("inputSchema").unwrap_or(&json!({})))?
        );
    } else if tools.is_empty() {
        println!("{name} offers no tools.");
    } else {
        for item in tools {
            let first = item["description"]
                .as_str()
                .unwrap_or("")
                .trim()
                .lines()
                .next()
                .unwrap_or("");
            println!(
                "{}  {}",
                item["name"].as_str().unwrap_or(""),
                first.chars().take(160).collect::<String>()
            );
        }
    }
    Ok(())
}

fn result_text(result: &Value) -> Result<String> {
    let mut chunks = Vec::new();
    for part in result["content"].as_array().into_iter().flatten() {
        chunks.push(match part["type"].as_str() {
            Some("text") => part["text"].as_str().unwrap_or("").to_string(),
            Some(kind @ ("image" | "audio")) if part["data"].is_string() => {
                let mime = part["mimeType"]
                    .as_str()
                    .unwrap_or("application/octet-stream");
                let ext = mime
                    .split_once('/')
                    .map(|(_, s)| s)
                    .unwrap_or(mime)
                    .split([';', '+'])
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let ext = if ext.is_empty()
                    || ext.len() > 10
                    || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
                {
                    "bin"
                } else {
                    &ext
                };
                let data = STANDARD.decode(part["data"].as_str().unwrap_or(""))?;
                let dir = tempfile::Builder::new()
                    .prefix("freehand-mcp-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir()?;
                let path = dir
                    .path()
                    .join(format!("{kind}-{}.{ext}", chunks.len() + 1));
                std::fs::write(&path, data)?;
                let _ = dir.keep();
                format!("[{kind} ({mime}) saved to {}]", path.display())
            }
            Some("resource") => {
                let resource = &part["resource"];
                resource["text"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!("[resource {}]", resource["uri"].as_str().unwrap_or(""))
                    })
            }
            Some("resource_link") => format!("[resource {}]", part["uri"].as_str().unwrap_or("")),
            _ => part.to_string(),
        });
    }
    if chunks.is_empty() && !result["structuredContent"].is_null() {
        return pretty(&result["structuredContent"]);
    }
    Ok(chunks.join("\n"))
}

enum Transport {
    Process {
        child: Child,
        output: BufReader<ChildStdout>,
    },
    Http {
        http: reqwest::Client,
        url: Url,
        headers: HeaderMap,
    },
}

struct Client {
    transport: Transport,
    id: u64,
}

impl Client {
    async fn connect(server: &Server) -> Result<Self> {
        let transport = match server {
            Server::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let mut cmd = Command::new(command);
                if let Some(cwd) = cwd {
                    cmd.current_dir(cwd);
                }
                let mut child = cmd
                    .args(args)
                    .envs(env.iter().map(|(k, v)| (k, expand(v))))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .with_context(|| format!("could not start `{command}`"))?;
                let output = BufReader::new(child.stdout.take().context("Missing server output")?);
                Transport::Process { child, output }
            }
            Server::Http { url, headers } => {
                let url = checked_url(url)?;
                let http = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .user_agent(format!("freehand/{VERSION}"))
                    .build()?;
                let mut values = HeaderMap::new();
                values.insert(
                    "accept",
                    HeaderValue::from_static("application/json, text/event-stream"),
                );
                for (key, value) in headers {
                    let mut value = HeaderValue::from_str(&expand(value))?;
                    value.set_sensitive(true);
                    values.insert(HeaderName::from_bytes(key.as_bytes())?, value);
                }
                Transport::Http {
                    http,
                    url,
                    headers: values,
                }
            }
        };
        let mut client = Self { transport, id: 0 };
        let hello = client
            .request(
                "initialize",
                json!({
                    "protocolVersion":PROTOCOL, "capabilities":{},
                    "clientInfo":{"name":"freehand","version":VERSION}
                }),
            )
            .await?;
        if let Transport::Http { headers, .. } = &mut client.transport {
            headers.insert(
                "mcp-protocol-version",
                HeaderValue::from_str(hello["protocolVersion"].as_str().unwrap_or(PROTOCOL))?,
            );
        }
        client
            .send(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}))
            .await?;
        Ok(client)
    }

    async fn send(&mut self, message: &Value) -> Result<Option<reqwest::Response>> {
        match &mut self.transport {
            Transport::Process { child, .. } => {
                let stdin = child.stdin.as_mut().context("the server stopped")?;
                let mut raw = serde_json::to_vec(message)?;
                raw.push(b'\n');
                stdin.write_all(&raw).await.context("the server stopped")?;
                Ok(None)
            }
            Transport::Http { http, url, headers } => {
                let response = http
                    .post(url.clone())
                    .headers(headers.clone())
                    .json(message)
                    .send()
                    .await
                    .map_err(|e| e.without_url())?;
                let status = response.status();
                if status.is_redirection() {
                    let target = response
                        .headers()
                        .get("location")
                        .and_then(|v| v.to_str().ok())
                        .filter(|url| !url.contains(['?', '@', '#']))
                        .unwrap_or("another address");
                    bail!(
                        "the server redirected (HTTP {}) to {target}; redirects are not followed, because the configured headers are for this address only. Check the complete endpoint with the service provider before changing the server's url",
                        status.as_u16()
                    );
                }
                ensure!(
                    status.is_success(),
                    "the server answered HTTP {}",
                    status.as_u16()
                );
                if let Some(id) = response.headers().get("mcp-session-id") {
                    headers.insert("mcp-session-id", id.clone());
                }
                Ok(Some(response))
            }
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.id += 1;
        let mut command = json!({"jsonrpc":"2.0", "id":self.id, "method":method});
        if !params.is_null() {
            command["params"] = params;
        }
        if let Some(mut response) = self.send(&command).await? {
            if response
                .headers()
                .get("content-type")
                .and_then(|h| h.to_str().ok())
                .is_some_and(|s| s.starts_with("text/event-stream"))
            {
                // Bound the stream before parsing. A server could otherwise
                // send one unending event with no delimiter.
                let mut remaining = MAX_REPLY;
                let mut events = response
                    .bytes_stream()
                    .map(move |chunk| {
                        let chunk = chunk.map_err(std::io::Error::other)?;
                        remaining = remaining
                            .checked_sub(chunk.len())
                            .ok_or_else(|| std::io::Error::other("MCP reply exceeds 32 MiB"))?;
                        Ok::<_, std::io::Error>(chunk)
                    })
                    .eventsource();
                while let Some(event) = events.next().await {
                    let event = event.context("Invalid event stream")?;
                    if event.data.is_empty() {
                        continue;
                    }
                    if let Some(result) = self.receive(serde_json::from_str(&event.data)?).await? {
                        return Ok(result);
                    }
                }
            } else {
                let mut bytes = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    ensure!(
                        bytes.len() + chunk.len() <= MAX_REPLY,
                        "MCP reply exceeds 32 MiB"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                if let Some(result) = self.receive(serde_json::from_slice(&bytes)?).await? {
                    return Ok(result);
                }
            }
            bail!("the server's answer did not hold the reply that was asked for");
        }
        while let Transport::Process { output, .. } = &mut self.transport {
            let mut line = Vec::new();
            let n = output
                .take((MAX_REPLY + 1) as u64)
                .read_until(b'\n', &mut line)
                .await?;
            ensure!(n != 0, "the server stopped before replying");
            ensure!(n <= MAX_REPLY, "MCP reply exceeds 32 MiB");
            if let Ok(msg) = serde_json::from_slice(&line)
                && let Some(result) = self.receive(msg).await?
            {
                return Ok(result);
            }
        }
        bail!("No server reply")
    }

    async fn receive(&mut self, packet: Value) -> Result<Option<Value>> {
        let messages = match packet {
            Value::Array(values) => values,
            msg => vec![msg],
        };
        for mut message in messages {
            if let Some(method) = message["method"].as_str() {
                if let Some(id) = message.get("id") {
                    let mut reply = json!({"jsonrpc":"2.0","id":id});
                    if method == "ping" {
                        reply["result"] = json!({});
                    } else {
                        reply["error"] =
                            json!({"code":-32601,"message":"not supported by this client"});
                    }
                    self.send(&reply).await?;
                }
            } else if message["id"] == self.id {
                if !message["error"].is_null() {
                    bail!(
                        "{}",
                        message["error"]["message"]
                            .as_str()
                            .or_else(|| message["error"].as_str())
                            .unwrap_or("MCP server error")
                    );
                }
                ensure!(message["result"].is_object(), "Invalid MCP result");
                return Ok(Some(message["result"].take()));
            }
        }
        Ok(None)
    }

    async fn tools(&mut self) -> Result<Vec<Value>> {
        let mut found = Vec::new();
        let mut cursors = HashSet::new();
        let mut params = Value::Null;
        for _ in 0..50 {
            let mut page = self.request("tools/list", params).await?;
            if let Value::Array(items) = page["tools"].take() {
                found.extend(
                    items
                        .into_iter()
                        .filter(|item| item["name"].as_str().is_some_and(|name| !name.is_empty())),
                );
            }
            let next = &page["nextCursor"];
            if next.is_null() || next == "" {
                return Ok(found);
            }
            ensure!(
                next.is_string() && cursors.insert(next.clone()),
                "the server returned an invalid or repeated tools/list cursor"
            );
            params = json!({"cursor":next});
        }
        bail!("the server's tool list exceeded 50 pages; the list is incomplete");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tokio::net::TcpListener;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: Mcp,
    }

    #[tokio::test]
    async fn manage_specs_without_expanding_saved_variables() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = Home(temp.path().into());
        run(&home, Cli::try_parse_from(["mcp"])?.args).await?;
        let args = Cli::try_parse_from([
            "mcp",
            "add",
            "local",
            "--env",
            "A=${HOME}",
            "--",
            "server",
            "--flag",
        ])?;
        run(&home, args.args).await?;
        assert_eq!(
            home.settings()?["mcp_servers"]["local"],
            json!({"command":"server","args":["--flag"],"env":{"A":"${HOME}"}})
        );
        let args = Cli::try_parse_from([
            "mcp",
            "add",
            "other",
            "--url",
            "https://example.invalid/mcp",
            "--header",
            "X-Setup=${HOME}",
        ])?;
        run(&home, args.args).await?;
        run(&home, Cli::try_parse_from(["mcp", "remove", "local"])?.args).await?;
        let saved = home.settings()?;
        assert_eq!(
            saved["mcp_servers"]["other"]["headers"]["X-Setup"],
            "${HOME}"
        );
        assert!(saved["mcp_servers"].get("local").is_none());
        assert!(
            Cli::try_parse_from(["mcp", "add", "bad", "--url", "http://x", "--", "program"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["mcp", "add", "bad name", "--", "program"]).is_err());
        assert!(
            Cli::try_parse_from(["mcp", "add", "x", "--env", "oops", "--", "program"]).is_err()
        );
        let args = Cli::try_parse_from(["mcp", "call", "other", "tool", "[1]"])?;
        assert!(
            run(&home, args.args)
                .await
                .unwrap_err()
                .to_string()
                .contains("JSON object")
        );
        Ok(())
    }

    #[tokio::test]
    async fn process_pages_and_requests_from_the_server() -> Result<()> {
        let script = r#"
            read -r line && [[ $line == *initialize* && "$FROM_CONFIG" == "$HOME" ]] || exit 1
            echo '{"id":1,"result":{}}'
            read -r line && [[ $line == *notifications/initialized* ]] || exit 1
            read -r line && [[ $line == *tools/list* ]] || exit 1
            echo '{"id":2,"result":{"tools":[{"name":"one"}],"nextCursor":"page2"}}'
            read -r line && [[ $line == *page2* ]] || exit 1
            echo '{"id":3,"result":{"tools":[{"name":"two"}]}}'
            read -r line && [[ $line == *tools/call* ]] || exit 1
            echo '{"method":"notifications/message"}'
            echo '{"id":"ask","method":"roots/list"}'
            read -r line && [[ $line == *-32601* ]] || exit 1
            echo '{"id":"ping","method":"ping"}'
            read -r line && [[ $line == *result* ]] || exit 1
            echo '{"id":4,"result":{"content":[{"type":"text","text":"thanks"}]}}'
        "#;
        let server = Server::Stdio {
            command: "bash".into(),
            args: vec!["-c".into(), script.into()],
            env: Pairs::from([("FROM_CONFIG".into(), "${HOME}".into())]),
            cwd: None,
        };
        timeout(Duration::from_secs(5), async {
            let mut client = Client::connect(&server).await?;
            assert_eq!(
                client.tools().await?,
                vec![json!({"name":"one"}), json!({"name":"two"})]
            );
            let reply = client
                .request("tools/call", json!({"name":"one","arguments":{}}))
                .await?;
            assert_eq!(result_text(&reply)?, "thanks");
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn redirect_is_rejected_before_contacting_another_server() -> Result<()> {
        let origin = TcpListener::bind("127.0.0.1:0").await?;
        let target = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", origin.local_addr()?);
        let destination = format!("http://{}/elsewhere", target.local_addr()?);
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {destination}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let handle = tokio::spawn(async move {
            let (mut stream, _) = origin.accept().await?;
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf).await?;
            stream.write_all(redirect.as_bytes()).await
        });
        let server = Server::Http {
            url,
            headers: Pairs::new(),
        };
        let result = timeout(Duration::from_secs(2), Client::connect(&server)).await?;
        let error = result.err().context("Expected a redirect failure")?;
        assert!(
            error
                .to_string()
                .contains(&format!("redirected (HTTP 307) to {destination}"))
        );
        handle.await??;
        assert!(
            timeout(Duration::from_millis(50), target.accept())
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn http_session_and_protocol_are_sent_on_subsequent_posts() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let server = Server::Http {
            url: format!("http://{}/mcp", listener.local_addr()?),
            headers: Pairs::new(),
        };
        let handle = tokio::spawn(async move {
            for (i, method) in ["initialize", "notifications/initialized", "tools/list"]
                .into_iter()
                .enumerate()
            {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    ensure!(reader.read_line(&mut headers).await? > 0);
                }
                let headers = headers.to_ascii_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()?;
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await?;
                let message: Value = serde_json::from_slice(&body)?;
                assert_eq!(message["method"], method);
                if i > 0 {
                    assert!(headers.contains("mcp-session-id: test-session"));
                    assert!(headers.contains("mcp-protocol-version: 2025-03-26"));
                }
                let (status, kind, body) = match i {
                    0 => (
                        "200 OK",
                        "application/json",
                        r#"{"id":1,"result":{"protocolVersion":"2025-03-26"}}"#,
                    ),
                    1 => ("202 Accepted", "application/json", ""),
                    _ => (
                        "200 OK",
                        "text/event-stream",
                        "data: {\"method\":\"notifications/progress\"}\n\ndata: {\"id\":2,\"result\":{\"tools\":[{\"name\":\"echo\"}]}}\n\n",
                    ),
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\nMcp-Session-Id: test-session\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader.get_mut().write_all(reply.as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        timeout(Duration::from_secs(5), async {
            let mut client = Client::connect(&server).await?;
            assert_eq!(client.tools().await?, vec![json!({"name":"echo"})]);
            handle.await??;
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    #[test]
    fn media_extensions_cannot_redirect_output() -> Result<()> {
        let output = result_text(&json!({"content":[{
            "type":"image","mimeType":"image/../../unsafe; charset=utf-8","data":"aGk="
        }]}))?;
        let path = std::path::Path::new(
            output
                .split_once("saved to ")
                .unwrap()
                .1
                .trim_end_matches(']'),
        );
        assert_eq!(path.file_name().unwrap(), "image-1.bin");
        assert_eq!(std::fs::read(path)?, b"hi");
        let parent = path.parent().unwrap();
        assert_eq!(parent.metadata()?.permissions().mode() & 0o077, 0);
        std::fs::remove_file(path)?;
        std::fs::remove_dir(parent)?;
        Ok(())
    }

    #[test]
    fn result_rendering_and_env_placeholders() -> Result<()> {
        assert_eq!(
            expand("${HOME}-${1bad}-${FREEHAND_MCP_ABSENT_TEST_KEY}"),
            format!("{}-${{1bad}}-", env::var("HOME")?)
        );
        assert_eq!(
            result_text(&json!({"structuredContent":{"n":1}}))?,
            "{\n \"n\": 1\n}"
        );
        assert_eq!(
            result_text(
                &json!({"content":[{"type":"text","text":"a"},{"type":"resource_link","uri":"test://abc"}]})
            )?,
            "a\n[resource test://abc]"
        );
        Ok(())
    }
}
