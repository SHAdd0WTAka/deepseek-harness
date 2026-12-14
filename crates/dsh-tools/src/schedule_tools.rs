//! Host-owned scheduled follow-ups: RFC 5545 subset parsing, JSON-backed task
//! storage, and `schedule_*` tools.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{NaiveDateTime, TimeZone, Utc};
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema, now_ms, random_id};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::registry::object_schema;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleTask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub rrule: String,
    #[serde(default = "default_target")]
    pub target: String,
    #[serde(default, rename = "sessionId")]
    pub session_id: Option<String>,
    #[serde(default, rename = "workspaceRoot")]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(rename = "createdAt")]
    pub created_at: u64,
    #[serde(rename = "updatedAt")]
    pub updated_at: u64,
    #[serde(rename = "scheduledAt", skip_serializing_if = "Option::is_none")]
    pub scheduled_at: Option<u64>,
    #[serde(rename = "lastDeliveredAt", skip_serializing_if = "Option::is_none")]
    pub last_delivered_at: Option<u64>,
    #[serde(default, rename = "deliveries")]
    pub deliveries: u64,
    #[serde(default, rename = "dtstartMs")]
    pub dtstart_ms: u64,
    #[serde(default, rename = "stepSeconds")]
    pub step_seconds: u64,
    #[serde(default, rename = "occurrenceCount")]
    pub occurrence_count: Option<u64>,
    #[serde(default, rename = "untilMs")]
    pub until_ms: Option<u64>,
}

fn default_target() -> String {
    "this_session".into()
}

pub fn compute_next_occurrence(
    dtstart_ms: u64,
    step_seconds: u64,
    count: Option<u64>,
    until_ms: Option<u64>,
    now_ms_value: u64,
    min_index: u64,
) -> Option<u64> {
    if step_seconds == 0 {
        return None;
    }
    let step_ms = step_seconds.saturating_mul(1000);
    let mut index = if now_ms_value <= dtstart_ms {
        0
    } else {
        ((now_ms_value - dtstart_ms) / step_ms) + 1
    };
    if index < min_index {
        index = min_index;
    }
    if let Some(c) = count {
        if index >= c {
            return None;
        }
    }
    let next = dtstart_ms.saturating_add(index.saturating_mul(step_ms));
    if let Some(u) = until_ms {
        if next > u {
            return None;
        }
    }
    Some(next)
}

/// Parse the supported RRULE subset: `DTSTART...` newline `RRULE:FREQ=...`.
/// Returns `(dtstart_ms, step_seconds, count, until_ms)`.
pub fn parse_rrule(rrule: &str) -> Result<(u64, u64, Option<u64>, Option<u64>)> {
    let mut dtstart_line: Option<String> = None;
    let mut rrule_line: Option<String> = None;
    for raw in rrule.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("DTSTART") {
            // Forms: DTSTART:20260101T090000Z, DTSTART;TZID=Europe/Berlin:20260101T090000
            if let Some(idx) = rest.rfind(':') {
                dtstart_line = Some(rest[idx + 1..].trim().to_string());
            }
        } else if let Some(rest) = line.strip_prefix("RRULE:") {
            rrule_line = Some(rest.trim().to_string());
        }
    }
    let dt = dtstart_line.ok_or_else(|| HarnessError::new("INVALID_RRULE", "rrule requires a DTSTART line"))?;
    let dt_clean = dt.trim_end_matches('Z');
    let naive = NaiveDateTime::parse_from_str(dt_clean, "%Y%m%dT%H%M%S")
        .or_else(|_| NaiveDateTime::parse_from_str(dt_clean, "%Y%m%dT%H%M"))
        .map_err(|_| HarnessError::new("INVALID_RRULE", format!("invalid DTSTART value \"{dt}\"")))?;
    let dtstart_ms = Utc.from_utc_datetime(&naive).timestamp_millis().max(0) as u64;
    let rr = rrule_line.ok_or_else(|| HarnessError::new("INVALID_RRULE", "rrule requires an RRULE line"))?;
    let mut freq = String::new();
    let mut interval = 1u64;
    let mut count = None;
    let mut until_ms = None;
    for part in rr.split(';') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        match k.trim().to_ascii_uppercase().as_str() {
            "FREQ" => freq = v.trim().to_ascii_uppercase(),
            "INTERVAL" => {
                interval = v
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| HarnessError::new("INVALID_RRULE", "INTERVAL must be a positive integer"))?;
            }
            "COUNT" => {
                count = Some(
                    v.trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| HarnessError::new("INVALID_RRULE", "COUNT must be a positive integer"))?,
                );
            }
            "UNTIL" => {
                let u = v.trim().trim_end_matches('Z');
                let naive = NaiveDateTime::parse_from_str(u, "%Y%m%dT%H%M%S")
                    .or_else(|_| NaiveDateTime::parse_from_str(u, "%Y%m%dT%H%M"))
                    .map_err(|_| HarnessError::new("INVALID_RRULE", "invalid UNTIL value"))?;
                until_ms = Some(Utc.from_utc_datetime(&naive).timestamp_millis().max(0) as u64);
            }
            _ => {}
        }
    }
    let base = match freq.as_str() {
        "SECONDLY" => 1,
        "MINUTELY" => 60,
        "HOURLY" => 3600,
        "DAILY" => 86_400,
        "WEEKLY" => 604_800,
        other => {
            return Err(HarnessError::new(
                "INVALID_RRULE",
                format!("unsupported RRULE frequency \"{other}\" (supported: SECONDLY, MINUTELY, HOURLY, DAILY, WEEKLY)"),
            ));
        }
    };
    Ok((dtstart_ms, base * interval, count, until_ms))
}

