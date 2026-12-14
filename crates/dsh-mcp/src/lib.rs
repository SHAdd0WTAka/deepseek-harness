//! Model Context Protocol (MCP) client over stdio JSON-RPC. Spawns configured
//! servers, performs the initialize handshake, discovers tools and resources,
//! and exposes adapter tools for the harness tool registry.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use dsh_config::McpServerConfig;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, oneshot};

pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpResourceInfo {
    pub uri: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpResourceTemplate {
    #[serde(rename = "uriTemplate")]
    pub uri_template: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

/// One live MCP server connection.
pub struct McpClient {
    pub name: String,
    pub config: McpServerConfig,
    stdin: Arc<Mutex<ChildStdin>>,
    child: StdMutex<Option<Child>>,
    pending: Arc<StdMutex<BTreeMap<u64, oneshot::Sender<Result<Value>>>>>,
    next_id: AtomicU64,
    pub tools: Vec<McpToolInfo>,
    pub resources: Vec<McpResourceInfo>,
    pub resource_templates: Vec<McpResourceTemplate>,
    pub instructions: Option<String>,
    stderr_log: Arc<StdMutex<String>>,
}

impl McpClient {
    /// Spawn the configured command and complete the MCP initialize handshake.
    pub async fn connect(name: &str, config: &McpServerConfig) -> Result<Arc<Self>> {
        let mut cmd = Command::new(&config.command);
        cmd.args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &config.cwd {
            cmd.current_dir(cwd);
        }
        for (k, v) in &config.env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| {
            HarnessError::new(
                "MCP_SPAWN_FAILED",
                format!("failed to spawn MCP server \"{name}\" ({}): {e}", config.command),
            )
        })?;
        let stdin = child.stdin.take().ok_or_else(|| HarnessError::new("MCP_SPAWN_FAILED", "MCP server has no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| HarnessError::new("MCP_SPAWN_FAILED", "MCP server has no stdout"))?;
        let stderr = child.stderr.take();
        let pending: Arc<StdMutex<BTreeMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(StdMutex::new(BTreeMap::new()));
        let stderr_log = Arc::new(StdMutex::new(String::new()));
        let mut client = Self {
            name: name.to_string(),
            config: config.clone(),
            stdin: Arc::new(Mutex::new(stdin)),
            child: StdMutex::new(Some(child)),
            pending: pending.clone(),
            next_id: AtomicU64::new(1),
            tools: Vec::new(),
            resources: Vec::new(),
            resource_templates: Vec::new(),
            instructions: None,
            stderr_log: stderr_log.clone(),
        };
        // Reader task for newline-delimited JSON-RPC frames.
        let writer_stdin = client.stdin.clone();
        let pending_reader = pending.clone();
        let server_name = name.to_string();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    if let Some(sender) = pending_reader.lock().unwrap().remove(&id) {
                        if let Some(err) = msg.get("error") {
                            let message = err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("MCP error")
                                .to_string();
                            let _ = sender.send(Err(HarnessError::new("MCP_ERROR", message)));
                        } else {
                            let _ = sender.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                        }
                        continue;
                    }
                    if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        let response = if method == "ping" {
                            json!({"jsonrpc": "2.0", "id": id, "result": {}})
                        } else {
                            json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": {"code": -32601, "message": format!("method not supported by client: {method}")}
                            })
                        };
                        let mut w = writer_stdin.lock().await;
                        let _ = w.write_all(format!("{}\n", response).as_bytes()).await;
                        let _ = w.flush().await;
                    }
                }
            }
            let mut map = pending_reader.lock().unwrap();
            for (_, sender) in std::mem::take(&mut *map) {
                let _ = sender.send(Err(HarnessError::new(
                    "MCP_CONNECTION_CLOSED",
                    format!("MCP server \"{server_name}\" closed its output"),
                )));
            }
        });
        if let Some(stderr) = stderr {
            let log = stderr_log.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut guard = log.lock().unwrap();
                    guard.push_str(&line);
                    guard.push('\n');
                    if guard.len() > 16_384 {
                        let cut = guard.len() - 8_192;
                        let _ = guard.drain(..cut);
                    }
                }
            });
        }
        // Initialize handshake.
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "deepseek-harness-rust", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        client
            .notify("notifications/initialized", json!({}))
            .await?;
        client.instructions = init
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_string);
        let tools_val = client.request("tools/list", json!({})).await.unwrap_or_else(|_| json!({}));
        if let Some(arr) = tools_val.get("tools").and_then(Value::as_array) {
            for t in arr {
                if let Ok(info) = serde_json::from_value::<McpToolInfo>(t.clone()) {
                    client.tools.push(info);
                }
            }
        }
        let resources_val = client.request("resources/list", json!({})).await.unwrap_or_else(|_| json!({}));
        if let Some(arr) = resources_val.get("resources").and_then(Value::as_array) {
            for r in arr {
                if let Ok(info) = serde_json::from_value::<McpResourceInfo>(r.clone()) {
                    client.resources.push(info);
                }
            }
        }
        let templates_val = client
            .request("resources/templates/list", json!({}))
            .await
            .unwrap_or_else(|_| json!({}));
        if let Some(arr) = templates_val.get("resourceTemplates").and_then(Value::as_array) {
            for r in arr {
                if let Ok(info) = serde_json::from_value::<McpResourceTemplate>(r.clone()) {
                    client.resource_templates.push(info);
                }
            }
        }
        Ok(Arc::new(client))
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        {
            let mut stdin = self.stdin.lock().await;
            stdin
                .write_all(format!("{}\n", frame).as_bytes())
                .await
                .map_err(|e| HarnessError::new("MCP_WRITE_FAILED", format!("failed to write to MCP server: {e}")))?;
            stdin
                .flush()
                .await
                .map_err(|e| HarnessError::new("MCP_WRITE_FAILED", format!("failed to flush MCP server: {e}")))?;
        }
        match tokio::time::timeout(Duration::from_secs(120), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(HarnessError::new("MCP_CONNECTION_CLOSED", "MCP response channel closed")),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(HarnessError::new("MCP_TIMEOUT", format!("MCP request {method} timed out")))
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let frame = json!({"jsonrpc": "2.0", "method": method, "params": params});
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(format!("{}\n", frame).as_bytes())
            .await
            .map_err(|e| HarnessError::new("MCP_WRITE_FAILED", e.to_string()))?;
        stdin.flush().await.map_err(|e| HarnessError::new("MCP_WRITE_FAILED", e.to_string()))?;
        Ok(())
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<(String, bool)> {
        let result = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await?;
        Ok(format_call_tool_result(&result))
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value> {
        self.request("resources/read", json!({"uri": uri})).await
    }

    pub fn stderr_log(&self) -> String {
        self.stderr_log.lock().unwrap().clone()
    }

    pub fn shutdown(&self) {
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            let _ = child.start_kill();
        }
    }
}

