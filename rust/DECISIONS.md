# Implementation decisions

## ADR-001  Linux terminal

The target is the existing Cargo workspace, with a standalone freehand executable and a
Ratatui interface. The Microsoft checkout remains a read-only reference. No Python runtime,
in-place cutover or installer is needed. Keep the existing nightly toolchain.

## ADR-002  Compatibility boundary

Use rust-anything at the CLI boundary. The whole-app analyzer groups the dynamic Python
runtime and CLIs into one blocked unit. Replace their interfaces directly with Rust types.
Compare stable command output and exit codes exactly. Exercise network, time, and terminal
behavior with local fixtures and interaction tests. These checks do not establish full
upstream parity or constitute an app lift.

## ADR-003  ChatGPT plan and WebSocket inference

Use ChatGPT OAuth for all model requests. Keep HTTPS only for authorization and model
discovery in the OpenAI integration. Compare the saved local transcript prefix and
request settings before continuing over the same socket. Send full input over WebSocket
whenever that comparison fails or the server loses its prefix. After a disconnect,
restart just the interrupted model request from committed context. Replace provisional
text rather than appending a second answer, and never run tools from a failed attempt.
This can spend additional plan allowance, but a network interruption need not end a
long task. See the [protocol notes](research/openai.md) for recovery and offline checks.
