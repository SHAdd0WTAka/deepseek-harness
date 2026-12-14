//! Minimal Content-Length framed LSP stdio server for local tests.

use std::io::{BufRead, BufReader, Read, Write};
use serde_json::{Value, json};

fn main() {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    loop {
        let mut content_length: Option<usize> = None;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => {}
                Err(_) => return,
            }
            let t = line.trim_end_matches(['\r', '\n']);
            if t.is_empty() {
                break;
            }
            if let Some(rest) = t.strip_prefix("Content-Length:") {
                content_length = rest.trim().parse::<usize>().ok();
            }
        }
        let Some(len) = content_length else { return };
        let mut buf = vec![0u8; len];
        if reader.read_exact(&mut buf).is_err() {
            return;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else { continue };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        if id.is_none() {
            if method == "exit" {
                return;
            }
            continue;
        }
        let result = match method {
            "initialize" => json!({
                "capabilities": {
                    "hoverProvider": true,
                    "definitionProvider": true,
                    "referencesProvider": true,
                    "implementationProvider": true
                },
                "serverInfo": {"name": "dsh-mock-lsp", "version": "0.1.0"}
            }),
            "textDocument/hover" => json!({
                "contents": {"kind": "markdown", "value": "mock hover info"},
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}}
            }),
            "textDocument/definition" => json!([
                {"uri": "file:///mock/main.rs", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}}}
            ]),
            "textDocument/references" => json!([]),
            "textDocument/implementation" => json!([]),
            "shutdown" => Value::Null,
            _ => Value::Null,
        };
        let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let body = serde_json::to_string(&response).unwrap();
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let _ = out.write_all(header.as_bytes());
        let _ = out.write_all(body.as_bytes());
        let _ = out.flush();
    }
}
