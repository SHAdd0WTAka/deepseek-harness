//! Agent runtime: concrete loop, inbox/turn/step lifecycle, prompt assembly,
//! streaming with retries, tool execution, compaction, goals, commands, and
//! subagent orchestration.

pub mod agent;
pub mod runtime;
pub mod session_handle;

pub use agent::{Agent, CommandResult, RunOutcome};
pub use runtime::{AgentInitOptions, CreateAgentOptions, HarnessRuntime};
pub use session_handle::SessionHandle;
