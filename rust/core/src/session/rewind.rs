use super::*;

/// User prompts, model calls and file checkpoints don't advance in lockstep.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct Point {
    // Keep activity with the prompt so a conversation rewind restores both.
    #[serde(
        default,
        deserialize_with = "read_asked",
        skip_serializing_if = "Option::is_none"
    )]
    pub(super) asked: Option<f64>,
    history: usize,
    items: usize,
    context: u64,
    snapshot: Option<String>,
    archive: Option<String>,
}

// Display data must not invalidate the prompt boundaries used for rewind.
fn read_asked<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(Value::deserialize(d)?
        .as_f64()
        .filter(|t| *t > 0. && chrono::DateTime::from_timestamp(*t as i64, 0).is_some()))
}

impl Session {
    pub(crate) fn mark_prompt(&mut self, snapshot: Option<String>) {
        self.meter.rewind.push(Point {
            asked: Some(crate::now()),
            history: self.history.len(),
            items: self.items.len(),
            context: self.meter.last_context_tokens,
            snapshot,
            archive: None,
        });
    }

    // Only infer boundaries for older sessions if *all* user messages match.
    pub(super) fn recover_points(&mut self) {
        if !self.meter.rewind.is_empty() {
            return;
        }
        let mut users = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, v)| v["role"] == "user");
        let mut points = Vec::new();
        for (history, record) in self.history.iter().enumerate() {
            let Record::User {
                text: original,
                images: count,
                ..
            } = record
            else {
                continue;
            };
            let Some((items, item)) = users.next() else {
                return;
            };
            let Some(Record::User { text, images, .. }) = item_record(item) else {
                return;
            };
            if *original != text || *count != images {
                return;
            }
            points.push(Point {
                history,
                items,
                ..Point::default()
            });
        }
        if users.next().is_none() {
            self.meter.rewind = points;
        }
    }

    // Reuse the compaction archive for every prompt whose prefix it contains.
    pub(crate) fn archive(&mut self, kind: &str, old: &[Value]) -> Result<PathBuf> {
        let data = encode(&Transcript { items: old })?;
        let name = format!("{kind}-{:04}-{}", self.meter.turn, digest(&data));
        let path = self.archive_path(&name)?;
        write(&path, &data)?;
        for p in &mut self.meter.rewind {
            if p.items > 0 && p.archive.is_none() {
                p.archive = Some(name.clone());
            }
        }
        Ok(path)
    }

    pub(super) fn archived_items(&self, name: &str) -> Result<Vec<Value>> {
        let bytes = fs::read(self.archive_path(name)?)?;
        ensure!(
            name.ends_with(&digest(&bytes)),
            "Damaged transcript archive"
        );
        parse_items(&bytes)
    }

    fn archive_path(&self, name: &str) -> Result<PathBuf> {
        ensure!(valid_id(name), "Invalid transcript archive");
        let dir = self.path.join("log/outputs");
        directory(&dir)?;
        Ok(dir.join(format!("{name}.json")))
    }

    pub(super) fn replace_items(&mut self, items: Vec<Value>) -> Result<Vec<Value>> {
        let old = std::mem::take(&mut self.items);
        if let Some(p) = self.meter.rewind.last()
            && p.archive.is_none()
            && items.get(..p.items) != old.get(..p.items)
            && let Err(e) = self.archive("edit", &old)
        {
            self.items = old;
            return Err(e);
        }
        self.items = items;
        Ok(old)
    }

    pub(super) fn copy_archives(&self, dest: &Self) -> Result<()> {
        for name in self.meter.rewind.iter().filter_map(|p| p.archive.as_ref()) {
            let target = dest.archive_path(name)?;
            if !target.try_exists()? {
                fs::copy(self.archive_path(name)?, target)?;
            }
        }
        Ok(())
    }

    pub fn prompts(&self) -> impl DoubleEndedIterator<Item = (usize, &str)> {
        (1..=self.meter.rewind.len()).filter_map(|n| {
            self.prompt_at(n)
                .map(|(_, text, _)| (n, Self::prompt_title(text)))
        })
    }

    fn prompt_at(&self, number: usize) -> Option<(&Point, &str, bool)> {
        let point = self.meter.rewind.get(number.checked_sub(1)?)?;
        let Record::User { text, literal, .. } = self.history.get(point.history)? else {
            return None;
        };
        Some((point, text, *literal))
    }

    // A broken snapshot index must not disable conversation-only rewind.
    pub fn rewind_options(&self, number: usize) -> Result<(&str, Result<bool>)> {
        let (point, text, _) = self.prompt_at(number).context("No such prompt")?;
        let files = point
            .snapshot
            .as_deref()
            .map_or(Ok(false), |id| self.snapshots().has_prompt(id));
        Ok((Self::prompt_title(text), files))
    }

    pub fn preview_rewind(&self, number: usize) -> Result<crate::RestorePreview> {
        let _guard = self.lock()?;
        let (point, _, _) = self.prompt_at(number).context("No such prompt")?;
        let id = point
            .snapshot
            .as_deref()
            .context("No file snapshot for this prompt")?;
        self.snapshots().preview_from(id)
    }

    pub fn rewind(
        &mut self,
        number: usize,
        conversation: bool,
        files: Option<&crate::RestorePreview>,
    ) -> Result<(crate::Prompt, usize)> {
        let _guard = self.lock()?;
        let mut next = self.clone();
        next.reload()?;
        ensure!(
            next.meter.transcript_sha == self.meter.transcript_sha && next.history == self.history,
            "This session changed. Use /resume before rewinding."
        );
        let (point, text, literal) = self.prompt_at(number).context("No such prompt")?;
        let draft = crate::Prompt {
            text: text.to_owned(),
            literal,
            ..Default::default()
        };
        if conversation {
            ensure!(
                next.meter.transcript_sha.is_empty()
                    || digest(&fs::read(next.path.join("transcript.json"))?)
                        == next.meter.transcript_sha,
                "The transcript has unsent edits. Resolve them before rewinding."
            );
            if let Some(name) = &point.archive {
                next.items = self.archived_items(name)?;
            }
            ensure!(
                point.items <= next.items.len(),
                "Missing transcript before this prompt"
            );
            next.items.truncate(point.items);
            next.history.truncate(point.history);
            next.meter.rewind.truncate(number - 1);
            next.meter.last_context_tokens = point.context;
            next.meter.extra.remove("compaction_usage");
        }
        // A blocked file restore must leave the conversation intact.
        let count = if let Some(preview) = files {
            let id = point
                .snapshot
                .as_deref()
                .context("No file snapshot for this prompt")?;
            self.snapshots().confirm_from(id, preview)?
        } else {
            0
        };
        if conversation {
            if next.history.is_empty() {
                next.clear_task(&draft.text)?;
            }
            next.save_history()?;
            *self = next;
        }
        Ok((draft, count))
    }
}
