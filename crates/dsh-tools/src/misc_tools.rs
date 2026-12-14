//! Session-scoped and collaboration tools: todo_write, goal tools, plan exit,
//! skill loader, ask_user_question, present, session query/listing tools, and
//! MCP resource tools.

use std::fs;

use async_trait::async_trait;
use dsh_core::util::{now_ms, resolve_path};
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::ToolRuntime;
use crate::registry::object_schema;

fn session_bridge<'a>(ctx: &'a ToolContext) -> Result<&'a std::sync::Arc<dyn dsh_core::SessionBridge>> {
    ctx.session.as_ref().ok_or_else(|| {
        HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "owning session bridge is not mounted")
    })
}

pub struct TodoWriteTool;

#[async_trait]
impl Tool for TodoWriteTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "todo_write".into(),
            description: "Record and update a task list to plan multi-step work and show progress; skip it for trivial single-step tasks. Add one todo per concrete step before you start. While work remains, keep the todos being worked on `in_progress`, several only when work runs in parallel. Mark each todo `completed` as soon as it is done.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "todos": {
                        "type": "array",
                        "description": "The COMPLETE task list, replacing any previous list.",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "content": {"type": "string", "description": "What the task is — a short imperative line."},
                                "status": {
                                    "type": "string",
                                    "description": "pending (not started) | in_progress (now) | completed (done).",
                                    "enum": ["pending", "in_progress", "completed"]
                                }
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["todos"]
            }),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let arr = args
            .get("todos")
            .and_then(Value::as_array)
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: todos must be an array"))?;
        let mut todos = Vec::new();
        for item in arr {
            let obj = item.as_object().ok_or_else(|| {
                HarnessError::invalid_args("invalid arguments: each todo must be an object")
            })?;
            if let Some(extra) = obj.keys().find(|k| !matches!(k.as_str(), "content" | "status")) {
                return Err(HarnessError::invalid_args(format!(
                    "invalid arguments: unexpected todo field \"{extra}\""
                )));
            }
            let content = obj
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    HarnessError::invalid_args("invalid arguments: todo content must be a non-empty string")
                })?;
            let status = obj.get("status").and_then(Value::as_str).unwrap_or("");
            if !matches!(status, "pending" | "in_progress" | "completed") {
                return Err(HarnessError::invalid_args(format!(
                    "invalid arguments: todo status must be pending, in_progress, or completed (got \"{status}\")"
                )));
            }
            todos.push(json!({"content": content, "status": status}));
        }
        let bridge = session_bridge(ctx)?;
        bridge.append_event("todo/write", json!({"todos": todos})).await?;
        let completed = todos.iter().filter(|t| t["status"] == "completed").count();
        let in_progress = todos.iter().filter(|t| t["status"] == "in_progress").count();
        let text = if todos.is_empty() {
            "Cleared the todo list.".to_string()
        } else {
            format!(
                "Updated todo list: {} item(s), {} completed, {} in progress.",
                todos.len(),
                completed,
                in_progress
            )
        };
        Ok(ToolOutput::ok(text).with_meta(json!({"todos": todos})))
    }
}

// ---------------------------------------------------------------------------
// Goals

fn goal_view(snapshot: &Value) -> Value {
    let g = snapshot.get("goal").cloned().unwrap_or_else(|| json!({}));
    let phase = g.get("phase").and_then(Value::as_str).unwrap_or("active");
    let mut goal = json!({
        "id": g.get("id"),
        "revision": g.get("revision"),
        "objective": g.get("objective"),
        "phase": phase,
        "roundsStarted": snapshot.get("roundsStarted").and_then(Value::as_u64).unwrap_or(0),
        "maxGoalRounds": g.get("maxGoalRounds"),
    });
    if let Some(br) = g.get("blockedReason") {
        if !br.is_null() {
            goal["blockedReason"] = br.clone();
        }
    }
    json!({
        "goal": goal,
        "activation": if phase == "active" { "armed" } else { "disarmed" },
    })
}

fn goal_text(snapshot: &Value) -> String {
    serde_json::to_string(&goal_view(snapshot)).unwrap_or_else(|_| "{}".into())
}

pub struct CreateGoalTool;

#[async_trait]
impl Tool for CreateGoalTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "create_goal".into(),
            description: "Create a persisted goal that keeps this session working across automatic continuation rounds. Use it when the direct human request is a long-running objective, even if the user did not say \"goal\"; not for single-turn work.".into(),
            parameters: object_schema(
                json!({
                    "objective": {"type": "string", "description": "The concrete completion objective inferred from the direct human request."},
                    "max_goal_rounds": {"type": "number", "description": "Optional positive safe-integer limit on automatic continuation rounds."}
                }),
                &["objective"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let objective = args
            .get("objective")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: objective must be a non-empty string"))?;
        let max_rounds = match args.get("max_goal_rounds") {
            None | Some(Value::Null) => 256u64,
            Some(v) => {
                let n = v.as_f64().filter(|f| *f >= 1.0 && f.fract() == 0.0).ok_or_else(|| {
                    HarnessError::invalid_args("invalid arguments: max_goal_rounds must be a positive integer")
                })?;
                n as u64
            }
        };
        let bridge = session_bridge(ctx)?;
        if let Some(existing) = bridge.goal().await {
            let phase = existing.pointer("/goal/phase").and_then(Value::as_str).unwrap_or("");
            if matches!(phase, "active" | "paused" | "blocked") {
                return Err(HarnessError::new(
                    "GOAL_EXISTS",
                    "a goal is already current for this session; complete or clear it before creating another",
                ));
            }
        }
        let now = now_ms();
        let id = dsh_core::random_id("goal");
        let snapshot = json!({
            "kind": "goal/change",
            "version": 1,
            "operation": "create",
            "goal": {
                "id": id,
                "revision": 1,
                "objective": objective,
                "phase": "active",
                "maxGoalRounds": max_rounds,
            },
            "roundsStarted": 0,
            "createdAt": now,
            "updatedAt": now,
        });
        bridge.set_goal(snapshot.clone()).await?;
        let view = goal_view(&snapshot);
        Ok(ToolOutput::ok(serde_json::to_string(&view).unwrap_or_else(|_| "{}".into())).with_meta(view))
    }
}

