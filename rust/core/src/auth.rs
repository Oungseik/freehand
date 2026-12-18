//! API keys and per-installation ChatGPT registration, compatible with FreeHand's auth.json.
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::{ErrorKind, Read},
    os::unix::fs::OpenOptionsExt,
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use freehand_providers::{Api, Provider};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::{Client, Url, redirect};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use crate::{Config, Home, config::SERVICES, lock, now, save, write};

const ISSUER: &str = "https://auth.openai.com";
const PLAN: &str = "chatgpt.tokens.use.direct";
const SCOPE: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DYNAMIC: &str = "dynamic_agent_client";
const RESOURCE: &str = "https://api.openai.com/v1";
const PLAN_LINE: &str = "Using ChatGPT plan · Manage usage: https://chatgpt.com/settings/usage";
const NO_LOGIN: &str = "Not signed in with ChatGPT. Run `freehand login`.";
const NO_GRANT: &str =
    "ChatGPT plan usage was not granted. Run `freehand login` and allow plan access.";

// No Debug on credential-bearing types. Preserve other clients' fields on every write.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Store {
    active: Option<String>,
    accounts: BTreeMap<String, Account>,
    api_keys: BTreeMap<String, String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Account {
    subject: String,
    email: Option<String>,
    client_id: String,
    issuer: Option<String>,
    plan_usage: bool,
    scopes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl Store {
    fn load(home: &Home) -> Result<Self> {
        let bytes = match fs::read(home.0.join("auth.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context("Cannot read auth.json"),
        };
        // A deserializer error can include the input value.
        serde_json::from_slice(&bytes).map_err(|_| {
            anyhow!(
                "Invalid credentials file at {}",
                home.0.join("auth.json").display()
            )
        })
    }

    fn save(&self, home: &Home) -> Result<()> {
        save(&home.0.join("auth.json"), self)
    }

    fn active(&self) -> Option<&Account> {
        self.accounts.get(self.active.as_ref()?)
    }

    fn active_mut(&mut self) -> Option<&mut Account> {
        self.accounts.get_mut(self.active.as_ref()?)
    }

    fn key(&self, name: &str) -> Option<String> {
        from_env(name).or_else(|| self.api_keys.get(name).filter(|s| !s.is_empty()).cloned())
    }
}

impl Account {
    fn signed_in(&self) -> bool {
        self.refresh_token.as_ref().is_some_and(|s| !s.is_empty())
    }

    fn has_plan(&self) -> bool {
        self.signed_in() && self.plan_usage
    }

    fn label(&self) -> String {
        self.email
            .as_ref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.subject)
            .chars()
            .filter(|c| !c.is_control())
            .collect()
    }

    fn clear(&mut self) {
        self.access_token = None;
        self.refresh_token = None;
        self.id_token = None;
        self.expires_at = None;
    }

    fn fresh(&self) -> Option<&str> {
        self.access_token
            .as_deref()
            .filter(|s| !s.is_empty() && self.expires_at.unwrap_or(0.0) > now() + 300.0)
    }

    fn apply(&mut self, token: &Value) -> Result<()> {
        let access = required(token, "access_token")?;
        let refresh = required(token, "refresh_token")?;
        let ttl = token["expires_in"]
            .as_f64()
            .filter(|&n| n > 0.0)
            .context("token response is missing expires_in")?;
        if let Some(scope) = token["scope"].as_str().filter(|s| !s.trim().is_empty()) {
            self.scopes = scope.split_whitespace().map(str::to_owned).collect();
        }
        self.plan_usage = self.scopes.iter().any(|s| s == PLAN);
        self.access_token = Some(access.into());
        self.refresh_token = Some(refresh.into());
        self.expires_at = Some(now() + ttl);
        if let Some(id) = token["id_token"].as_str() {
            self.id_token = Some(id.to_owned());
        }
        self.extra.insert(
            "saved_at".into(),
            json!(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        );
        self.extra.insert(
            "token_type".into(),
            json!(token["token_type"].as_str().unwrap_or("Bearer")),
        );
        Ok(())
    }
}

fn required<'a>(token: &'a Value, field: &str) -> Result<&'a str> {
    token[field]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("token response is missing {field}"))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn from_env(name: &str) -> Option<String> {
    if !valid_name(name) {
        return None;
    }
    env::var(name).ok().filter(|s| !s.is_empty())
}

