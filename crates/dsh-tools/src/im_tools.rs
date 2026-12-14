//! Model-facing IM connector tools (`im_send`, `im_history`, `im_read`,
//! `im_members`, `im_reply`, `im_send_file`, `im_read_file`, `im_read_image`).

use async_trait::async_trait;
use dsh_core::util::resolve_path;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::ToolRuntime;
use crate::registry::object_schema;

fn rt(ctx: &ToolContext) -> Result<&ToolRuntime> {
    ctx.runtime::<ToolRuntime>()
        .ok_or_else(|| HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "IM runtime is not mounted"))
}

fn connector_arg(args: &Value) -> Option<&str> {
    args.get("connector").and_then(Value::as_str)
}
fn chat_arg(args: &Value) -> Option<&str> {
    args.get("chat").and_then(Value::as_str)
}

pub struct ImSendTool;

#[async_trait]
impl Tool for ImSendTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_send".into(),
            description: "Send a markdown/text message to an IM chat through a configured connector.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string", "description": "Configured connector id; omitted uses the first configured connector."},
                    "chat": {"type": "string", "description": "Chat key or id; omitted uses the home chat."},
                    "text": {"type": "string", "description": "Message text."}
                }),
                &["text"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let text = args.get("text").and_then(Value::as_str).unwrap_or("");
        if text.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: text is required"));
        }
        let msg = rt(ctx)?.im.send(connector_arg(&args), chat_arg(&args), text, None).await?;
        let out = serde_json::to_value(&msg).unwrap_or(Value::Null);
        Ok(ToolOutput::ok(format!("Sent message {} to {}/{}.", msg.id, msg.connector, msg.chat))
            .with_meta(out))
    }
}

pub struct ImReplyTool;

#[async_trait]
impl Tool for ImReplyTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_reply".into(),
            description: "Reply to an existing IM message by id or sequence number.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string"},
                    "chat": {"type": "string"},
                    "message": {"type": "string", "description": "Message id or seq to reply to."},
                    "text": {"type": "string", "description": "Reply text."}
                }),
                &["message", "text"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let service = &rt(ctx)?.im;
        let target = args.get("message").and_then(Value::as_str).unwrap_or("");
        let text = args.get("text").and_then(Value::as_str).unwrap_or("");
        if target.is_empty() || text.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: message and text are required"));
        }
        let original = service.find(connector_arg(&args), chat_arg(&args), target)?;
        let msg = service
            .send(Some(&original.connector), Some(&original.chat), text, Some(&original.id))
            .await?;
        let out = serde_json::to_value(&msg).unwrap_or(Value::Null);
        Ok(ToolOutput::ok(format!("Replied with message {} to message {}.", msg.id, original.id))
            .with_meta(out))
    }
}

pub struct ImHistoryTool;

#[async_trait]
impl Tool for ImHistoryTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_history".into(),
            description: "Read a bounded page of one IM chat. Page older messages with before or newer ones with after, both cursors being seq numbers.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string"},
                    "chat": {"type": "string"},
                    "before": {"type": "integer"},
                    "after": {"type": "integer"},
                    "limit": {"type": "integer"}
                }),
                &[],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let service = &rt(ctx)?.im;
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
        let msgs = service.history(
            connector_arg(&args),
            chat_arg(&args),
            args.get("before").and_then(Value::as_u64),
            args.get("after").and_then(Value::as_u64),
            limit,
        )?;
        let out = json!({"messages": msgs});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}

pub struct ImReadTool;

#[async_trait]
impl Tool for ImReadTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_read".into(),
            description: "Read one message of an IM chat: sender, time, text, quote and media labels.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string"},
                    "chat": {"type": "string"},
                    "message": {"type": "string"}
                }),
                &["message"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let message = args.get("message").and_then(Value::as_str).unwrap_or("");
        if message.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: message is required"));
        }
        let msg = rt(ctx)?.im.find(connector_arg(&args), chat_arg(&args), message)?;
        let out = serde_json::to_value(&msg).unwrap_or(Value::Null);
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}

