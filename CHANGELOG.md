# Freehand for Linux changelog

## Unreleased

- When a reply fills the context window, discard partial text and tool calls
  instead of replaying them. Try one recovery summary when possible, otherwise
  stop with `context_full`. A `discard_text` event clears provisional `--json` text.
- Report oversized requests (HTTP 413) without summarizing or removing images.
  Skip ordinary retries for explicit context limits and exhausted credit or quota.
  Temporary rate limits and server errors still back off and retry.
- Keep the latest 100 interactive undo points per session, with no age limit.
  Reclaim unused file versions and preview cleanup with `gc --dry-run`. Skip
  partial downloads and disable undo for the whole turn if space is low or
  changed file contents exceed 100 MiB across question waits.
- Preview and confirm file changes in `/rewind`. Keep `/undo` one-step. Both
  check only affected paths, so unrelated files no longer block a restore when
  the working tree grows beyond the 64 MiB capture limit.
- Apply global `request_user_input` and `progress_updates` settings before each
  terminal turn, including on resume. Changes never interrupt an active turn.
- Restore unsaved terminal messages and images to the editor. Show failed turns
  on resume and offer `/retry` for temporary model failures without repeating
  prompts or commands.
- Attach a clipboard image when the terminal sends an empty paste in the prompt.
  Keep selected text intact and report missing clipboard helpers, timeouts and
  unsupported formats separately.
- Add an optional [JSON Schema](docs/config.schema.json) for completion and
  validation when editing global settings.

## 0.2.0

### Terminal

- Mention multiple skills in a draft or command arguments, for example
  `/review use /test-audit and /domain-modeling`. Tab or Enter inserts a
  suggestion without sending. Each skill is requested once. Backticks keep a
  name literal.
- Use `/add-dir PATH` and `/remove-dir` to manage extra `@` search directories
  per project. They do not extend project trust or file undo.
- Answer up to three questions with F2, return to your draft with Esc or skip
  the set with F3. The agent can keep working or wait for an answer. Retried
  answers remain literal. Headless sessions still offer only Bash.
- Navigate and copy output with Vim-style keys or mouse selection. Use `[` and
  `]` to jump between prompts, `gx` to open a link, and Tab or Enter to toggle
  the tool under the cursor. This replaces the global Ctrl-O shortcut. Pane
  navigation also works across tmux boundaries.

### Performance and recovery

- File scans start alongside model requests. Text-only turns no longer wait for
  a scan or run a second one. If the initial scan is not ready after two seconds
  of waiting for Bash, the command proceeds with a warning and no file undo.
- File tracking pauses while the agent waits for an answer. Undo refuses to
  cross a missing checkpoint or overwrite conflicting edits across that wait.
- Appending images to the conversation preserves the reasoning and tool-call
  history. Freehand stops resending reasoning the server reports removing.
- Detect stalled WebSocket connections and reconnect sooner. Keep Myanmar text
  stable during redraws in Kitty.

See the [terminal guide](README.md#terminal) for shortcuts and file restore limits.
