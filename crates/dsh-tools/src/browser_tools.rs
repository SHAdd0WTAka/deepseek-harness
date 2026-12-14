//! Model-facing browser-use tools backed by the Rust CDP provider
//! (`dsh-browser`). Includes `browser_*` primitives and `stagehand_*`
//! compatibility aliases.

use std::sync::Arc;

use async_trait::async_trait;
use dsh_browser::BrowserSession;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::ToolRuntime;
use crate::registry::object_schema;

async fn session(ctx: &ToolContext) -> Result<Arc<BrowserSession>> {
    let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
        HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "browser runtime is not mounted")
    })?;
    let mut guard = rt.browser.lock().await;
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }
    let session = BrowserSession::launch(dsh_browser::BrowserOptions::default()).await?;
    *guard = Some(session.clone());
    Ok(session)
}

fn reset_browser(ctx: &ToolContext) -> Option<Arc<tokio::sync::Mutex<Option<Arc<BrowserSession>>>>> {
    ctx.runtime::<ToolRuntime>().map(|rt| rt.browser.clone())
}

pub struct BrowserNavigateTool;

#[async_trait]
impl Tool for BrowserNavigateTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "browser_navigate".into(),
            description: "Navigate the managed browser tab to an HTTP(S) URL and return its title and ready state.".into(),
            parameters: object_schema(
                json!({"url": {"type": "string", "description": "The URL to open."}}),
                &["url"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let url = args.get("url").and_then(Value::as_str).unwrap_or("");
        if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("file://") || url == "about:blank") {
            return Err(HarnessError::invalid_args("invalid arguments: url must be an http(s) or file URL"));
        }
        let s = session(ctx).await?;
        let result = s.navigate(url).await?;
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
    }
}

pub struct BrowserEvaluateTool;

#[async_trait]
impl Tool for BrowserEvaluateTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "browser_evaluate".into(),
            description: "Evaluate a JavaScript expression in the active browser tab and return its JSON value.".into(),
            parameters: object_schema(
                json!({"expression": {"type": "string", "description": "JavaScript expression or async program."}}),
                &["expression"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let expression = args.get("expression").and_then(Value::as_str).unwrap_or("");
        if expression.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: expression must be non-empty"));
        }
        let s = session(ctx).await?;
        let value = s.evaluate(expression).await?;
        let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        Ok(ToolOutput::ok(text).with_meta(json!({"value": value})))
    }
}

pub struct BrowserScreenshotTool;

#[async_trait]
impl Tool for BrowserScreenshotTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "browser_screenshot".into(),
            description: "Capture a PNG screenshot of the active browser tab and save it to a path.".into(),
            parameters: object_schema(
                json!({
                    "path": {"type": "string", "description": "Optional output PNG path relative to the session cwd."},
                    "full_page": {"type": "boolean", "description": "Capture the full scrollable page instead of the viewport."}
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
        let s = session(ctx).await?;
        let path = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => dsh_core::util::resolve_path(&ctx.cwd_path(), p),
            _ => dsh_config::dsh_home()
                .join("screenshots")
                .join(format!("browser-{}.png", dsh_core::random_id("shot"))),
        };
        let full_page = args.get("full_page").and_then(Value::as_bool).unwrap_or(false);
        let saved = s.screenshot(&path, full_page).await?;
        Ok(ToolOutput::ok(format!("Screenshot saved to {}", saved.display()))
            .with_meta(json!({"path": saved.to_string_lossy().to_string()})))
    }
}

pub struct BrowserTabsTool;

