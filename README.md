# DeepSeek Harness — Rust

An all-Rust implementation of the DeepSeek Harness (`dsh`) in this repository's
root Cargo workspace. It provides the same core product surfaces as the upstream
harness: a plugin/profile configuration layer, durable v4 JSONL sessions, the
agent turn/step loop with streaming and tool execution, model providers, MCP
tools, subagents, goals, plans, compaction, skills, PTY terminals, schedules,
workflow scripts, a headless runner, a Web UI/API server, a JSON-RPC SDK, and an
Agent Client Protocol server.

See [RUST_PORT.md](RUST_PORT.md) for the crate map, compatibility contracts,
verification evidence, and optional add-on notes.

## Build

```sh
cargo build --workspace
cargo test --workspace
./target/debug/dsh --version
```

Requires Rust (edition 2024). Optional host tools used by specific tools:
`bash`, `bwrap` (process sandboxing when available), `soffice`/`pdftoppm`
(document conversion/rendering), and a stdio language server for the `lsp` tool.

## Run

```sh
# One-shot task (stdout = final answer, stderr = reasoning/diagnostics)
DEEPSEEK_API_KEY=sk-... ./target/debug/dsh --profile headless "Summarize this repository"

# Machine-readable NDJSON event stream
./target/debug/dsh --profile headless --json "Reply with exactly: ok"

# Resume an existing session
./target/debug/dsh --profile headless --session-id session-... "Continue"

# Web UI + HTTP API (default http://127.0.0.1:3080)
./target/debug/dsh --profile web --port 3080 --no-open

# SDK runtime over stdio, or the Rust SDK client
./target/debug/dsh --profile sdk
./target/debug/dsh-sdk-client --dsh-home "$DSH_HOME" --prompt "hello"

# Agent Client Protocol over stdio
./target/debug/dsh --profile acp

# Interactive terminal session
./target/debug/dsh --profile tui
```

Profiles live under `$DSH_HOME/profiles/<name>/` (`$DSH_HOME` defaults to
`~/.dsh`). `dsh --profile <name> --dump-config` prints the composed row tree;
`dsh plugin --profile <name> add|remove|list ...` manages profile plugins.
Add `--patch <file.yml>` for extra patch overlays. Model routes and API keys can
be configured through environment variables (`DEEPSEEK_API_KEY`,
`DEEPSEEK_BASE_URL`), project `.env`, `$DSH_HOME/.env`, or the Web Settings page
(persisted in `$DSH_HOME/settings.json`).

## Repository layout

```
Cargo.toml        Rust workspace root (all harness code in crates/)
crates/           Rust implementation (core, config, session, llm, tools, mcp,
                  agent, server, sdk, acp, cli)
packages/ apps/   Upstream TypeScript reference implementation
python/           Upstream Python SDK reference (Rust SDK client replaces it)
snapshots/        Keyless recorded session fixtures (compatibility tests)
docs/             Upstream documentation and generated catalogs
```

The Rust runtime does not invoke Node, pnpm, or Python. The upstream
TypeScript/Python trees are retained for reference and snapshot compatibility
tests.

## License

[MIT](LICENSE)
