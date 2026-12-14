//! POSIX remote execution host over the system OpenSSH client. Provides
//! remote command execution and simple file reads/writes/lists.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use dsh_config::SshHostSettings;
use dsh_core::{HarnessError, Result};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct SshHost {
    pub name: String,
    pub config: SshHostSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "_-./:@%+=,".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

impl SshHost {
    pub fn new(name: &str, config: &SshHostSettings) -> Self {
        Self {
            name: name.to_string(),
            config: config.clone(),
        }
    }

    pub fn destination(&self) -> String {
        match &self.config.user {
            Some(user) if !user.is_empty() => format!("{user}@{}", self.config.host),
            _ => self.config.host.clone(),
        }
    }

    pub fn ssh_argv(&self, remote_command: &str) -> Vec<String> {
        let mut argv = vec![
            "ssh".to_string(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "StrictHostKeyChecking=accept-new".into(),
            "-o".into(),
            "ConnectTimeout=15".into(),
        ];
        if let Some(port) = self.config.port {
            argv.push("-p".into());
            argv.push(port.to_string());
        }
        if let Some(identity) = &self.config.identity_file {
            if !identity.trim().is_empty() {
                let expanded = if let Some(rest) = identity.strip_prefix("~/") {
                    dsh_config::home_dir().join(rest)
                } else {
                    PathBuf::from(identity)
                };
                argv.push("-i".into());
                argv.push(expanded.to_string_lossy().to_string());
            }
        }
        argv.push(self.destination());
        argv.push(remote_command.to_string());
        argv
    }

    pub fn remote_command(&self, cwd: &str, command: &str) -> String {
        let dir = if cwd.trim().is_empty() {
            self.config.cwd.clone().unwrap_or_else(|| ".".into())
        } else {
            cwd.to_string()
        };
        format!("cd {} && {}", shell_quote(&dir), command)
    }

    pub async fn exec(&self, command: &str, timeout_ms: u64) -> Result<SshOutput> {
        if self.config.host.trim().is_empty() {
            return Err(HarnessError::new("HOST_INVALID", "SSH host has no address"));
        }
        let remote = self.remote_command(
            self.config.cwd.as_deref().unwrap_or("."),
            &format!("bash -lc {}", shell_quote(command)),
        );
        let argv = self.ssh_argv(&remote);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = cmd
            .spawn()
            .map_err(|e| HarnessError::new("SSH_SPAWN_FAILED", format!("failed to start ssh: {e}")))?;
        let out = tokio::time::timeout(Duration::from_millis(timeout_ms.max(1000)), child.wait_with_output())
            .await
            .map_err(|_| HarnessError::new("SSH_TIMEOUT", "SSH command timed out"))?
            .map_err(|e| HarnessError::new("SSH_FAILED", e.to_string()))?;
        let exit_code = out.status.code();
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if exit_code == Some(255) {
            return Err(HarnessError::new(
                "SSH_CONNECTION_FAILED",
                format!("SSH connection to {} failed: {}", self.name, stderr.trim()),
            ));
        }
        Ok(SshOutput {
            exit_code,
            stdout,
            stderr,
        })
    }

    pub async fn exec_raw_argv(&self, cwd: &str, remote_shell_command: &str) -> Vec<String> {
        let remote = self.remote_command(cwd, remote_shell_command);
        self.ssh_argv(&remote)
    }

    pub async fn read_file(&self, path: &str) -> Result<String> {
        let escaped = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".into());
        // Use python3 if available remotely for exact byte reads; fall back to base64 shell tools.
        let script = format!(
            "if command -v base64 >/dev/null 2>&1; then base64 < {escaped} | tr -d '\\n' ; else cat {escaped}; fi"
        );
        let out = self.exec(&script, 60_000).await?;
        if out.exit_code != Some(0) {
            return Err(HarnessError::new(
                "FS_IO_ERROR",
                format!("cannot read remote \"{path}\": {}", out.stderr.trim()),
            ));
        }
        if let Ok(bytes) = base64_decode_guess(&out.stdout) {
            return Ok(String::from_utf8_lossy(&bytes).to_string());
        }
        Ok(out.stdout)
    }

    pub async fn write_file(&self, path: &str, content: &str) -> Result<()> {
        let escaped = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".into());
        let remote = self.remote_command(
            self.config.cwd.as_deref().unwrap_or("."),
            &format!(
                "mkdir -p \"$(dirname {escaped})\" && cat > {escaped}",
            ),
        );
        let argv = self.ssh_argv(&remote);
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| HarnessError::new("SSH_SPAWN_FAILED", e.to_string()))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(content.as_bytes()).await;
        }
        let out = child
            .wait_with_output()
            .await
            .map_err(|e| HarnessError::new("SSH_FAILED", e.to_string()))?;
        if !out.status.success() {
            return Err(HarnessError::new(
                "FS_IO_ERROR",
                format!("cannot write remote \"{path}\": {}", String::from_utf8_lossy(&out.stderr).trim()),
            ));
        }
        Ok(())
    }

    pub async fn list_dir(&self, path: &str) -> Result<String> {
        let escaped = serde_json::to_string(path).unwrap_or_else(|_| "\"\"".into());
        let out = self.exec(&format!("ls -la -- {escaped}"), 30_000).await?;
        if out.exit_code != Some(0) {
            return Err(HarnessError::new(
                "FS_IO_ERROR",
                format!("cannot list remote \"{path}\": {}", out.stderr.trim()),
            ));
        }
        Ok(out.stdout)
    }
}

fn base64_decode_guess(text: &str) -> std::result::Result<Vec<u8>, ()> {
    let trimmed: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')) {
        return Err(());
    }
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.decode(trimmed).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_and_argv() {
        assert_eq!(shell_quote("plain"), "plain");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        let host = SshHost::new(
            "build",
            &SshHostSettings {
                host: "10.0.0.5".into(),
                port: Some(2222),
                user: Some("dev".into()),
                identity_file: Some("/tmp/key".into()),
                cwd: Some("/srv/app".into()),
            },
        );
        let argv = host.ssh_argv("echo hi");
        assert!(argv.contains(&"2222".to_string()));
        assert!(argv.contains(&"dev@10.0.0.5".to_string()));
        assert!(argv.contains(&"/tmp/key".to_string()));
        assert_eq!(argv.last().unwrap(), "echo hi");
    }
}
