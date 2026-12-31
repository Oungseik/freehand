use crate::{directory, lock, save, settings};
use anyhow::{Context, Result, ensure};
use freehand_openai::Api;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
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

/// An in-memory overlay for the terminal. Never persist it with session options.
#[derive(Clone, Copy, Debug)]
pub struct ConversationPreferences {
    pub(crate) request_user_input: bool,
    pub(crate) progress_updates: bool,
}

impl Default for ConversationPreferences {
    fn default() -> Self {
        Self {
            request_user_input: true,
            progress_updates: true,
        }
    }
}

impl ConversationPreferences {
    pub fn read(settings: &Value, previous: Option<Self>) -> Result<Self> {
        let mut prefs = previous.unwrap_or_default();
        // Removing a key restores the default. On reload a bad value affects only that key.
        for (key, current) in [
            ("request_user_input", &mut prefs.request_user_input),
            ("progress_updates", &mut prefs.progress_updates),
        ] {
            match settings.get(key) {
                None => *current = true,
                Some(Value::Bool(value)) => *current = *value,
                Some(_) if previous.is_some() => continue,
                Some(_) => anyhow::bail!("{key} must be true or false"),
            }
        }
        Ok(prefs)
    }
}

#[derive(Clone, Default)]
pub struct Overrides {
    pub model: Option<String>,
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
    pub max_turns: Option<u64>,
    #[serde(default)]
    pub progress_updates: bool,
    #[serde(flatten)]
    pub api: Api,
}

pub const SUPPORTED_MODELS: &[&str] = &["gpt-6.3-astra"];

fn saved_model<'a>(settings: &'a Value, session: Option<&'a str>) -> &'a str {
    session
        .into_iter()
        .chain(settings["model"].as_str())
        .find(|id| SUPPORTED_MODELS.contains(id))
        .unwrap_or(SUPPORTED_MODELS[0])
}

fn check_model(model: &str) -> Result<()> {
    ensure!(
        SUPPORTED_MODELS.contains(&model),
        "Unsupported model '{model}'. Choose from: {}",
        SUPPORTED_MODELS.join(", ")
    );
    Ok(())
}

fn model_option<'a>(settings: &'a Value, model: &str, key: &str) -> Option<&'a Value> {
    settings["model_options"][model]
        .get(key)
        .or_else(|| settings.get(key))
        .or_else(|| match key {
            "context_window" => settings["catalog_context_windows"].get(model),
            _ => None,
        })
}

const SESSION_SETTINGS: &[&str] = &[
    "compaction",
    "bash_timeout_s",
    "request_max_retries",
    "stream_max_retries",
    "stream_write_timeout_ms",
    "stream_first_event_timeout_ms",
    "stream_idle_timeout_ms",
    "retry_budget_s",
    "unbounded_connection_retries",
    "shell_environment_policy",
    "max_turns",
    "tool_output_max_chars",
    "status_line",
    "progress_updates",
    "parallel_tool_calls",
    "prompt_cache_key",
    "reasoning_summary",
];

const MODEL_SETTINGS: &[&str] = &[
    "context_window",
    "service_tier",
    "reasoning_effort",
    "image_max_bytes",
];

