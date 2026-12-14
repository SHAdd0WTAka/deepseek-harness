//! Scoped tool registry and guarded execution pipeline: schema listing,
//! argument admission, cancellation, parallel-safe classification, and
//! pre/post execution hooks.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use dsh_core::{
    EventBus, HarnessError, Result, Tool, ToolContext, ToolInvoker, ToolOutput, ToolSchema,
};
use serde_json::{Map, Value, json};


#[derive(Clone)]
pub struct ToolRegistry {
    tools: Arc<RwLock<BTreeMap<String, Arc<dyn Tool>>>>,
    pub events: EventBus,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: Arc::new(RwLock::new(BTreeMap::new())),
            events: EventBus::new(),
        }
    }

    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.schema().name;
        self.tools.write().unwrap().insert(name, tool);
    }

    pub fn register_many(&self, tools: Vec<Arc<dyn Tool>>) {
        for t in tools {
            self.register(t);
        }
    }

    pub fn unregister(&self, name: &str) -> bool {
        self.tools.write().unwrap().remove(name).is_some()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.read().unwrap().get(name).cloned()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.read().unwrap().keys().cloned().collect()
    }

    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.tools
            .read()
            .unwrap()
            .values()
            .map(|t| t.schema())
            .collect()
    }

    pub fn tool_schemas_json(&self) -> Value {
        serde_json::to_value(self.schemas()).unwrap_or(Value::Null)
    }

    pub fn guidance_sections(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for tool in self.tools.read().unwrap().values() {
            if let Some(text) = tool.prompt_section() {
                let name = tool.schema().name;
                out.push((name, text));
            }
        }
        out
    }

    pub fn is_read_only(&self, name: &str) -> bool {
        self.get(name).map(|t| t.read_only()).unwrap_or(false)
    }

    /// Execute one tool call through admission, timeout/cancellation, and
    /// error normalization. Never panics on invalid model arguments.
    pub async fn execute(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
        call_id: &str,
    ) -> ToolOutput {
        let Some(tool) = self.get(name) else {
            let err = HarnessError::new("TOOL_NOT_FOUND", format!("unknown tool \"{name}\""));
            return ToolOutput::err(&err);
        };
        if ctx.cancel.is_cancelled() {
            return ToolOutput::err(&HarnessError::aborted());
        }
        let schema = tool.schema();
        let args = match normalize_args(args, &schema) {
            Ok(a) => a,
            Err(e) => return ToolOutput::err(&e),
        };
        self.events
            .emit(
                "tools/pre-execute",
                json!({"tool": name, "callId": call_id, "args": args}),
            )
            .await;
        let result = match tool.execute(args.clone(), ctx).await {
            Ok(out) => out,
            Err(e) => ToolOutput::err(&e),
        };
        if ctx.cancel.is_cancelled() && result.is_error != Some(true) && name == "bash" {
            // Leave completed output intact; cancellation after completion is
            // surfaced to the agent loop through the turn cancellation path.
        }
        self.events
            .emit(
                "tools/post-execute",
                json!({"tool": name, "callId": call_id, "isError": result.is_error, "contentBytes": result.content.len()}),
            )
            .await;
        // Bound every tool's emitted result text where a tool did not already.
        let max_bytes = 200_000usize;
        if result.content.len() > max_bytes {
            let mut end = max_bytes;
            while !result.content.is_char_boundary(end) {
                end -= 1;
            }
            let mut trimmed = result.clone();
            trimmed.content = format!(
                "{}\n[output truncated; {} bytes total]",
                &result.content[..end],
                result.content.len()
            );
            return trimmed;
        }
        result
    }
}

#[async_trait::async_trait]
impl ToolInvoker for ToolRegistry {
    async fn invoke(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
        call_id: &str,
    ) -> Result<ToolOutput> {
        Ok(self.execute(name, args, ctx, call_id).await)
    }

    fn names(&self) -> Vec<String> {
        ToolRegistry::names(self)
    }
}

fn normalize_args(args: Value, schema: &ToolSchema) -> Result<Value> {
    let obj: Map<String, Value> = match args {
        Value::Null => Map::new(),
        Value::Object(m) => m,
        _ => {
            return Err(HarnessError::invalid_args(
                "invalid arguments: expected a JSON object",
            ));
        }
    };
    // Check required keys declared by JSON Schema.
    if let Some(required) = schema.parameters.get("required").and_then(Value::as_array) {
        for key in required {
            if let Some(k) = key.as_str() {
                let present = obj.get(k).map(|v| !v.is_null()).unwrap_or(false);
                if !present {
                    return Err(HarnessError::invalid_args(format!(
                        "invalid arguments: missing required field \"{k}\""
                    )));
                }
            }
        }
    }
    // Type-check top-level fields that declare a JSON Schema type.
    if let Some(props) = schema.parameters.get("properties").and_then(Value::as_object) {
        for (key, value) in &obj {
            if let Some(prop) = props.get(key) {
                if let Some(expected) = prop.get("type").and_then(Value::as_str) {
                    let ok = match expected {
                        "string" => value.is_string(),
                        "number" | "integer" => value.is_number(),
                        "boolean" => value.is_boolean(),
                        "array" => value.is_array(),
                        "object" => value.is_object(),
                        "null" => value.is_null(),
                        _ => true,
                    };
                    if !ok && !value.is_null() {
                        return Err(HarnessError::invalid_args(format!(
                            "invalid arguments: {key} must be of type {expected}"
                        )));
                    }
                }
            }
        }
    }
    Ok(Value::Object(obj))
}

/// Helper to build standard object schemas terse.
pub fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": true
    })
}