#[async_trait]
impl Tool for BrowserTabsTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "browser_tabs".into(),
            description: "List, open, close, or switch browser tabs. Actions: list (default), new, close, switch.".into(),
            parameters: object_schema(
                json!({
                    "action": {"type": "string", "enum": ["list", "new", "close", "switch"]},
                    "url": {"type": "string", "description": "URL for action=new."},
                    "target_id": {"type": "string", "description": "Target id for action=close or switch."}
                }),
                &[],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let s = session(ctx).await?;
        let action = args.get("action").and_then(Value::as_str).unwrap_or("list");
        match action {
            "list" => {
                let tabs = s.list_tabs().await?;
                let simplified: Vec<Value> = tabs
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                            .map(|t| json!({
                                "id": t.get("id"), "title": t.get("title"), "url": t.get("url"),
                                "active": t.get("id").and_then(Value::as_str) == Some(s.target_id.as_str())
                            }))
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&simplified).unwrap_or_default())
                    .with_meta(json!({"tabs": simplified})))
            }
            "new" => {
                let url = args.get("url").and_then(Value::as_str).unwrap_or("about:blank");
                let tab = s.new_tab(url).await?;
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&tab).unwrap_or_default()).with_meta(tab))
            }
            "close" => {
                let id = args
                    .get("target_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HarnessError::invalid_args("invalid arguments: target_id is required for close"))?;
                s.close_tab(id).await?;
                Ok(ToolOutput::ok(format!("Closed tab {id}.")))
            }
            "switch" => {
                let id = args
                    .get("target_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HarnessError::invalid_args("invalid arguments: target_id is required for switch"))?;
                s.switch_target(id).await?;
                Ok(ToolOutput::ok(format!("Switched to tab {id}.")))
            }
            other => Err(HarnessError::invalid_args(format!("invalid arguments: unknown action \"{other}\""))),
        }
    }
}

// ---------------------------------------------------------------------------
// Stagehand-compatible aliases

pub struct StagehandNavigateTool;

#[async_trait]
impl Tool for StagehandNavigateTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "stagehand_navigate".into(),
            description: "Navigate the active browser page to a URL.".into(),
            parameters: object_schema(json!({"url": {"type": "string"}}), &["url"]),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        BrowserNavigateTool.execute(args, ctx).await
    }
}

pub struct StagehandScreenshotTool;

#[async_trait]
impl Tool for StagehandScreenshotTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "stagehand_screenshot".into(),
            description: "Capture a screenshot of the active browser page.".into(),
            parameters: object_schema(json!({"path": {"type": "string"}, "full_page": {"type": "boolean"}}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        BrowserScreenshotTool.execute(args, ctx).await
    }
}

pub struct StagehandObserveTool;

#[async_trait]
impl Tool for StagehandObserveTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "stagehand_observe".into(),
            description: "Observe the current page: title, URL, visible text, links, inputs, and buttons.".into(),
            parameters: object_schema(json!({"instruction": {"type": "string"}}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let s = session(ctx).await?;
        let js = r#"JSON.stringify({
          title: document.title,
          url: location.href,
          text: (document.body ? document.body.innerText : '').slice(0, 12000),
          links: Array.from(document.querySelectorAll('a')).slice(0, 150).map(a => ({text: (a.innerText || '').trim().slice(0, 120), href: a.href})),
          inputs: Array.from(document.querySelectorAll('input,textarea,select')).slice(0, 100).map((el, i) => ({index: i, tag: el.tagName.toLowerCase(), type: el.type || '', name: el.name || '', id: el.id || '', placeholder: el.placeholder || ''})),
          buttons: Array.from(document.querySelectorAll('button,[role=button]')).slice(0, 100).map((b, i) => ({index: i, text: (b.innerText || '').trim().slice(0, 120)}))
        })"#;
        let value = s.evaluate(js).await?;
        let parsed = value
            .as_str()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .unwrap_or(value);
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&parsed).unwrap_or_default()).with_meta(parsed))
    }
}

pub struct StagehandExtractTool;

#[async_trait]
impl Tool for StagehandExtractTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "stagehand_extract".into(),
            description: "Extract text content from the current page, optionally limited to a CSS selector.".into(),
            parameters: object_schema(
                json!({
                    "selector": {"type": "string", "description": "Optional CSS selector."},
                    "instruction": {"type": "string", "description": "Optional extraction guidance."}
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
        let s = session(ctx).await?;
        let selector = args.get("selector").and_then(Value::as_str).unwrap_or("body");
        let safe_selector = serde_json::to_string(selector).unwrap_or_else(|_| "\"body\"".into());
        let js = format!(
            "JSON.stringify({{title: document.title, url: location.href, text: Array.from(document.querySelectorAll({safe_selector})).map(e => e.innerText || '').join('\\n').slice(0, 20000)}})"
        );
        let value = s.evaluate(&js).await?;
        let parsed = value
            .as_str()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .unwrap_or(value);
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&parsed).unwrap_or_default()).with_meta(parsed))
    }
}

