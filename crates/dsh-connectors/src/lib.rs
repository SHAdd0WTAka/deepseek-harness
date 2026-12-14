//! Third-party IM connectors and message store for the `im_*` tools.
//! Supports outgoing webhook delivery for Feishu/Lark, WeCom, DingTalk, Slack,
//! Discord, and generic JSON webhooks, plus a local durable per-chat transcript.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use dsh_config::ImConnectorSettings;
use dsh_core::{HarnessError, Result, now_ms, random_id};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImMessage {
    pub id: String,
    pub seq: u64,
    pub connector: String,
    pub chat: String,
    #[serde(default)]
    pub sender: String,
    #[serde(rename = "senderName", default)]
    pub sender_name: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, rename = "replyTo")]
    pub reply_to: Option<String>,
    #[serde(default, rename = "mediaType")]
    pub media_type: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default, rename = "fileName")]
    pub file_name: Option<String>,
    #[serde(default, rename = "time")]
    pub time: u64,
}

#[derive(Clone)]
pub struct ImService {
    connectors: Arc<BTreeMap<String, ImConnectorSettings>>,
    store_root: PathBuf,
    messages: Arc<Mutex<HashMap<String, Vec<ImMessage>>>>,
    client: reqwest::Client,
}

impl ImService {
    pub fn new(connectors: BTreeMap<String, ImConnectorSettings>, store_root: PathBuf) -> Self {
        Self {
            connectors: Arc::new(connectors),
            store_root,
            messages: Arc::new(Mutex::new(HashMap::new())),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }

    pub fn connector_names(&self) -> Vec<String> {
        self.connectors.keys().cloned().collect()
    }

    pub fn connector(&self, name: Option<&str>) -> Result<(String, ImConnectorSettings)> {
        let key = match name {
            Some(n) if !n.trim().is_empty() => n.trim().to_string(),
            _ => self
                .connectors
                .keys()
                .next()
                .cloned()
                .ok_or_else(|| HarnessError::new("IM_NO_CONNECTOR", "no IM connector is configured"))?,
        };
        let cfg = self.connectors.get(&key).cloned().ok_or_else(|| {
            HarnessError::new("IM_CONNECTOR_NOT_FOUND", format!("unknown IM connector \"{key}\""))
        })?;
        Ok((key, cfg))
    }

    fn chat_dir(&self, connector: &str, chat: &str) -> PathBuf {
        let safe = |s: &str| -> String {
            s.chars()
                .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' })
                .collect()
        };
        self.store_root.join(safe(connector)).join(format!("{}.jsonl", safe(chat)))
    }

    fn load_chat(&self, connector: &str, chat: &str) -> Vec<ImMessage> {
        let key = format!("{connector}|{chat}");
        if let Some(existing) = self.messages.lock().unwrap().get(&key) {
            return existing.clone();
        }
        let path = self.chat_dir(connector, chat);
        let mut out = Vec::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Ok(msg) = serde_json::from_str::<ImMessage>(line) {
                    out.push(msg);
                }
            }
        }
        self.messages.lock().unwrap().insert(key, out.clone());
        out
    }

    fn append_message(&self, msg: ImMessage) -> Result<ImMessage> {
        let key = format!("{}|{}", msg.connector, msg.chat);
        let path = self.chat_dir(&msg.connector, &msg.chat);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
        serde_json::to_writer(&mut file, &msg)?;
        file.write_all(b"\n")?;
        self.messages.lock().unwrap().entry(key).or_default().push(msg.clone());
        Ok(msg)
    }

    pub fn record_inbound(
        &self,
        connector: &str,
        chat: &str,
        sender: &str,
        sender_name: &str,
        text: &str,
    ) -> Result<ImMessage> {
        let seq = self.load_chat(connector, chat).len() as u64 + 1;
        let msg = ImMessage {
            id: random_id("im"),
            seq,
            connector: connector.to_string(),
            chat: chat.to_string(),
            sender: sender.to_string(),
            sender_name: sender_name.to_string(),
            text: text.to_string(),
            reply_to: None,
            media_type: None,
            path: None,
            file_name: None,
            time: now_ms(),
        };
        self.append_message(msg)
    }

    pub async fn send(&self, connector: Option<&str>, chat: Option<&str>, text: &str, reply_to: Option<&str>) -> Result<ImMessage> {
        if text.trim().is_empty() {
            return Err(HarnessError::invalid_args("text must be non-empty"));
        }
        let (name, cfg) = self.connector(connector)?;
        let chat_key = chat.filter(|c| !c.trim().is_empty()).unwrap_or("home").to_string();
        let payload = match cfg.kind.to_ascii_lowercase().as_str() {
            "feishu" | "lark" => json!({"msg_type": "text", "content": {"text": text}}),
            "wecom" | "wechat-work" => json!({"msgtype": "text", "text": {"content": text}}),
            "dingtalk" | "ding" => json!({"msgtype": "text", "text": {"content": text}}),
            "slack" => json!({"text": text}),
            "discord" => json!({"content": text}),
            _ => json!({"connector": name, "chat": chat_key, "text": text, "replyTo": reply_to}),
        };
        let mut req = self.client.post(&cfg.webhook_url).json(&payload);
        if let Some(secret) = &cfg.secret {
            req = req.header("x-connector-secret", secret);
        }
        let resp = req.send().await.map_err(|e| {
            HarnessError::new("IM_SEND_FAILED", format!("webhook request failed: {e}"))
        })?;
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(HarnessError::new(
                "IM_SEND_FAILED",
                format!("webhook returned HTTP {}: {body_text}", status.as_u16()),
            ));
        }
        // Some platforms return HTTP 200 with a non-zero error code in JSON.
        if let Ok(body) = serde_json::from_str::<Value>(&body_text) {
            let err_code = body.get("code").and_then(Value::as_i64).or_else(|| body.get("errcode").and_then(Value::as_i64));
            if let Some(code) = err_code {
                if code != 0 && body.get("ok").and_then(Value::as_bool) != Some(true) {
                    return Err(HarnessError::new(
                        "IM_SEND_FAILED",
                        format!("webhook rejected message (code {code}): {body_text}"),
                    ));
                }
            }
        }
        let _ = reply_to;
        let seq = self.load_chat(&name, &chat_key).len() as u64 + 1;
        let msg = ImMessage {
            id: random_id("im"),
            seq,
            connector: name,
            chat: chat_key,
            sender: "bot".into(),
            sender_name: "bot".into(),
            text: text.to_string(),
            reply_to: reply_to.map(str::to_string),
            media_type: None,
            path: None,
            file_name: None,
            time: now_ms(),
        };
        self.append_message(msg)
    }

    pub async fn send_file(&self, connector: Option<&str>, chat: Option<&str>, file_path: &Path, caption: Option<&str>) -> Result<ImMessage> {
        if !file_path.is_file() {
            return Err(HarnessError::new("FS_NOT_FOUND", format!("file \"{}\" does not exist", file_path.display())));
        }
        let meta = std::fs::metadata(file_path)?;
        if meta.len() > 10 * 1024 * 1024 {
            return Err(HarnessError::new("IM_FILE_TOO_LARGE", "file exceeds 10 MB webhook limit"));
        }
        let bytes = std::fs::read(file_path)?;
        let (name, cfg) = self.connector(connector)?;
        let chat_key = chat.filter(|c| !c.trim().is_empty()).unwrap_or("home").to_string();
        let file_name = file_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into());
        let payload = json!({
            "connector": name,
            "chat": chat_key,
            "msg_type": "file",
            "filename": file_name,
            "caption": caption,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
        });
        let resp = self
            .client
            .post(&cfg.webhook_url)
            .json(&payload)
            .send()
            .await
            .map_err(|e| HarnessError::new("IM_SEND_FAILED", e.to_string()))?;
        if !resp.status().is_success() {
            return Err(HarnessError::new(
                "IM_SEND_FAILED",
                format!("webhook returned HTTP {}", resp.status().as_u16()),
            ));
        }
        // Persist a local copy for im_read_file.
        let stored_dir = self.store_root.join("files");
        std::fs::create_dir_all(&stored_dir)?;
        let id = random_id("im");
        let stored = stored_dir.join(format!("{id}-{file_name}"));
        std::fs::write(&stored, &bytes)?;
        let seq = self.load_chat(&name, &chat_key).len() as u64 + 1;
        let msg = ImMessage {
            id,
            seq,
            connector: name,
            chat: chat_key,
            sender: "bot".into(),
            sender_name: "bot".into(),
            text: caption.unwrap_or("").to_string(),
            reply_to: None,
            media_type: Some("file".into()),
            path: Some(stored.to_string_lossy().to_string()),
            file_name: Some(file_name),
            time: now_ms(),
        };
        self.append_message(msg)
    }

    pub fn history(&self, connector: Option<&str>, chat: Option<&str>, before: Option<u64>, after: Option<u64>, limit: usize) -> Result<Vec<ImMessage>> {
        let (name, _) = self.connector(connector)?;
        let chat_key = chat.filter(|c| !c.trim().is_empty()).unwrap_or("home");
        let mut msgs: Vec<ImMessage> = self
            .load_chat(&name, chat_key)
            .into_iter()
            .filter(|m| before.map(|b| m.seq < b).unwrap_or(true) && after.map(|a| m.seq > a).unwrap_or(true))
            .collect();
        let limit = limit.clamp(1, 200);
        if msgs.len() > limit {
            msgs = msgs.split_off(msgs.len() - limit);
        }
        Ok(msgs)
    }

    pub fn find(&self, connector: Option<&str>, chat: Option<&str>, message: &str) -> Result<ImMessage> {
        let (name, _) = self.connector(connector)?;
        let chat_key = chat.filter(|c| !c.trim().is_empty()).unwrap_or("home");
        let msgs = self.load_chat(&name, chat_key);
        if let Some(m) = msgs.iter().find(|m| m.id == message) {
            return Ok(m.clone());
        }
        if let Ok(seq) = message.parse::<u64>() {
            if let Some(m) = msgs.iter().find(|m| m.seq == seq) {
                return Ok(m.clone());
            }
        }
        Err(HarnessError::new("IM_MESSAGE_NOT_FOUND", format!("message \"{message}\" was not found")))
    }

    pub fn members(&self, connector: Option<&str>, chat: Option<&str>, query: Option<&str>) -> Result<Vec<Value>> {
        let (name, _) = self.connector(connector)?;
        let chat_key = chat.filter(|c| !c.trim().is_empty()).unwrap_or("home");
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for m in self.load_chat(&name, chat_key) {
            if m.sender.is_empty() || m.sender == "bot" {
                continue;
            }
            seen.entry(m.sender.clone()).or_insert(m.sender_name);
        }
        let q = query.map(|s| s.to_lowercase());
        let out = seen
            .into_iter()
            .filter(|(id, name)| match &q {
                Some(q) => id.to_lowercase().contains(q) || name.to_lowercase().contains(q),
                None => true,
            })
            .map(|(id, name)| json!({"id": id, "name": name}))
            .collect();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn webhook_send_history_and_inbound_store() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                        }
                    }
                    if let Some(he) = header_end {
                        let headers = String::from_utf8_lossy(&data[..he]).to_lowercase();
                        let len = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if data.len() >= he + len {
                            let body = String::from_utf8_lossy(&data[he..he + len]).to_string();
                            let _ = tx.send(body);
                            break;
                        }
                    }
                }
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"code\":0} ")
                    .await;
            }
        });
        let tmp = tempfile_dir();
        let mut connectors = BTreeMap::new();
        connectors.insert(
            "team".to_string(),
            ImConnectorSettings {
                kind: "feishu".into(),
                webhook_url: format!("http://127.0.0.1:{port}/hook"),
                secret: None,
                label: None,
            },
        );
        let service = ImService::new(connectors, tmp.join("im"));
        let msg = service.send(Some("team"), Some("chat-1"), "hello webhook", None).await.unwrap();
        assert_eq!(msg.chat, "chat-1");
        let body = rx.recv().await.unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["msg_type"], "text");
        assert_eq!(parsed["content"]["text"], "hello webhook");
        service.record_inbound("team", "chat-1", "u1", "Alice", "hi bot").unwrap();
        service.record_inbound("team", "chat-1", "u2", "Bob", "hi again").unwrap();
        let history = service.history(Some("team"), Some("chat-1"), None, None, 10).unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].text, "hello webhook");
        let found = service.find(Some("team"), Some("chat-1"), "2").unwrap();
        assert_eq!(found.text, "hi bot");
        let members = service.members(Some("team"), Some("chat-1"), Some("ali")).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0]["name"], "Alice");
        // send_file persists a local copy and posts base64 payload.
        let file = tmp.join("report.txt");
        std::fs::write(&file, b"file-bytes").unwrap();
        let fm = service.send_file(Some("team"), Some("chat-1"), &file, Some("report")).await.unwrap();
        assert_eq!(fm.media_type.as_deref(), Some("file"));
        assert!(Path::new(fm.path.as_ref().unwrap()).is_file());
        let _ = server.await;
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsh-connectors-test-{}", random_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
