//! `workflow` and `run_code` tools backed by the Boa JavaScript engine crate
//! (`dsh-js`), exposing the documented orchestration hooks (`agent`, `pipeline`,
//! `parallel`, `phase`, `log`, `args`) and PTC tool bridge (`tools.<name>()`,
//! `inspect()`).

use std::sync::Arc;

use async_trait::async_trait;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolInvoker, ToolOutput, ToolSchema};
use dsh_js::{JsHooks, JsHook, run_code, run_workflow};
use serde_json::{Value, json};

use crate::registry::object_schema;

fn validate_supported_schema(schema: &Value) -> Result<()> {
    let obj = schema
        .as_object()
        .ok_or_else(|| HarnessError::new("WORKFLOW_ERROR", "opts.schema must be an object"))?;
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(HarnessError::new(
            "WORKFLOW_ERROR",
            "opts.schema must be an object-rooted JSON Schema",
        ));
    }
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "type" | "properties" | "required" | "additionalProperties" | "items" | "enum" | "const" | "oneOf"
        ) {
            return Err(HarnessError::new(
                "WORKFLOW_ERROR",
                format!("unsupported schema keyword \"{key}\""),
            ));
        }
    }
    Ok(())
}

fn validate_schema(value: &Value, schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else { return false };
    if let Some(c) = obj.get("const") {
        return value == c;
    }
    if let Some(e) = obj.get("enum").and_then(Value::as_array) {
        return e.iter().any(|x| x == value);
    }
    if let Some(one) = obj.get("oneOf").and_then(Value::as_array) {
        let count = one.iter().filter(|s| validate_schema(value, s)).count();
        return count == 1;
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("object") => {
            let Some(map) = value.as_object() else { return false };
            if let Some(required) = obj.get("required").and_then(Value::as_array) {
                for r in required {
                    if let Some(k) = r.as_str() {
                        if !map.contains_key(k) {
                            return false;
                        }
                    }
                }
            }
            if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                for (k, v) in map {
                    if let Some(schema) = props.get(k) {
                        if !validate_schema(v, schema) {
                            return false;
                        }
                    } else if obj.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
                        return false;
                    }
                }
            }
            true
        }
        Some("array") => {
            let Some(arr) = value.as_array() else { return false };
            match obj.get("items") {
                Some(s) => arr.iter().all(|v| validate_schema(v, s)),
                None => true,
            }
        }
        Some("string") => value.is_string(),
        Some("number") => value.is_number(),
        Some("integer") => value.as_i64().is_some(),
        Some("boolean") => value.is_boolean(),
        Some("null") => value.is_null(),
        _ => true,
    }
}

fn tool_hook(ctx: &ToolContext, handle: tokio::runtime::Handle) -> Option<JsHook> {
    let invoker = ctx.invoker.clone()?;
    let ctx = ctx.clone();
    Some(Arc::new(move |name: String, args: Value| {
        let invoker = invoker.clone();
        let ctx = ctx.clone();
        let call_id = format!("ptc-{}", dsh_core::random_id("call"));
        let out = handle.block_on(async { invoker.invoke(&name, args, &ctx, &call_id).await })?;
        if out.is_error == Some(true) {
            let code = out
                .error
                .as_ref()
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("TOOL_ERROR");
            return Err(HarnessError::new(code, out.content));
        }
        Ok(serde_json::from_str::<Value>(out.content.trim())
            .unwrap_or(Value::String(out.content)))
    }))
}

fn agent_hook(ctx: &ToolContext, handle: tokio::runtime::Handle) -> Option<JsHook> {
    let control = ctx.subagents.clone()?;
    let ctx = ctx.clone();
    Some(Arc::new(move |prompt: String, opts: Value| {
        let control = control.clone();
        let ctx = ctx.clone();
        let opts_obj = opts.as_object().cloned().unwrap_or_default();
        let label = opts_obj
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("workflow agent")
            .to_string();
        let model = opts_obj.get("model").and_then(Value::as_str).map(str::to_string);
        let phase = opts_obj.get("phase").and_then(Value::as_str).map(str::to_string);
        if let Some(provider) = opts_obj.get("provider").and_then(Value::as_str) {
            if provider.trim().is_empty() {
                return Err(HarnessError::new("WORKFLOW_ERROR", "opts.provider must be non-empty"));
            }
        }
        if let Some(m) = &model {
            if m.trim().is_empty() {
                return Err(HarnessError::new("WORKFLOW_ERROR", "opts.model must be non-empty"));
            }
        }
        let schema = opts_obj.get("schema").cloned();
        if let Some(s) = &schema {
            validate_supported_schema(s)?;
        }
        let outcome = handle.block_on(async {
            control
                .spawn_sync(&ctx, &label, &prompt, model.as_deref(), phase.as_deref())
                .await
        });
        match outcome {
            Err(_) => Ok(Value::Null),
            Ok(text) => {
                if let Some(s) = schema {
                    match serde_json::from_str::<Value>(text.trim()) {
                        Ok(v) if validate_schema(&v, &s) => Ok(v),
                        _ => Ok(Value::Null),
                    }
                } else {
                    Ok(Value::String(text))
                }
            }
        }
    }))
}

fn build_hooks(ctx: &ToolContext) -> JsHooks {
    let handle = tokio::runtime::Handle::current();
    let tool_names = ctx
        .invoker
        .as_ref()
        .map(|invoker| invoker.names())
        .unwrap_or_default();
    JsHooks {
        tool_names,
        call_tool: tool_hook(ctx, handle.clone()),
        call_agent: agent_hook(ctx, handle),
    }
}

