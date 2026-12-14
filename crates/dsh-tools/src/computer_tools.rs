//! `cua_*` model-facing computer-use tools over `dsh-computer-use`.

use async_trait::async_trait;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::ToolRuntime;
use crate::registry::object_schema;

fn rt<'a>(ctx: &'a ToolContext) -> Result<&'a ToolRuntime> {
    ctx.runtime::<ToolRuntime>()
        .ok_or_else(|| HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "computer runtime is not mounted"))
}

pub struct CuaScreenshotTool;

#[async_trait]
impl Tool for CuaScreenshotTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cua_screenshot".into(),
            description: "Capture a screenshot of the current desktop and return its saved path.".into(),
            parameters: object_schema(
                json!({
                    "path": {"type": "string", "description": "Optional output path for the PNG image."}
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
        let rt = rt(ctx)?;
        let path = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => dsh_core::util::resolve_path(&ctx.cwd_path(), p),
            _ => dsh_config::dsh_home()
                .join("screenshots")
                .join(format!("cua-{}.png", dsh_core::random_id("shot"))),
        };
        let out = rt.computer.screenshot(&path).await?;
        Ok(ToolOutput::ok(format!("Screenshot saved to {}", out.display()))
            .with_meta(json!({"path": out.to_string_lossy().to_string()})))
    }
}

pub struct CuaClickTool;

#[async_trait]
impl Tool for CuaClickTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cua_click".into(),
            description: "Move the mouse to optional (x, y) and click a mouse button.".into(),
            parameters: object_schema(
                json!({
                    "x": {"type": "number"}, "y": {"type": "number"},
                    "button": {"type": "number", "description": "1=left, 2=middle, 3=right (default 1)"},
                    "clicks": {"type": "number", "description": "Number of clicks (default 1)"}
                }),
                &[],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = rt(ctx)?;
        let x = args.get("x").and_then(Value::as_i64);
        let y = args.get("y").and_then(Value::as_i64);
        if x.is_some() != y.is_some() {
            return Err(HarnessError::invalid_args("x and y must be provided together"));
        }
        let button = args.get("button").and_then(Value::as_u64).unwrap_or(1) as u8;
        let clicks = args.get("clicks").and_then(Value::as_u64).unwrap_or(1) as u8;
        rt.computer.click(x, y, button, clicks).await?;
        Ok(ToolOutput::ok("Clicked."))
    }
}

pub struct CuaMoveTool;

#[async_trait]
impl Tool for CuaMoveTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cua_move".into(),
            description: "Move the mouse pointer to screen coordinates (x, y).".into(),
            parameters: object_schema(
                json!({"x": {"type": "number"}, "y": {"type": "number"}}),
                &["x", "y"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = rt(ctx)?;
        let x = args.get("x").and_then(Value::as_i64).ok_or_else(|| HarnessError::invalid_args("x is required"))?;
        let y = args.get("y").and_then(Value::as_i64).ok_or_else(|| HarnessError::invalid_args("y is required"))?;
        rt.computer.move_mouse(x, y).await?;
        Ok(ToolOutput::ok(format!("Moved mouse to ({x}, {y}).")))
    }
}

pub struct CuaTypeTool;

#[async_trait]
impl Tool for CuaTypeTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cua_type".into(),
            description: "Type text into the focused window using X11 key events.".into(),
            parameters: object_schema(
                json!({"text": {"type": "string"}}),
                &["text"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = rt(ctx)?;
        let text = args.get("text").and_then(Value::as_str).ok_or_else(|| HarnessError::invalid_args("text is required"))?;
        rt.computer.type_text(text).await?;
        Ok(ToolOutput::ok(format!("Typed {} characters.", text.chars().count())))
    }
}

pub struct CuaKeyTool;

#[async_trait]
impl Tool for CuaKeyTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cua_key".into(),
            description: "Send a key or key combination (xdotool syntax, e.g. ctrl+l, Return, alt+Tab).".into(),
            parameters: object_schema(
                json!({"combo": {"type": "string"}}),
                &["combo"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = rt(ctx)?;
        let combo = args.get("combo").and_then(Value::as_str).unwrap_or("");
        rt.computer.key(combo).await?;
        Ok(ToolOutput::ok(format!("Sent key {combo}.")))
    }
}

pub struct CuaScrollTool;

#[async_trait]
impl Tool for CuaScrollTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cua_scroll".into(),
            description: "Scroll the mouse wheel up, down, left, or right.".into(),
            parameters: object_schema(
                json!({
                    "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                    "amount": {"type": "number", "description": "Number of scroll steps (default 3)"}
                }),
                &["direction"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = rt(ctx)?;
        let direction = args.get("direction").and_then(Value::as_str).unwrap_or("down");
        let amount = args.get("amount").and_then(Value::as_u64).unwrap_or(3) as u32;
        rt.computer.scroll(direction, amount).await?;
        Ok(ToolOutput::ok(format!("Scrolled {direction} by {amount}.")))
    }
}

pub struct CuaWindowsTool;

#[async_trait]
impl Tool for CuaWindowsTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cua_windows".into(),
            description: "List visible desktop windows with ids, titles, and geometry. Optionally activate a window by id.".into(),
            parameters: object_schema(
                json!({"activate": {"type": "string", "description": "Optional window id to activate after listing."}}),
                &[],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = rt(ctx)?;
        let windows = rt.computer.windows().await?;
        if let Some(id) = args.get("activate").and_then(Value::as_str) {
            rt.computer.activate_window(id).await?;
        }
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&windows).unwrap_or_else(|_| "[]".into()))
            .with_meta(json!({"windows": windows})))
    }
}
