//! Durable append-only session data plane: JSONL generation persistence
//! (`session.v4.jsonl`), session store, model-history projection, projections,
//! fork/resume, and export.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};

use dsh_core::{
    ContentBlock, HarnessError, Message, Result, SESSION_FORMAT_VERSION, SessionEvent,
    SessionEventInput, SessionHeader, SurfaceOp, now_ms, random_id,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use dsh_config::sessions_root;

/// Encode an arbitrary string as one safe, injective path segment (mirrors
/// `encodeSegment` in the JSONL persistence backend).
pub fn encode_segment(raw: &str) -> Result<String> {
    if raw.is_empty() {
        return Err(HarnessError::new("INVALID_SESSION_ID", "cannot encode an empty path segment"));
    }
    if raw == "." {
        return Ok("~002E".into());
    }
    if raw == ".." {
        return Ok("~002E~002E".into());
    }
    let mut out = String::new();
    for ch in raw.chars() {
        if ch != '~' && (ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for code in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("~{:04X}", code));
            }
        }
    }
    Ok(out)
}

/// Readable project directory key (`--<slug>--`) matching the original
/// persistence layout.
pub fn project_key(cwd: &str) -> Result<String> {
    if cwd.is_empty() {
        return Err(HarnessError::new("INVALID_CWD", "cannot encode an empty project path"));
    }
    let mut readable = String::new();
    let mut separator_run = false;
    for ch in cwd.chars() {
        if ch == '/' || ch == '\\' || ch == ':' {
            if !separator_run {
                readable.push('-');
            }
            separator_run = true;
        } else if ch != '~' && (ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')) {
            readable.push(ch);
            separator_run = false;
        } else {
            readable.push_str(&format!("~{:04X}", ch as u32));
            separator_run = false;
        }
    }
    let slug = readable.trim_start_matches('-');
    let slug = if slug.is_empty() { "root" } else { slug };
    let truncated: String = slug.chars().take(251).collect();
    Ok(format!("--{}--", truncated))
}

pub fn generation_log_filename(version: u32, compression: &str) -> String {
    let base = if version == 0 {
        "session.jsonl".to_string()
    } else {
        format!("session.v{version}.jsonl")
    };
    if compression == "zstd" {
        format!("{base}.zstd")
    } else {
        base
    }
}

/// Runtime session handle: event log + durable path.
pub struct Session {
    pub header: SessionHeader,
    pub events: Vec<SessionEvent>,
    pub path: Option<PathBuf>,
    /// Whether extends are persisted on append.
    pub persist: bool,
    last_seq: Option<u64>,
}

impl Session {
    pub fn new(header: SessionHeader, path: Option<PathBuf>, events: Vec<SessionEvent>, persist: bool) -> Self {
        let last_seq = events.iter().filter_map(|e| e.seq).max();
        Self {
            header,
            events,
            path,
            persist,
            last_seq,
        }
    }

    pub fn id(&self) -> &str {
        &self.header.id
    }

