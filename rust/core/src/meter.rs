use crate::{Config, now};
use freehand_openai::Usage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Meter {
    pub turn: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
    pub bash_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub last_context_tokens: u64,
    // Display only. Never charge an estimate or use it as a usage checkpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) estimated_context_tokens: Option<u64>,
    pub t0: f64,
    pub status: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) rewind: Vec<crate::session::rewind::Point>,
    pub transcript_sha: String,
    pub transcript_edits: u64,
    pub transcript_edit_pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pending_compaction: Option<crate::session::PendingCompaction>,
    pub finish_summary: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) retryable: bool,
    #[serde(flatten)]
    pub(crate) extra: serde_json::Map<String, Value>,
    pub session_id: String,
}

impl Default for Meter {
    fn default() -> Self {
        Self {
            session_id: uuid::Uuid::new_v4().simple().to_string(),
            turn: 0,
            model_calls: 0,
            tool_calls: 0,
            bash_calls: 0,
            input_tokens: 0,
            cached_tokens: 0,
            output_tokens: 0,
            last_context_tokens: 0,
            estimated_context_tokens: None,
            t0: now(),
            status: "idle".into(),
            rewind: Vec::new(),
            transcript_sha: String::new(),
            transcript_edits: 0,
            transcript_edit_pending: false,
            pending_compaction: None,
            finish_summary: None,
            retryable: false,
            extra: serde_json::Map::new(),
        }
    }
}

pub(crate) fn grouped(n: u64) -> String {
    let mut s = n.to_string();
    for i in (1..s.len()).rev().skip(2).step_by(3) {
        s.insert(i, ',');
    }
    s
}

impl Meter {
    pub(crate) fn retry_key(&self) -> Option<(String, u64, String)> {
        (self.status == "error" && self.retryable).then(|| {
            (
                self.session_id.clone(),
                self.turn,
                self.transcript_sha.clone(),
            )
        })
    }

    pub fn account(&mut self, usage: Usage) {
        self.input_tokens += usage.input_tokens;
        self.cached_tokens += usage.cached_tokens;
        self.output_tokens += usage.output_tokens;
        self.model_calls += 1;
        self.last_context_tokens = usage.input_tokens;
    }

    pub fn usage(&self) -> Value {
        json!({
            "model_calls": self.model_calls,
            "tool_calls": self.tool_calls,
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "cached_tokens": self.cached_tokens
        })
    }

    fn context(&self, window: Option<u64>) -> String {
        let (prefix, tokens) = match self.estimated_context_tokens {
            Some(n) => ("~", n),
            None => ("", self.last_context_tokens),
        };
        match window.filter(|n| *n > 0) {
            Some(n) => format!("{prefix}{:.0}%", tokens as f64 * 100. / n as f64),
            None => format!("{prefix}{}", grouped(tokens)),
        }
    }

    pub fn display(&self, cfg: &Config) -> String {
        let context = self.context(cfg.context_window);
        format!(
            "{context} context  ·  {} in  {} out  ·  ChatGPT plan",
            grouped(self.input_tokens),
            grouped(self.output_tokens)
        )
    }
    pub fn line(&self, cfg: &Config) -> String {
        let window = cfg
            .context_window
            .map(|n| format!(" / {}", grouped(n)))
            .unwrap_or_default();
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {} | ChatGPT plan | {:.1} min elapsed",
            self.turn,
            self.context(None),
            grouped(self.input_tokens),
            grouped(self.cached_tokens),
            grouped(self.output_tokens),
            (now() - self.t0) / 60.
        )
    }
}
#[test]
fn grouping() {
    assert_eq!(grouped(1000), "1,000");
    assert_eq!(grouped(1234567), "1,234,567");
    assert_eq!(grouped(999), "999");
}
