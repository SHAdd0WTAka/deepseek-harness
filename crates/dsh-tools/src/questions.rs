//! Human-collaboration seams: user questions and approvals.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use dsh_core::{HarnessError, Result};
use serde_json::Value;

#[async_trait]
pub trait QuestionHandler: Send + Sync {
    /// Ask the human one or more structured questions. Returns `{answers: [...]}`
    /// or `{cancelled: true}` per the SDK/native answer contract.
    async fn ask(&self, session_id: &str, questions: Value) -> Result<Value>;
}

#[derive(Clone, Default)]
pub struct QuestionBroker {
    handler: Arc<RwLock<Option<Arc<dyn QuestionHandler>>>>,
}

impl QuestionBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_handler(&self, handler: Arc<dyn QuestionHandler>) {
        *self.handler.write().unwrap() = Some(handler);
    }

    pub fn clear_handler(&self) {
        *self.handler.write().unwrap() = None;
    }

    pub fn has_handler(&self) -> bool {
        self.handler.read().unwrap().is_some()
    }

    pub async fn ask(&self, session_id: &str, questions: Value) -> Result<Value> {
        let handler = self.handler.read().unwrap().clone().ok_or_else(|| {
            HarnessError::new(
                "NO_PROVIDER",
                "no user-question answerer is configured in this runtime",
            )
        })?;
        handler.ask(session_id, questions).await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOutcome {
    AllowedOnce,
    Rejected,
    Cancelled,
    Unavailable,
}

impl ApprovalOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApprovalOutcome::AllowedOnce => "allowed-once",
            ApprovalOutcome::Rejected => "rejected",
            ApprovalOutcome::Cancelled => "cancelled",
            ApprovalOutcome::Unavailable => "unavailable",
        }
    }
}

#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn request(&self, payload: Value) -> Result<Value>;
}

#[derive(Clone, Default)]
pub struct ApprovalBroker {
    handler: Arc<RwLock<Option<Arc<dyn ApprovalHandler>>>>,
}

impl ApprovalBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_handler(&self, handler: Arc<dyn ApprovalHandler>) {
        *self.handler.write().unwrap() = Some(handler);
    }

    pub fn has_handler(&self) -> bool {
        self.handler.read().unwrap().is_some()
    }

    pub async fn request(
        &self,
        session_id: &str,
        tool_name: &str,
        call_id: Option<&str>,
        reason: Option<&str>,
        policy: &str,
    ) -> ApprovalOutcome {
        if policy == "never" {
            return ApprovalOutcome::Rejected;
        }
        let handler = match self.handler.read().unwrap().clone() {
            Some(h) => h,
            None => return ApprovalOutcome::Unavailable,
        };
        let payload = serde_json::json!({
            "sessionId": session_id,
            "toolName": tool_name,
            "callId": call_id,
            "reason": reason,
        });
        match handler.request(payload).await {
            Ok(Value::String(s)) => match s.as_str() {
                "allowed-once" => ApprovalOutcome::AllowedOnce,
                "rejected" => ApprovalOutcome::Rejected,
                "cancelled" => ApprovalOutcome::Cancelled,
                _ => ApprovalOutcome::Unavailable,
            },
            Ok(v) => match v.get("outcome").and_then(Value::as_str).unwrap_or("") {
                "allowed-once" => ApprovalOutcome::AllowedOnce,
                "rejected" => ApprovalOutcome::Rejected,
                "cancelled" => ApprovalOutcome::Cancelled,
                _ => ApprovalOutcome::Unavailable,
            },
            Err(_) => ApprovalOutcome::Unavailable,
        }
    }
}
