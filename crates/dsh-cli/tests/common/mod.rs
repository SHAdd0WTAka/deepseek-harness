//! Integration-test support: a scriptable local DeepSeek Messages SSE server
//! and helpers for driving the `dsh` binary against an isolated DSH_HOME.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

#[derive(Clone, Debug)]
pub enum Scenario {
    Text(String),
    ToolWrite,
    Goal,
    Subagent,
    Mcp,
    Compact,
    EmptyThenText,
    AuthError,
    HttpServerError,
    Question,
    Plan,
    McpResource,
    Lsp,
    ComputerUse,
    Ssh,
    Market,
    OpenAiToolWrite,
}

pub struct MockState {
    pub scenario: Scenario,
    pub requests: Mutex<Vec<Value>>,
    pub auth_headers: Mutex<Vec<String>>,
    pub opencode_sessions: Mutex<Vec<String>>,
    pub counter: AtomicUsize,
}

pub struct MockServer {
    pub base_url: String,
    pub state: Arc<MockState>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub async fn spawn_mock(scenario: Scenario) -> MockServer {
    let state = Arc::new(MockState {
        scenario,
        requests: Mutex::new(Vec::new()),
        auth_headers: Mutex::new(Vec::new()),
        opencode_sessions: Mutex::new(Vec::new()),
        counter: AtomicUsize::new(0),
    });
    let app = Router::new()
        .route("/v1/messages", post(mock_messages))
        .route("/v1/chat/completions", post(mock_openai_chat))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockServer {
        base_url: format!("http://{addr}"),
        state,
        handle,
    }
}

async fn mock_messages(
    State(state): State<Arc<MockState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let idx = state.counter.fetch_add(1, Ordering::SeqCst);
    state.requests.lock().unwrap().push(body.clone());
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        state.auth_headers.lock().unwrap().push(key.to_string());
    }
    match &state.scenario {
        Scenario::AuthError => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": {"type": "authentication_error", "message": "invalid api key"}})),
            )
                .into_response();
        }
        Scenario::HttpServerError => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": {"type": "api_error", "message": "upstream unavailable"}})),
            )
                .into_response();
        }
        _ => {}
    }
    let sse = build_sse(&state.scenario, &body, idx);
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(sse))
        .unwrap()
}

async fn mock_openai_chat(
    State(state): State<Arc<MockState>>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    state.requests.lock().unwrap().push(body.clone());
    if let Some(key) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        state.auth_headers.lock().unwrap().push(key.to_string());
    }
    if let Some(session) = headers.get("x-opencode-session").and_then(|v| v.to_str().ok()) {
        state
            .opencode_sessions
            .lock()
            .unwrap()
            .push(session.to_string());
    }
    let response_text = match &state.scenario {
        Scenario::OpenAiToolWrite => {
            let has_tool_result = body
                .get("messages")
                .and_then(Value::as_array)
                .map(|msgs| msgs.iter().any(|m| m.get("role").and_then(Value::as_str) == Some("tool")))
                .unwrap_or(false);
            if has_tool_result {
                openai_sse_text("OPENAI TOOL DONE")
            } else {
                let args = json!({"file_path": "openai.txt", "content": "from openai\n"}).to_string();
                openai_sse_tool_call("call_openai_write", "write", &args)
            }
        }
        Scenario::Text(reply) => openai_sse_text(reply),
        _ => openai_sse_text("unexpected openai scenario"),
    };
    Response::builder()
        .status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(response_text))
        .unwrap()
}

fn openai_frame(data: Value) -> String {
    format!("data: {data}\n\n")
}

fn openai_sse_text(text: &str) -> String {
    let mut s = String::new();
    s.push_str(&openai_frame(json!({
        "id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "qwen3.8-max",
        "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "opencode reasoning"}}]
    })));
    s.push_str(&openai_frame(json!({
        "id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "qwen3.8-max",
        "choices": [{"index": 0, "delta": {"content": text}}]
    })));
    s.push_str(&openai_frame(json!({
        "id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "qwen3.8-max",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}
    })));
    s.push_str("data: [DONE]\n\n");
    s
}

fn openai_sse_tool_call(id: &str, name: &str, args: &str) -> String {
    let mut s = String::new();
    let mid = args.len() / 2;
    let mut split = mid;
    while split > 0 && !args.is_char_boundary(split) {
        split -= 1;
    }
    let (first, second) = args.split_at(split);
    s.push_str(&openai_frame(json!({
        "id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "qwen3.8-max",
        "choices": [{"index": 0, "delta": {
            "role": "assistant",
            "tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": first}}]
        }}]
    })));
    s.push_str(&openai_frame(json!({
        "id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "qwen3.8-max",
        "choices": [{"index": 0, "delta": {
            "tool_calls": [{"index": 0, "function": {"arguments": second}}]
        }}]
    })));
    s.push_str(&openai_frame(json!({
        "id": "chatcmpl-mock", "object": "chat.completion.chunk", "model": "qwen3.8-max",
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 5, "total_tokens": 17}
    })));
    s.push_str("data: [DONE]\n\n");
    s
}

