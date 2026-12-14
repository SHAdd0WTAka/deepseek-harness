//! `dsh --profile headless` runner: one-shot task, `--json` projection,
//! `--session-id` adoption, permission/approval options, and stdin task input.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use dsh_agent::{Agent, HarnessRuntime};
use dsh_config::{ModelConfig, RuntimeConfig};
use dsh_core::{EventBus, Message, now_ms};
use crate::stdin_is_tty;
use dsh_session::{Session, event_type_counts};
use serde_json::{Value, json};
use tokio::sync::broadcast;

const HEADLESS_HELP: &str = r#"Usage: dsh --profile headless [options] [task...]

Answer one task and exit; the answer goes to stdout and diagnostics to stderr.

Options:
  --json                         write newline-delimited run events to stdout instead of the final message
  --session-id <id>              adopt the persisted Session with this id; an unknown id is an error
  --permission-mode <preset>     select a configured permission preset for this task, including on resume
  --approval-policy <policy>     set approval behavior after selecting the permission preset (ask|never)
  --add-dir <path>               allow an additional physical absolute directory under workspace-write (repeatable)
  --model <id>                   override the model id for this run
  --provider <name>              override the provider route for this run
  --reasoning-effort <level>     override reasoning effort (off|low|high|max)
  -h, --help                     show this help

Examples:
  dsh --profile headless "run the tests"          answer one task and exit
  echo "run the tests" | dsh --profile headless   read the task from stdin
  dsh --profile headless --json "run the tests"   emit machine-readable run events
  dsh --profile headless --session-id session-… "continue"   resume an existing Session
  dsh --profile headless --permission-mode workspace-write --add-dir /repo/.git "commit the fix"
"#;

struct HeadlessArgs {
    task: Option<String>,
    json: bool,
    session_id: Option<String>,
    permission_mode: Option<String>,
    approval_policy: Option<String>,
    add_dirs: Vec<PathBuf>,
    model: Option<String>,
    provider: Option<String>,
    reasoning_effort: Option<String>,
    help: bool,
}

fn json_error(message: &str) {
    let line = json!({"type": "error", "message": message});
    println!("{}", bound_json_line(&line));
    eprintln!("dsh: {message}");
}

