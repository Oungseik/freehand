use crate::{directory, lock, save, settings};
use anyhow::{Context, Result, ensure};
use freehand_providers::{Api, Provider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
    sync::LazyLock,
};

#[derive(Clone, Debug)]
pub struct Home(pub PathBuf);

impl Home {
    pub fn resolve() -> Result<Self> {
        let path = match env::var_os("FREEHAND_HOME").filter(|p| !p.is_empty()) {
            Some(p) => PathBuf::from(p),
            None => PathBuf::from(env::var_os("HOME").context("Set HOME or FREEHAND_HOME")?)
                .join(".freehand"),
        };
        directory(&path)?;
        let home = Self(path.canonicalize()?);
        directory(&home.0.join("sessions"))?;
        Ok(home)
    }

    pub fn settings(&self) -> Result<Value> {
        settings(&self.0.join("config.json"))
    }

    pub fn update(&self, modify: impl FnOnce(&mut Value) -> Result<()>) -> Result<()> {
        let _guard = lock(&self.0.join("config.lock"))?;
        let mut data = self.settings()?;
        modify(&mut data)?;
        save(&self.0.join("config.json"), &data)
    }
}

#[derive(Clone, Default)]
pub struct Overrides {
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub workdir: PathBuf,
    #[serde(default)]
    pub project_instructions: bool,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub max_turns: Option<u64>,
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    #[serde(default)]
    pub progress_updates: bool,
    #[serde(flatten)]
    pub api: Api,
}

pub static WINDOWS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../data/windows.json")).expect("embedded context windows")
});
pub static SERVICES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../data/services.json")).expect("embedded provider presets")
});

pub const CHAT_ERROR: &str = "--provider openai-chat needs --api-base and --model (for example --api-base https://openrouter.ai/api/v1 --model <model id> --api-key-env OPENROUTER_API_KEY).";

