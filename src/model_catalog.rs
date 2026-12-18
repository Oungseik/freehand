//! Account-specific model discovery. A display name is never sent as a model ID.
use anyhow::{Context, Result, ensure};
use freehand_core::{Config, Home, auth};
use freehand_providers::Provider;
use serde_json::Value;
use std::time::Duration;

pub struct Model {
    pub id: String,
    pub label: String,
}

fn parse(data: &Value, plan: bool) -> Result<Vec<Model>> {
    let rows = if plan {
        data["models"].as_array()
    } else {
        data["data"]
            .as_array()
            .or_else(|| data["models"].as_array())
    }
    .context("Unrecognized model catalog")?;
    let mut choices = vec![];
    for row in rows {
        let id = if plan {
            if row["visibility"] != "list" {
                continue;
            }
            row["slug"].as_str()
        } else {
            row["id"].as_str().or_else(|| row["slug"].as_str())
        };
        if let Some(id) = id.filter(|s| {
            !s.is_empty() && !s.contains(char::is_whitespace) && !s.contains(char::is_control)
        }) {
            choices.push(Model {
                id: id.into(),
                label: row["display_name"]
                    .as_str()
                    .unwrap_or(id)
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect(),
            });
        }
    }
    ensure!(
        !plan || !choices.is_empty(),
        "No models are available for this ChatGPT account. Check plan access and workspace permissions."
    );
    Ok(choices)
}

pub async fn fetch(home: &Home, cfg: &Config) -> Result<Vec<Model>> {
    if let Some(reason) = auth::problem(home, cfg)? {
        anyhow::bail!(reason);
    }
    let mut refresh = false;
    loop {
        let auth::Connection { api, key } = auth::connect(home, cfg, refresh).await?;
        let anthropic = api.provider == Provider::Anthropic;
        let base = api.api_base.trim_end_matches('/');
        let prefix = if anthropic && !base.ends_with("/v1") {
            "/v1"
        } else {
            ""
        };
        let url = reqwest::Url::parse(&format!("{base}{prefix}/models"))?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12));
        if matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")) {
            builder = builder.no_proxy();
        }
        let mut req = builder.build()?.get(url);
        if let Some(key) = key {
            req = if anthropic {
                req.header("x-api-key", key)
            } else {
                req.bearer_auth(key)
            };
        }
        if anthropic {
            req = req.header("anthropic-version", "2023-06-01");
        }
        let response = req.send().await?;
        if api.is_chatgpt() && response.status() == reqwest::StatusCode::UNAUTHORIZED && !refresh {
            refresh = true;
            continue;
        }
        return parse(
            &response.error_for_status()?.json().await?,
            api.is_chatgpt(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plan_uses_listed_slugs_in_account_order() {
        let catalog = json!({"data":[{"id":"api-only"}],"models":[
            {"visibility":"hide","slug":"hidden"},
            {"slug":"no-visibility"},
            {"visibility":"list","id":"wrong","slug":"z","display_name":"First"},
            {"visibility":"list","slug":"a"},
        ]});
        let models = parse(&catalog, true).unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["z", "a"]
        );
        assert_eq!(models[0].label, "First");
        assert_eq!(parse(&catalog, false).unwrap()[0].id, "api-only");
        assert!(parse(&json!({"models":[]}), true).is_err());
    }
}
