//! Account-specific model discovery. A display name is never sent as a model ID.
use anyhow::{Context, Result, ensure};
use freehand_core::{Home, auth};
use serde_json::Value;
use std::time::Duration;

pub struct Model {
    pub id: String,
    pub label: String,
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
        let id = row["slug"].as_str();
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
        !choices.is_empty(),
        "No models are available for this ChatGPT account. Check plan access and workspace permissions."
    );
    Ok(choices)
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
    fn plan_uses_listed_slugs_in_account_order() {
        let catalog = json!({"data":[{"id":"api-only"}],"models":[
            {"visibility":"hide","slug":"hidden"},
            {"slug":"no-visibility"},
            {"visibility":"list","id":"wrong","slug":"z","display_name":"First"},
            {"visibility":"list","slug":"a"},
        ]});
        let models = parse(&catalog).unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["z", "a"]
        );
        assert_eq!(models[0].label, "First");
        assert!(parse(&json!({"models":[]})).is_err());
    }
}
