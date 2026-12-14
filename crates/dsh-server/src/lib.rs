//! Web runtime server: axum HTTP/SSE API over the Rust harness plus an
//! embedded single-page Web UI (served by Rust, all runtime logic in Rust).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock as StdRwLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use dsh_agent::{Agent, CreateAgentOptions, HarnessRuntime};
use dsh_config::{
    ProviderSettings, RuntimeConfig, Settings, SettingsModel, load_settings, save_settings,
};
use dsh_core::{ContentBlock, HarnessError, Message, Result, SessionBridge, now_ms, random_id};
use dsh_llm::builtin_models;
use dsh_tools::{ApprovalHandler, QuestionHandler};
use futures::stream::Stream;
use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};

mod ui;


pub(crate) struct PendingQuestion {
    pub(crate) id: String,
    pub(crate) session_id: String,
    pub(crate) questions: Value,
    pub(crate) tx: oneshot::Sender<Result<Value>>,
}

pub(crate) struct PendingApproval {
    pub(crate) id: String,
    pub(crate) session_id: String,
    pub(crate) tool_name: String,
    pub(crate) call_id: Option<String>,
    pub(crate) reason: Option<String>,
    pub(crate) tx: oneshot::Sender<Result<Value>>,
}

pub(crate) struct WebState {
    pub(crate) runtime: Arc<HarnessRuntime>,
    pub(crate) config: StdRwLock<RuntimeConfig>,
    pub(crate) pending_questions: Mutex<HashMap<String, PendingQuestion>>,
    pub(crate) pending_approvals: Mutex<HashMap<String, PendingApproval>>,
}

impl WebState {
    pub(crate) fn config_snapshot(&self) -> RuntimeConfig {
        self.config.read().unwrap().clone()
    }

    pub(crate) async fn ensure_agent_for(&self, session_id: Option<String>, cwd: Option<PathBuf>) -> Result<Arc<Agent>> {
        let cfg = self.config_snapshot();
        let cwd = cwd.unwrap_or_else(|| cfg.cwd.clone());
        self.runtime
            .ensure_agent(
                session_id,
                Some(cwd),
                Some(cfg.model.provider.clone()),
                Some(cfg.model.model.clone()),
                Some(cfg.model.reasoning_effort.clone()),
                None,
            )
            .await
    }
}

pub(crate) struct ApiError {
    pub(crate) status: StatusCode,
    pub(crate) code: String,
    pub(crate) message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "INVALID_REQUEST", message)
    }
    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "NOT_FOUND", message)
    }
    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", message)
    }
}

impl From<HarnessError> for ApiError {
    fn from(value: HarnessError) -> Self {
        let status = match value.code.as_str() {
            "SESSION_NOT_FOUND" | "NOT_FOUND" | "FS_NOT_FOUND" => StatusCode::NOT_FOUND,
            "INVALID_ARGS" | "INVALID_REQUEST" | "INVALID_CONFIG" | "INVALID_DIRECTORY" => StatusCode::BAD_REQUEST,
            "SESSION_ALREADY_EXISTS" | "SESSION_OCCUPIED" | "SESSION_ACTIVE" => StatusCode::CONFLICT,
            "UNKNOWN_PERMISSION_PRESET" => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self::new(status, value.code, value.message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": {"code": self.code, "message": self.message}})),
        )
            .into_response()
    }
}

pub(crate) type ApiResult<T> = std::result::Result<T, ApiError>;

struct QuestionBridge(Arc<WebState>);
struct ApprovalBridge(Arc<WebState>);

#[async_trait]
impl QuestionHandler for QuestionBridge {
    async fn ask(&self, session_id: &str, questions: Value) -> Result<Value> {
        let qlist = questions
            .get("questions")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let id = random_id("question");
        let (tx, rx) = oneshot::channel();
        self.0.pending_questions.lock().await.insert(
            id.clone(),
            PendingQuestion {
                id: id.clone(),
                session_id: session_id.to_string(),
                questions: qlist,
                tx,
            },
        );
        match tokio::time::timeout(Duration::from_secs(600), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                self.0.pending_questions.lock().await.remove(&id);
                Err(HarnessError::new("PROVIDER_ERROR", "question waiter was dropped"))
            }
            Err(_) => {
                self.0.pending_questions.lock().await.remove(&id);
                Err(HarnessError::new("TIMEOUT", "user question timed out"))
            }
        }
    }
}

