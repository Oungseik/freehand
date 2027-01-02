# Freehand for Linux

A Linux terminal coding agent for ChatGPT subscriptions, written in Rust. This independent
CLI rewrite of [Microsoft FreeHand](https://github.com/microsoft/FreeHand) runs the same
agent loop in a Ratatui terminal and in scripts. The model can run `bash` and edit the conversation
it receives on the next call. In the terminal it can also ask you questions.

[**What’s new in 0.2.2**](CHANGELOG.md) · **Reviewed upstream** · [`v0.2.2`](https://github.com/microsoft/FreeHand/tree/3650ace04a9d71e786bea5e60e77171f7be65fb5)
(2026-12-30) · [Compare with Microsoft’s main branch](https://github.com/microsoft/FreeHand/compare/3650ace04a9d71e786bea5e60e77171f7be65fb5...main)
· [Feature differences](rust/MAP.md#differences-to-account-for)

**Bash runs with your user permissions, without a sandbox or approval prompts.** It inherits
your environment by default. Use a disposable container or VM for untrusted work. Trusting
a folder controls whether the agent loads local instructions, commands and skills. It does
not restrict what Bash can do.

## Build and start

Use Linux, Bash, a system linker and rustup. The repository selects nightly Rust and
Cranelift for development builds. The release binary runs without Python, Node, Nix or
the Microsoft checkout.

```sh
cargo build --release --locked
./target/release/freehand --help
./target/release/freehand doctor
./target/release/freehand
```

For a command on your PATH, run `cargo install --path . --locked` with Cargo's bin
directory on PATH. In a Nix environment, `nix develop` provides the Rust tools and the
pinned rust-anything CLI.

To try this build separately from another Freehand installation, set
`export FREEHAND_HOME="$HOME/.freehand-rust"` **before** running any commands. The
default is `~/.freehand`, including credentials, trusted project paths and session files.

### Use a ChatGPT subscription

To keep this installation separate, run these commands in the workspace. Keep the
same `FREEHAND_HOME` in future shells to reuse your login and sessions.

```sh
export FREEHAND_HOME="$HOME/.freehand-rust"
./target/release/freehand login
./target/release/freehand status
./target/release/freehand check
./target/release/freehand
```

Sign in through the browser and grant access to use your plan. For a terminal without
a browser, add `--no-browser` to print the sign-in link. The browser needs access to
the local callback port. The CLI prints forwarding instructions over SSH.

The [ChatGPT plan integration](https://developers.openai.com/siwc/token-sharing-open-source/models-and-inference)
requires an eligible account and workspace. Login verifies the ID token against OpenAI's
signing keys and checks the account catalog. **Astra 6.3 (`gpt-6.3-astra`) is the only
supported model.** `freehand models` and `/model` list it only if your account has
access. Catalog updates cannot add models to the allowlist. If the catalog is
unavailable at sign-in, retry with `freehand models`.

Freehand uses only ChatGPT OAuth. It ignores saved API keys and key environment
variables for model calls. `status` checks local credentials. `check` opens a real
WebSocket and sends a short request that uses your plan allowance. Use
[ChatGPT settings](https://chatgpt.com/settings/usage) to check plan usage.
`freehand stats` shows local model calls and token counts.

## What travels over the socket

The [Responses WebSocket](https://developers.openai.com/api/docs/guides/websocket-mode)
at `wss://api.openai.com/v1/responses` is the only inference transport. The network
must allow a direct WebSocket connection. Authentication and model discovery use
HTTPS. The CLI never falls back to HTTP inference.

| Situation | What Freehand sends |
| --- | --- |
| First request, new process, resume or fork | Active local transcript |
| Same socket, unchanged history and settings | Previous response ID and just the new items, including Bash results |
| Edit, summary, model, effort or speed change | Full current context without the old response ID |
| Lost connection, token rotation or expired response ID | Full current context, including completed tool results |

The client keeps the transcript locally and uses `store: false`. A continuation ID
is valid only on the [authenticated connection](https://developers.openai.com/siwc/token-sharing-open-source/preview-limitations)
that produced it. If the socket drops during Bash, the command keeps running. On
reconnection, Freehand sends the current context once, then returns to sending only
new items with `previous_response_id`.

For `gpt-6.3-astra`, Freehand sends the agent instructions as the first developer
message on each full request so they can be cached with the conversation. A
continuation inherits them instead of sending them again. Changing the instructions
starts a new chain. The extra message appears in the request trace, not in
`transcript.json`. Summaries and `freehand check` keep their own instructions.

The model can shorten or reorganize `transcript.json` with Bash during a task.
The next request sends the edited history plus the current calls and results. If the
only change is to append image messages, Freehand sends those after the tool results
so the preceding reasoning and calls stay together. If the service reports that it
dropped specific reasoning items, Freehand omits them from future requests.

If the service rejects an edit as invalid input, Freehand retries with the previous history,
keeping completed tool results and new user messages. An unrelated settings error
leaves the edit pending. A rejected automatic summary instead restores the history
from before the summary and stops, so the same turn won't pay for another summary.

If the service explicitly rejects an image or encrypted reasoning, Freehand archives
that conversation under `log/outputs`, replaces rejected images with text or removes
rejected reasoning, and retries once with the full repaired context. When the service
provides no item index, the repair covers all parts of that kind sent in that request,
not earlier items omitted from an incremental request.

When a reply breaks mid-stream, Freehand replaces the unfinished text and retries
that model request. It never runs tools from the failed attempt or reruns completed
commands to recover their results. A restarted reply can differ and use more plan
allowance. The terminal shows a reconnect countdown, then returns to Working as
soon as the socket is ready. Esc (Ctrl-C with `-p`) stops the wait or cancels an
in-flight request. In `--json` output a `reconnect` event includes `attempt`,
`wait_ms` and `reason`; discard provisional text for that request. `reconnected`
means the socket is ready, not that a reply has arrived.

If automatic retries run out after a connection failure, temporary rate limit
or server error, the terminal offers `/retry`. It works after reopening the
session too. Freehand uses the saved conversation, including images and tool
results, without adding the prompt again or rerunning earlier commands or
turn hooks. A new reply can request new tools. Retry is unavailable after a
cancellation, a transcript change or an interrupted tool execution.

### Moving from the multi-provider build

Run `freehand login` to authorize the account. The previous `login --default` command
is accepted for compatibility. Older defaults and resumed ChatGPT sessions use Astra
6.3. Run `freehand models --sync` to update the saved default. Explicit `--model`
and `/model` choices must be supported IDs.

Sessions saved with ChatGPT OAuth can resume. Sessions explicitly configured for
a different endpoint, API key or protocol cannot send their history. They remain
available for export. Start a new session with `freehand`. The old `--provider`,
`--api-base` and `--api-key-env` options have been removed.

## Terminal

Start in a project directory with `freehand` or `freehand "Review the last commit"`.
Choose whether to load project instructions when prompted. Use `?` for shortcuts and
`/` for commands. The footer shows the model, context usage, token counts and ChatGPT plan.

| Input | Action |
| --- | --- |
| Enter, Alt-Enter | Send a message, insert a newline (Ctrl-J also inserts a newline outside tmux) |
| Ctrl-V | Attach an image from the clipboard |
| Ctrl-U | Delete back to the start of the current line or clear the menu filter |
| Ctrl-J or Ctrl-N | Select the next menu item |
| Ctrl-K or Ctrl-P | Select the previous menu item |
| Esc or Ctrl-C | Interrupt model or Bash work |
| Esc twice with an empty draft, `/rewind` | Return to an earlier prompt and edit it |
| Ctrl-D | Leave the terminal |
| ↑ / ↓, Ctrl-R | Recall or search input history |
| Ctrl-K / Ctrl-J | Move up from the draft to the conversation / down from the conversation to the draft |
| Shift-Tab | Toggle between panes |
| Click conversation text or the draft | Move the conversation cursor to the clicked character or return to the draft |
| Drag across conversation text | Select text in Visual mode, then press `y` to copy |
| Mouse wheel or PgUp / PgDn | Scroll through the conversation |
| Ctrl-F, End | Find text, return to the newest message |
| Click a tool description | Show or hide that command and its output |
| Ctrl-G | Edit a draft using `$VISUAL` or `$EDITOR` |
| Alt-P, `/model`, `/effort`, `/theme` | Choose a model on this connection, effort or palette |
| `/fast`, `/fast on`, `/fast off` | Toggle Fast mode or explicitly choose Fast or Standard speed |
| `@name` | Search files and directories by name or path. Tab inserts a match or opens a directory. |
| `/add-dir PATH`, `/remove-dir [PATH]` | Add or remove a directory from this project’s `@` suggestions |
| F2 / F3 | Answer or skip a pending set of questions |
| `!command`, `!!command` | Run a local command and share its output, or keep it out of model context |
| `/context`, `/status`, `/skills` | Edit the transcript, inspect usage, list skills |
| `/diff`, `/diff all`, `/undo` | Review recorded changes or restore files from the last interactive turn |
| `/new`, `/resume`, `/rename`, `/fork` | Manage conversations |
| `/bookmark [NOTE]`, `/unbookmark` | Save this session with an optional note, or remove its bookmark and note |
| `/bookmarks [--all] [TEXT]` | Find bookmarked sessions by title or note, in this directory unless you use `--all` |
| `/search TEXT` | Find sessions by message text in this directory |
| `/export [PATH]`, `/copy [N\|code]` | Save the conversation or copy a reply via wl-copy or xclip |

In a draft, ← and → move by whole characters, including accented letters and
joined emoji. Hold Shift to select them. Backspace and Delete remove the whole
character in one step.

For example, run `/bookmark Check the retry tests` before leaving a chat. Next time
in the **same working directory**, use `/bookmarks` or `/bookmarks retry`. Type to
narrow the list, then press **Enter** to resume from the latest turn. Parent and child
directories have separate lists. `/resume` marks bookmarked chats with `★`.
A new note replaces the previous one; plain `/bookmark` keeps it. Notes live in
`session.json`, not the conversation or the model’s context.

`/search retry` searches user messages and assistant replies, including chats you
haven’t bookmarked. It reads `messages.jsonl` only for sessions in this directory
and shows the first match per session. If an older chat has no message log, search
uses the same transcript recovery as `/resume`. Unreadable or malformed logs are
skipped. Searches match literal text without regard to case. Press **←** or **→**
to read a long match or bookmark note without changing the selected session.

Session lists, bookmarks, search results and `-c` use the time of your last prompt,
not the time an assistant finished replying. Older chats fall back to the message
log, transcript or metadata modification time. `stats --days` still uses metadata
updates. Repeated `/search` calls reuse up to 16 MiB of message text and associated
entries in memory. Search still checks changed and uncached logs. No database or
on-disk index is created.

To copy a line, click anywhere on it and press `yy` or `Vy`. To copy part of a reply,
drag across the text, release the mouse, then press `y`. You can adjust the selection
with the movement keys before copying.

To start with the keyboard, press **Ctrl-K** or **Shift-Tab**. The cursor starts at the
beginning of the last visible non-empty row. Move to the text, then try `v$y` to copy
to the end of the line or `Vjjy` to copy a selection of lines. Click the draft or press
**Ctrl-J** to return to it even while selecting. `i` also returns in Normal mode.
Switching panes keeps your place in both.

**Inside tmux**, Ctrl-H and Ctrl-L switch to the left and right tmux panes.
Ctrl-K moves from the draft to the conversation, then to the pane above. If the
conversation is empty, it goes straight up. Ctrl-J moves from the conversation
to the draft, then to the pane below. Use Alt-Enter for a newline. Open menus
still use Ctrl-J/K to move through their items. If you use `vim-tmux-navigator`,
include `freehand` in `@vim_navigator_pattern` so tmux forwards these keys.

| Conversation | Action |
| --- | --- |
| `h` `j` `k` `l`, arrows | Move left, down, up or right. Vertical movement follows screen rows. |
| `w` `b` `e` | Next word, previous word, end of word |
| `0` `^` `$` | Start, first non-blank character or end of a logical line |
| `gg` `G`, Ctrl-U / Ctrl-D | Jump to the start or end, move half a page |
| `[` / `]` | Jump to your previous / next prompt |
| Tab or Enter | Expand or collapse the tool under the cursor on its title row (Normal mode). |
| `gx` | Open the HTTP(S) URL or Markdown link under the cursor via `xdg-open` (Normal mode). |
| `v` / `V` | Select characters / whole logical lines. Move to extend the selection. |
| `vi"` | Select inside double quotes on this line. Also works with single quotes, backticks and paired `()`, `[]`, `{}`. |
| `y` / `yy` | Copy the selection / current line to the clipboard via `wl-copy` or `xclip` |
| Esc | Cancel the selection without stopping generation. |
| Ctrl-C | Interrupt active work. When idle, press twice within two seconds to quit from output. |

In Normal mode, the conversation follows new output while the cursor is on the last
screen row of text. Move up to pause. Press `G` or **End** to return to the last row
and resume following. While selecting, the view holds updates until you press `y` or Esc.
Copying preserves tabs and real line breaks, not soft wraps, and omits prompt and tool gutters.
Use `V` or `yy` to include the entire line’s indentation. Yanking a blank line copies a newline.

Type `@env.ts` to find matching files anywhere in the project, without typing their
parent directories. Search respects `.gitignore`, ignores case and falls back to
matching letters in order if there are no literal matches. To include a second
checkout, run `/add-dir ../FreeHand`. Freehand remembers it for this project and
inserts absolute paths for external files. This does not load the other project's
instructions, skills or commands, or extend file undo to cover it. Use `/add-dir`
without a path to list search directories or `/remove-dir` to pick one to remove.

When the agent asks a question, press **F2**. Press an option's number to choose
it, or highlight it with ↑ / ↓ and press Enter. You can also type your own
answer. To start with a digit, first select **Type an answer** or paste the text.
A single answer is sent immediately when you choose it or press Enter.

For two or three questions, use **← / →** or **Shift-Tab / Tab** to move between
questions. Moving the highlight doesn't confirm a choice. Review the answers
after the last question: press a question's number to edit it, or Enter to send
all answers. If any are missing, Enter takes you to the first unanswered question.
Use PgUp / PgDn to scroll. **Esc** returns to your draft without losing partial
answers. **F3** skips the entire set.

The agent can keep working while you decide, or display **Waiting** if blocked.
If the agent needs an answer later, the same question switches to **Waiting**
without losing your draft. If you're answering another set, finish it or press
**Esc** to see the waiting one. Your answer is sent once, either to the waiting
agent or as a follow-up. Slash names in a follow-up stay literal even on retry.

After a successful turn, you can still answer in the same session. Failed or
interrupted turns discard only their own unanswered questions. If a follow-up
reply is interrupted before it's recorded, press **F2** to edit and resend it.
This leaves your message draft alone. Questions don't carry over to a different
session or survive a restart.

Copy a screenshot, then press **Ctrl-V** in the prompt. Your terminal's usual
paste shortcut also works if it sends an empty bracketed paste. If it sends
any text, even just spaces, Freehand pastes that text instead of reading an
image. An empty paste leaves selected text alone.

Freehand shows `[Image #1]` above the text. Paste up to eight images in the
order you want to send them. Add a question or press Enter to send just the
images.

At the start of the first line, **Backspace** removes the last image. Editing
text, including in Ctrl-G's external editor, leaves attachments alone. Ctrl-C
clears an idle draft.

Image paste uses `wl-paste` (from `wl-clipboard`) on Wayland or `xclip` on X11
on the machine running Freehand. PNG, JPEG, WebP and GIF are supported. The
`image_max_bytes` setting defaults to 4,000,000 bytes per image (maximum
20,000,000). Unsent images stay in memory. Submitted images are saved with the
session and sent with the prompt, including queued follow-ups. Freehand checks
local image structure before saving and replaying it, without decoding pixels.
An incomplete clipboard image leaves the draft intact. An unreadable local image
in the transcript becomes a text notice to the model.

Fast mode uses the same model and reasoning effort but can use more of your
ChatGPT plan allowance. `/fast` checks availability for the current model before
turning it on. The footer shows `Fast` while enabled. `/status` shows the speed.

The choice applies to the next request and survives `/new`, resume and restart.
Freehand saves `"service_tier": "priority"` for Fast or `"service_tier": "default"`
for Standard in `$FREEHAND_HOME/config.json`. If you already set `service_tier`
under `model_options` for the active model, `/fast` updates that override instead.

Scrolling up holds your place while replies stream in. Scroll to the bottom or
press End to follow new messages again. In most terminals, hold Shift while
dragging to use the terminal’s own selection instead of Freehand’s Visual mode.

To change an answer, run `/rewind` when Freehand is idle. Type to filter your
prompts or use ↑ / ↓, then press Enter. Choose what to restore:

- **Conversation only** (default) removes that prompt and everything after it
  from the chat and model context. The original prompt opens as an editable draft.
- **Conversation and files** also restores recorded file changes from that prompt onward.
- **Files only** restores those changes without removing any messages.

Choosing a file option opens a preview. Check which files will be restored or
removed, use ← / → to page through longer lists, then press Enter to confirm or
Esc to cancel. If there are no net changes, the individual undo points stay
available. You can rewind the conversation even if file history is unreadable.

Rewinding changes the saved session. Use `/fork` first if you want to keep the
original conversation. Usage totals, traces and command logs are not erased.
File options appear only for prompts with their own snapshot. Queued messages,
older sessions and prompts copied into a fork may have no file snapshot.

Messages submitted during a request are queued for the next model call. If a
message cannot be saved, or the turn ends before delivery, its text and images
return to the editor. This includes the first message of a session. Send or clear
your current draft to see the next one. Unsent drafts stay in memory only and are
never resent automatically.

The initial undo scan runs alongside the model request. A turn without Bash records
an empty rewind point without waiting for the scan or running a second one. Before
its first Bash command, Freehand waits up to two seconds for the scan. If it fails
or times out, the terminal warns you and continues without file undo for that turn.
File restoration cannot cross a missing snapshot.

While a question shows **Waiting**, file tracking pauses. Changes made by Bash
before and after the wait share one undo point. If you edit the same file between
two Bash writes, Freehand disables undo for that turn rather than overwriting your
edit. Outside those waits, avoid editing files while Bash is active: snapshots
compare file contents and cannot tell which process changed them.

`/undo` restores the last turn in one step, without a preview. It leaves the
conversation intact. Both `/undo` and `/rewind` check only affected paths and
their parents, not the whole working tree. If a later edit conflicts, Freehand
stops before writing. Neither command changes the Git index.

Each session keeps the **latest 100 interactive undo points**,
regardless of age. Empty turns and gaps count toward that limit. `/diff all` covers
only the retained points. Headless (`-p`) turns do not record file snapshots.

Snapshots skip links, ignored files, nested repositories, common build directories,
partial downloads (`.part`, `.crdownload`, `.download`) and files over 1 MiB.
Each capture scan is limited to 64 MiB. A turn can capture up to 100 MiB of changed file
contents, counting both versions across all question waits. Before saving changed
files, Freehand checks for enough space to leave 512 MiB free in the session store.
If either limit is exceeded or space is low, the turn continues without file undo
rather than saving a partial checkpoint. Keep independent backups.

## Scripts and history

```sh
freehand -p "Explain the build failure"
git diff | freehand -p -
freehand -c -p "Run the relevant tests" --json
freehand sessions --all
freehand sessions --bookmarked
freehand sessions --bookmarked --all
freehand search "retry tests"
freehand --resume ID --fork
freehand sessions export ID -o conversation.html
freehand trace ID --verify
freehand trace ID --request 2
freehand stats --days 7 --by-model
freehand sessions rm ID
freehand gc --dry-run --days 30
```

In the terminal, Freehand asks the model to describe its Bash commands even if
questions and progress updates are off. In `-p` mode, Bash is the only tool and
requires no description. This follows the current interface, even when continuing
a session started in the other mode.

Plain `-p` writes activity to stderr and the final answer to stdout. `--json` writes
newline-delimited events. The first session event gives its ID and directory. The
final result includes status, summary and usage. Check `status` for `stopped_max_turns`.
Ctrl-C returns 130. Sessions resume in their original working directory with a new
WebSocket connection. A unique session ID prefix works wherever an ID is accepted.

### If Freehand stops during Bash

Resume with `freehand -c` or `freehand --resume SESSION_ID`. Freehand writes a private
journal for each batch of model tool calls. On recovery, it pairs every call with
its saved result, an **unknown** outcome if execution was interrupted, or **not run**
if it never started. It keeps edits to `transcript.json` separate from these results.
Recovery never executes a command or hook. Before retrying an unknown command, check
the actual files or external service: a change can take effect before its result is saved.

A lost WebSocket does not cancel Bash. If the Freehand process dies, a guard stops
the active shell's process group, including ordinary child processes. This does not
undo side effects or stop jobs that moved to a separate process group. Commands that
finish normally can still leave background work running.

Each session includes the prompt, configuration, editable `transcript.json`, human-facing
message history and full command logs. Trace files under `$FREEHAND_HOME/trace` let
you reconstruct individual WebSocket requests. A continuation records its delta and
previous response ID. `freehand trace ID` shows connection failures and the time
to connect and receive the first event. In `requests.jsonl`, `connect_ms` is null
on reused sockets. `write_ms`, `first_event_ms`, `last_event_ms` and `last_pong_ms`
are measured from the start of the write. `error_type` records a fixed failure
label. Failed handshakes have `kind: "connect_failed"` and no request number.
Traces, exports and snapshots can contain sensitive
project data, including content removed from the model's context. Treat them as private.
Removal moves a conversation and its trace into trash. It refuses a busy session,
a symlinked lock or a nonregular lock file.

Freehand reclaims unused file versions when undo points are dropped. Run
`freehand gc --dry-run` to preview leftover snapshot data, older histories over
100 points and expired trash. `freehand gc` performs the cleanup. `--days` only
sets the age threshold for marked trash entries. Snapshot cleanup skips busy
sessions, unreadable or ambiguous histories, and histories missing retained file
versions. It does not remove working files, conversations or bookmarks from active
sessions.

If `.state/meta.json` is missing or damaged, Freehand can recover turn numbers
from traces and command logs. Before replacing damaged metadata, it saves a copy
as `.state/meta.damaged-<digest>.json`. Historical usage totals may be incomplete.

## Settings, skills and MCP

For completion and warnings in Vim or Neovim with a JSON language server, add
`$schema` to your **global** `$FREEHAND_HOME/config.json` (normally
`~/.freehand/config.json`). Keep your other settings. Replace the example path
with the absolute path printed by `realpath docs/config.schema.json` in this checkout:

```json
{
  "$schema": "file:///path/to/freehand/docs/config.schema.json"
}
```

The [schema](docs/config.schema.json) is optional and works offline. Your editor
can flag misspelled keys, unsupported settings and out-of-range values. Freehand
does not fetch the schema or use it to change how settings are loaded. Do not
apply it to `sessions/.../config.json`, which uses a different format.

Two settings in `$FREEHAND_HOME/config.json` apply to all terminal sessions,
including ones you resume. Both default to `true`:

- `"request_user_input": false` disables the question tool. You can still answer
  questions that are already pending.
- `"progress_updates": false` stops adding progress instructions and reminders.
  The model can still volunteer an update.

Changes take effect when you send a message while Freehand is idle. Tool calls,
retries and messages queued during the current turn keep its original settings.
Remove a key to restore its default. Each switch must be a JSON boolean when
opening a session. During a session, Freehand keeps the last valid value for
any switch it cannot read. Model-issued Bash commands still stop if Freehand
cannot check your hooks.

These optional settings in `$FREEHAND_HOME/config.json` set reasoning effort and
reduce the environment inherited by Bash.

```json
{
  "reasoning_effort": "high",
  "bash_timeout_s": 120,
  "tool_output_max_chars": 40000,
  "shell_environment_policy": {
    "inherit": "core",
    "ignore_default_excludes": false
  }
}
```

Other settings include `model`, `service_tier` and `max_turns`. `freehand login` and
`freehand models --sync` save a model's context limit if the account catalog provides
one. Set `context_window` to override it. Without a known limit the footer shows
tokens instead of a percentage. After a transcript edit, `~` marks an estimate until
the next successful model response. Usage totals only count provider-reported tokens.

Freehand replaces a socket left idle for 60 seconds before the next request,
without spending a retry. During a request, after 20 seconds without a response
event it sends a WebSocket ping. If neither a matching pong nor a response event
arrives within 10 seconds, it retries on a new socket. A pong confirms connectivity
but does not reset the response timeout.

| Phase | Setting | Default |
| --- | --- | --- |
| Send the request | `stream_write_timeout_ms` | 30,000 ms |
| Wait for the first response event (not necessarily text) | `stream_first_event_timeout_ms` | 45,000 ms |
| Wait between response events | `stream_idle_timeout_ms` | 300,000 ms |

The idle timeout also caps the write and first-event timeouts. Interrupted replies
get up to five retries (`stream_max_retries`). Connection attempts and temporary
HTTP errors get four retries (`request_max_retries`). If the network is still down,
Freehand keeps trying to connect, backing off to one attempt per minute. Set
`unbounded_connection_retries` to `false` for bounded runs, or set `retry_budget_s`
to cap the total time spent **waiting between retries** per request. `freehand check`
always uses bounded retries. The same limits apply if the client cannot connect
to refresh an expired token. A refresh request that may have reached the server
is not replayed, because the server may have already rotated the token.

Freehand retries temporary rate limits and server failures, but not exhausted
credit or quota. An explicit context-window error goes straight to recovery,
even if the server suggests waiting and retrying.

HTTP 413 normally means the request is too large in bytes. Earlier images count
toward that limit. Freehand keeps the conversation intact and stops without
summarizing unless the service explicitly reports a context or prompt token
limit. Try fewer or smaller attachments, or start a new conversation.

Proactive summaries are off by default. Set `compaction.enabled` within a `compaction`
object to enable them. At the context limit the agent can still request a recovery
summary. The original items are archived under the session's `log/outputs` directory.

If the model fills its context window while replying, Freehand discards that partial
reply and its tool calls. It keeps completed work and counts the reported usage.
When earlier history can be shortened, Freehand tries one recovery summary per
submission. If recovery is unavailable or the window fills again, it stops with
`context_full`. An ordinary output-token limit still allows continuation.
In `--json` mode, `discard_text` tells readers to clear provisional `text` events
from the current request only.

- Personal instructions live in `$FREEHAND_HOME/AGENTS.md`. Trusted projects also load
  `AGENTS.md` or `CLAUDE.md` along the path from the Git root to the working directory.
- Place personal skills in `~/.agents/skills/NAME/SKILL.md`. A trusted project can
  add or override them in `.agents/skills/NAME/SKILL.md` at the Git root, or in the
  working directory outside Git. These are the only two skill locations, regardless
  of `FREEHAND_HOME`. List skills with `freehand skills` or `/skills`. Mention one
  or more by name, e.g. `Use /impeccable and /diagram-design for this dashboard`.
  Selecting a skill with Tab or Enter inserts it without sending. Each skill is
  requested once per prompt. You can also mention skills in command arguments,
  e.g. `/review use /test-audit`. Names from the command template itself don't
  invoke skills. Use backticks to mention a name without invoking it.
- Markdown commands in `$FREEHAND_HOME/commands` and trusted `.freehand/commands`
  can reference `$ARGUMENTS`.
- Global lifecycle hooks support `on_session_start`, `pre_bash`, `post_bash` and
  `post_turn`. A failed pre-hook blocks the model's command.
- MCP servers are reached through Bash. Use `freehand mcp add NAME -- COMMAND [ARGS...]`
  or `freehand mcp add NAME --url URL`, then `freehand mcp tools NAME` and
  `freehand mcp call NAME TOOL '{}'`. Each invocation connects to a fresh server session.

## Development and compatibility

The workspace separates the executable in `src/`, session and agent behavior in
`rust/core`, the Responses WebSocket in `rust/openai`, Linux process control and snapshots in
`rust/shell`, and the Ratatui front end in `rust/tui`. See [the migration notes](rust/MAP.md)
for the reference revision, offline comparisons and remaining differences.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

On Linux, `cargo test` builds the CLI and runs the [smoke tests](tests/smoke.rs)
in temporary homes. They use a pseudo-terminal and a local server that signs test
tokens and simulates ChatGPT responses. Run just these tests with
`cargo test --locked --test smoke`. No Python interpreter, OpenSSL command
or ChatGPT account is required.

### Optional comparison with Microsoft FreeHand

Only the comparison needs Microsoft's checkout and its Python dependencies. Run it
inside `nix develop` and set `PYTHON` to the reference virtual environment's interpreter.

```sh
cargo build --locked
PYTHON=/path/to/venv/bin/python rust/compare.sh /path/to/FreeHand target/debug/freehand
```

The original FreeHand prompt, tool schema, command templates and branding come from Microsoft FreeHand under the [MIT license](LICENSE).
Compaction includes adaptations credited in the [Earendil notice](rust/core/data/compaction-LICENSE).
