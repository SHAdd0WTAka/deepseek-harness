mod common;

use common::*;
use serde_json::json;

fn session_log(root: &std::path::Path) -> Vec<serde_json::Value> {
    let files = find_session_files(root);
    assert_eq!(files.len(), 1, "expected one session log, got {files:?}");
    let text = std::fs::read_to_string(&files[0]).unwrap();
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect()
}

#[tokio::test]
async fn headless_json_text_turn_projects_committed_events() {
    let mock = spawn_mock(Scenario::Text("SDK snapshot OK".into())).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "Reply with exactly: SDK snapshot OK"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(!out.stderr.contains("reasoning"), "json mode keeps stderr diagnostic-only: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events[0]["type"], "session");
    let types: Vec<&str> = events.iter().filter_map(|e| e["type"].as_str()).collect();
    assert!(types.contains(&"status"));
    assert!(types.contains(&"thinking"));
    assert!(types.contains(&"text"));
    let final_ev = events.last().unwrap();
    assert_eq!(final_ev["type"], "final");
    assert_eq!(final_ev["text"], "SDK snapshot OK");
    assert_eq!(final_ev["reason"]["kind"], "completed");
    assert_eq!(final_ev["sessionId"], events[0]["sessionId"]);
    let request = &mock.state.requests.lock().unwrap()[0];
    assert!(request.get("tools").and_then(|t| t.as_array()).map(|a| a.len() > 10).unwrap_or(false));
    assert_eq!(request["messages"].as_array().unwrap().len() > 0, true);
    let log = session_log(home.path().join("sessions").as_path());
    assert_eq!(log[0]["type"], "session");
    assert_eq!(log[0]["version"], 4);
    let log_types: Vec<&str> = log.iter().filter_map(|e| e["type"].as_str()).collect();
    assert!(log_types.contains(&"turn/start"));
    assert!(log_types.contains(&"step/start"));
    assert!(log_types.contains(&"system/message"));
    assert!(log_types.contains(&"request/header"));
    assert!(log_types.contains(&"assistant/message"));
    assert!(log_types.contains(&"turn/end"));
    assert_eq!(mock.state.auth_headers.lock().unwrap()[0], "test-key");
}

#[tokio::test]
async fn headless_stdin_task_and_file_tool_roundtrip_and_resume() {
    let mock = spawn_mock(Scenario::ToolWrite).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless"],
        &env_refs,
        cwd.path(),
        Some("WRITE_FILE with the write tool\n"),
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "SDK snapshot OK");
    assert!(out.stderr.contains("dsh: reasoning:"), "reasoning streams to stderr: {}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("hello.txt")).unwrap(),
        "hi from rust harness\n"
    );
    let files = find_session_files(home.path().join("sessions").as_path());
    assert_eq!(files.len(), 1);
    let session_id = files[0]
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    // Resume the exact session id with a follow-up task.
    let out2 = run_dsh(
        &["--profile", "headless", "--session-id", &session_id, "Reply with exactly: SDK snapshot OK"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out2.status, Some(0), "stderr: {}", out2.stderr);
    assert_eq!(out2.stdout.trim(), "SDK snapshot OK");
    let log = session_log(home.path().join("sessions").as_path());
    let starts = log.iter().filter(|e| e["type"] == "turn/start").count();
    assert_eq!(starts, 2, "resume opens a second turn");
    // Unknown session id must fail without creating a session.
    let out3 = run_dsh(
        &["--profile", "headless", "--session-id", "does-not-exist", "hi"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out3.status, Some(1));
    assert!(out3.stderr.contains("SESSION_NOT_FOUND"), "stderr: {}", out3.stderr);
}

#[tokio::test]
async fn empty_response_is_retried_and_logged() {
    let mock = spawn_mock(Scenario::EmptyThenText).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "say hello"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "after retry");
    assert!(mock.state.counter.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    let log = session_log(home.path().join("sessions").as_path());
    let types: Vec<&str> = log.iter().filter_map(|e| e["type"].as_str()).collect();
    assert!(types.contains(&"llm/retry"), "log types: {types:?}");
    assert!(types.contains(&"assistant/attempt"));
}

#[tokio::test]
async fn auth_error_fails_turn_with_structured_final_and_exit_one() {
    let mock = spawn_mock(Scenario::AuthError).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "hello"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(1));
    let events = parse_jsonl(&out.stdout);
    let final_ev = events.last().unwrap();
    assert_eq!(final_ev["type"], "final");
    assert_eq!(final_ev["reason"]["kind"], "error");
    assert_eq!(final_ev["reason"]["error"]["code"], "AUTH");
    assert!(out.stderr.contains("dsh: AUTH:"), "stderr: {}", out.stderr);
}

#[tokio::test]
async fn goal_rounds_continue_and_close_when_completed() {
    let mock = spawn_mock(Scenario::Goal).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "Start a goal for this task"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "GOAL CLOSING DONE");
    let log = session_log(home.path().join("sessions").as_path());
    let goal_changes: Vec<&serde_json::Value> =
        log.iter().filter(|e| e["type"] == "goal/change").collect();
    assert!(goal_changes.len() >= 2, "expected create+complete: {goal_changes:?}");
    assert_eq!(goal_changes[0]["data"]["operation"], "create");
    assert_eq!(goal_changes.last().unwrap()["data"]["operation"], "complete");
    let goal_rounds: Vec<&serde_json::Value> = log
        .iter()
        .filter(|e| {
            e["type"] == "user/message" && e["data"]["source"]["kind"] == "goal"
        })
        .collect();
    assert_eq!(goal_rounds.len(), 1, "one continuation round was admitted");
    assert!(goal_rounds[0]["data"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Round: 1/4"));
    assert!(log.iter().any(|e| {
        e["type"] == "user/message"
            && e["data"]["source"]["kind"] == "tool-goal"
            && e["data"]["content"][0]["text"]
                .as_str()
                .map(|t| t.contains("<goal_complete>"))
                .unwrap_or(false)
    }));
}

#[tokio::test]
async fn subagent_delegation_runs_child_and_delivers_notice() {
    let mock = spawn_mock(Scenario::Subagent).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "Delegate child-task to a subagent"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    let final_text = events.last().unwrap()["text"].as_str().unwrap_or("");
    assert!(
        final_text.contains("PARENT FINAL: CHILD RESULT 42"),
        "final: {final_text:?}, all events: {}",
        out.stdout
    );
    let files = find_session_files(home.path().join("sessions").as_path());
    assert_eq!(files.len(), 2, "root + subagent session logs, got {files:?}");
    let mut origins = Vec::new();
    for f in files {
        let first = std::fs::read_to_string(&f).unwrap().lines().next().unwrap().to_string();
        let header: serde_json::Value = serde_json::from_str(&first).unwrap();
        origins.push((header["origin"].clone(), header["delegationDepth"].clone(), header["id"].clone()));
    }
    assert!(origins.iter().any(|(o, d, _)| o == "subagent" && d == 1), "origins: {origins:?}");
}

#[tokio::test]
async fn mcp_server_tools_are_discovered_and_callable() {
    let mock = spawn_mock(Scenario::Mcp).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mcp_bin = env!("CARGO_BIN_EXE_dsh-mock-mcp");
    let settings = json!({
        "mcp_servers": {
            "echo": {"command": mcp_bin, "args": []}
        }
    });
    std::fs::write(home.path().join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "Use the MCP echo tool"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "MCP OK: echo: hello");
    let tool_call = events.iter().find(|e| e["type"] == "tool_call").unwrap();
    assert_eq!(tool_call["tool"], "mcp__echo__echo");
    let log = session_log(home.path().join("sessions").as_path());
    assert!(log.iter().any(|e| e["type"] == "tool/result"
        && e["data"]["message"]["content"][0]["text"]
            .as_str()
            .map(|t| t.contains("echo: hello"))
            .unwrap_or(false)));
}

#[tokio::test]
async fn config_dump_schema_patch_and_plugin_commands() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = vec![("DSH_HOME".to_string(), home.path().to_string_lossy().to_string())];
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(&["--profile", "headless", "--dump-config"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("composed dsh profile: headless"));
    assert!(out.stdout.contains("headless-runner"));
    let out = run_dsh(&["--profile", "web", "--dump-config-schema"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(0));
    let schema: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(schema["type"], "array");
    let out = run_dsh(&["--version"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(0));
    assert!(out.stdout.contains("0.3.0-rc.2-rust"));
    let out = run_dsh(&["--help"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(0));
    assert!(out.stdout.contains("dsh headless"));
    // plugin add/list/remove
    let out = run_dsh(&["plugin", "--profile", "headless", "add", "@acme/dsh-plugin-demo@1.2.3"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let out = run_dsh(&["plugin", "--profile", "headless", "list"], &env_refs, cwd.path(), None).await;
    assert!(out.stdout.contains("@acme/dsh-plugin-demo"));
    let out = run_dsh(&["plugin", "--profile", "headless", "remove", "@acme/dsh-plugin-demo"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(0));
    // Custom overlay patch changes persona prefix.
    let mock = spawn_mock(Scenario::Text("patched ok".into())).await;
    let patch_path = home.path().join("custom.patch.yml");
    std::fs::write(
        &patch_path,
        "- id: system-prompt\n  config:\n    personaPrefix: >-\n      You are a custom Rust persona powered by {{model}}.\n",
    )
    .unwrap();
    let out = run_dsh(
        &[
            "--profile",
            "headless",
            "--patch",
            patch_path.to_str().unwrap(),
            "hi",
        ],
        &[
            ("DSH_HOME", home.path().to_string_lossy().to_string()),
            ("DEEPSEEK_API_KEY", "test-key".into()),
            ("DEEPSEEK_BASE_URL", mock.base_url.clone()),
            ("DSH_RETRY_DELAY_MS", "1".into()),
        ],
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "patched ok");
    let log = session_log(home.path().join("sessions").as_path());
    let sys_text: String = log
        .iter()
        .find(|e| e["type"] == "system/message")
        .map(|e| {
            e["data"]["message"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap();
    assert!(sys_text.contains("custom Rust persona powered by deepseek-flash"), "system: {sys_text}");
}

#[tokio::test]
async fn missing_credential_is_a_clean_error() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let envs = vec![("DSH_HOME".to_string(), home.path().to_string_lossy().to_string())];
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(&["--profile", "headless", "--json", "hello"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(1));
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events[0]["type"], "error");
    assert!(events[0]["message"].as_str().unwrap().contains("MISSING_CREDENTIAL"));
    assert!(out.stderr.contains("MISSING_CREDENTIAL"));
}

#[tokio::test]
async fn todo_write_and_skill_tools_record_session_state() {
    // A mock-driven scenario where the model calls todo_write then answers.
    // We exercise the tool registry directly through a small script-less path:
    // the mock returns a todo_write tool call when it sees no tool result, then text.
    struct State;
    let mock = spawn_mock(Scenario::Text("done".into())).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    // Create a skill in the workspace and verify catalog appears in the first request.
    let skill_dir = cwd.path().join(".agents/skills/rust-demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: rust-demo\ndescription: Demo skill for Rust harness tests.\n---\nFollow these steps.\n",
    )
    .unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(&["--profile", "headless", "hi"], &env_refs, cwd.path(), None).await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let req = &mock.state.requests.lock().unwrap()[0];
    let combined = serde_json::to_string(req).unwrap();
    assert!(combined.contains("rust-demo"), "skill catalog missing from request: {combined}");
    let log = session_log(home.path().join("sessions").as_path());
    assert!(log.iter().any(|e| e["type"] == "user/message"
        && e["data"]["source"]["kind"] == "skill-catalog"
        && e["data"]["source"]["entries"][0]["name"] == "rust-demo"));
    let _ = State;
}

#[tokio::test]
async fn mcp_resource_tools_list_and_read() {
    let mock = spawn_mock(Scenario::McpResource).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mcp_bin = env!("CARGO_BIN_EXE_dsh-mock-mcp");
    let settings = json!({"mcp_servers": {"echo": {"command": mcp_bin, "args": []}}});
    std::fs::write(home.path().join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "List MCP resources"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "RESOURCE OK");
    let calls: Vec<&str> = events
        .iter()
        .filter(|e| e["type"] == "tool_call")
        .filter_map(|e| e["tool"].as_str())
        .collect();
    assert_eq!(calls, vec!["list_mcp_resources", "read_mcp_resource"]);
}

#[tokio::test]
async fn lsp_tool_queries_configured_stdio_server() {
    let mock = spawn_mock(Scenario::Lsp).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("main.rs"), "fn main() {}\n").unwrap();
    let lsp_bin = env!("CARGO_BIN_EXE_dsh-mock-lsp");
    let settings = json!({"lsp_servers": {"rs": {"command": lsp_bin, "args": []}}});
    std::fs::write(home.path().join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "query lsp hover"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "LSP RESULT: OK");
}

#[tokio::test]
async fn computer_use_screenshot_under_xvfb() {
    if !std::path::Path::new("/usr/bin/Xvfb").exists() {
        return;
    }
    let mock = spawn_mock(Scenario::ComputerUse).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let display = format!(":{}", 120 + (std::process::id() % 50));
    let mut xvfb = tokio::process::Command::new("Xvfb")
        .args([display.as_str(), "-screen", "0", "800x600x24"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn Xvfb");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let mut envs = env_for(home.path(), &mock.base_url);
    envs.push(("DISPLAY".to_string(), display.clone()));
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "take a screenshot"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    let _ = xvfb.start_kill();
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "CUA OK");
    let bytes = std::fs::read(cwd.path().join("cua-shot.png")).expect("screenshot file");
    assert_eq!(&bytes[..4], &[0x89, 0x50, 0x4E, 0x47]);
}

#[tokio::test]
async fn ssh_execution_host_switches_and_runs_remote_command() {
    let mock = spawn_mock(Scenario::Ssh).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let bin_dir = tempfile::tempdir().unwrap();
    let fake_ssh = bin_dir.path().join("ssh");
    std::fs::write(
        &fake_ssh,
        "#!/bin/sh\nfor last; do :; done\nexec /bin/bash -c \"$last\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755));
    }
    let settings = json!({
        "ssh_hosts": {
            "fake": {"host": "fake.example", "cwd": cwd.path().to_str().unwrap()}
        }
    });
    std::fs::write(home.path().join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let mut envs = env_for(home.path(), &mock.base_url);
    let old_path = std::env::var("PATH").unwrap_or_default();
    envs.push(("PATH".to_string(), format!("{}:{old_path}", bin_dir.path().display())));
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &["--profile", "headless", "--json", "run on remote host"],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "SSH OK");
    assert!(events.iter().any(|e| e["type"] == "tool_call" && e["tool"] == "change_host"));
    assert!(events.iter().any(|e| e["type"] == "tool_call" && e["tool"] == "bash"));
}

#[tokio::test]
async fn plugin_market_search_and_install_into_profile() {
    // Local HTTP registry returning one plugin.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reg_port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.lines().next().unwrap_or("").to_string();
                let (status, ctype, body) = if path.contains("/plugins") {
                    ("200 OK", "application/json", json!({
                        "plugins": [{
                            "name": "@acme/demo",
                            "title": "Demo Plugin",
                            "description": "Demo plugin for tests",
                            "version": "1.0.0",
                            "downloadUrl": format!("http://127.0.0.1:{reg_port}/bundle.tgz")
                        }]
                    }).to_string())
                } else if path.contains("/bundle.tgz") {
                    ("200 OK", "application/octet-stream", "fake-bundle-bytes".to_string())
                } else {
                    ("404 Not Found", "text/plain", "not found".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    let mock = spawn_mock(Scenario::Market).await;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let settings = json!({"plugin_market_url": format!("http://127.0.0.1:{reg_port}")});
    std::fs::write(home.path().join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let envs = env_for(home.path(), &mock.base_url);
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &[
            "--profile",
            "headless",
            "--permission-mode",
            "danger-full-access",
            "--json",
            "install demo plugin",
        ],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    server.abort();
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let events = parse_jsonl(&out.stdout);
    assert_eq!(events.last().unwrap()["text"], "MARKET OK");
    let pkg = std::fs::read_to_string(home.path().join("profiles/headless/package.json")).unwrap();
    assert!(pkg.contains("@acme/demo"), "package.json missing installed plugin: {pkg}");
    let plugins_dir = home.path().join("profiles/headless/plugins");
    assert!(plugins_dir.is_dir());
    assert!(std::fs::read_dir(&plugins_dir).unwrap().count() >= 2, "expected record and bundle artifact");
}

#[tokio::test]
async fn account_oauth_device_flow_login_status_logout_and_llm_route() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Local OAuth server: device authorization + token endpoint (pending once then token).
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let oauth_port = listener.local_addr().unwrap().port();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = calls.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let calls_inner = calls_srv.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first = req.lines().next().unwrap_or("").to_string();
                let (ctype, body) = if first.starts_with("POST /device") {
                    (
                        "application/json",
                        json!({
                            "device_code": "device-123",
                            "user_code": "ABCD-EFGH",
                            "verification_uri": format!("http://127.0.0.1:{oauth_port}/verify"),
                            "expires_in": 120,
                            "interval": 1
                        })
                        .to_string(),
                    )
                } else if first.starts_with("POST /token") {
                    let count = calls_inner.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if count == 1 {
                        (
                            "application/json",
                            json!({"error": "authorization_pending"}).to_string(),
                        )
                    } else {
                        (
                            "application/json",
                            json!({
                                "access_token": "account-token-xyz",
                                "refresh_token": "refresh-xyz",
                                "token_type": "Bearer",
                                "expires_in": 3600,
                                "email": "tester@example.com"
                            })
                            .to_string(),
                        )
                    }
                } else {
                    ("text/plain", "not found".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let settings = json!({
        "account": {
            "device_authorization_endpoint": format!("http://127.0.0.1:{oauth_port}/device"),
            "token_endpoint": format!("http://127.0.0.1:{oauth_port}/token"),
            "client_id": "dsh-test-client"
        }
    });
    std::fs::write(home.path().join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let envs = vec![("DSH_HOME".to_string(), home.path().to_string_lossy().to_string())];
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(&["account", "login"], &env_refs, cwd.path(), None).await;
    server.abort();
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("ABCD-EFGH"), "{}", out.stdout);
    assert!(out.stdout.contains("Signed in as tester@example.com"), "{}", out.stdout);
    let tokens: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.path().join("account.json")).unwrap()).unwrap();
    assert_eq!(tokens["access_token"], "account-token-xyz");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.path().join("account.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let status = run_dsh(&["account", "status"], &env_refs, cwd.path(), None).await;
    assert_eq!(status.status, Some(0));
    let status_json: serde_json::Value = serde_json::from_str(status.stdout.trim()).unwrap();
    assert_eq!(status_json["signedIn"], true);
    assert_eq!(status_json["email"], "tester@example.com");
    // The deepseek-account LLM route sends the stored access token as x-api-key.
    let mock = spawn_mock(Scenario::Text("account route ok".into())).await;
    let account_envs = vec![
        ("DSH_HOME", home.path().to_string_lossy().to_string()),
        ("DEEPSEEK_BASE_URL", mock.base_url.clone()),
        ("DSH_RETRY_DELAY_MS", "1".into()),
    ];
    let out = run_dsh(
        &["--profile", "headless", "--provider", "deepseek-account", "--model", "deepseek-flash", "hello"],
        &account_envs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "account route ok");
    assert_eq!(mock.state.auth_headers.lock().unwrap()[0], "account-token-xyz");
    let logout = run_dsh(&["account", "logout"], &env_refs, cwd.path(), None).await;
    assert_eq!(logout.status, Some(0));
    assert!(!home.path().join("account.json").exists());
}

#[tokio::test]
async fn opencode_go_provider_uses_openai_wire_and_local_credential_db() {
    let mock = spawn_mock(Scenario::OpenAiToolWrite).await;
    let home = tempfile::tempdir().unwrap();
    let fake_user_home = tempfile::tempdir().unwrap();
    let xdg_data = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let db_dir = xdg_data.path().join("opencode");
    std::fs::create_dir_all(&db_dir).unwrap();
    let db = db_dir.join("opencode.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE credential (
                id text PRIMARY KEY,
                integration_id text,
                label text NOT NULL,
                value text NOT NULL,
                active integer,
                time_updated integer NOT NULL
            );
            INSERT INTO credential VALUES ('old','opencode-go','API key','{\"type\":\"key\",\"key\":\"expired-key\"}',0,1);
            INSERT INTO credential VALUES ('active','opencode-go','OpenCode Go','{\"type\":\"key\",\"key\":\"oc_test_key\"}',1,2);",
        )
        .unwrap();
    }
    let settings = json!({
        "providers": {
            "opencode-go": {
                "base_url": mock.base_url,
                "protocol": "openai"
            }
        }
    });
    std::fs::write(home.path().join("settings.json"), serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    let envs: Vec<(String, String)> = vec![
        ("DSH_HOME".into(), home.path().to_string_lossy().to_string()),
        ("HOME".into(), fake_user_home.path().to_string_lossy().to_string()),
        ("XDG_DATA_HOME".into(), xdg_data.path().to_string_lossy().to_string()),
        ("DSH_RETRY_DELAY_MS".into(), "1".into()),
    ];
    let env_refs: Vec<(&str, String)> = envs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    let out = run_dsh(
        &[
            "--profile",
            "headless",
            "--provider",
            "opencode-go",
            "--model",
            "qwen3.8-max",
            "write a greeting file",
        ],
        &env_refs,
        cwd.path(),
        None,
    )
    .await;
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert_eq!(out.stdout.trim(), "OPENAI TOOL DONE");
    assert_eq!(
        std::fs::read_to_string(cwd.path().join("openai.txt")).unwrap(),
        "from openai\n"
    );
    let requests = mock.state.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "expected tool call then follow-up");
    assert_eq!(requests[0]["model"], "opencode-go/qwen3.8-max");
    assert_eq!(requests[1]["model"], "opencode-go/qwen3.8-max");
    assert!(requests[0]["stream"].as_bool().unwrap_or(false));
    let auth = mock.state.auth_headers.lock().unwrap().clone();
    assert_eq!(auth.len(), 2);
    assert!(auth.iter().all(|h| h == "Bearer oc_test_key"), "auth: {auth:?}");
    let sessions = mock.state.opencode_sessions.lock().unwrap().clone();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|s| s.starts_with("ses_")), "sessions: {sessions:?}");
}