pub fn set_key(home: &Home, name: &str, value: Option<&str>) -> Result<bool> {
    ensure!(valid_name(name), "Invalid API key variable name");
    let _guard = lock(&home.0.join("auth.lock"))?;
    let mut store = Store::load(home)?;
    if let Some(value) = value {
        ensure!(
            !value.trim().is_empty() && !value.contains(char::is_control),
            "Invalid API key"
        );
        store.api_keys.insert(name.into(), value.into());
    } else if store.api_keys.remove(name).is_none() {
        return Ok(false);
    }
    store.save(home)?;
    Ok(true)
}

pub fn status(home: &Home) -> Result<(String, bool)> {
    let store = Store::load(home)?;
    let mut lines = vec![];
    let signed = store.active().filter(|a| a.signed_in());
    if let Some(account) = signed {
        lines.push(format!("Signed in with ChatGPT as {}", account.label()));
        lines.push(if account.plan_usage {PLAN_LINE} else {
            "Plan usage is not enabled for this sign-in; run `freehand login` again and allow it."
        }.into());
        let left = account.expires_at.unwrap_or(0.0) - now();
        let expiry = if left > 0.0 {
            format!("valid for {} min", (left / 60.0) as u64)
        } else {
            "expired".into()
        };
        lines.push(format!("Access token: {expiry} (refreshed automatically)"));
    } else {
        lines.push("Not signed in with ChatGPT (`freehand login`).".into());
    }
    let mut names: BTreeSet<_> = store.api_keys.keys().map(String::as_str).collect();
    if let Some(services) = SERVICES.as_object() {
        names.extend(services.values().filter_map(|v| v["api_key_env"].as_str()));
    }
    let mut found = false;
    for name in names.into_iter().filter(|n| valid_name(n)) {
        let source = if from_env(name).is_some() {
            "environment"
        } else if store.api_keys.get(name).is_some_and(|s| !s.is_empty()) {
            "saved"
        } else {
            continue;
        };
        found = true;
        lines.push(format!("API key {name}: {source}"));
    }
    if !found {
        lines.push("No API keys (`freehand login openai`, `freehand login anthropic`, or the environment).".into());
    }
    let settings = home.settings()?;
    let provider = settings["provider"].as_str().unwrap_or("openai-responses");
    let gateway = if settings["gateway"]["api_base"].is_string() {
        " (through the gateway in config.json)"
    } else {
        ""
    };
    lines.push(format!("Provider of new sessions: {provider}{gateway}"));
    lines.push(format!(
        "Credentials: {}",
        home.0.join("auth.json").display()
    ));
    let ready = if settings["auth"] == "chatgpt" {
        lines.push("New sessions require the ChatGPT plan. API key fallback is disabled.".into());
        signed.is_some_and(Account::has_plan)
    } else {
        signed.is_some() || found
    };
    Ok((lines.join("\n"), ready))
}

enum Credential {
    Plan,
    Key(String),
    None,
}

fn resolve(store: &Store, cfg: &Config) -> Result<Credential> {
    let mode = cfg.option("auth").as_str().unwrap_or("auto");
    if mode == "none" {
        return Ok(Credential::None);
    }
    let plan_target = cfg.official() && cfg.api.provider == Provider::Responses;
    if mode == "chatgpt" {
        ensure!(
            plan_target,
            "ChatGPT sign-in requires the official OpenAI Responses endpoint"
        );
        return Ok(Credential::Plan);
    }
    ensure!(
        matches!(mode, "auto" | "api_key"),
        "Unsupported authentication mode"
    );
    let key = cfg.key_name().and_then(|n| store.key(n));
    let named = cfg.key_name() != Some("OPENAI_API_KEY") && key.is_some();
    if mode == "auto" && plan_target && !named && store.active().is_some() {
        Ok(Credential::Plan)
    } else {
        Ok(key.map_or(Credential::None, Credential::Key))
    }
}

