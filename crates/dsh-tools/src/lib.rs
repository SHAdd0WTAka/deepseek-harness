//! Model-facing tool suite and tool runtime services: registry/execution
//! pipeline, shell + jobs, filesystem, search, web, MCP resource bridges,
//! subagents, goals, plans, skills, terminals, and session query tools.

pub mod browser_tools;
pub mod computer_tools;
pub mod document_tools;
pub mod fs_tools;
pub mod host_tools;
pub mod im_tools;
pub mod jobs;
pub mod lsp_tools;
pub mod market_tools;
pub mod misc_tools;
pub mod questions;
pub mod registry;
pub mod sandbox;
pub mod schedule_tools;
pub mod search_tools;
pub mod shell_tools;
pub mod skills;
pub mod subagent_tools;
pub mod terminal_tools;
pub mod terminals;
pub mod web_tools;
pub mod workflow;

use std::sync::Arc;

use dsh_config::RuntimeConfig;
use dsh_mcp::McpManager;
use dsh_session::SessionStore;

pub use jobs::{JobInfo, JobManager, JobStatus, StartJobOptions};
pub use questions::{ApprovalBroker, ApprovalHandler, ApprovalOutcome, QuestionBroker, QuestionHandler};
pub use registry::ToolRegistry;
pub use schedule_tools::{ScheduleStore, ScheduleTask};
pub use skills::{SkillCatalog, SkillInfo};
pub use terminals::{TerminalInfo, TerminalManager};

/// Shared runtime services and cross-tool state owned by one harness process.
#[derive(Clone)]
pub struct ToolRuntime {
    pub jobs: JobManager,
    pub questions: QuestionBroker,
    pub approvals: ApprovalBroker,
    pub skills: SkillCatalog,
    pub session_store: SessionStore,
    pub mcp: McpManager,
    pub terminals: TerminalManager,
    pub schedules: ScheduleStore,
    pub computer: dsh_computer_use::ComputerUse,
    pub browser: Arc<tokio::sync::Mutex<Option<Arc<dsh_browser::BrowserSession>>>>,
    pub ssh_hosts: std::collections::BTreeMap<String, dsh_ssh::SshHost>,
    pub im: dsh_connectors::ImService,
    pub market: Option<dsh_market::MarketClient>,
    pub profile: String,
}

impl ToolRuntime {
    pub fn from_config(cfg: &RuntimeConfig) -> Self {
        let spill = dsh_config::dsh_home().join("spill");
        let _ = std::fs::create_dir_all(&spill);
        Self {
            jobs: JobManager::new(spill),
            questions: QuestionBroker::new(),
            approvals: ApprovalBroker::new(),
            skills: SkillCatalog::new(cfg.skill_roots.clone()),
            session_store: SessionStore::new(dsh_config::sessions_root()),
            mcp: McpManager::new(),
            terminals: TerminalManager::new(),
            schedules: ScheduleStore::new(dsh_config::dsh_home().join("schedules.json")),
            computer: dsh_computer_use::ComputerUse,
            browser: Arc::new(tokio::sync::Mutex::new(None)),
            ssh_hosts: dsh_config::load_settings()
                .ssh_hosts
                .iter()
                .map(|(name, cfg)| (name.clone(), dsh_ssh::SshHost::new(name, cfg)))
                .collect(),
            im: dsh_connectors::ImService::new(
                dsh_config::load_settings().im_connectors,
                dsh_config::dsh_home().join("im"),
            ),
            market: {
                let settings = dsh_config::load_settings();
                let url = settings
                    .plugin_market_url
                    .or_else(|| std::env::var("DSH_PLUGIN_MARKET_URL").ok())
                    .filter(|u| !u.trim().is_empty());
                url.and_then(|u| dsh_market::MarketClient::new(&u).ok())
            },
            profile: cfg.profile.clone(),
        }
    }

    pub fn shutdown(&self) {
        self.jobs.shutdown();
        self.terminals.shutdown();
        self.mcp.shutdown_all();
    }
}

pub fn mcp_truncate_label(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{truncated}…")
}

