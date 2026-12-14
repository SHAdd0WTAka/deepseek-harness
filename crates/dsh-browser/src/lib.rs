//! Rust browser-use provider over the Chrome DevTools Protocol (CDP).
//! Launches a managed headless Chromium instance and exposes navigation,
//! JavaScript evaluation, screenshots, and tab management.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use dsh_core::{HarnessError, Result, random_id};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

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

fn find_chrome() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("DSH_BROWSER_CHROME") {
        if !explicit.trim().is_empty() {
            let p = PathBuf::from(explicit);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "chrome",
        "microsoft-edge",
    ] {
        if let Some(p) = which(name) {
            return Some(p);
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct BrowserOptions {
    pub executable: Option<PathBuf>,
    pub extra_args: Vec<String>,
    pub default_timeout_ms: u64,
}

impl Default for BrowserOptions {
    fn default() -> Self {
        Self {
            executable: None,
            extra_args: Vec::new(),
            default_timeout_ms: 30_000,
        }
    }
}

pub struct BrowserSession {
    pub port: u16,
    pub profile_dir: PathBuf,
    pub target_id: String,
    child: Child,
    ws: Mutex<Ws>,
    next_id: AtomicU64,
    timeout: Duration,
}

impl BrowserSession {
    pub async fn launch(opts: BrowserOptions) -> Result<Arc<Self>> {
        let chrome = opts
            .executable
            .or_else(find_chrome)
            .ok_or_else(|| {
                HarnessError::new(
                    "BROWSER_UNAVAILABLE",
                    "no Chromium/Chrome executable found (set DSH_BROWSER_CHROME)",
                )
            })?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let profile_dir = dsh_config::dsh_home()
            .join("browser")
            .join(format!("profile-{}", random_id("session")));
        tokio::fs::create_dir_all(&profile_dir).await?;
        let mut cmd = Command::new(&chrome);
        cmd.args([
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--disable-background-networking",
            "--disable-sync",
            "--no-first-run",
            "--no-default-browser-check",
            "--hide-scrollbars",
            &format!("--remote-debugging-port={port}"),
            &format!("--user-data-dir={}", profile_dir.display()),
        ]);
        cmd.args(&opts.extra_args);
        cmd.arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = cmd.spawn().map_err(|e| {
            HarnessError::new("BROWSER_UNAVAILABLE", format!("failed to launch {}: {e}", chrome.display()))
        })?;
        let client = reqwest::Client::new();
        let mut ready = false;
        for _ in 0..100 {
            if let Ok(resp) = client.get(format!("http://127.0.0.1:{port}/json/version")).send().await {
                if resp.status().is_success() {
                    ready = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if !ready {
            return Err(HarnessError::new(
                "BROWSER_UNAVAILABLE",
                "Chromium DevTools endpoint did not become ready",
            ));
        }
        let tabs = list_tabs_http(port).await?;
        let page = tabs
            .as_array()
            .and_then(|a| a.iter().find(|t| t.get("type").and_then(Value::as_str) == Some("page")))
            .cloned()
            .unwrap_or(Value::Null);
        let ws_url = page
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| HarnessError::new("BROWSER_UNAVAILABLE", "no page target WebSocket URL"))?;
        let target_id = page
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let (ws, _) = connect_async(&ws_url)
            .await
            .map_err(|e| HarnessError::new("BROWSER_UNAVAILABLE", format!("CDP websocket connect failed: {e}")))?;
        let session = Arc::new(Self {
            port,
            profile_dir,
            target_id,
            child,
            ws: Mutex::new(ws),
            next_id: AtomicU64::new(1),
            timeout: Duration::from_millis(opts.default_timeout_ms.max(1000)),
        });
        let _ = session.send("Page.enable", json!({})).await;
        let _ = session.send("Runtime.enable", json!({})).await;
        Ok(session)
    }

    pub async fn send(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut ws = self.ws.lock().await;
        let frame = json!({"id": id, "method": method, "params": params});
        let text = serde_json::to_string(&frame)?;
        tokio::time::timeout(self.timeout, ws.send(Message::Text(text.into())))
            .await
            .map_err(|_| HarnessError::new("BROWSER_TIMEOUT", "CDP send timed out"))?
            .map_err(|e| HarnessError::new("BROWSER_CDP_ERROR", e.to_string()))?;
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(HarnessError::new("BROWSER_TIMEOUT", format!("CDP {method} timed out")));
            }
            let msg = tokio::time::timeout(remaining, ws.next())
                .await
                .map_err(|_| HarnessError::new("BROWSER_TIMEOUT", format!("CDP {method} timed out")))?
                .ok_or_else(|| HarnessError::new("BROWSER_CDP_ERROR", "CDP websocket closed"))?
                .map_err(|e| HarnessError::new("BROWSER_CDP_ERROR", e.to_string()))?;
            let Message::Text(text) = msg else { continue };
            let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = value.get("error") {
                let message = err.get("message").and_then(Value::as_str).unwrap_or("CDP error");
                return Err(HarnessError::new("BROWSER_CDP_ERROR", message.to_string()));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Connect the websocket to a different page target (tab switching).
    pub async fn switch_target(&self, target_id: &str) -> Result<()> {
        let tabs = list_tabs_http(self.port).await?;
        let Some(tab) = tabs
            .as_array()
            .and_then(|a| a.iter().find(|t| t.get("id").and_then(Value::as_str) == Some(target_id)))
        else {
            return Err(HarnessError::new("BROWSER_TAB_NOT_FOUND", "target tab was not found"));
        };
        let ws_url = tab
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::new("BROWSER_UNAVAILABLE", "target has no websocket URL"))?;
        let (ws, _) = connect_async(ws_url)
            .await
            .map_err(|e| HarnessError::new("BROWSER_UNAVAILABLE", e.to_string()))?;
        *self.ws.lock().await = ws;
        let _ = self.send("Page.enable", json!({})).await;
        let _ = self.send("Runtime.enable", json!({})).await;
        Ok(())
    }

    pub async fn navigate(&self, url: &str) -> Result<Value> {
        let _ = self.send("Page.navigate", json!({"url": url})).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(state) = self.evaluate("document.readyState").await {
                if state.as_str() == Some("complete") {
                    break;
                }
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let title = self
            .evaluate("document.title")
            .await
            .unwrap_or(Value::Null);
        let current_url = self
            .evaluate("location.href")
            .await
            .unwrap_or_else(|_| Value::String(url.to_string()));
        Ok(json!({
            "url": current_url,
            "title": title,
            "readyState": self.evaluate("document.readyState").await.unwrap_or(Value::Null),
        }))
    }

    pub async fn evaluate(&self, expression: &str) -> Result<Value> {
        let result = self
            .send(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "awaitPromise": true,
                    "returnByValue": true,
                    "userGesture": true,
                }),
            )
            .await?;
        if let Some(exc) = result.get("exceptionDetails") {
            let message = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("JavaScript evaluation threw");
            return Err(HarnessError::new("BROWSER_EVAL_ERROR", message.to_string()));
        }
        let remote = result.get("result").cloned().unwrap_or(Value::Null);
        if remote.get("unserializableValue").is_some() {
            return Ok(remote.get("unserializableValue").cloned().unwrap_or(Value::Null));
        }
        Ok(remote.get("value").cloned().unwrap_or(Value::Null))
    }

    pub async fn screenshot(&self, path: &std::path::Path, full_page: bool) -> Result<PathBuf> {
        let params = if full_page {
            let metrics = self
                .send(
                    "Page.getLayoutMetrics",
                    json!({}),
                )
                .await
                .unwrap_or(Value::Null);
            let width = metrics
                .pointer("/cssContentSize/width")
                .and_then(Value::as_f64)
                .unwrap_or(1280.0);
            let height = metrics
                .pointer("/cssContentSize/height")
                .and_then(Value::as_f64)
                .unwrap_or(800.0);
            json!({
                "format": "png",
                "captureBeyondViewport": true,
                "clip": {"x": 0, "y": 0, "width": width, "height": height, "scale": 1}
            })
        } else {
            json!({"format": "png"})
        };
        let result = self.send("Page.captureScreenshot", params).await?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::new("BROWSER_SCREENSHOT_FAILED", "CDP returned no image data"))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| HarnessError::new("BROWSER_SCREENSHOT_FAILED", e.to_string()))?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut file = tokio::fs::File::create(path).await?;
        file.write_all(&bytes).await?;
        file.flush().await?;
        Ok(path.to_path_buf())
    }

    pub async fn list_tabs(&self) -> Result<Value> {
        list_tabs_http(self.port).await
    }

    pub async fn new_tab(&self, url: &str) -> Result<Value> {
        let client = reqwest::Client::new();
        let resp = client
            .put(format!("http://127.0.0.1:{}/json/new?{}", self.port, url))
            .send()
            .await
            .map_err(|e| HarnessError::new("BROWSER_CDP_ERROR", e.to_string()))?;
        let tab: Value = resp
            .json()
            .await
            .map_err(|e| HarnessError::new("BROWSER_CDP_ERROR", e.to_string()))?;
        Ok(tab)
    }

    pub async fn close_tab(&self, target_id: &str) -> Result<()> {
        let client = reqwest::Client::new();
        let _ = client
            .get(format!("http://127.0.0.1:{}/json/close/{}", self.port, target_id))
            .send()
            .await
            .map_err(|e| HarnessError::new("BROWSER_CDP_ERROR", e.to_string()))?;
        Ok(())
    }

    pub async fn close(&mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        let _ = tokio::fs::remove_dir_all(&self.profile_dir).await;
    }
}

async fn list_tabs_http(port: u16) -> Result<Value> {
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await
        .map_err(|e| HarnessError::new("BROWSER_CDP_ERROR", e.to_string()))?;
    let value: Value = resp
        .json()
        .await
        .map_err(|e| HarnessError::new("BROWSER_CDP_ERROR", e.to_string()))?;
    Ok(value)
}
