//! Script the next expected request on a single loopback origin. Serve each
//! exchange inline so an unexpected request fails the test that triggered it.
use super::{Sandbox, WAIT, command};
use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use http_body_util::BodyExt;
use hyper::{Method, Response, StatusCode, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use reqwest::Url;
use rsa::{BigUint, Pkcs1v15Sign, RsaPrivateKey, traits::PublicKeyParts};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};
use tungstenite::handshake::server::Request;

pub(super) const CLIENT: &str = "issued-test-client";
const CODE: &str = "fixture-auth-code";
const ACCESS: &str = "fixture-access-";
const REFRESH: &str = "fixture-refresh-";
const API_KEY: &str = "must-never-be-used";
const ID_HEADER: &[u8] = br#"{"alg":"RS256","kid":"test"}"#;
const TOKEN_PATH: &str = "/api/accounts/oauth/token";
const RESOURCE: &str = "https://api.openai.com/v1";

pub(super) fn assert_no_secrets(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    for secret in [CODE, ACCESS, REFRESH, API_KEY, &BASE64.encode(ID_HEADER)] {
        assert!(!text.contains(secret), "CLI leaked a fixture credential");
    }
}

type Form = HashMap<String, String>;

pub(super) struct Issuer {
    listener: TcpListener,
    base: String,
    key: RsaPrivateKey,
    generation: usize,
}

