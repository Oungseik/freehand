use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Error, Reply};

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Event {
    #[serde(rename = "response.output_item.done")]
    Item { output_index: u64, item: Value },
    #[serde(rename = "response.output_text.delta")]
    Text { delta: String },
    #[serde(rename = "response.completed")]
    Completed { response: Value },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: Value },
    #[serde(rename = "response.failed")]
    Failed { response: Value },
    #[serde(rename = "error")]
    Error {
        #[serde(flatten)]
        detail: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Default)]
pub(crate) struct Stream {
    items: BTreeMap<u64, Value>,
}

impl Stream {
    /// Never expose tools from a broken response or an uncommitted delta.
    pub(crate) fn push(
        &mut self,
        raw: &[u8],
        on_delta: &mut impl FnMut(&str),
    ) -> Result<Option<(Option<String>, Reply)>, Error> {
        let event = serde_json::from_slice(raw)
            .map_err(|_| Error::Interrupted("invalid Responses WebSocket event"))?;
        let (mut response, status) = match event {
            Event::Item { output_index, item } => {
                self.items.insert(output_index, item);
                return Ok(None);
            }
            Event::Text { delta } => {
                if !delta.is_empty() {
                    on_delta(&delta);
                }
                return Ok(None);
            }
            Event::Error { detail } => return Err(Error::reported(&detail, None)),
            Event::Failed { response } => return Err(Error::reported(&response, None)),
            Event::Completed { response } => (response, "completed"),
            Event::Incomplete { response } => (response, "incomplete"),
            Event::Other => return Ok(None),
        };
        if !response.is_object() {
            return Err(Error::Interrupted("missing final response"));
        }
        if !response["error"].is_null() {
            return Err(Error::reported(&response, None));
        }
        if response["status"].is_null() || status == "incomplete" {
            response["status"] = json!(status);
        }
        if response["output"].as_array().is_none_or(Vec::is_empty) && !self.items.is_empty() {
            response["output"] =
                Value::Array(std::mem::take(&mut self.items).into_values().collect());
        }
        let id = response["id"].as_str().map(str::to_owned);
        Ok(Some((id, Reply::decode(response)?)))
    }
}
