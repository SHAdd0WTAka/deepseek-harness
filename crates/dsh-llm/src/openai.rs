//! OpenAI-compatible Chat Completions streaming adapter for custom provider
//! routes configured through settings (`protocol: openai`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use dsh_config::{ModelConfig, OPENCODE_BASE_URL, is_opencode_provider};
use dsh_core::{
    ContentBlock, FinishReason, HarnessError, Result, StreamChunk, TokenUsage, ToolSchema,
};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{ChunkStream, GenerateRequest, LlmProvider, builtin_models, sse::SseParser};

#[derive(Clone)]
pub struct OpenAiProvider {
    name: String,
    config: ModelConfig,
    cwd: PathBuf,
    include_managed: bool,
    client: reqwest::Client,
}

impl OpenAiProvider {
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
        }
    }

    fn chat_url(&self) -> String {
        let base = self
            .config
            .base_url
            .clone()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| {
                if is_opencode_provider(&self.config.provider) {
                    OPENCODE_BASE_URL.to_string()
                } else {
                    "https://api.openai.com/v1".to_string()
                }
            });
        let base = base.trim_end_matches('/');
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    async fn stream(&self, req: GenerateRequest) -> Result<ChunkStream> {
        let key = self
            .config
            .resolve_api_key(&self.cwd, self.include_managed)
            .unwrap_or_default();
        let body = serialize_openai_request(&req, &self.config)?;
        let mut builder = self
            .client
            .post(self.chat_url())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .json(&body);
        if !key.is_empty() {
            builder = builder.header("authorization", format!("Bearer {key}"));
        }
        let provider_name = if req.provider.trim().is_empty() {
            self.config.provider.as_str()
        } else {
            req.provider.as_str()
        };
        if is_opencode_provider(provider_name) {
            let session = match req.session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(id) if id.starts_with("ses_") => id.to_string(),
                Some(id) => format!("ses_{}", id.replace('-', "_")),
                None => format!("ses_dsh_{}", uuid::Uuid::new_v4().simple()),
            };
            builder = builder.header("x-opencode-session", session);
        }
        if req.cancel.is_cancelled() {
            return Err(HarnessError::aborted());
        }
        let response = tokio::select! {
            _ = req.cancel.cancelled() => return Err(HarnessError::aborted()),
            res = builder.send() => res.map_err(|e| HarnessError::new("TRANSPORT", format!("OpenAI-compatible transport failed: {e}")))?,
        };
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(HarnessError::new(
                if status.as_u16() == 401 || status.as_u16() == 403 {
                    "AUTH"
                } else if status.as_u16() == 429 {
                    "RATE_LIMIT"
                } else if status.as_u16() >= 500 {
                    "SERVER"
                } else {
                    "INVALID_REQUEST"
                },
                format!("OpenAI-compatible request failed ({}): {}", status.as_u16(), text),
            )
            .with_status(status.as_u16()));
        }
        let (tx, rx) = mpsc::channel::<Result<StreamChunk>>(128);
        let cancel = req.cancel.clone();
        let mut bytes_stream = response.bytes_stream();
        tokio::spawn(async move {
            let mut parser = SseParser::new();
            let mut state = OpenAiTranslator::default();
            let mut done = false;
            loop {
                let next = tokio::select! {
                    _ = cancel.cancelled() => {
                        let _ = tx.send(Err(HarnessError::aborted())).await;
                        return;
                    }
                    r = tokio::time::timeout(Duration::from_millis(300_000), bytes_stream.next()) => r,
                };
                let chunk = match next {
                    Ok(Some(Ok(b))) => b,
                    Ok(Some(Err(e))) => {
                        let _ = tx.send(Err(HarnessError::new("TRANSPORT", e.to_string()))).await;
                        return;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        let _ = tx.send(Err(HarnessError::new("TIMEOUT", "OpenAI-compatible stream idle timeout"))).await;
                        return;
                    }
                };
                for (_, data) in parser.push(&chunk) {
                    let data = data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    if data == "[DONE]" {
                        done = true;
                        break;
                    }
                    let raw: Value = match serde_json::from_str(data) {
                        Ok(v) => v,
                        Err(_) => {
                            let _ = tx.send(Err(HarnessError::new("MALFORMED_RESPONSE", "invalid OpenAI SSE JSON"))).await;
                            return;
                        }
                    };
                    match state.handle(&raw) {
                        Ok(items) => {
                            for item in items {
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
                }
                if done {
                    break;
                }
            }
            match state.finish() {
                Ok(items) => {
                    for item in items {
                        let _ = tx.send(Ok(item)).await;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        });
        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
    }

    async fn list_models(&self) -> Result<Vec<crate::ModelInfo>> {
        Ok(builtin_models(&self.name))
    }
}

fn opencode_wire_model(provider: &str, model: &str) -> String {
    let provider = provider.trim();
    if provider == "opencode-go" {
        let bare = model
            .strip_prefix("opencode-go/")
            .or_else(|| model.strip_prefix("opencode/"))
            .unwrap_or(model);
        format!("opencode-go/{bare}")
    } else if provider == "opencode" {
        let bare = model
            .strip_prefix("opencode/")
            .or_else(|| model.strip_prefix("opencode-go/"))
            .unwrap_or(model);
        format!("opencode/{bare}")
    } else {
        model.to_string()
    }
}

fn serialize_openai_request(req: &GenerateRequest, cfg: &ModelConfig) -> Result<Value> {
    let provider = if req.provider.trim().is_empty() {
        cfg.provider.as_str()
    } else {
        req.provider.as_str()
    };
    let mut messages = Vec::new();
    if let Some(s) = &req.system {
        messages.push(json!({"role": "system", "content": s}));
    }
    for m in &req.messages {
        match m.role.as_str() {
            "system" | "developer" => {
                messages.push(json!({"role": "system", "content": m.text()}));
            }
            "user" => {
                messages.push(json!({"role": "user", "content": m.text()}));
            }
            "assistant" => {
                let mut msg = json!({"role": "assistant", "content": m.text()});
                let calls: Vec<Value> = m
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolCall { id, name, arguments } => Some(json!({
                            "id": id, "type": "function",
                            "function": {"name": name, "arguments": arguments}
                        })),
                        _ => None,
                    })
                    .collect();
                if !calls.is_empty() {
                    msg["tool_calls"] = Value::Array(calls);
                }
                messages.push(msg);
            }
            "tool" => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                    "content": m.text(),
                }));
            }
            _ => {}
        }
    }
    let model = if is_opencode_provider(provider) {
        opencode_wire_model(provider, &req.model)
    } else {
        req.model.clone()
    };
    let mut body = json!({
        "model": model,
        "stream": true,
        "messages": messages,
        "max_tokens": req.max_tokens.unwrap_or(cfg.max_tokens),
    });
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req.tools.iter().map(openai_tool).collect();
        body["tools"] = Value::Array(tools);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    Ok(body)
}

