//! Server-rendered Web UI (pure Rust HTML forms; no client-side JavaScript).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Form, State};
use axum::response::{Html, Redirect};
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, WebState, apply_settings_value};

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

const STYLE: &str = r#"
:root{--bg:#0b0f14;--panel:#111821;--panel2:#16212d;--border:#223040;--text:#e6edf3;--muted:#8b9bb0;--accent:#4c8dff;--mono:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace}
*{box-sizing:border-box}html,body{margin:0;height:100%;background:var(--bg);color:var(--text);font-family:system-ui,-apple-system,"Segoe UI",sans-serif}
#app{display:flex;height:100%}.sidebar{width:300px;background:var(--panel);border-right:1px solid var(--border);display:flex;flex-direction:column;padding:14px;gap:10px;overflow-y:auto}
.brand{display:flex;gap:10px;align-items:center;padding-bottom:6px}.logo{width:38px;height:38px;border-radius:10px;background:linear-gradient(135deg,var(--accent),#7b5cff);display:grid;place-items:center;font-weight:800;font-size:12px}
.brand-title{font-weight:700;font-size:15px}.brand-sub{font-size:11px;color:var(--muted)}.section-label{font-size:11px;text-transform:uppercase;letter-spacing:.08em;color:var(--muted);margin-top:6px}
.session-list{display:flex;flex-direction:column;gap:4px}.session-link{display:block;padding:8px 10px;border-radius:8px;color:var(--text);text-decoration:none;border:1px solid transparent}
.session-link:hover{background:var(--panel2)}.session-link.active{background:#1a2a3d;border-color:#2c4a6b}.stitle{font-size:13px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}.smeta{font-size:11px;color:var(--muted);margin-top:2px}
.main{flex:1;display:flex;flex-direction:column;min-width:0}.topbar{height:58px;border-bottom:1px solid var(--border);display:flex;align-items:center;justify-content:space-between;padding:0 18px;background:rgba(17,24,33,.75)}
.session-title{font-size:15px;font-weight:650}.session-meta{font-size:12px;color:var(--muted);margin-top:2px}.badge{font-family:var(--mono);font-size:11px;background:var(--panel2);border:1px solid var(--border);color:#b9c7d9;padding:4px 8px;border-radius:999px}
.messages{flex:1;overflow-y:auto;padding:20px;display:flex;flex-direction:column;gap:12px}.empty{margin:auto;text-align:center;color:var(--muted);max-width:520px}
.msg{max-width:920px;border-radius:12px;padding:10px 14px;line-height:1.5;font-size:14px;white-space:pre-wrap;overflow-wrap:anywhere;border:1px solid var(--border)}
.msg.user{align-self:flex-end;background:#1b3352;border-color:#2a4a70}.msg.assistant{align-self:flex-start;background:var(--panel)}.msg.tool{align-self:flex-start;background:#0f1a17;border-color:#1e3a32;font-family:var(--mono);font-size:12px;color:#a7d8c6;max-height:260px;overflow:auto}
.msg.system{align-self:center;background:transparent;color:var(--muted);font-size:12px;border-style:dashed}.role{font-size:10px;text-transform:uppercase;letter-spacing:.08em;color:var(--muted);margin-bottom:5px}
.composer{border-top:1px solid var(--border);padding:12px 18px 14px;background:var(--panel)}textarea{width:100%;min-height:70px;background:var(--panel2);color:var(--text);border:1px solid var(--border);border-radius:10px;padding:10px 12px;font:inherit}
button{font:inherit;cursor:pointer;border-radius:8px;border:1px solid var(--border);background:var(--panel2);color:var(--text);padding:8px 12px}.primary{background:linear-gradient(135deg,var(--accent),#2f6fe0);border-color:transparent;font-weight:600}
input,select{background:var(--panel2);color:var(--text);border:1px solid var(--border);border-radius:8px;padding:8px 10px;font:inherit}
.row{display:flex;gap:10px;align-items:flex-end;margin-top:8px}.pending{border:1px solid #2e5238;background:#1b2a1f;border-radius:10px;padding:12px;margin-bottom:12px}.pending h3{margin:0 0 8px;font-size:14px}
details{margin-top:10px}summary{cursor:pointer;color:var(--muted);font-size:13px}.settings-grid{display:grid;grid-template-columns:1fr 1fr;gap:10px;margin-top:10px}.settings-grid label{display:flex;flex-direction:column;gap:4px;font-size:12px;color:var(--muted)}
.inline{display:inline}.composer-hint{font-size:11px;color:var(--muted);margin-top:6px}.sidebar form{margin:0}
"#;

pub(crate) async fn render_page(
    state: &Arc<WebState>,
    selected: Option<&str>,
    flash: Option<&str>,
) -> String {
    let cfg = state.config_snapshot();
    let settings = dsh_config::load_settings();
    let summaries = state.runtime.list_sessions().unwrap_or_default();
    let live = state.runtime.live_agents();
    let mut sessions: Vec<(String, Option<String>, Option<String>, bool)> = summaries
        .into_iter()
        .map(|s| {
            let running = live.iter().any(|a| a.session_id == s.id && a.status() == "running");
            (s.id, s.title, s.cwd, running)
        })
        .collect();
    for agent in &live {
        if !sessions.iter().any(|(id, _, _, _)| id == &agent.session_id) {
            sessions.push((
                agent.session_id.clone(),
                None,
                Some(agent.cwd_string()),
                agent.status() == "running",
            ));
        }
    }
    let selected = selected.map(str::to_string).or_else(|| sessions.first().map(|s| s.0.clone()));
    let detail = match &selected {
        Some(id) => state.runtime.session_snapshot(id).await.ok(),
        None => None,
    };
    let pending_questions: Vec<(String, String, Value)> = {
        let guard = state.pending_questions.lock().await;
        guard
            .values()
            .map(|q| (q.id.clone(), q.session_id.clone(), q.questions.clone()))
            .collect()
    };
    let pending_approvals: Vec<(String, String, String, String)> = {
        let guard = state.pending_approvals.lock().await;
        guard
            .values()
            .map(|a| {
                (
                    a.id.clone(),
                    a.session_id.clone(),
                    a.tool_name.clone(),
                    a.reason.clone().unwrap_or_default(),
                )
            })
            .collect()
    };
    let mut html = String::new();
    html.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">");
    if !pending_questions.is_empty() || !pending_approvals.is_empty() {
        html.push_str("<meta http-equiv=\"refresh\" content=\"2\">");
    }
    html.push_str("<title>DeepSeek Harness</title><style>");
    html.push_str(STYLE);
    html.push_str("</style></head><body><div id=\"app\"><aside class=\"sidebar\">");
    html.push_str("<div class=\"brand\"><div class=\"logo\">DSH</div><div><div class=\"brand-title\">DeepSeek Harness</div><div class=\"brand-sub\">Rust runtime</div></div></div>");
    html.push_str("<form method=\"post\" action=\"/ui/new-session\"><input name=\"cwd\" style=\"width:100%;margin-bottom:6px\" value=\"");
    html.push_str(&esc(&cfg.cwd.to_string_lossy()));
    html.push_str("\"><button class=\"primary\" type=\"submit\" style=\"width:100%\">+ New session</button></form>");
    html.push_str("<div class=\"section-label\">Sessions</div><div class=\"session-list\">");
    for (id, title, cwd, running) in &sessions {
        let active = selected.as_deref() == Some(id.as_str());
        html.push_str(&format!(
            "<a class=\"session-link{}\" href=\"/?session={}\"><div class=\"stitle\">{}</div><div class=\"smeta\">{} · {} ev{}</div></a>",
            if active { " active" } else { "" },
            url_encode(id),
            esc(title.as_deref().unwrap_or(id)),
            esc(cwd.as_deref().unwrap_or("").split('/').last().unwrap_or("workspace")),
            detail
                .as_ref()
                .filter(|_| active)
                .and_then(|d| d.get("events").and_then(Value::as_array).map(|a| a.len()))
                .unwrap_or(0),
            if *running { " · running" } else { "" }
        ));
    }
    if sessions.is_empty() {
        html.push_str("<div class=\"smeta\">No sessions yet.</div>");
    }
    html.push_str("</div><div style=\"margin-top:auto\"><details><summary>Settings</summary>");
    let model = settings.model.clone().unwrap_or_default();
    let provider = model.provider.clone().unwrap_or_else(|| cfg.model.provider.clone());
    let model_name = model.model.clone().unwrap_or_else(|| cfg.model.model.clone());
    let prov = settings
        .providers
        .get(&provider)
        .or_else(|| settings.providers.get("deepseek"));
    let base_url = prov.and_then(|p| p.base_url.clone()).unwrap_or_default();
    let key_env = prov
        .and_then(|p| p.api_key_env.clone())
        .unwrap_or_else(|| cfg.model.api_key_env.clone());
    let api_key = prov.and_then(|p| p.api_key.clone()).unwrap_or_default();
    let effort = model.reasoning_effort.clone().unwrap_or_else(|| cfg.model.reasoning_effort.clone());
    let permission = cfg.permission_mode.clone();
    html.push_str("<form method=\"post\" action=\"/ui/settings\"><div class=\"settings-grid\">");
    html.push_str(&format!(
        "<label>Provider<input name=\"provider\" value=\"{}\"></label><label>Model<input name=\"model\" value=\"{}\"></label>",
        esc(&provider),
        esc(&model_name)
    ));
    html.push_str(&format!(
        "<label>Base URL<input name=\"base_url\" value=\"{}\"></label><label>API key env<input name=\"api_key_env\" value=\"{}\"></label>",
        esc(&base_url),
        esc(&key_env)
    ));
    html.push_str(&format!(
        "<label>API key<input type=\"password\" name=\"api_key\" value=\"{}\"></label><label>Reasoning effort<input name=\"effort\" value=\"{}\"></label>",
        esc(&api_key),
        esc(&effort)
    ));
    html.push_str("<label>Permission mode<select name=\"permission\">");
    for mode in ["workspace-write", "read-only", "danger-full-access"] {
        html.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            mode,
            if permission == mode { " selected" } else { "" },
            mode
        ));
    }
    html.push_str("</select></label></div><button class=\"primary\" type=\"submit\" style=\"margin-top:8px\">Save settings</button></form></details></div></aside>");

    html.push_str("<main class=\"main\"><header class=\"topbar\"><div>");
    let title = detail
        .as_ref()
        .and_then(|d| d.get("title").and_then(Value::as_str))
        .unwrap_or("DeepSeek Harness");
    html.push_str(&format!("<div class=\"session-title\">{}</div>", esc(title)));
    let meta = match (&selected, &detail) {
        (Some(id), Some(d)) => format!(
            "{} · {}",
            id,
            d.pointer("/header/cwd").and_then(Value::as_str).unwrap_or("")
        ),
        _ => "Create a session to get started.".to_string(),
    };
    html.push_str(&format!("<div class=\"session-meta\">{}</div>", esc(&meta)));
    html.push_str("</div><div><span class=\"badge\">");
    html.push_str(&esc(&format!("{}/{}", cfg.model.provider, cfg.model.model)));
    html.push_str(" · Rust</span></div></header>");

    if let Some(f) = flash {
        html.push_str(&format!(
            "<div class=\"pending\" style=\"margin:12px 18px 0\">{}</div>",
            esc(f)
        ));
    }

    for (qid, qsession, questions) in &pending_questions {
        html.push_str(&format!(
            "<div class=\"pending\" style=\"margin:12px 18px 0\"><h3>Question for session {}</h3>",
            esc(qsession)
        ));
        let first = questions
            .get("questions")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(Value::Null);
        let qtext = first.get("question").and_then(Value::as_str).unwrap_or("Input requested");
        html.push_str(&format!(
            "<form method=\"post\" action=\"/ui/question\"><input type=\"hidden\" name=\"id\" value=\"{}\"><input type=\"hidden\" name=\"session\" value=\"{}\"><div>{}</div><div class=\"row\"><input name=\"answer\" style=\"flex:1\" placeholder=\"Type your answer...\"><button class=\"primary\" name=\"action\" value=\"answer\" type=\"submit\">Answer</button><button name=\"action\" value=\"cancel\" type=\"submit\">Cancel</button></div></form></div>",
            esc(qid),
            esc(qsession),
            esc(qtext)
        ));
    }
    for (aid, asession, tool, reason) in &pending_approvals {
        html.push_str(&format!(
            "<div class=\"pending\" style=\"margin:12px 18px 0\"><h3>Approval needed: {}</h3><div>Session {} — {}</div><form method=\"post\" action=\"/ui/approval\"><input type=\"hidden\" name=\"id\" value=\"{}\"><input type=\"hidden\" name=\"session\" value=\"{}\"><div class=\"row\"><button class=\"primary\" name=\"outcome\" value=\"allowed-once\" type=\"submit\">Allow once</button><button name=\"outcome\" value=\"rejected\" type=\"submit\">Reject</button></div></form></div>",
            esc(tool),
            esc(asession),
            esc(reason),
            esc(aid),
            esc(asession)
        ));
    }

    html.push_str("<section class=\"messages\">");
    let messages = detail
        .as_ref()
        .and_then(|d| d.get("messages").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        html.push_str("<div class=\"empty\"><h1>DeepSeek Harness</h1><p>All-in-Rust agent harness: sessions, tools, subagents, goals, plans, MCP, SDK, browser/computer use, SSH hosts, connectors and more.</p></div>");
    }
    for m in &messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" {
            continue;
        }
        html.push_str(&format!("<div class=\"msg {}\"><div class=\"role\">{}</div>", esc(role), esc(role)));
        if let Some(blocks) = m.get("content").and_then(Value::as_array) {
            for b in blocks {
                match b.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            html.push_str(&esc(t));
                        }
                    }
                    "reasoning" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            html.push_str(&format!(
                                "<div style=\"color:var(--muted);font-style:italic\">{}</div>",
                                esc(t)
                            ));
                        }
                    }
                    "tool-call" => {
                        html.push_str(&format!(
                            "<pre style=\"white-space:pre-wrap;font-family:var(--mono);font-size:12px\">{}({})</pre>",
                            esc(b.get("name").and_then(Value::as_str).unwrap_or("")),
                            esc(b.get("arguments").and_then(Value::as_str).unwrap_or(""))
                        ));
                    }
                    _ => {}
                }
            }
        }
        html.push_str("</div>");
    }
    html.push_str("</section>");

    if let Some(sid) = &selected {
        html.push_str("<footer class=\"composer\">");
        html.push_str(&format!(
            "<form method=\"post\" action=\"/ui/prompt\"><input type=\"hidden\" name=\"session\" value=\"{}\"><textarea name=\"text\" placeholder=\"Send a task... (use /goal, /plan, /compact, /permission commands)\"></textarea><div class=\"row\"><button class=\"primary\" type=\"submit\">Send</button></div></form>",
            esc(sid)
        ));
        html.push_str(&format!(
            "<form method=\"post\" action=\"/ui/cancel\" class=\"inline\"><input type=\"hidden\" name=\"session\" value=\"{}\"><button type=\"submit\">Stop</button></form>",
            esc(sid)
        ));
        html.push_str("<div class=\"composer-hint\">Server-rendered Rust UI (no client-side JavaScript). API endpoints remain under /api/*.</div></footer>");
    }
    html.push_str("</main></div></body></html>");
    html
}