#[async_trait]
impl ApprovalHandler for ApprovalBridge {
    async fn request(&self, payload: Value) -> Result<Value> {
        let session_id = payload
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let tool_name = payload
            .get("toolName")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let call_id = payload.get("callId").and_then(Value::as_str).map(str::to_string);
        let reason = payload.get("reason").and_then(Value::as_str).map(str::to_string);
        let id = random_id("approval");
        let (tx, rx) = oneshot::channel();
        self.0.pending_approvals.lock().await.insert(
            id.clone(),
            PendingApproval {
                id: id.clone(),
                session_id,
                tool_name,
                call_id,
                reason,
                tx,
            },
        );
        match tokio::time::timeout(Duration::from_secs(600), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                self.0.pending_approvals.lock().await.remove(&id);
                Ok(json!({"outcome": "cancelled"}))
            }
            Err(_) => {
                self.0.pending_approvals.lock().await.remove(&id);
                Ok(json!({"outcome": "cancelled"}))
            }
        }
    }
}

fn apply_settings_overrides(cfg: &mut RuntimeConfig, settings: &Settings) {
    if let Some(m) = &settings.model {
        if let Some(p) = &m.provider {
            cfg.model.provider = p.clone();
        }
        if let Some(mo) = &m.model {
            cfg.model.model = mo.clone();
        }
        if let Some(e) = &m.reasoning_effort {
            cfg.model.reasoning_effort = e.clone();
        }
        if let Some(t) = m.max_tokens {
            cfg.model.max_tokens = t;
        }
    }
    if let Some(p) = settings.providers.get(&cfg.model.provider) {
        if let Some(u) = &p.base_url {
            cfg.model.base_url = Some(u.clone());
        }
        if let Some(k) = &p.api_key {
            cfg.model.api_key = Some(k.clone());
        }
        if let Some(e) = &p.api_key_env {
            cfg.model.api_key_env = e.clone();
        }
        if let Some(proto) = &p.protocol {
            cfg.model.protocol = Some(proto.clone());
        }
    } else if cfg.model.provider.starts_with("deepseek") {
        if let Some(p) = settings.providers.get("deepseek") {
            if let Some(u) = &p.base_url {
                cfg.model.base_url = Some(u.clone());
            }
            if let Some(k) = &p.api_key {
                cfg.model.api_key = Some(k.clone());
            }
            if let Some(e) = &p.api_key_env {
                cfg.model.api_key_env = e.clone();
            }
        }
    }
    if let Some(mode) = &settings.permission_mode {
        cfg.permission_mode = mode.clone();
    }
    if let Some(pol) = &settings.approval_policy {
        cfg.approval_policy = pol.clone();
    }
}

fn effective_view(cfg: &RuntimeConfig, settings: &Settings) -> Value {
    json!({
        "provider": cfg.model.provider,
        "model": cfg.model.model,
        "baseUrl": cfg.model.resolved_base_url(),
        "reasoningEffort": cfg.model.reasoning_effort,
        "permissionMode": cfg.permission_mode,
        "approvalPolicy": cfg.approval_policy,
        "settingsVersion": settings.model.as_ref().map(|_| 1).unwrap_or(1),
    })
}

// ---------------------------------------------------------------------------
// HTML/assets

async fn serve_index(State(state): State<Arc<WebState>>, Query(q): Query<HashMap<String, String>>) -> Html<String> {
    Html(crate::ui::render_page(&state, q.get("session").map(String::as_str), None).await)
}

// ---------------------------------------------------------------------------
// Health / settings / models / tools

async fn health(State(state): State<Arc<WebState>>) -> Json<Value> {
    let cfg = state.config_snapshot();
    let settings = load_settings();
    Json(json!({
        "ok": true,
        "name": "deepseek-harness",
        "version": env!("CARGO_PKG_VERSION"),
        "runtime": "rust",
        "profile": cfg.profile,
        "effective": effective_view(&cfg, &settings),
        "liveAgents": state.runtime.live_agents().len(),
        "mcpErrors": state.runtime.mcp_errors,
    }))
}

