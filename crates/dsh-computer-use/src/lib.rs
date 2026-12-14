//! Native computer-use provider for X11 desktops (Linux) backed by the system
//! `xdotool`, `scrot`, and ImageMagick `import` commands.

use std::path::{Path, PathBuf};

use dsh_core::{HarnessError, Result};
use serde_json::{Value, json};
use tokio::process::Command;

#[derive(Clone, Default)]
pub struct ComputerUse;

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn require_display() -> Result<()> {
    let has = std::env::var("DISPLAY").map(|d| !d.trim().is_empty()).unwrap_or(false)
        || std::env::var("WAYLAND_DISPLAY").map(|d| !d.trim().is_empty()).unwrap_or(false);
    if !has {
        return Err(HarnessError::new(
            "COMPUTER_USE_UNAVAILABLE",
            "no graphical display is available (DISPLAY/WAYLAND_DISPLAY unset)",
        ));
    }
    Ok(())
}

impl ComputerUse {
    pub fn available() -> bool {
        which("xdotool").is_some() && require_display().is_ok()
    }

    async fn run_xdotool(args: &[String]) -> Result<String> {
        require_display()?;
        let bin = which("xdotool").ok_or_else(|| {
            HarnessError::new("COMPUTER_USE_UNAVAILABLE", "xdotool is not installed")
        })?;
        let output = Command::new(bin)
            .args(args)
            .output()
            .await
            .map_err(|e| HarnessError::new("COMPUTER_USE_FAILED", format!("xdotool failed: {e}")))?;
        if !output.status.success() {
            return Err(HarnessError::new(
                "COMPUTER_USE_FAILED",
                format!(
                    "xdotool failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub async fn screenshot(&self, path: &Path) -> Result<PathBuf> {
        require_display()?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let scrot = which("scrot");
        if let Some(scrot) = scrot {
            let status = Command::new(scrot)
                .args(["-o", "-z"])
                .arg(path)
                .status()
                .await
                .map_err(|e| HarnessError::new("COMPUTER_USE_FAILED", e.to_string()))?;
            if status.success() && path.is_file() {
                return Ok(path.to_path_buf());
            }
        }
        if let Some(import) = which("import") {
            let status = Command::new(import)
                .args(["-window", "root"])
                .arg(path)
                .status()
                .await
                .map_err(|e| HarnessError::new("COMPUTER_USE_FAILED", e.to_string()))?;
            if status.success() && path.is_file() {
                return Ok(path.to_path_buf());
            }
        }
        Err(HarnessError::new(
            "COMPUTER_USE_UNAVAILABLE",
            "no screenshot backend (scrot or ImageMagick import) is available",
        ))
    }

    pub async fn move_mouse(&self, x: i64, y: i64) -> Result<()> {
        Self::run_xdotool(&["mousemove".into(), x.to_string(), y.to_string()]).await?;
        Ok(())
    }

    pub async fn click(&self, x: Option<i64>, y: Option<i64>, button: u8, clicks: u8) -> Result<()> {
        if let (Some(x), Some(y)) = (x, y) {
            self.move_mouse(x, y).await?;
        }
        if !(1..=5).contains(&button) {
            return Err(HarnessError::invalid_args("button must be 1..5"));
        }
        let clicks = clicks.clamp(1, 10);
        Self::run_xdotool(&[
            "click".into(),
            "--repeat".into(),
            clicks.to_string(),
            "--delay".into(),
            "80".into(),
            button.to_string(),
        ])
        .await?;
        Ok(())
    }

    pub async fn type_text(&self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        Self::run_xdotool(&[
            "type".into(),
            "--delay".into(),
            "12".into(),
            "--".into(),
            text.to_string(),
        ])
        .await?;
        Ok(())
    }

    pub async fn key(&self, combo: &str) -> Result<()> {
        if combo.trim().is_empty() {
            return Err(HarnessError::invalid_args("key combo must be non-empty"));
        }
        Self::run_xdotool(&["key".into(), "--".into(), combo.to_string()]).await?;
        Ok(())
    }

    pub async fn scroll(&self, direction: &str, amount: u32) -> Result<()> {
        let button = match direction {
            "up" => 4,
            "down" => 5,
            "left" => 6,
            "right" => 7,
            other => {
                return Err(HarnessError::invalid_args(format!(
                    "direction must be up, down, left, or right (got \"{other}\")"
                )));
            }
        };
        let clicks = amount.clamp(1, 50);
        Self::run_xdotool(&[
            "click".into(),
            "--repeat".into(),
            clicks.to_string(),
            "--delay".into(),
            "40".into(),
            button.to_string(),
        ])
        .await?;
        Ok(())
    }

    pub async fn windows(&self) -> Result<Value> {
        let ids = Self::run_xdotool(&[
            "search".into(),
            "--onlyvisible".into(),
            "--name".into(),
            ".*".into(),
        ])
        .await?;
        let mut out = Vec::new();
        for id in ids.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let name = Self::run_xdotool(&["getwindowname".into(), id.to_string()])
                .await
                .unwrap_or_default();
            let geo = Self::run_xdotool(&["getwindowgeometry".into(), "--shell".into(), id.to_string()])
                .await
                .unwrap_or_default();
            let mut x = 0i64;
            let mut y = 0i64;
            let mut width = 0i64;
            let mut height = 0i64;
            for line in geo.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let n = v.trim().parse::<i64>().unwrap_or(0);
                    match k.trim() {
                        "X" => x = n,
                        "Y" => y = n,
                        "WIDTH" => width = n,
                        "HEIGHT" => height = n,
                        _ => {}
                    }
                }
            }
            if !name.is_empty() {
                out.push(json!({
                    "id": id, "title": name, "x": x, "y": y, "width": width, "height": height
                }));
            }
        }
        Ok(Value::Array(out))
    }

    pub async fn activate_window(&self, id: &str) -> Result<()> {
        Self::run_xdotool(&["windowactivate".into(), "--sync".into(), id.to_string()]).await?;
        Ok(())
    }

    pub async fn display_geometry(&self) -> Result<(u32, u32)> {
        let out = Self::run_xdotool(&["getdisplaygeometry".into()]).await?;
        let mut parts = out.split_whitespace();
        let w = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let h = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        Ok((w, h))
    }
}