pub struct GetGoalTool;

#[async_trait]
impl Tool for GetGoalTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "get_goal".into(),
            description: "Read the current session goal, including the id and revision that update_goal requires.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let bridge = session_bridge(ctx)?;
        match bridge.goal().await {
            Some(g) => Ok(ToolOutput::ok(goal_text(&g)).with_meta(g)),
            None => Ok(ToolOutput::ok("No goal is active for this session.").with_meta(Value::Null)),
        }
    }
}

pub struct UpdateGoalTool;

#[async_trait]
impl Tool for UpdateGoalTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "update_goal".into(),
            description: "Update the current goal.".into(),
            parameters: object_schema(
                json!({
                    "goal_id": {"type": "string", "description": "Exact id returned by get_goal."},
                    "revision": {"type": "number", "description": "Exact positive revision returned by get_goal."},
                    "action": {
                        "type": "string",
                        "description": "edit, pause, and resume require a direct top-level human request. complete and blocked are also allowed during an automatic continuation of this goal; blocked is rejected before the configured minimum round count.",
                        "enum": ["edit", "pause", "resume", "complete", "blocked"]
                    },
                    "objective": {"type": "string", "description": "Replacement objective; valid only with action edit."},
                    "max_goal_rounds": {"type": "number", "description": "Replacement cap; valid only with action edit."},
                    "blocked_reason": {"type": "string", "description": "Required only with action blocked: the concrete condition that persisted across rounds and blocks progress."}
                }),
                &["goal_id", "revision", "action"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let goal_id = args.get("goal_id").and_then(Value::as_str).unwrap_or("");
        let revision = args.get("revision").and_then(Value::as_u64).unwrap_or(0);
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        if goal_id.is_empty() || revision == 0 {
            return Err(HarnessError::invalid_args(
                "invalid arguments: goal_id and positive revision are required",
            ));
        }
        let bridge = session_bridge(ctx)?;
        let current = bridge.goal().await.ok_or_else(|| {
            HarnessError::new("GOAL_NOT_FOUND", "no goal is active for this session")
        })?;
        let current_id = current.pointer("/goal/id").and_then(Value::as_str).unwrap_or("");
        let current_rev = current.pointer("/goal/revision").and_then(Value::as_u64).unwrap_or(0);
        if current_id != goal_id {
            return Err(HarnessError::new(
                "GOAL_NOT_FOUND",
                format!("goal \"{goal_id}\" is not the current goal"),
            ));
        }
        if current_rev != revision {
            return Err(HarnessError::new(
                "GOAL_REVISION_CONFLICT",
                format!("goal revision has changed (current revision {current_rev})"),
            ));
        }
        let mut goal = current.get("goal").cloned().unwrap_or_else(|| json!({}));
        let phase = goal.get("phase").and_then(Value::as_str).unwrap_or("active").to_string();
        let rounds = current.get("roundsStarted").and_then(Value::as_u64).unwrap_or(0);
        match action {
            "edit" => {
                if phase == "complete" {
                    return Err(HarnessError::new("GOAL_INVALID_TRANSITION", "a completed goal cannot be edited"));
                }
                if let Some(obj) = args.get("objective").and_then(Value::as_str) {
                    if obj.trim().is_empty() {
                        return Err(HarnessError::invalid_args("invalid arguments: objective must be non-empty"));
                    }
                    goal["objective"] = json!(obj.trim());
                } else if args.get("max_goal_rounds").is_none() {
                    return Err(HarnessError::invalid_args(
                        "invalid arguments: edit requires objective or max_goal_rounds",
                    ));
                }
                if let Some(r) = args.get("max_goal_rounds").and_then(Value::as_u64) {
                    if r == 0 {
                        return Err(HarnessError::invalid_args("invalid arguments: max_goal_rounds must be positive"));
                    }
                    goal["maxGoalRounds"] = json!(r);
                }
            }
            "pause" => {
                if phase != "active" {
                    return Err(HarnessError::new(
                        "GOAL_INVALID_TRANSITION",
                        format!("cannot pause a goal in phase \"{phase}\""),
                    ));
                }
                goal["phase"] = json!("paused");
            }
            "resume" => {
                if phase != "paused" {
                    return Err(HarnessError::new(
                        "GOAL_INVALID_TRANSITION",
                        format!("cannot resume a goal in phase \"{phase}\""),
                    ));
                }
                goal["phase"] = json!("active");
                if let Some(obj) = goal.as_object_mut() {
                    obj.remove("blockedReason");
                }
            }
            "complete" => {
                if phase == "complete" {
                    return Err(HarnessError::new("GOAL_INVALID_TRANSITION", "goal is already complete"));
                }
                goal["phase"] = json!("complete");
                if let Some(obj) = goal.as_object_mut() {
                    obj.remove("blockedReason");
                }
            }
            "blocked" => {
                let reason = args
                    .get("blocked_reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        HarnessError::invalid_args("invalid arguments: blocked_reason is required with action blocked")
                    })?;
                if rounds < 3 {
                    return Err(HarnessError::new(
                        "GOAL_BLOCKED_TOO_EARLY",
                        format!("goal cannot be blocked before 3 admitted rounds (roundsStarted={rounds})"),
                    ));
                }
                goal["phase"] = json!("blocked");
                goal["blockedReason"] = json!({"code": "blocked", "message": reason});
            }
            other => {
                return Err(HarnessError::invalid_args(format!(
                    "invalid arguments: unsupported action \"{other}\""
                )));
            }
        }
        goal["revision"] = json!(current_rev + 1);
        let now = now_ms();
        let snapshot = json!({
            "kind": "goal/change",
            "version": 1,
            "operation": action,
            "goal": goal,
            "roundsStarted": rounds,
            "createdAt": current.get("createdAt").cloned().unwrap_or(json!(now)),
            "updatedAt": now,
        });
        bridge.set_goal(snapshot.clone()).await?;
        let view = goal_view(&snapshot);
        Ok(ToolOutput::ok(serde_json::to_string(&view).unwrap_or_else(|_| "{}".into())).with_meta(view))
    }
}

