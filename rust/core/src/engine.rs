//! A single model-driven loop. A completed reply without tool calls ends a submission.
use crate::{Record, Session, auth, compaction, context, hooks, images, trace::Trace, write};
use anyhow::{Result, ensure};
use freehand_providers::{Attempt, Call, Client, Request};
use freehand_shell::{BashArgs, Shell};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    CompactionStart {
        reason: &'static str,
    },
    CompactionFailed {
        error: String,
    },
    Compaction {
        old_items: usize,
        new_items: usize,
        archive: PathBuf,
    },
    ModelCall {
        turn: u64,
    },
    Text {
        delta: String,
    },
    Assistant {
        text: String,
    },
    ToolStart {
        name: String,
        args: Value,
        #[serde(skip)]
        output: Option<PathBuf>,
    },
    ToolEnd {
        name: String,
        result: String,
    },
    ContextEdit {
        before: usize,
        after: usize,
        tail: usize,
    },
    Retry {
        reason: String,
    },
    Meter {
        display: String,
    },
    Delivered {
        text: String,
    },
    Notice {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Done,
    Replied,
    Interrupted,
    StoppedMaxTurns,
    StoppedMaxCost,
    ContextFull,
    Error,
}

impl Status {
    pub fn name(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Replied => "replied",
            Self::Interrupted => "interrupted",
            Self::StoppedMaxTurns => "stopped_max_turns",
            Self::StoppedMaxCost => "stopped_max_cost",
            Self::ContextFull => "context_full",
            Self::Error => "error",
        }
    }
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Done | Self::Replied | Self::StoppedMaxCost | Self::StoppedMaxTurns => 0,
            Self::Interrupted => 130,
            _ => 1,
        }
    }
}

pub struct Run<'a> {
    pub client: &'a Client,
    pub cancel: &'a CancellationToken,
    pub incoming: Option<&'a mut UnboundedReceiver<String>>,
    pub emit: &'a (dyn Fn(Event) + Send + Sync),
    pub resumed: bool,
}

fn stopped() -> (Status, String) {
    (Status::Interrupted, "interrupted by the user".into())
}

impl Session {
    fn note(&mut self, text: &str) {
        self.items.push(self.config.api.provider.note(text));
    }

    fn merge_edit(&mut self, tail: Vec<Value>, run: &Run<'_>, trace: &mut Trace) -> Result<()> {
        let mut notice = None;
        match self.read_edit() {
            Ok(Some(old)) => {
                let (before, after) = (old.len(), self.items.len());
                trace.edit(
                    self.meter.turn,
                    if tail.is_empty() {
                        "between turns"
                    } else {
                        "mid-turn"
                    },
                    &old,
                    &self.items,
                )?;
                let n = tail.len();
                (run.emit)(Event::ContextEdit {
                    before,
                    after,
                    tail: n,
                });
                let kept = if n == 0 {
                    String::new()
                } else {
                    format!("; the {n} items of the current turn were appended after them")
                };
                notice = Some(format!(
                    "[harness] loaded your edited transcript.json ({before} -> {after} items{kept})."
                ));
            }
            Err(e) => {
                notice = Some(format!(
                    "[harness] transcript.json was edited but could not be loaded ({e}); the previous transcript is used."
                ));
            }
            Ok(None) => {}
        }
        self.items.extend(tail);
        if let Some(text) = notice {
            self.note(&text);
        }
        let mut items = std::mem::take(&mut self.items);
        images::convert(self, &mut items, false);
        self.items = items;
        Ok(())
    }

    pub(crate) fn prompt(&self) -> Result<String> {
        let mut prompt = fs::read_to_string(self.path.join("prompt.md"))?
            .replace(
                "{transcript_path}",
                &self.path.join("transcript.json").to_string_lossy(),
            )
            .replace("{image_part}", self.config.api.provider.image_part());
        if self.config.progress_updates {
            prompt.push_str(include_str!("../data/progress.md"));
        }
        Ok(prompt)
    }

