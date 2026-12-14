//! Newline-delimited JSON-RPC 2.0 SDK server over stdio.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use dsh_agent::{Agent, HarnessRuntime};
use dsh_config::RuntimeConfig;
use dsh_core::{ContentBlock, HarnessError, Message, Result, SessionBridge, random_id};
use dsh_tools::{ApprovalHandler, QuestionHandler};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Notify, Mutex, oneshot};

const SERVER_NAME: &str = "deepseek-harness-sdk-runtime";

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

#[derive(Clone)]
struct InitState {
    cwd: PathBuf,
    provider: String,
    model: String,
    reasoning_effort: Option<String>,
    max_tokens: Option<u64>,
    approval_requests: bool,
    user_questions: bool,
}

struct ServerState {
    runtime: Arc<HarnessRuntime>,
    writer: FrameWriter,
    init: StdRwLock<Option<InitState>>,
    pending_client: StdMutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    next_client_id: AtomicU64,
    shutting_down: AtomicBool,
    shutdown: Notify,
}

impl ServerState {
    async fn call_client(&self, method: &str, params: Value) -> Result<Value> {
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(HarnessError::new("SHUTTING_DOWN", "the SDK server is shutting down"));
        }
        let id = self.next_client_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending_client.lock().unwrap().insert(id, tx);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.writer.send(&frame).await;
        match tokio::time::timeout(Duration::from_secs(300), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(HarnessError::new("TRANSPORT", "client request channel closed")),
            Err(_) => {
                self.pending_client.lock().unwrap().remove(&id);
                Err(HarnessError::new("TIMEOUT", "client request timed out"))
            }
        }
    }
}

struct ApprovalBridge(Weak<ServerState>);
struct QuestionBridge(Weak<ServerState>);

#[async_trait]
impl ApprovalHandler for ApprovalBridge {
    async fn request(&self, payload: Value) -> Result<Value> {
        let Some(state) = self.0.upgrade() else {
            return Err(HarnessError::new("TRANSPORT", "SDK server stopped"));
        };
        let enabled = state
            .init
            .read()
            .unwrap()
            .as_ref()
            .map(|i| i.approval_requests)
            .unwrap_or(false);
        if !enabled {
            return Err(HarnessError::new(
                "UNAVAILABLE",
                "SDK client did not enable approvalRequests",
            ));
        }
        state.call_client("approval/request", payload).await
    }
}

#[async_trait]
impl QuestionHandler for QuestionBridge {
    async fn ask(&self, session_id: &str, questions: Value) -> Result<Value> {
        let Some(state) = self.0.upgrade() else {
            return Err(HarnessError::new("NO_PROVIDER", "SDK server stopped"));
        };
        let enabled = state
            .init
            .read()
            .unwrap()
            .as_ref()
            .map(|i| i.user_questions)
            .unwrap_or(false);
        if !enabled {
            return Err(HarnessError::new(
                "NO_PROVIDER",
                "SDK client did not advertise userQuestions capability",
            ));
        }
        let qlist = questions
            .get("questions")
            .cloned()
            .unwrap_or(Value::Array(vec![]));
        let request_id = random_id("question");
        let result = state
            .call_client(
                "user-question/ask",
                json!({
                    "requestId": request_id,
                    "sessionId": session_id,
                    "questions": qlist,
                }),
            )
            .await;
        result
    }
}

struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: msg.into(),
        }
    }
    fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("method not found: {method}"),
        }
    }
    fn invalid_params(msg: impl Into<String>) -> Self {
        Self::internal(msg)
    }
}

impl From<HarnessError> for RpcError {
    fn from(value: HarnessError) -> Self {
        Self::internal(value.message)
    }
}

fn require_initialized(state: &ServerState) -> std::result::Result<InitState, RpcError> {
    state
        .init
        .read()
        .unwrap()
        .clone()
        .ok_or_else(|| RpcError::internal("server is not initialized"))
}

