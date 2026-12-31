//! A single model-driven loop. A completed reply without tool calls ends a submission.
use crate::{
    Attachment, Record, Session, auth, compaction, config::ConversationPreferences, context, hooks,
    images, session::Journal, trace::Trace, write,
};
use anyhow::{Result, ensure};
use freehand_openai::{
    Attempt, Call, Client, Error as ModelError, Incomplete, Progress, RejectedInput, Request,
};
use freehand_shell::{BashArgs, Checkpoint, Outcome, Shell, SnapshotSegment, Snapshots};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Ask {
        #[serde(skip)]
        request: crate::questions::Questions,
    },
    WaitForInput {
        id: String,
    },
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
    DiscardText,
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
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens_after_estimate: Option<u64>,
    },
    Retry {
        reason: String,
    },
    Reconnected,
    Reconnect {
        attempt: u64,
        wait_ms: u64,
        reason: &'static str,
    },
    Meter {
        display: String,
    },
    Delivered {
        text: String,
        literal: bool,
        images: usize,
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
            Self::ContextFull => "context_full",
            Self::Error => "error",
        }
    }
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Done | Self::Replied | Self::StoppedMaxTurns => 0,
            Self::Interrupted => 130,
            _ => 1,
        }
    }
}

/// A user submission, including follow-ups waiting for the next model call.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Attachment>,
    // Question titles and suggestions are supplied by the model. Never expand
    // slash mentions within an answer as if they were typed commands.
    pub literal: bool,
    // In-memory delivery receipt only. Never infer a question from prompt text.
    pub reply_id: Option<String>,
}

impl Prompt {
    pub fn is_empty(&self) -> bool {
        self.images.is_empty() && self.text.trim().is_empty()
    }
}

impl<T: Into<String>> From<T> for Prompt {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }
}

pub struct InteractiveInput<'a> {
    pub prompts: &'a mut UnboundedReceiver<Prompt>,
    pub questions: &'a crate::questions::Pending,
}

pub struct Run<'a> {
    pub client: &'a mut Client,
    pub cancel: &'a CancellationToken,
    pub incoming: Option<InteractiveInput<'a>>,
    pub emit: &'a (dyn Fn(Event) + Send + Sync),
    pub resumed: bool,
}

fn stopped() -> (Status, String) {
    (Status::Interrupted, "interrupted by the user".into())
}

// The worker only reads. Only the submission holding the session lock can
// publish a checkpoint, and never one that finished after Bash started.
enum Scan {
    Off,
    Preparing {
        task: tokio::task::JoinHandle<Result<Checkpoint>>,
        _cancel_on_drop: tokio_util::sync::DropGuard,
    },
    Ready(Checkpoint),
}

impl Scan {
    fn start(session: &Session, cancel: &CancellationToken) -> Self {
        if !session.interactive {
            return Self::Off;
        }
        let snapshots = session.snapshots();
        let stop = cancel.child_token();
        Self::Preparing {
            _cancel_on_drop: stop.clone().drop_guard(),
            task: tokio::task::spawn_blocking(move || snapshots.checkpoint(&stop)),
        }
    }

    async fn before_bash(&mut self, run: &Run<'_>) {
        let Self::Preparing { task, .. } = self else {
            return;
        };
        let result = tokio::select! {
            _ = run.cancel.cancelled() => return,
            result = tokio::time::timeout(Duration::from_secs(2), task) => match result {
                Ok(Ok(result)) => result,
                Ok(Err(e)) => Err(e.into()),
                Err(_) => Err(anyhow::anyhow!("file scan took too long")),
            }
        };
        *self = match result {
            Ok(cp) => Self::Ready(cp),
            Err(e) => {
                (run.emit)(Event::Notice {
                    text: format!("Undo unavailable for this turn: {e}"),
                });
                Self::Off
            }
        };
    }
}

struct Undo {
    scan: Scan,
    segments: Vec<SnapshotSegment>,
}

impl Undo {
    // Close the active interval before the question is visible. A speculative
    // scan that never preceded Bash can just be cancelled, even on interruption.
    async fn close(&mut self, store: Snapshots) -> Result<()> {
        if let Scan::Ready(cp) = std::mem::replace(&mut self.scan, Scan::Off) {
            let mut segments = std::mem::take(&mut self.segments);
            self.segments = tokio::task::spawn_blocking(move || -> Result<_> {
                segments.push(store.capture_after(cp, &segments)?);
                Ok(segments)
            })
            .await??;
        }
        Ok(())
    }

