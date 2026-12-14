//! Rust SDK client for the stdio JSON-RPC protocol. Spawns `dsh --profile sdk`
//! (or any compatible runtime) and exposes typed request helpers plus a
//! high-level `run` that collects the activity interval.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use dsh_core::{HarnessError, Result};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Notify, oneshot};

struct ClientShared {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: StdMutex<HashMap<u64, oneshot::Sender<Value>>>,
    notifications: StdMutex<VecDeque<Value>>,
    notify: Notify,
    approval_outcome: StdMutex<String>,
    question_answer: StdMutex<Option<Value>>,
}

pub struct RunResult {
    pub session_id: String,
    pub final_response: String,
    pub finish_reason: Option<String>,
    pub notifications: Vec<Value>,
}

pub struct SdkClient {
    child: Child,
    shared: Arc<ClientShared>,
    next_id: AtomicU64,
}

impl SdkClient {
    /// Spawn a runtime process. `env` entries are added to the inherited
    /// environment (`DSH_HOME` is required for isolation in tests).
    pub fn spawn(
        program: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&Path>,
    ) -> Result<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        for (k, v) in env {
            cmd.env(k, v);
        }
        if let Some(c) = cwd {
            cmd.current_dir(c);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| HarnessError::new("SDK_SPAWN_FAILED", format!("failed to spawn {program}: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::new("SDK_SPAWN_FAILED", "child has no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::new("SDK_SPAWN_FAILED", "child has no stdout"))?;
        let shared = Arc::new(ClientShared {
            stdin: Arc::new(Mutex::new(stdin)),
            pending: StdMutex::new(HashMap::new()),
            notifications: StdMutex::new(VecDeque::new()),
            notify: Notify::new(),
            approval_outcome: StdMutex::new("rejected".into()),
            question_answer: StdMutex::new(None),
        });
        let reader_shared = shared.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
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
                        // Server-to-client request.
                        let response = match method.as_str() {
                            "approval/request" => {
                                let outcome = reader_shared.approval_outcome.lock().unwrap().clone();
                                json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}})
                            }
                            "user-question/ask" => {
                                let answer = reader_shared
                                    .question_answer
                                    .lock()
                                    .unwrap()
                                    .clone()
                                    .unwrap_or_else(|| json!({"cancelled": true}));
                                json!({"jsonrpc": "2.0", "id": id, "result": answer})
                            }
                            _ => json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": {"code": -32601, "message": format!("unsupported client request: {method}")}
                            }),
                        };
                        let mut stdin = reader_shared.stdin.lock().await;
                        let line = serde_json::to_string(&response).unwrap_or_else(|_| "{}".into());
                        let _ = stdin.write_all(line.as_bytes()).await;
                        let _ = stdin.write_all(b"\n").await;
                        let _ = stdin.flush().await;
                    }
                    (Some(id), None) => {
                        if let Some(numeric) = id.as_u64() {
                            if let Some(tx) = reader_shared.pending.lock().unwrap().remove(&numeric) {
                                let _ = tx.send(msg);
                            }
                        }
                    }
                    (None, Some(_)) => {
                        reader_shared.notifications.lock().unwrap().push_back(msg);
                        reader_shared.notify.notify_waiters();
                    }
                    (None, None) => {}
                }
            }
            let mut pending = reader_shared.pending.lock().unwrap();
            for (_, tx) in pending.drain() {
                let _ = tx.send(json!({"error": {"code": -32000, "message": "runtime closed stdout"}}));
            }
        });
        Ok(Self {
            child,
            shared,
            next_id: AtomicU64::new(1),
        })
    }

    pub fn set_approval_outcome(&self, outcome: &str) {
        *self.shared.approval_outcome.lock().unwrap() = outcome.to_string();
    }

    pub fn set_question_answer(&self, answer: Value) {
        *self.shared.question_answer.lock().unwrap() = Some(answer);
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        {
            let mut stdin = self.shared.stdin.lock().await;
            let line = serde_json::to_string(&frame).unwrap_or_else(|_| "{}".into());
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| HarnessError::new("SDK_WRITE_FAILED", e.to_string()))?;
            stdin
                .write_all(b"\n")
                .await
                .map_err(|e| HarnessError::new("SDK_WRITE_FAILED", e.to_string()))?;
            stdin
                .flush()
                .await
                .map_err(|e| HarnessError::new("SDK_WRITE_FAILED", e.to_string()))?;
        }
        let response = tokio::time::timeout(Duration::from_secs(300), rx)
            .await
            .map_err(|_| {
                self.shared.pending.lock().unwrap().remove(&id);
                HarnessError::new("SDK_TIMEOUT", format!("request {method} timed out"))
            })?
            .map_err(|_| HarnessError::new("SDK_TRANSPORT", "runtime closed before responding"))?;
        if let Some(err) = response.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("JSON-RPC error")
                .to_string();
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
            return Err(HarnessError::new(format!("RPC_{code}"), message));
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    pub async fn initialize(
        &self,
        cwd: &str,
        provider: &str,
        model: &str,
        reasoning_effort: Option<&str>,
        max_tokens: Option<u64>,
        approval_requests: bool,
        user_questions: bool,
    ) -> Result<Value> {
        let mut params = json!({
            "cwd": cwd,
            "provider": provider,
            "model": model,
            "approvalRequests": approval_requests,
        });
        if let Some(e) = reasoning_effort {
            params["reasoningEffort"] = json!(e);
        }
        if let Some(t) = max_tokens {
            params["maxTokens"] = json!(t);
        }
        if user_questions {
            params["capabilities"] = json!({"userQuestions": true});
        }
        self.request("initialize", params).await
    }

    pub async fn session_prompt(&self, session_id: &str, blocks: Value, time_zone: Option<&str>) -> Result<Value> {
        let mut params = json!({"sessionId": session_id, "contentBlocks": blocks});
        if let Some(z) = time_zone {
            params["timeZone"] = json!(z);
        }
        self.request("session/prompt", params).await
    }

    pub async fn session_query(&self, session_id: &str, blocks: Value, time_zone: Option<&str>) -> Result<Value> {
        let mut params = json!({"sessionId": session_id, "contentBlocks": blocks});
        if let Some(z) = time_zone {
            params["timeZone"] = json!(z);
        }
        self.request("session/query", params).await
    }

    pub async fn session_resume(&self, session_id: &str, permission_mode: Option<&str>) -> Result<Value> {
        let mut params = json!({"sessionId": session_id});
        if let Some(m) = permission_mode {
            params["permissionMode"] = json!(m);
        }
        self.request("session/resume", params).await
    }

    pub async fn session_wait(&self, session_id: &str) -> Result<Value> {
        self.request("session/wait", json!({"sessionId": session_id}))
            .await
    }

    pub async fn working_directory_get(&self, session_id: &str) -> Result<String> {
        let r = self
            .request("session/working-directory/get", json!({"sessionId": session_id}))
            .await?;
        Ok(r.get("cwd").and_then(Value::as_str).unwrap_or("").to_string())
    }

    pub async fn working_directory_set(&self, session_id: &str, path: &str) -> Result<String> {
        let r = self
            .request(
                "session/working-directory/set",
                json!({"sessionId": session_id, "path": path}),
            )
            .await?;
        Ok(r.get("cwd").and_then(Value::as_str).unwrap_or("").to_string())
    }

    pub async fn shutdown(&self) -> Result<Value> {
        self.request("shutdown", json!({})).await
    }

    pub fn clear_notifications(&self) {
        self.shared.notifications.lock().unwrap().clear();
    }

    pub fn buffered_notifications(&self) -> Vec<Value> {
        self.shared.notifications.lock().unwrap().iter().cloned().collect()
    }

    pub async fn next_notification(&self, timeout: Duration) -> Option<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(n) = self.shared.notifications.lock().unwrap().pop_front() {
                return Some(n);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            tokio::select! {
                _ = self.shared.notify.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// High-level `run`: submit text/content blocks through `session/query`,
    /// wait for completion, and aggregate the root-session activity interval.
    pub async fn run(&self, session_id: &str, input: impl Into<Value>, time_zone: Option<&str>) -> Result<RunResult> {
        let input: Value = input.into();
        let blocks = match input {
            Value::String(s) => json!([{"type": "text", "text": s}]),
            Value::Array(a) => Value::Array(a),
            other => return Err(HarnessError::invalid_args(format!("unsupported input: {other}"))),
        };
        self.clear_notifications();
        let response = self.session_query(session_id, blocks, time_zone).await?;
        let is_command = response.get("kind").and_then(Value::as_str) == Some("command");
        if is_command {
            let command_id = response
                .pointer("/execution/commandId")
                .and_then(Value::as_str)
                .map(str::to_string);
            // Wait for session.query.completed matching this command (may already be queued).
            let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
            let mut notifications = Vec::new();
            let mut completed: Option<Value> = None;
            loop {
                while let Some(n) = self.shared.notifications.lock().unwrap().pop_front() {
                    if n.get("method").and_then(Value::as_str) == Some("session.query.completed") {
                        let matches = command_id.is_none()
                            || n.pointer("/params/commandId").and_then(Value::as_str) == command_id.as_deref();
                        if matches {
                            completed = n.get("params").cloned();
                            notifications.push(n);
                            break;
                        }
                    }
                    notifications.push(n);
                }
                if completed.is_some() || tokio::time::Instant::now() >= deadline {
                    break;
                }
                match self.next_notification(Duration::from_millis(50)).await {
                    Some(n) => {
                        if n.get("method").and_then(Value::as_str) == Some("session.query.completed") {
                            let matches = command_id.is_none()
                                || n.pointer("/params/commandId").and_then(Value::as_str) == command_id.as_deref();
                            if matches {
                                completed = n.get("params").cloned();
                            }
                        }
                        notifications.push(n);
                    }
                    None => {}
                }
            }
            let result_kind = response.pointer("/execution/result/kind").and_then(Value::as_str);
            let handler_text = response
                .pointer("/execution/result/text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let (final_response, finish_reason) = match completed {
                Some(p) => (
                    p.get("finalResponse").and_then(Value::as_str).unwrap_or("").to_string(),
                    p.get("finishReason").and_then(Value::as_str).map(str::to_string),
                ),
                None => (
                    handler_text,
                    Some(if result_kind == Some("success") { "completed".into() } else { "error".into() }),
                ),
            };
            return Ok(RunResult {
                session_id: session_id.to_string(),
                final_response,
                finish_reason,
                notifications,
            });
        }
        // Ordinary prompt: wait for root idle and managed descendants.
        self.session_wait(session_id).await?;
        tokio::time::sleep(Duration::from_millis(40)).await;
        let notifications: Vec<Value> = self
            .shared
            .notifications
            .lock()
            .unwrap()
            .drain(..)
            .collect();
        let mut final_response = String::new();
        let mut finish_reason: Option<String> = None;
        for n in &notifications {
            if n.get("method").and_then(Value::as_str) != Some("session.event") {
                continue;
            }
            if n.pointer("/params/sessionId").and_then(Value::as_str) != Some(session_id) {
                continue;
            }
            let Some(ev) = n.pointer("/params/event") else { continue };
            match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                "assistant/message" => {
                    let text: String = ev
                        .pointer("/data/message/content")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                                .filter_map(|b| b.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .unwrap_or_default();
                    if !text.is_empty() {
                        final_response = text;
                    }
                }
                "turn/end" => {
                    finish_reason = ev
                        .pointer("/data/reason/kind")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                _ => {}
            }
        }
        Ok(RunResult {
            session_id: session_id.to_string(),
            final_response,
            finish_reason,
            notifications,
        })
    }

    pub async fn wait_exit(&mut self) -> Option<std::process::ExitStatus> {
        tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .ok()
            .and_then(|r| r.ok())
    }

    pub fn kill(&mut self) {
        let _ = self.child.start_kill();
    }
}