async fn get_settings(State(state): State<Arc<WebState>>) -> Json<Value> {
    let settings = load_settings();
    let cfg = state.config_snapshot();
    Json(json!({
        "settings": settings,
        "effective": effective_view(&cfg, &settings),
    }))
}

pub(crate) async fn apply_settings_value(state: &Arc<WebState>, body: &Value) -> ApiResult<Value> {
    let obj = body.as_object().ok_or_else(|| ApiError::bad_request("settings body must be an object"))?;
    let mut settings = load_settings();
    if let Some(m) = obj.get("model").and_then(Value::as_object) {
        let model = settings.model.get_or_insert_with(SettingsModel::default);
        if let Some(p) = m.get("provider").and_then(Value::as_str) {
            model.provider = Some(p.to_string());
        }
        if let Some(mo) = m.get("model").and_then(Value::as_str) {
            model.model = Some(mo.to_string());
        }
        if let Some(e) = m.get("reasoning_effort").or_else(|| m.get("reasoningEffort")).and_then(Value::as_str) {
            if !matches!(e, "off" | "low" | "high" | "max") {
                return Err(ApiError::bad_request(format!(
                    "unsupported reasoning effort \"{e}\"; expected off, low, high, or max"
                )));
            }
            model.reasoning_effort = Some(e.to_string());
        }
        if let Some(t) = m.get("max_tokens").or_else(|| m.get("maxTokens")).and_then(Value::as_u64) {
            if t == 0 {
                return Err(ApiError::bad_request("max_tokens must be positive"));
            }
            model.max_tokens = Some(t);
        }
    }
    if let Some(providers) = obj.get("providers").and_then(Value::as_object) {
        for (name, value) in providers {
            let entry = settings.providers.entry(name.clone()).or_insert_with(ProviderSettings::default);
            if let Some(v) = value.as_object() {
                if let Some(u) = v.get("base_url").or_else(|| v.get("baseUrl")).and_then(Value::as_str) {
                    entry.base_url = if u.trim().is_empty() { None } else { Some(u.trim().to_string()) };
                }
                if let Some(k) = v.get("api_key").or_else(|| v.get("apiKey")).and_then(Value::as_str) {
                    entry.api_key = if k.trim().is_empty() { None } else { Some(k.trim().to_string()) };
                }
                if let Some(e) = v.get("api_key_env").or_else(|| v.get("apiKeyEnv")).and_then(Value::as_str) {
                    entry.api_key_env = if e.trim().is_empty() { None } else { Some(e.trim().to_string()) };
                }
                if let Some(p) = v.get("protocol").and_then(Value::as_str) {
                    entry.protocol = if p.trim().is_empty() { None } else { Some(p.trim().to_string()) };
                }
                if let Some(models) = v.get("models").and_then(Value::as_array) {
                    entry.models = models.iter().filter_map(Value::as_str).map(str::to_string).collect();
                }
            }
        }
    }
    if let Some(mode) = obj.get("permission_mode").or_else(|| obj.get("permissionMode")).and_then(Value::as_str) {
        if !matches!(mode, "read-only" | "workspace-write" | "danger-full-access" | "full-access" | "auto") {
            return Err(ApiError::bad_request(format!("unknown permission mode \"{mode}\"")));
        }
        settings.permission_mode = Some(mode.to_string());
    }
    if let Some(pol) = obj.get("approval_policy").or_else(|| obj.get("approvalPolicy")).and_then(Value::as_str) {
        if !matches!(pol, "ask" | "never") {
            return Err(ApiError::bad_request(format!("approval policy must be ask or never")));
        }
        settings.approval_policy = Some(pol.to_string());
    }
    save_settings(&settings)?;
    let mut cfg = state.config_snapshot();
    apply_settings_overrides(&mut cfg, &settings);
    state.runtime.router.reload(&cfg);
    *state.config.write().unwrap() = cfg.clone();
    Ok(json!({
        "settings": settings,
        "effective": effective_view(&cfg, &settings),
    }))
}

async fn post_settings(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(apply_settings_value(&state, &body).await?))
}