    fn add_message(&mut self, text: &str) -> Result<()> {
        let first = self.history.is_empty() && self.meter.model_calls == 0;
        let project = self.project()?;
        let trusted = self.config.project_instructions;
        let expanded = project
            .expand(trusted, text)
            .unwrap_or_else(|| text.to_owned());
        let message = if first {
            let message = project.context(trusted)? + &expanded;
            self.rename(text)?;
            write(
                &self.path.join("task.md"),
                format!("{message}\n").as_bytes(),
            )?;
            message
        } else {
            expanded
        };
        self.items.push(self.config.api.provider.user(&message));
        self.record(Record::User { text: text.into() })
    }

    pub async fn submit(&mut self, text: &str, mut run: Run<'_>) -> Result<(Status, String)> {
        let _lock = self.lock()?;
        self.config.validate()?;
        if !self.config.api.is_chatgpt() {
            auth::pin_plan(&self.home, &mut self.config)?;
            if self.config.api.is_chatgpt() {
                crate::save(&self.path.join("config.json"), &self.config)?;
            }
        }
        if let Some(error) = auth::problem(&self.home, &self.config)? {
            anyhow::bail!(error);
        }
        ensure!(!text.trim().is_empty(), "Empty message");
        self.reload()?;
        let mut trace = Trace::open(&self.home, &self.id)?;
        self.merge_edit(vec![], &run, &mut trace)?;
        self.add_message(text)?;
        self.meter.status = "running".into();
        self.save()?;
        let _ = hooks::invoke(self, "on_session_start", json!({})).await;
        let snapshots = self.snapshots();
        let checkpoint = if run.incoming.is_some() {
            let store = snapshots.clone();
            match tokio::task::spawn_blocking(move || store.checkpoint()).await? {
                Ok(cp) => Some(cp),
                Err(e) => {
                    (run.emit)(Event::Notice {
                        text: format!("Undo unavailable: {e}"),
                    });
                    None
                }
            }
        } else {
            None
        };
        let result = self.run_loop(&mut run, &mut trace).await;
        if let Some(cp) = checkpoint
            && let Err(e) = tokio::task::spawn_blocking(move || snapshots.finish(cp)).await?
        {
            (run.emit)(Event::Notice {
                text: format!("Could not finish undo snapshot: {e}"),
            });
        }
        let (status, summary) = result.unwrap_or_else(|e| (Status::Error, format!("{e:#}")));
        self.meter.status = if status == Status::Replied {
            "idle"
        } else {
            status.name()
        }
        .into();
        self.meter.finish_summary = (status != Status::Replied).then(|| summary.clone());
        self.save_meta()?;
        let _ = hooks::invoke(
            self,
            "post_turn",
            json!({"status":status,"summary":summary}),
        )
        .await;
        Ok((status, summary))
    }

