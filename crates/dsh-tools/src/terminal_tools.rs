//! Persistent terminal tools over the PTY terminal manager.

use async_trait::async_trait;
use dsh_core::util::resolve_path;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::ToolRuntime;
use crate::registry::object_schema;

fn runtime(ctx: &ToolContext) -> Result<&ToolRuntime> {
    ctx.runtime::<ToolRuntime>()
        .ok_or_else(|| HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "terminal runtime is not mounted"))
}

pub struct TerminalOpenTool;

#[async_trait]
impl Tool for TerminalOpenTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "terminal_open".into(),
            description: "Create a persistent, owner-isolated terminal session from a registered backend type. Use this for shell or REPL state that must survive across tool calls.".into(),
            parameters: object_schema(
                json!({
                    "type": {"type": "string", "description": "Registered terminal backend type, usually \"shell\"."},
                    "name": {"type": "string", "description": "Optional owner-local display name such as \"main\" or \"gdb\"."},
                    "cwd": {"type": "string", "description": "Initial working directory, relative to the Session current directory when not absolute."}
                }),
                &["type"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let kind = args.get("type").and_then(Value::as_str).unwrap_or("");
        if kind.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: type must be a non-empty string"));
        }
        let name = args.get("name").and_then(Value::as_str).map(str::to_string);
        let cwd = match args.get("cwd").and_then(Value::as_str) {
            Some(p) if !p.is_empty() => resolve_path(&ctx.cwd_path(), p),
            _ => ctx.cwd_path(),
        };
        if !cwd.is_dir() {
            return Err(HarnessError::invalid_args(format!(
                "invalid arguments: cwd \"{}\" is not a directory",
                cwd.display()
            )));
        }
        let rt = runtime(ctx)?;
        let env = vec![
            ("DSH_SESSION_ID".into(), ctx.session_id.clone()),
            ("DSH_WORKSPACE_ROOT".into(), ctx.workspace_root.to_string_lossy().to_string()),
        ];
        let session = rt.terminals.open(&ctx.session_id, kind, name, &cwd, env)?;
        let info = session.info();
        Ok(ToolOutput::ok(format!(
            "Opened terminal session {} ({}). Use terminal_send/terminal_read/terminal_close.",
            info.id, info.kind
        ))
        .with_meta(json!({"sessionId": info.id, "terminal": info})))
    }
}

pub struct TerminalSendTool;

#[async_trait]
impl Tool for TerminalSendTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "terminal_send".into(),
            description: "Send text to a persistent terminal. By default Enter is submitted and the call waits for a prompt, stdin wait, output silence, timeout, or session exit. Background mode returns a job id for job_output/job_kill.".into(),
            parameters: object_schema(
                json!({
                    "sessionId": {"type": "string", "description": "Terminal session id returned by terminal_open or terminal_list."},
                    "text": {"type": "string", "description": "UTF-8 text to write to the terminal."},
                    "submit": {"type": "boolean", "description": "Submit Enter after text (default true). Set false for control characters or incomplete REPL input."},
                    "run_in_background": {"type": "boolean", "description": "Return a job id immediately; collect with job_output or stop with job_kill."}
                }),
                &["sessionId", "text"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let sid = args.get("sessionId").and_then(Value::as_str).unwrap_or("");
        if sid.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: sessionId must be a non-empty string"));
        }
        let text = args.get("text").and_then(Value::as_str).ok_or_else(|| {
            HarnessError::invalid_args("invalid arguments: text must be a string")
        })?;
        let submit = args.get("submit").and_then(Value::as_bool).unwrap_or(true);
        let rt = runtime(ctx)?;
        let session = rt.terminals.get(sid)?;
        if session.owner_session != ctx.session_id {
            return Err(HarnessError::new(
                "TERMINAL_NOT_FOUND",
                format!("unknown terminal session \"{sid}\""),
            ));
        }
        let before = session.output_text().len();
        session.write_input(text, submit)?;
        // Wait briefly for output to settle.
        let mut waited = 0u64;
        let mut last_len = before;
        while waited < 1500 {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            waited += 30;
            let now_len = session.output_text().len();
            if now_len > last_len {
                last_len = now_len;
                waited = waited.min(900);
            } else if waited >= 120 && last_len > before {
                break;
            }
        }
        let output = session.output_text();
        let delta = if output.len() >= before {
            output[before..].to_string()
        } else {
            output
        };
        Ok(ToolOutput::ok(delta).with_meta(json!({"sessionId": sid})))
    }
}

