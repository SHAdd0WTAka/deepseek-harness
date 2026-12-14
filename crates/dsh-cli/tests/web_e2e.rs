mod common;

use common::*;
use serde_json::{Value, json};
use std::time::Duration;

struct WebServer {
    child: tokio::process::Child,
    base: String,
}

impl Drop for WebServer {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

async fn spawn_web(home: &std::path::Path, cwd: &std::path::Path, mock_url: &str) -> WebServer {
    // Pick a free TCP port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let child = tokio::process::Command::new(dsh_bin())
        .args(["--profile", "web", "--port", &port.to_string(), "--no-open"])
        .current_dir(cwd)
        .env("DSH_HOME", home)
        .env("DEEPSEEK_API_KEY", "test-key")
        .env("DEEPSEEK_BASE_URL", mock_url)
        .env("DSH_RETRY_DELAY_MS", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    for _ in 0..100 {
        if let Ok(resp) = client.get(format!("{base}/api/health")).send().await {
            if resp.status().is_success() {
                return WebServer { child, base };
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("web server did not become ready at {base}");
}

#[tokio::test]
async fn web_ui_assets_health_sessions_prompt_and_files() {
    let mock = spawn_mock(Scenario::ToolWrite).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = spawn_web(home.path(), cwd.path(), &mock.base_url).await;
    let client = reqwest::Client::new();

    let html = client.get(format!("{}/", server.base)).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("DeepSeek Harness"));
    assert!(html.contains("/assets/app.js"));
    let js = client
        .get(format!("{}/assets/app.js", server.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(js.contains("/api/sessions"));
    let css = client
        .get(format!("{}/assets/style.css", server.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(css.contains("--bg"));

    let health: Value = client
        .get(format!("{}/api/health", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["runtime"], "rust");
    assert_eq!(health["profile"], "web");

    let tools: Value = client
        .get(format!("{}/api/tools", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let tool_names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in ["bash", "read", "write", "edit", "glob", "grep", "subagent", "todo_write", "create_goal"] {
        assert!(tool_names.contains(&expected), "missing tool {expected} in {tool_names:?}");
    }

    let created: Value = client
        .post(format!("{}/api/sessions", server.base))
        .json(&json!({"id": "web-session-1", "cwd": cwd.path().to_str().unwrap()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created["session"]["id"], "web-session-1");

    let prompt: Value = client
        .post(format!("{}/api/sessions/web-session-1/prompt", server.base))
        .json(&json!({"text": "WRITE_FILE with a tool call"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prompt["finalResponse"], "SDK snapshot OK");
    assert_eq!(prompt["reason"]["kind"], "completed");
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("hello.txt")).unwrap(),
        "hi from rust harness\n"
    );

    let detail: Value = client
        .get(format!("{}/api/sessions/web-session-1", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["header"]["id"], "web-session-1");
    assert_eq!(detail["title"], "WRITE_FILE with a tool call");
    let msgs = detail["messages"].as_array().unwrap();
    assert!(msgs.iter().any(|m| m["role"] == "assistant"));
    assert!(msgs.iter().any(|m| m["role"] == "tool"));

    let list: Value = client
        .get(format!("{}/api/sessions", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["sessions"][0]["id"], "web-session-1");

    // Workspace file browser endpoints enforce workspace containment.
    let files: Value = client
        .get(format!("{}/api/workspaces/files", server.base))
        .query(&[("path", cwd.path().to_str().unwrap())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(files["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["name"] == "hello.txt"));
    let file_content: Value = client
        .get(format!("{}/api/workspaces/file", server.base))
        .query(&[("path", cwd.path().join("hello.txt").to_str().unwrap())])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(file_content["content"], "hi from rust harness\n");
    let forbidden = client
        .get(format!("{}/api/workspaces/file", server.base))
        .query(&[("path", "/etc/passwd")])
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status().as_u16(), 403);

    // Active session delete is refused; unknown id is 404.
    let del = client
        .delete(format!("{}/api/sessions/web-session-1", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(del.status().as_u16(), 409);
    let missing = client
        .get(format!("{}/api/sessions/nope", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status().as_u16(), 404);

    // Settings persist and change defaults for new sessions.
    let saved: Value = client
        .post(format!("{}/api/settings", server.base))
        .json(&json!({
            "model": {"provider": "deepseek-official", "model": "deepseek-v4-flash", "reasoning_effort": "max"},
            "permission_mode": "workspace-write"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["effective"]["model"], "deepseek-v4-flash");
    assert_eq!(saved["effective"]["reasoningEffort"], "max");
    let settings_disk: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("settings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(settings_disk["model"]["model"], "deepseek-v4-flash");
    let created2: Value = client
        .post(format!("{}/api/sessions", server.base))
        .json(&json!({"id": "web-session-2", "cwd": cwd.path().to_str().unwrap()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created2["session"]["id"], "web-session-2");
    let _: Value = client
        .post(format!("{}/api/sessions/web-session-2/prompt", server.base))
        .json(&json!({"text": "hello"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let last_req = mock.state.requests.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last_req["model"], "deepseek-v4-flash");
}

#[tokio::test]
async fn web_user_question_and_approval_endpoints_roundtrip() {
    let mock = spawn_mock(Scenario::Question).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = spawn_web(home.path(), cwd.path(), &mock.base_url).await;
    let client = reqwest::Client::new();
    let _: Value = client
        .post(format!("{}/api/sessions", server.base))
        .json(&json!({"id": "web-q", "cwd": cwd.path().to_str().unwrap()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let base = server.base.clone();
    let prompt_client = client.clone();
    let prompt_fut = tokio::spawn(async move {
        let resp = prompt_client
            .post(format!("{base}/api/sessions/web-q/prompt"))
            .json(&json!({"text": "ask the user"}))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let body: Value = resp.json().await.unwrap();
        (status, body)
    });
    // Poll pending questions endpoint.
    let mut question_id = None;
    for _ in 0..100 {
        let qs: Value = client
            .get(format!("{}/api/questions", server.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(first) = qs["questions"].as_array().and_then(|a| a.first()) {
            question_id = first["id"].as_str().map(str::to_string);
            assert_eq!(first["sessionId"], "web-q");
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let question_id = question_id.expect("pending question never appeared");
    let answer_resp = client
        .post(format!("{}/api/questions/{question_id}/answer", server.base))
        .json(&json!({"answers": [{"id": "q1", "selected": ["A"], "custom": ""}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(answer_resp.status().as_u16(), 200);
    let (status, body) = prompt_fut.await.unwrap();
    assert_eq!(status.as_u16(), 200);
    assert!(body["finalResponse"].as_str().unwrap().contains("ANSWERED:"), "{body}");
    assert!(body["finalResponse"].as_str().unwrap().contains("- q1: selected=[A]"));
    // Approvals list is empty in this scenario.
    let approvals: Value = client
        .get(format!("{}/api/approvals", server.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(approvals["approvals"].as_array().unwrap().len(), 0);
}