async fn run_js_blocking<F>(f: F) -> Result<dsh_js::JsRunResult>
where
    F: FnOnce() -> Result<dsh_js::JsRunResult> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| HarnessError::new("JS_WORKER_FAILED", e.to_string()))?
}

pub struct WorkflowTool;

#[async_trait]
impl Tool for WorkflowTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "workflow".into(),
            description: "Run a JavaScript workflow script that orchestrates subagents at scale. Use this for work that fans out across many independent pieces — an audit over many files, a migration, multi-angle research, adversarial verification of findings — where you write the orchestration as a script instead of delegating turn by turn.\n\nScript-body hooks:\n- `agent(prompt, opts?): Promise<any>` — run one subagent to completion. Without `opts.schema` it resolves to the child's final text; with `opts.schema` (an object-rooted JSON Schema) it resolves to the validated object. Resolves `null` when the child fails. Other opts: `label`, `phase`, `provider`, `model`.\n- `pipeline(items, ...stages): Promise<any[]>` — run each item through the stages independently. Each stage receives `(prev, item, index)`. A stage throw drops that ITEM to `null`.\n- `parallel(thunks): Promise<any[]>` — run zero-argument functions concurrently; a throwing thunk resolves to `null`.\n- `phase(title)`, `log(message)`, `args`.\n\nEnd with `return <value>`; the JSON-serializable value is this tool's result.".into(),
            parameters: object_schema(
                json!({
                    "script": {"type": "string", "description": "The plain JavaScript body, not TypeScript and without an `export const meta` statement; top-level await is allowed. End with `return <value>`; the JSON-serializable value is this tool's result."},
                    "meta": {
                        "type": "object",
                        "description": "The workflow identity as plain JSON, not code.",
                        "additionalProperties": true,
                        "properties": {
                            "name": {"type": "string", "description": "Short kebab-case workflow name."},
                            "description": {"type": "string", "description": "One-line description of what the workflow does."},
                            "whenToUse": {"type": "string"},
                            "phases": {"type": "array", "items": {"type": "object"}}
                        },
                        "required": ["name", "description"]
                    },
                    "args": {"type": "object", "description": "Optional JSON input exposed to the script as the `args` global.", "additionalProperties": true},
                    "run_in_background": {"type": "boolean", "description": "Run as a background job."}
                }),
                &["script", "meta"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let script = args.get("script").and_then(Value::as_str).unwrap_or("").to_string();
        if script.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: script must be a non-empty string"));
        }
        let meta = args.get("meta").cloned().unwrap_or(Value::Null);
        let meta_name = meta.get("name").and_then(Value::as_str).unwrap_or("");
        let meta_desc = meta.get("description").and_then(Value::as_str).unwrap_or("");
        if meta_name.is_empty() || meta_desc.is_empty() {
            return Err(HarnessError::invalid_args(
                "invalid arguments: meta.name and meta.description are required",
            ));
        }
        if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            return Err(HarnessError::new(
                "WORKFLOW_BACKGROUND_UNSUPPORTED",
                "run_in_background is not supported by the Rust workflow engine",
            ));
        }
        let input_args = args.get("args").cloned().unwrap_or_else(|| json!({}));
        if !input_args.is_object() {
            return Err(HarnessError::invalid_args("invalid arguments: args must be an object"));
        }
        let hooks = build_hooks(ctx);
        let out = run_js_blocking(move || run_workflow(&script, input_args, hooks)).await?;
        let text = serde_json::to_string_pretty(&out.result).unwrap_or_else(|_| out.result.to_string());
        Ok(ToolOutput::ok(text).with_meta(json!({
            "result": out.result,
            "logs": out.logs,
            "phases": out.phases,
            "meta": meta,
        })))
    }
}

pub struct RunCodeTool;

#[async_trait]
impl Tool for RunCodeTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "run_code".into(),
            description: "Execute a TypeScript/JavaScript program against the available tools. Takes two required arguments: `code`, the program to execute, and `description`, a short summary of what the program does. Call tools as `await tools.name(args)` per the declared tools. Show selected values with inspect(...values). The program contains TypeScript REPL statements; only erasable syntax is accepted. Top-level declarations and await are supported. Do not use console; use inspect(...values) to display output.".into(),
            parameters: object_schema(
                json!({
                    "code": {"type": "string", "description": "The program to execute. Call tools as await tools.<name>(args); show values with inspect(...)."},
                    "description": {"type": "string", "description": "A short summary of what the program does."}
                }),
                &["code", "description"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let code = args.get("code").and_then(Value::as_str).unwrap_or("").to_string();
        let description = args.get("description").and_then(Value::as_str).unwrap_or("").to_string();
        if code.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: code must be a non-empty string"));
        }
        if description.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: description must be a non-empty string"));
        }
        let hooks = build_hooks(ctx);
        let out = run_js_blocking(move || run_code(&code, hooks)).await?;
        let mut parts: Vec<String> = Vec::new();
        for v in &out.inspects {
            match v {
                Value::String(s) => parts.push(s.clone()),
                other => parts.push(serde_json::to_string_pretty(other).unwrap_or_default()),
            }
        }
        if parts.is_empty() && !out.result.is_null() {
            parts.push(serde_json::to_string_pretty(&out.result).unwrap_or_default());
        }
        if parts.is_empty() {
            parts.push("(no output)".into());
        }
        let text = parts.join("\n");
        Ok(ToolOutput::ok(text).with_meta(json!({
            "description": description,
            "output": out.inspects,
            "result": out.result,
            "logs": out.logs,
        })))
    }
}

// Keep ToolContext trait import referenced for documentation links.
#[allow(dead_code)]
fn _invoker_hint(_: &dyn ToolInvoker) {}
