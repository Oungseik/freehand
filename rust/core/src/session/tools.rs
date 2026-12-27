//! A write-ahead log for one model reply. The editable transcript stays at its
//! pre-reply boundary until all tools finish. Never replay an interrupted command.
use super::*;
use crate::trace::Trace;

#[derive(Serialize, Deserialize)]
struct Header<M, I> {
    meter: M,
    items: I,
    history_bytes: u64,
    #[serde(default)]
    removed_reasoning: Vec<String>,
}

#[derive(Serialize, Deserialize)]
enum Step<T> {
    Started { command: T, description: T },
    Completed { result: T, bash_calls: u64 },
}

pub(crate) struct Journal(File);

impl Journal {
    fn append(&mut self, step: Step<&str>) -> Result<()> {
        let mut line = serde_json::to_vec(&step)?;
        line.push(b'\n');
        self.0.write_all(&line)?;
        self.0.sync_data()?;
        Ok(())
    }

    pub(crate) fn start(&mut self, command: &str, description: &str) -> Result<()> {
        self.append(Step::Started {
            command,
            description,
        })
    }

    pub(crate) fn complete(&mut self, result: &str, bash_calls: u64) -> Result<()> {
        self.append(Step::Completed { result, bash_calls })
    }
}

fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

impl Session {
    pub(crate) fn begin_tools(
        &self,
        items: &[Value],
        removed_reasoning: &[String],
        accepted_rewrite: bool,
    ) -> Result<Journal> {
        let state = self.path.join(".state");
        let path = state.join("tools.jsonl");
        ensure!(!path.try_exists()?, "Unresolved tool journal");
        // The API has just accepted this edit or summary. It is now the base
        // for rollback, even if the first tool immediately edits it again.
        if accepted_rewrite {
            save(
                &state.join("transcript.last_good.json"),
                &Transcript { items: &self.items },
            )?;
        }
        let history = File::open(self.path.join("messages.jsonl"))?;
        history.sync_data()?;
        sync(&self.path)?;
        let mut header = serde_json::to_vec(&Header {
            meter: &self.meter,
            items,
            removed_reasoning: removed_reasoning.to_vec(),
            history_bytes: history.metadata()?.len(),
        })?;
        header.push(b'\n');
        write(&path, &header)?;
        sync(&state)?;
        Ok(Journal(File::options().append(true).open(path)?))
    }

    // A crash before the ready marker leaves the original transcript and log
    // authoritative. After it, finish the renames, never append the tail twice.
    pub(crate) fn commit_tools(&mut self) -> Result<()> {
        let state = self.path.join(".state");
        let data = encode(&Transcript { items: &self.items })?;
        self.meter.transcript_sha = digest(&data);
        write(&state.join("next-transcript"), &data)?;
        if let Some(items) = &self.edit_backup {
            save(&state.join("next-good"), &Transcript { items })?;
        } else {
            write(&state.join("next-good"), &data)?;
        }
        File::open(self.path.join("messages.jsonl"))?.sync_data()?;
        sync(&state)?;
        save(&state.join("next-meta"), &self.meter)?;
        sync(&state)?;
        self.install_tools()
    }

    fn install_tools(&self) -> Result<()> {
        let state = self.path.join(".state");
        for (from, to) in [
            ("next-transcript", "transcript.json"),
            ("next-good", ".state/transcript.last_good.json"),
        ] {
            let staged = state.join(from);
            if staged.try_exists()? {
                fs::rename(staged, self.path.join(to))?;
            }
        }
        sync(&self.path)?;
        let journal = state.join("tools.jsonl");
        if journal.try_exists()? {
            fs::remove_file(journal)?;
        }
        sync(&state)?;
        fs::rename(state.join("next-meta"), state.join("meta.json"))?;
        sync(&state)
    }

    pub(super) fn tools_pending(&self) -> Result<bool> {
        let state = self.path.join(".state");
        Ok(state.join("next-meta").try_exists()? || state.join("tools.jsonl").try_exists()?)
    }

