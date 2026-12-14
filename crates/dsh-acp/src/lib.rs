//! Automation-only Agent Client Protocol (ACP) v1 server over newline-delimited
//! JSON-RPC stdio. Supports initialize, authenticate, session/new, session/list,
//! session/resume, session/close, session/set_config_option, session/prompt,
//! session/cancel, and semantic session/update notifications.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Duration;

use dsh_agent::HarnessRuntime;
use dsh_config::RuntimeConfig;
use dsh_core::{ContentBlock, HarnessError, Message, Result, SessionBridge, SurfaceOp, SessionEventInput, random_id};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify};

const PROTOCOL_VERSION: u64 = 1;

#[derive(Clone)]
struct FrameWriter {
    out: Arc<Mutex<tokio::io::Stdout>>,
}

impl FrameWriter {
    fn new() -> Self {
        Self {
            out: Arc::new(Mutex::new(tokio::io::stdout())),
        }
    }
    async fn send(&self, frame: &Value) {
        let mut out = self.out.lock().await;
        let line = serde_json::to_string(frame).unwrap_or_else(|_| "{}".into());
        let _ = out.write_all(line.as_bytes()).await;
        let _ = out.write_all(b"\n").await;
        let _ = out.flush().await;
    }
    async fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await;
    }
}

struct AcpState {
    runtime: Arc<HarnessRuntime>,
    writer: FrameWriter,
    sessions: Mutex<HashSet<String>>,
    shutdown: Notify,
}

struct RpcErr {
    code: i64,
    message: String,
}

impl RpcErr {
    fn internal(msg: impl Into<String>) -> Self {
        Self { code: -32603, message: msg.into() }
    }
    fn invalid(msg: impl Into<String>) -> Self {
        Self { code: -32602, message: msg.into() }
    }
    fn not_found(method: &str) -> Self {
        Self { code: -32601, message: format!("method not found: {method}") }
    }
}

impl From<HarnessError> for RpcErr {
    fn from(e: HarnessError) -> Self {
        Self::internal(e.message)
    }
}

fn config_options(provider: &str, model: &str, effort: &str) -> Vec<Value> {
    vec![
        json!({
            "id": "model",
            "name": "Model",
            "type": "select",
            "currentValue": format!("{provider}/{model}"),
            "options": [
                {"value": format!("{provider}/deepseek-flash"), "name": "deepseek-flash"},
                {"value": format!("{provider}/deepseek-v4-flash"), "name": "deepseek-v4-flash"},
                {"value": format!("{provider}/deepseek-v4-pro"), "name": "deepseek-v4-pro"},
                {"value": format!("{provider}/{model}"), "name": model},
            ],
        }),
        json!({
            "id": "reasoning_effort",
            "name": "Reasoning effort",
            "type": "select",
            "currentValue": effort,
            "options": [
                {"value": "off", "name": "off"},
                {"value": "low", "name": "low"},
                {"value": "high", "name": "high"},
                {"value": "max", "name": "max"},
            ],
        }),
    ]
}