pub(crate) async fn ui_new_session(
    State(state): State<Arc<WebState>>,
    Form(form): Form<HashMap<String, String>>,
) -> ApiResult<Redirect> {
    let cwd = form
        .get("cwd")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.config_snapshot().cwd.to_string_lossy().to_string());
    let path = std::path::PathBuf::from(&cwd);
    if !path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "workspace directory \"{cwd}\" does not exist"
        )));
    }
    let cfg = state.config_snapshot();
    let agent = state
        .runtime
        .create_agent(dsh_agent::CreateAgentOptions {
            session_id: None,
            cwd: Some(path),
            name: None,
            description: None,
            provider: Some(cfg.model.provider.clone()),
            model: Some(cfg.model.model.clone()),
            reasoning_effort: Some(cfg.model.reasoning_effort.clone()),
            max_tokens: None,
            permission_mode: None,
            approval_policy: None,
            parent: None,
            origin: None,
            delegation_depth: 0,
        })
        .await?;
    Ok(Redirect::to(&format!("/?session={}", url_encode(&agent.session_id))))
}

pub(crate) async fn ui_prompt(
    State(state): State<Arc<WebState>>,
    Form(form): Form<HashMap<String, String>>,
) -> ApiResult<Redirect> {
    let sid = form
        .get("session")
        .cloned()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("session is required"))?;
    let text = form.get("text").cloned().unwrap_or_default();
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return Ok(Redirect::to(&format!("/?session={}", url_encode(&sid))));
    }
    let agent = state.ensure_agent_for(Some(sid.clone()), None).await?;
    if trimmed.starts_with('/') && !trimmed.contains('\n') {
        if let Some(_cmd) = agent.execute_command(&trimmed).await? {
            if agent.has_pending_inbox().await && agent.status() == "idle" {
                let _ = agent.run_until_idle().await;
                let _ = agent.drain_descendants().await;
            }
            return Ok(Redirect::to(&format!("/?session={}", url_encode(&sid))));
        }
    }
    let msg = dsh_core::Message::user_with_zone(trimmed, Some("UTC"));
    agent.enqueue_message(msg, "next-turn").await?;
    let _ = agent.run_until_idle().await;
    let _ = agent.drain_descendants().await;
    Ok(Redirect::to(&format!("/?session={}", url_encode(&sid))))
}

