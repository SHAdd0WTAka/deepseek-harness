//! Owning-session bridge exposed to tools and the agent loop, emitting
//! `session/event` notifications on every append.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_core::{
    EventBus, HarnessError, Result, SessionBridge, SessionEvent, SessionEventInput, SurfaceOp, now_ms,
};
use dsh_session::{Session, session_detail};
use serde_json::{Value, json};
use tokio::sync::Mutex;

pub struct SessionHandle {
    pub session: Arc<Mutex<Session>>,
    pub events: EventBus,
}

impl SessionHandle {
    pub fn new(session: Arc<Mutex<Session>>, events: EventBus) -> Self {
        Self { session, events }
    }

    pub async fn session_id(&self) -> String {
        self.session.lock().await.id().to_string()
    }

    /// Append an event and publish the live `session/event` notification.
    pub async fn append(&self, input: SessionEventInput) -> Result<SessionEvent> {
        let event = {
            let mut guard = self.session.lock().await;
            guard.append(input)?
        };
        self.publish(&event).await;
        Ok(event)
    }

    pub async fn publish(&self, event: &SessionEvent) {
        let sid = self.session.lock().await.id().to_string();
        let event_json = serde_json::to_value(event).unwrap_or(Value::Null);
        self.events
            .emit(
                "session/event",
                json!({"sessionId": sid, "event": event_json}),
            )
            .await;
    }

    pub async fn append_simple(&self, event_type: &str, data: Value) -> Result<u64> {
        let ev = self.append(SessionEventInput::new(event_type, data)).await?;
        Ok(ev.seq())
    }

    pub async fn append_surface(&self, event_type: &str, data: Value) -> Result<u64> {
        let ev = self
            .append(SessionEventInput::new(event_type, data).surface(SurfaceOp::append()))
            .await?;
        Ok(ev.seq())
    }

    /// Count goal rounds admitted since the latest goal creation.
    pub async fn goal_rounds(&self) -> usize {
        let guard = self.session.lock().await;
        let mut start_seq: Option<u64> = None;
        for ev in &guard.events {
            if ev.event_type == "goal/change"
                && ev.data.get("operation").and_then(Value::as_str) == Some("create")
            {
                start_seq = Some(ev.seq());
            }
        }
        let Some(start) = start_seq else { return 0 };
        guard
            .events
            .iter()
            .filter(|ev| {
                ev.seq() > start
                    && ev.event_type == "user/message"
                    && ev
                        .data
                        .get("source")
                        .and_then(|s| s.get("kind"))
                        .and_then(Value::as_str)
                        == Some("goal")
            })
            .count()
    }
}

#[async_trait]
impl SessionBridge for SessionHandle {
    async fn append_event(&self, event_type: &str, data: Value) -> Result<u64> {
        self.append_simple(event_type, data).await
    }

    async fn append_surface_event(&self, event_type: &str, data: Value) -> Result<u64> {
        self.append_surface(event_type, data).await
    }

    async fn snapshot(&self) -> Value {
        let guard = self.session.lock().await;
        session_detail(&guard)
    }

    async fn goal(&self) -> Option<Value> {
        let rounds = self.goal_rounds().await;
        let guard = self.session.lock().await;
        let latest = guard
            .events
            .iter()
            .rev()
            .find(|e| e.event_type == "goal/change")
            .map(|e| e.data.clone())?;
        let op = latest.get("operation").and_then(Value::as_str).unwrap_or("");
        if op == "clear" {
            return None;
        }
        let mut data = latest;
        if let Some(obj) = data.as_object_mut() {
            obj.insert("roundsStarted".into(), json!(rounds));
        }
        Some(data)
    }

    async fn set_goal(&self, mut goal: Value) -> Result<()> {
        // Keep roundsStarted accurate at commit time.
        let rounds = self.goal_rounds().await;
        if let Some(obj) = goal.as_object_mut() {
            let existing = obj.get("roundsStarted").and_then(Value::as_u64).unwrap_or(0) as usize;
            if rounds > existing {
                obj.insert("roundsStarted".into(), json!(rounds));
            }
        }
        self.append_simple("goal/change", goal).await?;
        Ok(())
    }

    async fn todos(&self) -> Value {
        let guard = self.session.lock().await;
        guard.todos()
    }

    async fn plan_mode(&self) -> bool {
        let guard = self.session.lock().await;
        guard
            .events
            .iter()
            .rev()
            .find(|e| e.event_type == "plan/mode")
            .and_then(|e| e.data.get("active").and_then(Value::as_bool))
            .unwrap_or(false)
    }

    async fn set_plan_mode(&self, active: bool, _plan: Option<String>) -> Result<()> {
        self.append_simple("plan/mode", json!({"active": active})).await?;
        Ok(())
    }

    async fn append_title(&self, title: &str) -> Result<()> {
        let (first_user_seq, exists) = {
            let guard = self.session.lock().await;
            let exists = guard.events.iter().any(|e| e.event_type == "session/title");
            let first = guard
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
                .map(|e| e.seq());
            (first, exists)
        };
        if exists {
            return Ok(());
        }
        let mut data = json!({
            "title": title,
            "source": {"kind": "fallback"},
            "messageSeqs": first_user_seq.map(|s| vec![s]).unwrap_or_default(),
        });
        let _ = &mut data;
        self.append_simple("session/title", data).await?;
        Ok(())
    }

    async fn session_id(&self) -> String {
        SessionHandle::session_id(self).await
    }
}

/// Deterministic fallback title: first five words, bounded to 40 bytes.
pub fn fallback_title(text: &str) -> String {
    let cleaned: String = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let words: Vec<&str> = cleaned.split_whitespace().take(5).collect();
    let mut title = words.join(" ");
    if title.is_empty() {
        title = "New session".into();
    }
    if title.len() > 40 {
        let mut end = 40;
        while !title.is_char_boundary(end) {
            end -= 1;
        }
        title.truncate(end);
    }
    title
}

pub async fn append_baseline_policy(
    handle: &SessionHandle,
    permission_mode: &str,
    approval_policy: &str,
) -> Result<()> {
    let needs = {
        let guard = handle.session.lock().await;
        guard.events.is_empty()
    };
    if needs {
        handle
            .append_simple("permission/preset", json!({"preset": permission_mode}))
            .await?;
        handle
            .append_simple("sandbox/mode", json!({"mode": permission_mode}))
            .await?;
        handle
            .append_simple("approval/policy", json!({"policy": approval_policy}))
            .await?;
    } else {
        // Ensure policy events exist for imported logs that carry none.
        let guard = handle.session.lock().await;
        let has_perm = guard.events.iter().any(|e| e.event_type == "permission/preset");
        let has_sandbox = guard.events.iter().any(|e| e.event_type == "sandbox/mode");
        let has_approval = guard.events.iter().any(|e| e.event_type == "approval/policy");
        drop(guard);
        if !has_perm {
            handle
                .append_simple("permission/preset", json!({"preset": permission_mode}))
                .await?;
        }
        if !has_sandbox {
            handle
                .append_simple("sandbox/mode", json!({"mode": permission_mode}))
                .await?;
        }
        if !has_approval {
            handle
                .append_simple("approval/policy", json!({"policy": approval_policy}))
                .await?;
        }
    }
    Ok(())
}

/// Build a `HarnessError` when a session has no baseline policy events.
#[allow(dead_code)]
pub fn missing_policy_error() -> HarnessError {
    HarnessError::new("SESSION_POLICY_MISSING", "session has no policy baseline")
}

#[allow(dead_code)]
fn _now() -> u64 {
    now_ms()
}