fn frame(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn message_start(model: &str) -> String {
    frame(
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_mock", "type": "message", "role": "assistant", "model": model,
                "content": [], "usage": {"input_tokens": 12, "output_tokens": 0}
            }
        }),
    )
}

pub fn sse_text(model: &str, text: &str) -> String {
    let mut s = message_start(model);
    s.push_str(&frame(
        "content_block_start",
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
    ));
    s.push_str(&frame(
        "content_block_delta",
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Thinking briefly."}}),
    ));
    s.push_str(&frame("content_block_stop", json!({"type": "content_block_stop", "index": 0})));
    s.push_str(&frame(
        "content_block_start",
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
    ));
    // Stream in two chunks to exercise accumulation.
    let mid = text.len() / 2;
    let mut split = mid;
    while split > 0 && !text.is_char_boundary(split) {
        split -= 1;
    }
    for part in [&text[..split], &text[split..]] {
        if part.is_empty() {
            continue;
        }
        s.push_str(&frame(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": part}}),
        ));
    }
    s.push_str(&frame(
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 1}),
    ));
    s.push_str(&frame(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
    ));
    s.push_str(&frame("message_stop", json!({"type": "message_stop"})));
    s
}

pub fn sse_tool_call(model: &str, id: &str, name: &str, args: &str) -> String {
    let mut s = message_start(model);
    s.push_str(&frame(
        "content_block_start",
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}}),
    ));
    let mid = args.len() / 2;
    let mut split = mid;
    while split > 0 && !args.is_char_boundary(split) {
        split -= 1;
    }
    for part in [&args[..split], &args[split..]] {
        if part.is_empty() {
            continue;
        }
        s.push_str(&frame(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": part}}),
        ));
    }
    s.push_str(&frame("content_block_stop", json!({"type": "content_block_stop", "index": 0})));
    s.push_str(&frame(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
    ));
    s.push_str(&frame("message_stop", json!({"type": "message_stop"})));
    s
}

pub fn sse_empty_stop(model: &str) -> String {
    let mut s = message_start(model);
    s.push_str(&frame(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 0}}),
    ));
    s.push_str(&frame("message_stop", json!({"type": "message_stop"})));
    s
}

struct LastInfo {
    tool_result: Option<(String, String)>,
    last_user_texts: String,
    all_text: String,
    has_tool_result: bool,
}

fn collect_text(blocks: &[Value]) -> String {
    let mut out = String::new();
    for b in blocks {
        if b.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(t) = b.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
    }
    out
}

fn analyze(body: &Value) -> LastInfo {
    let mut info = LastInfo {
        tool_result: None,
        last_user_texts: String::new(),
        all_text: String::new(),
        has_tool_result: false,
    };
    if let Some(sys) = body.get("system").and_then(Value::as_str) {
        info.all_text.push_str(sys);
        info.all_text.push('\n');
    }
    let messages = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut tool_names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for m in &messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let content = m.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
        info.all_text.push_str(&collect_text(&content));
        info.all_text.push('\n');
        if role == "assistant" {
            for b in &content {
                if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                    let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    tool_names.insert(id, name);
                }
            }
        }
        if role == "user" {
            let mut texts = String::new();
            for b in &content {
                match b.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            texts.push_str(t);
                        }
                    }
                    "tool_result" => {
                        info.has_tool_result = true;
                        let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                        let name = tool_names.get(id).cloned().unwrap_or_default();
                        let c = b.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
                        let text = collect_text(&c);
                        info.tool_result = Some((name, text));
                    }
                    _ => {}
                }
            }
            info.last_user_texts = texts;
        }
    }
    info
}

