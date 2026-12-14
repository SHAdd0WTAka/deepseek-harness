//! Generic background-job runtime: process jobs spawned by bash/terminals with
//! bounded output tails, consuming reads, completion notifications, and
//! cancellation. Mirrors `ctx.jobs` and the `job_*` tools.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use dsh_core::{HarnessError, Result, now_ms, random_id};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Notify;

pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64_000;
pub const DEFAULT_MAX_JOBS: usize = 32;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Running,
    Completed,
    Failed,
    Killed,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Running => "running",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Killed => "killed",
        }
    }
}

struct StreamData {
    tail: Vec<u8>,
    total: u64,
    truncated: bool,
    spill_path: PathBuf,
    spill: Option<File>,
    cursor: u64,
}

impl StreamData {
    fn new(spill_path: PathBuf) -> Self {
        Self {
            tail: Vec::new(),
            total: 0,
            truncated: false,
            spill_path,
            spill: None,
            cursor: 0,
        }
    }

    fn push(&mut self, bytes: &[u8], max_memory: usize) {
        if self.spill.is_none() {
            self.spill = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.spill_path)
                .ok();
        }
        if let Some(file) = &mut self.spill {
            let _ = file.write_all(bytes);
        }
        self.tail.extend_from_slice(bytes);
        self.total += bytes.len() as u64;
        let cap = max_memory.max(1024);
        if self.tail.len() > cap {
            let drop = self.tail.len() - cap;
            self.tail.drain(..drop);
            self.truncated = true;
        }
    }

    /// Consuming delta since the previous call. Returns `(text, lossy)`.
    fn delta(&mut self) -> (String, bool) {
        let available_start = self.total.saturating_sub(self.tail.len() as u64);
        let lossy = self.cursor < available_start;
        let start_idx = if self.cursor <= available_start {
            0
        } else {
            (self.cursor - available_start) as usize
        };
        let slice = if start_idx >= self.tail.len() {
            &[][..]
        } else {
            &self.tail[start_idx..]
        };
        let data = String::from_utf8_lossy(slice).to_string();
        self.cursor = self.total;
        (data, lossy)
    }

    fn full_tail(&self) -> (String, bool) {
        (String::from_utf8_lossy(&self.tail).to_string(), self.truncated)
    }
}

struct StreamHolder {
    data: StdMutex<StreamData>,
}

impl StreamHolder {
    fn new(path: PathBuf) -> Self {
        Self {
            data: StdMutex::new(StreamData::new(path)),
        }
    }
}

pub struct JobHandle {
    pub id: String,
    pub kind: String,
    pub label: String,
    pub description: Option<String>,
    pub owner_session: String,
    pub cwd: PathBuf,
    pub created_at: u64,
    status: StdMutex<JobStatus>,
    exit_code: StdMutex<Option<i32>>,
    signal: StdMutex<Option<String>>,
    error: StdMutex<Option<String>>,
    stopped_reason: StdMutex<Option<String>>,
    stdout: StreamHolder,
    stderr: StreamHolder,
    pid: AtomicI32,
    finished: AtomicBool,
    ended_at: AtomicU64,
    done: Notify,
    max_memory: usize,
}