    async fn run_loop(&mut self, run: &mut Run<'_>, trace: &mut Trace) -> Result<(Status, String)> {
        let tools = context::tools();
        let start = self.meter.turn;
        let mut empty = 0;
        let mut silence = 0;
        let mut reminders = 0;
        let mut last_update = Instant::now();
        let mut refresh = false;
        let mut compacted = false;
        loop {
            if run.cancel.is_cancelled() {
                return Ok(stopped());
            }
            if let Some(max) = self
                .config
                .max_turns
                .filter(|cap| *cap > 0 && self.meter.turn - start >= *cap)
            {
                return Ok((Status::StoppedMaxTurns, format!("max_turns={max} reached")));
            }
            if let Some(max) = self
                .config
                .max_cost_usd
                .filter(|cap| *cap > 0. && self.meter.cost_usd >= *cap)
            {
                return Ok((
                    Status::StoppedMaxCost,
                    format!("max_cost_usd={max} reached"),
                ));
            }
            self.merge_edit(vec![], run, trace)?;
            if let Some(incoming) = &mut run.incoming {
                while let Ok(text) = incoming.try_recv() {
                    self.add_message(&text)?;
                    (run.emit)(Event::Delivered { text });
                }
            }
            if self.config.progress_updates
                && silence > 0
                && reminders < 3
                && (silence >= 5 || last_update.elapsed().as_secs() >= 60)
            {
                self.note(include_str!("../data/reminder.md"));
                reminders += 1;
                silence = 0;
                last_update = Instant::now();
            }
            self.meter.turn += 1;
            self.save()?;
            (run.emit)(Event::ModelCall {
                turn: self.meter.turn,
            });
            let auth::Connection { api, key } = tokio::select! {
                _=run.cancel.cancelled()=>return Ok(stopped()),
                auth=auth::connect(&self.home,&self.config,refresh)=>auth?,
            };
            if !compacted && !refresh {
                compacted = self
                    .compact(false, &api, key.as_deref(), run, trace)
                    .await?;
            }
            if run.cancel.is_cancelled() {
                return Ok(stopped());
            }
            if let Some(max) = self
                .config
                .max_cost_usd
                .filter(|c| *c > 0. && self.meter.cost_usd >= *c)
            {
                return Ok((
                    Status::StoppedMaxCost,
                    format!("max_cost_usd={max} reached"),
                ));
            }
            let prompt = self.prompt()?;
            let mut outgoing = self.items.clone();
            images::convert(self, &mut outgoing, true);
            let request = Request {
                api: &api,
                key: key.as_deref(),
                session_id: &self.meter.session_id,
                prompt: &prompt,
                items: &outgoing,
                tools: &tools,
            };
            let mut partial = String::new();
            let response = tokio::select! {
                _=run.cancel.cancelled()=>None,
                reply=run.client.observe(request,|delta|{
                    partial.push_str(delta);
                    (run.emit)(Event::Text{delta:delta.to_owned()});
                },recorder(trace,self.meter.turn))=>Some(reply),
            };
            let reply = match response {
                None => {
                    if !partial.is_empty() {
                        let message = match api.provider {
                            freehand_providers::Provider::Responses => {
                                json!({"role":"assistant","type":"message","content":[{"type":"output_text","text":partial}]})
                            }
                            _ => json!({"role":"assistant","content":partial}),
                        };
                        self.items.push(message);
                        self.record(Record::Assistant {
                            text: partial.clone(),
                        })?;
                        (run.emit)(Event::Assistant { text: partial });
                    }
                    self.note("[harness] interrupted by the user");
                    self.save()?;
                    return Ok(stopped());
                }
                Some(Err(e)) if e.status() == Some(401) && api.is_chatgpt() && !refresh => {
                    self.meter.turn -= 1;
                    refresh = true;
                    continue;
                }
                Some(Err(e)) if compaction::overflow(&e) => {
                    if !compacted && self.compact(true, &api, key.as_deref(), run, trace).await? {
                        compacted = true;
                        continue;
                    }
                    if run.cancel.is_cancelled() {
                        return Ok(stopped());
                    }
                    return Ok((
                        Status::ContextFull,
                        format!("the context no longer fits the model’s window ({e})"),
                    ));
                }
                Some(Err(e)) if self.meter.transcript_edit_pending && rejected_edit(&e) => {
                    self.restore()?;
                    let reason = format!(
                        "[harness] the API rejected your edited transcript ({e}); the last accepted transcript was restored."
                    );
                    self.note(&reason);
                    (run.emit)(Event::Retry { reason });
                    self.save()?;
                    continue;
                }
                Some(reply) => reply?,
            };
            refresh = false;
            compacted = false;
            self.meter.transcript_edit_pending = false;
            self.meter.account(&self.config, reply.usage);
            compaction::checkpoint(self, &prompt);
            (run.emit)(Event::Meter {
                display: self.meter.display(&self.config),
            });
            if reply.calls.is_empty() && reply.text.trim().is_empty() && !reply.incomplete {
                empty += 1;
                self.save()?;
                ensure!(
                    empty < 3,
                    "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received"
                );
                (run.emit)(Event::Retry {
                    reason: "the model sent an empty reply".into(),
                });
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            empty = 0;
            if !reply.text.trim().is_empty() {
                silence = 0;
                reminders = 0;
                last_update = Instant::now();
                self.record(Record::Assistant {
                    text: reply.text.clone(),
                })?;
                (run.emit)(Event::Assistant {
                    text: reply.text.clone(),
                });
            } else {
                silence += 1;
            }
            let mut tail = reply.items;
            for (i, call) in reply.calls.iter().enumerate() {
                let result = if run.cancel.is_cancelled() {
                    "[harness] cancelled by the user".into()
                } else {
                    self.tool(call, i + 1, run).await?
                };
                tail.push(api.provider.tool_result(&call.id, &result));
            }
            self.merge_edit(tail, run, trace)?;
            if reply.incomplete {
                self.note("[harness] the model response was cut off");
            }
            if self.config.option("status_line") != false {
                self.note(&self.meter.line(&self.config));
            }
            self.save()?;
            if run.cancel.is_cancelled() {
                return Ok(stopped());
            }
            if reply.calls.is_empty() && !reply.incomplete {
                if run.incoming.as_ref().is_some_and(|r| !r.is_empty()) {
                    continue;
                }
                return Ok((
                    if run.resumed || run.incoming.is_some() {
                        Status::Replied
                    } else {
                        Status::Done
                    },
                    reply.text,
                ));
            }
        }
    }

    async fn compact(
        &mut self,
        force: bool,
        api: &freehand_providers::Api,
        key: Option<&str>,
        run: &Run<'_>,
        trace: &mut Trace,
    ) -> Result<bool> {
        let Some(plan) = compaction::plan(self, force) else {
            return Ok(false);
        };
        (run.emit)(Event::CompactionStart {
            reason: if force {
                "overflow"
            } else if self.config.option("compaction")["enabled"] == true {
                "threshold"
            } else {
                "fallback"
            },
        });
        let mut api = api.clone();
        // Summary requests cannot inherit a forced tool or response schema.
        if let Some(extra) = api
            .extra
            .get_mut("request_extra")
            .and_then(Value::as_object_mut)
        {
            for k in [
                "tools",
                "tool_choice",
                "parallel_tool_calls",
                "messages",
                "input",
                "system",
                "instructions",
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
                "response_format",
                "text",
            ] {
                extra.remove(k);
            }
        }
        let mut summary = String::new();
        for (part, split) in [
            (Some(&plan.input), false),
            (plan.split_input.as_ref(), true),
        ] {
            let Some(text) = part.filter(|v| !v.is_empty()) else {
                continue;
            };
            let cap = self
                .config
                .option("max_output_tokens")
                .as_u64()
                .unwrap_or(16384);
            let items = [api.provider.user(text)];
            let limit = self
                .config
                .context_window
                .map(|window| {
                    window.saturating_sub(
                        compaction::estimate(&items[0])
                            + compaction::estimate(&json!(plan.prompt))
                            + 1024,
                    )
                })
                .unwrap_or(cap)
                .min(cap);
            if limit < 256 {
                (run.emit)(Event::CompactionFailed {
                    error: "not enough context space to generate a summary".into(),
                });
                return Ok(false);
            }
            api.extra.insert("max_output_tokens".into(), json!(limit));
            let req = Request {
                api: &api,
                key,
                session_id: &self.meter.session_id,
                prompt: &plan.prompt,
                items: &items,
                tools: &[],
            };
            let response = tokio::select! {
                _=run.cancel.cancelled()=>return Ok(false),
                reply=run.client.observe(req,|_|{},recorder(trace,self.meter.turn))=>reply,
            };
            let reply = match response {
                Ok(reply) => reply,
                Err(e) => {
                    (run.emit)(Event::CompactionFailed {
                        error: e.to_string(),
                    });
                    return Ok(false);
                }
            };
            let context = self.meter.last_context_tokens;
            self.meter.account(&self.config, reply.usage);
            self.meter.last_context_tokens = context;
            self.save_meta()?;
            if reply.incomplete || !reply.calls.is_empty() || reply.text.trim().is_empty() {
                (run.emit)(Event::CompactionFailed {
                    error: "the summary was empty, incomplete or contained tool calls".into(),
                });
                return Ok(false);
            }
            if split {
                summary.push_str("\n\n## Current Task (Early Messages)\n");
            }
            summary.push_str(reply.text.trim());
        }
        let before = self.meter.transcript_edits;
        self.merge_edit(vec![], run, trace)?;
        if before != self.meter.transcript_edits {
            self.save()?;
            (run.emit)(Event::CompactionFailed {
                error: "transcript changed while summarizing, kept the edit".into(),
            });
            return Ok(false);
        }
        let old = self.items.clone();
        if !compaction::apply(self, plan, summary.trim()) {
            (run.emit)(Event::CompactionFailed {
                error: "the summary would not reduce the context".into(),
            });
            return Ok(false);
        }
        let outputs = self.path.join("log/outputs");
        crate::directory(&outputs)?;
        let archive = outputs.join(format!(
            "compaction-{:04}-{}.json",
            self.meter.turn,
            uuid::Uuid::new_v4().simple()
        ));
        crate::save(&archive, &json!({"items":old}))?;
        trace.edit(self.meter.turn, "compaction", &old, &self.items)?;
        self.save()?;
        (run.emit)(Event::Compaction {
            old_items: old.len(),
            new_items: self.items.len(),
            archive,
        });
        Ok(true)
    }

    fn shell(&self) -> Shell<'_> {
        Shell {
            workdir: &self.config.workdir,
            session: &self.path,
            timeout_s: self.config.option("bash_timeout_s").as_u64().unwrap_or(120),
            max_chars: self
                .config
                .option("tool_output_max_chars")
                .as_u64()
                .unwrap_or(40000) as usize,
            policy: self.config.api.extra.get("shell_environment_policy"),
        }
    }