// ---------------------------------------------------------------------------
// Plan mode

pub struct ExitPlanModeTool;

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "exit_plan_mode".into(),
            description: "Use only in plan mode. Present your plan for the user's review and, on approval, leave plan mode. The user may approve (carry out the plan from your next step) or keep planning — their feedback comes back in the tool result; revise and present again.".into(),
            parameters: object_schema(
                json!({
                    "plan": {"type": "string", "description": "The complete plan, as markdown, starting with a # heading that names it."}
                }),
                &["plan"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let plan = args.get("plan").and_then(Value::as_str).unwrap_or("").trim();
        if plan.is_empty() || !plan.starts_with('#') {
            return Err(HarnessError::invalid_args(
                "invalid arguments: plan must be markdown starting with a # heading",
            ));
        }
        let bridge = session_bridge(ctx)?;
        if !bridge.plan_mode().await {
            return Err(HarnessError::new(
                "PLAN_MODE_INACTIVE",
                "exit_plan_mode can only be called while plan mode is active",
            ));
        }
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "user question runtime is not mounted")
        })?;
        let questions = json!({
            "questions": [{
                "id": "plan-review",
                "header": "Review plan",
                "question": format!("Review this plan:\n\n{plan}\n\nApprove to leave plan mode, or keep planning with feedback."),
                "options": [
                    {"label": "Approve plan", "description": "Leave plan mode and carry out the plan from the next step."},
                    {"label": "Keep planning", "description": "Stay in plan mode and revise with feedback."}
                ]
            }]
        });
        let answer = rt.questions.ask(&ctx.session_id, questions).await?;
        if answer.get("cancelled").and_then(Value::as_bool) == Some(true) {
            return Ok(ToolOutput::ok("Plan review was cancelled; staying in plan mode.")
                .with_meta(json!({"approved": false, "cancelled": true})));
        }
        let first = answer
            .pointer("/answers/0")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let selected: Vec<String> = first
            .get("selected")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        let custom = first.get("custom").and_then(Value::as_str).unwrap_or("").to_string();
        let approved = selected.iter().any(|s| s.to_lowercase().contains("approve"))
            && custom.trim().is_empty();
        if approved {
            bridge.set_plan_mode(false, Some(plan.to_string())).await?;
            Ok(ToolOutput::ok("Plan approved. You may now execute the plan from the next step.")
                .with_meta(json!({"approved": true, "plan": plan})))
        } else {
            let feedback = if !custom.trim().is_empty() {
                custom
            } else {
                "Keep planning.".to_string()
            };
            bridge.set_plan_mode(true, Some(plan.to_string())).await?;
            Ok(ToolOutput::ok(format!(
                "The user chose to keep planning. Feedback: {feedback}\nRevise the plan and present it again."
            ))
            .with_meta(json!({"approved": false, "feedback": feedback})))
        }
    }
}

// ---------------------------------------------------------------------------
// Skill

pub struct SkillTool;

#[async_trait]
impl Tool for SkillTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "skill".into(),
            description: "Load the full instructions for a skill. Call it before acting on a task that names or clearly matches a skill in the session skill catalog.".into(),
            parameters: object_schema(
                json!({
                    "name": {"type": "string", "description": "The exact skill name from the available skills list."}
                }),
                &["name"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: name must be a non-empty string"))?;
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "skill runtime is not mounted")
        })?;
        let (info, content) = rt.skills.load(name)?;
        let base_dir = std::path::Path::new(&info.path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let text = [
            format!("<skill_content name=\"{}\">", info.name),
            "<skill_resources>".to_string(),
            format!("Base directory for this skill: {base_dir}"),
            "Resolve relative paths mentioned by this skill against the base directory before using them. Load referenced resources only as needed.".to_string(),
            "</skill_resources>".to_string(),
            String::new(),
            "<skill_instructions>".to_string(),
            content.trim_end().to_string(),
            "</skill_instructions>".to_string(),
            "</skill_content>".to_string(),
        ]
        .join("\n");
        Ok(ToolOutput::ok(text).with_meta(json!({
            "name": info.name,
            "provider": "filesystem",
            "resourceBase": {"kind": "directory", "path": base_dir},
            "content": content,
        })))
    }
}

