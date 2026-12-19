//! Account-specific model discovery. A display name is never sent as a model ID.
use anyhow::{Context, Result, ensure};
use freehand_core::{Home, auth, config::SUPPORTED_MODELS};
use serde_json::Value;
use std::time::Duration;

pub struct Model {
    pub id: String,
    pub label: String,
    pub supports_fast: bool,
    context_window: Option<u64>,
}

fn parse(data: &Value) -> Result<Vec<Model>> {
    let rows = data["models"]
        .as_array()
        .context("Unrecognized ChatGPT model catalog")?;
    let mut choices = vec![];
    for row in rows {
        if row["visibility"] != "list" {
            continue;
        }
        if let Some(id) = row["slug"]
            .as_str()
            .filter(|id| SUPPORTED_MODELS.contains(id))
        {
            choices.push(Model {
                id: id.into(),
                context_window: row["context_window"].as_u64().filter(|n| *n > 0),
                supports_fast: row["service_tiers"].as_array().is_some_and(|tiers| {
                    tiers
                        .iter()
                        .any(|tier| matches!(tier["id"].as_str(), Some("priority" | "fast")))
                }),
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
        !choices.is_empty(),
        "No supported model is available for this ChatGPT account. Check access to {}.",
        SUPPORTED_MODELS.join(", ")
    );
    Ok(choices)
}

// Only sync and login update the cache. Keep it separate from user overrides
// and replace it rather than carrying a limit over to another account.
pub fn sync<'a>(settings: &mut Value, models: &'a [Model]) -> Option<&'a Model> {
    settings["catalog_context_windows"] = models
        .iter()
        .filter_map(|m| m.context_window.map(|n| (m.id.clone(), Value::from(n))))
        .collect::<serde_json::Map<_, _>>()
        .into();
    let selected = models
        .iter()
        .find(|m| settings["model"] == m.id)
        .or_else(|| models.first())?;
    settings["model"] = Value::String(selected.id.clone());
    Some(selected)
}

pub async fn fetch(home: &Home) -> Result<Vec<Model>> {
    let mut refresh = false;
    loop {
        let access = auth::access(home, refresh).await?;
        let url = reqwest::Url::parse(&access.catalog_url())?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(12));
        if matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")) {
            builder = builder.no_proxy();
        }
        let response = builder
            .build()?
            .get(url)
            .bearer_auth(access.bearer())
            .send()
            .await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED && !refresh {
            refresh = true;
            continue;
        }
        return parse(&response.error_for_status()?.json().await?);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unlisted_astra_does_not_fall_back_to_another_model() {
        let catalog = json!({"models":[
            {"visibility":"hide","slug":"gpt-6.3-astra"},
            {"visibility":"list","slug":"other-model"},
        ]});
        assert!(parse(&catalog).is_err());
        assert!(parse(&json!({"models":[]})).is_err());
    }
}
