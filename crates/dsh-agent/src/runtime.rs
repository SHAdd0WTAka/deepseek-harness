//! Process-level harness runtime: composes configuration, LLM routes, tool
//! registry, MCP servers, session store, and live agent registry.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, Weak};

use dsh_config::RuntimeConfig;
use dsh_core::{EventBus, HarnessError, Message, Result, SessionBridge, now_ms};
use dsh_llm::LlmRouter;
use dsh_session::{CreateSessionOptions, SessionStore, SessionSummary, session_detail};
use dsh_tools::{
    ToolRegistry, ToolRuntime, register_builtin_tools, register_mcp_tools,
};
use serde_json::{Value, json};
use tokio::sync::RwLock;

use crate::agent::{Agent, RunOutcome};
use crate::session_handle::SessionHandle;

pub struct AgentInitOptions {
    pub name: Option<String>,
    pub description: Option<String>,
    pub depth: u32,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_tokens: Option<u64>,
    pub parent: Option<Weak<Agent>>,
}

pub struct CreateAgentOptions {
    pub session_id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_tokens: Option<u64>,
    pub permission_mode: Option<String>,
    pub approval_policy: Option<String>,
    pub parent: Option<Weak<Agent>>,
    pub origin: Option<String>,
    pub delegation_depth: u32,
}

impl Default for CreateAgentOptions {
    fn default() -> Self {
        Self {
            session_id: None,
            cwd: None,
            name: None,
            description: None,
            provider: None,
            model: None,
            reasoning_effort: None,
            max_tokens: None,
            permission_mode: None,
            approval_policy: None,
            parent: None,
            origin: None,
            delegation_depth: 0,
        }
    }
}

pub struct HarnessRuntime {
    pub config: RuntimeConfig,
    pub router: Arc<LlmRouter>,
    pub registry: Arc<ToolRegistry>,
    pub tools: Arc<ToolRuntime>,
    pub events: EventBus,
    pub store: SessionStore,
    pub mcp_errors: Vec<Value>,
    pub telemetry: Option<dsh_telemetry::TelemetryExporter>,
    agents: StdMutex<HashMap<String, Arc<Agent>>>,
    pub config_lock: RwLock<()>,
}

impl HarnessRuntime {
    pub async fn new(config: RuntimeConfig) -> Result<Arc<Self>> {
        let store = SessionStore::new(dsh_config::sessions_root());
        let tools = Arc::new(ToolRuntime::from_config(&config));
        let mut mcp_errors = Vec::new();
        if !config.mcp_servers.is_empty() {
            let results = tools.mcp.connect_all(&config.mcp_servers).await;
            for (name, result) in results {
                if let Err(err) = result {
                    eprintln!("dsh: mcp server {name}: {}", err.message);
                    mcp_errors.push(json!({"server": name, "error": err.message, "code": err.code}));
                }
            }
        }
        let registry = Arc::new(ToolRegistry::new());
        register_builtin_tools(&registry, &tools);
        register_mcp_tools(&registry, &tools);
        let router = LlmRouter::from_runtime(&config);
        let events = EventBus::new();
        let telemetry = match &dsh_config::load_settings().telemetry {
            Some(t) if t.enabled && !t.endpoint.trim().is_empty() => {
                match dsh_telemetry::TelemetryExporter::new(t) {
                    Ok(exp) => Some(exp),
                    Err(e) => {
                        eprintln!("dsh: telemetry disabled: {}", e.message);
                        None
                    }
                }
            }
            _ => None,
        };
        let runtime = Arc::new(Self {
            config,
            router,
            registry,
            tools,
            events,
            store,
            mcp_errors,
            telemetry,
            agents: StdMutex::new(HashMap::new()),
            config_lock: RwLock::new(()),
        });
        Self::install_job_notifier(&runtime);
        Self::spawn_scheduler(&runtime);
        Self::spawn_telemetry(&runtime);
        Ok(runtime)
    }

    fn install_job_notifier(runtime: &Arc<Self>) {
        let weak = Arc::downgrade(runtime);
        runtime.tools.jobs.set_on_finish(Arc::new(move |info| {
            let Some(rt) = weak.upgrade() else { return };
            if info.owner_session.is_empty() {
                return;
            }
            let Some(agent) = rt.get_agent(&info.owner_session) else {
                return;
            };
            let body = format!(
                "<job_notice>\nBackground job {} ({}) finished {}.\n</job_notice>",
                info.id,
                dsh_tools::mcp_truncate_label(&info.label, 120),
                info.detail_status_line()
            );
            tokio::spawn(async move {
                let mut msg = Message::user(body);
                msg.source = Some(json!({
                    "kind": "job-notice",
                    "form": "notice",
                    "summary": format!("job {} finished", info.id),
                    "jobId": info.id,
                }));
                let target = if agent.status() == "running" { "next-step" } else { "next-turn" };
                let _ = agent.enqueue_message(msg, target).await;
            });
        }));
    }