// ---------------------------------------------------------------------------
// ask_user_question

pub struct AskUserQuestionTool;

#[async_trait]
impl Tool for AskUserQuestionTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "ask_user_question".into(),
            description: "Ask the user a concise question when you need confirmation, a choice, or missing information before proceeding. An answer item with empty selected and no custom means the user skipped that question: continue without it, do not ask it again, and do not treat the skip as permission.".into(),
            parameters: object_schema(
                json!({
                    "questions": {
                        "type": "array",
                        "description": "Questions to ask the user before continuing.",
                        "items": {
                            "type": "object",
                            "additionalProperties": true,
                            "properties": {
                                "id": {"type": "string", "description": "Stable id for this question; echoed in the answer."},
                                "question": {"type": "string", "description": "The specific question to ask the user."},
                                "header": {"type": "string", "description": "Optional short heading for the question, such as \"Confirm\" or \"Choose Mode\"."},
                                "options": {
                                    "type": "array",
                                    "description": "Optional choices to show the user. If you recommend one, put it first and append \"(Recommended)\" to that label.",
                                    "items": {
                                        "type": "object",
                                        "additionalProperties": true,
                                        "properties": {
                                            "label": {"type": "string", "description": "Short user-facing option label."},
                                            "description": {"type": "string", "description": "One sentence explaining the tradeoff or impact."}
                                        },
                                        "required": ["label"]
                                    }
                                },
                                "multi_select": {"type": "boolean", "description": "Whether several options may be selected."}
                            },
                            "required": ["id", "question"]
                        }
                    }
                }),
                &["questions"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let arr = args
            .get("questions")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: questions must be a non-empty array"))?;
        let mut ids = std::collections::HashSet::new();
        for q in arr {
            let id = q
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| HarnessError::invalid_args("invalid arguments: each question needs a non-empty id"))?;
            if !ids.insert(id.to_string()) {
                return Err(HarnessError::invalid_args(format!(
                    "invalid arguments: duplicate question id \"{id}\""
                )));
            }
            if q.get("question").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty() {
                return Err(HarnessError::invalid_args("invalid arguments: each question needs non-empty question text"));
            }
        }
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "user question runtime is not mounted")
        })?;
        let answer = rt.questions.ask(&ctx.session_id, args.clone()).await?;
        let text = if answer.get("cancelled").and_then(Value::as_bool) == Some(true) {
            "User cancelled the questions.".to_string()
        } else {
            let mut out = String::from("Answers:\n");
            if let Some(answers) = answer.get("answers").and_then(Value::as_array) {
                for a in answers {
                    let id = a.get("id").and_then(Value::as_str).unwrap_or("");
                    let selected: Vec<&str> = a
                        .get("selected")
                        .and_then(Value::as_array)
                        .map(|s| s.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let custom = a.get("custom").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!(
                        "- {id}: selected=[{}] custom={}\n",
                        selected.join(", "),
                        if custom.is_empty() { "(none)" } else { custom }
                    ));
                }
            }
            out.trim_end().to_string()
        };
        Ok(ToolOutput::ok(text).with_meta(answer))
    }
}

// ---------------------------------------------------------------------------
// present

pub struct PresentTool;

#[async_trait]
impl Tool for PresentTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "present".into(),
            description: "Declare existing files as final deliverables for the user. Hosts may show presented files only after your turn ends, so call it once the files are final. If the user needs to review files earlier, such as before a tool call that waits for their answer, link them in your message instead. Use it when the user needs a separate file, especially Office documents, spreadsheets, and slide decks; prefer your final response when that suffices. The user opens the current files; their contents are not copied.".into(),
            parameters: object_schema(
                json!({
                    "files": {
                        "type": "array",
                        "description": "Usually the 1-2 most important deliverables; at most 4 per call.",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "path": {"type": "string", "description": "Path of an existing regular file. Relative paths use the Session working directory."},
                                "description": {"type": "string", "description": "Brief description for the user."}
                            },
                            "required": ["path"]
                        }
                    }
                }),
                &["files"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let files = args
            .get("files")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty() && a.len() <= 4)
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: files must contain 1-4 items"))?;
        let mut presented = Vec::new();
        for f in files {
            let obj = f.as_object().ok_or_else(|| HarnessError::invalid_args("invalid arguments: each file must be an object"))?;
            if let Some(extra) = obj.keys().find(|k| !matches!(k.as_str(), "path" | "description")) {
                return Err(HarnessError::invalid_args(format!(
                    "invalid arguments: unexpected file field \"{extra}\""
                )));
            }
            let raw = obj.get("path").and_then(Value::as_str).unwrap_or("");
            if raw.trim().is_empty() {
                return Err(HarnessError::invalid_args("invalid arguments: file path must be non-empty"));
            }
            let p = resolve_path(&ctx.cwd_path(), raw);
            if !p.is_file() {
                return Err(HarnessError::new(
                    "FS_NOT_FOUND",
                    format!("cannot present \"{raw}\": file does not exist"),
                ));
            }
            let desc = obj.get("description").and_then(Value::as_str);
            presented.push(json!({
                "path": crate::sandbox::resolve_real(&p).to_string_lossy().to_string(),
                "description": desc,
            }));
        }
        let bridge = session_bridge(ctx)?;
        bridge
            .append_event("deliverables/presented", json!({"files": presented}))
            .await?;
        let text = format!(
            "Presented {} file(s):\n{}",
            presented.len(),
            presented
                .iter()
                .map(|p| p.get("path").and_then(Value::as_str).unwrap_or("").to_string())
                .collect::<Vec<_>>()
                .join("\n")
        );
        Ok(ToolOutput::ok(text).with_meta(json!({"files": presented})))
    }
}