pub struct ImMembersTool;

#[async_trait]
impl Tool for ImMembersTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_members".into(),
            description: "List the people who have posted in an IM chat, optionally filtered by a name query.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string"},
                    "chat": {"type": "string"},
                    "query": {"type": "string"}
                }),
                &[],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let members = rt(ctx)?.im.members(
            connector_arg(&args),
            chat_arg(&args),
            args.get("query").and_then(Value::as_str),
        )?;
        let out = json!({"members": members});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}

pub struct ImSendFileTool;

#[async_trait]
impl Tool for ImSendFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_send_file".into(),
            description: "Send a local file to an IM chat through a configured connector.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string"},
                    "chat": {"type": "string"},
                    "path": {"type": "string", "description": "Path of the file to send."},
                    "caption": {"type": "string"}
                }),
                &["path"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw = args.get("path").and_then(Value::as_str).unwrap_or("");
        if raw.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: path is required"));
        }
        let path = resolve_path(&ctx.cwd_path(), raw);
        let msg = rt(ctx)?
            .im
            .send_file(
                connector_arg(&args),
                chat_arg(&args),
                &path,
                args.get("caption").and_then(Value::as_str),
            )
            .await?;
        let out = serde_json::to_value(&msg).unwrap_or(Value::Null);
        Ok(ToolOutput::ok(format!("Sent file {} as message {}.", path.display(), msg.id)).with_meta(out))
    }
}

pub struct ImReadFileTool;

#[async_trait]
impl Tool for ImReadFileTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_read_file".into(),
            description: "Resolve the stored file of one IM media message and copy it into the workspace if requested.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string"},
                    "chat": {"type": "string"},
                    "id": {"type": "string", "description": "Message id or seq."},
                    "path": {"type": "string", "description": "Optional destination path in the workspace."}
                }),
                &["id"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: id is required"));
        }
        let msg = rt(ctx)?.im.find(connector_arg(&args), chat_arg(&args), id)?;
        let Some(stored) = msg.path else {
            return Err(HarnessError::new("IM_NO_MEDIA", "message has no stored file"));
        };
        let dest = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd_path(), p),
            _ => ctx.cwd_path().join(
                msg.file_name
                    .clone()
                    .unwrap_or_else(|| "im-file.bin".into()),
            ),
        };
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&stored, &dest)?;
        let out = json!({"path": dest.to_string_lossy().to_string(), "fileName": msg.file_name, "bytes": std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)});
        Ok(ToolOutput::ok(format!("Saved file to {}", dest.display())).with_meta(out))
    }
}

pub struct ImReadImageTool;

#[async_trait]
impl Tool for ImReadImageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "im_read_image".into(),
            description: "Inspect the image of one IM media message: saves a local copy and returns its path and metadata.".into(),
            parameters: object_schema(
                json!({
                    "connector": {"type": "string"},
                    "chat": {"type": "string"},
                    "id": {"type": "string", "description": "Message id or seq."}
                }),
                &["id"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: id is required"));
        }
        let msg = rt(ctx)?.im.find(connector_arg(&args), chat_arg(&args), id)?;
        let Some(stored) = msg.path else {
            return Err(HarnessError::new("IM_NO_MEDIA", "message has no stored image"));
        };
        let dims = std::fs::read(&stored).ok().and_then(|b| {
            if b.len() >= 24 && &b[..8] == b"\x89PNG\r\n\x1a\n" {
                Some((
                    u32::from_be_bytes(b[16..20].try_into().ok()?),
                    u32::from_be_bytes(b[20..24].try_into().ok()?),
                ))
            } else {
                None
            }
        });
        let out = json!({
            "path": stored,
            "fileName": msg.file_name,
            "mediaType": msg.media_type,
            "width": dims.map(|d| d.0),
            "height": dims.map(|d| d.1),
        });
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}