fn parse_headless(args: &[String]) -> std::result::Result<HeadlessArgs, String> {
    let mut out = HeadlessArgs {
        task: None,
        json: false,
        session_id: None,
        permission_mode: None,
        approval_policy: None,
        add_dirs: Vec::new(),
        model: None,
        provider: None,
        reasoning_effort: None,
        help: false,
    };
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 0;
    let mut after_dashdash = false;
    while i < args.len() {
        let a = &args[i];
        if after_dashdash {
            positionals.push(a.clone());
            i += 1;
            continue;
        }
        match a.as_str() {
            "--" => after_dashdash = true,
            "-h" | "--help" => out.help = true,
            "--json" => out.json = true,
            "--session-id" => {
                i += 1;
                let v = args.get(i).cloned().ok_or("option '--session-id <id>' argument missing")?;
                if v.trim().is_empty() {
                    return Err("--session-id requires a non-empty session id".into());
                }
                out.session_id = Some(v);
            }
            "--permission-mode" => {
                i += 1;
                let v = args.get(i).cloned().ok_or("option '--permission-mode <preset>' argument missing")?;
                if v.trim().is_empty() {
                    return Err("--permission-mode requires a non-empty preset name".into());
                }
                out.permission_mode = Some(v.trim().to_string());
            }
            "--approval-policy" => {
                i += 1;
                let v = args.get(i).cloned().ok_or("option '--approval-policy <policy>' argument missing")?;
                if !matches!(v.as_str(), "ask" | "never") {
                    return Err(format!("invalid value \"{v}\" for '--approval-policy'; expected ask or never"));
                }
                out.approval_policy = Some(v);
            }
            "--add-dir" => {
                i += 1;
                let v = args.get(i).cloned().ok_or("option '--add-dir <path>' argument missing")?;
                let p = PathBuf::from(&v);
                if !p.is_absolute() || v.contains('\0') {
                    return Err("--add-dir requires an absolute directory path in the execution environment".into());
                }
                if !out.add_dirs.contains(&p) {
                    out.add_dirs.push(p);
                }
            }
            "--model" => {
                i += 1;
                out.model = Some(args.get(i).cloned().ok_or("option '--model <id>' argument missing")?);
            }
            "--provider" => {
                i += 1;
                out.provider = Some(args.get(i).cloned().ok_or("option '--provider <name>' argument missing")?);
            }
            "--reasoning-effort" => {
                i += 1;
                out.reasoning_effort = Some(
                    args.get(i).cloned().ok_or("option '--reasoning-effort <level>' argument missing")?,
                );
            }
            other if other.starts_with("--session-id=") => {
                let v = other["--session-id=".len()..].to_string();
                if v.trim().is_empty() {
                    return Err("--session-id requires a non-empty session id".into());
                }
                out.session_id = Some(v);
            }
            other if other.starts_with("--permission-mode=") => {
                let v = other["--permission-mode=".len()..].trim().to_string();
                if v.is_empty() {
                    return Err("--permission-mode requires a non-empty preset name".into());
                }
                out.permission_mode = Some(v);
            }
            other if other.starts_with("--approval-policy=") => {
                let v = other["--approval-policy=".len()..].to_string();
                if !matches!(v.as_str(), "ask" | "never") {
                    return Err(format!("invalid value \"{v}\" for '--approval-policy'; expected ask or never"));
                }
                out.approval_policy = Some(v);
            }
            other if other.starts_with("--add-dir=") => {
                let v = other["--add-dir=".len()..].to_string();
                let p = PathBuf::from(&v);
                if !p.is_absolute() || v.contains('\0') {
                    return Err("--add-dir requires an absolute directory path in the execution environment".into());
                }
                if !out.add_dirs.contains(&p) {
                    out.add_dirs.push(p);
                }
            }
            other if other.starts_with("--model=") => out.model = Some(other[8..].to_string()),
            other if other.starts_with("--provider=") => out.provider = Some(other[11..].to_string()),
            other if other.starts_with("--reasoning-effort=") => {
                out.reasoning_effort = Some(other["--reasoning-effort=".len()..].to_string())
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option '{other}'"));
            }
            _ => positionals.push(a.clone()),
        }
        i += 1;
    }
    if positionals.iter().any(|p| p == "-") && positionals.len() > 1 {
        return Err("`-` must be the only task argument".into());
    }
    if !positionals.is_empty() {
        let joined = positionals.join(" ");
        if joined.trim().is_empty() {
            return Err("a task is required, for example: dsh --profile headless \"run the tests\"".into());
        }
        out.task = Some(joined);
    } else if out.task.is_none() {
        // stdin read happens after help handling in caller.
        out.task = None;
    }
    Ok(out)
}

fn json_requested(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            return false;
        }
        if a == "--json" {
            return true;
        }
        if matches!(
            a.as_str(),
            "--session-id" | "--permission-mode" | "--approval-policy" | "--add-dir" | "--model" | "--provider" | "--reasoning-effort"
        ) {
            i += 1;
        }
        i += 1;
    }
    false
}