// ---------------------------------------------------------------------------
// Session listing / query tools

pub struct ListSessionTool;

#[async_trait]
impl Tool for ListSessionTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_session".into(),
            description: "List stored Session metadata in the mounted runtime.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "session store is not mounted")
        })?;
        let list = rt.session_store.list()?;
        let json_list: Vec<Value> = list
            .iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "title": s.title,
                    "cwd": s.cwd,
                    "createdAt": s.created_at,
                    "updatedAt": s.updated_at,
                    "eventCount": s.event_count,
                    "origin": s.origin,
                    "parentSession": s.parent_session,
                })
            })
            .collect();
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&json_list).unwrap_or_else(|_| "[]".into()))
            .with_meta(json!({"sessions": json_list})))
    }
}

pub struct ListWorkspaceTool;

#[async_trait]
impl Tool for ListWorkspaceTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_workspace".into(),
            description: "List workspace directories referenced by stored sessions.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "session store is not mounted")
        })?;
        let list = rt.session_store.list()?;
        let mut cwds: Vec<String> = list
            .into_iter()
            .filter_map(|s| s.cwd)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if !ctx.cwd_path().to_string_lossy().is_empty() {
            let c = ctx.cwd_path().to_string_lossy().to_string();
            if !cwds.contains(&c) {
                cwds.push(c);
            }
        }
        let rows: Vec<Value> = cwds.iter().map(|c| json!({"path": c})).collect();
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into()))
            .with_meta(json!({"workspaces": rows})))
    }
}

async fn load_session_events(rt: &ToolRuntime, ctx: &ToolContext, session_id: Option<&str>) -> Result<(String, Vec<Value>)> {
    let target_id = session_id.unwrap_or(&ctx.session_id);
    if target_id == ctx.session_id {
        let bridge = session_bridge(ctx)?;
        let snap = bridge.snapshot().await;
        let events = snap
            .get("events")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        return Ok((target_id.to_string(), events));
    }
    let session = rt.session_store.open(target_id)?;
    let events: Vec<Value> = session
        .events
        .iter()
        .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
        .collect();
    Ok((target_id.to_string(), events))
}

pub struct SessionEventReadTool;

#[async_trait]
impl Tool for SessionEventReadTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "session_event_read".into(),
            description: "Read a bounded range of events from one authorized session.".into(),
            parameters: object_schema(
                json!({
                    "session_id": {"type": "string", "description": "Target session id. Omit for the current session."},
                    "seq_from": {"type": "integer", "description": "Inclusive event sequence lower bound."},
                    "seq_to": {"type": "integer", "description": "Inclusive event sequence upper bound."},
                    "limit": {"type": "integer", "description": "Maximum number of events to return (default 50, max 500)."}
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
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "session store is not mounted")
        })?;
        if let Some(sid) = args.get("session_id").and_then(Value::as_str) {
            if sid.is_empty() {
                return Err(HarnessError::invalid_args("invalid arguments: session_id must be non-empty"));
            }
        }
        let (id, events) = load_session_events(rt, ctx, args.get("session_id").and_then(Value::as_str)).await?;
        let from = args.get("seq_from").and_then(Value::as_u64).unwrap_or(0);
        let to = args.get("seq_to").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50).min(500) as usize;
        let mut selected = Vec::new();
        for ev in events {
            let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0);
            if seq >= from && seq <= to {
                selected.push(ev);
                if selected.len() >= limit {
                    break;
                }
            }
        }
        let out = json!({"sessionId": id, "events": selected});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()))
            .with_meta(out))
    }
}

pub struct SessionEventSearchTool;