    async fn finish(mut self, store: Snapshots, id: String) -> Result<()> {
        if matches!(self.scan, Scan::Off) {
            return store.unavailable();
        }
        let result = self
            .close(store.clone())
            .await
            .and_then(|()| store.finish(self.segments, Some(id)));
        if result.is_err() {
            store.unavailable()?;
        }
        result
    }
}

fn image_message(item: &Value) -> bool {
    item["role"] == "user"
        && (item["type"].is_null() || item["type"] == "message")
        && item["content"].as_array().is_some_and(|parts| {
            parts.iter().any(|p| p["type"] == "input_image")
                && parts.iter().all(|p| {
                    matches!(
                        p["type"].as_str(),
                        Some("input_image" | "input_text" | "text")
                    )
                })
        })
}

impl Session {
    fn note(&mut self, text: &str) {
        self.items.push(freehand_openai::note(text));
    }

    pub(crate) fn merge_edit(
        &mut self,
        tail: Vec<Value>,
        removed_reasoning: &[String],
        run: Option<&mut Run<'_>>,
        trace: &mut Trace,
    ) -> Result<()> {
        let mut notice = None;
        let mut edited = None;
        let mut views = Vec::new();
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
                edited = Some((before, after, n));
                // The model appended a view of a file while its tool call was
                // still in flight. Keep the original prefix, including that call.
                if n > 0
                    && after > before
                    && self.items.starts_with(&old)
                    && self.items[before..].iter().all(image_message)
                {
                    views = self.items.split_off(before);
                }
                let kept = if n == 0 || !views.is_empty() {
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
        self.prune_reasoning(removed_reasoning)?;
        self.append_work(tail);
        let appended_view = !views.is_empty();
        self.items.extend(views);
        if let Some(text) = notice {
            self.note(&text);
        }
        let mut items = std::mem::take(&mut self.items);
        images::convert(self, &mut items, false);
        self.items = items;
        if let Some((before, after, tail)) = edited {
            let estimate = self
                .prompt()
                .ok()
                .map(|p| compaction::context_tokens(self, &p));
            self.meter.estimated_context_tokens = estimate;
            let Some(run) = run else { return Ok(()) };
            if !appended_view {
                run.client.invalidate_context();
            }
            (run.emit)(Event::ContextEdit {
                before,
                after,
                tail,
                tokens_after_estimate: estimate,
            });
            (run.emit)(Event::Meter {
                display: self.meter.display(&self.config),
            });
        }
        Ok(())
    }

    pub(crate) fn questions_enabled(&self) -> bool {
        self.interactive && self.preferences.request_user_input
    }

    fn progress_updates(&self) -> bool {
        if self.interactive {
            self.preferences.progress_updates
        } else {
            self.config.progress_updates
        }
    }

    pub(crate) fn prompt(&self) -> Result<String> {
        let mut prompt = fs::read_to_string(self.path.join("prompt.md"))?
            .replace(
                "{transcript_path}",
                &self.path.join("transcript.json").to_string_lossy(),
            )
            .replace("{image_part}", "an input_image part");
        if self.questions_enabled() {
            prompt = prompt.replace("Tool: bash.", "Tools: bash and request_user_input.");
        }
        if self.progress_updates() {
            prompt.push_str(include_str!("../data/progress.md"));
        }
        Ok(prompt)
    }

    fn add_message(
        &mut self,
        pending: &mut Option<Prompt>,
        snapshot: Option<String>,
        settings: &Value,
        run: Option<&Run<'_>>,
    ) -> Result<()> {
        let prompt = pending.as_ref().expect("message to publish");
        let text = &prompt.text;
        let mut staged = images::DraftImages::default();
        let images = prompt
            .images
            .iter()
            .map(|image| staged.store(self, image))
            .collect::<Result<Vec<_>>>()?;
        let first = self.history.is_empty();
        let project = context::Project::discover(&self.home, &self.config.workdir)?;
        let trusted = self.config.project_instructions;
        let expanded = (!prompt.literal)
            .then(|| project.expand(trusted, text))
            .flatten()
            .unwrap_or_else(|| text.to_owned());
        let title = first.then(|| Self::prompt_title(text).to_owned());
        let message = if first {
            project.context(trusted, settings)? + &expanded
        } else {
            expanded
        };
        self.mark_prompt(snapshot);
        self.append_work(vec![freehand_openai::user_with_images(&message, images)]);
        let record = Record::User {
            text: prompt.text.clone(),
            literal: prompt.literal,
            images: prompt.images.len(),
        };
        self.record_message(record, || {
            staged.commit();
            let prompt = pending.take().unwrap();
            if let Some(Run {
                incoming: Some(incoming),
                emit,
                ..
            }) = run
            {
                if let Some(id) = prompt.reply_id {
                    incoming.questions.delivered(&id);
                }
                emit(Event::Delivered {
                    text: prompt.text,
                    literal: prompt.literal,
                    images: prompt.images.len(),
                });
            }
        })?;
        // Don't publish a rejected draft in session listings or task.md.
        if let Some(title) = title
            && let Err(error) = self.rename(&title).and_then(|()| {
                write(
                    &self.path.join("task.md"),
                    format!("{message}\n").as_bytes(),
                )
            })
            && let Some(run) = run
        {
            (run.emit)(Event::Notice {
                text: format!("Could not save session details: {error}"),
            });
        }
        Ok(())
    }

    fn begin_turn(
        &mut self,
        run: &mut Run<'_>,
        trace: &mut Trace,
        pending: &mut Option<Prompt>,
        changed: bool,
        remind: bool,
    ) -> Result<()> {
        let mut save_transcript = changed;
        if changed {
            self.merge_edit(vec![], &[], Some(run), trace)?;
            while let Some(prompt) = run
                .incoming
                .as_mut()
                .and_then(|i| i.prompts.try_recv().ok())
            {
                *pending = Some(prompt);
                self.add_message(pending, None, &Value::Null, Some(run))?;
                // Each queued message already published the transcript.
                save_transcript = remind;
            }
            if remind {
                self.note(include_str!("../data/reminder.md"));
            }
        }
        self.meter.turn = self
            .meter
            .turn
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Turn counter overflow"))?;
        if save_transcript {
            self.save()?;
        } else {
            self.save_meta()?;
        }
        (run.emit)(Event::ModelCall {
            turn: self.meter.turn,
        });
        Ok(())
    }

    /// The caller retains the current draft until its transcript is published.
    /// Starting without a draft explicitly retries the last failed model call.
    pub async fn submit(
        &mut self,
        pending: &mut Option<Prompt>,
        mut run: Run<'_>,
    ) -> Result<(Status, String)> {
        let _lock = self.lock()?;
        self.config.validate()?;
        if let Some(error) = auth::problem(&self.home)? {
            anyhow::bail!(error);
        }
        let replay = if let Some(prompt) = pending.as_ref() {
            ensure!(!prompt.is_empty(), "Empty message");
            None
        } else {
            ensure!(
                run.incoming.is_some(),
                "Retry requires an interactive session"
            );
            Some(self.check_retry()?)
        };
        let retry = replay.is_some();
        // Only the terminal accepts queued input. A session can be resumed
        // from either interface, regardless of its creation settings.
        self.interactive = run.incoming.is_some();
        // Freeze preferences for the whole submission, including queued input and retries.
        let settings = match self.home.settings() {
            Ok(settings) => {
                if self.interactive {
                    self.preferences =
                        ConversationPreferences::read(&settings, Some(self.preferences))?;
                }
                settings
            }
            Err(e) if self.interactive => {
                (run.emit)(Event::Notice {
                    text: format!("{e}. Keeping previous conversation settings."),
                });
                Value::Null
            }
            Err(e) => return Err(e),
        };
        if !retry && self.reload()? {
            (run.emit)(Event::Notice {
                text: "Recovered session counters from local records. Historical usage totals may be incomplete.".into(),
            });
        }
        let mut trace = Trace::open(&self.home, &self.id)?;
        let snapshot = run
            .incoming
            .as_ref()
            .map(|_| uuid::Uuid::new_v4().simple().to_string());
        if !retry {
            self.merge_edit(vec![], &[], Some(&mut run), &mut trace)?;
        }
        let previous_retry = self.meter.retry_key();
        self.meter.status = "running".into();
        self.meter.finish_summary = None;
        self.meter.retryable = false;
        if !retry {
            if let Err(error) = self.add_message(pending, snapshot.clone(), &settings, Some(&run)) {
                // An unpublished draft didn't supersede the previous failed request.
                if pending.is_some() {
                    self.reload_preserving(previous_retry)?;
                }
                return Err(error);
            }
            let _ = hooks::invoke(self, "on_session_start", json!({}), run.cancel).await;
        }
        let bash_before = self.meter.bash_calls;
        let mut undo = Undo {
            scan: Scan::start(self, run.cancel),
            segments: Vec::new(),
        };
        let result = self
            .run_loop(&mut run, &mut trace, &mut undo, pending, replay)
            .await;
        if let Some(id) = snapshot
            && (!retry || self.meter.bash_calls > bash_before)
            && let Err(e) = undo.finish(self.snapshots(), id).await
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
        if !retry {
            let _ = hooks::invoke(
                self,
                "post_turn",
                json!({"status":status,"summary":summary}),
                run.cancel,
            )
            .await;
        }
        Ok((status, summary))
    }

    async fn run_loop(
        &mut self,
        run: &mut Run<'_>,
        trace: &mut Trace,
        undo: &mut Undo,
        pending: &mut Option<Prompt>,
        mut retry: Option<images::RetryImages>,
    ) -> Result<(Status, String)> {
        let tools = context::tools(self);
        let start = self.meter.turn;
        let mut empty = 0;
        let mut silence = 0;
        let mut reminders = 0;
        let mut last_update = Instant::now();
        let mut refresh = false;
        let mut repaired = false;
        // An input rejection and a cutoff while generating share one recovery
        // budget, even across successful tool rounds in this submission.
        let mut recovered_overflow = false;
        let mut just_saved = false;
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
            let remind = self.progress_updates()
                && silence > 0
                && reminders < 3
                && (silence >= 5 || last_update.elapsed().as_secs() >= 60);
            // The first retry must send exactly the saved items, before any new
            // follow-up, edit, reminder or automatic summary can change them.
            let replay = retry.take();
            // A saved tool result needs no rescan unless something new is pending.
            let queued = run.incoming.as_ref().is_some_and(|r| !r.prompts.is_empty());
            let changed = replay.is_none() && (!just_saved || queued || remind);
            self.begin_turn(run, trace, pending, changed, remind)?;
            just_saved = false;
            if remind {
                reminders += 1;
                silence = 0;
                last_update = Instant::now();
            }
            let mut retries = self.config.api.retry.retries();
            let access = tokio::select! {
                _ = run.cancel.cancelled() => return Ok(stopped()),
                auth = auth::access_with_retry(&self.home, refresh, Some(&mut retries),
                    |p| progress(run.emit, None, p)) => auth?,
            };
            if self.meter.pending_compaction.is_none() && !refresh && replay.is_none() {
                self.compact(false, &access, run, trace).await?;
            }
            if run.cancel.is_cancelled() {
                return Ok(stopped());
            }
            let prompt = self.prompt()?;
            let request = Request {
                api: &self.config.api,
                access: &access,
                session_id: &self.meter.session_id,
                prompt: &prompt,
                items: &self.items,
                expand_images: Some(&|items| match &replay {
                    Some(images) => images::expand_retry(images, items),
                    None => images::convert(self, items, true),
                }),
                tools: &tools,
            };
            let mut partial = String::new();
            let response = tokio::select! {
                _ = run.cancel.cancelled() => None,
                reply = run.client.observe(
                    request, &mut retries,
                    |p| progress(run.emit, Some(&mut partial), p),
                    recorder(trace, self.meter.turn),
                ) => Some(reply),
            };
            let summarized = self.meter.pending_compaction.is_some();
            let can_recover = !summarized && !recovered_overflow;
            let reply = match response {
                None => {
                    if !partial.is_empty() {
                        let message = json!({"role":"assistant","type":"message","content":[{"type":"output_text","text":partial}]});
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
                Some(Err(e)) if e.needs_refresh() && !refresh && partial.is_empty() => {
                    self.meter.turn -= 1;
                    retry = replay;
                    refresh = true;
                    continue;
                }
                Some(Err(e @ ModelError::ContextOverflow { .. })) => {
                    if !partial.is_empty() {
                        (run.emit)(Event::DiscardText);
                    }
                    if summarized {
                        self.restore_compaction()?;
                        self.save()?;
                    } else if can_recover && self.compact(true, &access, run, trace).await? {
                        recovered_overflow = true;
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
                Some(Err(e))
                    if summarized && (e.rejects_input() || e.rejected_input().is_some()) =>
                {
                    self.restore_compaction()?;
                    self.save()?;
                    // Retrying here would immediately summarize the same history again.
                    return Ok((
                        Status::Error,
                        format!(
                            "The service rejected the compacted conversation. Restored the original and stopped to avoid repeating the summary ({e})."
                        ),
                    ));
                }
                Some(Err(ref e)) if let Some(rejection) = e.rejected_input() => {
                    if repaired || !partial.is_empty() {
                        anyhow::bail!("{e}");
                    }
                    let reason = self.repair_input(rejection)?;
                    run.client.invalidate_context();
                    (run.emit)(Event::Retry { reason });
                    repaired = true;
                    continue;
                }
                Some(Err(e)) if self.meter.transcript_edit_pending && e.rejects_input() => {
                    self.restore_edit()?;
                    let reason = format!(
                        "[harness] the API rejected your edited transcript ({e}); the last accepted transcript was restored."
                    );
                    self.note(&reason);
                    (run.emit)(Event::Retry { reason });
                    self.save()?;
                    continue;
                }
                Some(Err(e)) => {
                    self.meter.retryable = self.interactive
                        && matches!(
                            e,
                            ModelError::Connection(_)
                                | ModelError::Interrupted(_)
                                | ModelError::Http {
                                    status: 429 | 500..=599,
                                    ..
                                }
                        );
                    return Err(e.into());
                }
                Some(Ok(reply)) => reply,
            };
            refresh = false;
            repaired = false;
            let accepted_rewrite = self.meter.transcript_edit_pending || summarized;
            self.accept_context();
            self.meter.account(reply.usage);
            compaction::checkpoint(self, &prompt);
            (run.emit)(Event::Meter {
                display: self.meter.display(&self.config),
            });
            if reply.incomplete == Some(Incomplete::ContextExhausted) {
                // The service accepted the input, unlike a rejected request. Keep it
                // (even a summary) and its usage, but never commit a partial answer.
                if !partial.is_empty() {
                    (run.emit)(Event::DiscardText);
                }
                self.merge_edit(vec![], &reply.removed_reasoning, Some(run), trace)?;
                self.save()?;
                if can_recover && self.compact(true, &access, run, trace).await? {
                    recovered_overflow = true;
                    continue;
                }
                if run.cancel.is_cancelled() {
                    return Ok(stopped());
                }
                return Ok((
                    Status::ContextFull,
                    "The model ran out of context before finishing its reply. Start a new conversation or shorten the history.".into(),
                ));
            }
            if reply.calls.is_empty() && reply.text.trim().is_empty() && reply.incomplete.is_none()
            {
                self.prune_reasoning(&reply.removed_reasoning)?;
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
            if !reply.calls.is_empty() {
                let mut journal =
                    self.begin_tools(&tail, &reply.removed_reasoning, accepted_rewrite)?;
                for (i, call) in reply.calls.iter().enumerate() {
                    if call.name == "bash" && call.invalid.is_none() {
                        undo.scan.before_bash(run).await;
                    }
                    let result = if run.cancel.is_cancelled() {
                        "[harness] cancelled by the user".into()
                    } else {
                        self.tool(call, i + 1, run, &mut journal, undo).await?
                    };
                    tail.push(freehand_openai::tool_result(&call.id, &result));
                }
            }
            self.merge_edit(tail, &reply.removed_reasoning, Some(run), trace)?;
            if reply.incomplete.is_some() {
                self.note("[harness] the model response was cut off");
            }
            if self.config.option("status_line") != false {
                self.note(&self.meter.line(&self.config));
            }
            if reply.calls.is_empty() {
                self.save()?;
            } else {
                self.commit_tools()?;
            }
            just_saved = true;
            if run.cancel.is_cancelled() {
                return Ok(stopped());
            }
            if reply.calls.is_empty() && reply.incomplete.is_none() {
                if run.incoming.as_ref().is_some_and(|r| !r.prompts.is_empty()) {
                    continue;
                }
                return Ok((
                    if run.resumed || self.interactive {
                        Status::Replied
                    } else {
                        Status::Done
                    },
                    reply.text,
                ));
            }
        }
    }

    fn repair_input(&mut self, rejection: &RejectedInput) -> Result<String> {
        // Preserve the unmodified conversation and rewind offsets, including
        // any unverified edit. A repair must not discard the rest of the edit.
        let items = std::mem::take(&mut self.items);
        let archived = self.archive("rejected", &items);
        self.items = items;
        archived?;
        let reason = match rejection {
            RejectedInput::Reasoning(indices) => {
                // The wire mapping yields sorted local indices, even if some
                // transcript items were filtered out of this request.
                let mut rejected = indices.iter().copied().peekable();
                let mut index = 0;
                self.items.retain(|_| {
                    let keep = rejected.next_if_eq(&index).is_none();
                    index += 1;
                    keep
                });
                format!(
                    "Removed {} encrypted reasoning item(s) rejected by the API.",
                    indices.len()
                )
            }
            RejectedInput::Images(parts) => {
                for &(n, k) in parts {
                    self.items[n]["content"][k] = json!({"type":"input_text", "text":
                        "[harness] The API rejected this image. Check the file before attaching it again."});
                }
                format!(
                    "Removed {} image attachment(s) rejected by the API.",
                    parts.len()
                )
            }
        };
        self.meter.estimated_context_tokens = None;
        self.save()?;
        Ok(reason)
    }

    async fn compact(
        &mut self,
        force: bool,
        access: &freehand_openai::Access,
        run: &mut Run<'_>,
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
        // Summaries are independent requests, never continuations of the live transcript.
        run.client.invalidate_context();
        let mut summary = String::new();
        for (part, split) in [
            (Some(&plan.input), false),
            (plan.split_input.as_ref(), true),
        ] {
            let Some(text) = part.filter(|v| !v.is_empty()) else {
                continue;
            };
            let items = [freehand_openai::user(text)];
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
                .unwrap_or(u64::MAX);
            if limit < 256 {
                (run.emit)(Event::CompactionFailed {
                    error: "not enough context space to generate a summary".into(),
                });
                return Ok(false);
            }
            run.client.invalidate_context();
            let req = Request {
                api: &self.config.api,
                access,
                session_id: &self.meter.session_id,
                prompt: &plan.prompt,
                items: &items,
                expand_images: None,
                tools: &[],
            };
            let mut retries = self.config.api.retry.retries();
            let response = tokio::select! {
                _ = run.cancel.cancelled() => return Ok(false),
                reply = run.client.observe(
                    req, &mut retries,
                    |p| progress(run.emit, None, p),
                    recorder(trace, self.meter.turn),
                ) => reply,
            };
            run.client.invalidate_context();
            let reply = match response {
                Ok(reply) => reply,
                Err(e) => {
                    (run.emit)(Event::CompactionFailed {
                        error: e.to_string(),
                    });
                    // Do not hide a terminal limit by sending the original request
                    // after a failed proactive summary, or reporting context_full.
                    if matches!(
                        e,
                        ModelError::QuotaExhausted { .. }
                            | ModelError::PlanLimit
                            | ModelError::PayloadTooLarge(_)
                    ) {
                        return Err(e.into());
                    }
                    return Ok(false);
                }
            };
            let context = self.meter.last_context_tokens;
            self.meter.account(reply.usage);
            self.meter.last_context_tokens = context;
            self.save_meta()?;
            if reply.incomplete.is_some() || !reply.calls.is_empty() || reply.text.trim().is_empty()
            {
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
        self.merge_edit(vec![], &[], Some(run), trace)?;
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
        let archive = self.archive("compaction", &old)?;
        self.track_compaction(&archive)?;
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

    async fn tool(
        &mut self,
        call: &Call,
        index: usize,
        run: &Run<'_>,
        journal: &mut Journal,
        undo: &mut Undo,
    ) -> Result<String> {
        if call.name == "request_user_input"
            && let Some(incoming) = &run.incoming
        {
            let args = serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null);
            let request = if !self.questions_enabled() {
                Err("request_user_input is disabled".into())
            } else if let Some(reason) = &call.invalid {
                Err(reason.clone())
            } else {
                incoming.questions.prepare(args)
            };
            let description = request
                .as_ref()
                .map(|r| r.description())
                .unwrap_or_default();
            journal.start("", &description)?;
            self.meter.tool_calls += 1;
            let result = match request {
                Err(e) => e,
                Ok(request) => {
                    let mut resume = request.waiting() && !matches!(undo.scan, Scan::Off);
                    if resume && let Err(e) = undo.close(self.snapshots()).await {
                        (run.emit)(Event::Notice {
                            text: format!("Undo unavailable for this turn: {e}"),
                        });
                        resume = false;
                    }
                    let answer = request.ask(run).await;
                    if resume {
                        undo.scan = Scan::start(self, run.cancel);
                    }
                    answer
                }
            };
            journal.complete(&result, self.meter.bash_calls)?;
            (run.emit)(Event::Notice {
                text: crate::questions::receipt(&description, &result),
            });
            self.record(Record::Questions {
                description,
                result: result.clone(),
            })?;
            return Ok(result);
        }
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
        journal.start(&command, &description)?;
        self.meter.tool_calls += 1;
        (run.emit)(Event::ToolStart {
            name: name.clone(),
            args: args.clone(),
            output: Some(output.clone()),
        });
        let outcome = if let Some(reason) = call.invalid.clone().or(error) {
            Err(reason)
        } else if name != "bash" {
            Err(format!("unknown tool {name}"))
        } else {
            self.run_bash(&args, &output, run.cancel).await
        };
        let (result, post) = match outcome {
            Ok(outcome) => {
                self.meter.bash_calls += 1;
                let event = json!({
                    "command": command,
                    "exit_code": outcome.exit_code,
                    "duration_s": outcome.duration.as_secs_f64()
                });
                (outcome.result, Some(event))
            }
            Err(message) => (message, None),
        };
        journal.complete(&result, self.meter.bash_calls)?;
        self.record(Record::Tool {
            command,
            description,
            result: result.clone(),
        })?;
        if let Some(event) = post {
            let _ = hooks::invoke(self, "post_bash", event, run.cancel).await;
        }
        (run.emit)(Event::ToolEnd {
            name,
            result: result.clone(),
        });
        Ok(result)
    }

    // Command failures are tool results, not errors that end the model turn.
    async fn run_bash(
        &self,
        args: &Value,
        output: &Path,
        cancel: &CancellationToken,
    ) -> Result<Outcome, String> {
        let bash = BashArgs::parse(args)?;
        let event = json!({"command": bash.command});
        hooks::invoke(self, "pre_bash", event, cancel)
            .await
            .map_err(|e| format!("bash: blocked by hook: {e}"))?;
        self.shell()
            .run(&bash, output, cancel)
            .await
            .map_err(|e| e.to_string())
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
            self.meter.retryable = false;
            self.add_message(
                &mut Some(Prompt {
                    text,
                    literal: true,
                    ..Default::default()
                }),
                None,
                &self.home.settings()?,
                None,
            )?;
        }
        Ok(result)
    }
}

fn progress(emit: &dyn Fn(Event), partial: Option<&mut String>, update: Progress<'_>) {
    match update {
        Progress::Text(delta) => {
            if let Some(text) = partial {
                text.push_str(delta);
                emit(Event::Text {
                    delta: delta.to_owned(),
                });
            }
        }
        Progress::Reconnected => emit(Event::Reconnected),
        Progress::Reconnect {
            attempt,
            wait,
            reason,
        } => {
            // Esc during backoff must not save text from the failed attempt.
            if let Some(text) = partial {
                text.clear();
            }
            emit(Event::Reconnect {
                attempt,
                wait_ms: wait.as_millis().try_into().unwrap_or(u64::MAX),
                reason,
            });
        }
    }
}

fn recorder(trace: &mut Trace, turn: u64) -> impl FnMut(Attempt<'_>) -> Result<()> + '_ {
    let mut number = 0;
    move |attempt| {
        match attempt {
            Attempt::ConnectFailed {
                elapsed_ms,
                reason,
                status,
            } => {
                trace.connect_failed(turn, elapsed_ms, reason, status)?;
            }
            Attempt::Sending(body) => number = trace.request(turn, body)?,
            Attempt::Received(Ok(reply), stats) => {
                trace.output(&reply.items)?;
                trace.outcome(number, true, Some(200), Some(&reply.usage), &stats)?;
            }
            Attempt::Received(Err(e), stats) => {
                trace.outcome(number, false, e.status(), None, &stats)?
            }
        }
        Ok(())
    }
}