fn canonical_timezone(zone: &str) -> std::result::Result<String, RpcError> {
    let z = zone.trim();
    if z.is_empty() {
        return Err(RpcError::invalid_params("timeZone must not be empty"));
    }
    if z == "UTC" {
        return Ok("UTC".into());
    }
    let aliases = [
        ("US/Eastern", "America/New_York"),
        ("US/Central", "America/Chicago"),
        ("US/Mountain", "America/Denver"),
        ("US/Pacific", "America/Los_Angeles"),
        ("Etc/UTC", "UTC"),
        ("Etc/GMT", "UTC"),
    ];
    for (from, to) in aliases {
        if z == from {
            return Ok(to.into());
        }
    }
    // Reject raw numeric offsets and bare abbreviations; require Area/Location.
    let valid = z.contains('/')
        && !z.starts_with('/')
        && !z.ends_with('/')
        && !z.contains('+')
        && z.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
        && z.split('/').all(|seg| {
            !seg.is_empty()
                && seg.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
        })
        && !matches!(z, "GMT" | "EST" | "PST" | "CET");
    if !valid {
        return Err(RpcError::invalid_params(format!(
            "invalid timeZone \"{zone}\": expected UTC or an IANA Area/Location name"
        )));
    }
    Ok(z.to_string())
}

fn convert_blocks(raw: &[Value]) -> std::result::Result<(Vec<ContentBlock>, String, bool), RpcError> {
    if raw.is_empty() {
        return Err(RpcError::invalid_params("contentBlocks must not be empty"));
    }
    let mut blocks = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();
    let mut has_image = false;
    for item in raw {
        let obj = item
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("content block must be an object"))?;
        let ty = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("content block needs a type"))?;
        match ty {
            "text" => {
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("text block requires a string text field"))?;
                text_parts.push(text.to_string());
                blocks.push(ContentBlock::Text { text: text.to_string() });
            }
            "image" => {
                if let Some(attachment) = obj.get("attachment") {
                    blocks.push(ContentBlock::Image {
                        attachment: attachment.clone(),
                        offloaded: obj.get("offloaded").and_then(Value::as_bool),
                    });
                    has_image = true;
                } else {
                    let data = obj
                        .get("data")
                        .and_then(Value::as_str)
                        .ok_or_else(|| RpcError::invalid_params("image block requires attachment or base64 data"))?;
                    let mime = obj
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !matches!(mime, "image/png" | "image/jpeg" | "image/webp" | "image/gif") {
                        return Err(RpcError::invalid_params(format!(
                            "unsupported image mimeType \"{mime}\""
                        )));
                    }
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .map_err(|e| RpcError::invalid_params(format!("invalid base64 image data: {e}")))?;
                    let id = random_id("attachment");
                    let dir = dsh_config::dsh_home().join("attachments");
                    let _ = std::fs::create_dir_all(&dir);
                    let path = dir.join(&id);
                    std::fs::write(&path, &bytes)
                        .map_err(|e| RpcError::invalid_params(format!("failed to store attachment: {e}")))?;
                    let name = obj.get("name").and_then(Value::as_str);
                    blocks.push(ContentBlock::Image {
                        attachment: json!({
                            "attachmentId": id,
                            "mediaType": mime,
                            "bytes": bytes.len(),
                            "name": name,
                            "path": path.to_string_lossy().to_string(),
                        }),
                        offloaded: None,
                    });
                    has_image = true;
                }
            }
            "file" => {
                let attachment = obj
                    .get("attachment")
                    .cloned()
                    .ok_or_else(|| RpcError::invalid_params("file block requires attachment"))?;
                blocks.push(ContentBlock::File { attachment });
            }
            other => {
                let parsed: std::result::Result<ContentBlock, _> = serde_json::from_value(item.clone());
                match parsed {
                    Ok(b) if !matches!(b, ContentBlock::Unknown) => blocks.push(b),
                    _ => {
                        return Err(RpcError::invalid_params(format!(
                            "unsupported content block type \"{other}\""
                        )));
                    }
                }
            }
        }
    }
    let has_text = text_parts.iter().any(|t| !t.trim().is_empty());
    if !has_text && !has_image {
        return Err(RpcError::invalid_params("contentBlocks contain no content"));
    }
    Ok((blocks, text_parts.join("\n"), has_image))
}