#[async_trait]
impl Tool for SessionEventSearchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "session_event_search".into(),
            description: "Search prior events in one authorized session; the current session excludes the step performing this call.".into(),
            parameters: object_schema(
                json!({
                    "session_id": {"type": "string", "description": "Target session id. Omit for the current session."},
                    "query": {"type": "string", "description": "Literal full-text query over the target session."},
                    "seq_from": {"type": "integer", "description": "Inclusive event sequence lower bound."},
                    "seq_to": {"type": "integer", "description": "Inclusive event sequence upper bound."},
                    "time_from": {"type": "string", "description": "Inclusive timezone-qualified ISO 8601 event-time lower bound."},
                    "time_to": {"type": "string", "description": "Inclusive timezone-qualified ISO 8601 event-time upper bound."},
                    "event_types": {"type": "array", "description": "Event types to include.", "items": {"type": "string"}},
                    "surfaces": {"type": "array", "description": "Event surfaces to include.", "items": {"type": "string", "enum": ["current", "shadowed", "log-only"]}}
                }),
                &["query"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: query must be a non-empty string"))?;
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "session store is not mounted")
        })?;
        let (id, events) = load_session_events(rt, ctx, args.get("session_id").and_then(Value::as_str)).await?;
        let from = args.get("seq_from").and_then(Value::as_u64).unwrap_or(0);
        let to = args.get("seq_to").and_then(Value::as_u64).unwrap_or(u64::MAX);
        let time_from = args
            .get("time_from")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis() as u64);
        let time_to = args
            .get("time_to")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis() as u64);
        let event_types: Option<Vec<String>> = args
            .get("event_types")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
        let surfaces: Option<Vec<String>> = args
            .get("surfaces")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
        let mut matches = Vec::new();
        for ev in &events {
            let seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0);
            let time = ev.get("time").and_then(Value::as_u64).unwrap_or(0);
            if seq < from || seq > to {
                continue;
            }
            if let Some(tf) = time_from {
                if time < tf {
                    continue;
                }
            }
            if let Some(tt) = time_to {
                if time > tt {
                    continue;
                }
            }
            let et = ev.get("type").and_then(Value::as_str).unwrap_or("");
            if let Some(types) = &event_types {
                if !types.iter().any(|t| t == et) {
                    continue;
                }
            }
            let is_surface = ev.get("surfaceOp").map(|v| !v.is_null()).unwrap_or(false);
            if let Some(surf) = &surfaces {
                let surface_kind = if is_surface { "current" } else { "log-only" };
                if !surf.iter().any(|s| s == surface_kind || s == "shadowed") {
                    continue;
                }
                if surf.len() == 1 && surf[0] == "shadowed" && !is_surface {
                    continue;
                }
            }
            let data_str = ev.get("data").map(|d| d.to_string()).unwrap_or_default();
            if !data_str.to_lowercase().contains(&query) {
                continue;
            }
            // Snippet around the first match.
            let lower = data_str.to_lowercase();
            let pos = lower.find(&query).unwrap_or(0);
            let start = data_str[..pos.min(data_str.len())]
                .char_indices()
                .rev()
                .nth(80)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let mut end = data_str.len().min(pos + query.len() + 160);
            while !data_str.is_char_boundary(end) {
                end += 1;
            }
            let snippet = data_str[start..end].to_string();
            matches.push(json!({
                "sessionId": id,
                "seq": seq,
                "time": time,
                "type": et,
                "surface": if is_surface { "current" } else { "log-only" },
                "snippet": snippet,
            }));
            if matches.len() >= 100 {
                break;
            }
        }
        let out = json!({"sessionId": id, "query": query, "matches": matches});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()))
            .with_meta(out))
    }
}

pub struct SessionSearchTool;

#[async_trait]
impl Tool for SessionSearchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "session_search".into(),
            description: "Search prior sessions in the caller workspace and return the strongest matching event from each session.".into(),
            parameters: object_schema(
                json!({
                    "query": {"type": "string", "description": "Literal full-text query over prior session history."},
                    "session_ids": {"type": "array", "description": "Optional session ids to include.", "items": {"type": "string"}}
                }),
                &["query"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: query must be a non-empty string"))?;
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "session store is not mounted")
        })?;
        let filter_ids: Option<Vec<String>> = args
            .get("session_ids")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect());
        let list = rt.session_store.list()?;
        let cwd_str = crate::sandbox::resolve_real(&ctx.cwd_path()).to_string_lossy().to_string();
        let mut results = Vec::new();
        for summary in list {
            if summary.id == ctx.session_id {
                continue;
            }
            if let Some(ids) = &filter_ids {
                if !ids.iter().any(|i| i == &summary.id) {
                    continue;
                }
            }
            if let Some(c) = &summary.cwd {
                if c != &cwd_str && summary.origin.is_none() {
                    // Allow workspace matching on raw or resolved path.
                    if crate::sandbox::resolve_real(std::path::Path::new(c)).to_string_lossy().to_string() != cwd_str {
                        continue;
                    }
                }
            }
            let Ok(session) = rt.session_store.open(&summary.id) else { continue };
            for ev in &session.events {
                let data_str = ev.data.to_string();
                if data_str.to_lowercase().contains(&query) {
                    let lower = data_str.to_lowercase();
                    let pos = lower.find(&query).unwrap_or(0);
                    let start = data_str[..pos.min(data_str.len())]
                        .char_indices()
                        .rev()
                        .nth(80)
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    let mut end = data_str.len().min(pos + query.len() + 160);
                    while !data_str.is_char_boundary(end) {
                        end += 1;
                    }
                    results.push(json!({
                        "sessionId": summary.id,
                        "title": summary.title,
                        "cwd": summary.cwd,
                        "seq": ev.seq,
                        "type": ev.event_type,
                        "snippet": data_str[start..end].to_string(),
                    }));
                    break;
                }
            }
        }
        let out = json!({"query": query, "results": results});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()))
            .with_meta(out))
    }
}

// ---------------------------------------------------------------------------
// MCP resource tools

pub struct ListMcpResourcesTool;

