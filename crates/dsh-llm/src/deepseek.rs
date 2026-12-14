//! DeepSeek Messages API adapter (`/v1/messages`, streaming SSE, thinking
//! blocks, tool calls) matching the upstream wire contract.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use dsh_config::ModelConfig;
use dsh_core::{
    ContentBlock, FinishReason, HarnessError, LlmFailure, Result, StreamChunk, TokenUsage,
};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{ChunkStream, GenerateRequest, LlmProvider, builtin_models, sse::SseParser};

#[derive(Clone)]
pub struct DeepSeekProvider {
    name: String,
    config: ModelConfig,
    cwd: PathBuf,
    include_managed: bool,
    client: reqwest::Client,
    idle_timeout: Duration,
}

impl DeepSeekProvider {
    pub fn from_model_config(config: &ModelConfig, cwd: &std::path::Path, include_managed: bool) -> Self {
        Self {
            name: config.provider.clone(),
            config: config.clone(),
            cwd: cwd.to_path_buf(),
            include_managed,
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            idle_timeout: Duration::from_millis(300_000),
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    fn messages_url(&self) -> String {
        let base = self.config.resolved_base_url();
        let base = base.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }

    fn resolve_key(&self) -> Option<String> {
        self.config.resolve_api_key(&self.cwd, self.include_managed)
    }
}

#[async_trait]
impl LlmProvider for DeepSeekProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn stream(&self, req: GenerateRequest) -> Result<ChunkStream> {
        let key = self.resolve_key().ok_or_else(|| {
            HarnessError::new(
                "MISSING_CREDENTIAL",
                format!(
                    "llm-deepseek: no API key for provider route \"{}\"; set {} or configure it in Settings",
                    self.name, self.config.api_key_env
                ),
            )
        })?;
        let body = serialize_request(&req, &self.config)?;
        let url = self.messages_url();
        let mut builder = self
            .client
            .post(&url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .header("anthropic-version", "2023-06-01")
            .header("x-api-key", &key)
            .json(&body);
        if let Some(sid) = &req.session_id {
            builder = builder.header("x-deepseek-harness-session-id", sid);
        }
        if req.purpose.as_deref() == Some("compaction") {
            builder = builder.header("x-deepseek-harness-compact", "1");
        }
        if req.cancel.is_cancelled() {
            return Err(HarnessError::aborted());
        }
        let response = tokio::select! {
            _ = req.cancel.cancelled() => return Err(HarnessError::aborted()),
            res = builder.send() => res.map_err(|e| HarnessError::new("TRANSPORT", format!("DeepSeek Messages transport failed: {e}")))?,
        };
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<f64>().ok())
                .map(|secs| (secs * 1000.0) as u64);
            let request_id = response
                .headers()
                .get("request-id")
                .or_else(|| response.headers().get("x-request-id"))
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let text = response.text().await.unwrap_or_default();
            return Err(classify_http_error(status.as_u16(), &text, retry_after, request_id));
        }
        let (tx, rx) = mpsc::channel::<Result<StreamChunk>>(128);
        let cancel = req.cancel.clone();
        let model = req.model.clone();
        let idle_timeout = self.idle_timeout;
        let client_stream = response.bytes_stream();
        tokio::spawn(async move {
            let mut parser = SseParser::new();
            let mut translator = Translator::new(model);
            let mut stream = client_stream;
            let mut finished = false;
            loop {
                let next = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(Err(HarnessError::aborted())).await;
                        return;
                    }
                    r = tokio::time::timeout(idle_timeout, stream.next()) => r,
                };
                let chunk = match next {
                    Ok(Some(Ok(bytes))) => bytes,
                    Ok(Some(Err(e))) => {
                        let _ = tx
                            .send(Err(HarnessError::new("TRANSPORT", format!("DeepSeek Messages stream failed: {e}"))))
                            .await;
                        return;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        let _ = tx
                            .send(Err(HarnessError::new("TIMEOUT", "DeepSeek Messages stream idle timeout")))
                            .await;
                        return;
                    }
                };
                for (event_name, data) in parser.push(&chunk) {
                    if data.trim().is_empty() {
                        continue;
                    }
                    let raw: Value = match serde_json::from_str(&data) {
                        Ok(v) => v,
                        Err(_) => {
                            let _ = tx
                                .send(Err(HarnessError::new(
                                    "MALFORMED_RESPONSE",
                                    "DeepSeek Messages SSE contains invalid JSON",
                                )))
                                .await;
                            return;
                        }
                    };
                    let event_type = raw.get("type").and_then(Value::as_str).unwrap_or("").to_string();
                    if let Some(expected) = &event_name {
                        if expected != &event_type {
                            let _ = tx
                                .send(Err(HarnessError::new(
                                    "MALFORMED_RESPONSE",
                                    "DeepSeek Messages SSE event type mismatch",
                                )))
                                .await;
                            return;
                        }
                    }
                    if event_type == "error" {
                        let err = classify_stream_error(&raw);
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                    match translator.handle(&event_type, &raw) {
                        Ok(out) => {
                            for item in out {
                                if tx.send(Ok(item)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                    }
                    if event_type == "message_stop" {
                        finished = true;
                        break;
                    }
                }
                if finished {
                    break;
                }
            }
            if !finished && !cancel.is_cancelled() {
                let _ = tx
                    .send(Err(HarnessError::new(
                        "STREAM_CLOSED",
                        "DeepSeek Messages stream ended before message_stop",
                    )))
                    .await;
            }
        });
        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Box::pin(stream))
    }

    async fn list_models(&self) -> Result<Vec<crate::ModelInfo>> {
        Ok(builtin_models(&self.name))
    }
}

/// Build the Messages API request body from a provider-neutral request.
pub fn serialize_request(req: &GenerateRequest, cfg: &ModelConfig) -> Result<Value> {
    let mut system_parts: Vec<String> = Vec::new();
    if let Some(s) = &req.system {
        if !s.trim().is_empty() {
            system_parts.push(s.trim().to_string());
        }
    }
    // History assembled as wire messages, merging consecutive same-role turns.
    let mut wire_messages: Vec<Value> = Vec::new();
    let mut pending_tool_ids: Vec<String> = Vec::new();
    for message in &req.messages {
        match message.role.as_str() {
            "system" | "developer" => {
                let mut text = String::new();
                for b in &message.content {
                    if let ContentBlock::Text { text: t } = b {
                        if !t.trim().is_empty() {
                            if !text.is_empty() {
                                text.push_str("\n\n");
                            }
                            text.push_str(t.trim());
                        }
                    }
                }
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "assistant" => {
                if !pending_tool_ids.is_empty() {
                    return Err(HarnessError::new(
                        "INVALID_REQUEST",
                        "DeepSeek Messages tool calls need immediate results",
                    ));
                }
                let mut blocks: Vec<Value> = Vec::new();
                for b in &message.content {
                    match b {
                        ContentBlock::Text { text } if !text.is_empty() => {
                            blocks.push(json!({"type": "text", "text": text}));
                        }
                        ContentBlock::Reasoning { text } => {
                            blocks.push(json!({"type": "thinking", "thinking": text}));
                        }
                        ContentBlock::ToolCall { id, name, arguments } => {
                            let input: Value = serde_json::from_str(arguments)
                                .ok()
                                .filter(Value::is_object)
                                .unwrap_or_else(|| json!({}));
                            pending_tool_ids.push(id.clone());
                            blocks.push(json!({
                                "type": "tool_use", "id": id, "name": name, "input": input
                            }));
                        }
                        _ => {}
                    }
                }
                if blocks.is_empty() {
                    continue;
                }
                push_wire_message(&mut wire_messages, "assistant", blocks);
            }
            "user" | "tool" => {
                let mut blocks: Vec<Value> = Vec::new();
                if message.role == "tool" {
                    let call_id = message
                        .tool_call_id
                        .clone()
                        .or_else(|| {
                            message
                                .source
                                .as_ref()
                                .and_then(|s| s.get("callId"))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .ok_or_else(|| HarnessError::new("INVALID_REQUEST", "tool message missing callId"))?;
                    if let Some(pos) = pending_tool_ids.iter().position(|id| id == &call_id) {
                        pending_tool_ids.remove(pos);
                    } else {
                        return Err(HarnessError::new(
                            "INVALID_REQUEST",
                            format!("DeepSeek Messages tool result has no matching call: {call_id}"),
                        ));
                    }
                    let mut content: Vec<Value> = Vec::new();
                    for b in &message.content {
                        match b {
                            ContentBlock::Text { text } => {
                                content.push(json!({"type": "text", "text": text}));
                            }
                            _ => {}
                        }
                    }
                    let mut block = json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": content,
                    });
                    if let Some(true) = message.is_error {
                        block["is_error"] = json!(true);
                    }
                    blocks.push(block);
                } else {
                    if !pending_tool_ids.is_empty() {
                        return Err(HarnessError::new(
                            "INVALID_REQUEST",
                            "DeepSeek Messages tool calls need immediate results",
                        ));
                    }
                    for b in &message.content {
                        match b {
                            ContentBlock::Text { text } if !text.is_empty() => {
                                blocks.push(json!({"type": "text", "text": text}));
                            }
                            ContentBlock::Image { attachment, .. } => {
                                blocks.push(json!({
                                    "type": "text",
                                    "text": format!("[image attachment: {}]", attachment.get("attachmentId").and_then(Value::as_str).unwrap_or("image"))
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                if !blocks.is_empty() {
                    push_wire_message(&mut wire_messages, "user", blocks);
                }
            }
            _ => {}
        }
    }
    if !pending_tool_ids.is_empty() {
        return Err(HarnessError::new(
            "INVALID_REQUEST",
            "DeepSeek Messages history ends with unresolved tools",
        ));
    }
    let effort = req
        .reasoning_effort
        .clone()
        .unwrap_or_else(|| {
            if cfg.thinking {
                cfg.reasoning_effort.clone()
            } else {
                "off".into()
            }
        });
    let effort = if cfg.thinking { effort } else { "off".into() };
    if !matches!(effort.as_str(), "off" | "low" | "high" | "max") {
        return Err(HarnessError::new(
            "UNSUPPORTED_REASONING_EFFORT",
            format!("DeepSeek Messages does not support reasoning effort {effort}"),
        ));
    }
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "max_tokens": req.max_tokens.unwrap_or(cfg.max_tokens),
        "messages": wire_messages,
        "thinking": {"type": if effort == "off" { "disabled" } else { "enabled" }},
    });
    if effort != "off" {
        body["output_config"] = json!({"effort": effort});
    }
    let system = system_parts.join("\n\n");
    if !system.is_empty() {
        body["system"] = Value::String(system);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let mut v = json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                });
                if t.defer_loading == Some(true) {
                    v["defer_loading"] = json!(true);
                }
                v
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }
    Ok(body)
}

fn push_wire_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                content.extend(blocks);
                return;
            }
        }
    }
    messages.push(json!({"role": role, "content": blocks}));
}

fn classify_http_error(status: u16, body: &str, retry_after_ms: Option<u64>, request_id: Option<String>) -> HarnessError {
    let raw: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let error = raw.get("error").cloned().unwrap_or(Value::Null);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("DeepSeek Messages request failed ({status})"));
    let err_type = error.get("type").and_then(Value::as_str).unwrap_or("");
    let detail = format!(
        "{} {} {}",
        err_type,
        error.get("code").and_then(Value::as_str).unwrap_or(""),
        message
    )
    .to_lowercase();
    let code = if status == 401 || status == 403 || matches!(err_type, "authentication_error" | "permission_error") {
        "AUTH"
    } else if status == 402 || detail.contains("quota") || detail.contains("insufficient_balance") {
        "QUOTA"
    } else if status == 429 || err_type == "rate_limit_error" {
        "RATE_LIMIT"
    } else if detail.contains("context length") || detail.contains("context window") || detail.contains("maximum context") {
        "CONTEXT_WINDOW_EXCEEDED"
    } else if status == 400 || status == 413 || err_type == "invalid_request_error" {
        "INVALID_REQUEST"
    } else if status >= 500 || matches!(err_type, "api_error" | "overloaded_error") {
        "SERVER"
    } else {
        return HarnessError::new(format!("HTTP_{status}"), message).with_status(status);
    };
    let mut err = HarnessError::new(code, message).with_status(status);
    err.retryable = matches!(code, "RATE_LIMIT" | "SERVER");
    err.reason = request_id;
    if let Some(ms) = retry_after_ms {
        err.reason = Some(format!("{};retry_after_ms={ms}", err.reason.unwrap_or_default()));
    }
    err
}

