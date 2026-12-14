//! `plugin_market` tool: search, list, and install bundles from a configured
//! plugin registry into the active profile.

use async_trait::async_trait;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::registry::object_schema;
use crate::{ApprovalOutcome, ToolRuntime};

pub struct PluginMarketTool;

#[async_trait]
impl Tool for PluginMarketTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "plugin_market".into(),
            description: "Search the configured plugin marketplace or install a bundle into the current profile.".into(),
            parameters: object_schema(
                json!({
                    "action": {
                        "type": "string",
                        "enum": ["search", "install", "list_installed"],
                        "description": "Marketplace operation."
                    },
                    "query": {"type": "string", "description": "Search query for action=search."},
                    "package": {"type": "string", "description": "Exact package name for action=install."},
                    "reason": {"type": "string", "description": "Optional justification shown to the approver."}
                }),
                &["action"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "plugin market runtime is not mounted")
        })?;
        let market = rt.market.clone().ok_or_else(|| {
            HarnessError::new(
                "MARKET_NOT_CONFIGURED",
                "no plugin market URL is configured (set settings.plugin_market_url or DSH_PLUGIN_MARKET_URL)",
            )
        })?;
        match action {
            "search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let entries = market.search(query).await?;
                let out = json!({"query": query, "plugins": entries});
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
            }
            "list_installed" => {
                let installed = dsh_market::list_installed(&rt.profile)?;
                let out = json!({"profile": rt.profile, "installed": installed});
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
            }
            "install" => {
                if ctx.permission_mode != "danger-full-access" && ctx.permission_mode != "full-access" {
                    let outcome = rt
                        .approvals
                        .request(
                            &ctx.session_id,
                            "plugin_market",
                            None,
                            args.get("reason").and_then(Value::as_str),
                            &ctx.approval_policy,
                        )
                        .await;
                    if outcome != ApprovalOutcome::AllowedOnce {
                        return Err(HarnessError::new(
                            "PLUGIN_MARKET_DENIED",
                            format!("plugin_market install requires approval or danger-full-access ({})", outcome.as_str()),
                        ));
                    }
                }
                let package = args
                    .get("package")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| HarnessError::invalid_args("invalid arguments: package is required for install"))?;
                let result = market.install(&rt.profile, package).await?;
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
            }
            other => Err(HarnessError::invalid_args(format!(
                "invalid arguments: unsupported plugin_market action \"{other}\""
            ))),
        }
    }
}