fn build_sse(scenario: &Scenario, body: &Value, idx: usize) -> String {
    let model = body.get("model").and_then(Value::as_str).unwrap_or("deepseek-flash");
    match scenario {
        Scenario::Text(reply) => sse_text(model, reply),
        Scenario::ToolWrite => {
            let info = analyze(body);
            if info.has_tool_result {
                sse_text(model, "SDK snapshot OK")
            } else {
                sse_tool_call(
                    model,
                    "call_write_1",
                    "write",
                    &json!({"file_path": "hello.txt", "content": "hi from rust harness\n"}).to_string(),
                )
            }
        }
        Scenario::Goal => {
            let info = analyze(body);
            if info.last_user_texts.contains("<goal_complete>") {
                return sse_text(model, "GOAL CLOSING DONE");
            }
            if info.last_user_texts.contains("<goal_round>") {
                return sse_tool_call(model, "call_get_goal", "get_goal", "{}");
            }
            if let Some((name, text)) = &info.tool_result {
                match name.as_str() {
                    "create_goal" => return sse_text(model, "GOAL READY"),
                    "get_goal" => {
                        let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
                        let goal_id = parsed
                            .pointer("/goal/id")
                            .and_then(Value::as_str)
                            .unwrap_or("goal-missing");
                        let revision = parsed
                            .pointer("/goal/revision")
                            .and_then(Value::as_u64)
                            .unwrap_or(1);
                        return sse_tool_call(
                            model,
                            "call_update_goal",
                            "update_goal",
                            &json!({"goal_id": goal_id, "revision": revision, "action": "complete"}).to_string(),
                        );
                    }
                    "update_goal" => return sse_text(model, "GOAL PROGRESS"),
                    _ => {}
                }
            }
            if info.last_user_texts.contains("Goal") || !info.has_tool_result {
                return sse_tool_call(
                    model,
                    "call_create_goal",
                    "create_goal",
                    &json!({"objective": "Verify goal rounds", "max_goal_rounds": 4}).to_string(),
                );
            }
            sse_text(model, "GOAL READY")
        }
        Scenario::Subagent => {
            let info = analyze(body);
            let is_child = info.all_text.contains("You are a subagent named");
            if is_child {
                if info.last_user_texts.contains("child-task") {
                    return sse_text(model, "CHILD RESULT 42");
                }
                return sse_text(model, "CHILD DONE");
            }
            if info.last_user_texts.contains("Subagent \"") && info.last_user_texts.contains("finished") {
                return sse_text(model, "PARENT FINAL: CHILD RESULT 42");
            }
            if info.has_tool_result {
                return sse_text(model, "waiting for child");
            }
            sse_tool_call(
                model,
                "call_subagent_1",
                "subagent",
                &json!({
                    "description": "delegate child work",
                    "name": "worker",
                    "prompt": "child-task please do the work"
                })
                .to_string(),
            )
        }
        Scenario::Mcp => {
            let info = analyze(body);
            if let Some((name, text)) = &info.tool_result {
                if name == "mcp__echo__echo" {
                    return sse_text(model, &format!("MCP OK: {text}"));
                }
            }
            sse_tool_call(
                model,
                "call_mcp_1",
                "mcp__echo__echo",
                &json!({"message": "hello"}).to_string(),
            )
        }
        Scenario::Compact => {
            let no_tools = body.get("tools").map(|t| t.as_array().map(|a| a.is_empty()).unwrap_or(false)).unwrap_or(true);
            let msgs = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
            let first_text = msgs
                .first()
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
                .map(|a| collect_text(a))
                .unwrap_or_default();
            if no_tools && msgs.len() == 1 && first_text.starts_with("Summarize the following") {
                sse_text(model, "## Summary\n- Earlier checkpoint retained.")
            } else {
                sse_text(model, "plain answer")
            }
        }
        Scenario::EmptyThenText => {
            if idx == 0 {
                sse_empty_stop(model)
            } else {
                sse_text(model, "after retry")
            }
        }
        Scenario::Question => {
            let info = analyze(body);
            if let Some((_, text)) = &info.tool_result {
                return sse_text(model, &format!("ANSWERED: {text}"));
            }
            sse_tool_call(
                model,
                "call_question_1",
                "ask_user_question",
                &json!({
                    "questions": [{
                        "id": "q1",
                        "question": "Pick one",
                        "options": [{"label": "A"}, {"label": "B"}]
                    }]
                })
                .to_string(),
            )
        }
        Scenario::Plan => {
            let info = analyze(body);
            if let Some((name, _)) = &info.tool_result {
                if name == "exit_plan_mode" {
                    return sse_text(model, "PLAN EXECUTED");
                }
            }
            if info.last_user_texts.contains("make a plan") {
                return sse_tool_call(
                    model,
                    "call_exit_plan",
                    "exit_plan_mode",
                    &json!({"plan": "# Test Plan\n\n- step one"}).to_string(),
                );
            }
            sse_text(model, "ok")
        }
        Scenario::McpResource => {
            let info = analyze(body);
            if let Some((name, text)) = &info.tool_result {
                match name.as_str() {
                    "list_mcp_resources" => {
                        return sse_tool_call(
                            model,
                            "call_read_resource",
                            "read_mcp_resource",
                            &json!({"server": "echo", "uri": "mock://info"}).to_string(),
                        );
                    }
                    "read_mcp_resource" => {
                        let ok = text.contains("resource content for mock://info");
                        return sse_text(model, if ok { "RESOURCE OK" } else { "RESOURCE BAD" });
                    }
                    _ => {}
                }
            }
            let _ = &info;
            sse_tool_call(
                model,
                "call_list_resources",
                "list_mcp_resources",
                &json!({"server": "echo"}).to_string(),
            )
        }
        Scenario::Lsp => {
            let info = analyze(body);
            if let Some((name, text)) = &info.tool_result {
                if name == "lsp" {
                    let ok = text.contains("mock hover info");
                    return sse_text(model, if ok { "LSP RESULT: OK" } else { "LSP RESULT: BAD" });
                }
            }
            sse_tool_call(
                model,
                "call_lsp_1",
                "lsp",
                &json!({"operation": "hover", "file_path": "main.rs", "line": 1, "character": 1}).to_string(),
            )
        }
        Scenario::ComputerUse => {
            let info = analyze(body);
            if let Some((name, text)) = &info.tool_result {
                if name == "cua_screenshot" {
                    let ok = text.contains("Screenshot saved");
                    return sse_text(model, if ok { "CUA OK" } else { "CUA BAD" });
                }
            }
            sse_tool_call(
                model,
                "call_cua_1",
                "cua_screenshot",
                &json!({"path": "cua-shot.png"}).to_string(),
            )
        }
        Scenario::Ssh => {
            let info = analyze(body);
            if let Some((name, text)) = &info.tool_result {
                match name.as_str() {
                    "change_host" => {
                        return sse_tool_call(
                            model,
                            "call_ssh_bash",
                            "bash",
                            &json!({"description": "Print remote marker", "command": "echo remote-ok"}).to_string(),
                        );
                    }
                    "bash" => {
                        let ok = text.contains("remote-ok");
                        let reply = if ok { "SSH OK".to_string() } else { format!("SSH BAD: {text}") };
                        return sse_text(model, &reply);
                    }
                    _ => {}
                }
            }
            sse_tool_call(
                model,
                "call_change_host",
                "change_host",
                &json!({"host": "fake"}).to_string(),
            )
        }
        Scenario::Market => {
            let info = analyze(body);
            if let Some((name, text)) = &info.tool_result {
                match name.as_str() {
                    "plugin_market" if text.contains("@acme/demo") && !text.contains("application") => {
                        return sse_tool_call(
                            model,
                            "call_market_install",
                            "plugin_market",
                            &json!({"action": "install", "package": "@acme/demo"}).to_string(),
                        );
                    }
                    "plugin_market" => {
                        let ok = text.contains("restart-required") || text.contains("@acme/demo");
                        return sse_text(model, if ok { "MARKET OK" } else { "MARKET BAD" });
                    }
                    _ => {}
                }
            }
            sse_tool_call(
                model,
                "call_market_search",
                "plugin_market",
                &json!({"action": "search", "query": "demo"}).to_string(),
            )
        }
        Scenario::AuthError | Scenario::HttpServerError | Scenario::OpenAiToolWrite => {
            sse_text(model, "unreachable")
        }
    }
}