#[derive(Clone)]
pub struct ScheduleStore {
    path: PathBuf,
    tasks: Arc<Mutex<Vec<ScheduleTask>>>,
}

impl ScheduleStore {
    pub fn new(path: PathBuf) -> Self {
        let tasks = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<ScheduleTask>>(&t).ok())
            .unwrap_or_default();
        Self {
            path,
            tasks: Arc::new(Mutex::new(tasks)),
        }
    }

    fn persist(&self, tasks: &[ScheduleTask]) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(tasks) {
            let _ = std::fs::write(&self.path, text + "\n");
        }
    }

    pub fn create(&self, task: ScheduleTask) -> Result<ScheduleTask> {
        let mut guard = self.tasks.lock().unwrap();
        guard.push(task.clone());
        self.persist(&guard);
        Ok(task)
    }

    pub fn list(&self) -> Vec<ScheduleTask> {
        self.tasks.lock().unwrap().clone()
    }

    pub fn get(&self, id: &str) -> Option<ScheduleTask> {
        self.tasks.lock().unwrap().iter().find(|t| t.id == id).cloned()
    }

    pub fn update(&self, id: &str, f: impl FnOnce(&mut ScheduleTask) -> Result<()>) -> Result<ScheduleTask> {
        let mut guard = self.tasks.lock().unwrap();
        let task = guard
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| HarnessError::new("SCHEDULE_NOT_FOUND", format!("unknown scheduled task \"{id}\"")))?;
        f(task)?;
        task.updated_at = now_ms();
        let out = task.clone();
        self.persist(&guard);
        Ok(out)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let mut guard = self.tasks.lock().unwrap();
        let before = guard.len();
        guard.retain(|t| t.id != id);
        if guard.len() == before {
            return Err(HarnessError::new("SCHEDULE_NOT_FOUND", format!("unknown scheduled task \"{id}\"")));
        }
        self.persist(&guard);
        Ok(())
    }

    /// Due active tasks (scheduledAt <= now), with the current next occurrence.
    pub fn due(&self, now: u64) -> Vec<ScheduleTask> {
        self.tasks
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.active && t.scheduled_at.map(|s| s <= now).unwrap_or(false))
            .cloned()
            .collect()
    }

    pub fn mark_delivered(&self, id: &str, now: u64) -> Option<ScheduleTask> {
        let mut guard = self.tasks.lock().unwrap();
        let task = guard.iter_mut().find(|t| t.id == id)?;
        task.last_delivered_at = Some(now);
        task.deliveries += 1;
        let next = compute_next_occurrence(
            task.dtstart_ms,
            task.step_seconds,
            task.occurrence_count,
            task.until_ms,
            now,
            task.deliveries,
        );
        task.scheduled_at = next;
        if next.is_none() {
            task.active = false;
        }
        task.updated_at = now;
        let out = task.clone();
        self.persist(&guard);
        Some(out)
    }

    pub fn set_active(&self, id: &str, active: bool) -> Result<ScheduleTask> {
        self.update(id, |task| {
            task.active = active;
            if active && task.scheduled_at.is_none() {
                task.scheduled_at = compute_next_occurrence(
                    task.dtstart_ms,
                    task.step_seconds,
                    task.occurrence_count,
                    task.until_ms,
                    now_ms(),
                    task.deliveries,
                );
            }
            Ok(())
        })
    }
}

fn validate_title(title: &str) -> Result<String> {
    let t = title.trim();
    if t.is_empty() {
        return Err(HarnessError::invalid_args("invalid arguments: title must be non-empty"));
    }
    if t.chars().count() > 120 {
        return Err(HarnessError::invalid_args("invalid arguments: title must be at most 120 characters"));
    }
    Ok(t.to_string())
}