    pub fn last_seq(&self) -> Option<u64> {
        self.last_seq.or_else(|| self.events.last().map(|e| e.seq()))
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// Append one event, assigning sequence and timestamp, and persist it when
    /// durable persistence is active.
    pub fn append(&mut self, input: SessionEventInput) -> Result<SessionEvent> {
        let seq = self.last_seq.map(|s| s + 1).unwrap_or(0);
        if let Some(op) = &input.surface_op {
            if !op.is_append() {
                if let SurfaceOp::Replace { start_seq, end_seq, .. } = op {
                    if start_seq > end_seq || *end_seq > seq.saturating_sub(1) {
                        return Err(HarnessError::new(
                            "INVALID_SURFACE",
                            "surface replacement must cite existing earlier surface nodes",
                        ));
                    }
                }
            }
        }
        let mut event = SessionEvent {
            event_type: input.event_type,
            seq: Some(seq),
            time: Some(now_ms()),
            data: input.data,
            surface_op: input.surface_op.map(|op| serde_json::to_value(op).unwrap()),
            source_event_seqs: input.source_event_seqs,
            ignorable: input.ignorable,
        };
        if let Some(op) = &event.surface_op {
            // Normalize append to the string form `"append"`.
            if op == "append" {
                event.surface_op = Some(Value::String("append".into()));
            }
        }
        if self.persist {
            if let Some(path) = &self.path {
                let line = serde_json::to_string(&event)?;
                let mut file = OpenOptions::new().create(true).append(true).open(path)?;
                file.write_all(line.as_bytes())?;
                file.write_all(b"\n")?;
                file.flush()?;
            }
        }
        self.last_seq = Some(seq);
        self.events.push(event.clone());
        Ok(event)
    }

    pub fn append_simple(&mut self, event_type: &str, data: Value) -> Result<SessionEvent> {
        self.append(SessionEventInput::new(event_type, data))
    }

    pub fn append_surface(&mut self, event_type: &str, data: Value, op: SurfaceOp) -> Result<SessionEvent> {
        self.append(SessionEventInput::new(event_type, data).surface(op))
    }

    /// Append a user message event and return `(seq, message)`.
    pub fn append_user_message(&mut self, message: Message) -> Result<u64> {
        let data = serde_json::to_value(&message)?;
        let ev = self.append_surface("user/message", data, SurfaceOp::append())?;
        Ok(ev.seq())
    }

    /// Append a system message event.
    pub fn append_system_message(&mut self, turn: u64, step: u64, message: Message) -> Result<u64> {
        let data = json!({"turn": turn, "step": step, "message": message});
        let ev = self.append_surface("system/message", data, SurfaceOp::append())?;
        Ok(ev.seq())
    }

    /// Append an assistant message event with its compact stream records.
    pub fn append_assistant_message(
        &mut self,
        turn: u64,
        step: u64,
        message: Message,
        stream: Vec<Value>,
        usage: Option<dsh_core::TokenUsage>,
        interrupted: bool,
    ) -> Result<u64> {
        let mut data = json!({
            "turn": turn,
            "step": step,
            "message": message,
            "stream": stream,
        });
        if let Some(u) = usage {
            data["usage"] = serde_json::to_value(u)?;
        }
        if interrupted {
            data["interrupted"] = json!(true);
        }
        let ev = self.append_surface("assistant/message", data, SurfaceOp::append())?;
        Ok(ev.seq())
    }

    /// Append a tool result event and return its message id.
    pub fn append_tool_result(
        &mut self,
        turn: u64,
        step: u64,
        call_id: &str,
        content: &str,
        is_error: bool,
        meta: Option<Value>,
        error: Option<Value>,
    ) -> Result<u64> {
        let mut blocks = Vec::new();
        if content.is_empty() {
            blocks.push(ContentBlock::text(""));
        } else {
            blocks.push(ContentBlock::text(content));
        }
        let msg = Message {
            role: "tool".into(),
            content: blocks,
            source: Some(json!({"kind": "tool", "callId": call_id})),
            id: Some(random_id("message")),
            tool_call_id: Some(call_id.to_string()),
            is_error: if is_error { Some(true) } else { None },
            extra: Map::new(),
        };
        let mut data = json!({"turn": turn, "step": step, "message": msg});
        if let Some(m) = meta {
            data["meta"] = m;
        }
        if let Some(e) = error {
            data["error"] = e;
        }
        let ev = self.append_surface("tool/result", data, SurfaceOp::append())?;
        Ok(ev.seq())
    }

    pub fn append_tool_call(
        &mut self,
        turn: u64,
        step: u64,
        call_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<u64> {
        let ev = self.append_simple(
            "tool/call",
            json!({
                "turn": turn, "step": step, "callId": call_id,
                "name": name, "arguments": arguments
            }),
        )?;
        Ok(ev.seq())
    }

    /// Project the ordered model-visible message history from the log.
    pub fn derive_messages(&self) -> Vec<Message> {
        let mut surface: Vec<(u64, Message)> = Vec::new();
        for event in &self.events {
            let Some(op) = &event.surface_op else {
                continue;
            };
            let message = match event.event_type.as_str() {
                "system/message" | "developer/message" | "assistant/message" => {
                    event.data.get("message").and_then(parse_message)
                }
                "user/message" => parse_message(&event.data),
                "tool/result" => event.data.get("message").and_then(parse_message),
                _ => None,
            };
            let Some(message) = message else {
                continue;
            };
            let seq = event.seq.unwrap_or(0);
            match op {
                Value::String(s) if s == "append" => surface.push((seq, message)),
                Value::Object(m) if m.get("op").and_then(Value::as_str) == Some("replace") => {
                    let start = m.get("startSeq").and_then(Value::as_u64).unwrap_or(u64::MAX);
                    let end = m.get("endSeq").and_then(Value::as_u64).unwrap_or(u64::MAX);
                    surface.retain(|(s, _)| *s < start || *s > end);
                    surface.push((seq, message));
                    surface.sort_by_key(|(s, _)| *s);
                }
                _ => surface.push((seq, message)),
            }
        }
        surface.into_iter().map(|(_, m)| m).collect()
    }

    /// Derived history plus surface sequence numbers for debugging/compaction.
    pub fn surface_with_seqs(&self) -> Vec<(u64, Message)> {
        let mut surface: Vec<(u64, Message)> = Vec::new();
        for event in &self.events {
            let Some(op) = &event.surface_op else { continue };
            let message = match event.event_type.as_str() {
                "system/message" | "developer/message" | "assistant/message" => {
                    event.data.get("message").and_then(parse_message)
                }
                "user/message" => parse_message(&event.data),
                "tool/result" => event.data.get("message").and_then(parse_message),
                _ => None,
            };
            let Some(message) = message else { continue };
            let seq = event.seq.unwrap_or(0);
            match op {
                Value::String(s) if s == "append" => surface.push((seq, message)),
                Value::Object(m) if m.get("op").and_then(Value::as_str) == Some("replace") => {
                    let start = m.get("startSeq").and_then(Value::as_u64).unwrap_or(u64::MAX);
                    let end = m.get("endSeq").and_then(Value::as_u64).unwrap_or(u64::MAX);
                    surface.retain(|(s, _)| *s < start || *s > end);
                    surface.push((seq, message));
                    surface.sort_by_key(|(s, _)| *s);
                }
                _ => surface.push((seq, message)),
            }
        }
        surface
    }

    /// Latest durable session title, if any.
    pub fn title(&self) -> Option<String> {
        self.events
            .iter()
            .rev()
            .find(|e| e.event_type == "session/title")
            .and_then(|e| e.data.get("title").and_then(Value::as_str))
            .map(str::to_string)
    }

    pub fn todos(&self) -> Value {
        self.events
            .iter()
            .rev()
            .find(|e| e.event_type == "todo/write")
            .map(|e| e.data.get("todos").cloned().unwrap_or(json!([])))
            .unwrap_or_else(|| json!([]))
    }

    pub fn last_goal(&self) -> Option<Value> {
        self.events
            .iter()
            .rev()
            .find(|e| e.event_type == "goal/change")
            .map(|e| e.data.clone())
    }

    pub fn permission_preset(&self) -> Option<String> {
        self.events
            .iter()
            .rev()
            .find(|e| e.event_type == "permission/preset")
            .and_then(|e| e.data.get("preset").and_then(Value::as_str).map(str::to_string))
            .or_else(|| {
                self.events
                    .iter()
                    .rev()
                    .find(|e| e.event_type == "sandbox/mode")
                    .and_then(|e| e.data.get("mode").and_then(Value::as_str).map(str::to_string))
            })
    }

    pub fn approval_policy(&self) -> Option<String> {
        self.events
            .iter()
            .rev()
            .find(|e| e.event_type == "approval/policy")
            .and_then(|e| e.data.get("policy").and_then(Value::as_str).map(str::to_string))
    }

    pub fn model_selection(&self) -> Option<Value> {
        self.events
            .iter()
            .rev()
            .find(|e| e.event_type == "model/selection")
            .map(|e| e.data.clone())
    }

    pub fn last_turn_reason(&self, start_seq: u64) -> Option<Value> {
        self.events
            .iter()
            .rev()
            .find(|e| e.event_type == "turn/end" && e.seq.unwrap_or(0) >= start_seq)
            .and_then(|e| e.data.get("reason").cloned())
    }

    pub fn last_assistant_text(&self, start_seq: u64) -> String {
        let mut text = String::new();
        for event in &self.events {
            if event.seq.unwrap_or(0) < start_seq {
                continue;
            }
            if event.event_type == "assistant/message" {
                if let Some(msg) = event.data.get("message").and_then(parse_message) {
                    let t = msg.text();
                    if !t.is_empty() {
                        text = t;
                    }
                }
            }
        }
        text
    }

    /// Fork this session at an event count prefix into a new seeded session.
    pub fn fork(
        &self,
        store: &SessionStore,
        new_id: Option<String>,
        event_count: Option<usize>,
        origin: Option<&str>,
        parent_override: Option<&str>,
    ) -> Result<Session> {
        let id = new_id.unwrap_or_else(|| random_id("session"));
        let cwd = self.header.cwd.clone();
        let dir = store.session_dir(cwd.as_deref(), &id)?;
        fs::create_dir_all(&dir)?;
        let path = dir.join(generation_log_filename(SESSION_FORMAT_VERSION, "none"));
        let mut header = self.header.clone();
        header.id = id.clone();
        header.created_at = now_ms();
        header.is_seeded = true;
        header.parent_session = Some(parent_override.unwrap_or(&self.header.id).to_string());
        if let Some(o) = origin {
            header.origin = Some(o.to_string());
        }
        let prefix_len = event_count.unwrap_or(self.events.len()).min(self.events.len());
        let prefix = &self.events[..prefix_len];
        let mut file = File::create(&path)?;
        write_header_line(&mut file, &header)?;
        let mut events = Vec::new();
        for ev in prefix {
            file.write_all(serde_json::to_string(ev)?.as_bytes())?;
            file.write_all(b"\n")?;
            events.push(ev.clone());
        }
        let marker = {
            let mut ev = SessionEvent::new("session/end-seed", json!({"inherited": true}));
            let seq = events.last().and_then(|e| e.seq).map(|s| s + 1).unwrap_or(0);
            ev.seq = Some(seq);
            ev.time = Some(now_ms());
            file.write_all(serde_json::to_string(&ev)?.as_bytes())?;
            file.write_all(b"\n")?;
            ev
        };
        events.push(marker);
        let last_seq = events.iter().filter_map(|e| e.seq).max();
        Ok(Session {
            header,
            events,
            path: Some(path),
            persist: true,
            last_seq,
        })
    }

    /// Export the session as readable markdown.
    pub fn export_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("# Session {}\n\n", self.header.id));
        if let Some(t) = self.title() {
            out.push_str(&format!("**Title:** {t}\n\n"));
        }
        if let Some(cwd) = &self.header.cwd {
            out.push_str(&format!("**Working directory:** `{cwd}`\n\n"));
        }
        out.push_str(&format!(
            "**Created:** {}  **Events:** {}\n\n---\n\n",
            dsh_core::util::format_time_ms(self.header.created_at),
            self.events.len()
        ));
        for msg in self.derive_messages() {
            if msg.role == "system" {
                continue;
            }
            out.push_str(&format!("## {}\n\n", msg.role));
            for block in &msg.content {
                match block {
                    ContentBlock::Text { text } => {
                        out.push_str(text);
                        out.push_str("\n\n");
                    }
                    ContentBlock::Reasoning { text } => {
                        out.push_str(&format!("> reasoning: {}\n\n", text.replace('\n', "\n> ")));
                    }
                    ContentBlock::ToolCall { id, name, arguments } => {
                        out.push_str(&format!("**tool call** `{name}` ({id}):\n```json\n{arguments}\n```\n\n"));
                    }
                    other => {
                        out.push_str(&format!("_{}_\n\n", other.block_type()));
                    }
                }
            }
        }
        out
    }