/// Register every built-in tool of the base composition.
pub fn register_builtin_tools(registry: &ToolRegistry, runtime: &ToolRuntime) {
    registry.register(Arc::new(shell_tools::BashTool));
    registry.register(Arc::new(shell_tools::JobListTool));
    registry.register(Arc::new(shell_tools::JobOutputTool));
    registry.register(Arc::new(shell_tools::JobKillTool));
    registry.register(Arc::new(fs_tools::ReadTool));
    registry.register(Arc::new(fs_tools::WriteTool));
    registry.register(Arc::new(fs_tools::EditTool));
    registry.register(Arc::new(fs_tools::ApplyPatchTool));
    registry.register(Arc::new(fs_tools::ReadImageTool));
    registry.register(Arc::new(search_tools::GlobTool));
    registry.register(Arc::new(search_tools::GrepTool));
    registry.register(Arc::new(web_tools::WebFetchTool));
    registry.register(Arc::new(web_tools::WebSearchTool));
    registry.register(Arc::new(misc_tools::TodoWriteTool));
    registry.register(Arc::new(misc_tools::CreateGoalTool));
    registry.register(Arc::new(misc_tools::GetGoalTool));
    registry.register(Arc::new(misc_tools::UpdateGoalTool));
    registry.register(Arc::new(misc_tools::ExitPlanModeTool));
    registry.register(Arc::new(misc_tools::SkillTool));
    registry.register(Arc::new(misc_tools::AskUserQuestionTool));
    registry.register(Arc::new(misc_tools::PresentTool));
    registry.register(Arc::new(misc_tools::ListSessionTool));
    registry.register(Arc::new(misc_tools::ListWorkspaceTool));
    registry.register(Arc::new(misc_tools::SessionEventReadTool));
    registry.register(Arc::new(misc_tools::SessionEventSearchTool));
    registry.register(Arc::new(misc_tools::SessionSearchTool));
    registry.register(Arc::new(misc_tools::ListMcpResourcesTool));
    registry.register(Arc::new(misc_tools::ListMcpResourceTemplatesTool));
    registry.register(Arc::new(misc_tools::ReadMcpResourceTool));
    registry.register(Arc::new(misc_tools::PluginManagerTool));
    registry.register(Arc::new(misc_tools::CordisInspectTool));
    registry.register(Arc::new(misc_tools::LoadWorkspaceDependenciesTool));
    registry.register(Arc::new(market_tools::PluginMarketTool));
    registry.register(Arc::new(document_tools::DocumentConvertTool));
    registry.register(Arc::new(document_tools::DocumentRecalculateTool));
    registry.register(Arc::new(document_tools::DocumentRenderTool));
    registry.register(Arc::new(workflow::WorkflowTool));
    registry.register(Arc::new(workflow::RunCodeTool));
    registry.register(Arc::new(schedule_tools::ScheduleCreateTool));
    registry.register(Arc::new(schedule_tools::ScheduleListTool));
    registry.register(Arc::new(schedule_tools::ScheduleViewTool));
    registry.register(Arc::new(schedule_tools::ScheduleEditTool));
    registry.register(Arc::new(lsp_tools::LspTool));
    registry.register(Arc::new(computer_tools::CuaScreenshotTool));
    registry.register(Arc::new(computer_tools::CuaClickTool));
    registry.register(Arc::new(computer_tools::CuaMoveTool));
    registry.register(Arc::new(computer_tools::CuaTypeTool));
    registry.register(Arc::new(computer_tools::CuaKeyTool));
    registry.register(Arc::new(computer_tools::CuaScrollTool));
    registry.register(Arc::new(computer_tools::CuaWindowsTool));
    registry.register(Arc::new(host_tools::ListHostTool));
    registry.register(Arc::new(host_tools::ChangeHostTool));
    registry.register(Arc::new(im_tools::ImSendTool));
    registry.register(Arc::new(im_tools::ImReplyTool));
    registry.register(Arc::new(im_tools::ImHistoryTool));
    registry.register(Arc::new(im_tools::ImReadTool));
    registry.register(Arc::new(im_tools::ImMembersTool));
    registry.register(Arc::new(im_tools::ImSendFileTool));
    registry.register(Arc::new(im_tools::ImReadFileTool));
    registry.register(Arc::new(im_tools::ImReadImageTool));
    registry.register(Arc::new(browser_tools::BrowserNavigateTool));
    registry.register(Arc::new(browser_tools::BrowserEvaluateTool));
    registry.register(Arc::new(browser_tools::BrowserScreenshotTool));
    registry.register(Arc::new(browser_tools::BrowserTabsTool));
    registry.register(Arc::new(browser_tools::StagehandNavigateTool));
    registry.register(Arc::new(browser_tools::StagehandScreenshotTool));
    registry.register(Arc::new(browser_tools::StagehandObserveTool));
    registry.register(Arc::new(browser_tools::StagehandExtractTool));
    registry.register(Arc::new(browser_tools::StagehandActTool));
    registry.register(Arc::new(browser_tools::StagehandTabsTool));
    registry.register(Arc::new(subagent_tools::SubagentTool));
    registry.register(Arc::new(subagent_tools::ListAgentsTool));
    registry.register(Arc::new(subagent_tools::SendMessageTool));
    registry.register(Arc::new(subagent_tools::WaitAgentTool));
    registry.register(Arc::new(subagent_tools::InterruptAgentTool));
    registry.register(Arc::new(terminal_tools::TerminalOpenTool));
    registry.register(Arc::new(terminal_tools::TerminalSendTool));
    registry.register(Arc::new(terminal_tools::TerminalReadTool));
    registry.register(Arc::new(terminal_tools::TerminalListTool));
    registry.register(Arc::new(terminal_tools::TerminalCloseTool));
    registry.register(Arc::new(terminal_tools::TerminalSignalTool));
    let _ = runtime;
}

