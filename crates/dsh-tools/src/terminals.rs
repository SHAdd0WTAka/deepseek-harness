//! Persistent PTY terminal service using portable-pty. Terminals are
//! owner-isolated by session id and expose retained output for the
//! `terminal_*` tools.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use dsh_core::{HarnessError, Result, now_ms, random_id};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};

pub struct TerminalSession {
    pub id: String,
    pub kind: String,
    pub name: Option<String>,
    pub owner_session: String,
    pub cwd: String,
    pub created_at: u64,
    writer: StdMutex<Box<dyn Write + Send>>,
    output: Arc<StdMutex<Vec<u8>>>,
    child: Arc<StdMutex<Box<dyn portable_pty::Child + Send + Sync>>>,
    _master: StdMutex<Box<dyn MasterPty + Send>>,
    pid: Option<u32>,
    exited: Arc<StdMutex<bool>>,
}

impl TerminalSession {
    pub fn output_text(&self) -> String {
        let guard = self.output.lock().unwrap();
        String::from_utf8_lossy(&guard).to_string()
    }

    pub fn write_input(&self, text: &str, submit: bool) -> Result<()> {
        let mut writer = self.writer.lock().unwrap();
        writer
            .write_all(text.as_bytes())
            .map_err(|e| HarnessError::new("TERMINAL_WRITE_FAILED", e.to_string()))?;
        if submit {
            writer
                .write_all(b"\n")
                .map_err(|e| HarnessError::new("TERMINAL_WRITE_FAILED", e.to_string()))?;
        }
        writer
            .flush()
            .map_err(|e| HarnessError::new("TERMINAL_WRITE_FAILED", e.to_string()))?;
        Ok(())
    }

    pub fn read_lines(&self, offset: usize, count: usize) -> String {
        let text = self.output_text();
        let lines: Vec<&str> = text.lines().collect();
        let end = lines.len().saturating_sub(offset);
        let start = end.saturating_sub(count);
        lines[start..end].join("\n")
    }

    pub fn signal(&self, signal: &str) -> Result<()> {
        if signal == "SIGKILL" {
            return Err(HarnessError::new(
                "TERMINAL_SIGNAL_REJECTED",
                "SIGKILL is rejected for shell terminals; use terminal_close instead",
            ));
        }
        let sig = match signal {
            "SIGINT" => libc::SIGINT,
            "SIGTERM" => libc::SIGTERM,
            "SIGTSTP" => libc::SIGTSTP,
            "SIGHUP" => libc::SIGHUP,
            other => {
                return Err(HarnessError::new(
                    "INVALID_ARGS",
                    format!("invalid arguments: unsupported signal \"{other}\""),
                ));
            }
        };
        let pid = self.pid.ok_or_else(|| HarnessError::new("TERMINAL_NO_PID", "terminal has no process id"))?;
        unsafe {
            libc::kill(-(pid as i32), sig);
        }
        Ok(())
    }

    pub fn close(&self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        *self.exited.lock().unwrap() = true;
    }

    pub fn is_exited(&self) -> bool {
        *self.exited.lock().unwrap()
    }

    pub fn info(&self) -> TerminalInfo {
        TerminalInfo {
            id: self.id.clone(),
            kind: self.kind.clone(),
            name: self.name.clone(),
            cwd: self.cwd.clone(),
            created_at: self.created_at,
            exited: self.is_exited(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub cwd: String,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    pub exited: bool,
}

#[derive(Clone, Default)]
pub struct TerminalManager {
    sessions: Arc<StdMutex<BTreeMap<String, Arc<TerminalSession>>>>,
}

impl TerminalManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(
        &self,
        owner_session: &str,
        kind: &str,
        name: Option<String>,
        cwd: &std::path::Path,
        env: Vec<(String, String)>,
    ) -> Result<Arc<TerminalSession>> {
        if kind != "shell" {
            return Err(HarnessError::new(
                "TERMINAL_UNKNOWN_TYPE",
                format!("terminal backend type \"{kind}\" is not registered"),
            ));
        }
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 24,
                cols: 120,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| HarnessError::new("TERMINAL_OPEN_FAILED", e.to_string()))?;
        let mut cmd = CommandBuilder::new("bash");
        cmd.arg("-i");
        cmd.cwd(cwd);
        cmd.env("TERM", "dumb");
        cmd.env("NO_COLOR", "1");
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| HarnessError::new("TERMINAL_SPAWN_FAILED", e.to_string()))?;
        drop(pair.slave);
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| HarnessError::new("TERMINAL_OPEN_FAILED", e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| HarnessError::new("TERMINAL_OPEN_FAILED", e.to_string()))?;
        let os_pid = child.process_id();
        let output = Arc::new(StdMutex::new(Vec::new()));
        let out_clone = output.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut guard = out_clone.lock().unwrap();
                        guard.extend_from_slice(&buf[..n]);
                        if guard.len() > 512 * 1024 {
                            let drop = guard.len() - 256 * 1024;
                            guard.drain(..drop);
                        }
                    }
                }
            }
        });
        let id = random_id("terminal");
        let session = Arc::new(TerminalSession {
            id: id.clone(),
            kind: "shell".into(),
            name,
            owner_session: owner_session.to_string(),
            cwd: cwd.to_string_lossy().to_string(),
            created_at: now_ms(),
            writer: StdMutex::new(writer),
            output,
            child: Arc::new(StdMutex::new(child)),
            _master: StdMutex::new(pair.master),
            pid: os_pid,
            exited: Arc::new(StdMutex::new(false)),
        });
        self.sessions.lock().unwrap().insert(id, session.clone());
        Ok(session)
    }

    pub fn get(&self, id: &str) -> Result<Arc<TerminalSession>> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| HarnessError::new("TERMINAL_NOT_FOUND", format!("unknown terminal session \"{id}\"")))
    }

    pub fn list_for(&self, owner_session: &str) -> Vec<TerminalInfo> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.owner_session == owner_session)
            .map(|s| s.info())
            .collect()
    }

    pub fn list_all(&self) -> Vec<TerminalInfo> {
        self.sessions.lock().unwrap().values().map(|s| s.info()).collect()
    }

    pub fn close(&self, id: &str) -> Result<()> {
        let session = self.get(id)?;
        session.close();
        self.sessions.lock().unwrap().remove(id);
        Ok(())
    }

    pub fn close_for_session(&self, owner_session: &str) {
        let ids: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.owner_session == owner_session)
            .map(|s| s.id.clone())
            .collect();
        for id in ids {
            let _ = self.close(&id);
        }
    }

    pub fn shutdown(&self) {
        let sessions: Vec<Arc<TerminalSession>> = self.sessions.lock().unwrap().values().cloned().collect();
        for s in sessions {
            s.close();
        }
        self.sessions.lock().unwrap().clear();
    }
}

// Keep PathBuf used for API clarity in caller imports.
#[allow(dead_code)]
fn _path_hint(_: PathBuf) {}
