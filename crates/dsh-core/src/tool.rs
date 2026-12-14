//! Model-facing tool schema, session bridge, subagent control seam, and
//! execution contract.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cancel::CancelToken;
use crate::error::{HarnessError, Result};
use crate::events::EventBus;

/// JSON-schema description of a tool, as sent to the model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    /// JSON Schema object for the arguments.
    pub parameters: Value,
    #[serde(rename = "deferLoading", default, skip_serializing_if = "Option::is_none")]
    pub defer_loading: Option<bool>,
}

/// Result returned by a tool executor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Model-facing text content.
    pub content: String,
    #[serde(default, rename = "isError", skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// Tool-private presentation payload stored on the `tool/result` event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
    /// Optional structured failure identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            is_error: None,
            meta: None,
            error: None,
        }
    }

    pub fn err(err: &HarnessError) -> Self {
        Self {
            content: format!("Error: {}", err.message),
            is_error: Some(true),
            meta: None,
            error: Some(serde_json::json!({
                "name": "HarnessError",
                "code": err.code,
                "reason": err.reason,
            })),
        }
    }

    pub fn with_meta(mut self, meta: Value) -> Self {
        self.meta = Some(meta);
        self
    }
}

/// Owning-session operations exposed to tools without coupling `dsh-core` to
/// the persistence crate. Implemented by the agent's session handle.
#[async_trait]
pub trait SessionBridge: Send + Sync {
    async fn append_event(&self, event_type: &str, data: Value) -> Result<u64>;
    async fn append_surface_event(&self, event_type: &str, data: Value) -> Result<u64>;
    async fn snapshot(&self) -> Value;
    async fn goal(&self) -> Option<Value>;
    async fn set_goal(&self, goal: Value) -> Result<()>;
    async fn todos(&self) -> Value;
    async fn plan_mode(&self) -> bool;
    async fn set_plan_mode(&self, active: bool, plan: Option<String>) -> Result<()>;
    async fn append_title(&self, title: &str) -> Result<()>;
    async fn session_id(&self) -> String;
}

/// Subagent orchestration seam used by delegation and control tools.
#[async_trait]
pub trait SubagentControl: Send + Sync {
    async fn spawn(
        &self,
        parent: &ToolContext,
        description: &str,
        name: Option<&str>,
        prompt: &str,
    ) -> Result<Value>;
    async fn spawn_sync(
        &self,
        parent: &ToolContext,
        description: &str,
        prompt: &str,
        model: Option<&str>,
        phase: Option<&str>,
    ) -> Result<String>;
    async fn send_message(&self, parent: &ToolContext, agent: &str, message: &str) -> Result<Value>;
    async fn wait_agent(&self, parent: &ToolContext, timeout_ms: u64) -> Result<Value>;
    async fn list_agents(&self, parent: &ToolContext) -> Result<Value>;
    async fn interrupt_agent(&self, parent: &ToolContext, agent: &str) -> Result<Value>;
}

/// Re-entrant tool invocation seam used by programmatic tools such as
/// `run_code` to call other registered tools through the guarded pipeline.
#[async_trait]
pub trait ToolInvoker: Send + Sync {
    async fn invoke(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
        call_id: &str,
    ) -> Result<ToolOutput>;
    fn names(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Execution context handed to every tool call.
#[derive(Clone)]
pub struct ToolContext {
    pub session_id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub agent_depth: u32,
    pub cwd: Arc<std::sync::RwLock<PathBuf>>,
    pub workspace_root: PathBuf,
    pub cancel: CancelToken,
    pub events: EventBus,
    /// Opaque shared runtime services keyed by name (jobs, skills, questions,
    /// MCP, terminals, session store, etc.).
    pub services: Arc<dyn std::any::Any + Send + Sync>,
    pub session: Option<Arc<dyn SessionBridge>>,
    pub subagents: Option<Arc<dyn SubagentControl>>,
    pub invoker: Option<Arc<dyn ToolInvoker>>,
    /// Active execution host id; `"local"` or a configured SSH host name.
    pub active_host: Arc<std::sync::Mutex<String>>,
    pub permission_mode: String,
    pub approval_policy: String,
    pub additional_writable_roots: Vec<PathBuf>,
    pub model: String,
    pub provider: String,
    pub model_supports_images: bool,
}

impl ToolContext {
    pub fn cwd_path(&self) -> PathBuf {
        self.cwd.read().unwrap().clone()
    }

    pub fn runtime<T: 'static + Send + Sync>(&self) -> Option<&T> {
        self.services.downcast_ref::<T>()
    }
}

/// A registered model-facing tool.
#[async_trait]
pub trait Tool: Send + Sync {
    fn schema(&self) -> ToolSchema;

    /// Optional guidance section injected into the system prompt when the tool
    /// is registered.
    fn prompt_section(&self) -> Option<String> {
        None
    }

    /// Concurrency safety class used by the execution pipeline.
    fn read_only(&self) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput>;
}