async fn list_providers(State(state): State<Arc<WebState>>) -> Json<Value> {
    let cfg = state.config_snapshot();
    let mut providers = Vec::new();
    for name in state.runtime.router.provider_names() {
        let models = match state.runtime.router.list_models(Some(&name)).await {
            Ok(m) => m,
            Err(_) => builtin_models(&name),
        };
        providers.push(json!({
            "id": name,
            "models": models.iter().map(|m| json!({
                "id": m.id, "provider": m.provider, "contextWindow": m.context_window,
                "maxTokens": m.max_tokens, "supportsImages": m.supports_images,
            })).collect::<Vec<_>>(),
        }));
    }
    Json(json!({
        "providers": providers,
        "default": {"provider": cfg.model.provider, "model": cfg.model.model},
    }))
}

async fn list_models(
    State(state): State<Arc<WebState>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let cfg = state.config_snapshot();
    let provider = q.get("provider").cloned().unwrap_or_else(|| cfg.model.provider.clone());
    let models = match state.runtime.router.list_models(Some(&provider)).await {
        Ok(m) => m,
        Err(_) => builtin_models(&provider),
    };
    Ok(Json(json!({
        "provider": provider,
        "default": cfg.model.model,
        "models": models.iter().map(|m| json!({
            "id": m.id, "provider": m.provider, "contextWindow": m.context_window,
            "maxTokens": m.max_tokens, "supportsImages": m.supports_images,
        })).collect::<Vec<_>>(),
    })))
}

async fn list_tools(State(state): State<Arc<WebState>>) -> Json<Value> {
    Json(json!({
        "tools": state.runtime.registry.schemas(),
        "mcpServers": state.runtime.tools.mcp.server_summaries(),
    }))
}

// ---------------------------------------------------------------------------
// Sessions

async fn list_sessions(State(state): State<Arc<WebState>>) -> ApiResult<Json<Value>> {
    let summaries = state.runtime.list_sessions()?;
    let live = state.runtime.live_agents();
    let mut sessions: Vec<Value> = summaries
        .into_iter()
        .map(|s| {
            let running = live.iter().any(|a| a.session_id == s.id && a.status() == "running");
            json!({
                "id": s.id,
                "title": s.title,
                "cwd": s.cwd,
                "createdAt": s.created_at,
                "updatedAt": s.updated_at,
                "eventCount": s.event_count,
                "origin": s.origin,
                "parentSession": s.parent_session,
                "running": running,
            })
        })
        .collect();
    // Include live agents that have no persisted listing yet.
    for agent in &live {
        if !sessions.iter().any(|s| s.get("id").and_then(Value::as_str) == Some(agent.session_id.as_str())) {
            sessions.push(json!({
                "id": agent.session_id,
                "title": Value::Null,
                "cwd": agent.cwd_string(),
                "createdAt": now_ms(),
                "updatedAt": now_ms(),
                "eventCount": 0,
                "running": agent.status() == "running",
            }));
        }
    }
    Ok(Json(json!({"sessions": sessions})))
}

async fn create_session(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let cfg = state.config_snapshot();
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cwd_raw = body
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| cfg.cwd.clone());
    if !cwd_raw.is_dir() {
        return Err(ApiError::bad_request(format!(
            "workspace directory \"{}\" does not exist",
            cwd_raw.display()
        )));
    }
    let cwd = std::fs::canonicalize(&cwd_raw).unwrap_or(cwd_raw);
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| cfg.model.provider.clone());
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| cfg.model.model.clone());
    if let Some(sid) = &id {
        if state.runtime.get_agent(sid).is_some() || state.runtime.store.resolve_path(sid).is_some() {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "SESSION_ALREADY_EXISTS",
                format!("session \"{sid}\" already exists"),
            ));
        }
    }
    let opts = CreateAgentOptions {
        session_id: id,
        cwd: Some(cwd),
        name: None,
        description: None,
        provider: Some(provider),
        model: Some(model),
        reasoning_effort: Some(cfg.model.reasoning_effort.clone()),
        max_tokens: None,
        permission_mode: None,
        approval_policy: None,
        parent: None,
        origin: None,
        delegation_depth: 0,
    };
    let agent = state.runtime.create_agent(opts).await?;
    let snapshot = agent.handle.snapshot().await;
    let sid = agent.session_id.clone();
    let title = snapshot.get("title").and_then(Value::as_str).map(str::to_string);
    let cwd_str = agent.cwd_string();
    Ok(Json(json!({
        "session": {
            "id": sid,
            "title": title,
            "cwd": cwd_str,
            "createdAt": snapshot.pointer("/header/createdAt"),
            "running": false,
        },
        "detail": snapshot,
    })))
}