pub struct TerminalReadTool;

#[async_trait]
impl Tool for TerminalReadTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "terminal_read".into(),
            description: "Read a bounded page of retained output from a persistent terminal without sending input.".into(),
            parameters: object_schema(
                json!({
                    "sessionId": {"type": "string", "description": "Terminal session id."},
                    "offset": {"type": "number", "description": "Newest-relative line offset (default 0)."},
                    "count": {"type": "number", "description": "Requested line count (default 500; backend caps apply)."}
                }),
                &["sessionId"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let sid = args.get("sessionId").and_then(Value::as_str).unwrap_or("");
        let rt = runtime(ctx)?;
        let session = rt.terminals.get(sid)?;
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let count = args.get("count").and_then(Value::as_u64).unwrap_or(500).min(2000) as usize;
        let text = session.read_lines(offset, count);
        Ok(ToolOutput::ok(text).with_meta(json!({"sessionId": sid})))
    }
}

pub struct TerminalListTool;

#[async_trait]
impl Tool for TerminalListTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "terminal_list".into(),
            description: "List persistent terminal sessions owned by the current agent.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = runtime(ctx)?;
        let list = rt.terminals.list_for(&ctx.session_id);
        let text = serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into());
        Ok(ToolOutput::ok(text).with_meta(json!({"terminals": list})))
    }
}

pub struct TerminalCloseTool;

#[async_trait]
impl Tool for TerminalCloseTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "terminal_close".into(),
            description: "Close one persistent terminal and wait until its captured owned process tree is gone.".into(),
            parameters: object_schema(
                json!({
                    "sessionId": {"type": "string", "description": "Terminal session id."}
                }),
                &["sessionId"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let sid = args.get("sessionId").and_then(Value::as_str).unwrap_or("");
        let rt = runtime(ctx)?;
        let session = rt.terminals.get(sid)?;
        if session.owner_session != ctx.session_id {
            return Err(HarnessError::new("TERMINAL_NOT_FOUND", format!("unknown terminal session \"{sid}\"")));
        }
        rt.terminals.close(sid)?;
        Ok(ToolOutput::ok(format!("Closed terminal session {sid}.")))
    }
}

pub struct TerminalSignalTool;

#[async_trait]
impl Tool for TerminalSignalTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "terminal_signal".into(),
            description: "Send an allowed signal to the current foreground process group of a persistent terminal.".into(),
            parameters: object_schema(
                json!({
                    "sessionId": {"type": "string", "description": "Terminal session id."},
                    "signal": {
                        "type": "string",
                        "description": "Signal to deliver. Shell-targeted SIGKILL is rejected; use terminal_close.",
                        "enum": ["SIGINT", "SIGTERM", "SIGKILL", "SIGTSTP", "SIGHUP"]
                    }
                }),
                &["sessionId", "signal"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let sid = args.get("sessionId").and_then(Value::as_str).unwrap_or("");
        let signal = args.get("signal").and_then(Value::as_str).unwrap_or("");
        let rt = runtime(ctx)?;
        let session = rt.terminals.get(sid)?;
        if session.owner_session != ctx.session_id {
            return Err(HarnessError::new("TERMINAL_NOT_FOUND", format!("unknown terminal session \"{sid}\"")));
        }
        session.signal(signal)?;
        Ok(ToolOutput::ok(format!("Sent {signal} to terminal session {sid}.")))
    }
}