impl Config {
    pub fn new(cwd: &Path, settings: &Value, args: &Overrides, interactive: bool) -> Result<Self> {
        let stored = || {
            serde_json::from_value::<Provider>(
                settings
                    .get("provider")
                    .cloned()
                    .unwrap_or(json!("openai-responses")),
            )
        };
        let mut provider = match args.provider {
            Some(p) => p,
            None => stored()?,
        };
        let same = stored().ok() == Some(provider);
        let mut data = json!({"workdir":cwd,"max_turns":if interactive{None}else{Some(1000)},"progress_updates":interactive,"reasoning_effort":"high"});
        for key in [
            "reasoning_effort",
            "send_reasoning",
            "compaction",
            "bash_timeout_s",
            "request_max_retries",
            "stream_max_retries",
            "stream_idle_timeout_ms",
            "retry_budget_s",
            "stream",
            "shell_environment_policy",
            "max_cost_usd",
            "max_turns",
            "tool_output_max_chars",
            "status_line",
            "progress_updates",
            "parallel_tool_calls",
            "keep_reasoning_items",
            "prompt_cache_key",
            "reasoning_summary",
            "image_max_bytes",
        ] {
            if let Some(v) = settings.get(key) {
                data[key] = v.clone();
            }
        }
        if same {
            for key in [
                "auth",
                "api_base",
                "api_key_env",
                "model",
                "context_window",
                "max_output_tokens",
                "request_extra",
                "model_options",
                "service_tier",
                "pricing_per_token",
            ] {
                if let Some(v) = settings.get(key) {
                    data[key] = v.clone();
                }
            }
        }
        let default = match provider {
            Provider::Responses => "gpt-6.1-sol",
            Provider::Anthropic => "claude-opus-5-5",
            Provider::Chat => "",
        };
        let model = args
            .model
            .as_deref()
            .or_else(|| data["model"].as_str())
            .unwrap_or(default)
            .to_owned();
        if args.provider.is_none()
            && let Some(base) = settings["gateway"]["api_base"].as_str()
        {
            let gateway = &settings["gateway"];
            let base = base.trim_end_matches('/');
            let url = if model.contains("claude-") {
                provider = Provider::Anthropic;
                gateway["anthropic_api_base"]
                    .as_str()
                    .unwrap_or_else(|| base.strip_suffix("/v1").unwrap_or(base))
            } else {
                provider = if model.contains("gemini-") {
                    Provider::Chat
                } else {
                    Provider::Responses
                };
                base
            };
            data["api_base"] = json!(url);
            data["api_key_env"] = gateway["api_key_env"].clone();
            data["auth"] = json!("api_key");
            data["accounts"] = gateway["accounts"].clone();
        }
        if let Some(base) = &args.api_base {
            if data["api_base"]
                .as_str()
                .unwrap_or(provider.api_base())
                .trim_end_matches('/')
                != base.trim_end_matches('/')
            {
                // Never carry credentials from the old endpoint to a new one.
                data["api_key_env"] = Value::Null;
                data["auth"] = json!("auto");
            }
            data["api_base"] = json!(base.trim_end_matches('/'));
        }
        if !data["api_base"].is_string() {
            data["api_base"] = json!(provider.api_base());
        }
        if let Some(key) = &args.api_key_env {
            data["api_key_env"] = json!(key);
        }
        ensure!(!model.is_empty() && data["api_base"] != "", "{CHAT_ERROR}");
        data["provider"] = json!(provider);
        data["model"] = json!(model);
        for key in [
            "reasoning_effort",
            "context_window",
            "max_output_tokens",
            "service_tier",
            "request_extra",
            "image_max_bytes",
        ] {
            if !settings["model_options"][&model][key].is_null() && same {
                data[key] = settings["model_options"][&model][key].clone();
            }
        }
        if data["context_window"].is_null() {
            data["context_window"] = WINDOWS[&model].clone();
        }
        if let Some(e) = &args.effort {
            data["reasoning_effort"] = json!(e);
        }
        let cfg: Self = serde_json::from_value(data).context("Invalid Freehand settings")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        crate::compaction::validate(self)?;
        let url = reqwest::Url::parse(&self.api.api_base).context("Invalid API base URL")?;
        ensure!(
            matches!(url.scheme(), "https" | "http")
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "Use an HTTP(S) base URL without credentials, query or fragment"
        );
        ensure!(
            self.workdir.is_absolute() && self.workdir.is_dir(),
            "Working directory unavailable: {}",
            self.workdir.display()
        );
        Ok(())
    }

    pub fn option(&self, key: &str) -> &Value {
        self.api.extra.get(key).unwrap_or(&Value::Null)
    }
    pub fn official(&self) -> bool {
        self.api.api_base.trim_end_matches('/') == self.api.provider.api_base()
    }
    pub fn key_name(&self) -> Option<&str> {
        self.api_key_env
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| match self.api.provider {
                Provider::Responses if self.official() => Some("OPENAI_API_KEY"),
                Provider::Anthropic if self.official() => Some("ANTHROPIC_API_KEY"),
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_implicit_key_for_a_different_endpoint() {
        let cfg = Config::new(
            Path::new("/"),
            &json!({"api_key_env":"MY_KEY"}),
            &Overrides {
                api_base: Some("http://localhost/v1".into()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        assert_eq!(cfg.key_name(), None);
        assert_eq!(cfg.api.model, "gpt-6.1-sol");
    }
    #[test]
    fn gateway_routes_by_model() {
        let cfg=Config::new(Path::new("/"),&json!({"gateway":{"api_base":"http://localhost/v1","api_key_env":"PROXY"},"model":"claude-opus-5-5"}),&Overrides::default(),true).unwrap();
        assert_eq!(cfg.api.provider, Provider::Anthropic);
        assert_eq!(cfg.api.api_base, "http://localhost");
        assert_eq!(cfg.key_name(), Some("PROXY"));
    }
}
