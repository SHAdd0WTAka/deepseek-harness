//! Bash tool and generic background job control tools (`job_list`,
//! `job_output`, `job_kill`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dsh_core::util::{now_ms, resolve_path};
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::registry::object_schema;
use crate::{JobManager, StartJobOptions, ToolRuntime};

const BASH_DESCRIPTION: &str = "Execute a bash command (`bash -c`) and return its stdout/stderr. Each call runs in a fresh shell; pass `workdir` instead of using `cd`. Managed `$DSH_*` variables expose current harness environment facts. Long output is truncated to its tail; the full output is saved to a file whose path is reported when available. Provide `description` before `command` in the arguments. Before any delete or move, verify that the resolved absolute target path is the intended one; never run it against a computed path you have not checked. An unset variable expands to an empty string, so guard variables in such paths with `${VAR:?}`. Commands may run under a file sandbox; a blocked file operation is reported as `[sandbox: file access denied under <mode> mode]`, a policy denial: do not retry another way.";

pub struct BashTool;

impl BashTool {
    pub fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "bash".into(),
            description: BASH_DESCRIPTION.into(),
            parameters: object_schema(
                json!({
                    "description": {
                        "type": "string",
                        "description": "Clear, concise description of what this command does in active voice, 5-10 words (shown in the UI)."
                    },
                    "command": {
                        "type": "string",
                        "description": "The bash command to execute."
                    },
                    "timeoutMs": {
                        "type": "number",
                        "description": "Timeout in milliseconds. The executor applies its configured default and cap; on expiry the command moves to the background as a job instead of being killed."
                    },
                    "workdir": {
                        "type": "string",
                        "description": "Working directory for this command. Defaults to the session workspace; a relative path is resolved against it."
                    },
                    "run_in_background": {
                        "type": "boolean",
                        "description": "Run in the background and return a job id immediately."
                    }
                }),
                &["description", "command"],
            ),
            defer_loading: None,
        }
    }
}

#[async_trait]
impl Tool for BashTool {
    fn schema(&self) -> ToolSchema {
        BashTool::schema(self)
    }