pub fn dsh_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dsh"))
}

pub struct RunOutput {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub async fn run_dsh(
    args: &[&str],
    envs: &[(&str, String)],
    cwd: &Path,
    stdin_data: Option<&str>,
) -> RunOutput {
    let mut cmd = tokio::process::Command::new(dsh_bin());
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("DSH_HOME")
        .env_remove("DSH_PERMISSION_MODE")
        .env_remove("DSH_MODEL")
        .env_remove("DSH_PROVIDER")
        .env("DSH_RETRY_DELAY_MS", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn dsh");
    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(data.as_bytes()).await;
        }
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("dsh timed out")
        .expect("wait dsh");
    RunOutput {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    }
}

pub fn env_for(home: &Path, mock_url: &str) -> Vec<(String, String)> {
    vec![
        ("DSH_HOME".to_string(), home.to_string_lossy().to_string()),
        ("DEEPSEEK_API_KEY".to_string(), "test-key".to_string()),
        ("DEEPSEEK_BASE_URL".to_string(), mock_url.to_string()),
    ]
}

pub fn parse_jsonl(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).unwrap_or_else(|e| panic!("invalid JSON line {l:?}: {e}")))
        .collect()
}

pub fn find_session_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.file_name().map(|n| n.to_string_lossy().starts_with("session")).unwrap_or(false) {
                out.push(p);
            }
        }
    }
    walk(root, &mut out);
    out
}
