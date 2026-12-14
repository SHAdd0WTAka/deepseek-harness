mod common;

use common::*;
use dsh_sdk::SdkClient;
use serde_json::{Value, json};
use std::time::Duration;

fn spawn_sdk(home: &std::path::Path, cwd: &std::path::Path, mock_url: &str) -> SdkClient {
    let env = vec![
        ("DSH_HOME".to_string(), home.to_string_lossy().to_string()),
        ("DEEPSEEK_API_KEY".to_string(), "test-key".to_string()),
        ("DEEPSEEK_BASE_URL".to_string(), mock_url.to_string()),
        ("DSH_RETRY_DELAY_MS".to_string(), "1".to_string()),
    ];
    let args = vec!["--profile".to_string(), "sdk".to_string()];
    SdkClient::spawn(
        dsh_bin().to_str().unwrap(),
        &args,
        &env,
        Some(cwd),
    )
    .expect("spawn sdk runtime")
}

#[tokio::test]
async fn sdk_initialize_prompt_tool_and_session_events() {
    let mock = spawn_mock(Scenario::ToolWrite).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut client = spawn_sdk(home.path(), cwd.path(), &mock.base_url);
    let init = client
        .initialize(
            cwd.path().to_str().unwrap(),
            "deepseek-official",
            "deepseek-flash",
            Some("high"),
            None,
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(init["serverInfo"]["name"], "deepseek-harness-sdk-runtime");

    let result = client.run("sdk-session-1", json!("WRITE_FILE please"), None).await.unwrap();
    assert_eq!(result.final_response, "SDK snapshot OK");
    assert_eq!(result.finish_reason.as_deref(), Some("completed"));
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("hello.txt")).unwrap(),
        "hi from rust harness\n"
    );
    let methods: Vec<&str> = result
        .notifications
        .iter()
        .filter_map(|n| n["method"].as_str())
        .collect();
    assert!(methods.contains(&"session.event"));
    assert!(methods.contains(&"session.status"));
    let statuses: Vec<&str> = result
        .notifications
        .iter()
        .filter(|n| n["method"] == "session.status")
        .filter_map(|n| n["params"]["status"].as_str())
        .collect();
    assert!(statuses.contains(&"running"));
    assert!(statuses.contains(&"idle"));
    let events: Vec<&Value> = result
        .notifications
        .iter()
        .filter(|n| n["method"] == "session.event")
        .map(|n| &n["params"]["event"])
        .collect();
    assert!(events.iter().any(|e| e["type"] == "assistant/message"));
    assert!(events.iter().any(|e| e["type"] == "tool/call"));

    // Low-level session/prompt returns a message receipt immediately.
    let receipt = client
        .session_prompt(
            "sdk-session-1",
            json!([{"type": "text", "text": "Reply with exactly: SDK snapshot OK"}]),
            Some("UTC"),
        )
        .await
        .unwrap();
    assert!(receipt["messageId"].as_str().unwrap().starts_with("message-"));
    client.session_wait("sdk-session-1").await.unwrap();

    // Unknown method / invalid timeZone return JSON-RPC errors.
    let err = client.request("does/not/exist", json!({})).await.unwrap_err();
    assert_eq!(err.code, "RPC_-32601");
    let err = client
        .session_prompt(
            "sdk-session-bad-zone",
            json!([{"type": "text", "text": "hi"}]),
            Some("+00:00"),
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("timeZone"), "err: {}", err.message);
    // Unknown session wait errors rather than creating.
    let err = client.session_wait("nope").await.unwrap_err();
    assert!(err.message.contains("unknown SDK session"), "{}", err.message);

    client.shutdown().await.unwrap();
    let status = client.wait_exit().await;
    assert_eq!(status.and_then(|s| s.code()), Some(0));
}

