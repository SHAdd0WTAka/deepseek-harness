//! Core harness vocabulary shared by every Rust crate: messages, streaming
//! chunks, session events, tool schemas, errors, cancellation, and the plugin
//! event bus.
//!
//! The types mirror the wire contract of the original DeepSeek Harness
//! (`@deepseek-ai/dsh-*`) so native sessions, headless JSON streams, the SDK
//! JSON-RPC protocol, and the web API stay mutually compatible.

pub mod cancel;
pub mod error;
pub mod events;
pub mod message;
pub mod session_event;
pub mod stream;
pub mod tool;
pub mod util;

pub use cancel::CancelToken;
pub use error::{HarnessError, Result};
pub use events::EventBus;
pub use message::{ContentBlock, Message, MessageSource};
pub use session_event::{
    SessionEvent, SessionEventInput, SessionHeader, SurfaceOp, KNOWN_SESSION_EVENT_TYPES,
    SESSION_FORMAT_VERSION,
};
pub use stream::{FinishReason, LlmFailure, StreamChunk, TokenUsage};
pub use tool::{SessionBridge, SubagentControl, Tool, ToolContext, ToolInvoker, ToolOutput, ToolSchema};
pub use util::{now_ms, random_id};