fn openai_tool(t: &ToolSchema) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": t.name,
            "description": t.description,
            "parameters": t.parameters,
        }
    })
}

#[derive(Default)]
struct OpenAiTranslator {
    text_started: bool,
    reasoning_started: bool,
    text_index: usize,
    reasoning_index: usize,
    tool_indices: HashMap<usize, usize>,
    tool_state: HashMap<usize, (String, String, String)>,
    next_index: usize,
    usage: TokenUsage,
    finish: Option<FinishReason>,
    saw_any: bool,
}

impl OpenAiTranslator {
    fn handle(&mut self, raw: &Value) -> Result<Vec<StreamChunk>> {
        let mut out = Vec::new();
        if let Some(usage) = raw.get("usage").filter(|u| !u.is_null()) {
            if let Some(n) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.usage.input_tokens = n;
            }
            if let Some(n) = usage.get("completion_tokens").and_then(Value::as_u64) {
                self.usage.output_tokens = n;
            }
            if let Some(n) = usage.pointer("/completion_tokens_details/reasoning_tokens").and_then(Value::as_u64) {
                self.usage.reasoning_tokens = Some(n);
            }
        }
        let Some(choice) = raw.pointer("/choices/0") else {
            return Ok(out);
        };
        let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
        if let Some(reasoning) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
        {
            if !reasoning.is_empty() {
                if !self.reasoning_started {
                    self.reasoning_started = true;
                    self.reasoning_index = self.next_index;
                    self.next_index += 1;
                    out.push(StreamChunk::BlockStart {
                        index: self.reasoning_index,
                        block_type: "reasoning".into(),
                    });
                }
                self.saw_any = true;
                out.push(StreamChunk::ReasoningDelta {
                    index: self.reasoning_index,
                    text: reasoning.to_string(),
                });
            }
        }
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            if !text.is_empty() {
                if !self.text_started {
                    self.text_started = true;
                    self.text_index = self.next_index;
                    self.next_index += 1;
                    out.push(StreamChunk::BlockStart {
                        index: self.text_index,
                        block_type: "text".into(),
                    });
                }
                self.saw_any = true;
                out.push(StreamChunk::TextDelta {
                    index: self.text_index,
                    text: text.to_string(),
                });
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, call) in calls.iter().enumerate() {
                let wire_index = call.get("index").and_then(Value::as_u64).unwrap_or(pos as u64) as usize;
                let local = if let Some(idx) = self.tool_indices.get(&wire_index) {
                    *idx
                } else {
                    let idx = self.next_index;
                    self.next_index += 1;
                    self.tool_indices.insert(wire_index, idx);
                    self.tool_state.insert(wire_index, (String::new(), String::new(), String::new()));
                    out.push(StreamChunk::BlockStart {
                        index: idx,
                        block_type: "tool-call".into(),
                    });
                    idx
                };
                let state = self.tool_state.get_mut(&wire_index).unwrap();
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        state.0 = id.to_string();
                    }
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    if !name.is_empty() {
                        state.1.push_str(name);
                    }
                }
                let args = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                state.2.push_str(args);
                self.saw_any = true;
                out.push(StreamChunk::ToolCallDelta {
                    index: local,
                    id: state.0.clone(),
                    name: if state.1.is_empty() { None } else { Some(state.1.clone()) },
                    arguments_delta: args.to_string(),
                });
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish = Some(match reason {
                "stop" => FinishReason::Stop,
                "tool_calls" => FinishReason::ToolCalls,
                "length" => FinishReason::MaxTokens,
                _ => FinishReason::Stop,
            });
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<StreamChunk>> {
        let mut out = Vec::new();
        if self.text_started {
            // Text block is closed without retained full text here only if no
            // consumer assembled it; reconstruct from deltas is not needed for
            // Chrome consumers because the loop accumulates deltas. Emit a final
            // empty text block end with placeholder text is avoided by keeping
            // block end responsibility on the consumer for OpenAI streams.
        }
        if self.saw_any {
            // Close blocks without losing text is handled by the agent's
            // accumulator, which uses deltas and finalizes open blocks itself.
        }
        let reason = self.finish.clone().unwrap_or(FinishReason::Stop);
        self.usage.total_tokens = Some(self.usage.input_tokens + self.usage.output_tokens);
        out.push(StreamChunk::Usage { usage: self.usage.clone() });
        out.push(StreamChunk::Finish { reason, replay_state: None });
        Ok(out)
    }
}
