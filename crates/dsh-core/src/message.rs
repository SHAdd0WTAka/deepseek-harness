//! Provider-neutral message and content block vocabulary.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::util::random_id;

/// One ordered content block. Wire tags match the original `dsh-llm`
/// serialization (`text`, `reasoning`, `tool-call`, `image`, `file`,
/// `tool-addition`, `tool-removal`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    Image {
        attachment: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offloaded: Option<bool>,
    },
    File {
        attachment: Value,
    },
    ToolAddition {
        #[serde(rename = "toolName")]
        tool_name: String,
    },
    ToolRemoval {
        #[serde(rename = "toolName")]
        tool_name: String,
    },
    /// Unknown block preserved for forward compatibility with merge-extensible
    /// wire content. Never produced from known constructors.
    #[serde(other)]
    Unknown,
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        ContentBlock::Text { text: text.into() }
    }

    pub fn reasoning(text: impl Into<String>) -> Self {
        ContentBlock::Reasoning { text: text.into() }
    }

    pub fn tool_call(id: impl Into<String>, name: impl Into<String>, arguments: impl Into<String>) -> Self {
        ContentBlock::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }

    pub fn is_text(&self) -> bool {
        matches!(self, ContentBlock::Text { .. })
    }

    pub fn block_type(&self) -> &'static str {
        match self {
            ContentBlock::Text { .. } => "text",
            ContentBlock::Reasoning { .. } => "reasoning",
            ContentBlock::ToolCall { .. } => "tool-call",
            ContentBlock::Image { .. } => "image",
            ContentBlock::File { .. } => "file",
            ContentBlock::ToolAddition { .. } => "tool-addition",
            ContentBlock::ToolRemoval { .. } => "tool-removal",
            ContentBlock::Unknown => "unknown",
        }
    }
}

/// A durable or request-only conversation message.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, rename = "toolCallId", skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, rename = "isError", skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

impl Message {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: vec![ContentBlock::text(text)],
            source: Some(json!({"kind": "user"})),
            id: Some(random_id("message")),
            ..Default::default()
        }
    }

    pub fn user_with_zone(text: impl Into<String>, zone: Option<&str>) -> Self {
        let mut msg = Self::user(text);
        let mut source = json!({"kind": "user"});
        if let Some(zone) = zone {
            source["clientTimeZone"] = json!(zone);
        }
        msg.source = Some(source);
        msg
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: vec![ContentBlock::text(text)],
            source: Some(json!({"kind": "system-prompt"})),
            id: Some(random_id("message")),
            ..Default::default()
        }
    }

    pub fn assistant(blocks: Vec<ContentBlock>, provider: &str, model: &str) -> Self {
        Self {
            role: "assistant".into(),
            content: blocks,
            source: Some(json!({"kind": "model", "provider": provider, "model": model})),
            id: Some(random_id("message")),
            ..Default::default()
        }
    }

    pub fn tool_result(call_id: impl Into<String>, text: impl Into<String>, is_error: Option<bool>) -> Self {
        let call_id = call_id.into();
        Self {
            role: "tool".into(),
            content: vec![ContentBlock::text(text)],
            source: Some(json!({"kind": "tool", "callId": call_id})),
            id: Some(random_id("message")),
            tool_call_id: Some(call_id),
            is_error,
            ..Default::default()
        }
    }

    /// Concatenate all text blocks.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let ContentBlock::Text { text } = block {
                out.push_str(text);
            }
        }
        out
    }

    pub fn reasoning(&self) -> String {
        let mut out = String::new();
        for block in &self.content {
            if let ContentBlock::Reasoning { text } = block {
                out.push_str(text);
            }
        }
        out
    }

    pub fn tool_calls(&self) -> Vec<&ContentBlock> {
        self.content
            .iter()
            .filter(|b| matches!(b, ContentBlock::ToolCall { .. }))
            .collect()
    }

    /// Estimate prompt tokens using the harness' lightweight heuristic.
    pub fn estimate_tokens(&self) -> usize {
        let mut chars = 0usize;
        for block in &self.content {
            match block {
                ContentBlock::Text { text } | ContentBlock::Reasoning { text } => chars += text.len(),
                ContentBlock::ToolCall { name, arguments, .. } => chars += name.len() + arguments.len(),
                _ => chars += 16,
            }
        }
        chars / 4 + 4
    }
}

/// Extract the concatenated text of a list of blocks.
pub fn extract_text(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            out.push_str(text);
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct MessageSource {
    pub kind: String,
    pub raw: Value,
}