fn format_call_tool_result(result: &Value) -> (String, bool) {
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut parts = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        parts.push(t.to_string());
                    }
                }
                "image" | "audio" => {
                    parts.push(format!(
                        "[{} content: {}]",
                        item.get("type").and_then(Value::as_str).unwrap_or("media"),
                        item.get("mimeType").and_then(Value::as_str).unwrap_or("unknown")
                    ));
                }
                "resource" => {
                    let res = item.get("resource").cloned().unwrap_or(Value::Null);
                    if let Some(text) = res.get("text").and_then(Value::as_str) {
                        parts.push(format!(
                            "[resource {}]\n{}",
                            res.get("uri").and_then(Value::as_str).unwrap_or(""),
                            text
                        ));
                    } else {
                        parts.push(format!("[resource] {}", res));
                    }
                }
                _ => parts.push(item.to_string()),
            }
        }
    }
    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent") {
            parts.push(structured.to_string());
        } else if result.is_null() {
            parts.push("(no output)".to_string());
        }
    }
    (parts.join("\n"), is_error)
}

/// Tool adapter exposing one MCP server tool under `mcp__<server>__<tool>`.
pub struct McpTool {
    pub server: String,
    pub info: McpToolInfo,
    pub client: Arc<McpClient>,
}

impl McpTool {
    pub fn qualified_name(server: &str, tool: &str) -> String {
        format!("mcp__{server}__{tool}")
    }
}

#[async_trait]
impl Tool for McpTool {
    fn schema(&self) -> ToolSchema {
        let description = if self.info.description.trim().is_empty() {
            format!("MCP tool {} from server {}", self.info.name, self.server)
        } else {
            format!("{}\n\n(MCP server: {})", self.info.description, self.server)
        };
        let parameters = if self.info.input_schema.is_object() {
            self.info.input_schema.clone()
        } else {
            json!({"type": "object", "properties": {}})
        };
        ToolSchema {
            name: Self::qualified_name(&self.server, &self.info.name),
            description,
            parameters,
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        self.info
            .input_schema
            .get("readOnlyHint")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let (text, is_error) = self.client.call_tool(&self.info.name, args).await?;
        Ok(ToolOutput {
            content: text,
            is_error: if is_error { Some(true) } else { None },
            meta: None,
            error: if is_error {
                Some(json!({"name": "McpToolError", "code": "MCP_TOOL_ERROR"}))
            } else {
                None
            },
        })
    }
}

/// Connected MCP servers and their tool adapters.
#[derive(Default, Clone)]
pub struct McpManager {
    clients: Arc<StdMutex<BTreeMap<String, Arc<McpClient>>>>,
}

impl McpManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn connect_all(&self, configs: &BTreeMap<String, McpServerConfig>) -> Vec<(String, Result<()>)> {
        let mut results = Vec::new();
        for (name, config) in configs {
            match McpClient::connect(name, config).await {
                Ok(client) => {
                    self.clients.lock().unwrap().insert(name.clone(), client);
                    results.push((name.clone(), Ok(())));
                }
                Err(e) => results.push((name.clone(), Err(e))),
            }
        }
        results
    }

    pub fn insert(&self, name: impl Into<String>, client: Arc<McpClient>) {
        self.clients.lock().unwrap().insert(name.into(), client);
    }

    pub fn clients(&self) -> Vec<Arc<McpClient>> {
        self.clients.lock().unwrap().values().cloned().collect()
    }

    pub fn get(&self, name: &str) -> Option<Arc<McpClient>> {
        self.clients.lock().unwrap().get(name).cloned()
    }

    /// Build tool adapters for every connected server's discovered tools.
    pub fn tool_adapters(&self) -> Vec<Arc<dyn Tool>> {
        let mut out: Vec<Arc<dyn Tool>> = Vec::new();
        for client in self.clients() {
            for info in &client.tools {
                out.push(Arc::new(McpTool {
                    server: client.name.clone(),
                    info: info.clone(),
                    client: client.clone(),
                }));
            }
        }
        out
    }

    pub fn server_summaries(&self) -> Vec<Value> {
        self.clients()
            .into_iter()
            .map(|c| {
                json!({
                    "name": c.name,
                    "command": c.config.command,
                    "args": c.config.args,
                    "connected": true,
                    "tools": c.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
                    "resources": c.resources,
                    "resourceTemplates": c.resource_templates,
                    "instructions": c.instructions,
                })
            })
            .collect()
    }

    pub fn shutdown_all(&self) {
        for c in self.clients() {
            c.shutdown();
        }
    }
}
