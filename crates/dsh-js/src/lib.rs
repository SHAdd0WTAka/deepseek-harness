//! Rust JavaScript runtime (Boa engine) for workflow scripts and PTC
//! `run_code` programs. Registers the harness orchestration/tool hooks as
//! native functions, runs top-level-await programs, and returns JSON results.

use std::sync::{Arc, Mutex};

use boa_engine::{
    Context, JsError, JsNativeError, JsValue, Source, js_string,
    native_function::NativeFunction,
    object::{FunctionObjectBuilder, JsObject, builtins::JsPromise},
    property::Attribute,
    property::PropertyDescriptor,
};
use dsh_core::{HarnessError, Result};
use serde_json::{Value, json};

pub type JsHook = Arc<dyn Fn(String, Value) -> Result<Value> + Send + Sync>;

pub struct JsHooks {
    pub tool_names: Vec<String>,
    pub call_tool: Option<JsHook>,
    pub call_agent: Option<JsHook>,
}

impl Default for JsHooks {
    fn default() -> Self {
        Self {
            tool_names: Vec::new(),
            call_tool: None,
            call_agent: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JsRunResult {
    pub result: Value,
    pub logs: Vec<Value>,
    pub phases: Vec<String>,
    pub inspects: Vec<Value>,
}

fn js_err(error: JsError) -> HarnessError {
    HarnessError::new("JS_ERROR", error.to_string())
}

fn native_error(kind: &str, message: impl Into<String>) -> JsError {
    let err = match kind {
        "type" => JsNativeError::typ(),
        "range" => JsNativeError::range(),
        "syntax" => JsNativeError::syntax(),
        "reference" => JsNativeError::reference(),
        _ => JsNativeError::error(),
    };
    err.with_message(message.into()).into()
}

fn arg_to_json(value: &JsValue, context: &mut Context) -> std::result::Result<Value, JsError> {
    Ok(value.to_json(context)?.unwrap_or(Value::Null))
}

fn json_to_js(value: &Value, context: &mut Context) -> std::result::Result<JsValue, JsError> {
    JsValue::from_json(value, context)
}

fn resolve_maybe_promise(value: JsValue, context: &mut Context) -> std::result::Result<JsValue, JsError> {
    if let Some(obj) = value.as_object() {
        if let Ok(promise) = JsPromise::from_object(obj.clone()) {
            return promise.await_blocking(context);
        }
    }
    Ok(value)
}

fn install_natives(
    context: &mut Context,
    hooks: Arc<JsHooks>,
    logs: Arc<Mutex<Vec<Value>>>,
    phases: Arc<Mutex<Vec<String>>>,
    inspects: Arc<Mutex<Vec<Value>>>,
) -> std::result::Result<(), HarnessError> {
    // log(...values)
    {
        let logs = logs.clone();
        let func = unsafe {
            NativeFunction::from_closure(move |_this, args, ctx| {
                for arg in args {
                    logs.lock().unwrap().push(arg_to_json(arg, ctx)?);
                }
                Ok(JsValue::undefined())
            })
        };
        context
            .register_global_builtin_callable(js_string!("log"), 1, func)
            .map_err(js_err)?;
    }
    // phase(title)
    {
        let phases = phases.clone();
        let func = unsafe {
            NativeFunction::from_closure(move |_this, args, _ctx| {
                let title = args
                    .first()
                    .and_then(|v| v.as_string())
                    .map(|s| s.to_std_string_escaped())
                    .ok_or_else(|| native_error("type", "phase(title) requires a string title"))?;
                phases.lock().unwrap().push(title);
                Ok(JsValue::undefined())
            })
        };
        context
            .register_global_builtin_callable(js_string!("phase"), 1, func)
            .map_err(js_err)?;
    }
    // inspect(...values)
    {
        let inspects = inspects.clone();
        let func = unsafe {
            NativeFunction::from_closure(move |_this, args, ctx| {
                for arg in args {
                    inspects.lock().unwrap().push(arg_to_json(arg, ctx)?);
                }
                Ok(JsValue::undefined())
            })
        };
        context
            .register_global_builtin_callable(js_string!("inspect"), 1, func)
            .map_err(js_err)?;
    }
    // agent(prompt, opts?)
    {
        let hooks = hooks.clone();
        let func = unsafe {
            NativeFunction::from_closure(move |_this, args, ctx| {
                let prompt = args
                    .first()
                    .and_then(|v| v.as_string())
                    .map(|s| s.to_std_string_escaped())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| native_error("type", "agent(prompt, opts?) requires a non-empty prompt string"))?;
                let opts = match args.get(1) {
                    None => json!({}),
                    Some(v) if v.is_undefined() || v.is_null() => json!({}),
                    Some(v) => {
                        let val = arg_to_json(v, ctx)?;
                        if !val.is_object() {
                            return Err(native_error("type", "agent() opts must be an object"));
                        }
                        val
                    }
                };
                let hook = hooks
                    .call_agent
                    .as_ref()
                    .ok_or_else(|| native_error("error", "agent() is not available in this runtime"))?;
                let value = hook(prompt, opts)
                    .map_err(|e| native_error("error", e.message))?;
                json_to_js(&value, ctx)
            })
        };
        context
            .register_global_builtin_callable(js_string!("agent"), 2, func)
            .map_err(js_err)?;
    }
    // tools object with one native function per registered tool
    let tools_obj = JsObject::with_object_proto(context.intrinsics());
    for name in &hooks.tool_names {
        let hooks = hooks.clone();
        let tool_name = name.clone();
        let func = unsafe {
            NativeFunction::from_closure(move |_this, args, ctx| {
                let input = match args.first() {
                    None => json!({}),
                    Some(v) if v.is_undefined() || v.is_null() => json!({}),
                    Some(v) => {
                        let val = arg_to_json(v, ctx)?;
                        if !val.is_object() {
                            return Err(native_error("type", format!("tools.{tool_name}(args) requires an object argument")));
                        }
                        val
                    }
                };
                let hook = hooks
                    .call_tool
                    .as_ref()
                    .ok_or_else(|| native_error("error", "tools bridge is not available in this runtime"))?;
                let value = hook(tool_name.clone(), input)
                    .map_err(|e| native_error("error", e.message))?;
                json_to_js(&value, ctx)
            })
        };
        let fobj = FunctionObjectBuilder::new(context.realm(), func)
            .name(js_string!(name.as_str()))
            .length(1)
            .build();
        tools_obj
            .define_property_or_throw(
                js_string!(name.as_str()),
                PropertyDescriptor::builder()
                    .value(fobj)
                    .writable(true)
                    .enumerable(false)
                    .configurable(true),
                context,
            )
            .map_err(js_err)?;
    }
    context
        .register_global_property(js_string!("tools"), tools_obj, Attribute::all())
        .map_err(js_err)?;
    Ok(())
}

const PRELUDE: &str = r#"
globalThis.pipeline = async function(items, ...stages) {
  if (!Array.isArray(items)) throw new TypeError("pipeline(items, ...stages) requires an array");
  if (stages.length === 0) throw new TypeError("pipeline requires at least one stage");
  const out = [];
  for (let idx = 0; idx < items.length; idx++) {
    const item = items[idx];
    let prev = item;
    let failed = false;
    for (const stage of stages) {
      try {
        prev = await stage(prev, item, idx);
      } catch (err) {
        failed = true;
        break;
      }
    }
    out.push(failed ? null : prev);
  }
  return out;
};
globalThis.parallel = function(thunks) {
  if (!Array.isArray(thunks)) throw new TypeError("parallel(thunks) requires an array");
  return Promise.all(thunks.map(function(thunk) {
    return Promise.resolve().then(function() { return thunk(); }).catch(function() { return null; });
  }));
};
"#;

fn execute(script: &str, args: Value, hooks: JsHooks, wrap_async: bool) -> Result<JsRunResult> {
    let hooks = Arc::new(hooks);
    let logs = Arc::new(Mutex::new(Vec::new()));
    let phases = Arc::new(Mutex::new(Vec::new()));
    let inspects = Arc::new(Mutex::new(Vec::new()));
    let mut context = Context::default();
    // Register harness hooks before evaluating the prelude.
    install_natives(
        &mut context,
        hooks.clone(),
        logs.clone(),
        phases.clone(),
        inspects.clone(),
    )?;
    let js_args = json_to_js(&args, &mut context).map_err(js_err)?;
    context
        .register_global_property(js_string!("args"), js_args, Attribute::all())
        .map_err(js_err)?;
    context
        .eval(Source::from_bytes(PRELUDE))
        .map_err(js_err)?;
    let wrapped = if wrap_async {
        format!("(async () => {{\n\"use strict\";\n{script}\n}})()")
    } else {
        script.to_string()
    };
    let value = context
        .eval(Source::from_bytes(wrapped.as_bytes()))
        .map_err(js_err)?;
    let settled = resolve_maybe_promise(value, &mut context).map_err(js_err)?;
    let result = arg_to_json(&settled, &mut context).map_err(js_err)?;
    let out = JsRunResult {
        result,
        logs: logs.lock().unwrap().clone(),
        phases: phases.lock().unwrap().clone(),
        inspects: inspects.lock().unwrap().clone(),
    };
    Ok(out)
}

/// Run a workflow script (the body may use top-level await and `return`).
pub fn run_workflow(script: &str, args: Value, hooks: JsHooks) -> Result<JsRunResult> {
    execute(script, args, hooks, true)
}

/// Run a PTC `run_code` program (top-level await, `tools.<name>()`, `inspect`).
pub fn run_code(code: &str, hooks: JsHooks) -> Result<JsRunResult> {
    execute(code, json!({}), hooks, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_pipeline_parallel_and_native_agent() {
        let hooks = JsHooks {
            call_agent: Some(Arc::new(|prompt, opts| {
                let model = opts.get("model").and_then(Value::as_str).unwrap_or("default");
                Ok(Value::String(format!("done[{model}]:{prompt}")))
            })),
            ..Default::default()
        };
        let script = r#"
phase("run");
const items = args.items;
let results = await pipeline(items, async (item) => await agent("work " + item, { model: "m1" }));
log("did", results.length);
const par = await parallel([async () => 2, async () => 3]);
let total = 0;
for (const n of par) { total += n; }
return { results, total, first: results[0], joined: results.join("|"), count: Number.isInteger(total) };
"#;
        let out = run_workflow(script, json!({"items": ["a", "b"]}), hooks).unwrap();
        assert_eq!(out.result["results"], json!(["done[m1]:work a", "done[m1]:work b"]));
        assert_eq!(out.result["total"], 5);
        assert_eq!(out.result["first"], "done[m1]:work a");
        assert_eq!(out.result["joined"], "done[m1]:work a|done[m1]:work b");
        assert_eq!(out.result["count"], true);
        assert_eq!(out.phases, vec!["run".to_string()]);
        assert_eq!(out.logs, vec![json!("did"), json!(2)]);
    }

    #[test]
    fn run_code_calls_tools_and_inspects() {
        let hooks = JsHooks {
            tool_names: vec!["echo".into()],
            call_tool: Some(Arc::new(|name, args| {
                Ok(json!({"tool": name, "echo": args.get("text")}))
            })),
            ..Default::default()
        };
        let code = r#"
const r = await tools.echo({ text: "hi" });
inspect(r);
inspect(`got ${r.echo}`);
"#;
        let out = run_code(code, hooks).unwrap();
        assert_eq!(out.inspects.len(), 2);
        assert_eq!(out.inspects[1], json!("got hi"));
        assert_eq!(out.inspects[0]["echo"], json!("hi"));
    }
}