    fn prompt_section(&self) -> Option<String> {
        Some("Check the [exit code: N] marker on every bash result; investigate failures before moving on.".into())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let description = args
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                HarnessError::invalid_args("invalid arguments: invalid description: expected a non-empty string")
            })?;
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                HarnessError::invalid_args("invalid arguments: invalid command: expected a non-empty string")
            })?;
        let timeout_ms = match args.get("timeoutMs") {
            None | Some(Value::Null) => 120_000u64,
            Some(v) => {
                let n = v.as_f64().filter(|f| f.is_finite() && *f > 0.0).ok_or_else(|| {
                    HarnessError::invalid_args(format!(
                        "invalid arguments: invalid timeoutMs: expected a positive number, got {v}"
                    ))
                })?;
                (n as u64).min(600_000)
            }
        };
        let run_in_background = args
            .get("run_in_background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_remote = crate::host_tools::active_host(ctx) != "local"
            && !crate::host_tools::active_host(ctx).is_empty();
        let cwd = if is_remote {
            ctx.cwd_path()
        } else {
            match args.get("workdir").and_then(Value::as_str) {
                Some(w) if !w.trim().is_empty() => resolve_path(&ctx.cwd_path(), w),
                _ => ctx.cwd_path(),
            }
        };
        if !is_remote && !cwd.is_dir() {
            return Err(HarnessError::invalid_args(format!(
                "invalid arguments: workdir \"{}\" is not a directory",
                cwd.display()
            )));
        }
        let runtime = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "shell runtime services are not mounted")
        })?;
        let remote = crate::host_tools::remote_host(ctx)?;
        let (argv, sandbox_meta, effective_cwd) = if let Some(host) = &remote {
            let remote_cwd = args
                .get("workdir")
                .and_then(Value::as_str)
                .filter(|w| !w.trim().is_empty())
                .map(str::to_string)
                .or_else(|| host.config.cwd.clone())
                .unwrap_or_else(|| ctx.cwd_path().to_string_lossy().to_string());
            let script = format!("bash -lc {}", dsh_ssh::shell_quote(command));
            let argv = host.ssh_argv(&host.remote_command(&remote_cwd, &script));
            (
                Some(argv),
                json!({"mode": ctx.permission_mode, "enforcement": "ssh", "host": host.name, "denied": false}),
                remote_cwd,
            )
        } else {
            let (argv, meta) = sandbox_argv(ctx, command, &cwd);
            (argv, meta, cwd.to_string_lossy().to_string())
        };
        let env = vec![
            ("DSH_SESSION_ID".into(), ctx.session_id.clone()),
            ("DSH_AGENT_ID".into(), ctx.agent_id.clone()),
            ("DSH_AGENT_NAME".into(), ctx.agent_name.clone()),
            ("DSH_WORKSPACE_ROOT".into(), ctx.workspace_root.to_string_lossy().to_string()),
            ("DSH_WORKING_DIRECTORY".into(), ctx.cwd_path().to_string_lossy().to_string()),
            ("DSH_PERMISSION_MODE".into(), ctx.permission_mode.clone()),
            ("DSH_APPROVAL_POLICY".into(), ctx.approval_policy.clone()),
            ("DSH_PROVIDER".into(), ctx.provider.clone()),
            ("DSH_MODEL".into(), ctx.model.clone()),
            ("DSH_HARNESS".into(), "rust".into()),
        ];
        let job = runtime.jobs.start(StartJobOptions {
            kind: "bash".into(),
            label: command.to_string(),
            description: Some(description.to_string()),
            owner_session: ctx.session_id.clone(),
            command: command.to_string(),
            cwd: cwd.clone(),
            env,
            argv,
        })?;
        if run_in_background {
            return Ok(ToolOutput::ok(format!("started background job {}", job.id)).with_meta(json!({
                "cwd": cwd,
                "jobId": job.id,
                "background": true,
                "sandbox": sandbox_meta,
            })));
        }
        let finished = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                job.kill(Some("cancelled by the user".into()));
                let _ = job.wait_finished(Duration::from_millis(1500)).await;
                return Err(HarnessError::new("ABORTED", "tool call aborted"));
            }
            done = job.wait_finished(Duration::from_millis(timeout_ms)) => done,
        };
        if !finished {
            let (delta, lossy, _) = job.read_delta();
            let mut body = delta;
            if lossy {
                let stdout_path = job.info().spill_stdout.unwrap_or_default();
                let stderr_path = job.info().spill_stderr.unwrap_or_default();
                if !body.is_empty() && !body.ends_with('\n') {
                    body.push('\n');
                }
                body.push_str(&format!(
                    "[some output was dropped from memory; full output: {stdout_path}, {stderr_path}]"
                ));
            }
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(&format!(
                "[still running after {timeout_ms}ms; moved to background job {}]",
                job.id
            ));
            return Ok(ToolOutput::ok(body).with_meta(json!({
                "cwd": cwd,
                "jobId": job.id,
                "promoted": true,
                "timeoutMs": timeout_ms,
                "sandbox": sandbox_meta,
            })));
        }
        let content = job.full_output();
        let status = job.info();
        Ok(ToolOutput::ok(content).with_meta(json!({
            "cwd": effective_cwd,
            "exitCode": status.exit_code,
            "signal": status.signal,
            "sandbox": sandbox_meta,
        })))
    }
}

fn which_bwrap() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("bwrap");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Build a bubblewrap-wrapped argv for confined permission modes. Returns
/// `(None, meta)` when the mode is unconfined or bwrap is unavailable.
fn sandbox_argv(ctx: &ToolContext, command: &str, cwd: &std::path::Path) -> (Option<Vec<String>>, Value) {
    let mode = ctx.permission_mode.as_str();
    if matches!(mode, "danger-full-access" | "full-access" | "bypass" | "unrestricted") {
        return (
            None,
            json!({"mode": mode, "enforcement": "none", "denied": false}),
        );
    }
    let Some(bwrap) = which_bwrap() else {
        return (
            None,
            json!({"mode": mode, "enforcement": "none", "denied": false}),
        );
    };
    let mut argv: Vec<String> = vec![
        bwrap.to_string_lossy().to_string(),
        "--die-with-parent".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
    ];
    if mode == "workspace-write" {
        let mut roots: Vec<PathBuf> = vec![ctx.workspace_root.clone()];
        roots.extend(ctx.additional_writable_roots.iter().cloned());
        if !roots.iter().any(|r| cwd.starts_with(r)) {
            roots.push(cwd.to_path_buf());
        }
        for root in &roots {
            if root.exists() {
                let s = root.to_string_lossy().to_string();
                argv.push("--bind".into());
                argv.push(s.clone());
                argv.push(s);
            }
        }
        // Allow platform temporary areas (writable even when the workspace is
        // elsewhere).
        let tmp = std::env::temp_dir();
        let tmp_str = tmp.to_string_lossy().to_string();
        if tmp.exists() {
            let already = argv
                .windows(3)
                .any(|w| w[0] == "--bind" && w[1] == tmp_str && w[2] == tmp_str);
            if !already {
                argv.push("--bind".into());
                argv.push(tmp_str.clone());
                argv.push(tmp_str);
            }
        }
    }
    argv.push("--chdir".into());
    argv.push(cwd.to_string_lossy().to_string());
    argv.push("--".into());
    argv.push("/usr/bin/env".into());
    argv.push("bash".into());
    argv.push("-c".into());
    argv.push(command.to_string());
    (
        Some(argv),
        json!({"mode": mode, "enforcement": "bwrap", "denied": false}),
    )
}