fn classify_stream_error(raw: &Value) -> HarnessError {
    let err = raw.get("error").cloned().unwrap_or_else(|| raw.clone());
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("DeepSeek Messages stream error")
        .to_string();
    let err_type = err.get("type").and_then(Value::as_str).unwrap_or("");
    let code = match err_type {
        "authentication_error" | "permission_error" => "AUTH",
        "rate_limit_error" => "RATE_LIMIT",
        "overloaded_error" | "api_error" => "SERVER",
        "invalid_request_error" => "INVALID_REQUEST",
        _ => "SERVER",
    };
    let mut e = HarnessError::new(code, message);
    e.retryable = matches!(code, "RATE_LIMIT" | "SERVER");
    e
}

struct BlockState {
    local_index: usize,
    kind: String,
    text: String,
    id: String,
    name: String,
    args: String,
    had_delta: bool,
    closed: bool,
}

struct Translator {
    model: String,
    blocks: HashMap<usize, BlockState>,
    next_index: usize,
    usage: TokenUsage,
    started: bool,
    reason: Option<FinishReason>,
    seen_any_block: bool,
    refused: Option<HarnessError>,
}

impl Translator {
    fn new(model: String) -> Self {
        Self {
            model,
            blocks: HashMap::new(),
            next_index: 0,
            usage: TokenUsage::default(),
            started: false,
            reason: None,
            seen_any_block: false,
            refused: None,
        }
    }

