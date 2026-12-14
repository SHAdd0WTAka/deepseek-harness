# DeepSeek Harness — Rust Implementation

This repository is an **all-Rust** DeepSeek Harness. The original TypeScript
(`packages/`, `apps/`, `vendor/`, `scripts/`, `website/`, `benchmarks/`, root
Node tooling) and Python (`python/`) trees were removed from the working tree;
the upstream commit remains in git history (`5cbf6b8d61`). The only non-Rust
contents are markdown documentation/skill instructions, data fixtures
(`snapshots/**/*.jsonl|md|json`), `Cargo.toml`/`Cargo.lock`, `.gitignore`,
`LICENSE`, and `THIRD_PARTY_NOTICES.md`. There are **zero** `.ts`, `.tsx`, `.js`,
`.mjs`, `.cjs`, `.py`, `.sh`, `.c`, `.cc`, or `.cpp` source files in the working
tree (`dsh-verify` enforces this).

## Verify

```sh
cargo build --workspace
cargo test --workspace            # 58 tests
cargo run --locked -p dsh-cli --bin dsh-verify
```

`dsh-verify` runs `cargo build --workspace --locked`,
`cargo test --workspace --locked`, probes the CLI in a sanitized environment
(`PATH=/usr/bin:/bin`, no Node/Python), checks `ldd` gives no JS/Python runtime
linkage, and scans the repository for non-Rust source files.

Latest result: **58 passed, 0 failed**; `OK: Rust harness verified`.

## Crate map

| Crate | Responsibility |
|---|---|
| `dsh-core` | Messages/content blocks, streaming chunks/usage, session events/header, tool schema/context, `SessionBridge`, `SubagentControl`, `ToolInvoker`, errors, cancellation, event bus |
| `dsh-config` | `$DSH_HOME`, profiles/bundles, `cordis.patch.yml` + `--patch` YAML subsets with `!!js` evaluation, settings, `.env`/credentials, OpenCode Go/OpenCode credential discovery (read-only SQLite `opencode.db` / legacy `auth.json`), plugin manifest commands |
| `dsh-session` | v4 JSONL persistence (`session.v4.jsonl`), upstream path encoding, store/list/open/fork/export, model-history and surface projection, recorded snapshot reader |
| `dsh-llm` | DeepSeek Messages API adapter (`/v1/messages` SSE, thinking, tool calls, error classes), OpenAI-compatible adapter, built-in `opencode-go`/`opencode` routes (model prefixing + `x-opencode-session`), SSE framing, route registry, model catalog, account auth route |
| `dsh-js` | Embedded Boa JavaScript engine (pure Rust) with harness hooks: `agent`, `pipeline`, `parallel`, `phase`, `log`, `args`, `tools.<name>()`, `inspect` |
| `dsh-tools` | Tool registry/pipeline and all built-in tools (details below); runtime services for jobs, questions, approvals, skills, MCP, terminals, schedules, browser, computer-use, SSH, IM, marketplace |
| `dsh-mcp` | stdio MCP client: initialize, tools/list, tools/call adapters (`mcp__server__tool`), resources list/templates/read, stderr capture |
| `dsh-browser` | CDP browser provider: launches managed headless Chromium, navigate/evaluate/screenshot/tabs |
| `dsh-computer-use` | X11 desktop provider using `xdotool`, `scrot`/ImageMagick `import` |
| `dsh-ssh` | OpenSSH remote execution hosts: remote command exec, file read/write, listing |
| `dsh-telemetry` | OTLP/HTTP JSON span exporter |
| `dsh-connectors` | IM webhook connectors (Feishu/Lark, WeCom, DingTalk, Slack, Discord, generic), durable message store, file sending |
| `dsh-account` | OAuth device-flow login/poll/refresh, `$DSH_HOME/account.json` (0600), status/logout |
| `dsh-market` | Plugin registry search/install, profile manifest + artifact records |
| `dsh-office` | LibreOffice (`soffice`) conversion/recalculation and `pdftoppm` rendering |
| `dsh-agent` | Concrete agent loop, retries, tool execution, goal rounds, compaction, slash commands, subagents, job notices, scheduler delivery, telemetry wiring |
| `dsh-server` | Axum Web server: REST API, SSE stream, server-rendered HTML UI (forms, inline CSS, **no client JS**) |
| `dsh-sdk` | Newline JSON-RPC SDK server (`initialize`, `session/prompt|query|resume|wait`, working-directory get/set, `shutdown`, notifications, approvals, user questions, subagent events) + Rust `SdkClient` and `dsh-sdk-client` |
| `dsh-acp` | ACP v1 stdio server (`initialize`, `authenticate`, `session/new|list|resume|close|set_config_option|prompt|cancel`, `session/update`) |
| `dsh-desktop` | Rust desktop launcher: embeds Web server and opens Chromium `--app`/default browser (`--no-window` headless mode) |
| `dsh-cli` | `dsh` launcher, profiles, `plugin`, `account` commands, config dumps, headless runner, Web/SDK/ACP/TUI dispatch, `dsh-verify`, test support binaries (`dsh-mock-mcp`, `dsh-mock-lsp`) |