pub(crate) async fn ui_cancel(
    State(state): State<Arc<WebState>>,
    Form(form): Form<HashMap<String, String>>,
) -> Redirect {
    if let Some(sid) = form.get("session") {
        if let Some(agent) = state.runtime.get_agent(sid) {
            agent.cancel_turn("user").await;
        }
        return Redirect::to(&format!("/?session={}", url_encode(sid)));
    }
    Redirect::to("/")
}

pub(crate) async fn ui_settings(
    State(state): State<Arc<WebState>>,
    Form(form): Form<HashMap<String, String>>,
) -> ApiResult<Redirect> {
    let provider = form
        .get("provider")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "deepseek-official".into());
    let model = form
        .get("model")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "deepseek-flash".into());
    let effort = form
        .get("effort")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "high".into());
    let body = json!({
        "model": {"provider": provider, "model": model, "reasoning_effort": effort},
        "providers": {
            provider.clone(): {
                "base_url": form.get("base_url").cloned().unwrap_or_default(),
                "api_key": form.get("api_key").cloned().unwrap_or_default(),
                "api_key_env": form.get("api_key_env").cloned().unwrap_or_default(),
            }
        },
        "permission_mode": form.get("permission").cloned().unwrap_or_else(|| "workspace-write".into()),
    });
    apply_settings_value(&state, &body).await?;
    Ok(Redirect::to("/"))
}

