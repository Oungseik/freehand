# Linux CLI migration

The reference is [Microsoft FreeHand 0.1.5 at f0e2395](https://github.com/microsoft/FreeHand/tree/f0e2395f46d07c3b55b51c285fd200db9df9979c).
The executable and four library crates run independently of that checkout. The workspace
uses the original prompt and Bash schema. See [decisions](DECISIONS.md), the
[glossary](GLOSSARY.md) and the [test commands](../README.md#development-and-compatibility).

| Rust code | Responsibility | Offline checks |
| --- | --- | --- |
| [shell](shell) | Linux Bash jobs, environment, logs and snapshots | Process groups, timeout, cancellation, truncation, file restore and conflicts |
| [core](core) | Sessions, typed agent loop, configuration, credentials and usage | Transcript edits, context recovery, hooks, image handling, trace verification and OAuth |
| [providers](providers) | Responses, Chat Completions and Anthropic Messages | Request encoding, streamed and non-streamed responses, errors and retries |
| [tui](tui) | Ratatui interface and input handling | Rendering, keyboard controls, bracketed paste and terminal restoration |
| [executable](../src) | CLI, interactive controller, MCP and session commands | Offline command replay, local tool calls, interruption, locking, resume and fork |

## Verification on Linux

- All 74 Rust tests passed, including [binary integration tests](../tests/cli.rs).
- With rust-anything 6.1.0, [compare.sh](compare.sh) recorded the Python CLI in disposable
  homes and replayed [nine cases](cli-inputs.jsonl) against both executables. All nine
  matched on stdout, stderr and exit status. The cases cover the version, empty session
  and MCP lists, empty stdin, unknown sessions, missing model and missing credentials.
- [providers-smoke.py](providers-smoke.py) ran both clients against the reference's local
  model fixtures. For each of the three protocols the clients ran Bash, returned its
  result to the model and matched on final stdout and exit status.
- [pty-smoke.py](pty-smoke.py) exercised trusted and untrusted directories in a Linux
  pseudo-terminal. [oauth-smoke.py](oauth-smoke.py) exercised signed OAuth tokens,
  rejection of invalid signatures and claims, account-specific model selection in
  Ratatui, a 401 refresh, streamed Bash calls, session resume and logout. It checked
  that a configured API key stayed unused. No live provider or real account was used.

The whole-app analyzer grouped the Python package into one blocked unit because of
dynamic imports, shared state and a dependency cycle. The comparison records stay in
`target/migration` so the reference checkout remains untouched. Whole-app obligations
remain open. No Python bindings, equivalence gate or automatic cutover were applied.

## Differences to account for

- The scope excludes desktop, web, benchmarks and the ACP server. Rebuild with Cargo
  for updates. The upstream self-updater is absent.
- Sign-in covers API keys and ChatGPT OAuth. SDK-specific flows such as Copilot and
  Vertex ADC are unavailable. Switching models within a session keeps its API protocol.
- Follow-ups wait for the next model call. There is no WebSocket steering or background
  Anthropic cache refresh. Each MCP command opens its own connection.
- The terminal supports keyboard editing and file references. Vim mode, mouse controls
  and pasting images from the clipboard are unavailable.
- Undo restores eligible working files only. It leaves the Git index and transcript
  intact. See the [snapshot limits](../README.md#terminal).
- Model sync caches model IDs. Statistics aggregate lifetime totals for sessions active
  in the time window. Garbage collection only deletes marked trash entries.
