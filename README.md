# DeepSeek Harness — Rust

An **all-Rust implementation** of the DeepSeek Harness (`dsh`). The former
TypeScript/Python trees have been removed from the working tree; only Rust
runtime code remains (plus markdown docs/skill instructions and JSON/JSONL
compatibility fixtures). Upstream history is preserved in git (parent commit
`5cbf6b8d61`).

The workspace implements the full harness surface:

- Plugin/profile composition from `$DSH_HOME/profiles/<name>/` + `--patch`
  overlays (`cordis.patch.yml`, `!!js` subset), `--dump-config`,
  `--dump-config-schema`, `dsh plugin ...`.
- Durable v4 JSONL sessions (create/resume/fork/export, projections, surface
  replace/compaction); all 338 recorded v4 snapshot logs parse in tests.
- Agent loop: inbox/turn/step lifecycle, system prompt sections, runtime/skill/
  time context, streaming, retries, tool pipeline, subagents, goal continuation
  rounds, compaction, `/compact`, `/permission`, `/plan`, `/goal` commands.
- Providers: DeepSeek Messages API SSE (thinking, tool calls, errors, usage),
  OpenAI-compatible routes, built-in `opencode-go` / `opencode` routes (OpenCode
  inference gateway), model catalog, account-auth route.
- Tools: bash + background jobs + output spill + bubblewrap confinement,
  read/write/edit/apply_patch/read_image, glob/grep, web_fetch/web_search, todo,
  goals, plan review, skills, present, session query tools, MCP tools/resources,
  subagent control, PTY terminals, document conversion/recalc/render (LibreOffice),
  schedules, plugin manager + marketplace, runtime inspection, LSP, browser-use
  (CDP + stagehand aliases), computer-use (X11), SSH execution hosts + remote
  files, IM connectors (Feishu/WeCom/DingTalk/Slack/Discord/generic) with durable
  message store, workflow + `run_code` via an embedded Rust JavaScript engine
  (Boa).
- Interfaces: `dsh` launcher, headless runner (`--json`, `--session-id`),
  server-rendered Web UI + REST/SSE API (no client JS), SDK JSON-RPC server +
  Rust `SdkClient`/`dsh-sdk-client`, ACP v1 server, interactive TUI, Rust
  desktop launcher (`dsh-desktop`).
- Observability/account: OTLP/HTTP JSON telemetry exporter, OAuth device flow
  (`dsh account login|status|logout`).

See [RUST_PORT.md](RUST_PORT.md) for the crate map, configuration keys,
compatibility contracts, and verification evidence.

## Build and verify

```sh
cargo build --workspace
cargo test --workspace
cargo run --locked -p dsh-cli --bin dsh-verify   # build + tests + rust-only probe
```

Requires Rust (edition 2024). Optional host tools used by specific tools:
`bash`, `bwrap`, `chromium`, `xdotool`/`scrot`, `ssh`, `soffice`/`pdftoppm`, and a
stdio language server for the `lsp` tool.

## Run

```sh
# One-shot task (stdout = final answer, stderr = reasoning/diagnostics)
DEEPSEEK_API_KEY=sk-... ./target/debug/dsh --profile headless "Summarize this repository"

# Use an existing OpenCode Go / OpenCode credential instead of DeepSeek
# (auto-reads OpenCode's local credential store; or set OPENCODE_API_KEY)
./target/debug/dsh --profile headless --provider opencode-go --model qwen3.8-max "Summarize this repository"

# NDJSON event stream; resume an existing session
./target/debug/dsh --profile headless --json "Reply with exactly: ok"
./target/debug/dsh --profile headless --session-id session-... "Continue"

# Web UI + API (http://127.0.0.1:3080)
./target/debug/dsh --profile web --port 3080 --no-open

# Desktop shell (embedded server + app window; --no-window for headless serve)
./target/debug/dsh-desktop --port 0 --no-window

# SDK runtime/client and ACP runtime over stdio
./target/debug/dsh --profile sdk
./target/debug/dsh-sdk-client --dsh-home "$DSH_HOME" --prompt "hello"
./target/debug/dsh --profile acp

# Interactive terminal session
./target/debug/dsh --profile tui

# Account sign-in
./target/debug/dsh account login
./target/debug/dsh account status
```

## Configuration (`$DSH_HOME/settings.json`)

Besides model/provider settings (`model`, `providers`) and policy settings
(`permission_mode`, `approval_policy`), the Rust harness reads:

- OpenCode credentials for `opencode-go` / `opencode`: `OPENCODE_API_KEY` env,
  `$DSH_HOME/.env`, or OpenCode's local read-only credential store
  (`$XDG_DATA_HOME/opencode/opencode.db` active credential, legacy `auth.json`);
  `DSH_OPENCODE_DB` can point at a specific database. Provider routes default
  to `https://opencode.ai/inference/openai/v1` (OpenAI protocol), send the
  `opencode-go/<model>` / `opencode/<model>` wire id and the
  `x-opencode-session` header.
- `mcp_servers` — stdio MCP servers `{command, args, env, cwd}`
- `lsp_servers` — per-extension/language stdio LSP servers `{command, args, env}` (or `DSH_LSP_SERVER`)
- `ssh_hosts` — `{host, port, user, identity_file, cwd}` execution hosts
- `telemetry` — `{enabled, endpoint, service_name, headers}` OTLP/HTTP JSON span export
- `im_connectors` — `{kind, webhook_url, secret, label}` (feishu/lark, wecom, dingtalk, slack, discord, generic)
- `account` — `{device_authorization_endpoint, token_endpoint, client_id, scope, api_base_url}`
- `plugin_market_url` — registry base URL for `plugin_market` (or `DSH_PLUGIN_MARKET_URL`)

Profiles, patches, plugins and sessions live under `$DSH_HOME` (default `~/.dsh`).

## License

[MIT](LICENSE)