fn validate_target(target: &str) -> Result<String> {
    let t = target.trim();
    if t.is_empty() {
        return Ok("this_session".into());
    }
    if !matches!(t, "this_session" | "new_once" | "new") {
        return Err(HarnessError::invalid_args(format!(
            "invalid arguments: target must be this_session, new_once, or new (got \"{t}\")"
        )));
    }
    Ok(t.to_string())
}

pub struct ScheduleCreateTool;

#[async_trait]
impl Tool for ScheduleCreateTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "schedule_create".into(),
            description: "Create a scheduled task. At each occurrence of rrule, prompt is delivered to the target session as a scheduled message from the user. The result includes the task id and the next occurrence as scheduledAt in UTC.".into(),
            parameters: object_schema(
                json!({
                    "title": {"type": "string", "description": "Task name of at most 120 characters in the user's language: action plus object."},
                    "prompt": {"type": "string", "description": "Instruction delivered at each occurrence."},
                    "rrule": {"type": "string", "description": "Supported RFC 5545 subset: one DTSTART line, a newline, and one RRULE line."},
                    "target": {"type": "string", "enum": ["this_session", "new_once", "new"], "description": "Destination: this_session, new_once, or new."}
                }),
                &["title", "prompt", "rrule"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.agent_depth > 0 {
            return Err(HarnessError::new(
                "SCHEDULE_FORBIDDEN",
                "delegated subagents cannot manage scheduled tasks",
            ));
        }
        let title = validate_title(args.get("title").and_then(Value::as_str).unwrap_or(""))?;
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: prompt must be non-empty"))?
            .to_string();
        let rrule = args.get("rrule").and_then(Value::as_str).unwrap_or("");
        let (dtstart_ms, step_seconds, count, until_ms) = parse_rrule(rrule)?;
        let target = validate_target(args.get("target").and_then(Value::as_str).unwrap_or("this_session"))?;
        let now = now_ms();
        let scheduled = compute_next_occurrence(dtstart_ms, step_seconds, count, until_ms, now, 0);
        let task = ScheduleTask {
            id: random_id("schedule"),
            title,
            prompt,
            rrule: rrule.to_string(),
            target: target.clone(),
            session_id: if target == "this_session" { Some(ctx.session_id.clone()) } else { None },
            workspace_root: Some(ctx.workspace_root.to_string_lossy().to_string()),
            active: scheduled.is_some(),
            created_at: now,
            updated_at: now,
            scheduled_at: scheduled,
            last_delivered_at: None,
            deliveries: 0,
            dtstart_ms,
            step_seconds,
            occurrence_count: count,
            until_ms,
        };
        let rt = ctx.runtime::<crate::ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "schedule storage is not mounted")
        })?;
        let task = rt.schedules.create(task)?;
        if let Some(bridge) = &ctx.session {
            let _ = bridge
                .append_event("schedule/change", json!({"operation": "create", "task": task}))
                .await;
        }
        let out = json!({
            "id": task.id,
            "title": task.title,
            "scheduledAt": task.scheduled_at,
            "target": task.target,
            "active": task.active,
        });
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}

pub struct ScheduleListTool;

#[async_trait]
impl Tool for ScheduleListTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "schedule_list".into(),
            description: "List scheduled tasks, including tasks created from other sessions. Active tasks come first, ordered by scheduledAt.".into(),
            parameters: object_schema(
                json!({
                    "active": {"type": "boolean", "description": "true for active tasks only; false for paused and ended tasks only; omitted for all tasks."},
                    "limit": {"type": "integer", "description": "Page size from 1 to 500; defaults to 100."},
                    "offset": {"type": "integer", "description": "Number of tasks to skip; defaults to 0."}
                }),
                &[],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = ctx.runtime::<crate::ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "schedule storage is not mounted")
        })?;
        let active_filter = args.get("active").and_then(Value::as_bool);
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
        if !(1..=500).contains(&limit) {
            return Err(HarnessError::invalid_args("invalid arguments: limit must be between 1 and 500"));
        }
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let mut tasks: Vec<ScheduleTask> = rt
            .schedules
            .list()
            .into_iter()
            .filter(|t| active_filter.map(|a| t.active == a).unwrap_or(true))
            .collect();
        tasks.sort_by_key(|t| (!t.active, t.scheduled_at.unwrap_or(u64::MAX)));
        let total = tasks.len();
        let page: Vec<ScheduleTask> = tasks.into_iter().skip(offset).take(limit).collect();
        let out = json!({"tasks": page, "total": total, "offset": offset});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}

