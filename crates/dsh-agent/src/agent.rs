//! The concrete Rust agent loop: inbox/turn/step lifecycle, prompt assembly,
//! streaming model calls with retries, tool execution, goal continuation,
//! compaction, commands, and subagent orchestration.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use dsh_core::{
    CancelToken, ContentBlock, FinishReason, HarnessError, Message, Result, SessionBridge,
    SessionEventInput, StreamChunk, SubagentControl, SurfaceOp, TokenUsage, Tool,
    ToolContext, ToolOutput, now_ms, random_id, util::format_time_ms,
};
use dsh_llm::GenerateRequest;
use dsh_session::Session;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};

use crate::runtime::{AgentInitOptions, HarnessRuntime};
use crate::session_handle::{SessionHandle, append_baseline_policy, fallback_title};

#[derive(Clone)]
struct InboxItem {
    message: Message,
}

struct BlockAccum {
    kind: String,
    text: String,
    id: String,
    name: String,
    args: String,
    closed: bool,
}

struct StreamAccum {
    blocks: Vec<BlockAccum>,
    usage: Option<TokenUsage>,
    finish: Option<FinishReason>,
}

impl StreamAccum {
    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            usage: None,
            finish: None,
        }
    }

    fn ensure(&mut self, index: usize) -> &mut BlockAccum {
        while self.blocks.len() <= index {
            self.blocks.push(BlockAccum {
                kind: "unknown".into(),
                text: String::new(),
                id: String::new(),
                name: String::new(),
                args: String::new(),
                closed: false,
            });
        }
        &mut self.blocks[index]
    }

    fn push_chunk(&mut self, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::BlockStart { index, block_type } => {
                let b = self.ensure(*index);
                b.kind = match block_type.as_str() {
                    "reasoning" => "reasoning".into(),
                    "tool-call" => "tool-call".into(),
                    _ => "text".into(),
                };
            }
            StreamChunk::TextDelta { index, text } => {
                let b = self.ensure(*index);
                if b.kind == "unknown" {
                    b.kind = "text".into();
                }
                b.text.push_str(text);
            }
            StreamChunk::ReasoningDelta { index, text } => {
                let b = self.ensure(*index);
                if b.kind == "unknown" {
                    b.kind = "reasoning".into();
                }
                b.text.push_str(text);
            }
            StreamChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let b = self.ensure(*index);
                b.kind = "tool-call".into();
                if !id.is_empty() {
                    b.id = id.clone();
                }
                if let Some(n) = name {
                    if !n.is_empty() {
                        b.name = n.clone();
                    }
                }
                b.args.push_str(arguments_delta);
            }
            StreamChunk::BlockEnd { index, block } => {
                let b = self.ensure(*index);
                match block {
                    ContentBlock::Text { text } => {
                        b.kind = "text".into();
                        if !text.is_empty() {
                            b.text = text.clone();
                        }
                    }
                    ContentBlock::Reasoning { text } => {
                        b.kind = "reasoning".into();
                        if !text.is_empty() {
                            b.text = text.clone();
                        }
                    }
                    ContentBlock::ToolCall { id, name, arguments } => {
                        b.kind = "tool-call".into();
                        b.id = id.clone();
                        b.name = name.clone();
                        if !arguments.is_empty() {
                            b.args = arguments.clone();
                        }
                    }
                    _ => {}
                }
                b.closed = true;
            }
            StreamChunk::Usage { usage } => self.usage = Some(usage.clone()),
            StreamChunk::Finish { reason, .. } => self.finish = Some(reason.clone()),
        }
    }

    fn finalize(&self, partial_only: bool) -> Vec<ContentBlock> {
        let mut out = Vec::new();
        for b in &self.blocks {
            match b.kind.as_str() {
                "text" => {
                    if !b.text.is_empty() || !partial_only {
                        out.push(ContentBlock::Text { text: b.text.clone() });
                    }
                }
                "reasoning" => {
                    if !b.text.is_empty() || !partial_only {
                        out.push(ContentBlock::Reasoning { text: b.text.clone() });
                    }
                }
                "tool-call" if !partial_only => {
                    let args = if b.args.trim().is_empty() {
                        "{}".to_string()
                    } else {
                        b.args.clone()
                    };
                    out.push(ContentBlock::ToolCall {
                        id: b.id.clone(),
                        name: b.name.clone(),
                        arguments: args,
                    });
                }
                _ => {}
            }
        }
        if partial_only {
            // Cancelled attempts keep delivered text/reasoning only and drop
            // empty blocks.
            out.retain(|b| match b {
                ContentBlock::Text { text } => !text.is_empty(),
                ContentBlock::Reasoning { text } => !text.is_empty(),
                _ => false,
            });
        }
        out
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunOutcome {
    pub session_id: String,
    pub final_response: String,
    pub reason: Option<Value>,
    pub turns: u64,
    pub error: Option<HarnessError>,
}

#[derive(Debug, Clone)]
pub struct CommandResult {
    pub command_id: String,
    pub name: String,
    pub text: String,
    pub kind: String,
}

enum AttemptOutcome {
    Completed {
        blocks: Vec<ContentBlock>,
        usage: Option<TokenUsage>,
        finish: FinishReason,
        records: Vec<Value>,
    },
    Cancelled {
        partial_blocks: Vec<ContentBlock>,
        records: Vec<Value>,
        had_content: bool,
    },
    Failed {
        error: HarnessError,
        records: Vec<Value>,
    },
}

pub struct Agent {
    pub session_id: String,
    pub name: String,
    pub description: String,
    pub depth: u32,
    pub session: Arc<Mutex<Session>>,
    pub handle: Arc<SessionHandle>,
    pub runtime: Arc<HarnessRuntime>,
    pub cwd: Arc<RwLock<PathBuf>>,
    provider: RwLock<String>,
    model: RwLock<String>,
    reasoning_effort: RwLock<Option<String>>,
    max_tokens: RwLock<Option<u64>>,
    inbox: Mutex<VecDeque<InboxItem>>,
    inbox_lock: Mutex<()>,
    inbox_notify: Notify,
    cancel: Mutex<Option<CancelToken>>,
    status: RwLock<String>,
    self_weak: OnceLock<Weak<Agent>>,
    parent: std::sync::Mutex<Option<Weak<Agent>>>,
    children: Mutex<Vec<Arc<Agent>>>,
    run_lock: Mutex<()>,
    last_system: Mutex<Option<(u64, String)>>,
    last_runtime_context: Mutex<Option<String>>,
    skill_catalog_sent: Mutex<bool>,
    child_counter: AtomicU64,
    last_result: RwLock<Option<String>>,
    active_host: Arc<std::sync::Mutex<String>>,
}

impl Agent {
    pub async fn new(
        runtime: Arc<HarnessRuntime>,
        session: Session,
        opts: AgentInitOptions,
    ) -> Result<Arc<Self>> {
        let session_id = session.id().to_string();
        let cwd_path = session
            .header
            .cwd
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime.config.cwd.clone());
        // Resume model selection from log when present.
        let saved_selection = session.model_selection();
        let mut provider = opts
            .provider
            .clone()
            .unwrap_or_else(|| runtime.router.default_provider.clone());
        let mut model = opts
            .model
            .clone()
            .unwrap_or_else(|| runtime.router.default_model.clone());
        let mut effort = opts.reasoning_effort.clone();
        if let Some(sel) = &saved_selection {
            if let Some(p) = sel.get("provider").and_then(Value::as_str) {
                provider = p.to_string();
            }
            if let Some(m) = sel.get("model").and_then(Value::as_str) {
                model = m.to_string();
            }
            if let Some(e) = sel.get("reasoningEffort").and_then(Value::as_str) {
                effort = Some(e.to_string());
            }
        }
        let session = Arc::new(Mutex::new(session));
        let handle = Arc::new(SessionHandle::new(session.clone(), runtime.events.clone()));
        let permission_mode = runtime
            .config
            .permission_mode
            .clone();
        let approval_policy = runtime.config.approval_policy.clone();
        append_baseline_policy(&handle, &permission_mode, &approval_policy).await?;
        // Persist explicit model selection when the caller overrides defaults
        // on a fresh session (or changes it on resume).
        if opts.provider.is_some() || opts.model.is_some() || opts.reasoning_effort.is_some() {
            let changed = saved_selection
                .as_ref()
                .map(|s| {
                    s.get("provider").and_then(Value::as_str) != Some(provider.as_str())
                        || s.get("model").and_then(Value::as_str) != Some(model.as_str())
                        || s.get("reasoningEffort").and_then(Value::as_str)
                            != effort.as_deref()
                })
                .unwrap_or(true);
            if changed {
                let mut data = json!({"provider": provider, "model": model});
                if let Some(e) = &effort {
                    data["reasoningEffort"] = json!(e);
                }
                handle.append_simple("model/selection", data).await?;
            }
        }
        // Restore last system prompt text/seq for change detection.
        let last_system = {
            let guard = session.lock().await;
            guard
                .events
                .iter()
                .rev()
                .find(|e| e.event_type == "system/message")
                .and_then(|e| {
                    let msg: Message = serde_json::from_value(e.data.get("message")?.clone()).ok()?;
                    Some((e.seq(), msg.text()))
                })
        };
        let last_runtime_context = {
            let guard = session.lock().await;
            guard
                .events
                .iter()
                .rev()
                .find(|e| {
                    e.event_type == "user/message"
                        && e.data
                            .get("source")
                            .and_then(|s| s.get("kind"))
                            .and_then(Value::as_str)
                            == Some("runtime-context")
                })
                .and_then(|e| {
                    e.data
                        .get("content")
                        .and_then(Value::as_array)
                        .and_then(|arr| arr.first())
                        .and_then(|b| b.get("text"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
        };
        let skill_catalog_sent = {
            let guard = session.lock().await;
            guard.events.iter().any(|e| {
                e.event_type == "user/message"
                    && e.data
                        .get("source")
                        .and_then(|s| s.get("kind"))
                        .and_then(Value::as_str)
                        == Some("skill-catalog")
            })
        };
        let agent = Arc::new(Self {
            session_id: session_id.clone(),
            name: opts.name.clone().unwrap_or_else(|| "lead".into()),
            description: opts.description.clone().unwrap_or_default(),
            depth: opts.depth,
            session,
            handle,
            runtime,
            cwd: Arc::new(RwLock::new(cwd_path)),
            provider: RwLock::new(provider),
            model: RwLock::new(model),
            reasoning_effort: RwLock::new(effort),
            max_tokens: RwLock::new(opts.max_tokens),
            inbox: Mutex::new(VecDeque::new()),
            inbox_lock: Mutex::new(()),
            inbox_notify: Notify::new(),
            cancel: Mutex::new(None),
            status: RwLock::new("idle".into()),
            self_weak: OnceLock::new(),
            parent: std::sync::Mutex::new(opts.parent.clone()),
            children: Mutex::new(Vec::new()),
            run_lock: Mutex::new(()),
            last_system: Mutex::new(last_system),
            last_runtime_context: Mutex::new(last_runtime_context),
            skill_catalog_sent: Mutex::new(skill_catalog_sent),
            child_counter: AtomicU64::new(0),
            last_result: RwLock::new(None),
            active_host: Arc::new(std::sync::Mutex::new("local".into())),
        });
        let _ = agent.self_weak.set(Arc::downgrade(&agent));
        agent.runtime.register_agent(&agent);
        Ok(agent)
    }

    pub fn current_provider(&self) -> String {
        self.provider.read().unwrap().clone()
    }

    pub fn current_model(&self) -> String {
        self.model.read().unwrap().clone()
    }

    pub fn current_effort(&self) -> Option<String> {
        self.reasoning_effort.read().unwrap().clone()
    }

    pub fn max_tokens(&self) -> Option<u64> {
        *self.max_tokens.read().unwrap()
    }

    pub fn status(&self) -> String {
        self.status.read().unwrap().clone()
    }

    pub fn last_result(&self) -> Option<String> {
        self.last_result.read().unwrap().clone()
    }

    pub async fn set_model(
        &self,
        provider: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<()> {
        if let Some(p) = provider {
            *self.provider.write().unwrap() = p;
        }
        if let Some(m) = model {
            *self.model.write().unwrap() = m;
        }
        if let Some(e) = effort {
            *self.reasoning_effort.write().unwrap() = Some(e);
        }
        let mut data = json!({
            "provider": self.current_provider(),
            "model": self.current_model(),
        });
        if let Some(e) = self.current_effort() {
            data["reasoningEffort"] = json!(e);
        }
        self.handle.append_simple("model/selection", data).await?;
        Ok(())
    }

    pub async fn current_permission_mode(&self) -> String {
        let guard = self.session.lock().await;
        guard
            .permission_preset()
            .unwrap_or_else(|| self.runtime.config.permission_mode.clone())
    }

    pub async fn current_approval_policy(&self) -> String {
        let guard = self.session.lock().await;
        guard
            .approval_policy()
            .unwrap_or_else(|| self.runtime.config.approval_policy.clone())
    }

    /// Queue a user message into the inbox and append its splice event.
    pub async fn enqueue_message(self: &Arc<Self>, message: Message, target: &str) -> Result<()> {
        let _op = self.inbox_lock.lock().await;
        let start = { self.inbox.lock().await.len() };
        let msg_json = serde_json::to_value(&message)?;
        self.handle
            .append(SessionEventInput::new(
                "agent/inbox/spliced",
                json!({"target": target, "start": start, "inserted": [msg_json]}),
            ))
            .await?;
        {
            let mut guard = self.inbox.lock().await;
            guard.push_back(InboxItem { message });
        }
        self.inbox_notify.notify_waiters();
        Ok(())
    }

    /// Queue a plain user prompt without running it; returns the message id.
    pub async fn queue_prompt(
        self: &Arc<Self>,
        text: &str,
        zone: Option<&str>,
        source_override: Option<Value>,
    ) -> Result<String> {
        let mut msg = Message::user_with_zone(text, zone);
        if let Some(src) = source_override {
            msg.source = Some(src);
        }
        let id = msg.id.clone().unwrap_or_else(|| random_id("message"));
        msg.id = Some(id.clone());
        self.enqueue_message(msg, "next-turn").await?;
        Ok(id)
    }

    async fn claim_inbox(&self, target: &str) -> Result<Vec<InboxItem>> {
        let _op = self.inbox_lock.lock().await;
        let items: Vec<InboxItem> = {
            let mut guard = self.inbox.lock().await;
            guard.drain(..).collect()
        };
        if !items.is_empty() {
            self.handle
                .append(SessionEventInput::new(
                    "agent/inbox/spliced",
                    json!({"target": target, "start": 0, "removedCount": items.len(), "inserted": []}),
                ))
                .await?;
        }
        Ok(items)
    }

    async fn inbox_len(&self) -> usize {
        self.inbox.lock().await.len()
    }

    fn set_status_value(&self, status: &str) {
        *self.status.write().unwrap() = status.to_string();
    }

    async fn emit_status(&self, status: &str) {
        self.set_status_value(status);
        self.runtime
            .events
            .emit(
                "session.status",
                json!({"sessionId": self.session_id, "status": status}),
            )
            .await;
    }

    pub async fn cancel_turn(&self, cause: &str) {
        if let Some(token) = self.cancel.lock().await.clone() {
            token.cancel(cause);
        }
    }

    pub async fn has_pending_inbox(&self) -> bool {
        self.inbox_len().await > 0
    }

    pub async fn has_running_descendants(&self) -> bool {
        let mut stack: Vec<Arc<Agent>> = self.children.lock().await.clone();
        while let Some(agent) = stack.pop() {
            if agent.status() == "running" {
                return true;
            }
            let children = agent.children.lock().await.clone();
            stack.extend(children);
        }
        false
    }

    pub async fn set_working_directory(&self, path: PathBuf) -> Result<()> {
        if !path.is_dir() {
            return Err(HarnessError::new(
                "INVALID_DIRECTORY",
                format!("working directory \"{}\" does not exist or is not a directory", path.display()),
            ));
        }
        let real = std::fs::canonicalize(&path).unwrap_or(path);
        *self.cwd.write().unwrap() = real.clone();
        self.handle
            .append_simple("working-directory/change", json!({"cwd": real.to_string_lossy().to_string()}))
            .await?;
        Ok(())
    }

    pub fn cwd_string(&self) -> String {
        self.cwd.read().unwrap().to_string_lossy().to_string()
    }

    async fn next_turn_number(&self) -> u64 {
        let guard = self.session.lock().await;
        let count = guard.events.iter().filter(|e| e.event_type == "turn/start").count() as u64;
        count + 1
    }

    /// Enqueue a prompt and drive the agent until idle and no goal rounds are owed.
    pub async fn prompt(self: &Arc<Self>, text: &str, zone: Option<&str>) -> Result<RunOutcome> {
        self.queue_prompt(text, zone, None).await?;
        self.run_until_idle().await
    }

    pub async fn run_until_idle(self: &Arc<Self>) -> Result<RunOutcome> {
        let _guard = self.run_lock.lock().await;
        self.emit_status("running").await;
        let mut outcome = RunOutcome {
            session_id: self.session_id.clone(),
            ..Default::default()
        };
        loop {
            if self.inbox_len().await == 0 {
                break;
            }
            let turn = self.next_turn_number().await;
            self.handle
                .append_simple("turn/start", json!({"turn": turn}))
                .await?;
            let claimed = self.claim_inbox("next-turn").await?;
            if claimed.is_empty() {
                // Close the opened turn if input vanished concurrently.
                self.handle
                    .append_simple("turn/end", json!({"turn": turn, "reason": {"kind": "completed"}}))
                    .await?;
                break;
            }
            let turn_outcome = self.clone().run_turn(turn, claimed).await?;
            outcome.turns = turn;
            outcome.reason = Some(turn_outcome.reason.clone());
            outcome.error = turn_outcome.error.clone();
            if !turn_outcome.last_text.is_empty() {
                outcome.final_response = turn_outcome.last_text.clone();
                *self.last_result.write().unwrap() = Some(turn_outcome.last_text.clone());
            }
            let kind = turn_outcome.reason.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "aborted" || kind == "error" {
                break;
            }
            // Goal continuation rounds: while the goal is active and rounds remain.
            if matches!(kind, "completed" | "max-tokens") {
                if let Some(goal) = self.handle.goal().await {
                    let phase = goal.pointer("/goal/phase").and_then(Value::as_str).unwrap_or("");
                    if phase == "active" {
                        let rounds = self.handle.goal_rounds().await;
                        let max_rounds = goal
                            .pointer("/goal/maxGoalRounds")
                            .and_then(Value::as_u64)
                            .unwrap_or(256) as usize;
                        if rounds < max_rounds {
                            let round = rounds + 1;
                            let msg = Self::goal_round_message(&goal, round);
                            self.enqueue_message(msg, "next-turn").await?;
                            continue;
                        }
                    }
                }
            }
            // Continue when new next-turn input arrived (notices, steering).
            if self.inbox_len().await > 0 {
                continue;
            }
            break;
        }
        self.emit_status("idle").await;
        Ok(outcome)
    }

    fn goal_round_message(goal: &Value, round: usize) -> Message {
        let objective = goal
            .pointer("/goal/objective")
            .and_then(Value::as_str)
            .unwrap_or("");
        let max_rounds = goal
            .pointer("/goal/maxGoalRounds")
            .and_then(Value::as_u64)
            .unwrap_or(256);
        let goal_id = goal.pointer("/goal/id").and_then(Value::as_str).unwrap_or("");
        let revision = goal.pointer("/goal/revision").and_then(Value::as_u64).unwrap_or(1);
        let text = format!(
            "<goal_round>\nObjective: \"{objective}\"\nRound: {round}/{max_rounds}\n\nContinue working toward the objective in this same session. Treat the current workspace, tool results, and durable session state as authoritative; inspect them instead of assuming earlier narration is still current. Make concrete progress and verify the result. Before claiming completion, gather evidence that the whole objective is achieved, read the current goal, and mark it complete. If work remains, leave the goal active for the next round. Follow the configured goal-tool policy before reporting a blocker.\n</goal_round>"
        );
        let mut msg = Message::user(text);
        msg.source = Some(json!({"kind": "goal", "goalId": goal_id, "revision": revision, "round": round}));
        msg
    }

    fn goal_complete_message(goal: &Value) -> Message {
        let objective = goal
            .pointer("/goal/objective")
            .and_then(Value::as_str)
            .unwrap_or("");
        let text = format!(
            "<goal_complete>\nObjective: \"{objective}\"\nThe goal is marked complete and this autonomous run is ending. Write the closing message to the user now: state the outcome, summarize what was done and how it was verified, and point to the concrete results (files, commits, or other artifacts). Report only what earlier rounds and tool results in this session actually establish; when a detail is not in the session, say so instead of inventing it. Note anything the user should review or do next. Address the user directly. Do not call any more tools in this run; further work waits for the user's next instruction.\n</goal_complete>"
        );
        let mut msg = Message::user(text);
        msg.source = Some(json!({
            "kind": "tool-goal",
            "form": "notice",
            "summary": format!("complete: {objective}"),
        }));
        msg
    }

    async fn run_turn(self: Arc<Self>, turn: u64, claimed: Vec<InboxItem>) -> Result<TurnOutcome> {
        let cancel = CancelToken::new();
        *self.cancel.lock().await = Some(cancel.clone());
        let mut step: u64 = 1;
        let mut step_messages = claimed;
        let mut last_text = String::new();
        let mut saw_max_tokens = false;

        let result: Result<TurnOutcome> = async {
            loop {
                if step > 1 {
                    step_messages = self.claim_inbox("next-step").await?;
                }
                self.handle
                    .append_simple("step/start", json!({"turn": turn, "step": step}))
                    .await?;

                self.ensure_system_message(turn, step).await?;
                self.ensure_runtime_context(turn, step).await?;
                self.ensure_skill_catalog().await?;
                self.append_time_context(turn, step, &step_messages).await?;
                // Admit claimed messages as model-visible user messages.
                for item in &step_messages {
                    let data = serde_json::to_value(&item.message)?;
                    self.handle
                        .append(
                            SessionEventInput::new("user/message", data)
                                .surface(SurfaceOp::append()),
                        )
                        .await?;
                }
                if !step_messages.is_empty() {
                    self.maybe_title().await?;
                }
                // Auto-compaction when context pressure crosses the threshold.
                if self.should_auto_compact().await {
                    if let Err(err) = self.compact_session(None, Some(turn)).await {
                        tracing::warn!("auto compaction failed: {err}");
                    }
                }

                let provider = self.current_provider();
                let model = self.current_model();
                let effort = self.current_effort();
                let tools = self.runtime.registry.schemas();
                self.log_request_metadata(turn, step, &provider, &model, &effort, &tools)
                    .await?;
                let history = {
                    let guard = self.session.lock().await;
                    guard.derive_messages()
                };
                let max_retries: u32 = std::env::var("DSH_MAX_RETRIES")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(3);
                let mut retry: u32 = 0;
                let attempt_result: std::result::Result<AttemptOutcome, HarnessError> = loop {
                    let mut req = GenerateRequest {
                        provider: provider.clone(),
                        model: model.clone(),
                        messages: history.clone(),
                        system: None,
                        tools: tools.clone(),
                        temperature: None,
                        max_tokens: self.max_tokens().or(Some(self.runtime.config.model.max_tokens)),
                        reasoning_effort: effort.clone().or_else(|| Some(self.runtime.config.model.reasoning_effort.clone())),
                        thinking: self.runtime.config.model.thinking,
                        session_id: Some(self.session_id.clone()),
                        purpose: None,
                        cancel: cancel.child(),
                    };
                    let attempt = self.stream_attempt(turn, step, &cancel, &mut req).await;
                    match attempt {
                        AttemptOutcome::Completed { blocks, usage, finish, records } => {
                            // A terminal max/stop with no content is an empty response.
                            if matches!(finish, FinishReason::Stop) && blocks.is_empty() {
                                let err = HarnessError::new("EMPTY_RESPONSE", "model returned a completed response with no content").retryable();
                                let stream = with_error_finish(records, &err);
                                if retry < max_retries {
                                    self.log_retry(turn, step, &provider, retry + 1, max_retries, &err).await?;
                                    self.handle.append_simple("assistant/attempt", json!({"turn": turn, "step": step, "stream": stream})).await?;
                                    retry += 1;
                                    sleep_retry(retry).await;
                                    continue;
                                }
                                break Err(err);
                            }
                            break Ok(AttemptOutcome::Completed { blocks, usage, finish, records });
                        }
                        AttemptOutcome::Cancelled { .. } => break Ok(attempt),
                        AttemptOutcome::Failed { error, records } => {
                            if cancel.is_cancelled() {
                                break Ok(AttemptOutcome::Cancelled {
                                    partial_blocks: Vec::new(),
                                    records,
                                    had_content: false,
                                });
                            }
                            if error.is_retryable() && retry < max_retries {
                                self.log_retry(turn, step, &provider, retry + 1, max_retries, &error).await?;
                                let stream = with_error_finish(records, &error);
                                self.handle.append_simple("assistant/attempt", json!({"turn": turn, "step": step, "stream": stream})).await?;
                                retry += 1;
                                sleep_retry(retry).await;
                                continue;
                            }
                            let stream = with_error_finish(records, &error);
                            self.handle.append_simple("assistant/attempt", json!({"turn": turn, "step": step, "stream": stream})).await?;
                            break Err(error);
                        }
                    }
                };

                match attempt_result {
                    Err(error) => {
                        self.handle
                            .append_simple("step/end", json!({"turn": turn, "step": step}))
                            .await?;
                        let failure = json!({
                            "message": error.message,
                            "code": error.code,
                            "status": error.status,
                        });
                        let reason = json!({"kind": "error", "error": failure});
                        self.handle
                            .append_simple("turn/end", json!({"turn": turn, "reason": reason}))
                            .await?;
                        return Ok(TurnOutcome {
                            last_text,
                            reason,
                            error: Some(error),
                        });
                    }
                    Ok(AttemptOutcome::Failed { error, records }) => {
                        self.handle
                            .append_simple("step/end", json!({"turn": turn, "step": step}))
                            .await?;
                        let failure = json!({
                            "message": error.message,
                            "code": error.code,
                            "status": error.status,
                        });
                        let reason = json!({"kind": "error", "error": failure});
                        self.handle
                            .append_simple("turn/end", json!({"turn": turn, "reason": reason}))
                            .await?;
                        let _ = records;
                        return Ok(TurnOutcome {
                            last_text,
                            reason,
                            error: Some(error),
                        });
                    }
                    Ok(AttemptOutcome::Cancelled { partial_blocks, records, had_content }) => {
                        if had_content && !partial_blocks.is_empty() {
                            let msg = Message::assistant(partial_blocks, &provider, &model);
                            let data = json!({
                                "turn": turn, "step": step, "message": msg,
                                "stream": records, "interrupted": true
                            });
                            self.handle
                                .append(
                                    SessionEventInput::new("assistant/message", data)
                                        .surface(SurfaceOp::append()),
                                )
                                .await?;
                        } else {
                            self.handle
                                .append_simple("assistant/attempt", json!({"turn": turn, "step": step, "stream": records}))
                                .await?;
                        }
                        self.handle
                            .append_simple("step/end", json!({"turn": turn, "step": step}))
                            .await?;
                        let reason = json!({"kind": "aborted", "reason": {"kind": "user"}});
                        self.handle
                            .append_simple("turn/end", json!({"turn": turn, "reason": reason}))
                            .await?;
                        return Ok(TurnOutcome { last_text, reason, error: None });
                    }
                    Ok(AttemptOutcome::Completed { blocks, usage, finish, records }) => {
                        if cancel.is_cancelled() {
                            let partial = blocks
                                .iter()
                                .filter(|b| matches!(b, ContentBlock::Text { .. } | ContentBlock::Reasoning { .. }))
                                .cloned()
                                .collect::<Vec<_>>();
                            let msg = Message::assistant(partial.clone(), &provider, &model);
                            if partial.is_empty() {
                                self.handle
                                    .append_simple("assistant/attempt", json!({"turn": turn, "step": step, "stream": records}))
                                    .await?;
                            } else {
                                let data = json!({
                                    "turn": turn, "step": step, "message": msg,
                                    "stream": records, "interrupted": true
                                });
                                self.handle
                                    .append(SessionEventInput::new("assistant/message", data).surface(SurfaceOp::append()))
                                    .await?;
                            }
                            self.handle
                                .append_simple("step/end", json!({"turn": turn, "step": step}))
                                .await?;
                            let reason = json!({"kind": "aborted", "reason": {"kind": "user"}});
                            self.handle
                                .append_simple("turn/end", json!({"turn": turn, "reason": reason}))
                                .await?;
                            return Ok(TurnOutcome { last_text, reason, error: None });
                        }
                        let message = Message::assistant(blocks.clone(), &provider, &model);
                        let mut data = json!({
                            "turn": turn,
                            "step": step,
                            "message": message,
                            "stream": records,
                        });
                        if let Some(u) = &usage {
                            data["usage"] = serde_json::to_value(u)?;
                        }
                        self.handle
                            .append(
                                SessionEventInput::new("assistant/message", data)
                                    .surface(SurfaceOp::append()),
                            )
                            .await?;
                        let text = message.text();
                        if !text.is_empty() {
                            last_text = text;
                        }
                        if matches!(finish, FinishReason::MaxTokens) {
                            saw_max_tokens = true;
                        }
                        let calls: Vec<(String, String, String)> = blocks
                            .iter()
                            .filter_map(|b| match b {
                                ContentBlock::ToolCall { id, name, arguments } => {
                                    Some((id.clone(), name.clone(), arguments.clone()))
                                }
                                _ => None,
                            })
                            .collect();
                        if calls.is_empty() {
                            self.handle
                                .append_simple("step/end", json!({"turn": turn, "step": step}))
                                .await?;
                            // New steering/notice input in this turn owes another step.
                            if self.inbox_len().await > 0 {
                                step += 1;
                                continue;
                            }
                            break;
                        }
                        // Execute tool calls, recording each call and result.
                        let phase_before = self.goal_phase().await;
                        let mut cancelled_during_tools = false;
                        for (idx, (call_id, name, raw_args)) in calls.iter().enumerate() {
                            if cancel.is_cancelled() {
                                cancelled_during_tools = true;
                            }
                            let call_seq = self
                                .handle
                                .append_simple(
                                    "tool/call",
                                    json!({
                                        "turn": turn, "step": step, "callId": call_id,
                                        "name": name, "arguments": raw_args,
                                    }),
                                )
                                .await?;
                            if cancelled_during_tools {
                                self.append_tool_result(
                                    turn,
                                    step,
                                    call_id,
                                    "Error: tool call aborted",
                                    true,
                                    None,
                                    Some(json!({"name": "HarnessError", "code": "ABORTED"})),
                                    Some(call_seq),
                                )
                                .await?;
                                continue;
                            }
                            let args: Value = if raw_args.trim().is_empty() {
                                json!({})
                            } else {
                                match serde_json::from_str::<Value>(raw_args) {
                                    Ok(v) if v.is_object() => v,
                                    Ok(_) => {
                                        let out = ToolOutput::err(&HarnessError::invalid_args(
                                            "invalid arguments: tool arguments must be a JSON object",
                                        ));
                                        self.append_tool_output(turn, step, call_id, out, Some(call_seq)).await?;
                                        continue;
                                    }
                                    Err(e) => {
                                        let out = ToolOutput::err(&HarnessError::invalid_args(format!(
                                            "invalid arguments: {e}"
                                        )));
                                        self.append_tool_output(turn, step, call_id, out, Some(call_seq)).await?;
                                        continue;
                                    }
                                }
                            };
                            let ctx = self.tool_context(&cancel).await;
                            let out = tokio::select! {
                                _ = cancel.cancelled() => ToolOutput::err(&HarnessError::aborted()),
                                out = self.runtime.registry.execute(name, args, &ctx, call_id) => out,
                            };
                            self.append_tool_output(turn, step, call_id, out, Some(call_seq)).await?;
                            if cancel.is_cancelled() {
                                cancelled_during_tools = true;
                            }
                            // Goal completion mid-tool injects the closing notice.
                            let phase_now = self.goal_phase().await;
                            if phase_before.as_deref() != Some("complete") && phase_now.as_deref() == Some("complete") {
                                if let Some(goal) = self.handle.goal().await {
                                    let notice = Self::goal_complete_message(&goal);
                                    let _ = self.enqueue_message(notice, "next-step").await;
                                }
                            }
                            let _ = idx;
                        }
                        self.handle
                            .append_simple("step/end", json!({"turn": turn, "step": step}))
                            .await?;
                        if cancelled_during_tools || cancel.is_cancelled() {
                            let reason = json!({"kind": "aborted", "reason": {"kind": "user"}});
                            self.handle
                                .append_simple("turn/end", json!({"turn": turn, "reason": reason}))
                                .await?;
                            return Ok(TurnOutcome { last_text, reason, error: None });
                        }
                        step += 1;
                        continue;
                    }
                }
            }
            let reason = if saw_max_tokens {
                json!({"kind": "max-tokens"})
            } else {
                json!({"kind": "completed"})
            };
            self.handle
                .append_simple("turn/end", json!({"turn": turn, "reason": reason}))
                .await?;
            Ok(TurnOutcome {
                last_text,
                reason,
                error: None,
            })
        }
        .await;

        *self.cancel.lock().await = None;
        result
    }

    async fn goal_phase(&self) -> Option<String> {
        let goal = self.handle.goal().await?;
        goal.pointer("/goal/phase")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    async fn tool_context(self: &Arc<Self>, turn_cancel: &CancelToken) -> ToolContext {
        let workspace_root = self.cwd.read().unwrap().clone();
        let permission_mode = self.current_permission_mode().await;
        let approval_policy = self.current_approval_policy().await;
        ToolContext {
            session_id: self.session_id.clone(),
            agent_id: self.session_id.clone(),
            agent_name: self.name.clone(),
            agent_depth: self.depth,
            cwd: self.cwd.clone(),
            workspace_root,
            cancel: turn_cancel.child(),
            events: self.runtime.events.clone(),
            services: Arc::new(self.runtime.tools.as_ref().clone()),
            session: Some(self.handle.clone() as Arc<dyn SessionBridge>),
            subagents: Some(self.clone() as Arc<dyn SubagentControl>),
            invoker: Some(self.runtime.registry.clone() as Arc<dyn dsh_core::ToolInvoker>),
            active_host: self.active_host.clone(),
            permission_mode,
            approval_policy,
            additional_writable_roots: self.runtime.config.additional_writable_roots.clone(),
            model: self.current_model(),
            provider: self.current_provider(),
            model_supports_images: true,
        }
    }

    async fn append_tool_output(
        &self,
        turn: u64,
        step: u64,
        call_id: &str,
        out: ToolOutput,
        call_seq: Option<u64>,
    ) -> Result<()> {
        let is_error = out.is_error.unwrap_or(false);
        self.append_tool_result(
            turn,
            step,
            call_id,
            &out.content,
            is_error,
            out.meta,
            out.error,
            call_seq,
        )
        .await
    }

    async fn append_tool_result(
        &self,
        turn: u64,
        step: u64,
        call_id: &str,
        content: &str,
        is_error: bool,
        meta: Option<Value>,
        error: Option<Value>,
        call_seq: Option<u64>,
    ) -> Result<()> {
        let msg = Message {
            role: "tool".into(),
            content: vec![ContentBlock::text(content)],
            source: Some(json!({"kind": "tool", "callId": call_id})),
            id: Some(random_id("message")),
            tool_call_id: Some(call_id.to_string()),
            is_error: if is_error { Some(true) } else { None },
            extra: Default::default(),
        };
        let mut data = json!({"turn": turn, "step": step, "message": msg});
        if let Some(m) = meta {
            data["meta"] = m;
        }
        if let Some(e) = error {
            data["error"] = e;
        }
        let mut input = SessionEventInput::new("tool/result", data).surface(SurfaceOp::append());
        if let Some(seq) = call_seq {
            input = input.source_seqs(vec![seq]);
        }
        self.handle.append(input).await?;
        Ok(())
    }

    async fn emit_stream_frame(&self, payload: Value) {
        self.runtime.events.emit("agent/assistant-stream", payload).await;
    }

    async fn stream_attempt(
        &self,
        turn: u64,
        step: u64,
        cancel: &CancelToken,
        req: &mut GenerateRequest,
    ) -> AttemptOutcome {
        let mut records: Vec<Value> = Vec::new();
        let mut acc = StreamAccum::new();
        self.emit_stream_frame(json!({
            "sessionId": self.session_id,
            "frame": {"type": "start", "turn": turn, "step": step}
        }))
        .await;
        let stream_result = tokio::select! {
            _ = cancel.cancelled() => {
                self.emit_stream_frame(json!({
                    "sessionId": self.session_id,
                    "frame": {"type": "end", "turn": turn, "step": step, "committed": false}
                })).await;
                return AttemptOutcome::Cancelled { partial_blocks: acc.finalize(true), records, had_content: false };
            }
            r = self.runtime.router.stream(req.clone()) => r,
        };
        let mut stream = match stream_result {
            Ok(s) => s,
            Err(e) => {
                self.emit_stream_frame(json!({
                    "sessionId": self.session_id,
                    "frame": {"type": "end", "turn": turn, "step": step, "committed": false}
                }))
                .await;
                return AttemptOutcome::Failed { error: e, records };
            }
        };
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => {
                    let had = acc.blocks.iter().any(|b| !b.text.is_empty());
                    let partial = acc.finalize(true);
                    self.emit_stream_frame(json!({
                        "sessionId": self.session_id,
                        "frame": {"type": "end", "turn": turn, "step": step, "committed": false, "cancelled": true}
                    })).await;
                    return AttemptOutcome::Cancelled { partial_blocks: partial, records, had_content: had };
                }
                item = stream.next() => item,
            };
            match next {
                Some(Ok(chunk)) => {
                    acc.push_chunk(&chunk);
                    let time = now_ms();
                    let chunk_json = serde_json::to_value(&chunk).unwrap_or(Value::Null);
                    records.push(json!({"type": "chunk", "time": time, "chunk": chunk_json.clone()}));
                    self.emit_stream_frame(json!({
                        "sessionId": self.session_id,
                        "frame": {"type": "chunk", "turn": turn, "step": step, "chunk": chunk_json}
                    }))
                    .await;
                }
                Some(Err(e)) => {
                    self.emit_stream_frame(json!({
                        "sessionId": self.session_id,
                        "frame": {"type": "end", "turn": turn, "step": step, "committed": false}
                    }))
                    .await;
                    return AttemptOutcome::Failed { error: e, records };
                }
                None => break,
            }
        }
        let finish = acc.finish.clone().unwrap_or(FinishReason::Stop);
        match &finish {
            FinishReason::Error { failure } | FinishReason::Aborted { failure } => {
                self.emit_stream_frame(json!({
                    "sessionId": self.session_id,
                    "frame": {"type": "end", "turn": turn, "step": step, "committed": false}
                }))
                .await;
                return AttemptOutcome::Failed {
                    error: HarnessError::new(failure.code.clone(), failure.message.clone()),
                    records,
                };
            }
            _ => {}
        }
        let blocks = acc.finalize(false);
        self.emit_stream_frame(json!({
            "sessionId": self.session_id,
            "frame": {"type": "end", "turn": turn, "step": step, "committed": true}
        }))
        .await;
        AttemptOutcome::Completed {
            blocks,
            usage: acc.usage.clone(),
            finish,
            records,
        }
    }

    async fn log_retry(
        &self,
        turn: u64,
        step: u64,
        provider: &str,
        retry: u32,
        max_retries: u32,
        error: &HarnessError,
    ) -> Result<()> {
        let delay_ms = 100u64.saturating_mul(1u64 << retry.min(6));
        let data = json!({
            "retryId": random_id("retry"),
            "turn": turn,
            "step": step,
            "provider": provider,
            "mode": "normal",
            "retry": retry,
            "maxRetries": max_retries,
            "delayMs": delay_ms,
            "failure": {"message": error.message, "code": error.code},
        });
        self.handle.append_simple("llm/retry", data).await?;
        Ok(())
    }

    async fn log_request_metadata(
        &self,
        turn: u64,
        step: u64,
        provider: &str,
        model: &str,
        effort: &Option<String>,
        tools: &[dsh_core::ToolSchema],
    ) -> Result<()> {
        let mut config = json!({"provider": provider, "model": model});
        if let Some(e) = effort {
            config["reasoningEffort"] = json!(e);
        }
        let tools_json = serde_json::to_value(tools)?;
        let header = json!({"config": config, "tools": tools_json});
        let (prev_header, prev_context, header_count, first_step_of_turn) = {
            let guard = self.session.lock().await;
            let prev_header = guard
                .events
                .iter()
                .rev()
                .find(|e| e.event_type == "request/header")
                .map(|e| e.data.get("header").cloned().unwrap_or(Value::Null));
            let prev_context = guard
                .events
                .iter()
                .rev()
                .find(|e| e.event_type == "request/context")
                .map(|e| e.data.clone());
            let header_count = guard.events.iter().filter(|e| e.event_type == "request/header").count();
            let turn_steps = guard
                .events
                .iter()
                .filter(|e| e.event_type == "step/start" && e.data.get("turn").and_then(Value::as_u64) == Some(turn))
                .count();
            (prev_header, prev_context, header_count, turn_steps <= 1 && step == 1)
        };
        let changed = prev_header.as_ref() != Some(&header);
        if header_count == 0 {
            self.handle
                .append_simple(
                    "request/header",
                    json!({"header": header, "reason": "initial"}),
                )
                .await?;
        } else if first_step_of_turn || changed {
            let reason = if changed { "change" } else { "series" };
            self.handle
                .append_simple(
                    "request/header",
                    json!({"header": header, "reason": reason}),
                )
                .await?;
        }
        let context = json!({"provider": provider, "model": model});
        if prev_context.as_ref() != Some(&context) {
            self.handle.append_simple("request/context", context).await?;
        }
        Ok(())
    }


    async fn maybe_title(&self) -> Result<()> {
        let has_title = {
            let guard = self.session.lock().await;
            guard.events.iter().any(|e| e.event_type == "session/title")
        };
        if has_title {
            return Ok(());
        }
        let first_user_text = {
            let guard = self.session.lock().await;
            guard
                .events
                .iter()
                .find(|e| {
                    e.event_type == "user/message"
                        && e.data
                            .get("source")
                            .and_then(|s| s.get("kind"))
                            .and_then(Value::as_str)
                            == Some("user")
                })
                .and_then(|e| {
                    serde_json::from_value::<Message>(e.data.clone())
                        .ok()
                        .map(|m| m.text())
                })
        };
        if let Some(text) = first_user_text {
            let title = fallback_title(&text);
            self.handle.append_title(&title).await?;
        }
        Ok(())
    }

    async fn ensure_system_message(&self, turn: u64, step: u64) -> Result<()> {
        let model = self.current_model();
        let persona = self
            .runtime
            .config
            .persona_prefix
            .replace("{{model}}", &model);
        let mut sections: Vec<(String, String)> = Vec::new();
        sections.push((
            "harness:identity".into(),
            "You are an AI agent powered by DeepSeek Harness.\nYou are pair programming with the user in a workspace. Use the available tools to inspect and modify files, run commands, search the web, delegate work, and verify your results. Be concise, concrete, and honest about what you have and have not verified.".into(),
        ));
        sections.push(("deployment:persona-prefix".into(), persona));
        let mut guidance = self.runtime.registry.guidance_sections();
        guidance.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, text) in guidance {
            sections.push((format!("tool:{name}"), text));
        }
        sections.push((
            "tool:general".into(),
            "Prefer targeted edits and verify changes by running relevant checks. Never fabricate tool results or test outcomes. If a tool call fails, read the error and adjust.".into(),
        ));
        let blocks: Vec<ContentBlock> = sections.iter().map(|(_, t)| ContentBlock::text(t)).collect();
        let text = sections.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n\n");
        {
            let guard = self.last_system.lock().await;
            if let Some((_, old)) = guard.as_ref() {
                if old == &text {
                    return Ok(());
                }
            }
        }
        let section_meta: Vec<Value> = sections
            .iter()
            .enumerate()
            .map(|(i, (name, _))| {
                let order = if name == "harness:identity" {
                    -1000
                } else if name == "deployment:persona-prefix" {
                    0
                } else {
                    1000 + i as i64 * 10
                };
                json!({"name": name, "order": order, "state": "active", "contentIndex": i})
            })
            .collect();
        let msg = Message {
            role: "system".into(),
            content: blocks,
            source: Some(json!({"kind": "system-prompt", "sections": section_meta})),
            id: Some(random_id("message")),
            ..Default::default()
        };
        let prev_seq = { self.last_system.lock().await.as_ref().map(|(s, _)| *s) };
        let event = if let Some(seq) = prev_seq {
            let data = json!({"turn": turn, "step": step, "message": msg});
            let input = SessionEventInput::new("system/message", data)
                .surface(SurfaceOp::Replace { op: "replace".into(), start_seq: seq, end_seq: seq })
                .source_seqs(vec![seq]);
            self.handle.append(input).await?
        } else {
            let data = json!({"turn": turn, "step": step, "message": msg});
            self.handle
                .append(SessionEventInput::new("system/message", data).surface(SurfaceOp::append()))
                .await?
        };
        *self.last_system.lock().await = Some((event.seq(), text));
        Ok(())
    }

    async fn ensure_runtime_context(&self, turn: u64, step: u64) -> Result<()> {
        let cwd = self.cwd.read().unwrap().to_string_lossy().to_string();
        let mode = self.current_permission_mode().await;
        let approval = self.current_approval_policy().await;
        let root = self.runtime.config.cwd.to_string_lossy().to_string();
        let mut sections: Vec<(String, String)> = Vec::new();
        sections.push(("working-directory:current".into(), format!("Current working directory: \"{cwd}\".")));
        sections.push((
            "sandbox:policy".into(),
            format!(
                "Current DSH file policy: {mode}. Any available operation enforced by the DSH file sandbox may modify files under the session workspace: \"{root}\". Some platform temporary areas may also be writable."
            ),
        ));
        let approval_text = if approval == "never" {
            "Approval prompts are disabled in this session: operations that require approval fail closed.".to_string()
        } else {
            "Approval prompts are enabled in this session: operations that require approval may ask through the configured answerers; without an available answerer, the request fails closed.".to_string()
        };
        sections.push(("approval:policy".into(), approval_text));
        let identity = if self.depth == 0 {
            format!(
                "You are the root agent. Your name is \"{}\".\n\nTo message other agents, use send_message({{ agent: \"<agent-name>\", message: \"...\" }}).\nUse list_agents({{}}) to find your collaborator agents and their names.",
                self.name
            )
        } else {
            format!("You are a subagent named \"{}\" at delegation depth {}. Use send_message to report to your parent.", self.name, self.depth)
        };
        sections.push(("subagent:identity".into(), identity));
        let body = sections
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let text = format!("<system-reminder>\nThe following information describes your current session:\n\n{body}\n</system-reminder>");
        {
            let guard = self.last_runtime_context.lock().await;
            if guard.as_deref() == Some(text.as_str()) {
                return Ok(());
            }
        }
        let section_json: Vec<Value> = sections
            .iter()
            .map(|(n, t)| json!({"name": n, "text": t}))
            .collect();
        let msg = Message {
            role: "user".into(),
            content: vec![ContentBlock::text(text.clone())],
            source: Some(json!({"kind": "runtime-context", "form": "snapshot", "sections": section_json})),
            id: Some(random_id("message")),
            ..Default::default()
        };
        let data = serde_json::to_value(&msg)?;
        self.handle
            .append(SessionEventInput::new("user/message", data).surface(SurfaceOp::append()))
            .await?;
        *self.last_runtime_context.lock().await = Some(text);
        let _ = (turn, step);
        Ok(())
    }

    async fn ensure_skill_catalog(&self) -> Result<()> {
        {
            if *self.skill_catalog_sent.lock().await {
                return Ok(());
            }
        }
        let skills = self.runtime.tools.skills.list();
        if skills.is_empty() {
            return Ok(());
        }
        let Some(reminder) = self.runtime.tools.skills.catalog_reminder() else {
            return Ok(());
        };
        let entries: Vec<Value> = skills
            .iter()
            .map(|s| json!({"name": s.name, "description": s.description}))
            .collect();
        let msg = Message {
            role: "user".into(),
            content: vec![ContentBlock::text(reminder)],
            source: Some(json!({"kind": "skill-catalog", "form": "catalog", "entries": entries})),
            id: Some(random_id("message")),
            ..Default::default()
        };
        let data = serde_json::to_value(&msg)?;
        self.handle
            .append(SessionEventInput::new("user/message", data).surface(SurfaceOp::append()))
            .await?;
        *self.skill_catalog_sent.lock().await = true;
        Ok(())
    }

    async fn append_time_context(&self, turn: u64, step: u64, messages: &[InboxItem]) -> Result<()> {
        let now = now_ms();
        let iso = format_time_ms(now);
        let zone = messages
            .iter()
            .find_map(|m| {
                m.message
                    .source
                    .as_ref()
                    .and_then(|s| s.get("clientTimeZone"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "UTC".to_string());
        let inner = format!(
            "Time sampled while preparing turn {turn}, step {step}: {iso}\nBrowser time zone for this request: {zone}. Interpret otherwise-unqualified dates and times in this zone.\nElapsed since the preceding model-visible message: unavailable."
        );
        let text = format!("<system-reminder>\n{inner}\n</system-reminder>");
        let msg = Message {
            role: "user".into(),
            content: vec![ContentBlock::text(text)],
            source: Some(json!({"kind": "time-context", "form": "snapshot", "sections": [{"name": "time-context", "text": inner}]})),
            id: Some(random_id("message")),
            ..Default::default()
        };
        let data = serde_json::to_value(&msg)?;
        self.handle
            .append(SessionEventInput::new("user/message", data).surface(SurfaceOp::append()))
            .await?;
        Ok(())
    }

    pub async fn should_auto_compact(&self) -> bool {
        if !self.runtime.config.compaction.enabled {
            return false;
        }
        let window = std::env::var("DSH_CONTEXT_WINDOW")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(1_000_000);
        let threshold = (window as f64 * self.runtime.config.compaction.threshold_ratio) as usize;
        let (est, compactable) = {
            let guard = self.session.lock().await;
            let msgs = guard.derive_messages();
            let est: usize = msgs.iter().map(|m| m.estimate_tokens()).sum();
            let compactable = msgs.iter().filter(|m| m.role != "system").count();
            (est, compactable)
        };
        est > threshold && compactable > self.runtime.config.compaction.keep_tail_messages
    }

    /// Condense older conversation history into a surface replacement.
    pub async fn compact_session(
        self: &Arc<Self>,
        source_command_id: Option<String>,
        turn: Option<u64>,
    ) -> Result<String> {
        let (surface, old_msgs, old_seqs, shadowed_tokens) = {
            let guard = self.session.lock().await;
            let surface = guard.surface_with_seqs();
            let keep_tail = self.runtime.config.compaction.keep_tail_messages.max(2);
            let non_system: Vec<(u64, Message)> = surface
                .iter()
                .filter(|(_, m)| m.role != "system")
                .cloned()
                .collect();
            if non_system.len() <= keep_tail {
                return Ok("Conversation is too short to compact.".into());
            }
            let cut = non_system.len() - keep_tail;
            let old: Vec<(u64, Message)> = non_system[..cut].to_vec();
            let tokens: usize = old.iter().map(|(_, m)| m.estimate_tokens()).sum();
            let seqs: Vec<u64> = old.iter().map(|(s, _)| *s).collect();
            (surface, old, seqs, tokens)
        };
        let _ = surface;
        let start_seq = *old_seqs.first().unwrap_or(&0);
        let end_seq = *old_seqs.last().unwrap_or(&0);
        let compaction_id = random_id("compaction");
        self.handle
            .append_simple(
                "compaction/start",
                json!({"compactionId": compaction_id, "sourceCommandId": source_command_id, "turn": turn}),
            )
            .await?;
        let transcript: String = old_msgs
            .iter()
            .map(|(_, m)| {
                let mut line = format!("[{}] ", m.role);
                for b in &m.content {
                    match b {
                        ContentBlock::Text { text } => line.push_str(text),
                        ContentBlock::Reasoning { text } => {
                            line.push_str(&format!("(reasoning) {text}"));
                        }
                        ContentBlock::ToolCall { name, arguments, .. } => {
                            line.push_str(&format!("(tool call {name}) {arguments}"));
                        }
                        _ => {}
                    }
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let transcript = dsh_core::util::truncate_bytes(&transcript, 120_000);
        let provider = self.current_provider();
        let model = self.current_model();
        let summary_prompt = format!(
            "Summarize the following earlier conversation span as a concise checkpoint that preserves the user's intent, decisions, important facts, files touched, commands run, and open work. Use markdown headings and bullets. Do not invent facts.\n\n---\n{transcript}\n---"
        );
        let mut req = self.runtime.router.prepare_request(
            Some(&provider),
            Some(&model),
            None,
            vec![Message::user(summary_prompt)],
            Vec::new(),
            Some(self.session_id.clone()),
            Some("compaction".into()),
            None,
        )?;
        req.cancel = CancelToken::new();
        let (blocks, usage) = self.runtime.router.complete(req).await?;
        let summary_text = blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if summary_text.trim().is_empty() {
            return Err(HarnessError::new("COMPACTION_FAILED", "summarizer returned empty summary"));
        }
        let summary_blocks = vec![ContentBlock::text(summary_text.clone())];
        let mut summary_data = json!({
            "compactionId": compaction_id,
            "sourceCommandId": source_command_id,
            "summary": summary_blocks,
            "rawOutput": summary_blocks,
            "llmStreamCall": true,
            "shadowedRange": {"start": start_seq, "end": end_seq},
            "shadowedSeqs": old_seqs,
            "shadowedTokenCount": shadowed_tokens,
            "provider": provider,
            "model": model,
        });
        if let Some(u) = usage {
            summary_data["usage"] = serde_json::to_value(u)?;
        }
        let summary_ev = self.handle.append_simple("compaction/summary", summary_data).await?;
        let checkpoint = Message {
            role: "user".into(),
            content: vec![
                ContentBlock::text("This is an automatically generated checkpoint condensing an earlier span of the conversation to free up context. Treat the captured context as established background and build on it without restating it. Continue the task directly from the messages that follow, without acknowledging this checkpoint.\n\n<compacted-summary>"),
                ContentBlock::text(summary_text),
                ContentBlock::text("</compacted-summary>"),
            ],
            source: Some(json!({
                "kind": "compact-checkpoint",
                "compactionId": compaction_id,
                "sourceCommandId": source_command_id,
            })),
            id: Some(random_id("message")),
            ..Default::default()
        };
        let mut seqs = vec![summary_ev];
        seqs.extend(old_seqs.iter().cloned());
        let data = serde_json::to_value(&checkpoint)?;
        self.handle
            .append(
                SessionEventInput::new("user/message", data)
                    .surface(SurfaceOp::Replace { op: "replace".into(), start_seq, end_seq })
                    .source_seqs(seqs),
            )
            .await?;
        self.handle
            .append_simple(
                "compaction/end",
                json!({"compactionId": compaction_id, "sourceCommandId": source_command_id, "turn": turn}),
            )
            .await?;
        Ok(format!("Compacted {} messages into a checkpoint.", old_msgs.len()))
    }

    /// Native slash-command dispatch. Returns `None` when the line is not a
    /// recognized command and should be treated as an ordinary prompt.
    pub async fn execute_command(self: &Arc<Self>, line: &str) -> Result<Option<CommandResult>> {
        let trimmed = line.trim();
        if !trimmed.starts_with('/') {
            return Ok(None);
        }
        let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((c, r)) => (c.trim_start_matches('/'), r.trim()),
            None => (trimmed.trim_start_matches('/'), ""),
        };
        let command_id = random_id("command");
        let execute = match cmd {
            "compact" => {
                if !rest.is_empty() {
                    return Ok(None);
                }
                true
            }
            "permission" => true,
            "plan" => true,
            "goal" => true,
            _ => false,
        };
        if !execute {
            return Ok(None);
        }
        let args = if rest.is_empty() { None } else { Some(format!(" {rest}")) };
        let mut run_data = json!({"commandId": command_id, "name": cmd, "source": {"kind": "user"}});
        if let Some(a) = &args {
            run_data["args"] = json!(a);
        }
        self.handle.append_simple("command/run", run_data).await?;
        let (kind, text) = match cmd {
            "compact" => match self.compact_session(Some(command_id.clone()), None).await {
                Ok(text) => ("success".to_string(), text),
                Err(e) => ("error".to_string(), e.message),
            },
            "permission" => self.command_permission(rest).await,
            "plan" => self.command_plan(rest).await?,
            "goal" => self.command_goal(rest).await?,
            _ => unreachable!(),
        };
        let done = json!({"commandId": command_id, "kind": kind, "text": text});
        self.handle.append_simple("command/done", done).await?;
        Ok(Some(CommandResult {
            command_id,
            name: cmd.to_string(),
            text,
            kind,
        }))
    }

    async fn command_permission(&self, rest: &str) -> (String, String) {
        let arg = rest.trim();
        if arg.is_empty() {
            let current = self.current_permission_mode().await;
            return ("success".into(), format!("Current permission preset: {current}"));
        }
        let valid = ["read-only", "workspace-write", "danger-full-access", "full-access", "auto"];
        if !valid.contains(&arg) {
            return (
                "error".into(),
                format!("Unknown permission preset \"{arg}\". Available: read-only, workspace-write, danger-full-access."),
            );
        }
        let mode = if arg == "auto" { "workspace-write" } else { arg };
        let approval = if matches!(arg, "danger-full-access" | "full-access" | "auto") { "never" } else { "ask" };
        let _ = self.handle.append_simple("permission/preset", json!({"preset": arg})).await;
        let _ = self.handle.append_simple("sandbox/mode", json!({"mode": mode})).await;
        let _ = self.handle.append_simple("approval/policy", json!({"policy": approval})).await;
        ("success".into(), format!("Permission preset set to {arg} (file policy: {mode}, approval policy: {approval})."))
    }

    async fn command_plan(self: &Arc<Self>, rest: &str) -> Result<(String, String)> {
        let arg = rest.trim();
        if arg.is_empty() {
            let active = self.handle.plan_mode().await;
            return Ok(("success".into(), format!("Plan mode is {}.", if active { "active" } else { "inactive" })));
        }
        if arg == "off" {
            self.handle.set_plan_mode(false, None).await?;
            return Ok(("success".into(), "Plan mode is now inactive.".into()));
        }
        self.handle.set_plan_mode(true, None).await?;
        let mut msg = Message::user(arg);
        msg.source = Some(json!({"kind": "user"}));
        self.enqueue_message(msg, "next-turn").await?;
        Ok(("success".into(), "Plan mode is now active.".into()))
    }

    async fn command_goal(self: &Arc<Self>, rest: &str) -> Result<(String, String)> {
        let arg = rest.trim();
        let goal = self.handle.goal().await;
        if arg.is_empty() || arg == "show" {
            return Ok(match goal {
                Some(g) => ("success".into(), format_goal_view(&g)),
                None => ("success".into(), "No goal is active.".into()),
            });
        }
        if arg == "clear" {
            if let Some(g) = &goal {
                let cleared = json!({"id": g.pointer("/goal/id").and_then(Value::as_str).unwrap_or(""), "revision": g.pointer("/goal/revision").and_then(Value::as_u64).unwrap_or(0)});
                self.handle
                    .append_simple("goal/change", json!({"kind": "goal/change", "version": 1, "operation": "clear", "cleared": cleared, "clearedAt": now_ms()}))
                    .await?;
            }
            return Ok(("success".into(), "Goal cleared.".into()));
        }
        if arg == "pause" || arg == "resume" {
            let Some(g) = goal else {
                return Ok(("error".into(), "No goal is active.".into()));
            };
            let goal_id = g.pointer("/goal/id").and_then(Value::as_str).unwrap_or("");
            let rev = g.pointer("/goal/revision").and_then(Value::as_u64).unwrap_or(1);
            let action = if arg == "pause" {
                "pause"
            } else {
                "resume"
            };
            let out = self.run_goal_update(goal_id, rev, action, None, None, None).await?;
            if action == "resume" {
                if let Some(g) = self.handle.goal().await {
                    if g.pointer("/goal/phase").and_then(Value::as_str) == Some("active") {
                        let round = self.handle.goal_rounds().await + 1;
                        let msg = Self::goal_round_message(&g, round);
                        self.enqueue_message(msg, "next-turn").await?;
                    }
                }
            }
            return Ok(("success".into(), out));
        }
        if let Some(obj) = arg.strip_prefix("edit ") {
            let Some(g) = goal else {
                return Ok(("error".into(), "No goal is active.".into()));
            };
            let goal_id = g.pointer("/goal/id").and_then(Value::as_str).unwrap_or("");
            let rev = g.pointer("/goal/revision").and_then(Value::as_u64).unwrap_or(1);
            let out = self.run_goal_update(goal_id, rev, "edit", Some(obj.trim().to_string()), None, None).await?;
            return Ok(("success".into(), out));
        }
        // create
        if let Some(g) = &goal {
            let phase = g.pointer("/goal/phase").and_then(Value::as_str).unwrap_or("");
            if matches!(phase, "active" | "paused" | "blocked") {
                return Ok(("error".into(), format!("A goal is already current (phase: {phase}). Use /goal show, /goal edit <objective>, /goal pause, or /goal clear.")));
            }
        }
        let now = now_ms();
        let id = random_id("goal");
        let snapshot = json!({
            "kind": "goal/change", "version": 1, "operation": "create",
            "goal": {"id": id, "revision": 1, "objective": arg, "phase": "active", "maxGoalRounds": 256},
            "roundsStarted": 0, "createdAt": now, "updatedAt": now,
        });
        self.handle.set_goal(snapshot.clone()).await?;
        let msg = Self::goal_round_message(&snapshot, 1);
        self.enqueue_message(msg, "next-turn").await?;
        Ok((
            "success".into(),
            format!("Goal created\nStatus: active\nObjective: {arg}\nRounds: 0/256\nActivation: armed\n\nCommands: /goal edit <objective>, /goal pause, /goal clear"),
        ))
    }

    async fn run_goal_update(
        &self,
        goal_id: &str,
        revision: u64,
        action: &str,
        objective: Option<String>,
        max_rounds: Option<u64>,
        blocked_reason: Option<String>,
    ) -> Result<String> {
        let current = self.handle.goal().await.ok_or_else(|| HarnessError::new("GOAL_NOT_FOUND", "no goal is active"))?;
        let mut goal = current.get("goal").cloned().unwrap_or_else(|| json!({}));
        if action == "edit" {
            if let Some(o) = objective {
                goal["objective"] = json!(o);
            }
            if let Some(r) = max_rounds {
                goal["maxGoalRounds"] = json!(r);
            }
        } else if action == "pause" {
            goal["phase"] = json!("paused");
        } else if action == "resume" {
            goal["phase"] = json!("active");
        } else if action == "complete" {
            goal["phase"] = json!("complete");
        } else if action == "blocked" {
            goal["phase"] = json!("blocked");
            goal["blockedReason"] = json!({"code": "blocked", "message": blocked_reason.unwrap_or_default()});
        }
        goal["revision"] = json!(revision + 1);
        let now = now_ms();
        let snapshot = json!({
            "kind": "goal/change", "version": 1, "operation": action, "goal": goal,
            "roundsStarted": self.handle.goal_rounds().await,
            "createdAt": current.get("createdAt").cloned().unwrap_or(json!(now)),
            "updatedAt": now,
        });
        self.handle.set_goal(snapshot.clone()).await?;
        let _ = goal_id;
        Ok(format_goal_view(&snapshot))
    }

    // ------------------------------------------------------------------
    // SubagentControl implementation helpers

    fn self_arc(&self) -> Option<Arc<Agent>> {
        self.self_weak.get().and_then(|w| w.upgrade())
    }

    fn root_arc(&self) -> Option<Arc<Agent>> {
        let mut current = self.self_arc()?;
        loop {
            let parent = current.parent.lock().unwrap().as_ref().and_then(|w| w.upgrade());
            match parent {
                Some(p) => current = p,
                None => return Some(current),
            }
        }
    }

    async fn find_in_tree(&self, target: &str) -> Option<(Arc<Agent>, String)> {
        let root = self.root_arc()?;
        let mut stack: Vec<(Arc<Agent>, String)> = vec![(root, "lead".to_string())];
        while let Some((agent, path)) = stack.pop() {
            if path == target || (agent.name == target && agent.depth > 0) || (agent.session_id == target) {
                return Some((agent, path));
            }
            let children = agent.children.lock().await.clone();
            for child in children.into_iter().rev() {
                let child_path = format!("{path}/{}", child.name);
                stack.push((child, child_path));
            }
        }
        None
    }

    /// Wait until owned descendants finish and drain any queued notices.
    pub async fn drain_descendants(self: &Arc<Self>) -> Result<()> {
        loop {
            let children = self.children.lock().await.clone();
            let mut any_running = false;
            for child in children {
                if child.status() == "running" {
                    any_running = true;
                }
            }
            if any_running {
                tokio::time::sleep(Duration::from_millis(25)).await;
                // A child may become idle and enqueue a notice; claim turns.
                if self.inbox_len().await > 0 && self.status() == "idle" {
                    let _ = self.run_until_idle().await;
                }
                continue;
            }
            if self.inbox_len().await > 0 {
                let _ = self.run_until_idle().await;
                continue;
            }
            // Give just-finished children a moment to enqueue their final notice.
            tokio::time::sleep(Duration::from_millis(30)).await;
            let any_running = {
                let children = self.children.lock().await;
                children.iter().any(|c| c.status() == "running")
            };
            if !any_running && self.inbox_len().await == 0 {
                break;
            }
        }
        Ok(())
    }
}

struct TurnOutcome {
    last_text: String,
    reason: Value,
    error: Option<HarnessError>,
}

fn format_goal_view(data: &Value) -> String {
    let goal = data.get("goal").cloned().unwrap_or_else(|| json!({}));
    let phase = goal.get("phase").and_then(Value::as_str).unwrap_or("active");
    let view = json!({
        "goal": {
            "id": goal.get("id"),
            "revision": goal.get("revision"),
            "objective": goal.get("objective"),
            "phase": phase,
            "blockedReason": goal.get("blockedReason"),
            "roundsStarted": data.get("roundsStarted").and_then(Value::as_u64).unwrap_or(0),
            "maxGoalRounds": goal.get("maxGoalRounds"),
        },
        "activation": if phase == "active" { "armed" } else { "disarmed" },
    });
    // Drop null blockedReason for clean output.
    let mut view = view;
    if view["goal"]["blockedReason"].is_null() {
        if let Some(obj) = view["goal"].as_object_mut() {
            obj.remove("blockedReason");
        }
    }
    serde_json::to_string(&view).unwrap_or_else(|_| "{}".into())
}

fn with_error_finish(mut records: Vec<Value>, error: &HarnessError) -> Vec<Value> {
    records.push(json!({
        "type": "chunk",
        "time": now_ms(),
        "chunk": {
            "type": "finish",
            "reason": {
                "kind": "error",
                "failure": {"message": error.message, "code": error.code}
            }
        }
    }));
    records
}

async fn sleep_retry(retry: u32) {
    let override_ms = std::env::var("DSH_RETRY_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok());
    let ms = override_ms.unwrap_or_else(|| 100u64.saturating_mul(1u64 << retry.min(4)));
    tokio::time::sleep(Duration::from_millis(ms.min(2000))).await;
}

#[async_trait]
impl SubagentControl for Agent {
    async fn spawn(
        &self,
        _parent: &ToolContext,
        description: &str,
        name: Option<&str>,
        prompt: &str,
    ) -> Result<Value> {
        let parent = self.self_arc().ok_or_else(|| HarnessError::new("AGENT_GONE", "parent agent is no longer alive"))?;
        if self.depth >= self.runtime.config.subagent.max_depth {
            return Err(HarnessError::new(
                "MAX_DEPTH",
                format!(
                    "subagent recursion limit reached (maxDepth={})",
                    self.runtime.config.subagent.max_depth
                ),
            ));
        }
        let child_name = match name {
            Some(n) => {
                let exists = {
                    let children = self.children.lock().await;
                    children.iter().any(|c| c.name == n)
                };
                if exists {
                    return Err(HarnessError::new(
                        "AGENT_NAME_CONFLICT",
                        format!("a subagent named \"{n}\" already exists under this agent"),
                    ));
                }
                n.to_string()
            }
            None => {
                loop {
                    let n = self.child_counter.fetch_add(1, Ordering::SeqCst) + 1;
                    let candidate = format!("agent-{n}");
                    let exists = {
                        let children = self.children.lock().await;
                        children.iter().any(|c| c.name == candidate)
                    };
                    if !exists {
                        break candidate;
                    }
                }
            }
        };
        let create = crate::runtime::CreateAgentOptions {
            session_id: None,
            cwd: Some(self.cwd.read().unwrap().clone()),
            name: Some(child_name.clone()),
            description: Some(description.to_string()),
            provider: Some(self.current_provider()),
            model: Some(self.current_model()),
            reasoning_effort: self.current_effort(),
            max_tokens: self.max_tokens(),
            permission_mode: None,
            approval_policy: None,
            parent: Some(Arc::downgrade(&parent)),
            origin: Some("subagent".into()),
            delegation_depth: self.depth + 1,
        };
        let child = self.runtime.create_agent(create).await?;
        self.children.lock().await.push(child.clone());
        self.runtime
            .events
            .emit(
                "subagent.started",
                json!({
                    "sessionId": child.session_id,
                    "parentSessionId": self.session_id,
                    "name": child_name,
                    "description": description,
                }),
            )
            .await;
        let prompt_owned = prompt.to_string();
        let child_clone = child.clone();
        let parent_weak = Arc::downgrade(&parent);
        let parent_session = self.session_id.clone();
        let child_name_task = child_name.clone();
        tokio::spawn(async move {
            let outcome = child_clone.prompt(&prompt_owned, None).await;
            let last_text = outcome
                .as_ref()
                .map(|o| o.final_response.clone())
                .unwrap_or_else(|e| format!("Subagent failed: {}", e.message));
            let failed = outcome.is_err()
                || outcome
                    .as_ref()
                    .map(|o| {
                        o.reason
                            .as_ref()
                            .and_then(|r| r.get("kind"))
                            .and_then(Value::as_str)
                            == Some("error")
                    })
                    .unwrap_or(false);
            if let Ok(o) = &outcome {
                *child_clone.last_result.write().unwrap() = Some(o.final_response.clone());
            }
            if let Some(parent) = parent_weak.upgrade() {
                let status = if failed { "failed" } else { "completed" };
                parent
                    .runtime
                    .events
                    .emit(
                        "subagent.finished",
                        json!({
                            "sessionId": child_clone.session_id,
                            "parentSessionId": parent_session,
                            "name": child_name_task,
                            "status": status,
                            "lastAssistantMessage": last_text,
                        }),
                    )
                    .await;
                let body = if last_text.trim().is_empty() {
                    format!("Subagent \"{child_name_task}\" finished ({status}) with no final message.")
                } else {
                    format!("Subagent \"{child_name_task}\" finished ({status}).\n\nResult:\n{last_text}")
                };
                let mut msg = Message::user(body);
                msg.source = Some(json!({
                    "kind": "subagent-notice",
                    "form": "notice",
                    "summary": format!("{status}: {child_name_task}"),
                    "agent": child_name_task,
                    "sessionId": child_clone.session_id,
                }));
                let target = if parent.status() == "running" { "next-step" } else { "next-turn" };
                let _ = parent.enqueue_message(msg, target).await;
            }
        });
        Ok(json!({
            "name": child_name,
            "sessionId": child.session_id,
            "status": "running",
            "description": description,
        }))
    }

    async fn spawn_sync(
        &self,
        parent: &ToolContext,
        description: &str,
        prompt: &str,
        model: Option<&str>,
        _phase: Option<&str>,
    ) -> Result<String> {
        let created = self.spawn(parent, description, None, prompt).await?;
        let name = created.get("name").and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(m) = model {
            if let Some((child, _)) = self.find_in_tree(&name).await {
                let _ = child.set_model(None, Some(m.to_string()), None).await;
            }
        }
        // Wait for completion by polling the child's status and result.
        let (child, _) = self
            .find_in_tree(&name)
            .await
            .ok_or_else(|| HarnessError::new("AGENT_NOT_FOUND", "spawned subagent disappeared"))?;
        loop {
            if child.status() == "idle" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // If the child failed to produce a result, surface it.
        Ok(child.last_result().unwrap_or_default())
    }

    async fn send_message(&self, _parent: &ToolContext, agent: &str, message: &str) -> Result<Value> {
        let (target, path) = self
            .find_in_tree(agent)
            .await
            .ok_or_else(|| HarnessError::new("AGENT_NOT_FOUND", format!("agent \"{agent}\" is not in your subagent tree")))?;
        if target.session_id == self.session_id {
            return Err(HarnessError::new("INVALID_ARGS", "cannot send_message to yourself"));
        }
        let mut msg = Message::user(message);
        msg.source = Some(json!({
            "kind": "agent-message",
            "from": self.name,
            "fromSessionId": self.session_id,
            "form": "relay",
        }));
        let was_running = target.status() == "running";
        let target_kind = if was_running { "next-step" } else { "next-turn" };
        target.enqueue_message(msg, target_kind).await?;
        if !was_running {
            let target_clone = target.clone();
            tokio::spawn(async move {
                let _ = target_clone.run_until_idle().await;
            });
        }
        Ok(json!({
            "agent": path,
            "sessionId": target.session_id,
            "message": format!("Delivered message to \"{path}\"."),
            "queuedForNextStep": was_running,
        }))
    }

    async fn wait_agent(&self, _parent: &ToolContext, timeout_ms: u64) -> Result<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let pending = self.inbox_len().await;
            if pending > 0 {
                return Ok(json!({"timedOut": false, "pending": pending}));
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(json!({"timedOut": true, "pending": 0}));
            }
            let remaining = deadline - now;
            let step = remaining.min(Duration::from_millis(100));
            tokio::select! {
                _ = self.inbox_notify.notified() => {}
                _ = tokio::time::sleep(step) => {}
            }
        }
    }

    async fn list_agents(&self, _parent: &ToolContext) -> Result<Value> {
        let Some(root) = self.root_arc() else {
            return Ok(json!({"agents": [], "capacity": {"running": 0, "limit": self.runtime.config.subagent.max_parallel}}));
        };
        let mut rows = Vec::new();
        let mut stack: Vec<(Arc<Agent>, String)> = vec![(root.clone(), "lead".into())];
        while let Some((agent, path)) = stack.pop() {
            let status = if agent.status() == "running" { "running" } else { "inactive" };
            rows.push(json!({
                "name": path,
                "description": agent.description,
                "status": status,
                "sessionId": agent.session_id,
                "depth": agent.depth,
                "isSelf": agent.session_id == self.session_id,
            }));
            let children = agent.children.lock().await.clone();
            for child in children.into_iter().rev() {
                let child_path = format!("{path}/{}", child.name);
                stack.push((child, child_path));
            }
        }
        let running = rows.iter().filter(|r| r["status"] == "running").count();
        Ok(json!({
            "agents": rows,
            "capacity": {"running": running, "limit": self.runtime.config.subagent.max_parallel},
        }))
    }

    async fn interrupt_agent(&self, _parent: &ToolContext, agent: &str) -> Result<Value> {
        let (target, path) = self
            .find_in_tree(agent)
            .await
            .ok_or_else(|| HarnessError::new("AGENT_NOT_FOUND", format!("agent \"{agent}\" is not in your subagent tree")))?;
        if target.session_id == self.session_id {
            return Err(HarnessError::new("INVALID_ARGS", "cannot interrupt yourself with interrupt_agent"));
        }
        // Only descendants owned under the caller may be interrupted.
        if target.depth <= self.depth {
            return Err(HarnessError::new(
                "UNAUTHORIZED",
                format!("agent \"{agent}\" is not a descendant of the caller"),
            ));
        }
        target.cancel_turn("parent").await;
        Ok(json!({"agent": path, "sessionId": target.session_id, "interrupted": true}))
    }
}

// Keep SessionBridge/Agent helpers used.
#[allow(dead_code)]
fn _unused(_: Arc<dyn SessionBridge>, _: Arc<dyn Tool>) {}