pub fn uses_plan(home: &Home, cfg: &Config) -> Result<bool> {
    Ok(matches!(
        resolve(&Store::load(home)?, cfg)?,
        Credential::Plan
    ))
}

/// Bind automatic sign-in to this session so losing authorization never changes billing.
pub fn pin_plan(home: &Home, cfg: &mut Config) -> Result<()> {
    if uses_plan(home, cfg)? {
        cfg.api.extra.insert("auth".into(), json!("chatgpt"));
    }
    Ok(())
}

pub fn problem(home: &Home, cfg: &Config) -> Result<Option<String>> {
    let store = Store::load(home)?;
    match resolve(&store, cfg)? {
        Credential::Key(_) => return Ok(None),
        Credential::Plan => {
            return Ok(match store.active() {
                Some(a) if a.has_plan() => None,
                Some(a) if a.signed_in() => Some(NO_GRANT.into()),
                _ => Some(NO_LOGIN.into()),
            });
        }
        Credential::None => {}
    }
    if cfg.option("auth") == "none" || !cfg.official() || cfg.api.provider == Provider::Chat {
        return Ok(None);
    }
    let name = cfg.key_name().context("Missing API key variable name")?;
    Ok(Some(if cfg.api.provider == Provider::Anthropic {
        format!(
            "No Anthropic API key. Save one with `freehand login anthropic`, or set {name}.\n(Claude subscriptions cannot be used; Claude models need an API key.)"
        )
    } else {
        format!(
            "Not signed in. One of these sets Freehand up:\n  freehand login             sign in with ChatGPT (uses your Plus or Pro plan)\n  freehand login openai      save an OpenAI API key (or set {name})\n  freehand login anthropic   save an Anthropic API key and use Claude models"
        )
    }))
}

/// Resolve the credential and its destination together. Never serialize this value.
pub struct Connection {
    pub api: Api,
    pub key: Option<String>,
}

pub async fn connect(home: &Home, cfg: &Config, force_refresh: bool) -> Result<Connection> {
    let store = Store::load(home)?;
    let mut api = cfg.api.clone();
    let key = match resolve(&store, cfg)? {
        Credential::Plan => {
            let account = store.active().filter(|a| a.has_plan()).context(NO_LOGIN)?;
            let base = issuer()?;
            ensure!(
                account.issuer.as_deref().unwrap_or(ISSUER) == base,
                "ChatGPT issuer changed. Run `freehand login`."
            );
            api.extra.insert("auth".into(), json!("chatgpt"));
            // The loopback OAuth fixture issues its own tokens. Keep them on that same
            // server. Production credentials can only be used at the official API.
            if base != ISSUER {
                api.api_base = format!("{base}/v1");
            }
            Some(if !force_refresh && let Some(token) = account.fresh() {
                token.into()
            } else {
                refresh(home, account, force_refresh, &base).await?
            })
        }
        Credential::Key(key) => Some(key),
        Credential::None => None,
    };
    Ok(Connection { api, key })
}

fn issuer() -> Result<String> {
    let Some(custom) = from_env("FREEHAND_AUTH_BASE") else {
        return Ok(ISSUER.to_owned());
    };
    let base = custom.trim_end_matches('/');
    if base != ISSUER {
        let url = Url::parse(base).context("Invalid FREEHAND_AUTH_BASE")?;
        ensure!(
            url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "A custom FREEHAND_AUTH_BASE is only supported for loopback tests"
        );
    }
    Ok(base.to_owned())
}