async fn get_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> ApiResult<Json<Value>> {
    let mut detail = state.runtime.session_snapshot(&id).await?;
    if let Some(agent) = state.runtime.get_agent(&id) {
        if let Some(obj) = detail.as_object_mut() {
            obj.insert("running".into(), json!(agent.status() == "running"));
            obj.insert(
                "cwd".into(),
                json!(agent.cwd_string()),
            );
        }
    }
    Ok(Json(detail))
}

async fn delete_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> ApiResult<Json<Value>> {
    state.runtime.delete_session(&id).await?;
    Ok(Json(json!({"deleted": id})))
}

async fn cancel_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> ApiResult<Json<Value>> {
    let agent = state
        .runtime
        .get_agent(&id)
        .ok_or_else(|| ApiError::not_found(format!("session \"{id}\" is not running")))?;
    agent.cancel_turn("user").await;
    Ok(Json(json!({"cancelled": true, "sessionId": id})))
}

async fn fork_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> ApiResult<Json<Value>> {
    let fork = state.runtime.fork_agent(&id, None, None, Some("side")).await?;
    let detail = fork.handle.snapshot().await;
    Ok(Json(json!({"session": {"id": fork.session_id}, "detail": detail})))
}

fn blocks_from_body(body: &Value) -> ApiResult<(String, Option<String>)> {
    let zone = body
        .get("timeZone")
        .or_else(|| body.get("time_zone"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(text) = body.get("text").and_then(Value::as_str) {
        if text.trim().is_empty() {
            return Err(ApiError::bad_request("text must be non-empty"));
        }
        return Ok((text.to_string(), zone));
    }
    if let Some(blocks) = body.get("contentBlocks").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for b in blocks {
            if b.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
        }
        let text = parts.join("");
        if text.trim().is_empty() {
            return Err(ApiError::bad_request("contentBlocks contain no text"));
        }
        return Ok((text, zone));
    }
    Err(ApiError::bad_request("prompt requires text or contentBlocks"))
}

async fn prompt_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let (text, zone) = blocks_from_body(&body)?;
    let agent = state.ensure_agent_for(Some(id.clone()), None).await?;
    let start_seq = {
        let guard = agent.session.lock().await;
        guard.last_seq().map(|s| s + 1).unwrap_or(0)
    };
    // Native command routing for slash input.
    if text.trim().starts_with('/') && !text.trim().contains('\n') {
        if let Some(cmd) = agent.execute_command(text.trim()).await? {
            let mut final_response = cmd.text.clone();
            let mut reason: Option<Value> = None;
            if agent.has_pending_inbox().await && agent.status() == "idle" {
                let outcome = agent.run_until_idle().await?;
                let _ = agent.drain_descendants().await;
                final_response = agent
                    .last_result()
                    .unwrap_or(outcome.final_response.clone());
                reason = outcome.reason.clone();
            }
            let detail = agent.handle.snapshot().await;
            return Ok(Json(json!({
                "sessionId": agent.session_id,
                "command": {
                    "commandId": cmd.command_id,
                    "name": cmd.name,
                    "kind": cmd.kind,
                    "text": cmd.text,
                },
                "finalResponse": final_response,
                "reason": reason,
                "messages": detail.get("messages").cloned().unwrap_or(json!([])),
                "title": detail.get("title").cloned().unwrap_or(Value::Null),
            })));
        }
    }
    let zone = zone.unwrap_or_else(|| "UTC".to_string());
    let msg = Message::user_with_zone(text, Some(&zone));
    agent.enqueue_message(msg, "next-turn").await?;
    let outcome = agent.run_until_idle().await?;
    let _ = agent.drain_descendants().await;
    // If descendant notices drove extra turns, collect final state.
    let final_response = agent.last_result().unwrap_or(outcome.final_response.clone());
    let reason = {
        let guard = agent.session.lock().await;
        guard
            .last_turn_reason(start_seq)
            .or_else(|| outcome.reason.clone())
    };
    let error = outcome.error.as_ref().map(|e| {
        json!({"code": e.code, "message": e.message, "status": e.status})
    });
    let detail = agent.handle.snapshot().await;
    Ok(Json(json!({
        "sessionId": agent.session_id,
        "finalResponse": final_response,
        "reason": reason,
        "error": error,
        "messages": detail.get("messages").cloned().unwrap_or(json!([])),
        "todos": detail.get("todos").cloned().unwrap_or(json!([])),
        "goal": detail.get("goal").cloned().unwrap_or(Value::Null),
        "title": detail.get("title").cloned().unwrap_or(Value::Null),
    })))
}