impl JobHandle {
    pub fn status(&self) -> JobStatus {
        *self.status.lock().unwrap()
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    pub fn exit_code(&self) -> Option<i32> {
        *self.exit_code.lock().unwrap()
    }

    pub fn signal(&self) -> Option<String> {
        self.signal.lock().unwrap().clone()
    }

    pub fn info(&self) -> JobInfo {
        let status = self.status();
        JobInfo {
            id: self.id.clone(),
            kind: self.kind.clone(),
            label: self.label.clone(),
            description: self.description.clone(),
            owner_session: self.owner_session.clone(),
            status,
            exit_code: self.exit_code(),
            signal: self.signal(),
            created_at: self.created_at,
            ended_at: {
                let e = self.ended_at.load(Ordering::SeqCst);
                if e == 0 { None } else { Some(e) }
            },
            cwd: self.cwd.to_string_lossy().to_string(),
            spill_stdout: Some(self.stdout.data.lock().unwrap().spill_path.to_string_lossy().to_string()),
            spill_stderr: Some(self.stderr.data.lock().unwrap().spill_path.to_string_lossy().to_string()),
        }
    }

    pub fn detail_line(&self) -> String {
        match self.status() {
            JobStatus::Running => "[status: running]".to_string(),
            JobStatus::Completed => format!(
                "[status: completed, exit code: {}]",
                self.exit_code().map(|c| c.to_string()).unwrap_or_else(|| "null".into())
            ),
            JobStatus::Killed => {
                if let Some(reason) = self.stopped_reason.lock().unwrap().clone() {
                    format!("[status: killed, stopped: {reason}]")
                } else if let Some(sig) = self.signal() {
                    format!("[status: killed, signal: {sig}]")
                } else {
                    "[status: killed]".to_string()
                }
            }
            JobStatus::Failed => format!(
                "[status: failed, {}]",
                self.error.lock().unwrap().clone().unwrap_or_else(|| "command failed".into())
            ),
        }
    }

    /// Consuming read used by `job_output` (stream jobs) and foreground promotion.
    pub fn read_delta(&self) -> (String, bool, bool) {
        let (out, lossy_out) = self.stdout.data.lock().unwrap().delta();
        let (err, lossy_err) = self.stderr.data.lock().unwrap().delta();
        let mut combined = out.clone();
        let mut has_stdout = !out.is_empty();
        if !err.is_empty() {
            if has_stdout && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str("[stderr]\n");
            combined.push_str(&err);
        }
        if combined.is_empty() {
            has_stdout = false;
        }
        (combined, lossy_out || lossy_err, has_stdout)
    }

    /// Full retained tails, used by foreground result rendering.
    pub fn full_output(&self) -> String {
        let (out, out_trunc) = self.stdout.data.lock().unwrap().full_tail();
        let (err, err_trunc) = self.stderr.data.lock().unwrap().full_tail();
        let out_path = self.stdout.data.lock().unwrap().spill_path.to_string_lossy().to_string();
        let err_path = self.stderr.data.lock().unwrap().spill_path.to_string_lossy().to_string();
        let render_stream = |text: String, truncated: bool, path: &str| -> String {
            if !truncated {
                return text;
            }
            let notice = format!("[output truncated; full output: {path}]");
            if text.is_empty() {
                notice
            } else {
                format!("{text}\n{notice}")
            }
        };
        let out_s = render_stream(out, out_trunc, &out_path);
        let err_s = render_stream(err, err_trunc, &err_path);
        let mut body = out_s;
        if !err_s.is_empty() {
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str("[stderr]\n");
            body.push_str(&err_s);
        }
        if body.is_empty() {
            body = "(no output)".to_string();
        }
        let mut markers = Vec::new();
        if let Some(reason) = self.stopped_reason.lock().unwrap().clone() {
            markers.push(format!("[stopped: {reason}]"));
        }
        if let Some(sig) = self.signal() {
            markers.push(format!("[killed by signal: {sig}]"));
        } else if let Some(code) = self.exit_code() {
            if code != 0 {
                markers.push(format!("[exit code: {code}]"));
            }
        }
        if markers.is_empty() {
            body
        } else {
            if !body.ends_with('\n') {
                body.push('\n');
            }
            body + &markers.join("\n")
        }
    }

    pub async fn wait_finished(&self, timeout: Duration) -> bool {
        if self.is_finished() {
            return true;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.is_finished() {
                return true;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return self.is_finished();
            }
            let step = (deadline - now).min(Duration::from_millis(15));
            tokio::select! {
                _ = self.done.notified() => return true,
                _ = tokio::time::sleep(step) => {}
            }
        }
    }

    /// Request cancellation of the running process tree.
    pub fn kill(&self, reason: Option<String>) {
        if self.is_finished() {
            return;
        }
        if reason.is_some() {
            *self.stopped_reason.lock().unwrap() = reason;
        }
        let pid = self.pid.load(Ordering::SeqCst);
        if pid > 0 {
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(800)).await;
                // Only escalate if the process group still exists.
                if unsafe { libc::kill(-pid, 0) } == 0 {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
            });
        }
    }

    pub async fn wait_and_read_output(&self, wait: bool, timeout_ms: u64) -> String {
        if wait {
            let _ = self.wait_finished(Duration::from_millis(timeout_ms)).await;
        }
        let (delta, lossy, _) = self.read_delta();
        let mut out = if delta.is_empty() {
            "(no new output)".to_string()
        } else {
            delta
        };
        if lossy {
            let stdout_path = self.stdout.data.lock().unwrap().spill_path.to_string_lossy().to_string();
            let stderr_path = self.stderr.data.lock().unwrap().spill_path.to_string_lossy().to_string();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&format!(
                "[some output was dropped from memory; full output: {stdout_path}, {stderr_path}]"
            ));
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&self.detail_line());
        out
    }
}

