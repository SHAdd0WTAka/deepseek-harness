//! Durable session event and header types (logical format version 4).

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SESSION_FORMAT_VERSION: u32 = 4;

/// Every session event type this build understands. Events outside this set
/// must carry `ignorable: true` to be skipped on read.
pub const KNOWN_SESSION_EVENT_TYPES: &[&str] = &[
    "action-cards/decision",
    "agent-preset/selected",
    "agent/inbox/spliced",
    "approval/asked",
    "approval/decided",
    "approval/policy",
    "assistant/attempt",
    "assistant/message",
    "command/done",
    "command/run",
    "compaction/end",
    "compaction/prune",
    "compaction/start",
    "compaction/summary",
    "deliverables/presented",
    "developer/message",
    "feedback/message-delete",
    "feedback/message-put",
    "feedback/record",
    "goal/change",
    "hook/invoked",
    "hook/result",
    "image/offload",
    "job/registered",
    "job/settled",
    "llm/retry",
    "llm/retry-started",
    "model/selection",
    "permission/preset",
    "plan/mode",
    "request/context",
    "request/header",
    "sandbox/mode",
    "schedule/change",
    "session-log-deepseek/delivery-accepted",
    "session/end-seed",
    "session/title",
    "session/title-llm-request",
    "step/end",
    "step/start",
    "subagent/catalog",
    "subagent/descriptor",
    "subagent/model-selection-policy",
    "system/message",
    "team/member",
    "team/message/delivered",
    "team/message/queued",
    "team/mode",
    "team/task",
    "todo/write",
    "tool-workflow/agent-end",
    "tool-workflow/agent-start",
    "tool-workflow/run-end",
    "tool-workflow/run-start",
    "tool/call",
    "tool/ptc-dispatch",
    "tool/ptc-dispatch-start",
    "tool/result",
    "turn/end",
    "turn/start",
    "user/message",
    "web/deepseek-search-llm-request",
    "working-directory/change",
    "workspace-root/change",
    "workspace/changes",
];

pub fn is_known_event_type(event_type: &str) -> bool {
    KNOWN_SESSION_EVENT_TYPES.contains(&event_type)
}

/// Immutable session metadata stored outside the event log. Serializes as the
/// first JSONL header record with `type: "session"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionHeader {
    #[serde(rename = "type", default = "header_type")]
    pub record_type: String,
    pub version: u32,
    pub id: String,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(rename = "parentSession", default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(rename = "isSeeded")]
    pub is_seeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(rename = "delegationDepth", default)]
    pub delegation_depth: u32,
    #[serde(rename = "agentPreset", default, skip_serializing_if = "Option::is_none")]
    pub agent_preset: Option<String>,
}

fn header_type() -> String {
    "session".to_string()
}

impl SessionHeader {
    pub fn new(id: impl Into<String>, cwd: Option<String>) -> Self {
        Self {
            record_type: "session".into(),
            version: SESSION_FORMAT_VERSION,
            id: id.into(),
            created_at: crate::now_ms(),
            cwd,
            parent_session: None,
            is_seeded: false,
            origin: None,
            delegation_depth: 0,
            agent_preset: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum SurfaceOp {
    Append(String),
    Replace {
        op: String,
        #[serde(rename = "startSeq")]
        start_seq: u64,
        #[serde(rename = "endSeq")]
        end_seq: u64,
    },
}

impl SurfaceOp {
    pub fn append() -> Self {
        SurfaceOp::Append("append".into())
    }

    pub fn is_append(&self) -> bool {
        matches!(self, SurfaceOp::Append(s) if s == "append")
    }
}

/// One immutable entry in the session log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<u64>,
    pub data: Value,
    #[serde(rename = "surfaceOp", default, skip_serializing_if = "Option::is_none")]
    pub surface_op: Option<Value>,
    #[serde(rename = "sourceEventSeqs", default, skip_serializing_if = "Option::is_none")]
    pub source_event_seqs: Option<Vec<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignorable: Option<bool>,
}

impl SessionEvent {
    pub fn new(event_type: impl Into<String>, data: Value) -> Self {
        Self {
            event_type: event_type.into(),
            seq: None,
            time: None,
            data,
            surface_op: None,
            source_event_seqs: None,
            ignorable: None,
        }
    }

    pub fn with_surface(mut self, op: SurfaceOp) -> Self {
        self.surface_op = Some(serde_json::to_value(op).unwrap_or(Value::Null));
        self
    }

    pub fn seq(&self) -> u64 {
        self.seq.unwrap_or(0)
    }
}

/// Builder-style input passed to `Session::append`.
#[derive(Debug, Clone)]
pub struct SessionEventInput {
    pub event_type: String,
    pub data: Value,
    pub surface_op: Option<SurfaceOp>,
    pub source_event_seqs: Option<Vec<u64>>,
    pub ignorable: Option<bool>,
}

impl SessionEventInput {
    pub fn new(event_type: impl Into<String>, data: Value) -> Self {
        Self {
            event_type: event_type.into(),
            data,
            surface_op: None,
            source_event_seqs: None,
            ignorable: None,
        }
    }

    pub fn surface(mut self, op: SurfaceOp) -> Self {
        self.surface_op = Some(op);
        self
    }

    pub fn source_seqs(mut self, seqs: Vec<u64>) -> Self {
        self.source_event_seqs = Some(seqs);
        self
    }

    pub fn ignorable(mut self, value: bool) -> Self {
        self.ignorable = Some(value);
        self
    }
}