    async fn tool(&mut self, call: &Call, index: usize, run: &Run<'_>) -> Result<String> {
        let name = call.name.clone();
        let parsed = serde_json::from_str::<Value>(&call.arguments);
        let error = parsed
            .as_ref()
            .err()
            .map(|e| format!("{name}: arguments are not valid JSON ({e})"));
        let args = parsed.unwrap_or(json!({}));
        let output = self.shell().out_path(self.meter.turn, index);
        let command = args["command"].as_str().unwrap_or("").to_string();
        let description = args["description"].as_str().unwrap_or("").to_owned();
        self.meter.tool_calls += 1;
        (run.emit)(Event::ToolStart {
            name: name.clone(),
            args: args.clone(),
            output: Some(output.clone()),
        });
        let result = if let Some(reason) = call.invalid.clone().or(error) {
            reason
        } else if name != "bash" {
            format!("unknown tool {name}")
        } else {
            match BashArgs::parse(&args) {
                Err(reason) => reason,
                Ok(bash) => {
                    if let Err(error) =
                        hooks::invoke(self, "pre_bash", json!({"command":command})).await
                    {
                        format!("bash: blocked by hook: {error}")
                    } else {
                        match self.shell().run(&bash, &output, run.cancel).await {
                            Ok(outcome) => {
                                self.meter.bash_calls += 1;
                                let event = json!({
                                    "command": command,
                                    "exit_code": outcome.exit_code,
                                    "duration_s": outcome.duration.as_secs_f64()
                                });
                                let _ = hooks::invoke(self, "post_bash", event).await;
                                outcome.result
                            }
                            Err(e) => e.to_string(),
                        }
                    }
                }
            }
        };
        self.record(Record::Tool {
            command,
            description,
            result: result.clone(),
        })?;
        (run.emit)(Event::ToolEnd {
            name,
            result: result.clone(),
        });
        Ok(result)
    }

