# Linux CLI migration

The executable and four library crates run independently of Microsoft FreeHand. The
workspace uses the original prompt and Bash schema. See [decisions](DECISIONS.md), the
[glossary](GLOSSARY.md) and the [test commands](../README.md#development-and-compatibility).

| Rust code | Responsibility | Offline checks |
| --- | --- | --- |
| [shell](shell) | Linux Bash jobs, environment, logs and snapshots | Process groups, timeout, cancellation, truncation, file restore and conflicts |
| [core](core) | Sessions, typed agent loop, configuration, credentials and usage | Transcript edits, context recovery, hooks, image handling, trace verification and OAuth |
| [openai](openai) | ChatGPT Responses WebSocket | Incremental requests, prefix checks, dropped sockets, evicted response IDs and cancellation |
| [tui](tui) | Ratatui interface and input handling | Rendering, keyboard controls, bracketed paste and terminal restoration |
| [executable](../src) | CLI, interactive controller, MCP and session commands | Offline command replay, local tool calls, interruption, locking, resume and fork |

## Upstream reference

The reference for the Rust port is [Microsoft FreeHand commit `f0e2395`](https://github.com/microsoft/FreeHand/tree/f0e2395f46d07c3b55b51c285fd200db9df9979c)
dated 2026-12-16. The Python package still reported `0.1.5` even though the checkout
was 22 commits past the `v0.1.5` tag. Comparing from this commit skips changes
already present in the reference.

To review new features, run these commands in the Microsoft FreeHand checkout.
Fetching updates `origin/main` without changing the working tree.

```sh
base=f0e2395f46d07c3b55b51c285fd200db9df9979c
git fetch origin
git log --oneline "$base"..origin/main
git diff --stat "$base" origin/main -- src/freehand tests
```

The log covers all upstream changes. The diff focuses on the Python package and
tests. Check [existing differences](#differences-to-account-for) when deciding
which changes to bring to the Linux CLI.

## Verification on Linux

- The Rust suite passed, including [binary integration tests](../tests/cli.rs).
- With rust-anything 6.1.0, [compare.sh](compare.sh) recorded the Python CLI in disposable
  homes and replayed [seven shared cases](cli-inputs.jsonl) against both executables. All seven
  matched on stdout, stderr and exit status. The cases cover the version, empty session
  and MCP lists, empty stdin and unknown sessions. The old gateway and missing-key
  cases have intentionally changed. Binary tests now check rejection of provider,
  endpoint and key options, and require ChatGPT sign-in even with a key present.
- The [Rust smoke tests](../tests/smoke.rs) run under Cargo. A Linux pseudo-terminal
  exercises trusted and untrusted directories, resizing, paste, editor handoff and
  terminal restoration. A [loopback issuer](../tests/smoke/issuer.rs) tests signed
  OAuth tokens, invalid signatures and claims, account-specific model selection in
  Ratatui, consecutive user turns, a 401 refresh, incremental Bash results, full
  context on resume and logout. The tests check that a configured API key stays
  unused. No live provider or real account is involved.

The whole-app analyzer grouped the Python package into one blocked unit because of
dynamic imports, shared state and a dependency cycle. The comparison records stay in
`target/migration` so the reference checkout remains untouched. Whole-app obligations
remain open. No Python bindings, equivalence gate or automatic cutover were applied.

## Differences to account for

- The scope excludes desktop, web, benchmarks and the ACP server. Rebuild with Cargo
  for updates. The upstream self-updater is absent.
- Only ChatGPT OAuth and the OpenAI Responses WebSocket are supported. API keys,
  other model providers, custom endpoints and HTTP inference are outside this scope.
- Follow-ups wait for the next model call. Each MCP command opens its own connection.
- The terminal supports keyboard editing, file references and mouse wheel scrolling.
  Vim mode, drag-to-copy and pasting images from the clipboard are unavailable.
- Undo restores eligible working files only. It leaves the Git index and transcript
  intact. See the [snapshot limits](../README.md#terminal).
- Model sync updates unavailable defaults. Statistics aggregate lifetime totals for sessions active
  in the time window. Garbage collection only deletes marked trash entries.