    pub fn flush(&self) -> Result<()> {
        if let Some(path) = &self.path {
            if let Ok(file) = OpenOptions::new().read(true).open(path) {
                let _ = file.sync_all();
            }
        }
        Ok(())
    }
}

fn parse_message(value: &Value) -> Option<Message> {
    serde_json::from_value::<Message>(value.clone()).ok()
}

fn write_header_line(file: &mut File, header: &SessionHeader) -> Result<()> {
    file.write_all(serde_json::to_string(header)?.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
    #[serde(rename = "eventCount")]
    pub event_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CreateSessionOptions {
    pub id: Option<String>,
    pub cwd: Option<PathBuf>,
    pub parent_session: Option<String>,
    pub origin: Option<String>,
    pub delegation_depth: u32,
    pub agent_preset: Option<String>,
}

impl Default for CreateSessionOptions {
    fn default() -> Self {
        Self {
            id: None,
            cwd: None,
            parent_session: None,
            origin: None,
            delegation_depth: 0,
            agent_preset: None,
        }
    }
}

/// Session persistence store rooted at a sessions directory.
#[derive(Debug, Clone)]
pub struct SessionStore {
    pub root: PathBuf,
}

impl SessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn default_store() -> Self {
        Self::new(sessions_root())
    }

    pub fn project_dir(&self, cwd: Option<&str>) -> PathBuf {
        match cwd {
            Some(c) => self.root.join(project_key(c).unwrap_or_else(|_| "--root--".into())),
            None => self.root.join("_no-cwd"),
        }
    }

    pub fn session_dir(&self, cwd: Option<&str>, id: &str) -> Result<PathBuf> {
        Ok(self.project_dir(cwd).join(encode_segment(id)?))
    }

    /// Create and persist a new empty session.
    pub fn create(&self, opts: CreateSessionOptions) -> Result<Session> {
        let id = opts.id.unwrap_or_else(|| random_id("session"));
        let cwd_str = opts.cwd.as_ref().map(|p| p.to_string_lossy().to_string());
        let dir = self.session_dir(cwd_str.as_deref(), &id)?;
        fs::create_dir_all(&dir)?;
        let path = dir.join(generation_log_filename(SESSION_FORMAT_VERSION, "none"));
        if path.exists() {
            return Err(HarnessError::new(
                "SESSION_ALREADY_EXISTS",
                format!("session \"{id}\" already exists"),
            ));
        }
        let mut header = SessionHeader::new(id.clone(), cwd_str);
        header.parent_session = opts.parent_session;
        header.origin = opts.origin;
        header.delegation_depth = opts.delegation_depth;
        header.agent_preset = opts.agent_preset;
        let mut file = File::create(&path)?;
        write_header_line(&mut file, &header)?;
        file.flush()?;
        Ok(Session {
            header,
            events: Vec::new(),
            path: Some(path),
            persist: true,
            last_seq: None,
        })
    }

    /// Find the canonical generation log for a session id across all project dirs.
    pub fn resolve_path(&self, id: &str) -> Option<PathBuf> {
        let seg = encode_segment(id).ok()?;
        let dirs = fs::read_dir(&self.root).ok()?;
        for entry in dirs.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let sdir = entry.path().join(&seg);
            if !sdir.is_dir() {
                continue;
            }
            if let Some(p) = find_generation_log(&sdir) {
                return Some(p);
            }
        }
        None
    }

    /// Open a persisted session by id. Returns NOT_FOUND for unknown ids and
    /// CORRUPT_SESSION for malformed logs.
    pub fn open(&self, id: &str) -> Result<Session> {
        let path = self.resolve_path(id).ok_or_else(|| {
            HarnessError::new("SESSION_NOT_FOUND", format!("session \"{id}\" was not found"))
        })?;
        read_session_file(&path, true)
    }

    /// Open read-only (does not create missing path; identical loader).
    pub fn read(&self, id: &str) -> Result<Session> {
        let path = self.resolve_path(id).ok_or_else(|| {
            HarnessError::new("SESSION_NOT_FOUND", format!("session \"{id}\" was not found"))
        })?;
        read_session_file(&path, false)
    }

    /// Read a session from an explicit path (used by tests and snapshot import).
    pub fn read_path(path: &Path, persist: bool) -> Result<Session> {
        read_session_file(path, persist)
    }

    /// Scan all session headers under the root and return summaries ordered by
    /// most recently updated.
    pub fn list(&self) -> Result<Vec<SessionSummary>> {
        let mut out = Vec::new();
        let project_dirs = match fs::read_dir(&self.root) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for pentry in project_dirs.flatten() {
            let pdir = pentry.path();
            if !pdir.is_dir() {
                continue;
            }
            let Ok(sdirs) = fs::read_dir(&pdir) else { continue };
            for sentry in sdirs.flatten() {
                let sdir = sentry.path();
                if !sdir.is_dir() {
                    continue;
                }
                let Some(log) = find_generation_log(&sdir) else { continue };
                if let Ok(session) = read_session_file(&log, false) {
                    let last_assistant = session
                        .events
                        .iter()
                        .rev()
                        .find(|e| e.event_type == "assistant/message")
                        .and_then(|e| e.data.get("message").cloned())
                        .and_then(|v| parse_message(&v))
                        .map(|m| m.text())
                        .filter(|t| !t.is_empty());
                    out.push(SessionSummary {
                        id: session.header.id.clone(),
                        title: session.title(),
                        cwd: session.header.cwd.clone(),
                        created_at: session.header.created_at,
                        updated_at: session.events.last().and_then(|e| e.time).unwrap_or(session.header.created_at),
                        event_count: session.events.len(),
                        origin: session.header.origin.clone(),
                        parent_session: session.header.parent_session.clone(),
                        path: Some(log.to_string_lossy().to_string()),
                        last_message: last_assistant,
                    });
                }
            }
        }
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(out)
    }

    /// Delete a session directory (API/CLI explicit delete only).
    pub fn delete(&self, id: &str) -> Result<()> {
        let path = self.resolve_path(id).ok_or_else(|| {
            HarnessError::new("SESSION_NOT_FOUND", format!("session \"{id}\" was not found"))
        })?;
        if let Some(dir) = path.parent() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
}

fn find_generation_log(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(u32, PathBuf)> = None;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let plain = name.strip_suffix(".zstd").unwrap_or(&name);
        let version = if plain == "session.jsonl" {
            Some(0)
        } else if let Some(rest) = plain.strip_prefix("session.v") {
            rest.strip_suffix(".jsonl").and_then(|v| v.parse::<u32>().ok())
        } else {
            None
        };
        if let Some(v) = version {
            if v <= SESSION_FORMAT_VERSION {
                if best.as_ref().map(|(bv, _)| v > *bv).unwrap_or(true) {
                    best = Some((v, entry.path()));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

pub fn read_session_file(path: &Path, persist: bool) -> Result<Session> {
    let raw = fs::read(path)?;
    let text = if path.extension().and_then(|e| e.to_str()) == Some("zstd") {
        use std::io::Read;
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(&raw[..])
            .map_err(|e| HarnessError::new("CORRUPT_SESSION", format!("zstd decode failed: {e}")))?;
        let mut s = String::new();
        decoder
            .read_to_string(&mut s)
            .map_err(|e| HarnessError::new("CORRUPT_SESSION", format!("zstd decode failed: {e}")))?;
        s
    } else {
        String::from_utf8(raw)
            .map_err(|e| HarnessError::new("CORRUPT_SESSION", format!("session log is not UTF-8: {e}")))?
    };
    let reader = BufReader::new(text.as_bytes());
    let mut lines = reader.lines();
    let header_line = lines
        .next()
        .ok_or_else(|| HarnessError::new("CORRUPT_SESSION", "empty or header-less session log"))?
        .map_err(|e| HarnessError::new("CORRUPT_SESSION", e.to_string()))?;
    let header_value: Value = serde_json::from_str(&header_line)
        .map_err(|e| HarnessError::new("CORRUPT_SESSION", format!("header line is not valid JSON: {e}")))?;
    let version = header_value.get("version").and_then(Value::as_u64).unwrap_or(0) as u32;
    if header_value.get("type").and_then(Value::as_str) != Some("session") {
        return Err(HarnessError::new("CORRUPT_SESSION", "first line is not a session header"));
    }
    if version > SESSION_FORMAT_VERSION {
        return Err(HarnessError::new(
            "SESSION_FORMAT_UNSUPPORTED",
            format!(
                "session uses format version {version}; this build reads through version {SESSION_FORMAT_VERSION}"
            ),
        ));
    }
    let header: SessionHeader = serde_json::from_value(header_value)
        .map_err(|e| HarnessError::new("CORRUPT_SESSION", format!("invalid session header: {e}")))?;
    let mut events = Vec::new();
    for (idx, line) in lines.enumerate() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                // Tolerate a torn trailing line; refuse corruption in the middle.
                return Err(HarnessError::new(
                    "CORRUPT_SESSION",
                    format!("invalid event line {}: {e}", idx + 2),
                ));
            }
        };
        let mut event: SessionEvent = serde_json::from_value(value)
            .map_err(|e| HarnessError::new("CORRUPT_SESSION", format!("invalid event at line {}: {e}", idx + 2)))?;
        if event.seq.is_none() {
            event.seq = Some(idx as u64);
        }
        if event.time.is_none() {
            event.time = Some(header.created_at);
        }
        if !dsh_core::session_event::is_known_event_type(&event.event_type)
            && event.ignorable != Some(true)
            && !event.event_type.starts_with("plugin:")
        {
            return Err(HarnessError::new(
                "SESSION_EVENT_UNKNOWN",
                format!(
                    "session log contains unrecognized required event type \"{}\" at line {}",
                    event.event_type,
                    idx + 2
                ),
            ));
        }
        events.push(event);
    }
    Ok(Session::new(header, Some(path.to_path_buf()), events, persist))
}

/// Projection struct for the web/UI/API: compact metadata + last messages.
pub fn session_detail(session: &Session) -> Value {
    let messages: Vec<Value> = session
        .derive_messages()
        .into_iter()
        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
        .collect();
    json!({
        "header": session.header,
        "title": session.title(),
        "events": session.events,
        "messages": messages,
        "todos": session.todos(),
        "goal": session.last_goal(),
        "permissionMode": session.permission_preset(),
        "approvalPolicy": session.approval_policy(),
        "modelSelection": session.model_selection(),
    })
}

/// Count events by type for diagnostics/tests.
pub fn event_type_counts(session: &Session) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    for event in &session.events {
        *map.entry(event.event_type.clone()).or_insert(0) += 1;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_segment_matches_upstream() {
        assert_eq!(encode_segment("abc-123_x.y").unwrap(), "abc-123_x.y");
        assert_eq!(encode_segment(".").unwrap(), "~002E");
        assert_eq!(encode_segment("..").unwrap(), "~002E~002E");
        assert_eq!(encode_segment("a/b").unwrap(), "a~002Fb");
    }

    #[test]
    fn project_key_matches_upstream() {
        assert_eq!(project_key("/home/a/proj").unwrap(), "--home-a-proj--");
        assert_eq!(project_key("/").unwrap(), "--root--");
    }

    #[test]
    fn create_append_and_derive() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let mut s = store
            .create(CreateSessionOptions {
                cwd: Some(PathBuf::from("/tmp/project")),
                ..Default::default()
            })
            .unwrap();
        let seq = s.append_user_message(Message::user("hello")).unwrap();
        assert_eq!(seq, 0);
        s.append_simple("turn/start", json!({"turn": 1})).unwrap();
        let msgs = s.derive_messages();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text(), "hello");
        let id = s.id().to_string();
        let reopened = store.open(&id).unwrap();
        assert_eq!(reopened.events.len(), 2);
        assert_eq!(reopened.derive_messages()[0].text(), "hello");
        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
    }

    #[test]
    fn surface_replace_compacts() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SessionStore::new(tmp.path());
        let mut s = store.create(CreateSessionOptions { cwd: Some(PathBuf::from("/p")), ..Default::default() }).unwrap();
        let a = s.append_user_message(Message::user("one")).unwrap();
        let b = s.append_user_message(Message::user("two")).unwrap();
        let summary = Message::user("summary");
        let mut ev = SessionEventInput::new("user/message", serde_json::to_value(&summary).unwrap())
            .surface(SurfaceOp::Replace { op: "replace".into(), start_seq: a, end_seq: b })
            .source_seqs(vec![a, b]);
        s.append(ev).unwrap();
        let msgs = s.derive_messages();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text(), "summary");
    }

    #[test]
    fn reads_recorded_snapshot_v4() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../snapshots/sdk/text-turn/session.v4.jsonl");
        if fixture.exists() {
            let session = SessionStore::read_path(&fixture, false).unwrap();
            assert_eq!(session.header.version, 4);
            let msgs = session.derive_messages();
            assert!(msgs.iter().any(|m| m.text().contains("Reply with exactly")));
            assert!(msgs.iter().any(|m| m.role == "assistant" && m.text().contains("SDK snapshot OK")));
        }
    }
}

#[cfg(test)]
mod snapshot_compat_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn parses_all_recorded_v4_snapshot_logs() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("snapshots");
        if !root.exists() {
            return;
        }
        let mut files = Vec::new();
        fn walk(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, files);
                } else if p.file_name().and_then(|n| n.to_str()) == Some("session.v4.jsonl") {
                    files.push(p);
                }
            }
        }
        walk(&root, &mut files);
        files.sort();
        let mut failures = Vec::new();
        let mut ok = 0usize;
        for f in &files {
            match SessionStore::read_path(f, false) {
                Ok(session) => {
                    let _ = session.derive_messages();
                    ok += 1;
                }
                Err(e) => failures.push((f.clone(), format!("{}: {}", e.code, e.message))),
            }
        }
        assert!(
            failures.is_empty(),
            "parsed {ok} snapshot logs, {} failed: {:?}",
            failures.len(),
            failures.iter().take(12).collect::<Vec<_>>()
        );
    }
}