pub struct StagehandActTool;

#[async_trait]
impl Tool for StagehandActTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "stagehand_act".into(),
            description: "Perform an action in the page: click a selector, fill an input, or press a key. Arguments: {action: click|fill|press|goto, selector?, value?, url?}.".into(),
            parameters: object_schema(
                json!({
                    "action": {"type": "string", "enum": ["click", "fill", "press", "goto"]},
                    "selector": {"type": "string"},
                    "value": {"type": "string"},
                    "url": {"type": "string"}
                }),
                &["action"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let s = session(ctx).await?;
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        match action {
            "goto" => {
                let url = args.get("url").and_then(Value::as_str).unwrap_or("about:blank");
                let result = s.navigate(url).await?;
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
            }
            "click" => {
                let selector = args.get("selector").and_then(Value::as_str).unwrap_or("");
                let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
                let js = format!(
                    "(() => {{ const el = document.querySelector({sel}); if (!el) return JSON.stringify({{ok:false, error:'selector not found'}}); el.scrollIntoView({{block:'center'}}); el.click(); return JSON.stringify({{ok:true}}); }})()"
                );
                let v = s.evaluate(&js).await?;
                Ok(ToolOutput::ok(v.as_str().unwrap_or("{}").to_string()).with_meta(json!({"result": v})))
            }
            "fill" => {
                let selector = args.get("selector").and_then(Value::as_str).unwrap_or("");
                let value = args.get("value").and_then(Value::as_str).unwrap_or("");
                let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
                let val = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
                let js = format!(
                    "(() => {{ const el = document.querySelector({sel}); if (!el) return JSON.stringify({{ok:false, error:'selector not found'}}); el.focus(); el.value = {val}; el.dispatchEvent(new Event('input', {{bubbles:true}})); el.dispatchEvent(new Event('change', {{bubbles:true}})); return JSON.stringify({{ok:true}}); }})()"
                );
                let v = s.evaluate(&js).await?;
                Ok(ToolOutput::ok(v.as_str().unwrap_or("{}").to_string()).with_meta(json!({"result": v})))
            }
            "press" => {
                let selector = args.get("selector").and_then(Value::as_str).unwrap_or("body");
                let key = args.get("value").and_then(Value::as_str).unwrap_or("Enter");
                let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"body\"".into());
                let key = serde_json::to_string(key).unwrap_or_else(|_| "\"Enter\"".into());
                let js = format!(
                    "(() => {{ const el = document.querySelector({sel}) || document.body; el.dispatchEvent(new KeyboardEvent('keydown', {{key:{key}, bubbles:true}})); el.dispatchEvent(new KeyboardEvent('keyup', {{key:{key}, bubbles:true}})); return JSON.stringify({{ok:true}}); }})()"
                );
                let v = s.evaluate(&js).await?;
                Ok(ToolOutput::ok(v.as_str().unwrap_or("{}").to_string()).with_meta(json!({"result": v})))
            }
            _ => Err(HarnessError::invalid_args(
                "invalid arguments: action must be goto, click, fill, or press",
            )),
        }
    }
}

pub struct StagehandTabsTool;

#[async_trait]
impl Tool for StagehandTabsTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "stagehand_tabs".into(),
            description: "List or open browser tabs (same as browser_tabs).".into(),
            parameters: object_schema(
                json!({
                    "action": {"type": "string", "enum": ["list", "new", "close", "switch"]},
                    "url": {"type": "string"},
                    "target_id": {"type": "string"}
                }),
                &[],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let _ = reset_browser(ctx);
        BrowserTabsTool.execute(args, ctx).await
    }
}
