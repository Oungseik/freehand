//! The controller serializes model requests and user answers. The terminal owns
//! only the displayed forms and drafts; even an open editor cannot delay a new ask.
use crate::{Event, Prompt, Run};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub title: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "questions with optional wait and append, or only request_id and wait=true"
)]
enum Request {
    New {
        questions: Vec<Question>,
        #[serde(default)]
        wait: bool,
        #[serde(default)]
        append: bool,
    },
    Existing {
        request_id: String,
        wait: bool,
    },
}

fn valid_line(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 500 && !s.chars().any(char::is_control)
}

impl Request {
    fn parse(args: Value) -> Result<Self> {
        // Serde also accepts positional arrays for structs. This tool only accepts objects.
        ensure!(args.is_object(), "Provide a question request object");
        if let Some(questions) = args["questions"].as_array() {
            ensure!(
                questions.iter().all(Value::is_object),
                "Each question must be an object"
            );
        }
        let request = serde_json::from_value(args)?;
        match &request {
            Self::Existing { request_id, wait } => ensure!(
                *wait && valid_line(request_id),
                "Provide only a pending request_id and wait=true"
            ),
            Self::New { questions, .. } => {
                ensure!(
                    (1..=3).contains(&questions.len()),
                    "Provide one to three questions"
                );
                for (i, q) in questions.iter().enumerate() {
                    ensure!(
                        q.options.len() <= 6,
                        "Provide at most six options per question"
                    );
                    ensure!(
                        valid_line(&q.title) && q.options.iter().all(|s| valid_line(s)),
                        "Use nonempty single lines of up to 500 characters"
                    );
                    ensure!(
                        !questions[..i]
                            .iter()
                            .any(|prev| prev.title.trim() == q.title.trim()),
                        "Use distinct question titles"
                    );
                }
            }
        }
        Ok(request)
    }
}

#[derive(Clone, Debug)]
pub struct Questions {
    pub id: String,
    pub questions: Arc<[Question]>,
    pub blocking: bool,
}

struct Group {
    form: Questions,
    reply: Option<oneshot::Sender<Value>>,
    prior: bool,
}

// Shared by the two branches of the controller's select. Never lock across an await.
#[derive(Default)]
pub struct Pending(Mutex<Vec<Group>>);

pub(crate) struct Prepared {
    existing: bool,
    form: Questions,
    answer: Option<oneshot::Receiver<Value>>,
}

impl Pending {
    pub(crate) fn prepare(&self, args: Value) -> Result<Prepared, String> {
        let request = Request::parse(args).map_err(|e| format!("request_user_input: {e}"))?;
        let existing = matches!(request, Request::Existing { .. });
        let mut groups = self.0.lock().unwrap();
        let group = match request {
            Request::Existing { request_id, .. } => {
                let Some(group) = groups.iter_mut().find(|g| g.form.id == request_id) else {
                    return Err(json!({"status":"not_pending", "request_id":request_id,
                        "message":"Check for a reply with this ID. Do not infer an answer."})
                    .to_string());
                };
                group
            }
            Request::New {
                questions,
                wait,
                append,
            } => {
                let overlaps =
                    |p: &Question| questions.iter().any(|q| q.title.trim() == p.title.trim());
                if !groups.is_empty()
                    && (!append || groups.iter().any(|g| g.form.questions.iter().any(overlaps)))
                {
                    let pending: Vec<_> = groups.iter().map(|g| json!({
                        "request_id": g.form.id,
                        "questions": g.form.questions.iter().map(|q| &q.title).collect::<Vec<_>>()
                    })).collect();
                    return Err(json!({"status":"already_pending", "pending":pending,
                        "message":"Nothing added. Wait with request_id and wait=true, or use append=true for distinct new questions."}).to_string());
                }
                let form = Questions {
                    id: uuid::Uuid::new_v4().simple().to_string()[..12].to_owned(),
                    questions: questions.into(),
                    blocking: wait,
                };
                groups.push(Group {
                    form,
                    reply: None,
                    prior: false,
                });
                groups.last_mut().unwrap()
            }
        };
        let answer = (existing || group.form.blocking).then(|| {
            let (tx, rx) = oneshot::channel();
            group.reply = Some(tx);
            rx
        });
        Ok(Prepared {
            existing,
            form: group.form.clone(),
            answer,
        })
    }