fn client(base: &str) -> Result<Client> {
    let builder = Client::builder();
    let builder = if base == ISSUER {
        builder
    } else {
        builder.no_proxy()
    };
    Ok(builder
        .user_agent(concat!("freehand/", env!("CARGO_PKG_VERSION")))
        .redirect(redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()?)
}

async fn auth_lock(home: &Home) -> Result<File> {
    // Refresh tokens rotate. Wait for concurrent refreshers without blocking the Tokio executor.
    let path = home.0.join("auth.lock");
    tokio::task::spawn_blocking(move || {
        let file = File::options()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        file.lock()?;
        Ok(file)
    })
    .await?
}

async fn token_request(base: &str, fields: &[(&str, &str)]) -> Result<(u16, Value)> {
    let response = client(base)?
        .post(format!("{base}/api/accounts/oauth/token"))
        .header("accept", "application/json")
        .form(fields)
        .send()
        .await
        .map_err(|_| anyhow!("Cannot reach the ChatGPT token endpoint"))?;
    let status = response.status().as_u16();
    let body = response
        .json()
        .await
        .map_err(|_| anyhow!("Invalid token response (HTTP {status})"))?;
    Ok((status, body))
}

fn invalid_grant(data: &Value) -> bool {
    let err = &data["error"];
    let code = err
        .as_str()
        .or_else(|| err["code"].as_str())
        .or_else(|| err["type"].as_str())
        .or_else(|| data["code"].as_str());
    matches!(
        code,
        Some(
            "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
        )
    )
}

async fn refresh(home: &Home, seen: &Account, force: bool, base: &str) -> Result<String> {
    let _guard = auth_lock(home).await?;
    let mut store = Store::load(home)?;
    let account = store
        .active_mut()
        .filter(|a| a.has_plan() && a.subject == seen.subject && a.client_id == seen.client_id)
        .context(NO_LOGIN)?;
    if (!force || account.access_token != seen.access_token)
        && let Some(token) = account.fresh()
    {
        return Ok(token.into());
    }
    ensure!(
        account.issuer.as_deref().unwrap_or(ISSUER) == base,
        "ChatGPT issuer changed. Run `freehand login`."
    );
    let (status, response) = token_request(
        base,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &account.client_id),
            (
                "refresh_token",
                account.refresh_token.as_deref().context(NO_LOGIN)?,
            ),
            ("resource", RESOURCE),
        ],
    )
    .await?;
    if !(200..300).contains(&status) {
        if invalid_grant(&response) {
            account.clear();
            store.save(home)?;
            bail!("The ChatGPT sign-in is no longer valid. Run `freehand login`.");
        }
        bail!("Token refresh failed (HTTP {status})");
    }
    account.apply(&response)?;
    let token = account.access_token.clone().filter(|_| account.plan_usage);
    store.save(home)?;
    token.context(NO_GRANT)
}