impl Config {
    pub fn new(cwd: &Path, settings: &Value, args: &Overrides, interactive: bool) -> Result<Self> {
        let mut data = json!({"workdir":cwd,"max_turns":if interactive{None}else{Some(1000)},"progress_updates":interactive,"reasoning_effort":"high"});
        for &key in SESSION_SETTINGS {
            if let Some(v) = settings.get(key) {
                data[key] = v.clone();
            }
        }
        let model = args
            .model
            .as_deref()
            .unwrap_or_else(|| saved_model(settings, None));
        data["model"] = json!(model);
        for &key in MODEL_SETTINGS {
            if let Some(value) = model_option(settings, model, key) {
                data[key] = value.clone();
            }
        }
        if let Some(e) = &args.effort {
            data["reasoning_effort"] = json!(e);
        }
        let cfg: Self = serde_json::from_value(data).with_context(|| {
            // Serde's flattened maps report the wrong type but omit the key.
            for (key, value) in settings.as_object().into_iter().flatten() {
                if serde_json::from_value::<freehand_openai::RetryPolicy>(json!({(key):value}))
                    .is_err()
                {
                    return format!("Invalid Freehand setting: {key}");
                }
            }
            "Invalid Freehand settings".to_owned()
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub(crate) fn reload_model(&mut self, settings: &Value, requested: Option<&str>) -> Result<()> {
        let model = requested.unwrap_or_else(|| saved_model(settings, Some(&self.api.model)));
        check_model(model)?;
        let mut load = |key: &str| {
            if let Some(value) = model_option(settings, model, key) {
                self.api.extra.insert(key.into(), value.clone());
            } else {
                self.api.extra.remove(key);
            }
        };
        // Use the latest speed preference and account limit even on resume.
        load("service_tier");
        self.context_window =
            model_option(settings, model, "context_window").and_then(Value::as_u64);
        if self.api.model != model {
            load("image_max_bytes");
            self.api.model = model.into();
        }
        Ok(())
    }

    pub fn is_fast(&self) -> bool {
        matches!(
            self.option("service_tier").as_str(),
            Some("priority" | "fast")
        )
    }

    pub fn validate(&self) -> Result<()> {
        self.api.retry.validate()?;
        crate::compaction::validate(self)?;
        check_model(&self.api.model)?;
        ensure!(
            self.option("provider")
                .as_str()
                .is_none_or(|v| v == "openai-responses")
                && self
                    .option("api_base")
                    .as_str()
                    .is_none_or(|s| s.trim_end_matches('/') == "https://api.openai.com/v1")
                && !matches!(self.option("auth").as_str(), Some("none" | "api_key")),
            "This session used a different connection. Start a new ChatGPT session with `freehand`."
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn editor_schema() -> Value {
        serde_json::from_str(include_str!("../../../docs/config.schema.json")).unwrap()
    }

    #[test]
    fn editor_schema_covers_global_settings_and_only_supported_model_overrides() {
        let schema = editor_schema();
        let props = &schema["properties"];
        let global_only = [
            "$schema",
            "auth",
            "catalog_context_windows",
            "file_roots",
            "hooks",
            "mcp_servers",
            "model",
            "model_options",
            "projects",
            "request_user_input",
            "theme",
        ];
        let expected: BTreeSet<_> = [SESSION_SETTINGS, MODEL_SETTINGS, &global_only]
            .into_iter()
            .flatten()
            .copied()
            .collect();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            props
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            expected
        );
        assert_eq!(props["model"]["enum"], json!(SUPPORTED_MODELS));
        let options = &props["model_options"];
        assert_eq!(options["additionalProperties"], false);
        let models = options["properties"].as_object().unwrap();
        assert_eq!(models.len(), SUPPORTED_MODELS.len());
        for &id in SUPPORTED_MODELS {
            assert_eq!(models[id]["additionalProperties"], false);
            let fields = models[id]["properties"].as_object().unwrap();
            assert_eq!(fields.len(), MODEL_SETTINGS.len());
            for &key in MODEL_SETTINGS {
                assert_eq!(fields[key], json!({"$ref":format!("#/properties/{key}")}));
            }
        }
    }

    #[test]
    fn editor_defaults_match_new_interactive_sessions() {
        let props = &editor_schema()["properties"];
        let cfg = Config::new(Path::new("/"), &json!({}), &Overrides::default(), true).unwrap();
        let prefs = ConversationPreferences::default();
        assert_eq!(
            props["request_user_input"]["default"],
            prefs.request_user_input
        );
        assert_eq!(props["progress_updates"]["default"], prefs.progress_updates);
        assert_eq!(props["model"]["default"], cfg.api.model);
        assert_eq!(
            props["reasoning_effort"]["default"],
            json!(cfg.api.reasoning_effort)
        );
        assert_eq!(props["image_max_bytes"]["default"], cfg.image_limit());
        for (key, value) in json!(cfg.api.retry).as_object().unwrap() {
            assert_eq!(props[key].get("default"), Some(value), "{key}");
        }
    }

    #[test]
    fn editor_limits_match_bash_images_and_compaction() {
        fn check_range(field: &Value, accepts: impl Fn(i64) -> bool) {
            let min = field["minimum"].as_i64().unwrap();
            let max = field["maximum"].as_i64().unwrap();
            for (n, ok) in [(min - 1, false), (min, true), (max, true), (max + 1, false)] {
                assert_eq!(accepts(n), ok, "{field}: {n}");
            }
        }
        let props = &editor_schema()["properties"];
        check_range(&props["bash_timeout_s"], |seconds| {
            freehand_shell::BashArgs::parse(&json!({"command":"true", "timeout_s":seconds})).is_ok()
        });
        let config = |settings| Config::new(Path::new("/"), &settings, &Overrides::default(), true);
        let cfg = config(json!({"image_max_bytes":u64::MAX})).unwrap();
        assert_eq!(props["image_max_bytes"]["maximum"], cfg.image_limit());
        for key in ["threshold_tokens", "reserve_tokens", "keep_recent_tokens"] {
            check_range(&props["compaction"]["properties"][key], |n| {
                config(json!({"compaction":{(key):n}})).is_ok()
            });
        }
    }

    #[test]
    fn editor_reference_stays_in_global_settings_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = Home(dir.path().into());
        let original = json!({"$schema":"file:///not-installed/config.schema.json"});
        save(&home.0.join("config.json"), &original)?;
        home.update(|data| {
            data["theme"] = json!("dark");
            Ok(())
        })?;
        let settings = home.settings()?;
        assert_eq!(settings["$schema"], original["$schema"]);
        let cfg = Config::new(dir.path(), &settings, &Overrides::default(), true)?;
        assert!(json!(cfg).get("$schema").is_none());
        Ok(())
    }

    #[test]
    fn new_sessions_never_use_legacy_endpoints_or_keys() {
        let cfg = Config::new(Path::new("/"), &json!({"gateway":{"api_base":"http://example.org"},"api_key_env":"MY_KEY","auth":"api_key","api_base":"https://example.org","provider":"old"}),&Overrides::default(),false).unwrap();
        assert!(cfg.option("api_base").is_null() && cfg.option("auth").is_null());
        assert!(cfg.option("api_key_env").is_null() && cfg.option("provider").is_null());
    }

    #[test]
    fn invalid_conversation_switches_are_not_silently_enabled_at_startup() {
        for key in ["request_user_input", "progress_updates"] {
            let err = ConversationPreferences::read(&json!({(key):"false"}), None).unwrap_err();
            assert!(err.to_string().contains(key));
        }
    }

    #[test]
    fn malformed_retry_limits_do_not_silently_enable_defaults() {
        for (key, value) in [
            ("unbounded_connection_retries", json!("false")),
            ("request_max_retries", json!(-1)),
            ("retry_budget_s", json!(-1)),
            ("stream_write_timeout_ms", json!(0)),
            ("stream_first_event_timeout_ms", json!(0)),
            ("stream_idle_timeout_ms", json!(0)),
        ] {
            let err = Config::new(
                Path::new("/"),
                &json!({(key):value}),
                &Overrides::default(),
                false,
            )
            .unwrap_err();
            assert!(format!("{err:#}").contains(key), "{err:#}");
        }
    }

    #[test]
    fn incompatible_sessions_cannot_send_their_history() {
        let mut cfg =
            Config::new(Path::new("/"), &json!({}), &Overrides::default(), false).unwrap();
        cfg.api.extra.insert("provider".into(), json!("old"));
        assert!(cfg.validate().is_err());
    }
}