fn is_command_line(text: &str, has_image: bool) -> bool {
    let t = text.trim();
    if !t.starts_with('/') {
        return false;
    }
    let name = t.trim_start_matches('/').split_whitespace().next().unwrap_or("");
    let _ = has_image;
    matches!(name, "compact" | "permission" | "plan" | "goal")
}

fn message_from_blocks(blocks: Vec<ContentBlock>, zone: Option<&str>) -> Message {
    let mut msg = Message::user("");
    msg.content = blocks;
    let mut source = json!({"kind": "user"});
    if let Some(z) = zone {
        source["clientTimeZone"] = json!(z);
    }
    msg.source = Some(source);
    msg.id = Some(random_id("message"));
    msg
}

async fn ensure_sdk_agent(
    state: &Arc<ServerState>,
    init: &InitState,
    session_id: &str,
) -> std::result::Result<Arc<Agent>, RpcError> {
    state
        .runtime
        .ensure_agent(
            Some(session_id.to_string()),
            Some(init.cwd.clone()),
            Some(init.provider.clone()),
            Some(init.model.clone()),
            init.reasoning_effort.clone(),
            init.max_tokens,
        )
        .await
        .map_err(RpcError::from)
}

async fn handle_request(
    state: Arc<ServerState>,
    method: String,
    params: Value,
) -> std::result::Result<Value, RpcError> {
    match method.as_str() {
        "initialize" => {
            let obj = params
                .as_object()
                .ok_or_else(|| RpcError::invalid_params("initialize params must be an object"))?;
            let cwd = obj
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("initialize requires a non-empty cwd string"))?;
            let cwd_path = PathBuf::from(cwd);
            if !cwd_path.is_absolute() {
                return Err(RpcError::invalid_params("initialize cwd must be an absolute path"));
            }
            if !cwd_path.is_dir() {
                return Err(RpcError::invalid_params(format!(
                    "initialize cwd \"{cwd}\" is not a directory"
                )));
            }
            let provider = obj
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("initialize requires a non-empty provider"))?;
            let model = obj
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("initialize requires a non-empty model"))?;
            let reasoning_effort = match obj.get("reasoningEffort") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
                Some(_) => {
                    return Err(RpcError::invalid_params(
                        "reasoningEffort must be a non-empty string when present",
                    ));
                }
            };
            let max_tokens = match obj.get("maxTokens") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => {
                    let v = n.as_u64().filter(|v| *v > 0).ok_or_else(|| {
                        RpcError::invalid_params("maxTokens must be a positive safe integer")
                    })?;
                    Some(v)
                }
                Some(_) => {
                    return Err(RpcError::invalid_params(
                        "maxTokens must be a positive safe integer",
                    ));
                }
            };
            let approval_requests = obj
                .get("approvalRequests")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let user_questions = obj
                .get("capabilities")
                .and_then(|c| c.get("userQuestions"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            state
                .runtime
                .router
                .validate_route(Some(provider), Some(model), reasoning_effort.as_deref())
                .map_err(RpcError::from)?;
            let init = InitState {
                cwd: cwd_path,
                provider: provider.to_string(),
                model: model.to_string(),
                reasoning_effort,
                max_tokens,
                approval_requests,
                user_questions,
            };
            *state.init.write().unwrap() = Some(init);
            Ok(json!({
                "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")}
            }))
        }
        "session/prompt" => {
            let init = require_initialized(&state)?;
            let obj = params
                .as_object()
                .ok_or_else(|| RpcError::invalid_params("session/prompt params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("sessionId must be a non-empty string"))?;
            let blocks_json = obj
                .get("contentBlocks")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::invalid_params("contentBlocks must be an array"))?;
            let zone = match obj.get("timeZone") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(canonical_timezone(s)?),
                Some(_) => return Err(RpcError::invalid_params("timeZone must be a string")),
            };
            let (blocks, _text, _has_image) = convert_blocks(blocks_json)?;
            let agent = ensure_sdk_agent(&state, &init, session_id).await?;
            let zone_final = zone.unwrap_or_else(|| "UTC".to_string());
            let msg = message_from_blocks(blocks, Some(&zone_final));
            let message_id = msg.id.clone().unwrap_or_else(|| random_id("message"));
            agent
                .enqueue_message(msg, "next-turn")
                .await
                .map_err(RpcError::from)?;
            let agent_clone = agent.clone();
            tokio::spawn(async move {
                let _ = agent_clone.run_until_idle().await;
            });
            Ok(json!({"messageId": message_id}))
        }
        "session/query" => {
            let init = require_initialized(&state)?;
            let obj = params
                .as_object()
                .ok_or_else(|| RpcError::invalid_params("session/query params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("sessionId must be a non-empty string"))?;
            let blocks_json = obj
                .get("contentBlocks")
                .and_then(Value::as_array)
                .ok_or_else(|| RpcError::invalid_params("contentBlocks must be an array"))?;
            let zone = match obj.get("timeZone") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(canonical_timezone(s)?),
                Some(_) => return Err(RpcError::invalid_params("timeZone must be a string")),
            };
            let (blocks, text, has_image) = convert_blocks(blocks_json)?;
            let agent = ensure_sdk_agent(&state, &init, session_id).await?;
            // Native command routing: one complete text block (images may accompany it).
            let text_blocks = blocks
                .iter()
                .filter(|b| matches!(b, ContentBlock::Text { .. }))
                .count();
            if text_blocks == 1 && is_command_line(&text, has_image) {
                match agent.execute_command(text.trim()).await.map_err(RpcError::from)? {
                    Some(cmd) => {
                        let execution = json!({
                            "commandId": cmd.command_id,
                            "result": {
                                "kind": if cmd.kind == "success" { "success" } else { "error" },
                                "text": cmd.text,
                            }
                        });
                        let activity = agent.has_pending_inbox().await
                            || agent
                                .handle
                                .goal()
                                .await
                                .map(|g| g.pointer("/goal/phase").and_then(Value::as_str) == Some("active"))
                                .unwrap_or(false);
                        if activity {
                            let agent_task = agent.clone();
                            let writer = state.writer.clone();
                            let sid = session_id.to_string();
                            let command_id = cmd.command_id.clone();
                            tokio::spawn(async move {
                                let outcome = agent_task.run_until_idle().await;
                                let _ = agent_task.drain_descendants().await;
                                let final_response = agent_task
                                    .last_result()
                                    .unwrap_or_else(|| outcome.as_ref().map(|o| o.final_response.clone()).unwrap_or_default());
                                let finish_reason = outcome
                                    .as_ref()
                                    .ok()
                                    .and_then(|o| o.reason.clone())
                                    .and_then(|r| r.get("kind").and_then(Value::as_str).map(str::to_string))
                                    .unwrap_or_else(|| "error".into());
                                // Make sure committed events reached the client first.
                                tokio::time::sleep(Duration::from_millis(15)).await;
                                writer
                                    .notify(
                                        "session.query.completed",
                                        json!({
                                            "sessionId": sid,
                                            "commandId": command_id,
                                            "finalResponse": final_response,
                                            "finishReason": finish_reason,
                                        }),
                                    )
                                    .await;
                            });
                        } else {
                            state
                                .writer
                                .notify(
                                    "session.query.completed",
                                    json!({
                                        "sessionId": session_id,
                                        "commandId": cmd.command_id,
                                        "finalResponse": cmd.text,
                                        "finishReason": if cmd.kind == "success" { "completed" } else { "error" },
                                    }),
                                )
                                .await;
                        }
                        return Ok(json!({"kind": "command", "execution": execution}));
                    }
                    None => {
                        // Fall through to ordinary prompt.
                    }
                }
            }
            let zone_final = zone.unwrap_or_else(|| "UTC".to_string());
            let msg = message_from_blocks(blocks, Some(&zone_final));
            let message_id = msg.id.clone().unwrap_or_else(|| random_id("message"));
            agent
                .enqueue_message(msg, "next-turn")
                .await
                .map_err(RpcError::from)?;
            let agent_clone = agent.clone();
            tokio::spawn(async move {
                let _ = agent_clone.run_until_idle().await;
            });
            Ok(json!({"kind": "prompt", "messageId": message_id}))
        }
        "session/resume" => {
            let init = require_initialized(&state)?;
            let obj = params
                .as_object()
                .ok_or_else(|| RpcError::invalid_params("session/resume params must be an object"))?;
            if let Some(extra) = obj.keys().find(|k| !matches!(k.as_str(), "sessionId" | "permissionMode")) {
                return Err(RpcError::invalid_params(format!(
                    "unknown session/resume field \"{extra}\""
                )));
            }
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("sessionId must be a non-empty string"))?;
            let permission_mode = match obj.get("permissionMode") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
                Some(_) => {
                    return Err(RpcError::invalid_params(
                        "permissionMode must be a non-empty string",
                    ));
                }
            };
            state
                .runtime
                .resume_agent(
                    session_id,
                    Some(init.provider.clone()),
                    Some(init.model.clone()),
                    init.reasoning_effort.clone(),
                    init.max_tokens,
                    permission_mode,
                )
                .await
                .map_err(RpcError::from)?;
            Ok(json!({}))
        }
        "session/wait" => {
            let init = require_initialized(&state)?;
            let _ = init;
            let obj = params
                .as_object()
                .ok_or_else(|| RpcError::invalid_params("session/wait params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("sessionId must be a non-empty string"))?;
            let agent = state
                .runtime
                .get_agent(session_id)
                .ok_or_else(|| RpcError::internal(format!("unknown SDK session \"{session_id}\"")))?;
            loop {
                let _ = agent.run_until_idle().await.map_err(RpcError::from)?;
                if agent.has_running_descendants().await {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                if agent.has_pending_inbox().await {
                    continue;
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(json!({}))
        }
        "session/working-directory/get" => {
            let init = require_initialized(&state)?;
            let obj = params
                .as_object()
                .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("sessionId must be a non-empty string"))?;
            let agent = ensure_sdk_agent(&state, &init, session_id).await?;
            Ok(json!({"cwd": agent.cwd_string()}))
        }
        "session/working-directory/set" => {
            let init = require_initialized(&state)?;
            let obj = params
                .as_object()
                .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
            let session_id = obj
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RpcError::invalid_params("sessionId must be a non-empty string"))?;
            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| RpcError::invalid_params("path must be a non-empty string"))?;
            let agent = ensure_sdk_agent(&state, &init, session_id).await?;
            let resolved = dsh_core::util::resolve_path(std::path::Path::new(&agent.cwd_string()), path);
            agent
                .set_working_directory(resolved)
                .await
                .map_err(RpcError::from)?;
            Ok(json!({"cwd": agent.cwd_string()}))
        }
        "shutdown" => {
            state.shutting_down.store(true, Ordering::SeqCst);
            Ok(json!({}))
        }
        other => Err(RpcError::method_not_found(other)),
    }
}

