//! Subagent delegation and control tools: `subagent`, `list_agents`,
//! `send_message`, `wait_agent`, `interrupt_agent`.

use async_trait::async_trait;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::registry::object_schema;

pub struct SubagentTool;

#[async_trait]
impl Tool for SubagentTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "subagent".into(),
            description: "Delegate a self-contained task to a subagent (a separate agent that works in its own context) to offload focused, independent work — research, a scoped implementation, an analysis — so it does not consume this conversation's context. The subagent returns its result, not its intermediate steps. This tool starts an independently managed subagent and immediately returns its name. If you are still online when it finishes, the runtime automatically delivers its completion notice. The notice includes the final answer unless the child sent you a message just before finishing. Use `send_message` to steer it while running or continue its conversation after it finishes.".into(),
            parameters: object_schema(
                json!({
                    "description": {"type": "string", "description": "A short (3-5 word) description of the delegated task, for display. Use the language of the user's current request."},
                    "name": {"type": "string", "description": "Optional short name for the subagent, unique among the subagents you create: lower-case letters, digits, and hyphens, starting with a letter, at most 32 characters; lead is reserved for the root agent. Omitted names default to agent-1, agent-2, and so on."},
                    "prompt": {"type": "string", "description": "The complete, self-contained task for the subagent. It does not share this conversation's context, so include everything it needs."}
                }),
                &["description", "prompt"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let description = args
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: description must be a non-empty string"))?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: prompt must be a non-empty string"))?;
        let name = args.get("name").and_then(Value::as_str);
        if let Some(n) = name {
            validate_agent_name(n)?;
        }
        let control = ctx.subagents.as_ref().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "subagent runtime is not mounted")
        })?;
        let result = control.spawn(ctx, description, name, prompt).await?;
        let agent_name = result
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("subagent")
            .to_string();
        let text = format!(
            "Started subagent \"{agent_name}\". It runs independently; you will be notified when it finishes. Use list_agents, wait_agent, send_message, or interrupt_agent to manage it."
        );
        Ok(ToolOutput::ok(text).with_meta(result))
    }
}

pub fn validate_agent_name(name: &str) -> Result<()> {
    if name == "lead" {
        return Err(HarnessError::invalid_args(
            "invalid arguments: agent name \"lead\" is reserved for the root agent",
        ));
    }
    let valid = !name.is_empty()
        && name.len() <= 32
        && name.chars().next().map(|c| c.is_ascii_lowercase()).unwrap_or(false)
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !valid {
        return Err(HarnessError::invalid_args(
            "invalid arguments: name must be 1-32 lower-case letters, digits, or hyphens starting with a letter",
        ));
    }
    Ok(())
}

pub struct ListAgentsTool;

#[async_trait]
impl Tool for ListAgentsTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_agents".into(),
            description: "List your entire subagent tree: the root agent and all reachable continuable descendants, including yourself. Shared capacity reports running/limit; do not spawn more agents when capacity is limited. Rows carry names, descriptions, and status. A descendant's name is its path from the root, such as reviewer/checker. You can message any other agent in the subagent tree. running means it is working; inactive means no turn is executing; it does not indicate task completion, success, or failure. corrupt, unsupported, or unavailable means this row's own descendants could not be read; the row itself is still a member you can message. While you remain active, you will be notified when a direct child finishes; there is no need to keep checking its status. Use send_message to continue the conversation.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let control = ctx.subagents.as_ref().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "subagent runtime is not mounted")
        })?;
        let result = control.list_agents(ctx).await?;
        let text = serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string());
        Ok(ToolOutput::ok(text).with_meta(result))
    }
}

pub struct SendMessageTool;

#[async_trait]
impl Tool for SendMessageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "send_message".into(),
            description: "Send a message to an agent. A working agent receives it at its next step; an idle agent starts a new turn with it. Returns delivery confirmation.".into(),
            parameters: object_schema(
                json!({
                    "agent": {"type": "string", "description": "The name of another agent in your subagent tree, as shown by list_agents."},
                    "message": {"type": "string", "description": "The message to deliver to the agent."}
                }),
                &["agent", "message"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let agent = args
            .get("agent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: agent must be a non-empty string"))?;
        let message = args
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: message must be a non-empty string"))?;
        let control = ctx.subagents.as_ref().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "subagent runtime is not mounted")
        })?;
        let result = control.send_message(ctx, agent, message).await?;
        let text = result
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Delivered message to \"{agent}\"."));
        Ok(ToolOutput::ok(text).with_meta(result))
    }
}

pub struct WaitAgentTool;

#[async_trait]
impl Tool for WaitAgentTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "wait_agent".into(),
            description: "Wait for input at your next step, including agent messages, completion notifications, and user steering. Returns immediately if new input is pending. `timedOut: false` means new input is pending. Pending input is delivered to the model after code execution finishes.".into(),
            parameters: object_schema(
                json!({
                    "timeout_ms": {"type": "integer", "description": "Wait duration in milliseconds, from 10000 through 3600000. Defaults to 30000."}
                }),
                &[],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let timeout = args
            .get("timeout_ms")
            .and_then(Value::as_f64)
            .map(|n| n as u64)
            .unwrap_or(30_000);
        if args.get("timeout_ms").is_some() && !(10_000..=3_600_000).contains(&timeout) {
            return Err(HarnessError::invalid_args(
                "invalid arguments: timeout_ms must be between 10000 and 3600000",
            ));
        }
        let control = ctx.subagents.as_ref().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "subagent runtime is not mounted")
        })?;
        let result = control.wait_agent(ctx, timeout).await?;
        let timed_out = result.get("timedOut").and_then(Value::as_bool).unwrap_or(true);
        let text = if timed_out {
            "No new input arrived before the wait timed out."
        } else {
            "New input is pending and will be delivered after code execution finishes."
        };
        Ok(ToolOutput::ok(text).with_meta(result))
    }
}

pub struct InterruptAgentTool;

#[async_trait]
impl Tool for InterruptAgentTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "interrupt_agent".into(),
            description: "Ask a subagent to stop its current work. This call returns without waiting for it to stop. You can continue a local subagent's conversation later with send_message. External executions stop permanently and cannot receive follow-ups. Subagents it started will keep running.".into(),
            parameters: object_schema(
                json!({
                    "agent": {"type": "string", "description": "The name of an agent created under you: your direct child or a deeper descendant."}
                }),
                &["agent"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let agent = args
            .get("agent")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: agent must be a non-empty string"))?;
        let control = ctx.subagents.as_ref().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "subagent runtime is not mounted")
        })?;
        let result = control.interrupt_agent(ctx, agent).await?;
        let text = format!("Interrupt requested for \"{agent}\".");
        Ok(ToolOutput::ok(text).with_meta(result))
    }
}