fn bound_json_line(event: &Value) -> String {
    // Bound every string to 8 KiB and the whole line to 32 KiB, matching the
    // headless JSON projection contract.
    fn bound(v: &Value, max_bytes: usize, state: &mut bool) -> Value {
        match v {
            Value::String(s) => {
                if s.len() > max_bytes {
                    *state = true;
                    let mut end = max_bytes;
                    while end > 0 && !s.is_char_boundary(end) {
                        end -= 1;
                    }
                    Value::String(s[..end].to_string())
                } else {
                    v.clone()
                }
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| bound(x, max_bytes, state)).collect()),
            Value::Object(m) => {
                let mut out = serde_json::Map::new();
                for (k, val) in m {
                    out.insert(k.clone(), bound(val, max_bytes, state));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    let mut truncated = false;
    let mut bounded = bound(event, 8192, &mut truncated);
    if truncated {
        if let Some(obj) = bounded.as_object_mut() {
            obj.insert("truncated".into(), Value::Bool(true));
        }
    }
    let line = serde_json::to_string(&bounded).unwrap_or_else(|_| "{}".into());
    if line.len() <= 32 * 1024 - 1 {
        return line;
    }
    let mut scalars = serde_json::Map::new();
    if let Some(obj) = bounded.as_object() {
        for (k, v) in obj {
            if !v.is_object() && !v.is_array() {
                scalars.insert(k.clone(), v.clone());
            }
        }
    }
    scalars.insert("truncated".into(), Value::Bool(true));
    let short = serde_json::to_string(&scalars).unwrap_or_else(|_| "{}".into());
    if short.len() <= 32 * 1024 - 1 {
        return short;
    }
    let fallback = json!({"type": event.get("type").cloned().unwrap_or(Value::Null), "truncated": true});
    serde_json::to_string(&fallback).unwrap_or_else(|_| "{}".into())
}

fn parse_arguments(raw: &str) -> Value {
    if raw.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(v) => v,
        Err(_) => Value::String(raw.to_string()),
    }
}


struct JsonProjector {
    enabled: bool,
    step_usage: Option<dsh_core::TokenUsage>,
    step_usage_complete: bool,
}

impl JsonProjector {
    fn new(enabled: bool) -> Self {
        Self {
            enabled,
            step_usage: None,
            step_usage_complete: true,
        }
    }

    fn write(&self, event: Value) {
        if !self.enabled {
            return;
        }
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", bound_json_line(&event));
        let _ = stdout.flush();
    }

    fn on_event(&mut self, event: &dsh_core::SessionEvent) {
        if !self.enabled {
            return;
        }
        let d = &event.data;
        match event.event_type.as_str() {
            "turn/start" => {
                self.write(json!({"type": "status", "phase": "turn_start", "turn": d.get("turn")}));
            }
            "step/start" => {
                self.write(json!({
                    "type": "status", "phase": "step_start",
                    "turn": d.get("turn"), "step": d.get("step")
                }));
            }
            "assistant/attempt" => {
                if let Some(usage) = stream_usage(d.get("stream")) {
                    self.add_usage(Some(usage));
                } else {
                    self.add_usage(None);
                }
            }
            "assistant/message" => {
                let usage = d
                    .get("usage")
                    .and_then(|u| serde_json::from_value::<dsh_core::TokenUsage>(u.clone()).ok())
                    .or_else(|| stream_usage(d.get("stream")));
                self.add_usage(usage);
                if let Some(content) = d.pointer("/message/content").and_then(Value::as_array) {
                    for block in content {
                        match block.get("type").and_then(Value::as_str) {
                            Some("reasoning") => {
                                if let Some(text) = block.get("text").and_then(Value::as_str) {
                                    self.write(json!({"type": "thinking", "text": text}));
                                }
                            }
                            Some("text") => {
                                if let Some(text) = block.get("text").and_then(Value::as_str) {
                                    self.write(json!({"type": "text", "text": text}));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "step/end" => {
                let mut ev = json!({
                    "type": "status", "phase": "step_end",
                    "turn": d.get("turn"), "step": d.get("step")
                });
                if self.step_usage_complete {
                    if let Some(u) = &self.step_usage {
                        ev["usage"] = serde_json::to_value(u).unwrap_or(Value::Null);
                    }
                }
                self.step_usage = None;
                self.step_usage_complete = true;
                self.write(ev);
            }
            "turn/end" => {
                self.write(json!({"type": "status", "phase": "turn_end", "turn": d.get("turn"), "reason": d.get("reason")}));
            }
            "tool/call" => {
                let raw = d.get("arguments").and_then(Value::as_str).unwrap_or("");
                self.write(json!({
                    "type": "tool_call",
                    "callId": d.get("callId"),
                    "tool": d.get("name"),
                    "input": parse_arguments(raw),
                }));
            }
            "tool/result" => {
                if event.surface_op.as_ref().and_then(Value::as_str) != Some("append") {
                    return;
                }
                let msg = d.get("message").cloned().unwrap_or(Value::Null);
                let status = if msg.get("isError").and_then(Value::as_bool) == Some(true) {
                    "error"
                } else {
                    "completed"
                };
                let result = msg
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|b| b.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                let mut ev = json!({
                    "type": "tool_result",
                    "callId": msg.get("toolCallId"),
                    "status": status,
                    "result": result,
                });
                if let Some(err) = d.get("error") {
                    if !err.is_null() {
                        ev["error"] = err.clone();
                    }
                }
                self.write(ev);
            }
            _ => {}
        }
    }

    fn add_usage(&mut self, next: Option<dsh_core::TokenUsage>) {
        let Some(next) = next else {
            self.step_usage_complete = false;
            return;
        };
        match &mut self.step_usage {
            None => self.step_usage = Some(next),
            Some(cur) => {
                cur.input_tokens += next.input_tokens;
                cur.output_tokens += next.output_tokens;
                cur.total_tokens = match (cur.total_tokens, next.total_tokens) {
                    (Some(a), Some(b)) => Some(a + b),
                    _ => None,
                };
                cur.cache_read_tokens = match (cur.cache_read_tokens, next.cache_read_tokens) {
                    (Some(a), Some(b)) => Some(a + b),
                    _ => None,
                };
                cur.cache_write_tokens = match (cur.cache_write_tokens, next.cache_write_tokens) {
                    (Some(a), Some(b)) => Some(a + b),
                    _ => None,
                };
                cur.reasoning_tokens = match (cur.reasoning_tokens, next.reasoning_tokens) {
                    (Some(a), Some(b)) => Some(a + b),
                    _ => None,
                };
            }
        }
    }

    fn finish(&self, session_id: &str, text: &str, reason: Option<Value>) {
        if !self.enabled {
            return;
        }
        let line = json!({
            "type": "final",
            "sessionId": session_id,
            "reason": reason.unwrap_or(Value::Null),
            "text": text,
        });
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{}", serde_json::to_string(&line).unwrap_or_else(|_| "{}".into()));
        let _ = stdout.flush();
    }
}

fn stream_usage(stream: Option<&Value>) -> Option<dsh_core::TokenUsage> {
    let arr = stream?.as_array()?;
    for rec in arr.iter().rev() {
        if let Some(usage) = rec.pointer("/chunk/usage") {
            if let Ok(u) = serde_json::from_value::<dsh_core::TokenUsage>(usage.clone()) {
                return Some(u);
            }
        }
    }
    None
}

pub async fn run(args: Vec<String>, mut config: RuntimeConfig) -> i32 {
    let json_mode = json_requested(&args);
    let parsed = match parse_headless(&args) {
        Ok(p) => p,
        Err(msg) => {
            if json_mode {
                json_error(&msg);
            } else {
                eprintln!("error: {msg}");
            }
            return 1;
        }
    };
    if parsed.help {
        print!("{HEADLESS_HELP}");
        return 0;
    }
    let task = match parsed.task {
        Some(t) => t,
        None => {
            // Read the whole task from stdin; `-` is only valid as the lone arg.
            if args.iter().any(|a| a == "-") || !stdin_is_tty() {
                let mut buf = String::new();
                if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
                    let msg = format!("failed to read task from stdin: {e}");
                    if json_mode {
                        json_error(&msg);
                    } else {
                        eprintln!("dsh: {msg}");
                    }
                    return 1;
                }
                if buf.trim().is_empty() {
                    let msg = "a task is required, for example: dsh --profile headless \"run the tests\"";
                    if json_mode {
                        json_error(msg);
                    } else {
                        eprintln!("error: {msg}");
                    }
                    return 1;
                }
                buf
            } else {
                let msg = "a task is required, for example: dsh --profile headless \"run the tests\"";
                if json_mode {
                    json_error(msg);
                } else {
                    eprintln!("error: {msg}");
                }
                return 1;
            }
        }
    };
    // Apply CLI overrides to runtime config.
    if let Some(mode) = &parsed.permission_mode {
        let valid = ["read-only", "workspace-write", "danger-full-access", "full-access", "auto"];
        if !valid.contains(&mode.as_str()) {
            let msg = format!("unknown permission preset \"{mode}\"");
            if json_mode {
                json_error(&msg);
            } else {
                eprintln!("dsh: {msg}");
            }
            return 1;
        }
        config.permission_mode = if mode == "auto" { "workspace-write".into() } else { mode.clone() };
    }
    if let Some(policy) = &parsed.approval_policy {
        config.approval_policy = policy.clone();
    }
    if !parsed.add_dirs.is_empty() {
        for d in &parsed.add_dirs {
            if !config.additional_writable_roots.contains(d) {
                config.additional_writable_roots.push(d.clone());
            }
        }
    }
    if let Some(m) = &parsed.model {
        config.model.model = m.clone();
    }
    if let Some(p) = &parsed.provider {
        config.model.provider = p.clone();
    }
    if let Some(e) = &parsed.reasoning_effort {
        config.model.reasoning_effort = e.clone();
    }
    config.model.apply_provider_defaults();
    // Headless uses launch-time credentials only.
    config.include_managed_credentials = false;

    // Validate credential before creating a session. The account route uses the
    // stored OAuth grant instead of an API-key environment variable.
    let using_account = config.model.provider == "deepseek-account";
    if using_account {
        if dsh_account::load_tokens().is_none() {
            let msg = "MISSING_CREDENTIAL: no signed-in DeepSeek account; run `dsh account login`";
            if json_mode {
                json_error(msg);
            } else {
                eprintln!("dsh: {msg}");
            }
            return 1;
        }
    } else if let Err(e) = config.validate_api_key() {
        if json_mode {
            json_error(&format!("{}: {}", e.code, e.message));
        } else {
            eprintln!("dsh: {}: {}", e.code, e.message);
        }
        return 1;
    }

    let runtime = match HarnessRuntime::new(config).await {
        Ok(r) => r,
        Err(e) => {
            if json_mode {
                json_error(&format!("{}: {}", e.code, e.message));
            } else {
                eprintln!("dsh: {}: {}", e.code, e.message);
            }
            return 1;
        }
    };
    // --session-id adopts only an existing persisted session.
    if let Some(sid) = &parsed.session_id {
        if runtime.store.resolve_path(sid).is_none() {
            let msg = format!("SESSION_NOT_FOUND: session \"{sid}\" was not found");
            if json_mode {
                json_error(&msg);
            } else {
                eprintln!("dsh: {msg}");
            }
            return 1;
        }
    }
    // Ensure session/agent (unknown --session-id must fail before running).
    let agent = match runtime
        .ensure_agent(
            parsed.session_id.clone(),
            Some(std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
            parsed.provider.clone(),
            parsed.model.clone(),
            parsed.reasoning_effort.clone(),
            None,
        )
        .await
    {
        Ok(a) => a,
        Err(e) => {
            if json_mode {
                json_error(&format!("{}: {}", e.code, e.message));
            } else {
                eprintln!("dsh: {}", e.message);
            }
            return 1;
        }
    };
    // Apply explicit CLI policy options on resumed sessions as policy events.
    if parsed.session_id.is_some() {
        if let Some(mode) = &parsed.permission_mode {
            let effective = if mode == "auto" { "workspace-write" } else { mode.as_str() };
            let _ = agent.handle.append_simple("permission/preset", json!({"preset": mode})).await;
            let _ = agent.handle.append_simple("sandbox/mode", json!({"mode": effective})).await;
        }
        if let Some(policy) = &parsed.approval_policy {
            let _ = agent.handle.append_simple("approval/policy", json!({"policy": policy})).await;
        }
    }
    let session_id = agent.session_id.clone();
    let start_seq = {
        let guard = agent.session.lock().await;
        guard.last_seq().map(|s| s + 1).unwrap_or(0)
    };
    let mut projector = JsonProjector::new(json_mode);
    if json_mode {
        projector.write(json!({
            "type": "session",
            "sessionId": session_id,
            "cwd": std::env::current_dir().unwrap_or_default().to_string_lossy().to_string(),
        }));
    }
    let mut rx = runtime.events.subscribe().await;

    // Reasoning rendering for default mode.
    let mut reasoning_open = false;
    let mut reasoning_ends_newline = true;

    let prompt_fut = agent.prompt(&task, None);
    tokio::pin!(prompt_fut);
    let mut outcome = None;
    let mut saw_turn_end_reason: Option<Value> = None;
    let mut session_tail: Vec<dsh_core::SessionEvent> = Vec::new();
    loop {
        tokio::select! {
            res = &mut prompt_fut, if outcome.is_none() => {
                match res {
                    Ok(o) => outcome = Some(Ok(o)),
                    Err(e) => outcome = Some(Err(e)),
                }
            }
            env = rx.recv() => {
                if let Ok(env) = env {
                    handle_event(&env, &session_id, &mut projector, &mut reasoning_open, &mut reasoning_ends_newline, &mut saw_turn_end_reason, &mut session_tail, start_seq, json_mode);
                }
            }
        }
        if outcome.is_some() {
            // Drain already-queued events of this session, then drain descendants.
            while let Ok(env) = rx.try_recv() {
                handle_event(&env, &session_id, &mut projector, &mut reasoning_open, &mut reasoning_ends_newline, &mut saw_turn_end_reason, &mut session_tail, start_seq, json_mode);
            }
            if let Some(Ok(_)) = &outcome {
                let drain = agent.drain_descendants();
                tokio::pin!(drain);
                loop {
                    tokio::select! {
                        r = &mut drain => { let _ = r; break; }
                        env = rx.recv() => {
                            if let Ok(env) = env {
                                handle_event(&env, &session_id, &mut projector, &mut reasoning_open, &mut reasoning_ends_newline, &mut saw_turn_end_reason, &mut session_tail, start_seq, json_mode);
                            }
                        }
                    }
                }
                while let Ok(env) = rx.try_recv() {
                    handle_event(&env, &session_id, &mut projector, &mut reasoning_open, &mut reasoning_ends_newline, &mut saw_turn_end_reason, &mut session_tail, start_seq, json_mode);
                }
            }
            break;
        }
    }
    if reasoning_open && !reasoning_ends_newline {
        eprintln!();
    }
    if let Err(e) = &outcome.as_ref().unwrap() {
        if json_mode {
            json_error(&format!("{}: {}", e.code, e.message));
        } else {
            eprintln!("dsh: {}: {}", e.code, e.message);
        }
        return 1;
    }
    let result = agent.last_result();
    let outcome = outcome.unwrap().unwrap();
    let final_text = result.unwrap_or(outcome.final_response.clone());
    // Determine the last durable turn end reason from this interval.
    let (reason, last_error) = {
        let guard = agent.session.lock().await;
        let mut reason: Option<Value> = saw_turn_end_reason.clone();
        if reason.is_none() {
            reason = last_turn_reason_from(&guard, start_seq);
        }
        let error = last_error_from(&guard, start_seq);
        (reason, error)
    };
    if let Some(err) = &last_error {
        let msg = format!(
            "{}: {}",
            err.get("code").and_then(Value::as_str).unwrap_or("UNKNOWN"),
            err.get("message").and_then(Value::as_str).unwrap_or("turn failed")
        );
        if json_mode {
            // In-turn error turns still end with final (often empty) and no error event.
            projector.finish(&session_id, &final_text, reason.clone());
        }
        eprintln!("dsh: {msg}");
        return 1;
    }
    let kind = reason
        .as_ref()
        .and_then(|r| r.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if json_mode {
        projector.finish(&session_id, &final_text, reason.clone());
    } else if kind == "completed" || kind == "max-tokens" {
        let mut stdout = std::io::stdout().lock();
        let _ = write!(stdout, "{final_text}");
        if !final_text.ends_with('\n') {
            let _ = writeln!(stdout);
        }
        let _ = stdout.flush();
    } else {
        // A turn without a completed terminal still outputs last assistant text?
        let mut stdout = std::io::stdout().lock();
        if !final_text.is_empty() {
            let _ = writeln!(stdout, "{final_text}");
        }
    }
    let _ = event_type_counts;
    if kind == "completed" {
        0
    } else {
        1
    }
}

fn last_turn_reason_from(session: &Session, start_seq: u64) -> Option<Value> {
    session
        .events
        .iter()
        .rev()
        .find(|e| e.event_type == "turn/end" && e.seq() >= start_seq)
        .and_then(|e| e.data.get("reason").cloned())
}

fn last_error_from(session: &Session, start_seq: u64) -> Option<Value> {
    session
        .events
        .iter()
        .rev()
        .filter(|e| e.seq() >= start_seq)
        .find_map(|e| {
            if e.event_type == "turn/end" {
                let reason = e.data.get("reason")?;
                if reason.get("kind").and_then(Value::as_str) == Some("error") {
                    return reason.get("error").cloned();
                }
            }
            None
        })
}

#[allow(clippy::too_many_arguments)]
fn handle_event(
    env: &dsh_core::events::EventEnvelope,
    session_id: &str,
    projector: &mut JsonProjector,
    reasoning_open: &mut bool,
    reasoning_ends_newline: &mut bool,
    saw_turn_end_reason: &mut Option<Value>,
    session_tail: &mut Vec<dsh_core::SessionEvent>,
    start_seq: u64,
    json_mode: bool,
) {
    let close_reasoning = |open: &mut bool, ends: &mut bool| {
        if *open {
            if !*ends {
                eprintln!();
            }
            *open = false;
            *ends = true;
        }
    };
    match env.topic.as_str() {
        "session/event" => {
            if env.payload.get("sessionId").and_then(Value::as_str) != Some(session_id) {
                return;
            }
            let Some(ev_json) = env.payload.get("event") else { return };
            let Ok(event) = serde_json::from_value::<dsh_core::SessionEvent>(ev_json.clone()) else {
                return;
            };
            if event.seq() < start_seq {
                return;
            }
            if event.event_type == "turn/end" {
                *saw_turn_end_reason = event.data.get("reason").cloned();
            }
            projector.on_event(&event);
            session_tail.push(event);
        }
        "agent/assistant-stream" => {
            if json_mode {
                return;
            }
            if env.payload.get("sessionId").and_then(Value::as_str) != Some(session_id) {
                return;
            }
            let Some(frame) = env.payload.get("frame") else { return };
            match frame.get("type").and_then(Value::as_str).unwrap_or("") {
                "start" => close_reasoning(reasoning_open, reasoning_ends_newline),
                "end" => close_reasoning(reasoning_open, reasoning_ends_newline),
                "chunk" => {
                    let chunk = frame.get("chunk").cloned().unwrap_or(Value::Null);
                    match chunk.get("type").and_then(Value::as_str).unwrap_or("") {
                        "reasoning-delta" => {
                            if let Some(text) = chunk.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    if !*reasoning_open {
                                        eprint!("dsh: reasoning:\n");
                                        *reasoning_open = true;
                                    }
                                    eprint!("{text}");
                                    *reasoning_ends_newline = text.ends_with('\n');
                                }
                            }
                        }
                        "block-start" => {
                            if chunk.get("blockType").and_then(Value::as_str) != Some("reasoning") {
                                close_reasoning(reasoning_open, reasoning_ends_newline);
                            }
                        }
                        "block-end" => {
                            let bt = chunk.pointer("/block/type").and_then(Value::as_str).unwrap_or("");
                            if bt != "reasoning" {
                                close_reasoning(reasoning_open, reasoning_ends_newline);
                            }
                        }
                        _ => close_reasoning(reasoning_open, reasoning_ends_newline),
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    let _ = now_ms;
    let _ = EventBus::new;
    let _: Option<broadcast::Receiver<dsh_core::events::EventEnvelope>> = None;
    let _: Option<Message> = None;
    let _: Option<Arc<Agent>> = None;
    let _: Option<ModelConfig> = None;
}
