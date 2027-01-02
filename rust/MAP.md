# Linux CLI migration

The executable and four library crates run independently of Microsoft FreeHand. The
workspace uses the original prompt and mode-specific Bash arguments. See [decisions](DECISIONS.md), the
[glossary](GLOSSARY.md) and the [test commands](../README.md#development-and-compatibility).

| Rust code | Responsibility | Offline checks |
| --- | --- | --- |
| [shell](shell) | Linux Bash jobs, environment, logs and snapshots | Process groups, timeout, cancellation, truncation, file restore and conflicts |
| [core](core) | Sessions, typed agent loop, configuration, credentials and usage | Transcript edits, context recovery, hooks, image handling, trace verification and OAuth |
| [openai](openai) | ChatGPT Responses WebSocket | Incremental requests, prefix checks, dropped sockets, evicted response IDs and cancellation |
| [tui](tui) | Ratatui interface and input handling | Rendering, keyboard controls, text and image paste and terminal restoration |
| [executable](../src) | CLI, interactive controller, MCP and session commands | Offline command replay, local tool calls, interruption, locking, resume and fork |

## Upstream reference

Rust Freehand 0.2.2 was reviewed against [Microsoft FreeHand v0.2.2 (`3650ace`)](https://github.com/microsoft/FreeHand/tree/3650ace04a9d71e786bea5e60e77171f7be65fb5)
from 2026-12-30. Matching version numbers identify the upstream baseline, not full
feature parity. Historical research notes retain the revision they examined.

This release adopts context recovery, file rewind previews, multi-question
review and global conversation preferences. The Linux terminal also supports
bookmarks, message search and `/retry`. Scripts keep the Bash-only tool schema.
See the [Linux changelog](../CHANGELOG.md).

To review new features, run these commands in the Microsoft FreeHand checkout.
Fetching updates `origin/main` without changing the working tree.

```sh
base=3650ace04a9d71e786bea5e60e77171f7be65fb5
git fetch origin
git log --oneline "$base"..origin/main
git diff --stat "$base" origin/main -- src/freehand tests
```

The log covers all upstream changes. The diff focuses on the Python package and
tests. Check [existing differences](#differences-to-account-for) when deciding
which changes to bring to the Linux CLI.

## Verification on Linux

- The Rust suite passed, including [binary integration tests](../tests/cli.rs).
- At the original `f0e2395` baseline, with rust-anything 6.1.0, [compare.sh](compare.sh) recorded the Python CLI in disposable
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

### 0.2.0 local performance

Compared optimized Rust builds of `0c7054f` (0.1.6) and `dd0eb57` with the 0.2.0
version bump on an AMD Ryzen AI 7 450, Linux x86-64, ext4 and nightly `087137af9`.
These are **median milliseconds**, not live ChatGPT latency. Each case used 40
fresh processes after a warm-up, randomized build order, a 115×32 pseudo-terminal,
temporary profiles and the smoke tests’ loopback server. Filesystem caches stayed warm.

| From submitting a prompt to the next idle prompt | 0.1.6 | 0.2.0 |
| --- | ---: | ---: |
| Text only, Rust checkout (91 tracked files) | 9.25 | 6.68 |
| Text only, Microsoft checkout (`b8fa9d9`, 383 tracked files) | 16.20 | 6.69 |
| Text only, 20,000 generated 1 KiB files in 200 directories | 230.08 | 6.82 |
| `printf bench_ok`, generated tree, immediate tool call | 230.31 | 235.56 |
| Same command, 150 ms before the tool call | 396.64 | 303.70 |

Bash still waits for a checkpoint. With an immediate tool call there is little
work to overlap; with a delay, scanning can finish while the model responds.

With both checkouts in `@` search, typing the first letter of `@agent` to the
menu redraw took 1.33 ms (p95 1.61); the next letter took 0.13 ms. On the
generated tree, the first letter of `@engine` took 11.55 ms (p95 15.56) and the
next took 0.63 ms. These measure the first recursive lookup and a cached lookup,
not cold disk reads.

## Differences to account for

- The scope excludes desktop, web, benchmarks and the ACP server. Rebuild with Cargo
  for updates. The upstream self-updater is absent.
- Only ChatGPT OAuth and the OpenAI Responses WebSocket are supported. API keys,
  other model providers, custom endpoints and HTTP inference are outside this scope.
- Model IDs are approved manually. Account discovery supplies availability and
  metadata only for supported models.
- A WebSocket continuation is valid only while the local prefix and settings match.
  Repairs start a new chain. A local tool journal preserves completed results and
  identifies uncertain commands after a crash, without rerunning them.
- Follow-ups wait for the next model call. Each MCP command opens its own connection.
- The terminal supports keyboard editing, file references, clipboard images and mouse
  wheel scrolling. The output pane supports Vim-style navigation and selection;
  drag to select text, then press `y` to copy.
- Undo restores eligible working files only. It leaves the Git index and transcript
  intact. The Linux CLI keeps the last 100 interactive undo points without an age
  limit. Headless runs do not capture files. See the [snapshot limits](../README.md#terminal).
- Garbage collection removes unused snapshot data and expired trash. Preview it
  with `freehand gc --dry-run`.
- Model sync updates unavailable defaults. Statistics aggregate lifetime totals for sessions active
  in the time window.