/// Register discovered MCP tools from connected servers.
pub fn register_mcp_tools(registry: &ToolRegistry, runtime: &ToolRuntime) {
    for tool in runtime.mcp.tool_adapters() {
        registry.register(tool);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dsh_core::{ToolContext, CancelToken, EventBus};
    use serde_json::json;
    use std::sync::RwLock;

    fn test_ctx(root: &std::path::Path) -> ToolContext {
        let tmp_cfg = dsh_config::RuntimeConfig::for_profile("headless", root);
        let runtime = Arc::new(ToolRuntime::from_config(&tmp_cfg));
        ToolContext {
            session_id: "session-test".into(),
            agent_id: "agent-test".into(),
            agent_name: "lead".into(),
            agent_depth: 0,
            cwd: Arc::new(RwLock::new(root.to_path_buf())),
            workspace_root: root.to_path_buf(),
            cancel: CancelToken::new(),
            events: EventBus::new(),
            services: runtime,
            session: None,
            subagents: None,
            invoker: None,
            active_host: Arc::new(std::sync::Mutex::new("local".into())),
            permission_mode: "workspace-write".into(),
            approval_policy: "ask".into(),
            additional_writable_roots: vec![],
            model: "deepseek-flash".into(),
            provider: "deepseek-official".into(),
            model_supports_images: true,
        }
    }

    #[tokio::test]
    async fn fs_tools_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ctx = test_ctx(root);
        let reg = ToolRegistry::new();
        let rt = ToolRuntime::from_config(&dsh_config::RuntimeConfig::for_profile("headless", root));
        register_builtin_tools(&reg, &rt);
        let out = reg
            .execute("write", json!({"file_path": "a.txt", "content": "hello\nworld\n"}), &ctx, "c1")
            .await;
        assert!(out.is_error != Some(true), "write failed: {}", out.content);
        assert!(out.content.contains("Created file"));
        let out = reg.execute("read", json!({"file_path": "a.txt"}), &ctx, "c2").await;
        assert!(out.content.contains("1: hello"), "{}", out.content);
        assert!(out.content.contains("2: world"));
        let out = reg
            .execute("edit", json!({"file_path": "a.txt", "old_string": "world", "new_string": "rust"}), &ctx, "c3")
            .await;
        assert!(out.content.contains("updated successfully"), "{}", out.content);
        let out = reg.execute("read", json!({"file_path": "a.txt"}), &ctx, "c4").await;
        assert!(out.content.contains("2: rust"));
        let out = reg
            .execute("glob", json!({"pattern": "**/*.txt"}), &ctx, "c5")
            .await;
        assert!(out.content.contains("a.txt"), "{}", out.content);
        let out = reg
            .execute("grep", json!({"pattern": "rust", "include": "*.txt"}), &ctx, "c6")
            .await;
        assert!(out.content.contains("Line 2: rust"), "{}", out.content);
    }

    #[tokio::test]
    async fn bash_tool_and_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ctx = test_ctx(root);
        let reg = ToolRegistry::new();
        let rt = ToolRuntime::from_config(&dsh_config::RuntimeConfig::for_profile("headless", root));
        register_builtin_tools(&reg, &rt);
        let out = reg
            .execute("bash", json!({"description": "Print greeting", "command": "echo hi"}), &ctx, "c1")
            .await;
        assert!(out.is_error != Some(true), "{}", out.content);
        assert_eq!(out.content, "hi\n");
        let out = reg
            .execute("bash", json!({"description": "Exit nonzero", "command": "echo oops >&2; exit 3"}), &ctx, "c2")
            .await;
        assert_eq!(out.content, "[stderr]\noops\n[exit code: 3]");
        let out = reg
            .execute(
                "bash",
                json!({"description": "Run background", "command": "sleep 0.3; echo done", "run_in_background": true}),
                &ctx,
                "c3",
            )
            .await;
        assert!(out.content.starts_with("started background job "), "{}", out.content);
        let job_id = out.meta.unwrap()["jobId"].as_str().unwrap().to_string();
        let out = reg
            .execute("job_output", json!({"job_id": job_id, "wait": true, "timeout_ms": 5000}), &ctx, "c4")
            .await;
        assert!(out.content.contains("done"), "{}", out.content);
        assert!(out.content.contains("[status: completed, exit code: 0]"), "{}", out.content);
    }
}