#[tokio::test]
async fn sdk_commands_permission_plan_and_state_only() {
    let mock = spawn_mock(Scenario::Text("planned answer".into())).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut client = spawn_sdk(home.path(), cwd.path(), &mock.base_url);
    client
        .initialize(
            cwd.path().to_str().unwrap(),
            "deepseek-official",
            "deepseek-flash",
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    let res = client.run("sdk-cmd", "/permission read-only", None).await.unwrap();
    assert!(res.final_response.contains("read-only"), "{}", res.final_response);
    assert_eq!(res.finish_reason.as_deref(), Some("completed"));
    let res = client.run("sdk-cmd", "/plan inspect the workspace", None).await.unwrap();
    assert_eq!(res.final_response, "planned answer");
    assert_eq!(res.finish_reason.as_deref(), Some("completed"));
    let res = client.run("sdk-cmd", "/plan off", None).await.unwrap();
    assert!(res.final_response.contains("inactive"), "{}", res.final_response);
    // Ordinary message after /plan off still works.
    let res = client.run("sdk-cmd", "hello", None).await.unwrap();
    assert_eq!(res.final_response, "planned answer");
    // Low-level /compact command through session/query.
    let q = client
        .session_query(
            "sdk-cmd",
            json!([{"type": "text", "text": "/compact"}]),
            None,
        )
        .await
        .unwrap();
    assert_eq!(q["kind"], "command");
    assert_eq!(q["execution"]["result"]["kind"], "success");
    let detail = client.request("session/wait", json!({"sessionId": "sdk-cmd"})).await;
    assert!(detail.is_ok());
    // Verify durable permission/plan events in session log.
    let files = find_session_files(home.path().join("sessions").as_path());
    let log = std::fs::read_to_string(&files[0]).unwrap();
    assert!(log.contains("\"permission/preset\""));
    assert!(log.contains("\"preset\":\"read-only\""));
    assert!(log.contains("\"plan/mode\""));
    let _ = client.shutdown().await;
    let _ = client.wait_exit().await;
}

#[tokio::test]
async fn sdk_goal_command_runs_automatic_rounds() {
    let mock = spawn_mock(Scenario::Goal).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut client = spawn_sdk(home.path(), cwd.path(), &mock.base_url);
    client
        .initialize(
            cwd.path().to_str().unwrap(),
            "deepseek-official",
            "deepseek-flash",
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    let res = client.run("sdk-goal", "/goal Verify goal rounds", None).await.unwrap();
    assert_eq!(res.final_response, "GOAL CLOSING DONE");
    assert_eq!(res.finish_reason.as_deref(), Some("completed"));
    let log = std::fs::read_to_string(&find_session_files(home.path().join("sessions").as_path())[0]).unwrap();
    assert!(log.contains("\"operation\":\"create\""));
    assert!(log.contains("\"operation\":\"complete\""));
    let _ = client.shutdown().await;
    let _ = client.wait_exit().await;
}

#[tokio::test]
async fn sdk_user_question_bridge_answers_tool() {
    let mock = spawn_mock(Scenario::Question).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut client = spawn_sdk(home.path(), cwd.path(), &mock.base_url);
    client.set_question_answer(json!({
        "answers": [{"id": "q1", "selected": ["A"], "custom": ""}]
    }));
    client
        .initialize(
            cwd.path().to_str().unwrap(),
            "deepseek-official",
            "deepseek-flash",
            None,
            None,
            false,
            true,
        )
        .await
        .unwrap();
    let res = client.run("sdk-question", "ask me something", None).await.unwrap();
    assert!(res.final_response.contains("ANSWERED:"), "{}", res.final_response);
    assert!(res.final_response.contains("- q1: selected=[A]"), "{}", res.final_response);
    let _ = client.shutdown().await;
    let _ = client.wait_exit().await;
}

#[tokio::test]
async fn sdk_resume_persisted_session_and_working_directory() {
    let mock = spawn_mock(Scenario::Text("first answer".into())).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    {
        let mut client = spawn_sdk(home.path(), cwd.path(), &mock.base_url);
        client
            .initialize(
                cwd.path().to_str().unwrap(),
                "deepseek-official",
                "deepseek-flash",
                None,
                None,
                false,
                false,
            )
            .await
            .unwrap();
        let res = client.run("sdk-resume", "remember me", None).await.unwrap();
        assert_eq!(res.final_response, "first answer");
        let got = client.working_directory_get("sdk-resume").await.unwrap();
        assert_eq!(got, std::fs::canonicalize(cwd.path()).unwrap().to_string_lossy());
        let sub = cwd.path().join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        let new_cwd = client.working_directory_set("sdk-resume", "subdir").await.unwrap();
        assert_eq!(new_cwd, std::fs::canonicalize(&sub).unwrap().to_string_lossy());
        let missing = client.working_directory_set("sdk-resume", "missing-dir").await;
        assert!(missing.is_err());
        client.shutdown().await.unwrap();
        let _ = client.wait_exit().await;
    }
    // New runtime process: resume restores persisted history and continues.
    let mock2 = spawn_mock(Scenario::Text("second answer".into())).await;
    {
        let mut client = spawn_sdk(home.path(), cwd.path(), &mock2.base_url);
        client
            .initialize(
                cwd.path().to_str().unwrap(),
                "deepseek-official",
                "deepseek-flash",
                None,
                None,
                false,
                false,
            )
            .await
            .unwrap();
        client.session_resume("sdk-resume", None).await.unwrap();
        client.session_wait("sdk-resume").await.unwrap();
        let res = client.run("sdk-resume", "continue", None).await.unwrap();
        assert_eq!(res.final_response, "second answer");
        // The resumed request history must include the earlier conversation.
        let req = &mock2.state.requests.lock().unwrap()[0];
        let joined = serde_json::to_string(req).unwrap();
        assert!(joined.contains("remember me"), "resumed history missing: {joined}");
        // Missing resume fails without creating a replacement.
        let err = client.session_resume("missing-session", None).await.unwrap_err();
        assert!(err.message.contains("not found"), "{}", err.message);
        client.shutdown().await.unwrap();
        let _ = client.wait_exit().await;
    }
    // Invalid maxTokens / effort are rejected at initialize.
    let mock3 = spawn_mock(Scenario::Text("x".into())).await;
    let client = spawn_sdk(home.path(), cwd.path(), &mock3.base_url);
    let err = client
        .initialize(
            cwd.path().to_str().unwrap(),
            "deepseek-official",
            "deepseek-flash",
            Some("ultra"),
            None,
            false,
            false,
        )
        .await
        .unwrap_err();
    assert!(err.message.contains("reasoning effort"), "{}", err.message);
    drop(client);
}

#[tokio::test]
async fn sdk_client_binary_runs_prompt() {
    // Exercise the dsh-sdk-client binary as an out-of-process consumer.
    let mock = spawn_mock(Scenario::Text("binary answer".into())).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let sdk_client_bin = std::path::Path::new(env!("CARGO_BIN_EXE_dsh"))
        .parent()
        .unwrap()
        .join("dsh-sdk-client");
    assert!(sdk_client_bin.exists(), "dsh-sdk-client binary missing at {sdk_client_bin:?}; run cargo build --workspace");
    let out = tokio::process::Command::new(&sdk_client_bin)
        .args([
            "--dsh-bin",
            dsh_bin().to_str().unwrap(),
            "--dsh-home",
            home.path().to_str().unwrap(),
            "--cwd",
            cwd.path().to_str().unwrap(),
            "--session-id",
            "bin-session",
            "--prompt",
            "hello",
        ])
        .env("DEEPSEEK_API_KEY", "test-key")
        .env("DEEPSEEK_BASE_URL", &mock.base_url)
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "stdout: {} stderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["finalResponse"], "binary answer");
    assert_eq!(v["sessionId"], "bin-session");
    let _ = Duration::from_secs(1);
}

#[tokio::test]
async fn sdk_compact_command_summarizes_earlier_history() {
    let mock = spawn_mock(Scenario::Compact).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    // Configure compaction retention via the profile patch layer.
    std::fs::create_dir_all(home.path().join("profiles/sdk")).unwrap();
    std::fs::write(
        home.path().join("profiles/sdk/cordis.patch.yml"),
        "- id: compaction-basic\n  config:\n    enabled: true\n    keepTailMessages: 2\n",
    )
    .unwrap();
    let mut client = spawn_sdk(home.path(), cwd.path(), &mock.base_url);
    client
        .initialize(
            cwd.path().to_str().unwrap(),
            "deepseek-official",
            "deepseek-flash",
            None,
            None,
            false,
            false,
        )
        .await
        .unwrap();
    let first = client.run("sdk-compact", "first question", None).await.unwrap();
    assert_eq!(first.final_response, "plain answer");
    let compact = client.run("sdk-compact", "/compact", None).await.unwrap();
    assert!(
        compact.final_response.contains("Compacted"),
        "compact result: {}",
        compact.final_response
    );
    let log = std::fs::read_to_string(&find_session_files(home.path().join("sessions").as_path())[0]).unwrap();
    assert!(log.contains("\"compaction/start\""));
    assert!(log.contains("\"compaction/summary\""));
    assert!(log.contains("\"compact-checkpoint\""));
    assert!(log.contains("\"op\":\"replace\""));
    let second = client.run("sdk-compact", "second question", None).await.unwrap();
    assert_eq!(second.final_response, "plain answer");
    let req = mock.state.requests.lock().unwrap().last().cloned().unwrap();
    let joined = serde_json::to_string(&req).unwrap();
    assert!(joined.contains("Earlier checkpoint retained"), "summary missing from replay: {joined}");
    let _ = client.shutdown().await;
    let _ = client.wait_exit().await;
}

#[tokio::test]
async fn sdk_plan_command_exit_plan_mode_via_client_question() {
    let mock = spawn_mock(Scenario::Plan).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut client = spawn_sdk(home.path(), cwd.path(), &mock.base_url);
    client.set_question_answer(json!({
        "answers": [{"id": "plan-review", "selected": ["Approve plan"], "custom": ""}]
    }));
    client
        .initialize(
            cwd.path().to_str().unwrap(),
            "deepseek-official",
            "deepseek-flash",
            None,
            None,
            false,
            true,
        )
        .await
        .unwrap();
    let res = client.run("sdk-plan", "/plan make a plan", None).await.unwrap();
    assert_eq!(res.final_response, "PLAN EXECUTED");
    assert_eq!(res.finish_reason.as_deref(), Some("completed"));
    let log = std::fs::read_to_string(&find_session_files(home.path().join("sessions").as_path())[0]).unwrap();
    assert!(log.contains("\"plan/mode\""));
    assert!(log.contains("\"active\":true"));
    assert!(log.contains("\"active\":false"));
    let _ = client.shutdown().await;
    let _ = client.wait_exit().await;
}