async fn handle_request(state: Arc<AcpState>, method: String, params: Value) -> std::result::Result<Value, RpcErr> {
    match method.as_str() {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentCapabilities": {
                "loadSession": false,
                "promptCapabilities": {"image": true, "audio": false, "embeddedContext": false},
                "mcpCapabilities": {"http": false, "sse": false},
                "sessionCapabilities": {"list": {}, "resume": {}, "close": {}},
            },
            "agentInfo": {
                "name": "deepseek-harness-acp",
                "title": "DeepSeek Harness (Rust)",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "authMethods": [],
        })),
        "authenticate" => Ok(json!({})),
        "session/new" => {
            let obj = params.as_object().ok_or_else(|| RpcErr::invalid("params must be an object"))?;
            let cwd_str = obj
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcErr::invalid("session/new requires an absolute cwd"))?;
            let cwd = PathBuf::from(cwd_str);
            if !cwd.is_absolute() || !cwd.is_dir() {
                return Err(RpcErr::invalid(format!("cwd \"{cwd_str}\" must be an existing absolute directory")));
            }
            let cfg = &state.runtime.config;
            let agent = state
                .runtime
                .create_agent(dsh_agent::CreateAgentOptions {
                    session_id: None,
                    cwd: Some(std::fs::canonicalize(&cwd).unwrap_or(cwd)),
                    name: None,
                    description: None,
                    provider: Some(cfg.model.provider.clone()),
                    model: Some(cfg.model.model.clone()),
                    reasoning_effort: Some(cfg.model.reasoning_effort.clone()),
                    max_tokens: None,
                    permission_mode: None,
                    approval_policy: None,
                    parent: None,
                    origin: None,
                    delegation_depth: 0,
                })
                .await?;
            state.sessions.lock().await.insert(agent.session_id.clone());
            Ok(json!({
                "sessionId": agent.session_id,
                "configOptions": config_options(
                    &agent.current_provider(),
                    &agent.current_model(),
                    agent.current_effort().as_deref().unwrap_or(&cfg.model.reasoning_effort),
                ),
            }))
        }
        "session/list" => {
            let obj = params.as_object();
            let cwd_filter = obj.and_then(|o| o.get("cwd")).and_then(Value::as_str);
            let list = state.runtime.list_sessions()?;
            let mut sessions: Vec<Value> = list
                .into_iter()
                .filter(|s| s.origin.as_deref() != Some("subagent"))
                .filter(|s| match cwd_filter {
                    Some(c) => s.cwd.as_deref() == Some(c),
                    None => true,
                })
                .map(|s| json!({
                    "sessionId": s.id,
                    "cwd": s.cwd,
                    "title": s.title,
                    "updatedAt": s.updated_at,
                }))
                .collect();
            // Merge live agents not yet listed.
            for agent in state.runtime.live_agents() {
                if agent.depth > 0 {
                    continue;
                }
                if !sessions.iter().any(|v| v.get("sessionId").and_then(Value::as_str) == Some(agent.session_id.as_str())) {
                    sessions.push(json!({
                        "sessionId": agent.session_id,
                        "cwd": agent.cwd_string(),
                        "title": Value::Null,
                        "updatedAt": 0,
                    }));
                }
            }
            Ok(json!({"sessions": sessions, "nextCursor": Value::Null}))
        }
        "session/resume" => {
            let obj = params.as_object().ok_or_else(|| RpcErr::invalid("params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcErr::invalid("sessionId is required"))?;
            let cfg = &state.runtime.config;
            let agent = state
                .runtime
                .resume_agent(
                    session_id,
                    Some(cfg.model.provider.clone()),
                    Some(cfg.model.model.clone()),
                    Some(cfg.model.reasoning_effort.clone()),
                    None,
                    None,
                )
                .await?;
            let cwd_check = obj.get("cwd").and_then(Value::as_str);
            if let Some(expected) = cwd_check {
                let actual = agent.cwd_string();
                let expected_real = std::fs::canonicalize(expected)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| expected.to_string());
                if actual != expected_real && actual != expected {
                    state.runtime.unregister_agent(session_id);
                    return Err(RpcErr::invalid(format!(
                        "session \"{session_id}\" belongs to workspace \"{actual}\", not \"{expected}\""
                    )));
                }
            }
            state.sessions.lock().await.insert(agent.session_id.clone());
            Ok(json!({
                "sessionId": agent.session_id,
                "configOptions": config_options(
                    &agent.current_provider(),
                    &agent.current_model(),
                    agent.current_effort().as_deref().unwrap_or(&cfg.model.reasoning_effort),
                ),
            }))
        }
        "session/close" => {
            let obj = params.as_object().ok_or_else(|| RpcErr::invalid("params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcErr::invalid("sessionId is required"))?;
            if let Some(agent) = state.runtime.get_agent(session_id) {
                agent.cancel_turn("user").await;
                agent.handle.flush().await;
                state.runtime.unregister_agent(session_id);
            }
            state.sessions.lock().await.remove(session_id);
            Ok(json!({}))
        }
        "session/set_config_option" => {
            let obj = params.as_object().ok_or_else(|| RpcErr::invalid("params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcErr::invalid("sessionId is required"))?;
            let config_id = obj
                .get("configId")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcErr::invalid("configId is required"))?;
            let value = obj
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcErr::invalid("value must be a string"))?;
            let agent = state
                .runtime
                .get_agent(session_id)
                .ok_or_else(|| RpcErr::invalid(format!("unknown session \"{session_id}\"")))?;
            match config_id {
                "model" => {
                    let (provider, model) = match value.split_once('/') {
                        Some((p, m)) => (Some(p.to_string()), Some(m.to_string())),
                        None => (None, Some(value.to_string())),
                    };
                    state
                        .runtime
                        .router
                        .validate_route(provider.as_deref(), model.as_deref(), None)
                        .map_err(RpcErr::from)?;
                    agent.set_model(provider, model, None).await?;
                }
                "reasoning_effort" => {
                    if !matches!(value, "off" | "low" | "high" | "max") {
                        return Err(RpcErr::invalid(format!("unsupported reasoning effort \"{value}\"")));
                    }
                    agent
                        .set_model(None, None, Some(value.to_string()))
                        .await?;
                }
                other => return Err(RpcErr::invalid(format!("unknown config option \"{other}\""))),
            }
            Ok(json!({
                "configOptions": config_options(
                    &agent.current_provider(),
                    &agent.current_model(),
                    agent.current_effort().as_deref().unwrap_or("high"),
                ),
            }))
        }
        "session/prompt" => {
            let obj = params.as_object().ok_or_else(|| RpcErr::invalid("params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcErr::invalid("sessionId is required"))?;
            let prompt = obj
                .get("prompt")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcErr::invalid("prompt must be an array"))?;
            let mut text = String::new();
            for block in prompt {
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            text.push_str(t);
                        }
                    }
                    "resource_link" => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let uri = block.get("uri").and_then(Value::as_str).unwrap_or("");
                        text.push_str(&format!("[resource_link name={name} uri={uri}]"));
                    }
                    "image" => {
                        text.push_str("[image attachment]");
                    }
                    _ => {}
                }
            }
            if text.trim().is_empty() {
                return Err(RpcErr::invalid("prompt contains no content"));
            }
            let agent = state
                .runtime
                .get_agent(session_id)
                .ok_or_else(|| RpcErr::invalid(format!("unknown session \"{session_id}\"")))?;
            let msg = Message::user(text);
            agent.enqueue_message(msg, "next-turn").await?;
            let outcome = agent.run_until_idle().await?;
            let _ = agent.drain_descendants().await;
            let _ = agent.run_until_idle().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            let reason_kind = outcome
                .reason
                .as_ref()
                .and_then(|r| r.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let stop_reason = match reason_kind {
                "completed" => "end_turn",
                "max-tokens" => "max_tokens",
                "aborted" => "cancelled",
                "error" => {
                    if let Some(e) = &outcome.error {
                        if e.code == "ABORTED" {
                            "cancelled"
                        } else {
                            "end_turn"
                        }
                    } else {
                        "end_turn"
                    }
                }
                "blocked" => "refusal",
                _ => "end_turn",
            };
            if stop_reason == "end_turn" {
                if let Some(err) = &outcome.error {
                    return Err(RpcErr {
                        code: -32603,
                        message: format!("{}: {}", err.code, err.message),
                    });
                }
            }
            Ok(json!({"stopReason": stop_reason}))
        }
        "session/cancel" | "$/cancel_request" => Ok(json!({})),
        "session/load" => Err(RpcErr {
            code: -32601,
            message: "session/load is not supported by this ACP server".into(),
        }),
        other => Err(RpcErr::not_found(other)),
    }
}

