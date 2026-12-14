# AGENTS.md — DeepSeek Harness (Rust)

This repository is an all-Rust implementation of DeepSeek Harness. The root
Cargo workspace (`Cargo.toml`, `crates/`) is the authoritative runtime; there is
no Node, pnpm, or Python source code in the working tree.

## Layout

- `crates/dsh-core` — messages, stream chunks, session events, tool context,
  session/subagent/invoker seams, errors, cancellation, event bus
- `crates/dsh-config` — `$DSH_HOME`, profiles, YAML patch overlays, settings,
  credentials, plugin manifest helpers
- `crates/dsh-session` — v4 JSONL sessions, projections, fork/resume/export
- `crates/dsh-llm` — DeepSeek Messages API + OpenAI-compatible adapters,
  retries, model catalog, account route
- `crates/dsh-js` — Boa JavaScript engine runtime for workflow and `run_code`
- `crates/dsh-tools` — tool registry, bash/jobs, bubblewrap sandbox, files,
  search, web, todo/goals/plan/skills, MCP resources, subagents, PTY terminals,
  browser/computer-use, SSH hosts, IM connectors, schedules, workflow/run_code,
  plugin manager/market, LSP, document tools, session query
- `crates/dsh-mcp` — stdio MCP client (tools/resources)
- `crates/dsh-browser` — CDP browser provider
- `crates/dsh-computer-use` — X11 computer-use provider (`xdotool`, `scrot`)
- `crates/dsh-ssh` — OpenSSH remote execution hosts
- `crates/dsh-telemetry` — OTLP/HTTP JSON span exporter
- `crates/dsh-connectors` — IM webhook connectors + durable message store
- `crates/dsh-account` — OAuth device-flow sign-in + token store
- `crates/dsh-market` — plugin marketplace client
- `crates/dsh-office` — LibreOffice/pdftoppm document service
- `crates/dsh-agent` — concrete agent loop, compaction, goals, subagents,
  scheduler delivery, telemetry wiring
- `crates/dsh-server` — Axum Web API + server-rendered HTML UI (no JS)
- `crates/dsh-sdk` — JSON-RPC stdio SDK server + Rust `SdkClient`/CLI
- `crates/dsh-acp` — Agent Client Protocol v1 stdio server
- `crates/dsh-desktop` — Rust desktop launcher (embedded Web server + app window)
- `crates/dsh-cli` — `dsh` launcher/profiles/headless/web/sdk/acp/tui, `dsh-sdk-client`,
  `dsh-mock-mcp`, `dsh-mock-lsp`, `dsh-verify`
- `snapshots/` — keyless recorded `session.v4.jsonl` compatibility fixtures
  (data only; no code)
- `.agents/skills/` — markdown skill instructions for the skill catalog

## Commands

```sh
cargo build --workspace
cargo test --workspace
cargo run --locked -p dsh-cli --bin dsh-verify   # build + test + Rust-only probe
./target/debug/dsh --profile headless "task"
./target/debug/dsh --profile web --port 3080 --no-open
./target/debug/dsh-desktop --port 0 --no-window
```

## Rules

- Keep all runtime code in Rust. Do not add TypeScript/JavaScript/Python source
  files; the Web UI is server-rendered HTML from Rust.
- Preserve v4 session JSONL compatibility and run `cargo test --workspace`
  after changes. `dsh-session` parses every recorded v4 snapshot fixture.
- Keep API/CLI field names compatible with upstream contracts documented in
  `RUST_PORT.md`.
- Files end with exactly one trailing newline.