    pub fn finish_turn(&mut self, success: bool) {
        self.0.get_mut().unwrap().retain_mut(|g| {
            if !success && !g.prior {
                return false;
            }
            g.prior = true;
            g.reply = None;
            true
        });
    }

    pub fn respond(&self, id: &str, answers: Option<Vec<String>>) -> Option<Prompt> {
        let mut groups = self.0.lock().unwrap();
        let index = groups.iter().position(|g| g.form.id == id)?;
        let Group { form, reply, .. } = groups.remove(index);
        drop(groups);
        let mut result = json!({"request_id":form.id, "status":"skipped"});
        let mut text = format!("Reply to {}:", form.id);
        if let Some(answers) = answers
            .filter(|a| a.len() == form.questions.len() && a.iter().all(|s| !s.trim().is_empty()))
        {
            let mut pairs = Vec::new();
            for (question, answer) in form.questions.iter().zip(answers) {
                text.push_str(&format!("\n{}\n{answer}", question.title));
                pairs.push(json!({"question":question.title, "answer":answer}));
            }
            result["status"] = json!("answered");
            result["answers"] = Value::Array(pairs);
        } else {
            text.push_str("\nSkipped.");
        }
        if let Some(reply) = reply
            && reply.send(result).is_ok()
        {
            return None;
        }
        // If cancellation closed the receiver, keep the answer as unsent input.
        Some(Prompt {
            text,
            literal: true,
            ..Default::default()
        })
    }
}

impl Prepared {
    pub(crate) fn description(&self) -> String {
        self.form
            .questions
            .iter()
            .map(|q| q.title.as_str())
            .collect::<Vec<_>>()
            .join(" · ")
    }

    pub(crate) fn waiting(&self) -> bool {
        self.answer.is_some()
    }

    pub(crate) async fn ask(self, run: &Run<'_>) -> String {
        let Some(rx) = self.answer else {
            let result = json!({"request_id":self.form.id,"status":"pending"});
            (run.emit)(Event::Ask { request: self.form });
            return result.to_string();
        };
        (run.emit)(if self.existing {
            Event::WaitForInput { id: self.form.id }
        } else {
            Event::Ask { request: self.form }
        });
        tokio::select! {
            biased;
            answer = rx => match answer {
                Ok(answer) => answer.to_string(),
                Err(_) => "request_user_input: terminal unavailable".into(),
            },
            _ = run.cancel.cancelled() => "[harness] cancelled by the user".into(),
        }
    }
}

pub fn receipt(description: &str, result: &str) -> String {
    let Ok(data) = serde_json::from_str::<Value>(result) else {
        return result.to_string();
    };
    match data["status"].as_str() {
        Some("pending") => format!("Asked · {description}"),
        Some("already_pending") => "Questions already pending".into(),
        Some("not_pending") => "Question no longer pending".into(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_questions_and_waits_are_mutually_exclusive() {
        let questions = json!([{"title":"Where?"}]);
        for invalid in [
            json!({}),
            json!({"request_id":"id"}),
            json!({"request_id":"id", "wait":false}),
            json!({"request_id":"id", "wait":true, "append":false}),
            json!({"request_id":"id", "wait":true, "questions":questions}),
            json!({"request_id":null, "questions":questions}),
            json!({"request_id":" ", "wait":true}),
            json!({"request_id":"id\n", "wait":true}),
            json!({"questions":questions, "append":"true"}),
            json!({"questions":questions, "wait":1}),
            json!({"questions":[]}),
            json!({"questions":[["Where?"]]}),
            json!(["id", true]),
            json!({"questions":[{"title":"Q"},{"title":" Q "}]}),
            json!({"questions":[{"title":"Q","options":["\n"]}]}),
            json!({"questions":[{"title":"Q","extra":true}]}),
        ] {
            assert!(Request::parse(invalid.clone()).is_err(), "{invalid}");
        }
        assert!(Request::parse(json!({"questions":questions})).is_ok());
        assert!(Request::parse(json!({"request_id":"id", "wait":true})).is_ok());
    }
}