async fn forward_updates(state: Arc<AcpState>) {
    let mut rx = state.runtime.events.subscribe().await;
    loop {
        match rx.recv().await {
            Ok(env) => {
                if env.topic != "session/event" {
                    continue;
                }
                let Some(session_id) = env.payload.get("sessionId").and_then(Value::as_str) else { continue };
                if !state.sessions.lock().await.contains(session_id) {
                    continue;
                }
                let Some(ev) = env.payload.get("event") else { continue };
                let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
                match ty {
                    "assistant/message" => {
                        if let Some(content) = ev.pointer("/data/message/content").and_then(Value::as_array) {
                            for block in content {
                                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                                    "text" => {
                                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                                            state
                                                .writer
                                                .notify(
                                                    "session/update",
                                                    json!({
                                                        "sessionId": session_id,
                                                        "update": {
                                                            "sessionUpdate": "agent_message_chunk",
                                                            "content": {"type": "text", "text": t}
                                                        }
                                                    }),
                                                )
                                                .await;
                                        }
                                    }
                                    "reasoning" => {
                                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                                            state
                                                .writer
                                                .notify(
                                                    "session/update",
                                                    json!({
                                                        "sessionId": session_id,
                                                        "update": {
                                                            "sessionUpdate": "agent_thought_chunk",
                                                            "content": {"type": "text", "text": t}
                                                        }
                                                    }),
                                                )
                                                .await;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "tool/call" => {
                        let call_id = ev.pointer("/data/callId").and_then(Value::as_str).unwrap_or("");
                        let name = ev.pointer("/data/name").and_then(Value::as_str).unwrap_or("tool");
                        let raw = ev.pointer("/data/arguments").and_then(Value::as_str).unwrap_or("");
                        let mut input = json!({});
                        if !raw.trim().is_empty() {
                            if let Ok(v) = serde_json::from_str::<Value>(raw) {
                                if v.is_object() {
                                    input = v;
                                }
                            }
                        }
                        state
                            .writer
                            .notify(
                                "session/update",
                                json!({
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "tool_call",
                                        "toolCallId": call_id,
                                        "title": name,
                                        "kind": "other",
                                        "status": "in_progress",
                                        "rawInput": input,
                                    }
                                }),
                            )
                            .await;
                    }
                    "tool/result" => {
                        let msg = ev.pointer("/data/message").cloned().unwrap_or(Value::Null);
                        let call_id = msg.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                        let is_error = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                        let text: String = msg
                            .get("content")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("")
                            })
                            .unwrap_or_default();
                        state
                            .writer
                            .notify(
                                "session/update",
                                json!({
                                    "sessionId": session_id,
                                    "update": {
                                        "sessionUpdate": "tool_call_update",
                                        "toolCallId": call_id,
                                        "status": if is_error { "failed" } else { "completed" },
                                        "content": [{"type": "content", "content": {"type": "text", "text": text}}],
                                    }
                                }),
                            )
                            .await;
                    }
                    "todo/write" => {
                        if let Some(todos) = ev.pointer("/data/todos").and_then(Value::as_array) {
                            let entries: Vec<Value> = todos
                                .iter()
                                .map(|t| json!({
                                    "content": t.get("content"),
                                    "status": t.get("status"),
                                    "priority": "medium",
                                }))
                                .collect();
                            state
                                .writer
                                .notify(
                                    "session/update",
                                    json!({
                                        "sessionId": session_id,
                                        "update": {"sessionUpdate": "plan", "entries": entries}
                                    }),
                                )
                                .await;
                        }
                    }
                    _ => {}
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

pub async fn serve_stdio(config: RuntimeConfig) -> Result<i32> {
    let runtime = HarnessRuntime::new(config).await?;
    let state = Arc::new(AcpState {
        runtime: runtime.clone(),
        writer: FrameWriter::new(),
        sessions: Mutex::new(HashSet::new()),
        shutdown: Notify::new(),
    });
    tokio::spawn(forward_updates(state.clone()));
    // Install an auto-approving answerer for ACP automation (no human UI).
    runtime.tools.questions.clear_handler();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() { continue; }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
                        let id = msg.get("id").cloned();
                        let method = msg.get("method").and_then(Value::as_str).map(str::to_string);
                        match (id, method) {
                            (Some(id), Some(method)) => {
                                let state_clone = state.clone();
                                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                                tokio::spawn(async move {
                                    if method == "session/cancel" || method == "$/cancel_request" {
                                        let session_id = params.get("sessionId").and_then(Value::as_str);
                                        if let Some(sid) = session_id {
                                            if let Some(agent) = state_clone.runtime.get_agent(sid) {
                                                agent.cancel_turn("user").await;
                                            }
                                        }
                                        let response = json!({"jsonrpc": "2.0", "id": id, "result": {}});
                                        state_clone.writer.send(&response).await;
                                        return;
                                    }
                                    let result = handle_request(state_clone.clone(), method, params).await;
                                    let response = match result {
                                        Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
                                        Err(e) => json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "error": {"code": e.code, "message": e.message}
                                        }),
                                    };
                                    state_clone.writer.send(&response).await;
                                });
                            }
                            (None, Some(method)) => {
                                if method == "session/cancel" || method == "$/cancel_request" || method == "session/cancel" {
                                    if let Some(sid) = params_session_id(&msg) {
                                        if let Some(agent) = state.runtime.get_agent(&sid) {
                                            agent.cancel_turn("user").await;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
            _ = state.shutdown.notified() => break,
        }
    }
    runtime.tools.shutdown();
    Ok(0)
}

fn params_session_id(msg: &Value) -> Option<String> {
    msg.pointer("/params/sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
}

// Keep imports referenced.
#[allow(dead_code)]
fn _keep(_: ContentBlock, _: Message, _: SurfaceOp, _: SessionEventInput, _: u64, _: &dyn SessionBridge) {
    let _ = (random_id("x"), AtomicU64::new(0), StdRwLock::new(()), StdMutex::new(()));
}
