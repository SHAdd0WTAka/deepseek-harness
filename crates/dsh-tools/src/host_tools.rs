//! Execution host selection tools: `list_host` and `change_host` for local and
//! configured SSH execution hosts.

use async_trait::async_trait;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::ToolRuntime;
use crate::registry::object_schema;

pub fn active_host(ctx: &ToolContext) -> String {
    ctx.active_host
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn remote_host(ctx: &ToolContext) -> Result<Option<dsh_ssh::SshHost>> {
    let name = active_host(ctx);
    if name.is_empty() || name == "local" {
        return Ok(None);
    }
    let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
        HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "execution host registry is not mounted")
    })?;
    let host = rt.ssh_hosts.get(&name).cloned().ok_or_else(|| {
        HarnessError::new(
            "HOST_UNAVAILABLE",
            format!("host \"{name}\" is unavailable: no execution host with that id is configured"),
        )
    })?;
    Ok(Some(host))
}

pub fn resolve_remote_path(ctx: &ToolContext, host: &dsh_ssh::SshHost, raw: &str) -> String {
    let p = std::path::Path::new(raw);
    if p.is_absolute() {
        return raw.to_string();
    }
    let base = host
        .config
        .cwd
        .clone()
        .unwrap_or_else(|| ctx.cwd_path().to_string_lossy().to_string());
    let joined = std::path::Path::new(&base).join(p);
    dsh_core::util::lexical_clean(&joined).to_string_lossy().to_string()
}

pub struct ListHostTool;

#[async_trait]
impl Tool for ListHostTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_host".into(),
            description: "List available execution hosts (the local host and configured SSH hosts) and the currently selected host.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "execution host registry is not mounted")
        })?;
        let mut hosts = vec![json!({
            "id": "local",
            "local": true,
            "cwd": ctx.cwd_path().to_string_lossy().to_string(),
        })];
        for (name, host) in &rt.ssh_hosts {
            hosts.push(json!({
                "id": name,
                "local": false,
                "host": host.config.host,
                "user": host.config.user,
                "port": host.config.port,
                "cwd": host.config.cwd,
            }));
        }
        let out = json!({"current": active_host(ctx), "hosts": hosts});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}

pub struct ChangeHostTool;

#[async_trait]
impl Tool for ChangeHostTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "change_host".into(),
            description: "Select the execution host for subsequent shell and file operations. Use list_host to see valid host ids.".into(),
            parameters: object_schema(
                json!({"host": {"type": "string", "description": "Host id from list_host (\"local\" or a configured SSH host)."}}),
                &["host"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let host = args.get("host").and_then(Value::as_str).unwrap_or("");
        if host.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: host is required"));
        }
        if host != "local" {
            let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
                HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "execution host registry is not mounted")
            })?;
            if !rt.ssh_hosts.contains_key(host) {
                return Err(HarnessError::new(
                    "HOST_UNAVAILABLE",
                    format!("host \"{host}\" is not configured"),
                ));
            }
        }
        *ctx.active_host.lock().unwrap_or_else(|e| e.into_inner()) = host.to_string();
        if let Some(bridge) = &ctx.session {
            let _ = bridge
                .append_event("workspace-root/change", json!({"host": host, "reason": "change_host"}))
                .await;
        }
        Ok(ToolOutput::ok(format!("Execution host changed to \"{host}\"."))
            .with_meta(json!({"host": host})))
    }
}
