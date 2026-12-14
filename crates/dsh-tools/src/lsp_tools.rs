//! `lsp` tool: model-facing code navigation over a configured stdio language
//! server (Content-Length framed JSON-RPC). Without a configured provider the
//! tool returns the structured `LSP_UNAVAILABLE` error while keeping its schema
//! stable.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use dsh_config::load_settings;
use dsh_core::util::resolve_path;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::registry::object_schema;

pub struct LspTool;

fn language_for(path: &std::path::Path) -> (&'static str, &'static str) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => ("rust", "rs"),
        "ts" | "tsx" => ("typescript", "ts"),
        "js" | "jsx" | "mjs" | "cjs" => ("javascript", "js"),
        "py" => ("python", "py"),
        "go" => ("go", "go"),
        "c" | "h" => ("c", "c"),
        "cc" | "cpp" | "cxx" | "hpp" => ("cpp", "cpp"),
        "java" => ("java", "java"),
        "json" => ("json", "json"),
        "md" => ("markdown", "md"),
        _ => ("plaintext", ""),
    }
}

fn file_uri(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::from("file://");
    for ch in raw.chars() {
        match ch {
            ' ' => out.push_str("%20"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            '%' => out.push_str("%25"),
            other => out.push(other),
        }
    }
    out
}

struct LspChild {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl LspChild {
    async fn spawn(cmd: &str, args: &[String], env: &std::collections::BTreeMap<String, String>, cwd: &std::path::Path) -> Result<Self> {
        let mut command = Command::new(cmd);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in env {
            command.env(k, v);
        }
        let mut child = command
            .spawn()
            .map_err(|e| HarnessError::new("LSP_UNAVAILABLE", format!("failed to start language server \"{cmd}\": {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::new("LSP_UNAVAILABLE", "language server has no stdin"))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| HarnessError::new("LSP_UNAVAILABLE", "language server has no stdout"))?,
        );
        Ok(Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        })
    }

    async fn send(&mut self, msg: &Value) -> Result<()> {
        let body = serde_json::to_string(msg)?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        self.stdin
            .write_all(header.as_bytes())
            .await
            .map_err(|e| HarnessError::new("LSP_IO_ERROR", e.to_string()))?;
        self.stdin
            .write_all(body.as_bytes())
            .await
            .map_err(|e| HarnessError::new("LSP_IO_ERROR", e.to_string()))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| HarnessError::new("LSP_IO_ERROR", e.to_string()))?;
        Ok(())
    }

    async fn read_message(&mut self) -> Result<Value> {
        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            let n = tokio::time::timeout(Duration::from_secs(30), self.stdout.read_line(&mut line))
                .await
                .map_err(|_| HarnessError::new("LSP_TIMEOUT", "language server response timed out"))?
                .map_err(|e| HarnessError::new("LSP_IO_ERROR", e.to_string()))?;
            if n == 0 {
                return Err(HarnessError::new("LSP_IO_ERROR", "language server closed stdout"));
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
                content_length = rest.trim().parse::<usize>().ok();
            }
        }
        let len = content_length.ok_or_else(|| HarnessError::new("LSP_IO_ERROR", "missing Content-Length header"))?;
        if len > 32 * 1024 * 1024 {
            return Err(HarnessError::new("LSP_IO_ERROR", "language server message too large"));
        }
        let mut buf = vec![0u8; len];
        self.stdout
            .read_exact(&mut buf)
            .await
            .map_err(|e| HarnessError::new("LSP_IO_ERROR", e.to_string()))?;
        serde_json::from_slice::<Value>(&buf).map_err(|e| HarnessError::new("LSP_IO_ERROR", e.to_string()))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        for _ in 0..1000 {
            let msg = self.read_message().await?;
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    let message = err.get("message").and_then(Value::as_str).unwrap_or("LSP error");
                    return Err(HarnessError::new("LSP_REQUEST_FAILED", message.to_string()));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            // Server-to-client request: answer minimal null result so the server
            // does not block waiting on us.
            if msg.get("id").is_some() && msg.get("method").is_some() {
                if let Some(req_id) = msg.get("id") {
                    let _ = self
                        .send(&json!({"jsonrpc": "2.0", "id": req_id, "result": Value::Null}))
                        .await;
                }
            }
        }
        Err(HarnessError::new("LSP_TIMEOUT", "language server never answered the request"))
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    async fn shutdown(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let _ = self.request("shutdown", Value::Null).await;
            let _ = self.notify("exit", Value::Null).await;
        })
        .await;
        let _ = self.child.start_kill();
    }
}