pub struct StartJobOptions {
    pub kind: String,
    pub label: String,
    pub description: Option<String>,
    pub owner_session: String,
    pub command: String,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    /// Optional explicit argv (used for sandbox-wrapped commands). When absent
    /// the command runs as `/usr/bin/env bash -c <command>`.
    pub argv: Option<Vec<String>>,
}

struct JobManagerInner {
    jobs: StdMutex<BTreeMap<String, Arc<JobHandle>>>,
    spill_dir: PathBuf,
    max_memory: usize,
    max_jobs: usize,
    on_finish: StdMutex<Option<Arc<dyn Fn(JobInfo) + Send + Sync>>>,
}

#[derive(Clone)]
pub struct JobManager {
    inner: Arc<JobManagerInner>,
}

impl JobManager {
    pub fn new(spill_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(JobManagerInner {
                jobs: StdMutex::new(BTreeMap::new()),
                spill_dir,
                max_memory: DEFAULT_MAX_OUTPUT_BYTES,
                max_jobs: DEFAULT_MAX_JOBS,
                on_finish: StdMutex::new(None),
            }),
        }
    }

    pub fn set_on_finish(&self, cb: Arc<dyn Fn(JobInfo) + Send + Sync>) {
        *self.inner.on_finish.lock().unwrap() = Some(cb);
    }

    pub fn start(&self, opts: StartJobOptions) -> Result<Arc<JobHandle>> {
        {
            let jobs = self.inner.jobs.lock().unwrap();
            let running = jobs.values().filter(|j| !j.is_finished()).count();
            if running >= self.inner.max_jobs {
                return Err(HarnessError::new(
                    "JOB_LIMIT",
                    format!("background job limit reached ({})", self.inner.max_jobs),
                ));
            }
        }
        fs::create_dir_all(&self.inner.spill_dir)?;
        let id = random_id("job");
        let stdout_path = self.inner.spill_dir.join(format!("{id}.stdout.log"));
        let stderr_path = self.inner.spill_dir.join(format!("{id}.stderr.log"));
        let handle = Arc::new(JobHandle {
            id: id.clone(),
            kind: opts.kind.clone(),
            label: opts.label.clone(),
            description: opts.description.clone(),
            owner_session: opts.owner_session.clone(),
            cwd: opts.cwd.clone(),
            created_at: now_ms(),
            status: StdMutex::new(JobStatus::Running),
            exit_code: StdMutex::new(None),
            signal: StdMutex::new(None),
            error: StdMutex::new(None),
            stopped_reason: StdMutex::new(None),
            stdout: StreamHolder::new(stdout_path),
            stderr: StreamHolder::new(stderr_path),
            pid: AtomicI32::new(0),
            finished: AtomicBool::new(false),
            ended_at: AtomicU64::new(0),
            done: Notify::new(),
            max_memory: self.inner.max_memory,
        });

        let mut cmd = if let Some(argv) = &opts.argv {
            if argv.is_empty() {
                return Err(HarnessError::new("SUBPROCESS_SPAWN_FAILED", "empty argv"));
            }
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        } else {
            let mut c = Command::new("/usr/bin/env");
            c.arg("bash").arg("-c").arg(&opts.command);
            c
        };
        cmd.current_dir(&opts.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat");
        for (k, v) in &opts.env {
            cmd.env(k, v);
        }
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| {
            HarnessError::new(
                "SUBPROCESS_SPAWN_FAILED",
                format!("failed to spawn bash: {e}"),
            )
        })?;
        let pid = child.id().map(|p| p as i32).unwrap_or(0);
        handle.pid.store(pid, Ordering::SeqCst);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let out_handle = handle.clone();
        let out_task = tokio::spawn(async move {
            if let Some(mut reader) = stdout {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => out_handle.stdout.data.lock().unwrap().push(&buf[..n], out_handle.max_memory),
                    }
                }
            }
        });
        let err_handle = handle.clone();
        let err_task = tokio::spawn(async move {
            if let Some(mut reader) = stderr {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => err_handle.stderr.data.lock().unwrap().push(&buf[..n], err_handle.max_memory),
                    }
                }
            }
        });
        let wait_handle = handle.clone();
        let manager_inner = self.inner.clone();
        tokio::spawn(async move {
            let status_res = child.wait().await;
            let _ = tokio::join!(out_task, err_task);
            let mut exit_code = None;
            let mut signal_name = None;
            let mut failed_error = None;
            match status_res {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt;
                    exit_code = status.code();
                    if let Some(sig) = status.signal() {
                        signal_name = Some(signal_name_of(sig));
                    }
                }
                Err(e) => {
                    failed_error = Some(format!("wait failed: {e}"));
                }
            }
            *wait_handle.exit_code.lock().unwrap() = exit_code;
            if let Some(sig) = signal_name.clone() {
                *wait_handle.signal.lock().unwrap() = Some(sig);
            }
            let stopped = wait_handle.stopped_reason.lock().unwrap().is_some();
            let status = if stopped || wait_handle.signal.lock().unwrap().is_some() {
                JobStatus::Killed
            } else if let Some(err) = &failed_error {
                *wait_handle.error.lock().unwrap() = Some(err.clone());
                JobStatus::Failed
            } else if exit_code.is_some() {
                JobStatus::Completed
            } else {
                *wait_handle.error.lock().unwrap() = Some("process ended without status".into());
                JobStatus::Failed
            };
            *wait_handle.status.lock().unwrap() = status;
            wait_handle.ended_at.store(now_ms(), Ordering::SeqCst);
            wait_handle.finished.store(true, Ordering::SeqCst);
            wait_handle.done.notify_waiters();
            let info = wait_handle.info();
            {
                let mut jobs = manager_inner.jobs.lock().unwrap();
                // Retain finished jobs so job_list/job_output can inspect them,
                // pruning the oldest finished entries past a generous bound.
                if jobs.len() > 128 {
                    let mut finished: Vec<(u64, String)> = jobs
                        .iter()
                        .filter(|(_, j)| j.is_finished())
                        .map(|(k, j)| (j.created_at, k.clone()))
                        .collect();
                    finished.sort();
                    for (_, key) in finished.into_iter().take(jobs.len().saturating_sub(96)) {
                        jobs.remove(&key);
                    }
                }
            }
            if let Some(cb) = manager_inner.on_finish.lock().unwrap().clone() {
                cb(info);
            }
        });
        self.inner.jobs.lock().unwrap().insert(id, handle.clone());
        Ok(handle)
    }

    pub fn get(&self, id: &str) -> Option<Arc<JobHandle>> {
        self.inner.jobs.lock().unwrap().get(id).cloned()
    }

    pub fn list(&self) -> Vec<JobInfo> {
        self.inner
            .jobs
            .lock()
            .unwrap()
            .values()
            .map(|j| j.info())
            .collect()
    }

    pub fn kill(&self, id: &str, reason: Option<String>) -> Result<Arc<JobHandle>> {
        let job = self.get(id).ok_or_else(|| {
            HarnessError::new("JOB_NOT_FOUND", format!("unknown job \"{id}\""))
        })?;
        job.kill(reason);
        Ok(job)
    }

    pub fn shutdown(&self) {
        for job in self.inner.jobs.lock().unwrap().values() {
            if !job.is_finished() {
                job.kill(Some("runtime shutdown".into()));
            }
        }
    }
}