impl Issuer {
    pub async fn new() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let base = format!("http://{}", listener.local_addr()?);
        // Public test fixture only. Reuse these primes to avoid generating a
        // 2048-bit key on every debug test run. The CLI must verify real signatures.
        let p = BigUint::parse_bytes(
            b"cb18655059016f1ad0eb328235912f417636ef72da217975cfcc8da3e5bd7f11\
            327098e3e64726575f11ea164600204a83090eb138c04c39f591110b05f1a56e\
            228ee9d2bed14dee374a4a623e156ecab9516bc7fb44aec37937f08d54b09353\
            ad1b8be847a7adf1fdc7a066e84262a27020126799351c895dc75b4242f06e3b",
            16,
        )
        .unwrap();
        let q = BigUint::parse_bytes(
            b"f09666aed31d6e679664e44199624e86ae2b5a4aeaf66e073a99dc80d10ec0cb\
            59297f3e610159a9dd494317c75737a07b226fa19dae00929c7569a3a59f4550\
            74e21244d4e602827aa5e60db52218a7d32d06cc28a9c1355f0d6a65d2c5a0b4\
            e6f7ee40f6289745222d463c5ad38e8937be2ed8c43f2563b4b5569b1c31756d",
            16,
        )
        .unwrap();
        let key = RsaPrivateKey::from_p_q(p, q, 65537u32.into())?;
        Ok(Self {
            listener,
            base,
            key,
            generation: 0,
        })
    }

    pub fn cli(&self, sandbox: &Sandbox) -> Command {
        let mut cmd = command(sandbox);
        cmd.env("FREEHAND_AUTH_BASE", &self.base)
            .env("OPENAI_API_KEY", API_KEY)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    async fn accept(&self, path: &str) -> Result<TcpStream> {
        let (socket, _) = timeout(WAIT, self.listener.accept())
            .await
            .with_context(|| format!("Waiting for {path}"))??;
        Ok(socket)
    }

    async fn http(
        &self,
        method: Method,
        path: &str,
        body: Value,
        check: impl Fn(Form),
    ) -> Result<()> {
        let socket = self.accept(path).await?;
        let service = service_fn(async |req: hyper::Request<hyper::body::Incoming>| {
            assert_eq!(req.method(), method);
            assert_eq!(req.uri().path(), path);
            if path.starts_with("/v1/") {
                assert_eq!(req.headers()["authorization"], self.bearer());
            }
            let mut response = Response::new(body.to_string());
            if path == "/v1/responses" {
                assert_eq!(req.headers()["upgrade"], "websocket");
                *response.status_mut() = StatusCode::UNAUTHORIZED;
            }
            let data = req.into_body().collect().await?.to_bytes();
            check(serde_urlencoded::from_bytes(&data).unwrap());
            Ok::<_, hyper::Error>(response)
        });
        let connection = http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(socket), service);
        timeout(WAIT, connection).await??;
        Ok(())
    }

    async fn get(&self, path: &str, body: Value) -> Result<()> {
        self.http(Method::GET, path, body, |_| {}).await
    }

    async fn discovery(&self) -> Result<()> {
        self.get(
            "/.well-known/openid-configuration",
            json!({
                "issuer":self.base, "jwks_uri":format!("{}/.well-known/jwks.json", self.base),
                "revocation_endpoint":format!("{}/oauth/revoke", self.base)
            }),
        )
        .await
    }

    pub async fn catalog(&self) -> Result<()> {
        self.catalog_with_tiers(json!([{"id":"priority","name":"Fast"}]))
            .await
    }

    pub async fn catalog_with_tiers(&self, tiers: Value) -> Result<()> {
        self.get(
            "/v1/models",
            json!({"models":[
                {"slug":"other-model","visibility":"list"},
                {"slug":"gpt-6.3-astra","visibility":"list","display_name":"ChatGPT fixture",
                 "service_tiers":tiers,"context_window":128000}
            ]}),
        )
        .await
    }

    fn bearer(&self) -> String {
        format!("Bearer {ACCESS}{}", self.generation)
    }

    fn tokens(&mut self) -> Value {
        self.generation += 1;
        json!({"access_token": format!("{ACCESS}{}", self.generation),
            "refresh_token":format!("{REFRESH}{}", self.generation), "expires_in":3600})
    }

    fn id_token(&self, nonce: &str, fault: Option<&str>) -> Result<String> {
        let mut claims = json!({"iss":self.base, "sub":"tester", "aud":CLIENT,
            "nonce":nonce, "exp":chrono::Utc::now().timestamp()+3600});
        match fault {
            Some(field @ ("iss" | "aud" | "nonce")) => claims[field] = json!("other"),
            Some("exp") => claims["exp"] = json!(1),
            None | Some("signature") => (),
            _ => panic!("Unknown ID token fault"),
        }
        let header = BASE64.encode(ID_HEADER);
        let message = format!("{header}.{}", BASE64.encode(claims.to_string()));
        let mut signature = self
            .key
            .sign(Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(&message))?;
        if fault == Some("signature") {
            signature[0] ^= 1;
        }
        Ok(format!("{message}.{}", BASE64.encode(signature)))
    }

    async fn authorize(&self, child: &mut Child, first: bool) -> Result<Form> {
        let mut lines = BufReader::new(child.stdout.as_mut().unwrap()).lines();
        assert!(
            lines
                .next_line()
                .await?
                .unwrap()
                .contains("Continue with ChatGPT")
        );
        let url = Url::parse(&lines.next_line().await?.context("Missing sign-in URL")?)?;
        assert_eq!(url.origin(), Url::parse(&self.base)?.origin());
        assert_eq!(url.path(), "/api/accounts/authorize");
        let params: Form = url.query_pairs().into_owned().collect();
        assert_eq!(
            params["client_id"],
            if first {
                "dynamic_agent_client"
            } else {
                CLIENT
            }
        );
        assert_eq!(params.contains_key("agent_name_hint"), first);
        assert!(params["ext_agent_host_id"].starts_with("urn:uuid:"));
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["code_challenge"].len(), 43);
        assert!(
            params["scope"]
                .split_whitespace()
                .any(|s| s == "chatgpt.tokens.use.direct")
        );
        let callback = Url::parse(&params["redirect_uri"])?;
        assert_eq!(callback.scheme(), "http");
        assert_eq!(callback.host_str(), Some("127.0.0.1"));
        assert_eq!(callback.path(), "/auth/callback");
        let browser = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        for (state, status) in [("wrong-state", 400), (params["state"].as_str(), 200)] {
            let mut url = callback.clone();
            url.query_pairs_mut()
                .append_pair("code", CODE)
                .append_pair("state", state);
            if first {
                url.query_pairs_mut().append_pair("client_id", CLIENT);
            }
            assert_eq!(browser.get(url).send().await?.status(), status);
        }
        Ok(params)
    }

    pub async fn login(
        &mut self,
        sandbox: &Sandbox,
        first: bool,
        fault: Option<&str>,
    ) -> Result<String> {
        let mut child = self
            .cli(sandbox)
            .args(["login", "--no-browser", "--port", "0"])
            .spawn()?;
        let params = timeout(WAIT, self.authorize(&mut child, first)).await??;
        let mut token = self.tokens();
        token["id_token"] = json!(self.id_token(&params["nonce"], fault)?);
        token["scope"] = json!(params["scope"]);
        self.http(Method::POST, TOKEN_PATH, token, |form| {
            assert_eq!(form["grant_type"], "authorization_code");
            assert_eq!(form["client_id"], CLIENT);
            assert_eq!(form["resource"], RESOURCE);
            assert_eq!(form["code"], CODE);
            assert_eq!(form["redirect_uri"], params["redirect_uri"]);
            assert_eq!(
                BASE64.encode(Sha256::digest(&form["code_verifier"])),
                params["code_challenge"]
            );
        })
        .await?;
        self.discovery().await?;
        self.get("/.well-known/jwks.json", json!({"keys":[{
            "kty":"RSA","kid":"test","alg":"RS256","use":"sig",
            "n":BASE64.encode(self.key.n().to_bytes_be()), "e":BASE64.encode(self.key.e().to_bytes_be())
        }]})).await?;
        if fault.is_none() {
            self.catalog().await?;
        }
        let (out, err) = super::finish(child, fault.is_none()).await?;
        if fault.is_some() {
            assert!(err.contains("ID token"), "{err}");
        } else {
            assert!(out.contains("Signed in with ChatGPT as tester"), "{out}");
        }
        Ok(params["ext_agent_host_id"].clone())
    }

    pub async fn reject_and_refresh(&mut self) -> Result<()> {
        self.get("/v1/responses", json!({"error":{"message":"Expired"}}))
            .await?;
        let old = format!("{REFRESH}{}", self.generation);
        let tokens = self.tokens();
        self.http(Method::POST, TOKEN_PATH, tokens, |form| {
            assert_eq!(form["client_id"], CLIENT);
            assert_eq!(form["resource"], RESOURCE);
            assert_eq!(form["grant_type"], "refresh_token");
            assert_eq!(form["refresh_token"], old);
        })
        .await
    }

    pub async fn revoke(&self) -> Result<()> {
        self.discovery().await?;
        self.http(Method::POST, "/oauth/revoke", json!({}), |form| {
            assert_eq!(form["client_id"], CLIENT);
            assert_eq!(form["token_type_hint"], "refresh_token");
            assert_eq!(form["token"], format!("{REFRESH}{}", self.generation));
        })
        .await
    }

    pub async fn socket(&self) -> Result<WebSocketStream<TcpStream>> {
        let stream = self.accept("/v1/responses").await?;
        #[allow(clippy::result_large_err)]
        let validate = |req: &Request, response| {
            assert_eq!(req.uri().path(), "/v1/responses");
            assert_eq!(req.headers()["authorization"], self.bearer());
            Ok(response)
        };
        Ok(timeout(WAIT, accept_hdr_async(stream, validate)).await??)
    }
}