    // Caller holds the session lock, including on fork and interactive resume.
    pub(super) fn recover_tools(&mut self) -> Result<()> {
        let state = self.path.join(".state");
        if !self.tools_pending()? {
            return Ok(());
        }
        // The journal replaces the counters before load_snapshot runs.
        read_meta(&state, true)?;
        if state.join("next-meta").try_exists()? {
            return self.install_tools();
        }
        let bytes = fs::read(state.join("tools.jsonl"))?;
        // The header is installed atomically. A process may die during the
        // last append; a partial receipt is not evidence of completion.
        let mut lines = bytes
            .split_inclusive(|b| *b == b'\n')
            .filter(|line| line.ends_with(b"\n"));
        let header: Header<Meter, Vec<Value>> =
            serde_json::from_slice(lines.next().context("Missing tool journal header")?)?;
        self.meter = header.meter;
        let base = [
            state.join("transcript.last_good.json"),
            self.path.join("transcript.json"),
        ]
        .into_iter()
        .filter_map(|path| fs::read(path).ok())
        .find(|bytes| digest(bytes) == self.meter.transcript_sha)
        .context("Missing accepted transcript for interrupted tools")?;
        self.items = parse_items(&base)?;
        self.edit_backup = None;
        let mut tail = header.items;
        let calls: Vec<_> = tail
            .iter()
            .filter(|item| item["type"] == "function_call")
            .collect();
        let mut records = Vec::new();
        let mut running = None;
        for line in lines {
            match serde_json::from_slice::<Step<String>>(line)? {
                Step::Started {
                    command,
                    description,
                } => {
                    ensure!(
                        running.is_none() && records.len() < calls.len(),
                        "Unexpected tool start"
                    );
                    running = Some((command, description));
                    self.meter.tool_calls += 1;
                }
                Step::Completed { result, bash_calls } => {
                    let (command, description) =
                        running.take().context("Unexpected tool result")?;
                    self.meter.bash_calls = bash_calls;
                    records.push(if calls[records.len()]["name"] == "request_user_input" {
                        Record::Questions {
                            description,
                            result,
                        }
                    } else {
                        Record::Tool {
                            command,
                            description,
                            result,
                        }
                    });
                }
            }
        }
        if let Some((command, description)) = running {
            if calls[records.len()]["name"] == "request_user_input" {
                records.push(Record::Questions {
                    description,
                    result: "[harness] interrupted before receiving an answer".into(),
                });
            } else {
                records.push(Record::Tool {
                    command,
                    description,
                    result: concat!(
                        "[harness] Freehand stopped during this command. ",
                        "Completion is unknown; verify its effects before retrying."
                    )
                    .into(),
                });
            }
        }
        let mut outputs = Vec::with_capacity(calls.len());
        for (i, call) in calls.into_iter().enumerate() {
            let id = call["call_id"].as_str().context("Missing tool call ID")?;
            let result = match records.get(i) {
                Some(Record::Tool { result, .. } | Record::Questions { result, .. }) => {
                    result.as_str()
                }
                _ => "[harness] not run: Freehand stopped before this command started.",
            };
            outputs.push(freehand_openai::tool_result(id, result));
        }
        tail.extend(outputs);
        self.restore_history(header.history_bytes, records)?;
        let mut trace = Trace::open(&self.home, &self.id)?;
        self.merge_edit(tail, &header.removed_reasoning, None, &mut trace)?;
        self.meter.status = "interrupted".into();
        self.meter.finish_summary = Some("Recovered an interrupted tool turn".into());
        self.commit_tools()
    }

    // Ignore any incomplete human-facing append. Copy only the old prefix,
    // then write the receipts once, even if recovery itself was interrupted.
    fn restore_history(&self, offset: u64, records: Vec<Record>) -> Result<()> {
        let path = self.path.join("messages.jsonl");
        let mut prefix = File::open(&path)?.take(offset);
        let mut tmp = tempfile::NamedTempFile::new_in(&self.path)?;
        ensure!(
            std::io::copy(&mut prefix, &mut tmp)? == offset,
            "Missing history before interrupted tools"
        );
        for record in records {
            writeln!(tmp, "{}", serde_json::to_string(&record)?)?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        sync(&self.path)
    }
}
