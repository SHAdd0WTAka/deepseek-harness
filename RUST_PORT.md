# DeepSeek Harness — Rust Rewrite

This repository ships an **all-Rust implementation** of the DeepSeek Harness in the
root Cargo workspace (`Cargo.toml`, `crates/`). The runtime binary is `dsh`
(`crates/dsh-cli/src/main.rs`), plus the Rust SDK client `dsh-sdk-client`.

The original TypeScript/Python trees (`packages/`, `apps/`, `vendor/`, `python/`,
`snapshots/`, `docs/`) are kept as upstream reference material and compatibility
fixtures. The Rust runtime does not invoke Node, pnpm, or Python.

## Build and test

```sh
cargo build --workspace
cargo test --workspace
./target/debug/dsh --version
./target/debug/dsh --profile headless "Reply with exactly: ok"
./target/debug/dsh --profile web --port 3080 --no-open
./target/debug/dsh --profile sdk          # JSON-RPC over stdio
./target/debug/dsh --profile acp          # Agent Client Protocol over stdio
./scripts/verify-rust-runtime.sh          # build + tests + rust-only runtime probe
```

## Crate map

| Crate | Responsibility |
|---|---|
| `dsh-core` | Provider-neutral content blocks/messages, streaming chunks, token usage, session events/header, tool schema/context, session bridge, subagent control, tool invoker, errors, cancellation, event bus |
| `dsh-config` | `$DSH_HOME` paths, profiles/bundles, `cordis.patch.yml` + `--patch` overlays, YAML subset parser/serializer (`!!js` subset), settings, `.env`/credentials resolution, plugin manifest management |
| `dsh-session` | Append-only v4 JSONL session persistence (`session.v4.jsonl`), path encoding, generation selection, store/list/open/fork/export, model-history projection, surface replace/compaction, projections, recorded snapshot reader |
| `dsh-llm` | DeepSeek Messages API adapter (`/v1/messages` SSE, thinking, tool calls, refusal/retry classification), OpenAI-compatible adapter, SSE framing, route registry, model catalog, non-streaming completion for titles/compaction |
| `dsh-tools` | Tool registry/execution pipeline, bash+jobs (foreground, background, promotion on timeout, spill files), bubblewrap sandbox wrapper, filesystem tools (`read/write/edit/apply_patch/read_image`), `glob`/`grep`, `web_fetch`/`web_search`, todo, goals, plan review, skills, ask-user, present, session query tools, MCP resource tools, subagent control tools, PTY terminals, document tools via host LibreOffice, workflow + run_code interpreters, schedule tools, plugin manager, runtime inspection, LSP stdio client |
| `dsh-mcp` | Stdio MCP client: initialize handshake, tools/list, tools/call adapters (`mcp__<server>__<tool>`), resources/list, resource templates, resources/read, stderr capture |
| `dsh-agent` | Concrete agent loop: inbox/turn/step lifecycle, system prompt sections, runtime/skill/time context, streaming attempts, retries, tool call/result settlement, goal continuation rounds, compaction, slash commands (`/compact`, `/permission`, `/plan`, `/goal`), subagent spawn/fork/control, background job completion notices, scheduler delivery |
| `dsh-server` | Axum Web server + embedded single-page UI; REST API for health/settings/providers/models/tools/sessions/prompt/cancel/fork/files/questions/approvals + per-session SSE event stream |
| `dsh-sdk` | Newline-delimited JSON-RPC 2.0 stdio SDK server (`initialize`, `session/prompt`, `session/query`, `session/resume`, `session/wait`, working-directory get/set, `shutdown`, notifications, approvals, user questions, subagent events) + Rust `SdkClient` library/CLI |
| `dsh-acp` | Agent Client Protocol v1 stdio server (`initialize`, `authenticate`, `session/new`, `list`, `resume`, `close`, `set_config_option`, `prompt`, `cancel`, `session/update` notifications) |
| `dsh-cli` | `dsh` launcher, profile boot, config dumps, `plugin` command, headless runner (`--json`, `--session-id`, permission/approval/add-dir), Web/SDK/ACP/TUI dispatch, interactive REPL |

## Compatible contracts

- **Session format**: v4 JSONL headers/events, `session.v4.jsonl` generation paths,
  upstream path encoding (`encodeSegment`, `projectKey`), surface append/replace
  operations, and projections. The test
  `snapshot_compat_tests::parses_all_recorded_v4_snapshot_logs` parses **all 338
  recorded `snapshots/**/session.v4.jsonl` logs** in the repository and derives
  their model histories.