async fn session_events(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Sse<impl Stream<Item = std::result::Result<Event, std::convert::Infallible>>> {
    let rx = state.runtime.events.subscribe().await;
    let stream = futures::stream::unfold((rx, id), |(mut rx, id)| async move {
        loop {
            match rx.recv().await {
                Ok(env) => {
                    let relevant = match env.topic.as_str() {
                        "session/event" | "session.status" => {
                            env.payload.get("sessionId").and_then(Value::as_str) == Some(id.as_str())
                        }
                        "agent/assistant-stream" => {
                            env.payload.get("sessionId").and_then(Value::as_str) == Some(id.as_str())
                        }
                        _ => false,
                    };
                    if relevant {
                        let event = Event::default()
                            .json_data(json!({"topic": env.topic, "payload": env.payload}))
                            .unwrap_or_else(|_| Event::default().comment("serialization error"));
                        return Some((Ok(event), (rx, id)));
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

// ---------------------------------------------------------------------------
// Workspaces / files (read-only)

fn workspace_roots(state: &WebState) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let cfg = state.config_snapshot();
    roots.push(cfg.cwd.clone());
    if let Ok(list) = state.runtime.list_sessions() {
        for s in list {
            if let Some(c) = s.cwd {
                roots.push(PathBuf::from(c));
            }
        }
    }
    for a in state.runtime.live_agents() {
        roots.push(PathBuf::from(a.cwd_string()));
    }
    for r in &cfg.additional_writable_roots {
        roots.push(r.clone());
    }
    roots
}

fn ensure_under_roots(state: &WebState, path: &Path) -> ApiResult<PathBuf> {
    let real = dsh_tools::sandbox::resolve_real(path);
    for root in workspace_roots(state) {
        let rr = dsh_tools::sandbox::resolve_real(&root);
        if real.starts_with(&rr) {
            return Ok(real);
        }
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "PATH_FORBIDDEN",
        format!("path \"{}\" is outside the configured workspaces", path.display()),
    ))
}

async fn list_workspaces(State(state): State<Arc<WebState>>) -> Json<Value> {
    let mut set = std::collections::BTreeSet::new();
    for r in workspace_roots(&state) {
        set.insert(r.to_string_lossy().to_string());
    }
    let workspaces: Vec<Value> = set.into_iter().map(|p| json!({"path": p})).collect();
    Json(json!({"workspaces": workspaces}))
}

async fn list_workspace_files(
    State(state): State<Arc<WebState>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let raw = q
        .get("path")
        .cloned()
        .unwrap_or_else(|| state.config_snapshot().cwd.to_string_lossy().to_string());
    let path = ensure_under_roots(&state, Path::new(&raw))?;
    let entries = std::fs::read_dir(&path)
        .map_err(|e| ApiError::bad_request(format!("cannot list \"{}\": {e}", path.display())))?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let meta = entry.metadata().ok();
        out.push(json!({
            "name": entry.file_name().to_string_lossy().to_string(),
            "path": entry.path().to_string_lossy().to_string(),
            "isDir": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
            "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
        }));
    }
    out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(Json(json!({"path": path.to_string_lossy().to_string(), "entries": out})))
}

async fn read_workspace_file(
    State(state): State<Arc<WebState>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let raw = q.get("path").cloned().ok_or_else(|| ApiError::bad_request("path is required"))?;
    let path = ensure_under_roots(&state, Path::new(&raw))?;
    let meta = std::fs::metadata(&path).map_err(|e| ApiError::not_found(e.to_string()))?;
    if !meta.is_file() {
        return Err(ApiError::bad_request("path is not a regular file"));
    }
    if meta.len() > 1_000_000 {
        return Err(ApiError::bad_request("file is larger than 1 MB"));
    }
    let bytes = std::fs::read(&path).map_err(|e| ApiError::internal(e.to_string()))?;
    let content = String::from_utf8_lossy(&bytes).to_string();
    Ok(Json(json!({
        "path": path.to_string_lossy().to_string(),
        "bytes": bytes.len(),
        "content": content,
    })))
}

// ---------------------------------------------------------------------------
// Questions / approvals endpoints

async fn list_questions(State(state): State<Arc<WebState>>) -> Json<Value> {
    let map = state.pending_questions.lock().await;
    let items: Vec<Value> = map
        .values()
        .map(|q| json!({"id": q.id, "sessionId": q.session_id, "questions": q.questions}))
        .collect();
    Json(json!({"questions": items}))
}

async fn answer_question(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let pending = state
        .pending_questions
        .lock()
        .await
        .remove(&id)
        .ok_or_else(|| ApiError::not_found(format!("unknown question \"{id}\"")))?;
    let result = if body.get("cancelled").and_then(Value::as_bool) == Some(true) {
        json!({"cancelled": true})
    } else {
        let answers = body
            .get("answers")
            .and_then(Value::as_array)
            .ok_or_else(|| ApiError::bad_request("answers must be an array"))?;
        json!({"answers": answers})
    };
    let _ = pending.tx.send(Ok(result));
    Ok(Json(json!({"ok": true})))
}

async fn list_approvals(State(state): State<Arc<WebState>>) -> Json<Value> {
    let map = state.pending_approvals.lock().await;
    let items: Vec<Value> = map
        .values()
        .map(|a| {
            json!({
                "id": a.id,
                "sessionId": a.session_id,
                "toolName": a.tool_name,
                "callId": a.call_id,
                "reason": a.reason,
            })
        })
        .collect();
    Json(json!({"approvals": items}))
}

async fn decide_approval(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let pending = state
        .pending_approvals
        .lock()
        .await
        .remove(&id)
        .ok_or_else(|| ApiError::not_found(format!("unknown approval \"{id}\"")))?;
    let outcome = body
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("rejected");
    if !matches!(outcome, "allowed-once" | "rejected" | "cancelled") {
        return Err(ApiError::bad_request("outcome must be allowed-once, rejected, or cancelled"));
    }
    let _ = pending.tx.send(Ok(Value::String(outcome.to_string())));
    Ok(Json(json!({"ok": true})))
}

// ---------------------------------------------------------------------------
// Run web server

const WEB_HELP: &str = r#"Usage: dsh --profile web [options]

Start the DeepSeek Harness Web UI.

Options:
  --port <port>     port to listen on (default 3080)
  --host <host>     host address to bind (default 127.0.0.1)
  --no-open         do not open a browser (this Rust build never opens one automatically)
  -h, --help        show this help

Environment:
  DSH_HOME          harness home directory (default ~/.dsh)
  DSH_WEB_PORT      default port override
"#;


async fn create_web_state(mut effective_cfg: RuntimeConfig) -> Result<Arc<WebState>> {
    let settings = load_settings();
    apply_settings_overrides(&mut effective_cfg, &settings);
    let runtime = HarnessRuntime::new(effective_cfg.clone()).await?;
    let state = Arc::new(WebState {
        runtime: runtime.clone(),
        config: StdRwLock::new(effective_cfg),
        pending_questions: Mutex::new(HashMap::new()),
        pending_approvals: Mutex::new(HashMap::new()),
    });
    runtime
        .tools
        .questions
        .set_handler(Arc::new(QuestionBridge(state.clone())));
    runtime
        .tools
        .approvals
        .set_handler(Arc::new(ApprovalBridge(state.clone())));
    Ok(state)
}

fn web_router(state: Arc<WebState>) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/ui/new-session", post(crate::ui::ui_new_session))
        .route("/ui/prompt", post(crate::ui::ui_prompt))
        .route("/ui/settings", post(crate::ui::ui_settings))
        .route("/ui/cancel", post(crate::ui::ui_cancel))
        .route("/ui/question", post(crate::ui::ui_question))
        .route("/ui/approval", post(crate::ui::ui_approval))
        .route("/api/health", get(health))
        .route("/api/settings", get(get_settings).post(post_settings))
        .route("/api/providers", get(list_providers))
        .route("/api/models", get(list_models))
        .route("/api/tools", get(list_tools))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/{id}",
            get(get_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/prompt", post(prompt_session))
        .route("/api/sessions/{id}/cancel", post(cancel_session))
        .route("/api/sessions/{id}/fork", post(fork_session))
        .route("/api/sessions/{id}/events", get(session_events))
        .route("/api/workspaces", get(list_workspaces))
        .route("/api/workspaces/files", get(list_workspace_files))
        .route("/api/workspaces/file", get(read_workspace_file))
        .route("/api/questions", get(list_questions))
        .route("/api/questions/{id}/answer", post(answer_question))
        .route("/api/approvals", get(list_approvals))
        .route("/api/approvals/{id}/decide", post(decide_approval))
        .with_state(state)
}

/// Start the Web server in a background task and return the bound port and
/// task handle. Used by the Rust desktop launcher and embedding hosts.
pub async fn spawn_web(
    config: RuntimeConfig,
    host: &str,
    port: u16,
) -> Result<(u16, tokio::task::JoinHandle<Result<()>>)> {
    let state = create_web_state(config).await?;
    let app = web_router(state.clone());
    let bind_addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| HarnessError::new("WEB_BIND_FAILED", format!("cannot bind {bind_addr}: {e}")))?;
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let handle = tokio::spawn(async move {
        let res = axum::serve(listener, app).await;
        state.runtime.tools.shutdown();
        res.map_err(|e| HarnessError::new("WEB_SERVE_FAILED", e.to_string()))
    });
    Ok((actual_port, handle))
}

pub async fn run_web(args: Vec<String>, config: RuntimeConfig) -> Result<i32> {
    let mut port: u16 = std::env::var("DSH_WEB_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3080);
    let mut host = "127.0.0.1".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print!("{WEB_HELP}");
                return Ok(0);
            }
            "--no-open" => {}
            "--port" | "-p" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or_else(|| HarnessError::invalid_args("--port requires a value"))?;
                port = v
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| HarnessError::invalid_args(format!("invalid port \"{v}\"")))?;
            }
            "--host" => {
                i += 1;
                host = args
                    .get(i)
                    .cloned()
                    .filter(|h| !h.trim().is_empty())
                    .ok_or_else(|| HarnessError::invalid_args("--host requires a value"))?;
            }
            other => {
                if let Some(v) = other.strip_prefix("--port=") {
                    port = v
                        .parse::<u16>()
                        .ok()
                        .filter(|p| *p > 0)
                        .ok_or_else(|| HarnessError::invalid_args(format!("invalid port \"{v}\"")))?;
                } else if let Some(v) = other.strip_prefix("--host=") {
                    host = v.to_string();
                } else {
                    return Err(HarnessError::invalid_args(format!(
                        "unknown web option \"{other}\"; use --help"
                    )));
                }
            }
        }
        i += 1;
    }
    // Apply persisted settings (Models page) before building the runtime.
    let settings = load_settings();
    let mut effective_cfg = config.clone();
    apply_settings_overrides(&mut effective_cfg, &settings);
    let state = create_web_state(effective_cfg).await?;
    let app = web_router(state.clone());
    let runtime = state.runtime.clone();

    let bind_addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| HarnessError::new("WEB_BIND_FAILED", format!("cannot bind {bind_addr}: {e}")))?;
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let display_host = if host == "0.0.0.0" || host == "::" {
        "127.0.0.1".to_string()
    } else {
        host.clone()
    };
    println!("\nDeepSeek Harness Web UI (Rust runtime {})", env!("CARGO_PKG_VERSION"));
    println!("  ➜  Local:   http://{display_host}:{actual_port}/");
    println!("  ➜  Profile: {}", state.config_snapshot().profile);
    let _ = std::io::Write::flush(&mut std::io::stdout());

    let shutdown_state = state.clone();
    let serve_res = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown_state.runtime.tools.shutdown();
        })
        .await;
    runtime.tools.shutdown();
    serve_res.map_err(|e| HarnessError::new("WEB_SERVE_FAILED", e.to_string()))?;
    Ok(0)
}

// Keep unused imports referenced for API stability.
#[allow(dead_code)]
fn _keep(_: ContentBlock, _: &dyn SessionBridge) {}