pub struct ScheduleViewTool;

#[async_trait]
impl Tool for ScheduleViewTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "schedule_view".into(),
            description: "View one scheduled task by id.".into(),
            parameters: object_schema(
                json!({"id": {"type": "string", "description": "Task id."}}),
                &["id"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        let rt = ctx.runtime::<crate::ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "schedule storage is not mounted")
        })?;
        let task = rt
            .schedules
            .get(id)
            .ok_or_else(|| HarnessError::new("SCHEDULE_NOT_FOUND", format!("unknown scheduled task \"{id}\"")))?;
        let out = serde_json::to_value(&task).unwrap_or(Value::Null);
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}

pub struct ScheduleEditTool;

#[async_trait]
impl Tool for ScheduleEditTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "schedule_edit".into(),
            description: "Update, pause, resume, or delete one scheduled task by id. Deleting does not retract queued messages.".into(),
            parameters: object_schema(
                json!({
                    "id": {"type": "string", "description": "Task id."},
                    "action": {"type": "string", "enum": ["update", "delete"], "description": "update applies the provided fields, at least one; delete removes the task."},
                    "title": {"type": "string"},
                    "prompt": {"type": "string"},
                    "rrule": {"type": "string"},
                    "target": {"type": "string", "enum": ["this_session", "new_once", "new"]},
                    "active": {"type": "boolean"}
                }),
                &["id"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        if ctx.agent_depth > 0 {
            return Err(HarnessError::new(
                "SCHEDULE_FORBIDDEN",
                "delegated subagents cannot manage scheduled tasks",
            ));
        }
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        let action = args.get("action").and_then(Value::as_str).unwrap_or("update");
        let rt = ctx.runtime::<crate::ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "schedule storage is not mounted")
        })?;
        if action == "delete" {
            rt.schedules.delete(id)?;
            if let Some(bridge) = &ctx.session {
                let _ = bridge
                    .append_event("schedule/change", json!({"operation": "delete", "id": id}))
                    .await;
            }
            return Ok(ToolOutput::ok(format!("Deleted scheduled task {id}."))
                .with_meta(json!({"deleted": id})));
        }
        let title = match args.get("title").and_then(Value::as_str) {
            Some(t) => Some(validate_title(t)?),
            None => None,
        };
        let prompt = match args.get("prompt").and_then(Value::as_str) {
            Some(p) => {
                if p.trim().is_empty() {
                    return Err(HarnessError::invalid_args("invalid arguments: prompt must be non-empty"));
                }
                Some(p.trim().to_string())
            }
            None => None,
        };
        let rrule = match args.get("rrule").and_then(Value::as_str) {
            Some(r) => Some(parse_rrule(r)?),
            None => None,
        };
        let target = match args.get("target").and_then(Value::as_str) {
            Some(t) => Some(validate_target(t)?),
            None => None,
        };
        let active = args.get("active").and_then(Value::as_bool);
        if title.is_none()
            && prompt.is_none()
            && rrule.is_none()
            && target.is_none()
            && active.is_none()
        {
            return Err(HarnessError::invalid_args("invalid arguments: update requires at least one field"));
        }
        let now = now_ms();
        let updated = rt.schedules.update(id, |task| {
            if let Some(t) = title.clone() {
                task.title = t;
            }
            if let Some(p) = prompt.clone() {
                task.prompt = p;
            }
            if let Some((dt, step, count, until)) = rrule {
                task.dtstart_ms = dt;
                task.step_seconds = step;
                task.occurrence_count = count;
                task.until_ms = until;
                if let Some(r) = args.get("rrule").and_then(Value::as_str) {
                    task.rrule = r.to_string();
                }
                task.scheduled_at = compute_next_occurrence(dt, step, count, until, now, 0);
            }
            if let Some(t) = target.clone() {
                task.target = t.clone();
                task.session_id = if t == "this_session" { Some(ctx.session_id.clone()) } else { None };
            }
            if let Some(a) = active {
                task.active = a;
                if a && task.scheduled_at.is_none() {
                    task.scheduled_at = compute_next_occurrence(
                        task.dtstart_ms,
                        task.step_seconds,
                        task.occurrence_count,
                        task.until_ms,
                        now,
                        task.deliveries,
                    );
                }
            }
            Ok(())
        })?;
        if let Some(bridge) = &ctx.session {
            let _ = bridge
                .append_event("schedule/change", json!({"operation": "update", "task": updated}))
                .await;
        }
        let out = serde_json::to_value(&updated).unwrap_or(Value::Null);
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_default()).with_meta(out))
    }
}