#[async_trait]
impl Tool for ListMcpResourcesTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_mcp_resources".into(),
            description: "List resources available from an MCP server.".into(),
            parameters: object_schema(
                json!({
                    "server": {"type": "string", "description": "Configured MCP server name."},
                    "cursor": {"type": "string", "description": "Continuation cursor returned by this server."}
                }),
                &["server"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let server = args.get("server").and_then(Value::as_str).unwrap_or("");
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "MCP manager is not mounted")
        })?;
        let client = rt.mcp.get(server).ok_or_else(|| {
            HarnessError::new("MCP_SERVER_NOT_FOUND", format!("unknown MCP server \"{server}\""))
        })?;
        let mut params = json!({});
        if let Some(cursor) = args.get("cursor").and_then(Value::as_str) {
            params["cursor"] = json!(cursor);
        }
        let result = client.request("resources/list", params).await?;
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string()))
            .with_meta(result))
    }
}

pub struct ListMcpResourceTemplatesTool;

#[async_trait]
impl Tool for ListMcpResourceTemplatesTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "list_mcp_resource_templates".into(),
            description: "List parameterized resource URI templates from an MCP server.".into(),
            parameters: object_schema(
                json!({
                    "server": {"type": "string", "description": "Configured MCP server name."},
                    "cursor": {"type": "string", "description": "Continuation cursor returned by this server."}
                }),
                &["server"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let server = args.get("server").and_then(Value::as_str).unwrap_or("");
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "MCP manager is not mounted")
        })?;
        let client = rt.mcp.get(server).ok_or_else(|| {
            HarnessError::new("MCP_SERVER_NOT_FOUND", format!("unknown MCP server \"{server}\""))
        })?;
        let mut params = json!({});
        if let Some(cursor) = args.get("cursor").and_then(Value::as_str) {
            params["cursor"] = json!(cursor);
        }
        let result = client.request("resources/templates/list", params).await?;
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string()))
            .with_meta(result))
    }
}

pub struct ReadMcpResourceTool;

#[async_trait]
impl Tool for ReadMcpResourceTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "read_mcp_resource".into(),
            description: "Read an MCP resource by URI from the named server. Use a listed URI or an expanded resource template.".into(),
            parameters: object_schema(
                json!({
                    "server": {"type": "string", "description": "Configured MCP server name."},
                    "uri": {"type": "string", "description": "MCP resource URI to read."}
                }),
                &["server", "uri"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let server = args.get("server").and_then(Value::as_str).unwrap_or("");
        let uri = args.get("uri").and_then(Value::as_str).unwrap_or("");
        if uri.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: uri must be non-empty"));
        }
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "MCP manager is not mounted")
        })?;
        let client = rt.mcp.get(server).ok_or_else(|| {
            HarnessError::new("MCP_SERVER_NOT_FOUND", format!("unknown MCP server \"{server}\""))
        })?;
        let result = client.read_resource(uri).await?;
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string()))
            .with_meta(result))
    }
}

// Keep fs imported for future file-backed tools.
#[allow(dead_code)]
fn _touch(_: &fs::Metadata) {}

// ---------------------------------------------------------------------------
// Plugin manager, runtime inspection, workspace dependencies, schedule tools

pub struct PluginManagerTool;