    fn handle(&mut self, event_type: &str, raw: &Value) -> Result<Vec<StreamChunk>> {
        let mut out = Vec::new();
        match event_type {
            "message_start" => {
                if self.started {
                    return Err(HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: duplicate message_start"));
                }
                self.started = true;
                if let Some(usage) = raw.pointer("/message/usage") {
                    update_usage(&mut self.usage, usage)?;
                }
            }
            "content_block_start" => {
                if !self.started {
                    return Err(HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: event precedes message_start"));
                }
                if self.reason.is_some() {
                    return Err(HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: block starts after settlement"));
                }
                let wire_index = raw
                    .get("index")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: invalid block index"))?
                    as usize;
                if self.blocks.contains_key(&wire_index) {
                    return Err(HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: repeated block index"));
                }
                let native = raw.get("content_block").cloned().unwrap_or(Value::Null);
                let native_type = native.get("type").and_then(Value::as_str).unwrap_or("");
                let local = self.next_index;
                self.next_index += 1;
                let mut state = BlockState {
                    local_index: local,
                    kind: native_type.to_string(),
                    text: String::new(),
                    id: String::new(),
                    name: String::new(),
                    args: String::new(),
                    had_delta: false,
                    closed: false,
                };
                match native_type {
                    "text" => {
                        state.kind = "text".into();
                        let text = native.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                        state.text = text.clone();
                        out.push(StreamChunk::BlockStart { index: local, block_type: "text".into() });
                        if !text.is_empty() {
                            out.push(StreamChunk::TextDelta { index: local, text });
                        }
                    }
                    "thinking" => {
                        state.kind = "reasoning".into();
                        let text = native.get("thinking").and_then(Value::as_str).unwrap_or("").to_string();
                        state.text = text.clone();
                        out.push(StreamChunk::BlockStart { index: local, block_type: "reasoning".into() });
                        if !text.is_empty() {
                            out.push(StreamChunk::ReasoningDelta { index: local, text });
                        }
                    }
                    "tool_use" => {
                        state.kind = "tool-call".into();
                        state.id = native.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                        state.name = native.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        if state.id.is_empty() || state.name.is_empty() {
                            return Err(HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: empty tool identity"));
                        }
                        let input = native.get("input").cloned().unwrap_or_else(|| json!({}));
                        let input_str = serde_json::to_string(&input).unwrap_or_else(|_| "{}".into());
                        state.args = input_str.clone();
                        out.push(StreamChunk::BlockStart { index: local, block_type: "tool-call".into() });
                        out.push(StreamChunk::ToolCallDelta {
                            index: local,
                            id: state.id.clone(),
                            name: Some(state.name.clone()),
                            arguments_delta: if input_str == "{}" { String::new() } else { input_str },
                        });
                    }
                    other => {
                        return Err(HarnessError::new(
                            "UNSUPPORTED_CONTENT",
                            format!("DeepSeek Messages does not support response block {other}"),
                        ));
                    }
                }
                self.seen_any_block = true;
                self.blocks.insert(wire_index, state);
            }
            "content_block_delta" => {
                let wire_index = raw.get("index").and_then(Value::as_u64).unwrap_or(usize::MAX as u64) as usize;
                let delta = raw.get("delta").cloned().unwrap_or(Value::Null);
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                let state = self.blocks.get_mut(&wire_index).ok_or_else(|| {
                    HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: delta without an open block")
                })?;
                if state.closed {
                    return Err(HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: delta on closed block"));
                }
                let local = state.local_index;
                match (delta_type, state.kind.as_str()) {
                    ("text_delta", "text") => {
                        let text = delta.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                        state.text.push_str(&text);
                        out.push(StreamChunk::TextDelta { index: local, text });
                    }
                    ("thinking_delta", "reasoning") => {
                        let text = delta.get("thinking").and_then(Value::as_str).unwrap_or("").to_string();
                        state.text.push_str(&text);
                        out.push(StreamChunk::ReasoningDelta { index: local, text });
                    }
                    ("signature_delta", "reasoning") => {}
                    ("input_json_delta", "tool-call") => {
                        let part = delta.get("partial_json").and_then(Value::as_str).unwrap_or("").to_string();
                        if !state.had_delta {
                            // Replace the initial start input with streamed JSON deltas.
                            state.args.clear();
                            state.had_delta = true;
                        }
                        state.args.push_str(&part);
                        let id = state.id.clone();
                        out.push(StreamChunk::ToolCallDelta {
                            index: local,
                            id,
                            name: None,
                            arguments_delta: part,
                        });
                    }
                    (dt, kind) => {
                        return Err(HarnessError::new(
                            "MALFORMED_RESPONSE",
                            format!("DeepSeek Messages stream: unsupported delta {dt} for {kind}"),
                        ));
                    }
                }
            }
            "content_block_stop" => {
                let wire_index = raw.get("index").and_then(Value::as_u64).unwrap_or(usize::MAX as u64) as usize;
                let state = self.blocks.get_mut(&wire_index).ok_or_else(|| {
                    HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: stop without an open block")
                })?;
                if state.closed {
                    return Err(HarnessError::new("MALFORMED_RESPONSE", "DeepSeek Messages stream: repeated block stop"));
                }
                state.closed = true;
                let local = state.local_index;
                let block = match state.kind.as_str() {
                    "text" => ContentBlock::Text { text: state.text.clone() },
                    "reasoning" => ContentBlock::Reasoning { text: state.text.clone() },
                    "tool-call" => {
                        let args = if state.args.trim().is_empty() { "{}".to_string() } else { state.args.clone() };
                        let parsed: std::result::Result<Value, _> = serde_json::from_str(&args);
                        match parsed {
                            Ok(v) if v.is_object() => {}
                            Ok(_) => {
                                return Err(HarnessError::new(
                                    "INVALID_TOOL_ARGUMENTS",
                                    format!(
                                        "Tool call \"{}\": Tool arguments must be a JSON object\n\nReceived arguments:\n{args}",
                                        state.name
                                    ),
                                )
                                .retryable());
                            }
                            Err(e) => {
                                return Err(HarnessError::new(
                                    "INVALID_TOOL_ARGUMENTS",
                                    format!(
                                        "Tool call \"{}\": {e}\n\nReceived arguments:\n{args}",
                                        state.name
                                    ),
                                )
                                .retryable());
                            }
                        }
                        ContentBlock::ToolCall {
                            id: state.id.clone(),
                            name: state.name.clone(),
                            arguments: args,
                        }
                    }
                    _ => ContentBlock::Unknown,
                };
                out.push(StreamChunk::BlockEnd { index: local, block });
            }
            "message_delta" => {
                let delta = raw.get("delta").cloned().unwrap_or(Value::Null);
                if let Some(stop) = delta.get("stop_reason").and_then(Value::as_str) {
                    match stop {
                        "end_turn" | "stop_sequence" => self.reason = Some(FinishReason::Stop),
                        "tool_use" => self.reason = Some(FinishReason::ToolCalls),
                        "max_tokens" => self.reason = Some(FinishReason::MaxTokens),
                        "refusal" => {
                            let explanation = delta
                                .pointer("/stop_details/explanation")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let msg = if explanation.is_empty() {
                                "DeepSeek refused to answer under its content safety review".to_string()
                            } else {
                                format!(
                                    "DeepSeek refused to answer under its content safety review: {explanation}"
                                )
                            };
                            self.refused = Some(HarnessError::new("CONTENT_REFUSED", msg));
                        }
                        other => {
                            return Err(HarnessError::new(
                                "MALFORMED_RESPONSE",
                                format!("DeepSeek Messages stream: unsupported stop reason {other}"),
                            ));
                        }
                    }
                }
                if let Some(usage) = raw.get("usage") {
                    update_usage(&mut self.usage, usage)?;
                }
            }
            "message_stop" => {
                self.usage.total_tokens = Some(
                    self.usage.input_tokens
                        + self.usage.output_tokens
                        + self.usage.cache_read_tokens.unwrap_or(0)
                        + self.usage.cache_write_tokens.unwrap_or(0),
                );
                if let Some(refused) = self.refused.take() {
                    out.push(StreamChunk::Usage { usage: self.usage.clone() });
                    return Err(refused);
                }
                if self.reason.is_none() || self.blocks.values().any(|b| !b.closed) {
                    return Err(HarnessError::new(
                        "MALFORMED_RESPONSE",
                        "DeepSeek Messages stream: message_stop without settled blocks and stop reason",
                    ));
                }
                let reason = self.reason.clone().unwrap();
                if self.blocks.is_empty() && reason == FinishReason::Stop {
                    return Err(HarnessError::new(
                        "EMPTY_RESPONSE",
                        "DeepSeek Messages returned no content",
                    )
                    .retryable());
                }
                out.push(StreamChunk::Usage { usage: self.usage.clone() });
                let _ = &self.model;
                out.push(StreamChunk::Finish { reason, replay_state: None });
            }
            "ping" => {}
            _ => {}
        }
        Ok(out)
    }
}

fn update_usage(usage: &mut TokenUsage, raw: &Value) -> Result<()> {
    let fields = [
        ("input_tokens", 0),
        ("output_tokens", 1),
        ("cache_read_input_tokens", 2),
        ("cache_creation_input_tokens", 3),
    ];
    for (key, slot) in fields {
        if let Some(v) = raw.get(key) {
            let n = v.as_u64().ok_or_else(|| {
                HarnessError::new("MALFORMED_RESPONSE", format!("DeepSeek Messages stream: invalid {key}"))
            })?;
            match slot {
                0 => usage.input_tokens = n,
                1 => usage.output_tokens = n,
                2 => usage.cache_read_tokens = Some(n),
                3 => usage.cache_write_tokens = Some(n),
                _ => {}
            }
        }
    }
    Ok(())
}

// Keep LlmFailure referenced for downstream API completeness.
#[allow(dead_code)]
fn _failure(code: &str, message: &str) -> LlmFailure {
    LlmFailure::new(code, message)
}
