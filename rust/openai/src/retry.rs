use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{Error, Progress};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct RetryPolicy {
    pub request_max_retries: u64,
    pub stream_max_retries: u64,
    pub stream_write_timeout_ms: u64,
    pub stream_first_event_timeout_ms: u64,
    pub stream_idle_timeout_ms: u64,
    pub unbounded_connection_retries: bool,
    pub retry_budget_s: Option<f64>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            request_max_retries: 4,
            stream_max_retries: 5,
            stream_write_timeout_ms: 30_000,
            stream_first_event_timeout_ms: 45_000,
            stream_idle_timeout_ms: 300_000,
            unbounded_connection_retries: true,
            retry_budget_s: None,
        }
    }
}

impl RetryPolicy {
    pub fn validate(&self) -> anyhow::Result<()> {
        for (key, ms) in [
            ("stream_write_timeout_ms", self.stream_write_timeout_ms),
            (
                "stream_first_event_timeout_ms",
                self.stream_first_event_timeout_ms,
            ),
            ("stream_idle_timeout_ms", self.stream_idle_timeout_ms),
        ] {
            anyhow::ensure!(ms > 0, "{key} must be positive");
        }
        if let Some(s) = self.retry_budget_s {
            anyhow::ensure!(
                Duration::try_from_secs_f64(s).is_ok(),
                "Invalid retry_budget_s"
            );
        }
        Ok(())
    }

    pub fn retries(self) -> Retries {
        Retries {
            requests: self.request_max_retries.min(100),
            interruptions: self.stream_max_retries.min(100),
            unbounded: self.unbounded_connection_retries,
            budget: self
                .retry_budget_s
                .map(|s| Duration::try_from_secs_f64(s).unwrap_or_default()),
            backoff: Duration::from_millis(200),
            attempt: 0,
            reconnecting: false,
        }
    }
}

/// Per-operation state. Only a failure to establish a connection can wait indefinitely.
pub struct Retries {
    requests: u64,
    interruptions: u64,
    unbounded: bool,
    budget: Option<Duration>,
    backoff: Duration,
    attempt: u64,
    reconnecting: bool,
}

impl Retries {
    pub(crate) fn connected(&mut self, progress: impl FnOnce(Progress<'_>)) {
        if self.reconnecting {
            self.reconnecting = false;
            progress(Progress::Reconnected);
        }
    }

    pub async fn wait(&mut self, error: &Error, progress: impl FnOnce(Progress<'_>)) -> bool {
        let (wait, reason) = match error {
            Error::Interrupted(reason) if self.interruptions > 0 => {
                self.interruptions -= 1;
                (self.backoff, *reason)
            }
            Error::Connection(reason) if self.requests > 0 => {
                self.requests -= 1;
                (self.backoff, *reason)
            }
            Error::Connection(reason) if self.unbounded => {
                self.backoff = self.backoff.max(Duration::from_secs(5));
                (self.backoff, *reason)
            }
            Error::Http {
                status: 429 | 500..=599,
                retry_after,
                ..
            } if self.requests > 0 => {
                self.requests -= 1;
                (
                    retry_after.unwrap_or(self.backoff),
                    "OpenAI temporarily unavailable",
                )
            }
            _ => return false,
        };
        if let Some(remaining) = &mut self.budget {
            let Some(left) = remaining.checked_sub(wait) else {
                return false;
            };
            *remaining = left;
        }
        self.attempt += 1;
        self.reconnecting = true;
        progress(Progress::Reconnect {
            attempt: self.attempt,
            wait,
            reason,
        });
        tokio::time::sleep(wait).await;
        self.backoff = (self.backoff * 2).min(Duration::from_secs(60));
        true
    }
}