#[async_trait]
impl Tool for PluginManagerTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "plugin_manager".into(),
            description: "List plugins or bundles in the current profile, enable or disable them, install a bundle, or remove an installed bundle. Every action requires danger-full-access permission or approval for this call. Changes affect every session in this profile. Package installation can execute allowed build scripts.".into(),
            parameters: object_schema(
                json!({
                    "action": {
                        "type": "string",
                        "description": "Management operation.",
                        "enum": ["list_plugins", "list_bundles", "set_plugin", "set_bundle", "install_bundle", "remove_bundle"]
                    },
                    "target": {"type": "string", "description": "Plugin or bundle identifier."},
                    "enabled": {"type": "boolean", "description": "Enable or disable state for set_* actions."},
                    "package": {"type": "string", "description": "Package spec for install_bundle."},
                    "reason": {"type": "string", "description": "Optional justification shown to the approver."}
                }),
                &["action"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("");
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "plugin runtime is not mounted")
        })?;
        if ctx.permission_mode != "danger-full-access" && ctx.permission_mode != "full-access" {
            let outcome = rt
                .approvals
                .request(
                    &ctx.session_id,
                    "plugin_manager",
                    None,
                    args.get("reason").and_then(Value::as_str),
                    &ctx.approval_policy,
                )
                .await;
            if outcome != crate::ApprovalOutcome::AllowedOnce {
                return Err(HarnessError::new(
                    "PLUGIN_MANAGER_DENIED",
                    format!(
                        "plugin_manager requires danger-full-access or approval for this call ({})",
                        outcome.as_str()
                    ),
                ));
            }
        }
        let profile_dir = dsh_config::ensure_profile(&rt.profile)?;
        let pkg_path = profile_dir.join("package.json");
        let pkg: Value = std::fs::read_to_string(&pkg_path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_else(|| json!({}));
        match action {
            "list_plugins" | "list_bundles" => {
                let deps = pkg.get("dependencies").cloned().unwrap_or_else(|| json!({}));
                let sessions = rt.session_store.list().unwrap_or_default();
                let _ = sessions;
                let result = json!({
                    "application": "applied",
                    "profile": rt.profile,
                    "plugins": deps,
                });
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
            }
            "install_bundle" => {
                let package = args
                    .get("package")
                    .or_else(|| args.get("target"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HarnessError::invalid_args("invalid arguments: package is required for install_bundle"))?;
                let out = dsh_config::plugin_command(&rt.profile, &["add".into(), package.into()])?;
                let result = json!({
                    "application": "restart-required",
                    "nextStep": "Restart the runtime to activate the installed bundle.",
                    "detail": out,
                });
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
            }
            "remove_bundle" => {
                let target = args
                    .get("target")
                    .or_else(|| args.get("package"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| HarnessError::invalid_args("invalid arguments: target is required for remove_bundle"))?;
                let out = dsh_config::plugin_command(&rt.profile, &["remove".into(), target.into()])?;
                let result = json!({
                    "application": "restart-required",
                    "nextStep": "Restart the runtime to unload the removed bundle.",
                    "detail": out,
                });
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
            }
            "set_plugin" | "set_bundle" => {
                let target = args.get("target").and_then(Value::as_str).unwrap_or("");
                let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let result = json!({
                    "application": "restart-required",
                    "nextStep": "Edit the profile patch row to persist this change, then restart.",
                    "profile": rt.profile,
                    "target": target,
                    "enabled": enabled,
                });
                Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
            }
            other => Err(HarnessError::invalid_args(format!(
                "invalid arguments: unsupported action \"{other}\""
            ))),
        }
    }
}

pub struct CordisInspectTool;

#[async_trait]
impl Tool for CordisInspectTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "cordis_inspect".into(),
            description: "Inspect runtime APIs before writing or configuring plugins. Omit query to discover providers, methods, and input schemas; then query an exact entry from that directory. Read-only: cannot invoke business Service methods or modify the runtime.".into(),
            parameters: object_schema(
                json!({
                    "query": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "platform": {"type": "string", "enum": ["host", "client"]},
                            "provider": {"type": "string"},
                            "method": {"type": "string"},
                            "input": {}
                        },
                        "required": ["platform", "provider", "method"]
                    }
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
        let rt = ctx.runtime::<ToolRuntime>().ok_or_else(|| {
            HarnessError::new("TOOL_CONTEXT_UNAVAILABLE", "runtime services are not mounted")
        })?;
        if let Some(query) = args.get("query") {
            let platform = query.get("platform").and_then(Value::as_str).unwrap_or("");
            let provider = query.get("provider").and_then(Value::as_str).unwrap_or("");
            let method = query.get("method").and_then(Value::as_str).unwrap_or("");
            if platform.is_empty() || provider.is_empty() || method.is_empty() {
                return Err(HarnessError::invalid_args(
                    "invalid arguments: query requires platform, provider, and method",
                ));
            }
            let known_methods: &[&str] = match (platform, provider) {
                ("host", "runtime") => &["profile", "skills.list", "mcp.servers", "tools.names"],
                ("host", "session") => &["id", "cwd", "goal", "todos"],
                _ => &[],
            };
            if !known_methods.contains(&method) {
                return Err(HarnessError::new(
                    "CORDIS_UNKNOWN_METHOD",
                    format!("unknown provider/method: {platform}/{provider}/{method}"),
                ));
            }
            let value = match (provider, method) {
                ("runtime", "profile") => json!(rt.profile),
                ("runtime", "skills.list") => json!(rt.skills.list()),
                ("runtime", "mcp.servers") => json!(rt.mcp.server_summaries()),
                ("session", "id") => json!(ctx.session_id),
                ("session", "cwd") => json!(ctx.cwd_path().to_string_lossy().to_string()),
                _ => Value::Null,
            };
            let result = json!({
                "platform": platform,
                "provider": provider,
                "method": method,
                "result": value,
            });
            return Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result));
        }
        let result = json!({
            "providers": [
                {"platform": "host", "provider": "runtime", "methods": [
                    {"name": "profile", "description": "Current profile name"},
                    {"name": "skills.list", "description": "Discovered skills"},
                    {"name": "mcp.servers", "description": "Connected MCP servers"},
                    {"name": "tools.names", "description": "Registered tool names"}
                ]},
                {"platform": "host", "provider": "session", "methods": [
                    {"name": "id", "description": "Current session id"},
                    {"name": "cwd", "description": "Current working directory"},
                    {"name": "goal", "description": "Current durable goal"},
                    {"name": "todos", "description": "Current todo list"}
                ]}
            ]
        });
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
    }
}

pub struct LoadWorkspaceDependenciesTool;

#[async_trait]
impl Tool for LoadWorkspaceDependenciesTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "load_workspace_dependencies".into(),
            description: "Get absolute paths to bundled Python and library directories, plus bundled Python distribution versions. Node.js and pnpm paths are included when the payload provides them. Use these libraries for Office files unless the user or workspace instructions select another environment.".into(),
            parameters: object_schema(json!({}), &[]),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        fn which(name: &str) -> Option<String> {
            let path = std::env::var_os("PATH")?;
            for dir in std::env::split_paths(&path) {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate.to_string_lossy().to_string());
                }
            }
            None
        }
        let python = which("python3");
        let node = which("node");
        let pnpm = which("pnpm");
        let soffice = which("soffice").or_else(|| which("libreoffice"));
        let rt = ctx.runtime::<ToolRuntime>();
        let result = json!({
            "python": python,
            "node": node,
            "pnpm": pnpm,
            "soffice": soffice,
            "workspace": ctx.cwd_path().to_string_lossy().to_string(),
            "skills": rt.map(|r| r.skills.list()).unwrap_or_default(),
        });
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
    }
}
