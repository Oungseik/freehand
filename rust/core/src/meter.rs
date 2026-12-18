use crate::{Config, now};
use freehand_providers::Usage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::LazyLock;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Meter {
    pub turn: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
    pub bash_calls: u64,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub last_context_tokens: u64,
    pub cost_usd: f64,
    pub cost_known: bool,
    pub t0: f64,
    pub status: String,
    pub transcript_sha: String,
    pub transcript_edits: u64,
    pub transcript_edit_pending: bool,
    pub finish_summary: Option<String>,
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
            cache_write_tokens: 0,
            output_tokens: 0,
            last_context_tokens: 0,
            cost_usd: 0.,
            cost_known: true,
            t0: now(),
            status: "idle".into(),
            transcript_sha: String::new(),
            transcript_edits: 0,
            transcript_edit_pending: false,
            finish_summary: None,
            extra: serde_json::Map::new(),
        }
    }
}

static PRICES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../data/prices.json")).expect("embedded prices")
});

pub(crate) fn grouped(n: u64) -> String {
    let mut s = n.to_string();
    for i in (1..s.len()).rev().skip(2).step_by(3) {
        s.insert(i, ',');
    }
    s
}

impl Meter {
    pub fn account(&mut self, cfg: &Config, usage: Usage) {
        let Usage {
            input_tokens: i,
            cached_tokens: c,
            cache_write_tokens: w,
            output_tokens: o,
            cost_usd,
        } = usage;
        self.input_tokens += i;
        self.cached_tokens += c;
        self.output_tokens += o;
        self.cache_write_tokens += w;
        self.model_calls += 1;
        self.last_context_tokens = i;
        let mut rates = cfg.option("pricing_per_token");
        if !rates.is_object() {
            rates = &PRICES[cfg.api.model.rsplit('/').next().unwrap_or("")];
        }
        if rates["long"].is_object() && i > rates["long_above"].as_u64().unwrap_or(272000) {
            rates = &rates["long"];
        }
        let cost = if let Some(plain) = rates["input"].as_f64() {
            Some(
                i.saturating_sub(c).saturating_sub(w) as f64 * plain
                    + c as f64 * rates["cached_input"].as_f64().unwrap_or(0.)
                    + w as f64 * rates["cache_write"].as_f64().unwrap_or(plain)
                    + o as f64 * rates["output"].as_f64().unwrap_or(0.),
            )
        } else {
            cost_usd
        };
        if let Some(cost) = cost {
            self.cost_usd = ((self.cost_usd + cost) * 1e6).round_ties_even() / 1e6;
        } else {
            self.cost_known = false;
        }
    }
    pub fn usage(&self) -> Value {
        json!({"model_calls":self.model_calls,"tool_calls":self.tool_calls,"input_tokens":self.input_tokens,"output_tokens":self.output_tokens,"cached_tokens":self.cached_tokens,"cache_write_tokens":self.cache_write_tokens,"cost_usd":self.cost_usd})
    }
    pub fn display(&self, cfg: &Config) -> String {
        let cost = if cfg.api.is_chatgpt() {
            "  ·  ChatGPT plan".into()
        } else if self.cost_known {
            format!("  ·  ${:.2}", self.cost_usd)
        } else {
            String::new()
        };
        let context = match cfg.context_window.filter(|n| *n > 0) {
            Some(n) => format!(
                "{:.0}% context",
                self.last_context_tokens as f64 * 100. / n as f64
            ),
            None => format!("{} context", grouped(self.last_context_tokens)),
        };
        format!(
            "{context}  ·  {} in  {} out{cost}",
            grouped(self.input_tokens),
            grouped(self.output_tokens)
        )
    }
    pub fn line(&self, cfg: &Config) -> String {
        let cost = if cfg.api.is_chatgpt() {
            " | ChatGPT plan".into()
        } else if self.cost_known {
            format!(" | ${:.2}", self.cost_usd)
        } else {
            String::new()
        };
        let window = cfg
            .context_window
            .map(|n| format!(" / {}", grouped(n)))
            .unwrap_or_default();
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost} | {:.1} min elapsed",
            self.turn,
            grouped(self.last_context_tokens),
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