async fn revoke(account: &Account) -> Result<()> {
    let base = issuer()?;
    ensure!(
        account.issuer.as_deref().unwrap_or(ISSUER) == base,
        "ChatGPT issuer changed"
    );
    let client = client(&base)?;
    let config: Value = client
        .get(format!("{base}/.well-known/openid-configuration"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let target = Url::parse(required(&config, "revocation_endpoint")?)?;
    ensure!(
        target.origin() == Url::parse(&base)?.origin()
            && target.username().is_empty()
            && target.password().is_none(),
        "Unexpected revocation endpoint"
    );
    let response = client
        .post(target)
        .form(&[
            ("token", account.refresh_token.as_deref().context(NO_LOGIN)?),
            ("token_type_hint", "refresh_token"),
            ("client_id", &account.client_id),
        ])
        .send()
        .await?;
    ensure!(response.status().is_success(), "Revocation failed");
    Ok(())
}

pub async fn logout(home: &Home) -> Result<()> {
    let _guard = auth_lock(home).await?;
    let mut store = Store::load(home)?;
    let Some(account) = store.active_mut().filter(|a| a.signed_in()) else {
        println!("Not signed in.");
        return Ok(());
    };
    let revoked = revoke(account).await.is_ok();
    account.clear();
    store.save(home)?;
    if revoked {
        println!("Signed out. The refresh token was revoked.");
    } else {
        println!(
            "Signed out locally, but revocation could not be confirmed. Disconnect Freehand in ChatGPT Settings > Security and login > Sign in with ChatGPT."
        );
    }
    Ok(())
}

fn host_id(home: &Home) -> Result<String> {
    let _guard = lock(&home.0.join("auth.lock"))?;
    let path = home.0.join("host_id");
    match fs::read_to_string(&path) {
        Ok(s) if s.trim().starts_with("urn:uuid:") && uuid::Uuid::parse_str(s.trim()).is_ok() => {
            return Ok(s.trim().into());
        }
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let id = uuid::Uuid::new_v4().urn().to_string();
    write(&path, format!("{id}\n").as_bytes())?;
    Ok(id)
}

fn random_string() -> Result<String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

// Never follow a key URL supplied by the token. Fetch the issuer's current keys
// once per browser sign-in, so a newly rotated signing key works immediately.
async fn claims(token: &str, base: &str, client_id: &str, nonce: &str) -> Result<Value> {
    let header = decode_header(token).map_err(|_| anyhow!("Malformed ID token"))?;
    ensure!(
        header.alg == Algorithm::RS256,
        "Unexpected ID token algorithm"
    );
    let kid = header.kid.context("ID token has no key ID")?;
    let http = client(base)?;
    let discovery: Value = http
        .get(format!("{base}/.well-known/openid-configuration"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(discovery["issuer"] == base, "Unexpected sign-in issuer");
    let uri = Url::parse(required(&discovery, "jwks_uri")?)?;
    ensure!(
        uri.origin() == Url::parse(base)?.origin()
            && uri.username().is_empty()
            && uri.password().is_none(),
        "Unexpected sign-in key endpoint"
    );
    let keys: JwkSet = http
        .get(uri)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let key = keys.find(&kid).context("Unknown ID token signing key")?;
    let key = DecodingKey::from_jwk(key).context("Invalid ID token signing key")?;
    let validation = identity_validation(base, client_id);
    let data = decode::<Value>(token, &key, &validation)
        .map_err(|_| anyhow!("ID token signature or identity verification failed"))?
        .claims;
    ensure!(
        data["nonce"] == nonce,
        "ID token nonce does not match this sign-in"
    );
    ensure!(
        data["sub"].as_str().is_some_and(|s| !s.is_empty()),
        "ID token has no subject"
    );
    Ok(data)
}

fn identity_validation(base: &str, client_id: &str) -> Validation {
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
    validation.set_issuer(&[base]);
    validation.set_audience(&[client_id]);
    validation.leeway = 60;
    validation
}

enum Callback {
    Ignore,
    Denied,
    Granted {
        code: String,
        client_id: Option<String>,
    },
}

async fn callback(mut socket: TcpStream, state: &str) -> Result<Callback> {
    let mut request = String::new();
    let mut reader = BufReader::new((&mut socket).take(16 * 1024));
    while request.len() < 16 * 1024 && !request.ends_with("\r\n\r\n") {
        if reader.read_line(&mut request).await? == 0 {
            return Ok(Callback::Ignore);
        }
    }
    let path = request
        .strip_prefix("GET ")
        .and_then(|r| r.split_whitespace().next())
        .unwrap_or("/");
    let url = Url::parse(&format!("http://127.0.0.1{path}"))?;
    let mut query = url.query_pairs().into_owned().collect::<BTreeMap<_, _>>();
    let (status, text, result) = if url.path() != "/auth/callback" {
        ("404 Not Found", "Not found.", Callback::Ignore)
    } else if query.get("state").map(String::as_str) != Some(state) {
        (
            "400 Bad Request",
            "Sign-in links do not match.",
            Callback::Ignore,
        )
    } else if !query.contains_key("error")
        && let Some(code) = query.remove("code").filter(|s| !s.is_empty())
    {
        (
            "200 OK",
            "Continue in the Freehand terminal. You can close this window.",
            Callback::Granted {
                code,
                client_id: query.remove("client_id").filter(|s| !s.is_empty()),
            },
        )
    } else {
        (
            "400 Bad Request",
            "ChatGPT was not connected.",
            Callback::Denied,
        )
    };
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = socket.write_all(reply.as_bytes()).await;
    Ok(result)
}

async fn wait_for_code(listener: TcpListener, state: &str) -> Result<(String, Option<String>)> {
    loop {
        let (socket, _) = listener.accept().await?;
        match timeout(Duration::from_secs(3), callback(socket, state)).await {
            Ok(Ok(Callback::Granted { code, client_id })) => return Ok((code, client_id)),
            Ok(Ok(Callback::Denied)) => bail!("ChatGPT sign-in was not completed"),
            _ => continue,
        }
    }
}

pub async fn login(home: &Home, port: u16, no_browser: bool, new_account: bool) -> Result<()> {
    let base = issuer()?;
    let host = host_id(home)?;
    let store = Store::load(home)?;
    let previous = store.active().filter(|a| {
        !new_account && !a.client_id.is_empty() && a.issuer.as_deref().unwrap_or(ISSUER) == base
    });
    let id = previous.map_or(DYNAMIC, |a| &a.client_id);
    let verifier = random_string()?;
    let state = random_string()?;
    let nonce = random_string()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) => listener,
        Err(e) if port != 0 && e.kind() == ErrorKind::AddrInUse => {
            TcpListener::bind(("127.0.0.1", 0)).await?
        }
        Err(e) => return Err(e.into()),
    };
    let port = listener.local_addr()?.port();
    let callback_url = format!("http://127.0.0.1:{port}/auth/callback");
    let mut url = Url::parse_with_params(
        &format!("{base}/api/accounts/authorize"),
        [
            ("client_id", id),
            ("response_type", "code"),
            ("redirect_uri", &callback_url),
            ("scope", SCOPE),
            ("resource", RESOURCE),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("ext_agent_host_id", &host),
        ],
    )?;
    if let Some(account) = previous {
        if let Some(email) = &account.email {
            url.query_pairs_mut().append_pair("login_hint", email);
        }
    } else {
        url.query_pairs_mut()
            .append_pair("agent_name_hint", "Freehand");
    }
    let remote = env::var_os("SSH_TTY").is_some() || env::var_os("SSH_CONNECTION").is_some();
    if remote {
        eprintln!(
            "Forward the sign-in port from your computer with ssh -L {port}:127.0.0.1:{port} <this host>."
        );
    }
    println!("Continue with ChatGPT in your browser. If it does not open, visit:\n{url}");
    if !no_browser
        && !remote
        && let Ok(mut child) = tokio::process::Command::new("xdg-open")
            .arg(url.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    {
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
    }
    let (code, issued) = timeout(Duration::from_secs(600), wait_for_code(listener, &state))
        .await
        .context("Timed out waiting for the browser sign-in")??;
    let client_id = if previous.is_some() {
        ensure!(
            issued.as_deref().is_none_or(|value| value == id),
            "Unexpected client ID in sign-in callback"
        );
        id
    } else {
        issued
            .as_deref()
            .filter(|value| *value != DYNAMIC)
            .context("Registration incomplete. The callback did not contain an issued client ID.")?
    };
    let (status, token) = token_request(
        &base,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &callback_url),
            ("resource", RESOURCE),
        ],
    )
    .await?;
    ensure!(
        (200..300).contains(&status),
        "Code exchange failed (HTTP {status}). Run `freehand login` again."
    );
    let identity = claims(required(&token, "id_token")?, &base, client_id, &nonce).await?;
    let subject = required(&identity, "sub")?;
    if let Some(account) = previous {
        ensure!(
            account.subject == subject,
            "Signed in as a different account. Use `freehand login --new-account` to add it."
        );
    }
    let _guard = auth_lock(home).await?;
    let mut updated = Store::load(home)?;
    let registration = updated
        .accounts
        .iter()
        .find(|(_, a)| a.subject == subject && a.client_id == client_id)
        .map(|(key, _)| key.clone())
        .unwrap_or_else(|| {
            if updated.accounts.contains_key(subject) {
                format!("{subject}:{client_id}")
            } else {
                subject.into()
            }
        });
    let account = updated.accounts.entry(registration.clone()).or_default();
    account.client_id = client_id.into();
    account.subject = subject.into();
    account.email = identity["email"].as_str().map(str::to_owned);
    account.issuer = Some(base);
    account
        .extra
        .insert("ext_agent_host_id".into(), json!(host));
    account.scopes.clear();
    account.apply(&token)?;
    let plan = account.plan_usage;
    let label = account.label();
    updated.active = Some(registration);
    updated.save(home)?;
    println!("Signed in with ChatGPT as {label}.");
    ensure!(plan, NO_GRANT);
    println!("{PLAN_LINE}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Overrides;
    use std::os::unix::fs::PermissionsExt;

    fn home() -> (tempfile::TempDir, Home) {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().to_owned());
        (dir, home)
    }

    #[test]
    fn keys_are_private_and_status_never_shows_values() -> Result<()> {
        let (_dir, home) = home();
        let value = random_string()?;
        let name = format!("TEST_{}", uuid::Uuid::new_v4().simple());
        assert!(set_key(&home, &name, Some(&value))?);
        let path = home.0.join("auth.json");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        let (text, found) = status(&home)?;
        assert!(found && text.contains(&format!("API key {name}: saved")));
        assert!(!text.contains(&value));
        assert!(set_key(&home, &name, None)?);
        assert!(!set_key(&home, &name, None)?);
        assert!(set_key(&home, "BAD NAME", Some(&value)).is_err());
        fs::write(&path, b"{")?;
        assert!(set_key(&home, &name, Some(&value)).is_err());
        assert_eq!(fs::read(&path)?, b"{");
        Ok(())
    }

    #[test]
    fn host_id_survives_sign_out_and_tokens_rotate_together() -> Result<()> {
        let (_dir, home) = home();
        let host = host_id(&home)?;
        assert!(host.starts_with("urn:uuid:"));
        assert_eq!(host_id(&home)?, host);
        let mut account = Account {
            client_id: "issued".into(),
            ..Account::default()
        };
        account.apply(
            &json!({"access_token":random_string()?,"refresh_token":random_string()?,
            "expires_in":90,"scope":PLAN}),
        )?;
        assert!(account.has_plan() && account.fresh().is_none());
        let old = account.refresh_token.clone();
        assert!(
            account
                .apply(&json!({"access_token":random_string()?}))
                .is_err()
        );
        assert!(old == account.refresh_token);
        account.apply(
            &json!({"access_token":random_string()?,"refresh_token":random_string()?,
            "expires_in":3600}),
        )?;
        assert!(account.has_plan() && account.fresh().is_some() && old != account.refresh_token);
        assert!(invalid_grant(
            &json!({"error":{"code":"refresh_token_reused"}})
        ));
        assert!(!invalid_grant(&json!({"error":"rate_limited"})));
        account.clear();
        assert!(!account.signed_in() && account.fresh().is_none());
        assert_eq!(account.client_id, "issued");
        Ok(())
    }

    #[tokio::test]
    async fn custom_servers_receive_only_named_keys() -> Result<()> {
        let (_dir, home) = home();
        let plan = random_string()?;
        let named = random_string()?;
        let key_name = format!("TEST_{}", uuid::Uuid::new_v4().simple());
        let auth = json!({"active":"user","accounts":{"user":{"subject":"user","plan_usage":true,
            "refresh_token":random_string()?,"access_token":plan,"expires_at":now()+3600.0}}});
        save(&home.0.join("auth.json"), &auth)?;
        set_key(&home, &key_name, Some(&named))?;
        let mut cfg = Config::new(&home.0, &json!({}), &Overrides::default(), false)?;
        let Connection { api, key } = connect(&home, &cfg, false).await?;
        assert!(api.is_chatgpt() && key.as_ref() == Some(&plan));
        cfg.api_key_env = Some(key_name.clone());
        let Connection { api, key } = connect(&home, &cfg, false).await?;
        assert!(!api.is_chatgpt() && key.as_ref() == Some(&named));
        cfg.api.api_base = "http://127.0.0.1:1/v1".into();
        cfg.api_key_env = None;
        assert!(problem(&home, &cfg)?.is_none());
        let Connection { api, key } = connect(&home, &cfg, false).await?;
        assert!(!api.is_chatgpt() && key.is_none());
        cfg.api_key_env = Some(key_name);
        let Connection { api, key } = connect(&home, &cfg, false).await?;
        assert!(!api.is_chatgpt() && key.as_ref() == Some(&named));
        cfg.api.extra.insert("auth".into(), json!("none"));
        assert!(connect(&home, &cfg, false).await?.key.is_none());
        cfg.api.extra.insert("auth".into(), json!("chatgpt"));
        assert!(connect(&home, &cfg, false).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn missing_plan_permission_never_selects_a_saved_key() -> Result<()> {
        let (_dir, home) = home();
        let store = json!({
            "active":"user",
            "accounts":{"user":{"subject":"user","refresh_token":random_string()?,"plan_usage":false}},
            "api_keys":{"OPENAI_API_KEY":random_string()?}
        });
        save(&home.0.join("auth.json"), &store)?;
        let mut cfg = Config::new(&home.0, &json!({}), &Overrides::default(), false)?;
        assert_eq!(problem(&home, &cfg)?.as_deref(), Some(NO_GRANT));
        pin_plan(&home, &mut cfg)?;
        assert!(cfg.api.is_chatgpt());
        assert!(connect(&home, &cfg, false).await.is_err());
        save(
            &home.0.join("auth.json"),
            &json!({"api_keys":store["api_keys"]}),
        )?;
        assert_eq!(problem(&home, &cfg)?.as_deref(), Some(NO_LOGIN));
        assert!(connect(&home, &cfg, false).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn wrong_state_does_not_end_sign_in() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let endpoint = format!("http://{}/auth/callback", listener.local_addr()?);
        let waiter = tokio::spawn(wait_for_code(listener, "pending"));
        let client = Client::builder().no_proxy().build()?;
        let wrong = client
            .get(&endpoint)
            .query(&[("state", "wrong"), ("code", "other")])
            .send()
            .await?;
        assert_eq!(wrong.status(), 400);
        let correct = client
            .get(endpoint)
            .query(&[
                ("state", "pending"),
                ("code", "ok"),
                ("client_id", "issued"),
            ])
            .send()
            .await?;
        assert_eq!(correct.status(), 200);
        let (code, id) = timeout(Duration::from_secs(1), waiter).await???;
        assert_eq!(code, "ok");
        assert_eq!(id.as_deref(), Some("issued"));
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_refreshes_share_rotation_and_invalid_grant_clears_tokens() -> Result<()> {
        let (_dir, home) = home();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let base = format!("http://{}", listener.local_addr()?);
        let old = random_string()?;
        let rotated = random_string()?;
        let fresh = random_string()?;
        let auth = json!({"active":"user","accounts":{"user":{
            "subject":"user","client_id":"client","issuer":base,"plan_usage":true,"scopes":[PLAN],
            "refresh_token":old,"access_token":random_string()?,"expires_at":now()+3600.0
        }}});
        save(&home.0.join("auth.json"), &auth)?;
        let success = json!({"access_token":fresh,"refresh_token":rotated,"expires_in":3600});
        let mock = tokio::spawn(async move {
            for (token, status, body) in [
                (old, 200, success),
                (rotated, 400, json!({"error":"invalid_grant"})),
            ] {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    ensure!(reader.read_line(&mut headers).await? > 0, "Unexpected EOF");
                }
                assert!(headers.starts_with("POST /api/accounts/oauth/token HTTP/1.1"));
                let len: usize = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .context("missing content length")?
                    .parse()?;
                let mut form = vec![0; len];
                reader.read_exact(&mut form).await?;
                let params =
                    Url::parse(&format!("http://127.0.0.1/?{}", String::from_utf8(form)?))?
                        .query_pairs()
                        .into_owned()
                        .collect::<BTreeMap<_, _>>();
                assert!(params["refresh_token"] == token && params["client_id"] == "client");
                assert!(params["resource"] == RESOURCE && params["grant_type"] == "refresh_token");
                assert!(!params.contains_key("scope"));
                let reply = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.to_string().len()
                );
                reader.get_mut().write_all(reply.as_bytes()).await?;
            }
            Ok::<_, anyhow::Error>(())
        });
        let store = Store::load(&home)?;
        let seen = store.active().context(NO_LOGIN)?;
        let (one, two) = tokio::join!(
            refresh(&home, seen, true, &base),
            refresh(&home, seen, true, &base)
        );
        assert!(one? == fresh && two? == fresh);
        let after = Store::load(&home)?;
        assert!(
            refresh(&home, after.active().context(NO_LOGIN)?, true, &base)
                .await
                .is_err()
        );
        timeout(Duration::from_secs(2), mock).await???;
        let updated = Store::load(&home)?;
        let account = updated.active().context(NO_LOGIN)?;
        assert!(!account.signed_in());
        assert_eq!(account.client_id, "client");
        Ok(())
    }
}