#[cfg(test)]
mod more_tests {
    use super::*;
    use crate::ToolRuntime;
    use dsh_core::{CancelToken, EventBus, ToolContext};
    use dsh_core::Message;
    use dsh_session::{CreateSessionOptions, SessionStore};
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

    fn ctx_with_runtime(root: &std::path::Path, runtime: Arc<ToolRuntime>) -> ToolContext {
        ToolContext {
            session_id: "unit-session".into(),
            agent_id: "unit-agent".into(),
            agent_name: "lead".into(),
            agent_depth: 0,
            cwd: Arc::new(RwLock::new(root.to_path_buf())),
            workspace_root: root.to_path_buf(),
            cancel: CancelToken::new(),
            events: EventBus::new(),
            services: runtime,
            session: None,
            subagents: None,
            invoker: None,
            active_host: Arc::new(std::sync::Mutex::new("local".into())),
            permission_mode: "workspace-write".into(),
            approval_policy: "ask".into(),
            additional_writable_roots: vec![],
            model: "deepseek-flash".into(),
            provider: "deepseek-official".into(),
            model_supports_images: true,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_cdp_tools_navigate_evaluate_screenshot_and_tabs() {
        let has_chrome = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .any(|d| d.join("chromium").is_file() || d.join("google-chrome").is_file());
        if !has_chrome {
            return;
        }
        // Minimal local HTTP server.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let body = "<html><head><title>Browser Test Page</title></head><body><h1 id='h'>Hello Browser</h1><button id='b' onclick=\"document.getElementById('h').textContent='Clicked'\">Click</button><a href='/x'>Link</a></body></html>";
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        let tmp = tempfile::tempdir().unwrap();
        let cfg = dsh_config::RuntimeConfig::for_profile("headless", tmp.path());
        let runtime = Arc::new(ToolRuntime::from_config(&cfg));
        let ctx = ctx_with_runtime(tmp.path(), runtime.clone());
        let reg = ToolRegistry::new();
        register_builtin_tools(&reg, &runtime);
        let url = format!("http://127.0.0.1:{port}/");
        let nav = reg
            .execute("browser_navigate", json!({"url": url}), &ctx, "b1")
            .await;
        assert!(nav.is_error != Some(true), "navigate failed: {}", nav.content);
        assert!(nav.content.contains("Browser Test Page"), "{}", nav.content);
        let eval = reg
            .execute("browser_evaluate", json!({"expression": "2 + 2"}), &ctx, "b2")
            .await;
        assert_eq!(eval.content.trim(), "4");
        let click = reg
            .execute(
                "browser_evaluate",
                json!({"expression": "document.querySelector('#b').click(); document.querySelector('#h').textContent"}),
                &ctx,
                "b3",
            )
            .await;
        assert_eq!(click.content.trim(), "\"Clicked\"");
        let shot_path = tmp.path().join("shot.png");
        let shot = reg
            .execute("browser_screenshot", json!({"path": shot_path.to_str().unwrap()}), &ctx, "b4")
            .await;
        assert!(shot.is_error != Some(true), "{}", shot.content);
        let bytes = std::fs::read(&shot_path).unwrap();
        assert_eq!(&bytes[..4], &[0x89, 0x50, 0x4E, 0x47]);
        let observe = reg.execute("stagehand_observe", json!({}), &ctx, "b5").await;
        assert!(observe.content.contains("Browser Test Page") && observe.content.contains("Clicked"), "{}", observe.content);
        let tabs = reg.execute("browser_tabs", json!({"action": "list"}), &ctx, "b6").await;
        assert!(tabs.content.contains("Browser Test Page"), "{}", tabs.content);
        server.abort();
    }

    #[tokio::test]
    async fn bash_sandbox_confines_workspace_write_and_read_only() {
        let has_bwrap = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .any(|d| d.join("bwrap").is_file());
        if !has_bwrap {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let cfg = dsh_config::RuntimeConfig::for_profile("headless", &workspace);
        let runtime = Arc::new(ToolRuntime::from_config(&cfg));
        let ctx = ctx_with_runtime(&workspace, runtime.clone());
        let reg = ToolRegistry::new();
        register_builtin_tools(&reg, &runtime);
        // Writing inside the workspace succeeds under workspace-write.
        let ok = reg
            .execute("bash", json!({"description": "Write inside workspace", "command": "echo inside > allowed.txt && cat allowed.txt"}), &ctx, "sbx1")
            .await;
        assert!(ok.is_error != Some(true), "{}", ok.content);
        assert_eq!(ok.content.trim(), "inside");
        assert_eq!(ok.meta.as_ref().unwrap()["sandbox"]["enforcement"], "bwrap");
        // Writing outside the workspace is denied by bubblewrap.
        let outside = std::env::temp_dir().join(format!("dsh-outside-{}", std::process::id()));
        std::fs::create_dir_all(&outside).unwrap();
        // /tmp is intentionally writable as a temp area; use $HOME as the outside target.
        let outside = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/home/a".into()))
            .join(format!("dsh-sandbox-blocked-{}.txt", std::process::id()));
        let cmd = format!("touch '{}'", outside.display());
        let denied = reg
            .execute("bash", json!({"description": "Attempt outside write", "command": cmd}), &ctx, "sbx2")
            .await;
        assert!(denied.is_error != Some(true), "{}", denied.content);
        assert!(denied.content.contains("[exit code:"), "expected denial exit marker: {}", denied.content);
        assert!(!outside.exists(), "sandbox let a write escape the workspace");
        // Read-only mode blocks workspace writes too.
        let mut ro_ctx = ctx.clone();
        ro_ctx.permission_mode = "read-only".into();
        let denied_ro = reg
            .execute("bash", json!({"description": "Attempt write read-only", "command": "touch ro.txt"}), &ro_ctx, "sbx3")
            .await;
        assert!(denied_ro.content.contains("[exit code:"), "{}", denied_ro.content);
        assert!(!workspace.join("ro.txt").exists());
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn terminal_tools_open_send_read_close() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = dsh_config::RuntimeConfig::for_profile("headless", root);
        let runtime = Arc::new(ToolRuntime::from_config(&cfg));
        let ctx = ctx_with_runtime(root, runtime.clone());
        let reg = ToolRegistry::new();
        register_builtin_tools(&reg, &runtime);
        let open = reg
            .execute("terminal_open", json!({"type": "shell", "name": "main"}), &ctx, "t1")
            .await;
        assert!(open.is_error != Some(true), "{}", open.content);
        let sid = open.meta.unwrap()["sessionId"].as_str().unwrap().to_string();
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let send = reg
            .execute(
                "terminal_send",
                json!({"sessionId": sid, "text": "echo TERM_MARKER_42"}),
                &ctx,
                "t2",
            )
            .await;
        assert!(send.is_error != Some(true), "{}", send.content);
        let mut found = send.content.contains("TERM_MARKER_42");
        for _ in 0..10 {
            if found {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            let read = reg
                .execute("terminal_read", json!({"sessionId": sid, "count": 50}), &ctx, "t3")
                .await;
            if read.content.contains("TERM_MARKER_42") {
                found = true;
                break;
            }
        }
        assert!(found, "terminal output lacked marker; send={}", send.content);
        let list = reg.execute("terminal_list", json!({}), &ctx, "t4").await;
        assert!(list.content.contains(&sid), "{}", list.content);
        let close = reg
            .execute("terminal_close", json!({"sessionId": sid}), &ctx, "t5")
            .await;
        assert!(close.is_error != Some(true), "{}", close.content);
    }

    #[tokio::test]
    async fn schedule_tools_create_list_view_edit_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = dsh_config::RuntimeConfig::for_profile("headless", root);
        let mut runtime = ToolRuntime::from_config(&cfg);
        runtime.schedules = crate::ScheduleStore::new(root.join("schedules.json"));
        let runtime = Arc::new(runtime);
        let ctx = ctx_with_runtime(root, runtime.clone());
        let reg = ToolRegistry::new();
        register_builtin_tools(&reg, &runtime);
        let created = reg
            .execute(
                "schedule_create",
                json!({
                    "title": "Daily check",
                    "prompt": "Check the build",
                    "rrule": "DTSTART:20260101T090000Z\nRRULE:FREQ=DAILY;INTERVAL=1",
                    "target": "this_session"
                }),
                &ctx,
                "sc1",
            )
            .await;
        assert!(created.is_error != Some(true), "{}", created.content);
        let created_meta = created.meta.clone().unwrap();
        let id = created_meta["id"].as_str().unwrap().to_string();
        assert!(created_meta["scheduledAt"].is_u64());
        let list = reg.execute("schedule_list", json!({"active": true}), &ctx, "sc2").await;
        assert!(list.content.contains(&id), "{}", list.content);
        let view = reg.execute("schedule_view", json!({"id": id}), &ctx, "sc3").await;
        assert!(view.content.contains("Daily check"), "{}", view.content);
        let edit = reg
            .execute(
                "schedule_edit",
                json!({"id": id, "action": "update", "active": false, "title": "Paused check"}),
                &ctx,
                "sc4",
            )
            .await;
        assert!(edit.is_error != Some(true), "{}", edit.content);
        assert_eq!(edit.meta.unwrap()["active"], false);
        let list_inactive = reg.execute("schedule_list", json!({"active": false}), &ctx, "sc5").await;
        assert!(list_inactive.content.contains("Paused check"), "{}", list_inactive.content);
        let del = reg
            .execute("schedule_edit", json!({"id": id, "action": "delete"}), &ctx, "sc6")
            .await;
        assert!(del.is_error != Some(true), "{}", del.content);
        let missing = reg.execute("schedule_view", json!({"id": id}), &ctx, "sc7").await;
        assert_eq!(missing.is_error, Some(true));
        assert!(missing.content.contains("unknown scheduled task"));
        // Invalid RRULE fails cleanly.
        let bad = reg
            .execute(
                "schedule_create",
                json!({"title": "Bad", "prompt": "x", "rrule": "RRULE:FREQ=DAILY"}),
                &ctx,
                "sc8",
            )
            .await;
        assert_eq!(bad.is_error, Some(true));
        assert!(bad.content.contains("DTSTART"));
    }

    #[tokio::test]
    async fn session_search_and_list_tools_scan_persisted_store() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let store_root = root.join("sessions");
        let store = SessionStore::new(&store_root);
        let mut session = store
            .create(CreateSessionOptions {
                id: Some("searchable-1".into()),
                cwd: Some(root.to_path_buf()),
                ..Default::default()
            })
            .unwrap();
        session.append_user_message(Message::user("alpha secret marker")).unwrap();
        let cfg = dsh_config::RuntimeConfig::for_profile("headless", root);
        let mut runtime = ToolRuntime::from_config(&cfg);
        runtime.session_store = store;
        let runtime = Arc::new(runtime);
        let ctx = ctx_with_runtime(root, runtime.clone());
        let reg = ToolRegistry::new();
        register_builtin_tools(&reg, &runtime);
        let list = reg.execute("list_session", json!({}), &ctx, "s1").await;
        assert!(list.content.contains("searchable-1"), "{}", list.content);
        let search = reg
            .execute("session_search", json!({"query": "secret marker"}), &ctx, "s2")
            .await;
        assert!(search.content.contains("searchable-1"), "{}", search.content);
        let ws = reg.execute("list_workspace", json!({}), &ctx, "s3").await;
        assert!(ws.content.contains(&root.to_string_lossy().to_string()), "{}", ws.content);
        let inspect = reg
            .execute("cordis_inspect", json!({}), &ctx, "s4")
            .await;
        assert!(inspect.content.contains("runtime"), "{}", inspect.content);
        let deps = reg
            .execute("load_workspace_dependencies", json!({}), &ctx, "s5")
            .await;
        assert!(deps.content.contains("workspace"), "{}", deps.content);
        let _: Option<Value> = None;
        let _: Option<PathBuf> = None;
    }
}

#[cfg(test)]
mod workflow_tests {
    use super::*;
    use dsh_core::{SubagentControl, ToolContext};
    use serde_json::{Value, json};
    use async_trait::async_trait;

    struct MockSub;
    #[async_trait]
    impl SubagentControl for MockSub {
        async fn spawn(&self, _: &ToolContext, _: &str, _: Option<&str>, _: &str) -> dsh_core::Result<Value> {
            Ok(json!({"name": "mock"}))
        }
        async fn spawn_sync(&self, _: &ToolContext, _: &str, prompt: &str, model: Option<&str>, _: Option<&str>) -> dsh_core::Result<String> {
            Ok(format!("done[{}]:{prompt}", model.unwrap_or("none")))
        }
        async fn send_message(&self, _: &ToolContext, _: &str, _: &str) -> dsh_core::Result<Value> {
            Ok(json!({}))
        }
        async fn wait_agent(&self, _: &ToolContext, _: u64) -> dsh_core::Result<Value> {
            Ok(json!({}))
        }
        async fn list_agents(&self, _: &ToolContext) -> dsh_core::Result<Value> {
            Ok(json!({}))
        }
        async fn interrupt_agent(&self, _: &ToolContext, _: &str) -> dsh_core::Result<Value> {
            Ok(json!({}))
        }
    }

    struct MockInvoker;
    #[async_trait]
    impl dsh_core::ToolInvoker for MockInvoker {
        async fn invoke(&self, name: &str, args: Value, _ctx: &ToolContext, _call_id: &str) -> dsh_core::Result<dsh_core::ToolOutput> {
            Ok(dsh_core::ToolOutput::ok(
                serde_json::to_string(&json!({"tool": name, "echo": args.get("text")})).unwrap(),
            ))
        }
        fn names(&self) -> Vec<String> {
            vec!["echo".into()]
        }
    }

    #[tokio::test]
    async fn run_code_calls_tools_and_inspects_output() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = dsh_config::RuntimeConfig::for_profile("headless", tmp.path());
        let runtime = Arc::new(ToolRuntime::from_config(&cfg));
        let ctx = ToolContext {
            session_id: "ptc-test".into(),
            agent_id: "agent".into(),
            agent_name: "lead".into(),
            agent_depth: 0,
            cwd: Arc::new(std::sync::RwLock::new(tmp.path().to_path_buf())),
            workspace_root: tmp.path().to_path_buf(),
            cancel: dsh_core::CancelToken::new(),
            events: dsh_core::EventBus::new(),
            services: runtime.clone(),
            session: None,
            subagents: None,
            invoker: Some(Arc::new(MockInvoker)),
            active_host: Arc::new(std::sync::Mutex::new("local".into())),
            permission_mode: "workspace-write".into(),
            approval_policy: "ask".into(),
            additional_writable_roots: vec![],
            model: "deepseek-flash".into(),
            provider: "deepseek-official".into(),
            model_supports_images: true,
        };
        let reg = ToolRegistry::new();
        register_builtin_tools(&reg, &runtime);
        let code = r#"
const r = await tools.echo({ text: "hi" });
inspect(r);
inspect(`got ${r.echo}`);
"#;
        let out = reg
            .execute("run_code", json!({"code": code, "description": "call echo and inspect"}), &ctx, "rc1")
            .await;
        assert!(out.is_error != Some(true), "run_code failed: {}", out.content);
        assert!(out.content.contains("\"echo\": \"hi\"") || out.content.contains("\"echo\":\"hi\""), "{}", out.content);
        assert!(out.content.contains("got hi"), "{}", out.content);
    }

    #[tokio::test]
    async fn workflow_script_runs_pipeline_parallel_and_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = dsh_config::RuntimeConfig::for_profile("headless", tmp.path());
        let runtime = Arc::new(ToolRuntime::from_config(&cfg));
        let ctx = ToolContext {
            session_id: "workflow-test".into(),
            agent_id: "agent".into(),
            agent_name: "lead".into(),
            agent_depth: 0,
            cwd: Arc::new(std::sync::RwLock::new(tmp.path().to_path_buf())),
            workspace_root: tmp.path().to_path_buf(),
            cancel: dsh_core::CancelToken::new(),
            events: dsh_core::EventBus::new(),
            services: runtime.clone(),
            session: None,
            subagents: Some(Arc::new(MockSub)),
            invoker: None,
            active_host: Arc::new(std::sync::Mutex::new("local".into())),
            permission_mode: "workspace-write".into(),
            approval_policy: "ask".into(),
            additional_writable_roots: vec![],
            model: "deepseek-flash".into(),
            provider: "deepseek-official".into(),
            model_supports_images: true,
        };
        let reg = ToolRegistry::new();
        register_builtin_tools(&reg, &runtime);
        let script = r#"
phase("run");
const items = args.items;
let results = await pipeline(items, async (item) => await agent("work " + item, { model: "m1" }));
log("did", results.length);
const par = await parallel([async () => 2, async () => 3]);
let total = 0;
for (const n of par) { total += n; }
return { results, total, first: results[0], joined: results.join("|"), count: Number.isInteger(total) };
"#;
        let out = reg
            .execute(
                "workflow",
                json!({
                    "script": script,
                    "meta": {"name": "demo-flow", "description": "Demo workflow"},
                    "args": {"items": ["a", "b"]}
                }),
                &ctx,
                "wf1",
            )
            .await;
        assert!(out.is_error != Some(true), "workflow failed: {}", out.content);
        let meta = out.meta.unwrap();
        assert_eq!(meta["result"]["results"], json!(["done[m1]:work a", "done[m1]:work b"]));
        assert_eq!(meta["result"]["total"], 5);
        assert_eq!(meta["result"]["first"], "done[m1]:work a");
        assert_eq!(meta["result"]["joined"], "done[m1]:work a|done[m1]:work b");
        assert_eq!(meta["result"]["count"], true);
        assert_eq!(meta["phases"], json!(["run"]));
        assert_eq!(meta["logs"], json!(["did", 2]));
    }
}