## Built-in tools

`bash` (fresh shell, background jobs/promotion on timeout, spill files,
bubblewrap confinement for `workspace-write`/`read-only`), `job_list/output/kill`,
`read`, `write`, `edit`, `apply_patch`, `read_image`, `glob`, `grep`,
`web_fetch`, `web_search`, `todo_write`, `create_goal`, `get_goal`, `update_goal`,
`exit_plan_mode`, `skill`, `ask_user_question`, `present`, `list_session`,
`list_workspace`, `session_search`, `session_event_read/search`,
`list_mcp_resources`, `list_mcp_resource_templates`, `read_mcp_resource`,
`subagent`, `list_agents`, `send_message`, `wait_agent`, `interrupt_agent`,
`terminal_open/send/read/list/close/signal`, `document_convert/recalculate/render`,
`workflow`, `run_code`, `schedule_create/list/view/edit`, `plugin_manager`,
`plugin_market`, `cordis_inspect`, `load_workspace_dependencies`, `lsp`,
`cua_screenshot/click/move/type/key/scroll/windows`, `browser_navigate/evaluate/
screenshot/tabs`, `stagehand_navigate/screenshot/observe/extract/act/tabs`,
`list_host`, `change_host`, `im_send/reply/history/read/members/send_file/
read_file/read_image`.

## Compatibility evidence

- **Sessions**: parses all 338 recorded `snapshots/**/session.v4.jsonl` files and
  derives model histories (`snapshot_compat_tests::parses_all_recorded_v4_snapshot_logs`).
- **CLI/headless** (17 e2e tests in `crates/dsh-cli/tests/cli_e2e.rs`): JSON
  projection, stdin tasks, tool write roundtrip, resume, retry on empty
  response, structured errors, goals, subagents, MCP tools/resources, LSP, SSH
  hosts, plugin market, browser/computer-use (Xvfb), account OAuth + LLM route,
  OpenCode Go provider credential DB + OpenAI wire/tool-call roundtrip, config
  patch/dump/plugin commands, skills, missing credentials.
- **SDK** (8 tests): initialize/prompt/events, commands (`/permission`, `/plan`,
  `/compact`), `/goal` rounds, user-question bridge, resume across processes,
  working directory, invalid inputs, Rust client binary.
- **Web** (3 tests): server-rendered UI, REST API, tool prompt, file containment,
  settings persistence/model switch, questions/approvals endpoints, OTLP
  telemetry export.
- **ACP** (1 test), **Tools** (9 tests: fs, bash/jobs, bubblewrap confinement,
  PTY terminals, workflow/`run_code` Boa engine, browser CDP, schedules, session
  search), **MCP** mock tool/resources, **Connectors** webhook/store test,
  **Office** HTML→PDF conversion + render, **Desktop** binary e2e, **JS** engine
  tests, **SSH** argv/quote tests, **Account/Market/Telemetry** integration
  coverage.

## Architecture compatibility

- Session JSONL v4 headers/events, path encoding (`encodeSegment`, `projectKey`),
  surface append/replace, projections.
- `cordis.patch.yml` row override/insert semantics, `!!js` expressions for
  `dshHomePath`, `process.env`, `process.cwd`, profile context checks.
- DeepSeek Messages wire (`POST {baseURL}/v1/messages`, `x-api-key`,
  `anthropic-version: 2023-06-01`), SSE events, thinking/tool-use deltas,
  usage, error classification and retry events.
- Headless NDJSON (`session`, `status` phases, `thinking`, `text`, `tool_call`,
  `tool_result`, `final`) and SDK JSON-RPC field names/notifications.
- Server-rendered Web UI: HTML forms post to `/ui/*` and redirect; JSON API
  remains under `/api/*`; no JavaScript is served or required.
- OpenCode Go/OpenCode provider: built-in OpenAI-compatible routes read the
  active credential from OpenCode's read-only local SQLite store (or legacy
  `auth.json`, `OPENCODE_API_KEY`, or a profile `.env`), prefix model ids
  (`opencode-go/<model>`), and send `x-opencode-session`. Verified by CLI e2e
  (credential DB + OpenAI SSE tool-call roundtrip) and a live headless run
  against `opencode.ai` without any DeepSeek credential.
