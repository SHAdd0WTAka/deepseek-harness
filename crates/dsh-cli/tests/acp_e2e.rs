mod common;

use common::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};

struct AcpProcess {
    child: Child,
    stdin: ChildStdin,
    #[allow(dead_code)]
    stdout: BufReader<ChildStdout>,
}

impl AcpProcess {
    async fn spawn(home: &std::path::Path, cwd: &std::path::Path, mock_url: &str) -> Self {
        let mut child = tokio::process::Command::new(dsh_bin())
            .args(["--profile", "acp"])
            .current_dir(cwd)
            .env("DSH_HOME", home)
            .env("DEEPSEEK_API_KEY", "test-key")
            .env("DEEPSEEK_BASE_URL", mock_url)
            .env("DSH_RETRY_DELAY_MS", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout }
    }

    async fn send(&mut self, msg: Value) {
        let line = serde_json::to_string(&msg).unwrap();
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.write_all(b"\n").await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn read_until<F: Fn(&Value) -> bool>(&mut self, pred: F, timeout_ms: u64) -> (Value, Vec<Value>) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        let mut all = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!("ACP timeout; got {all:?}");
            }
            let mut line = String::new();
            let n = tokio::time::timeout(remaining, self.stdout.read_line(&mut line))
                .await
                .unwrap_or_else(|_| panic!("ACP read timeout; got {all:?}"))
                .unwrap();
            if n == 0 {
                panic!("ACP stdout closed; got {all:?}");
            }
            let msg: Value = serde_json::from_str(line.trim()).unwrap();
            all.push(msg.clone());
            if pred(&msg) {
                return (msg, all);
            }
        }
    }
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

#[tokio::test]
async fn acp_initialize_new_prompt_updates_list_and_config_option() {
    let mock = spawn_mock(Scenario::Text("ACP reply".into())).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut acp = AcpProcess::spawn(home.path(), cwd.path(), &mock.base_url).await;
    acp.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}})).await;
    let (init, _) = acp.read_until(|m| m.get("id") == Some(&json!(1)), 5000).await;
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert_eq!(init["result"]["agentInfo"]["name"], "deepseek-harness-acp");

    acp.send(json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":cwd.path().to_str().unwrap(),"mcpServers":[]}})).await;
    let (new_resp, _) = acp.read_until(|m| m.get("id") == Some(&json!(2)), 5000).await;
    let sid = new_resp["result"]["sessionId"].as_str().unwrap().to_string();
    let config_options = new_resp["result"]["configOptions"].as_array().unwrap();
    assert!(config_options.iter().any(|o| o["id"] == "model"));
    assert!(config_options.iter().any(|o| o["id"] == "reasoning_effort"));

    acp.send(json!({"jsonrpc":"2.0","id":3,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"reasoning_effort","value":"max"}})).await;
    let (cfg_resp, _) = acp.read_until(|m| m.get("id") == Some(&json!(3)), 5000).await;
    let opts = cfg_resp["result"]["configOptions"].as_array().unwrap();
    let effort = opts.iter().find(|o| o["id"] == "reasoning_effort").unwrap();
    assert_eq!(effort["currentValue"], "max");

    acp.send(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"hello acp"}]}})).await;
    let (prompt_resp, msgs) = acp.read_until(|m| m.get("id") == Some(&json!(4)), 15000).await;
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    let updates: Vec<&Value> = msgs
        .iter()
        .filter(|m| m.get("method") == Some(&json!("session/update")))
        .map(|m| &m["params"]["update"])
        .collect();
    assert!(updates.iter().any(|u| u["sessionUpdate"] == "agent_message_chunk"
        && u["content"]["text"] == "ACP reply"));

    acp.send(json!({"jsonrpc":"2.0","id":5,"method":"session/list","params":{}})).await;
    let (list_resp, _) = acp.read_until(|m| m.get("id") == Some(&json!(5)), 5000).await;
    assert!(list_resp["result"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["sessionId"] == sid));

    acp.send(json!({"jsonrpc":"2.0","id":6,"method":"session/close","params":{"sessionId":sid}})).await;
    let (close_resp, _) = acp.read_until(|m| m.get("id") == Some(&json!(6)), 5000).await;
    assert_eq!(close_resp["result"], json!({}));
    // Unknown method is rejected with -32601.
    acp.send(json!({"jsonrpc":"2.0","id":7,"method":"session/load","params":{}})).await;
    let (err_resp, _) = acp.read_until(|m| m.get("id") == Some(&json!(7)), 5000).await;
    assert_eq!(err_resp["error"]["code"], -32601);
}