async fn forward_events(state: Arc<ServerState>) {
    let runtime = state.runtime.clone();
    let mut rx = runtime.events.subscribe().await;
    loop {
        match rx.recv().await {
            Ok(env) => match env.topic.as_str() {
                "session/event" => {
                    state.writer.notify("session.event", env.payload).await;
                }
                "session.status" => {
                    state.writer.notify("session.status", env.payload).await;
                }
                "subagent.started" => {
                    let params = json!({
                        "parentSessionId": env.payload.get("parentSessionId"),
                        "childSessionId": env.payload.get("sessionId"),
                        "name": env.payload.get("name"),
                        "description": env.payload.get("description"),
                    });
                    state.writer.notify("subagent.started", params).await;
                }
                "subagent.finished" => {
                    let ok = env.payload.get("status").and_then(Value::as_str) == Some("completed");
                    let child_id = env.payload.get("sessionId").cloned().unwrap_or(Value::Null);
                    let mut params = json!({
                        "provider": "spawn-in-process",
                        "agentId": child_id,
                        "parentSessionId": env.payload.get("parentSessionId"),
                        "childSessionId": child_id,
                        "status": if ok { "ok" } else { "error" },
                        "stopReason": if ok { json!({"kind": "completed"}) } else { json!({"kind": "error"}) },
                    });
                    if let Some(text) = env.payload.get("lastAssistantMessage").and_then(Value::as_str) {
                        if !text.is_empty() {
                            params["lastAssistantMessage"] = json!([{"type": "text", "text": text}]);
                        }
                    }
                    state.writer.notify("subagent.finished", params).await;
                }
                _ => {}
            },
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

pub async fn serve_stdio(config: RuntimeConfig) -> Result<i32> {
    let runtime = HarnessRuntime::new(config).await?;
    let writer = FrameWriter::new();
    let state = Arc::new(ServerState {
        runtime: runtime.clone(),
        writer: writer.clone(),
        init: StdRwLock::new(None),
        pending_client: StdMutex::new(HashMap::new()),
        next_client_id: AtomicU64::new(1),
        shutting_down: AtomicBool::new(false),
        shutdown: Notify::new(),
    });
    runtime
        .tools
        .approvals
        .set_handler(Arc::new(ApprovalBridge(Arc::downgrade(&state))));
    runtime
        .tools
        .questions
        .set_handler(Arc::new(QuestionBridge(Arc::downgrade(&state))));
    tokio::spawn(forward_events(state.clone()));

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        let id = msg.get("id").cloned();
                        let method = msg.get("method").and_then(Value::as_str).map(str::to_string);
                        match (id, method) {
                            (Some(id), Some(method)) => {
                                let state_clone = state.clone();
                                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                                tokio::spawn(async move {
                                    let is_shutdown = method == "shutdown";
                                    let result = handle_request(state_clone.clone(), method, params).await;
                                    let response = match result {
                                        Ok(value) => json!({"jsonrpc": "2.0", "id": id, "result": value}),
                                        Err(err) => json!({
                                            "jsonrpc": "2.0", "id": id,
                                            "error": {"code": err.code, "message": err.message}
                                        }),
                                    };
                                    state_clone.writer.send(&response).await;
                                    if is_shutdown {
                                        tokio::time::sleep(Duration::from_millis(20)).await;
                                        state_clone.shutdown.notify_waiters();
                                    }
                                });
                            }
                            (Some(id), None) => {
                                // Response to a server-to-client request.
                                let waiter = msg.get("id").and_then(Value::as_u64).or_else(|| id.as_u64());
                                if let Some(numeric_id) = waiter {
                                    if let Some(tx) = state.pending_client.lock().unwrap().remove(&numeric_id) {
                                        if let Some(err) = msg.get("error") {
                                            let message = err.get("message").and_then(Value::as_str).unwrap_or("client error");
                                            let _ = tx.send(Err(HarnessError::new("CLIENT_ERROR", message)));
                                        } else {
                                            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                                        }
                                    }
                                }
                            }
                            (None, Some(method)) => {
                                // Client notification; nothing to do.
                                let _ = method;
                            }
                            (None, None) => {}
                        }
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
            _ = state.shutdown.notified() => {
                break;
            }
        }
    }
    // Fail pending client requests closed on teardown.
    let pending: Vec<_> = state.pending_client.lock().unwrap().drain().map(|(_, tx)| tx).collect();
    for tx in pending {
        let _ = tx.send(Err(HarnessError::new("SHUTTING_DOWN", "SDK server shut down")));
    }
    runtime.tools.shutdown();
    Ok(0)
}
