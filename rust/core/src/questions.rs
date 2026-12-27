//! Blocking requests have exactly one tool result. A later answer to a
//! non-blocking request is a separate user message, never another tool result.
use crate::{Event, Run};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub title: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    wait: bool,
    questions: Vec<Question>,
}

#[derive(Debug)]
pub struct Questions {
    id: String,
    pub questions: Vec<Question>,
    reply: Option<oneshot::Sender<Value>>,
}

impl Questions {
    pub fn blocking(&self) -> bool {
        self.reply.is_some()
    }

    pub fn respond(self, answers: Option<Vec<String>>) -> Option<String> {
        let mut result = json!({"request_id":self.id, "status":"skipped"});
        let mut text = format!("Reply to {}:", self.id);
        if let Some(answers) = answers
            .filter(|a| a.len() == self.questions.len() && a.iter().all(|s| !s.trim().is_empty()))
        {
            let mut pairs = Vec::new();
            for (question, answer) in self.questions.iter().zip(answers) {
                text.push_str(&format!("\n{}\n{answer}", question.title));
                pairs.push(json!({"question":question.title, "answer":answer}));
            }
            result["status"] = json!("answered");
            result["answers"] = Value::Array(pairs);
        } else {
            text.push_str("\nSkipped.");
        }
        if let Some(reply) = self.reply {
            let _ = reply.send(result);
            None
        } else {
            Some(text)
        }
    }
}

pub(crate) async fn ask(run: &Run<'_>, args: Value) -> Result<String> {
    let Request { wait, questions } = serde_json::from_value(args)?;
    ensure!(
        (1..=3).contains(&questions.len()),
        "Provide one to three questions"
    );
    for q in &questions {
        ensure!(
            q.options.len() <= 6,
            "Provide at most six options per question"
        );
        for s in std::iter::once(&q.title).chain(&q.options) {
            ensure!(
                !s.trim().is_empty()
                    && s.chars().count() <= 500
                    && !s.chars().any(char::is_control),
                "Use nonempty single lines of up to 500 characters"
            );
        }
    }
    let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_owned();
    let (tx, rx) = oneshot::channel();
    (run.emit)(Event::Ask {
        request: Questions {
            id: id.clone(),
            questions,
            reply: wait.then_some(tx),
        },
    });
    if !wait {
        return Ok(json!({"request_id":id,"status":"pending"}).to_string());
    }
    tokio::select! {
        _ = run.cancel.cancelled() => Ok("[harness] cancelled by the user".into()),
        answer = rx => Ok(answer?.to_string()),
    }
}

pub fn receipt(description: &str, result: &str) -> String {
    let Ok(data) = serde_json::from_str::<Value>(result) else {
        return result.to_string();
    };
    match data["status"].as_str() {
        Some("pending") => format!("Asked · {description}"),
        Some("skipped") => format!("Skipped · {description}"),
        _ => data["answers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|pair| {
                format!(
                    "{} → {}",
                    pair["question"].as_str().unwrap_or_default(),
                    pair["answer"].as_str().unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}