- **Config**: `$DSH_HOME/profiles/<name>/cordis.patch.yml`, ordered `--patch`
  overlays, row override/insert semantics, `dsh --dump-config`,
  `--dump-default-config`, `--dump-config-schema`, `dsh plugin ...`.
- **DeepSeek Messages wire**: `POST {baseURL}/v1/messages`, `x-api-key`,
  `anthropic-version: 2023-06-01`, streaming SSE, thinking blocks, tool-use/input
  JSON deltas, usage accounting, HTTP/stream error classification, retry policy.
- **Headless JSON stream**: opening `session`, `status` phases, `thinking`, `text`,
  `tool_call`, `tool_result`, closing `final {sessionId, reason, text}`.
- **SDK wire**: newline-delimited JSON-RPC frames, upstream payload field names
  (`contentBlocks`, `timeZone`, `maxTokens`, `reasoningEffort`, `approvalRequests`,
  `capabilities.userQuestions`, `messageId`, `session.event`, `session.status`,
  `session.query.completed`, `subagent.started`, `subagent.finished`).
- **ACP wire**: Content-Length JSON-RPC, standard `session/update` notifications.

## Verification evidence

Latest full run (saved under `/tmp/opencode/rust-port/`):

- `cargo build --workspace --locked`: exit 0, no warnings.
- `cargo test --workspace --locked`: **43 tests, 0 failed**, including:
  - `crates/dsh-cli/tests/cli_e2e.rs`: headless JSON projection, stdin task,
    write-tool round trip, resume, retry on empty response, structured auth error
    exit, goal continuation rounds, subagent delegation + completion notice, MCP
    tool discovery/call, MCP resource list/read, LSP hover through a stdio
    language server, config dump/schema/plugin commands, patch persona prefix,
    missing credential error, skill catalog + session state.
  - `crates/dsh-cli/tests/sdk_e2e.rs`: initialize/prompt/tool/event stream,
    commands (`/permission`, `/plan`, `/compact`), goal rounds via `/goal`,
    user-question bridge, persisted session resume across processes, working
    directory get/set, invalid input rejection, SDK client binary.
  - `crates/dsh-cli/tests/web_e2e.rs`: HTML/JS/CSS assets, health, tools, session
    create/detail/list/delete conflict, prompt + tool write + file browser,
    workspace containment, settings persistence/model switch, question/approval
    endpoints.
  - `crates/dsh-cli/tests/acp_e2e.rs`: initialize, session/new, config option,
    prompt + `session/update`, session/list, close, unknown method.
  - `crates/dsh-tools/src/lib.rs`: filesystem round trip, bash/jobs, bubblewrap
    workspace-write/read-only confinement, PTY terminal tools, workflow script
    (`pipeline`/`parallel`/`phase`/`log`/`args`), `run_code` tool invocation +
    `inspect`, schedule tools, session search/list tools.
  - `crates/dsh-session`: path encoding, surface replace, create/append/derive,
    all recorded v4 snapshots.
- `scripts/verify-rust-runtime.sh`: sanitized-env CLI probes with only system
  `/usr/bin:/bin` on PATH and `ldd` check confirming no Node/Python linkage.

## Optional upstream add-ons

The core product profiles (`headless`, `web`, `sdk`, `sdk-minimal`,
`sdk-preset`, `acp`, interactive/TUI) and the base tool composition are
implemented in Rust. The following optional upstream add-on packages are not
reproduced as separate Rust crates because they depend on external services,
platform-specific native UI stacks, or Node-only runtimes; their protocol seams
are represented by Rust equivalents where applicable:

- Native computer-use / browser-use drivers and Electron desktop shell (the Web
  UI is served by the Rust server and works in any browser).
- IM connectors (Feishu/WeCom/DingTalk/Tencent Meeting/Notion/etc.) and OAuth
  account sign-in / plugin-market flows.
- Remote SSH execution hosts (`dsh-ssh`) and OTel telemetry exporters.
- Office Kit sidecars (document tools use a host `soffice`/`pdftoppm` when
  installed and return `OFFICE_UNAVAILABLE` otherwise).
- The workflow/PTC script runtime is a Rust JavaScript-subset interpreter
  supporting the documented orchestration hooks (`agent`, `pipeline`, `parallel`,
  `phase`, `log`, `args`, `tools.<name>`, `inspect`) rather than a full Node/V8
  sandbox; TS type annotations are stripped conservatively.