    pub async fn local_shell(
        &mut self,
        command: &str,
        share: bool,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let _lock = self.lock()?;
        let args = BashArgs::parse(&json!({"command":command})).map_err(anyhow::Error::msg)?;
        let temp = tempfile::tempdir_in(&self.path)?;
        let output = temp.path().join("output");
        let result = self.shell().run(&args, &output, cancel).await?.result;
        if share {
            self.reload()?;
            self.read_edit()?;
            let text = format!("I ran this command:\n$ {command}\n{result}");
            self.add_message(&text)?;
            self.save()?;
        }
        Ok(result)
    }
}

fn rejected_edit(e: &freehand_providers::Error) -> bool {
    let message = e.to_string().to_lowercase();
    match e.status() {
        Some(400) => !message.contains("effort"),
        Some(422) => {
            ["messages[", "messages.", "input[", "input."]
                .iter()
                .any(|s| message.contains(s))
                && [
                    "missing field",
                    "invalid type",
                    "unknown variant",
                    "unknown field",
                ]
                .iter()
                .any(|s| message.contains(s))
        }
        _ => false,
    }
}

fn recorder(trace: &mut Trace, turn: u64) -> impl FnMut(Attempt<'_>) -> Result<()> + '_ {
    let mut number = 0;
    move |attempt| {
        match attempt {
            Attempt::Sending(body) => number = trace.request(turn, body)?,
            Attempt::Received(Ok(reply)) => {
                trace.output(&reply.items)?;
                trace.outcome(number, true, Some(200), Some(&reply.usage))?;
            }
            Attempt::Received(Err(e)) => trace.outcome(number, false, e.status(), None)?,
        }
        Ok(())
    }
}