pub struct JobListTool;

#[async_trait]
impl Tool for JobListTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "job_list".into(),
            description: "List your background jobs (running and finished) with their ids, kinds, and statuses.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let runtime = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "job runtime is not mounted")
        })?;
        let jobs = runtime.jobs.list();
        if jobs.is_empty() {
            return Ok(ToolOutput::ok("(no jobs)").with_meta(json!({"jobs": []})));
        }
        let mut lines = Vec::new();
        for j in &jobs {
            lines.push(format!(
                "{} [{}] {}: {}",
                j.id,
                j.kind,
                j.status.as_str(),
                crate::mcp_truncate_label(&j.label, 120)
            ));
        }
        Ok(ToolOutput::ok(lines.join("\n")).with_meta(json!({"jobs": jobs})))
    }
}

pub struct JobOutputTool;

#[async_trait]
impl Tool for JobOutputTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "job_output".into(),
            description: "Read a background job: output since the previous read for stream jobs, or the result of a finished final-output job.".into(),
            parameters: object_schema(
                json!({
                    "job_id": {"type": "string", "description": "Job id returned by the tool that started the background work."},
                    "wait": {"type": "boolean", "description": "Block until the job finishes or the timeout expires; a timed-out wait leaves the job running. Defaults to false."},
                    "timeout_ms": {"type": "number", "description": "Max wait in milliseconds with wait: true. Defaults to and is capped by configuration."}
                }),
                &["job_id"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let runtime = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "job runtime is not mounted")
        })?;
        let job_id = args
            .get("job_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: job_id must be a non-empty string"))?;
        let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_f64)
            .map(|n| (n.max(0.0) as u64).min(300_000))
            .unwrap_or(30_000);
        let job = runtime
            .jobs
            .get(job_id)
            .ok_or_else(|| HarnessError::new("JOB_NOT_FOUND", format!("unknown job \"{job_id}\"")))?;
        let text = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(HarnessError::new("ABORTED", "tool call aborted")),
            t = job.wait_and_read_output(wait, timeout_ms) => t,
        };
        let info = job.info();
        Ok(ToolOutput::ok(text).with_meta(json!({
            "jobId": info.id,
            "status": info.status.as_str(),
            "exitCode": info.exit_code,
        })))
    }
}

pub struct JobKillTool;

#[async_trait]
impl Tool for JobKillTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "job_kill".into(),
            description: "Request cancellation of a running background job.".into(),
            parameters: object_schema(
                json!({
                    "job_id": {"type": "string", "description": "Job id returned by the tool that started the background work."},
                    "reason": {"type": "string", "description": "Optional short reason, recorded in the log and forwarded to the job."}
                }),
                &["job_id"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let runtime = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "job runtime is not mounted")
        })?;
        let job_id = args
            .get("job_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: job_id must be a non-empty string"))?;
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| "cancelled by the user".into());
        let job = runtime.jobs.get(job_id).ok_or_else(|| {
            HarnessError::new("JOB_NOT_FOUND", format!("unknown job \"{job_id}\""))
        })?;
        if job.is_finished() {
            return Ok(ToolOutput::ok(format!(
                "job {job_id} already finished ({})",
                job.status().as_str()
            ))
            .with_meta(json!({"jobId": job_id, "status": job.status().as_str()})));
        }
        runtime.jobs.kill(job_id, Some(reason.clone()))?;
        let _ = job.wait_finished(Duration::from_millis(1500)).await;
        let info = job.info();
        Ok(ToolOutput::ok(format!(
            "stopped job {job_id} ({}){}",
            info.status.as_str(),
            if reason.is_empty() { String::new() } else { format!(": {reason}") }
        ))
        .with_meta(json!({"jobId": job_id, "status": info.status.as_str()})))
    }
}

#[allow(dead_code)]
fn _unused_now() -> u64 {
    now_ms()
}

#[allow(dead_code)]
fn _unused_path(_: PathBuf) {}

const _: fn() -> Option<Arc<JobManager>> = || None;