fn signal_name_of(sig: i32) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGQUIT => "SIGQUIT".into(),
        libc::SIGABRT => "SIGABRT".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGPIPE => "SIGPIPE".into(),
        libc::SIGALRM => "SIGALRM".into(),
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGUSR1 => "SIGUSR1".into(),
        libc::SIGUSR2 => "SIGUSR2".into(),
        other => format!("SIG{other}"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub kind: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "ownerSession", skip_serializing_if = "String::is_empty")]
    pub owner_session: String,
    pub status: JobStatus,
    #[serde(rename = "exitCode", skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[serde(rename = "endedAt", skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    pub cwd: String,
    #[serde(rename = "spillStdout", skip_serializing_if = "Option::is_none")]
    pub spill_stdout: Option<String>,
    #[serde(rename = "spillStderr", skip_serializing_if = "Option::is_none")]
    pub spill_stderr: Option<String>,
}

impl JobInfo {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn detail_status_line(&self) -> String {
        match self.status {
            JobStatus::Running => "[status: running]".into(),
            JobStatus::Completed => format!(
                "[status: completed, exit code: {}]",
                self.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "null".into())
            ),
            JobStatus::Killed => {
                if let Some(sig) = &self.signal {
                    format!("[status: killed, signal: {sig}]")
                } else {
                    "[status: killed]".into()
                }
            }
            JobStatus::Failed => "[status: failed]".into(),
        }
    }
}
