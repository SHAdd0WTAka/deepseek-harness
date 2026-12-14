//! Small stdio MCP server used by integration tests and local demos.

use std::io::{BufRead, Write};
use serde_json::{Value, json};

fn main() {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        if id.is_none() {
            // Notification (e.g. notifications/initialized).
            continue;
        }
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let result = match method {
            "initialize" => Ok(json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {"listChanged": false}, "resources": {"listChanged": false}},
                "serverInfo": {"name": "dsh-mock-mcp", "version": "0.1.0"},
                "instructions": "Mock MCP server for DeepSeek Harness tests."
            })),
            "tools/list" => Ok(json!({
                "tools": [
                    {
                        "name": "echo",
                        "description": "Echo a message back.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"message": {"type": "string"}},
                            "required": ["message"]
                        }
                    },
                    {
                        "name": "add",
                        "description": "Add two numbers.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                            "required": ["a", "b"]
                        }
                    }
                ]
            })),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match name {
                    "echo" => {
                        let message = args.get("message").and_then(Value::as_str).unwrap_or("");
                        Ok(json!({"content": [{"type": "text", "text": format!("echo: {message}")}]}))
                    }
                    "add" => {
                        let a = args.get("a").and_then(Value::as_f64).unwrap_or(0.0);
                        let b = args.get("b").and_then(Value::as_f64).unwrap_or(0.0);
                        Ok(json!({"content": [{"type": "text", "text": format!("{}", a + b)}]}))
                    }
                    other => Ok(json!({
                        "isError": true,
                        "content": [{"type": "text", "text": format!("unknown tool: {other}")}]
                    })),
                }
            }
            "resources/list" => Ok(json!({
                "resources": [
                    {"uri": "mock://info", "name": "Info", "description": "Mock server info", "mimeType": "text/plain"}
                ]
            })),
            "resources/templates/list" => Ok(json!({
                "resourceTemplates": [
                    {"uriTemplate": "mock://item/{id}", "name": "Item", "description": "Item by id", "mimeType": "text/plain"}
                ]
            })),
            "resources/read" => {
                let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
                Ok(json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": format!("resource content for {uri}")}]}))
            }
            "ping" => Ok(json!({})),
            other => Err(format!("method not found: {other}")),
        };
        let response = match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(message) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": message}}),
        };
        let mut out = stdout.lock();
        let _ = writeln!(out, "{}", response);
        let _ = out.flush();
    }
}
