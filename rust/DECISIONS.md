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