pub(crate) async fn ui_question(
    State(state): State<Arc<WebState>>,
    Form(form): Form<HashMap<String, String>>,
) -> Redirect {
    let id = form.get("id").cloned().unwrap_or_default();
    let session = form.get("session").cloned().unwrap_or_default();
    let action = form.get("action").cloned().unwrap_or_default();
    let pending = state.pending_questions.lock().await.remove(&id);
    if let Some(pending) = pending {
        let result = if action == "cancel" {
            json!({"cancelled": true})
        } else {
            let first_id = pending
                .questions
                .get("questions")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|q| q.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("q1")
                .to_string();
            let answer = form.get("answer").cloned().unwrap_or_default();
            json!({"answers": [{"id": first_id, "selected": [], "custom": answer}]})
        };
        let _ = pending.tx.send(Ok(result));
    }
    Redirect::to(&format!("/?session={}", url_encode(&session)))
}

pub(crate) async fn ui_approval(
    State(state): State<Arc<WebState>>,
    Form(form): Form<HashMap<String, String>>,
) -> Redirect {
    let id = form.get("id").cloned().unwrap_or_default();
    let session = form.get("session").cloned().unwrap_or_default();
    let outcome = form
        .get("outcome")
        .cloned()
        .unwrap_or_else(|| "rejected".into());
    if let Some(pending) = state.pending_approvals.lock().await.remove(&id) {
        let _ = pending.tx.send(Ok(Value::String(outcome)));
    }
    Redirect::to(&format!("/?session={}", url_encode(&session)))
}

// Keep Html referenced for signature compatibility.
#[allow(dead_code)]
fn _html(_: Html<String>) {}