#[async_trait]
impl Tool for LspTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "lsp".into(),
            description: "Query a language server for precise code navigation. operation is one of goToDefinition, findReferences, goToImplementation, hover. line and character are one-based UTF-16 cursor coordinates. findReferences includes the declaration.".into(),
            parameters: object_schema(
                json!({
                    "operation": {
                        "type": "string",
                        "description": "goToDefinition, findReferences, goToImplementation, or hover.",
                        "enum": ["goToDefinition", "findReferences", "goToImplementation", "hover"]
                    },
                    "file_path": {"type": "string", "description": "The source file to query, relative to the workspace or absolute."},
                    "line": {"type": "number", "description": "One-based line of the cursor."},
                    "character": {"type": "number", "description": "One-based UTF-16 column of the cursor."}
                }),
                &["operation", "file_path", "line", "character"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let operation = args.get("operation").and_then(Value::as_str).unwrap_or("");
        let raw_path = args.get("file_path").and_then(Value::as_str).unwrap_or("");
        let line = args.get("line").and_then(Value::as_u64).unwrap_or(0);
        let character = args.get("character").and_then(Value::as_u64).unwrap_or(0);
        if !matches!(operation, "goToDefinition" | "findReferences" | "goToImplementation" | "hover") {
            return Err(HarnessError::invalid_args(
                "invalid arguments: operation must be goToDefinition, findReferences, goToImplementation, or hover",
            ));
        }
        if raw_path.trim().is_empty() || line == 0 || character == 0 {
            return Err(HarnessError::invalid_args(
                "invalid arguments: file_path, positive line, and positive character are required",
            ));
        }
        let path = resolve_path(&ctx.cwd_path(), raw_path);
        if !path.is_file() {
            return Err(HarnessError::new("FS_NOT_FOUND", format!("cannot read \"{}\": not found", path.display())));
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| HarnessError::new("LSP_READ_FAILED", format!("cannot read {}: {e}", path.display())))?;
        let (language_id, ext) = language_for(&path);
        let settings = load_settings();
        let configured = settings
            .lsp_servers
            .get(ext)
            .or_else(|| settings.lsp_servers.get(language_id))
            .or_else(|| settings.lsp_servers.get("*"))
            .cloned();
        let (command, cmd_args, env) = if let Some(cfg) = configured {
            (cfg.command, cfg.args, cfg.env)
        } else if let Ok(raw) = std::env::var("DSH_LSP_SERVER") {
            let mut parts = raw.split_whitespace();
            let Some(cmd) = parts.next() else {
                return Err(HarnessError::new(
                    "LSP_UNAVAILABLE",
                    "no LSP provider is registered in this runtime for this language",
                ));
            };
            (cmd.to_string(), parts.map(str::to_string).collect(), Default::default())
        } else {
            return Err(HarnessError::new(
                "LSP_UNAVAILABLE",
                "no LSP provider is registered in this runtime for this language",
            ));
        };
        let root = ctx.cwd_path();
        let mut client = LspChild::spawn(&command, &cmd_args, &env, &root).await?;
        let root_uri = file_uri(&root);
        let init = client
            .request(
                "initialize",
                json!({
                    "processId": Value::Null,
                    "rootUri": root_uri,
                    "capabilities": {
                        "textDocument": {
                            "definition": {}, "references": {}, "implementation": {}, "hover": {}
                        }
                    },
                    "clientInfo": {"name": "deepseek-harness-rust", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await;
        if let Err(e) = init {
            client.shutdown().await;
            return Err(e);
        }
        client.notify("initialized", json!({})).await?;
        let uri = file_uri(&path);
        client
            .notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri, "languageId": language_id, "version": 1, "text": text
                    }
                }),
            )
            .await?;
        let method = match operation {
            "goToDefinition" => "textDocument/definition",
            "findReferences" => "textDocument/references",
            "goToImplementation" => "textDocument/implementation",
            _ => "textDocument/hover",
        };
        let mut params = json!({
            "textDocument": {"uri": uri},
            "position": {"line": line - 1, "character": character - 1}
        });
        if operation == "findReferences" {
            params["context"] = json!({"includeDeclaration": true});
        }
        let result = client.request(method, params).await;
        client.shutdown().await;
        let result = result?;
        let out = json!({
            "operation": operation,
            "file": path.to_string_lossy().to_string(),
            "result": result,
        });
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_else(|_| "null".into()))
            .with_meta(out))
    }
}

#[allow(dead_code)]
fn _path(_: PathBuf) {}