    fn spawn_scheduler(runtime: &Arc<Self>) {
        let weak = Arc::downgrade(runtime);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
            loop {
                interval.tick().await;
                let Some(rt) = weak.upgrade() else { break };
                let now = now_ms();
                let due = rt.tools.schedules.due(now);
                drop(rt);
                for task in due {
                    let Some(rt) = weak.upgrade() else { break };
                    tokio::spawn(async move {
                        deliver_schedule_task(rt, task).await;
                    });
                }
            }
        });
    }

    fn spawn_telemetry(runtime: &Arc<Self>) {
        let Some(exporter) = runtime.telemetry.clone() else { return };
        let events = runtime.events.clone();
        tokio::spawn(async move {
            let mut rx = events.subscribe().await;
            loop {
                match rx.recv().await {
                    Ok(env) => {
                        let span_name = env.topic.replace('/', ".");
                        let mut attrs = json!({"topic": env.topic});
                        if let Some(obj) = env.payload.as_object() {
                            for key in ["sessionId", "status", "tool", "callId", "name", "parentSessionId"] {
                                if let Some(v) = obj.get(key) {
                                    attrs[key] = v.clone();
                                }
                            }
                            if let Some(ev) = obj.get("event").and_then(|e| e.get("type")) {
                                attrs["eventType"] = ev.clone();
                            }
                        }
                        exporter.record(&span_name, attrs, 0);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    pub(crate) fn register_agent(&self, agent: &Arc<Agent>) {
        self.agents
            .lock()
            .unwrap()
            .insert(agent.session_id.clone(), agent.clone());
    }

    pub fn get_agent(&self, session_id: &str) -> Option<Arc<Agent>> {
        self.agents.lock().unwrap().get(session_id).cloned()
    }

    pub fn live_agents(&self) -> Vec<Arc<Agent>> {
        self.agents.lock().unwrap().values().cloned().collect()
    }

    pub fn unregister_agent(&self, session_id: &str) {
        self.agents.lock().unwrap().remove(session_id);
    }

    pub async fn create_agent(self: &Arc<Self>, opts: CreateAgentOptions) -> Result<Arc<Agent>> {
        let cwd = opts.cwd.clone().unwrap_or_else(|| self.config.cwd.clone());
        let parent_session = opts
            .parent
            .as_ref()
            .and_then(|w| w.upgrade())
            .map(|p| p.session_id.clone());
        let session = self.store.create(CreateSessionOptions {
            id: opts.session_id.clone(),
            cwd: Some(cwd),
            parent_session,
            origin: opts.origin.clone(),
            delegation_depth: opts.delegation_depth,
            agent_preset: None,
        })?;
        let agent = Agent::new(
            self.clone(),
            session,
            AgentInitOptions {
                name: opts.name.or_else(|| Some("lead".into())),
                description: opts.description,
                depth: opts.delegation_depth,
                provider: opts.provider,
                model: opts.model,
                reasoning_effort: opts.reasoning_effort,
                max_tokens: opts.max_tokens,
                parent: opts.parent,
            },
        )
        .await?;
        if let Some(mode) = opts.permission_mode {
            agent
                .handle
                .append_simple("permission/preset", json!({"preset": mode}))
                .await?;
            agent
                .handle
                .append_simple("sandbox/mode", json!({"mode": mode}))
                .await?;
        }
        if let Some(policy) = opts.approval_policy {
            agent
                .handle
                .append_simple("approval/policy", json!({"policy": policy}))
                .await?;
        }
        Ok(agent)
    }

    /// Resume a persisted session by id, repairing an interrupted final turn.
    pub async fn resume_agent(
        self: &Arc<Self>,
        session_id: &str,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        max_tokens: Option<u64>,
        permission_mode: Option<String>,
    ) -> Result<Arc<Agent>> {
        if self.get_agent(session_id).is_some() {
            return Err(HarnessError::new(
                "SESSION_OCCUPIED",
                format!("session \"{session_id}\" is already active in this runtime"),
            ));
        }
        let mut session = self.store.open(session_id)?;
        if session.header.origin.as_deref() == Some("subagent") {
            return Err(HarnessError::new(
                "SUBAGENT_SESSION",
                format!("session \"{session_id}\" is a subagent session and cannot be driven directly"),
            ));
        }
        // Repair unclosed final turn (crash-orphaned) before resuming.
        let unclosed_turn = {
            let mut last_start: Option<u64> = None;
            let mut last_end_seq: Option<u64> = None;
            for ev in &session.events {
                if ev.event_type == "turn/start" {
                    last_start = ev.data.get("turn").and_then(Value::as_u64);
                }
                if ev.event_type == "turn/end" {
                    last_end_seq = ev.seq;
                }
            }
            let has_open = match (&last_start, last_end_seq) {
                (Some(_), None) => true,
                (Some(_), Some(end_seq)) => session
                    .events
                    .iter()
                    .rev()
                    .find(|e| e.event_type == "turn/start")
                    .map(|e| e.seq() > end_seq)
                    .unwrap_or(false),
                _ => false,
            };
            if has_open {
                let turn = last_start.unwrap_or(1);
                let _ = session.append_simple(
                    "turn/end",
                    json!({"turn": turn, "reason": {"kind": "interrupted"}}),
                )?;
                Some(turn)
            } else {
                None
            }
        };
        let depth = session.header.delegation_depth;
        let agent = Agent::new(
            self.clone(),
            session,
            AgentInitOptions {
                name: Some(if depth == 0 { "lead".into() } else { format!("agent-{}", depth) }),
                description: None,
                depth,
                provider,
                model,
                reasoning_effort,
                max_tokens,
                parent: None,
            },
        )
        .await?;
        if let Some(mode) = permission_mode {
            let valid = ["read-only", "workspace-write", "danger-full-access", "full-access", "auto"];
            if !valid.contains(&mode.as_str()) {
                return Err(HarnessError::new(
                    "UNKNOWN_PERMISSION_PRESET",
                    format!("unknown permission preset \"{mode}\""),
                ));
            }
            let effective = if mode == "auto" { "workspace-write" } else { mode.as_str() };
            agent
                .handle
                .append_simple("permission/preset", json!({"preset": mode}))
                .await?;
            agent
                .handle
                .append_simple("sandbox/mode", json!({"mode": effective}))
                .await?;
        }
        let _ = unclosed_turn;
        Ok(agent)
    }

    /// Create a fork child at an event boundary.
    pub async fn fork_agent(
        self: &Arc<Self>,
        source_id: &str,
        new_id: Option<String>,
        event_count: Option<usize>,
        origin: Option<&str>,
    ) -> Result<Arc<Agent>> {
        let source = self.store.open(source_id)?;
        let forked = source.fork(&self.store, new_id, event_count, origin, Some(source_id))?;
        Agent::new(
            self.clone(),
            forked,
            AgentInitOptions {
                name: Some("lead".into()),
                description: None,
                depth: 0,
                provider: None,
                model: None,
                reasoning_effort: None,
                max_tokens: None,
                parent: None,
            },
        )
        .await
    }

    pub async fn session_snapshot(&self, session_id: &str) -> Result<Value> {
        if let Some(agent) = self.get_agent(session_id) {
            return Ok(agent.handle.snapshot().await);
        }
        let session = self.store.open(session_id)?;
        Ok(session_detail(&session))
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        self.store.list()
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<()> {
        if self.get_agent(session_id).is_some() {
            return Err(HarnessError::new(
                "SESSION_ACTIVE",
                format!("session \"{session_id}\" is active and cannot be deleted"),
            ));
        }
        self.store.delete(session_id)
    }

    /// Resolve or create the root agent for a session identity.
    pub async fn ensure_agent(
        self: &Arc<Self>,
        session_id: Option<String>,
        cwd: Option<PathBuf>,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        max_tokens: Option<u64>,
    ) -> Result<Arc<Agent>> {
        if let Some(id) = &session_id {
            if let Some(existing) = self.get_agent(id) {
                return Ok(existing);
            }
            if self.store.resolve_path(id).is_some() {
                return self
                    .resume_agent(id, provider, model, reasoning_effort, max_tokens, None)
                    .await;
            }
            let opts = CreateAgentOptions {
                session_id: Some(id.clone()),
                cwd,
                provider,
                model,
                reasoning_effort,
                max_tokens,
                ..Default::default()
            };
            return self.create_agent(opts).await;
        }
        let opts = CreateAgentOptions {
            cwd,
            provider,
            model,
            reasoning_effort,
            max_tokens,
            ..Default::default()
        };
        self.create_agent(opts).await
    }

    /// Run a complete one-shot task including descendant settlement notices.
    pub async fn run_headless_task(
        self: &Arc<Self>,
        session_id: Option<String>,
        cwd: Option<PathBuf>,
        task: &str,
        provider: Option<String>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        max_tokens: Option<u64>,
        permission_mode: Option<String>,
        approval_policy: Option<String>,
        additional_writable_roots: Vec<PathBuf>,
        zone: Option<&str>,
    ) -> Result<(Arc<Agent>, RunOutcome)> {
        let mut cfg = self.config.clone();
        if let Some(m) = &permission_mode {
            cfg.permission_mode = m.clone();
        }
        if let Some(a) = &approval_policy {
            cfg.approval_policy = a.clone();
        }
        cfg.additional_writable_roots = additional_writable_roots;
        // Build a fresh runtime with the effective policy when CLI overrides exist.
        let runtime = if permission_mode.is_some() || approval_policy.is_some() || !cfg.additional_writable_roots.is_empty() {
            let mut new_cfg = cfg.clone();
            new_cfg.mcp_servers = self.config.mcp_servers.clone();
            let rt = HarnessRuntime::new(new_cfg).await?;
            rt
        } else {
            self.clone()
        };
        let agent = runtime
            .ensure_agent(
                session_id,
                cwd,
                provider,
                model,
                reasoning_effort,
                max_tokens,
            )
            .await?;
        let outcome = agent.prompt(task, zone).await?;
        agent.drain_descendants().await?;
        // A notice may have driven a final parent turn during drain.
        let final_outcome = RunOutcome {
            session_id: agent.session_id.clone(),
            final_response: agent
                .last_result()
                .unwrap_or(outcome.final_response.clone()),
            reason: outcome.reason.clone(),
            turns: outcome.turns,
            error: outcome.error.clone(),
        };
        agent.handle.flush().await;
        Ok((agent, final_outcome))
    }

    /// Reload LLM routes after settings changes.
    pub async fn reload_routes(&self) {
        let _guard = self.config_lock.write().await;
        self.router.reload(&self.config);
    }

    pub fn now(&self) -> u64 {
        now_ms()
    }
}

// Provide a flush helper on SessionHandle extension used above.
impl SessionHandle {
    pub async fn flush(&self) {
        let guard = self.session.lock().await;
        let _ = guard.flush();
    }
}


async fn deliver_schedule_task(rt: Arc<HarnessRuntime>, task: dsh_tools::ScheduleTask) {
    let now = now_ms();
    let Some(updated) = rt.tools.schedules.mark_delivered(&task.id, now) else {
        return;
    };
    let _ = updated;
    let provider = rt.router.default_provider.clone();
    let model = rt.router.default_model.clone();
    let agent = match task.target.as_str() {
        "this_session" => {
            let Some(sid) = task.session_id.clone() else { return };
            let exists = rt.get_agent(&sid).is_some() || rt.store.resolve_path(&sid).is_some();
            if exists {
                rt.ensure_agent(
                    Some(sid),
                    task.workspace_root.as_ref().map(PathBuf::from),
                    Some(provider),
                    Some(model),
                    None,
                    None,
                )
                .await
            } else {
                rt.create_agent(CreateAgentOptions {
                    session_id: Some(sid),
                    cwd: task.workspace_root.as_ref().map(PathBuf::from),
                    provider: Some(provider),
                    model: Some(model),
                    ..Default::default()
                })
                .await
            }
        }
        _ => {
            let mut session_id = None;
            if task.target == "new_once" {
                if let Some(existing) = &task.session_id {
                    if rt.get_agent(existing).is_some() || rt.store.resolve_path(existing).is_some() {
                        session_id = Some(existing.clone());
                    }
                }
            }
            let agent = rt
                .create_agent(CreateAgentOptions {
                    session_id: session_id.clone(),
                    cwd: task.workspace_root.as_ref().map(PathBuf::from),
                    provider: Some(provider),
                    model: Some(model),
                    ..Default::default()
                })
                .await;
            if task.target == "new_once" {
                if let Ok(a) = &agent {
                    let _ = rt.tools.schedules.update(&task.id, |t| {
                        t.session_id = Some(a.session_id.clone());
                        Ok(())
                    });
                }
            }
            agent
        }
    };
    let Ok(agent) = agent else { return };
    let mut msg = Message::user(&task.prompt);
    msg.source = Some(json!({
        "kind": "schedule",
        "form": "notice",
        "summary": format!("scheduled: {}", task.title),
        "scheduleId": task.id,
        "title": task.title,
    }));
    let target = if agent.status() == "running" { "next-step" } else { "next-turn" };
    let _ = agent.enqueue_message(msg, target).await;
    if agent.status() == "idle" {
        let agent_clone = agent.clone();
        tokio::spawn(async move {
            let _ = agent_clone.run_until_idle().await;
            let _ = agent_clone.drain_descendants().await;
        });
    }
}
