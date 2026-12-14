//! Harness home, profiles, bundles, settings, credentials, and model route
//! configuration. Compatible with `$DSH_HOME/profiles/<name>/cordis.patch.yml`
//! and ordered `--patch` overlays.

pub mod yaml;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use dsh_core::{HarnessError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub use yaml::{parse_yaml, to_yaml};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shipped profile templates (`dsh oofficial-bundles` equivalent).
pub const OFFICIAL_PROFILES: &[&str] = &["headless", "web", "sdk", "sdk-minimal", "sdk-preset", "acp"];

/// Resolve `$DSH_HOME` (`~/.dsh` by default; explicit `DSH_HOME` wins).
pub fn dsh_home() -> PathBuf {
    if let Ok(raw) = std::env::var("DSH_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    home_dir().join(".dsh")
}

pub fn home_dir() -> PathBuf {
    std::env::var("HOME").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("/tmp"))
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        home_dir()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        PathBuf::from(path)
    }
}

pub fn sessions_root() -> PathBuf {
    dsh_home().join("sessions")
}

pub fn profiles_root() -> PathBuf {
    dsh_home().join("profiles")
}

pub fn profile_dir(name: &str) -> PathBuf {
    profiles_root().join(name)
}

/// Resolved model route configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default = "default_api_key_env")]
    pub api_key_env: String,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,
    #[serde(default = "default_reasoning_effort")]
    pub reasoning_effort: String,
    #[serde(default = "default_true")]
    pub thinking: bool,
    #[serde(default)]
    pub protocol: Option<String>,
}

fn default_api_key_env() -> String {
    "DEEPSEEK_API_KEY".into()
}
fn default_max_tokens() -> u64 {
    256_000
}
fn default_reasoning_effort() -> String {
    "high".into()
}
fn default_true() -> bool {
    true
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            provider: "deepseek-official".into(),
            model: "deepseek-flash".into(),
            base_url: None,
            api_key: None,
            api_key_env: default_api_key_env(),
            max_tokens: default_max_tokens(),
            reasoning_effort: default_reasoning_effort(),
            thinking: true,
            protocol: None,
        }
    }
}

/// Providers backed by OpenCode's inference gateway (`opencode-go` is the
/// subscription plan, `opencode` the free/usage route). Both speak the
/// OpenAI-compatible Chat Completions protocol on opencode.ai.
pub const OPENCODE_BASE_URL: &str = "https://opencode.ai/inference/openai/v1";

pub fn is_opencode_provider(provider: &str) -> bool {
    matches!(provider.trim(), "opencode-go" | "opencode")
}

impl ModelConfig {
    pub fn resolved_base_url(&self) -> String {
        if let Some(url) = &self.base_url {
            if !url.trim().is_empty() {
                return url.trim().trim_end_matches('/').to_string();
            }
        }
        if is_opencode_provider(&self.provider) {
            return OPENCODE_BASE_URL.to_string();
        }
        if let Ok(url) = std::env::var("DEEPSEEK_BASE_URL") {
            if !url.trim().is_empty() {
                return url.trim().trim_end_matches('/').to_string();
            }
        }
        "https://api.deepseek.com/anthropic".to_string()
    }

    /// Fill provider-specific defaults for OpenCode Go / OpenCode routes.
    /// Explicit user configuration always wins.
    pub fn apply_provider_defaults(&mut self) {
        if !is_opencode_provider(&self.provider) {
            return;
        }
        if self
            .base_url
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            self.base_url = Some(OPENCODE_BASE_URL.to_string());
        }
        if self.protocol.is_none() {
            self.protocol = Some("openai".to_string());
        }
        if self.api_key_env == default_api_key_env() {
            self.api_key_env = "OPENCODE_API_KEY".to_string();
        }
    }

    /// Effective API key from explicit config/env/.env/OpenCode credentials.
    pub fn resolve_api_key(&self, cwd: &Path, include_managed: bool) -> Option<String> {
        if let Some(key) = &self.api_key {
            if !key.trim().is_empty() {
                return Some(key.clone());
            }
        }
        if let Ok(v) = std::env::var(&self.api_key_env) {
            // An exported empty value shadows fallbacks, matching upstream.
            if v.trim().is_empty() {
                return None;
            }
            return Some(v);
        }
        if let Some(v) = dotenv_get(&cwd.join(".env"), &self.api_key_env) {
            return Some(v);
        }
        if let Some(v) = dotenv_get(&dsh_home().join(".env"), &self.api_key_env) {
            return Some(v);
        }
        if is_opencode_provider(&self.provider) {
            if let Some(v) = opencode_stored_credential() {
                return Some(v);
            }
        }
        if include_managed {
            if let Some(v) = managed_credential(&self.api_key_env) {
                return Some(v);
            }
        }
        None
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_threshold")]
    pub threshold_ratio: f64,
    #[serde(default = "default_keep_tail")]
    pub keep_tail_messages: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_ratio: default_threshold(),
            keep_tail_messages: default_keep_tail(),
        }
    }
}

fn default_threshold() -> f64 {
    0.85
}
fn default_keep_tail() -> usize {
    6
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentConfig {
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
}
fn default_max_depth() -> u32 {
    1
}
fn default_max_parallel() -> usize {
    4
}
impl Default for SubagentConfig {
    fn default() -> Self {
        Self {
            max_depth: default_max_depth(),
            max_parallel: default_max_parallel(),
        }
    }
}

/// Fully resolved runtime configuration composed from a profile and overlays.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    pub profile: String,
    pub cwd: PathBuf,
    pub model: ModelConfig,
    pub persona_prefix: String,
    pub permission_mode: String,
    pub approval_policy: String,
    pub additional_writable_roots: Vec<PathBuf>,
    pub compaction: CompactionConfig,
    pub subagent: SubagentConfig,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    #[serde(default)]
    pub skill_roots: Vec<PathBuf>,
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub plugins: Vec<PluginConfig>,
    #[serde(default)]
    pub rows: Vec<ConfigRow>,
    #[serde(default)]
    pub include_managed_credentials: bool,
    #[serde(default)]
    pub no_sessions: bool,
}

fn default_persona() -> String {
    "You are a coding agent powered by the {{model}} model.".into()
}

impl RuntimeConfig {
    pub fn for_profile(profile: &str, cwd: &Path) -> Self {
        Self {
            profile: profile.to_string(),
            cwd: cwd.to_path_buf(),
            model: ModelConfig::default(),
            persona_prefix: default_persona(),
            permission_mode: "workspace-write".into(),
            approval_policy: "ask".into(),
            additional_writable_roots: Vec::new(),
            compaction: CompactionConfig::default(),
            subagent: SubagentConfig::default(),
            mcp_servers: BTreeMap::new(),
            skill_roots: default_skill_roots(cwd),
            web: WebConfig::default(),
            plugins: Vec::new(),
            rows: Vec::new(),
            include_managed_credentials: profile != "headless",
            no_sessions: false,
        }
    }

    pub fn validate_api_key(&self) -> Result<String> {
        self.model
            .resolve_api_key(&self.cwd, self.include_managed_credentials)
            .ok_or_else(|| {
                HarnessError::new(
                    "MISSING_CREDENTIAL",
                    format!(
                        "no credential resolved for {} (set {})",
                        self.model.provider, self.model.api_key_env
                    ),
                )
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebConfig {
    #[serde(default)]
    pub search_provider: Option<String>,
    #[serde(default)]
    pub fetch_provider: Option<String>,
    #[serde(default)]
    pub max_fetch_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PluginConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub config: Value,
}

fn default_skill_roots(cwd: &Path) -> Vec<PathBuf> {
    vec![
        cwd.join(".agents").join("skills"),
        cwd.join(".claude").join("skills"),
        dsh_home().join("skills"),
    ]
}

/// One composed Config row printed by `--dump-config`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConfigRow {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
}

/// Built-in rows for a profile before user patches. Provides an inspection
/// surface compatible with `dsh --dump-config` and is the source for applying
/// user config rows by id.
pub fn builtin_rows(profile: &str) -> Vec<ConfigRow> {
    let mut rows = vec![
        row("timer", "@deepseek-ai/cordis-plugin-timer"),
        row("llm", "@deepseek-ai/dsh-llm"),
        row("session", "@deepseek-ai/dsh-session-store"),
        row("session-persistence-jsonl", "@deepseek-ai/dsh-session-persistence-jsonl"),
        row("session-query", "@deepseek-ai/dsh-session-query-rust"),
        row("working-directory", "@deepseek-ai/dsh-working-directory"),
        row("agent", "@deepseek-ai/dsh-agent"),
        row("agent-loop", "@deepseek-ai/dsh-agent-loop"),
        row("tools", "@deepseek-ai/dsh-tools"),
        row("skill-filesystem", "@deepseek-ai/dsh-skill-filesystem"),
        row("fs-local", "@deepseek-ai/dsh-fs-local"),
        row("shell-local", "@deepseek-ai/dsh-shell-local"),
        row("jobs-local", "@deepseek-ai/dsh-jobs-local"),
        row("subagent", "@deepseek-ai/dsh-subagent"),
        row("mcp-manager", "@deepseek-ai/dsh-mcp-manager"),
        row("web", "@deepseek-ai/dsh-web"),
        // Base tool roster (mirrors dsh-base defaults).
        row("tool-bash", "@deepseek-ai/dsh-tool-bash"),
        row("tool-fs", "@deepseek-ai/dsh-tool-fs"),
        row("tool-fs-search", "@deepseek-ai/dsh-tool-fs-search"),
        row("tool-web", "@deepseek-ai/dsh-tool-web"),
        row("tool-todo", "@deepseek-ai/dsh-tool-todo"),
        row("tool-jobs", "@deepseek-ai/dsh-tool-jobs"),
        row("tool-skill", "@deepseek-ai/dsh-tool-skill"),
        row("tool-subagent", "@deepseek-ai/dsh-tool-subagent"),
        row("tool-subagent-control", "@deepseek-ai/dsh-tool-subagent-control"),
        row("tool-goal", "@deepseek-ai/dsh-tool-goal"),
        row("tool-ask-user", "@deepseek-ai/dsh-tool-ask-user"),
        row("tool-session-list", "@deepseek-ai/dsh-tool-session-list"),
        row("tool-plan-mode", "@deepseek-ai/dsh-plan-mode"),
        row("goal", "@deepseek-ai/dsh-goal"),
        row("permission-presets", "@deepseek-ai/dsh-permission-presets"),
        row("sandbox-policy", "@deepseek-ai/dsh-sandbox-policy"),
        row("user-approval", "@deepseek-ai/dsh-user-approval"),
        row("user-questions", "@deepseek-ai/dsh-user-questions"),
        row("agent-default-model", "@deepseek-ai/dsh-agent-default-model"),
        row("system-prompt", "@deepseek-ai/dsh-system-prompt"),
        row("compaction-basic", "@deepseek-ai/dsh-compaction-basic"),
        row("credentials-local", "@deepseek-ai/dsh-credentials-local"),
    ];
    if profile == "web" {
        rows.push(row("web-server", "@deepseek-ai/dsh-web-server-rust"));
        rows.push(row("web-ui", "@deepseek-ai/dsh-client-ui-web-rust"));
        rows.push(row("api-gateway", "@deepseek-ai/dsh-api-gateway"));
        rows.push(row("workspace", "@deepseek-ai/dsh-workspace"));
    } else if profile == "headless" {
        rows.push(row("headless-startup", "@deepseek-ai/dsh-headless/startup"));
        rows.push(row("headless-runner", "@deepseek-ai/dsh-headless"));
    } else if profile == "sdk" || profile == "sdk-minimal" || profile == "sdk-preset" {
        rows.push(row("sdk-jsonrpc-server", "@deepseek-ai/dsh-sdk-jsonrpc-server"));
    } else if profile == "acp" {
        rows.push(row("acp-server", "@deepseek-ai/dsh-acp-server"));
    } else if profile == "tui" || profile == "chat" {
        rows.push(row("tui-runner", "@deepseek-ai/dsh-tui"));
    }
    for r in &mut rows {
        r.layer = Some(if profile == "headless" {
            "bundle:base+headless".into()
        } else {
            format!("bundle:base+{}", profile)
        });
    }
    rows
}

fn row(id: &str, name: &str) -> ConfigRow {
    ConfigRow {
        id: id.into(),
        name: name.into(),
        disabled: false,
        config: Value::Null,
        layer: None,
    }
}

/// Apply one patch file (top-level YAML list of patch entries) to a row list.
pub fn apply_patch(rows: &mut Vec<ConfigRow>, patch: &Value, layer: &str) -> Result<()> {
    let entries = match patch {
        Value::Null => return Ok(()),
        Value::Array(a) => a,
        _ => {
            return Err(HarnessError::new(
                "INVALID_CONFIG",
                format!("patch layer {layer} must be a top-level YAML list"),
            ));
        }
    };
    for entry in entries {
        let obj = entry.as_object().ok_or_else(|| {
            HarnessError::new("INVALID_CONFIG", format!("patch layer {layer} entry must be a map"))
        })?;
        if let Some(insert) = obj.get("insert") {
            let list = insert.as_array().ok_or_else(|| {
                HarnessError::new("INVALID_CONFIG", format!("layer {layer}: insert must be a list"))
            })?;
            for item in list {
                let id = item.get("id").and_then(Value::as_str).ok_or_else(|| {
                    HarnessError::new("INVALID_CONFIG", format!("layer {layer}: inserted row needs id"))
                })?;
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("@deepseek-ai/dsh-plugin")
                    .to_string();
                let disabled = item.get("disabled").and_then(Value::as_bool).unwrap_or(false);
                let config = item.get("config").cloned().unwrap_or(Value::Null);
                let new_row = ConfigRow {
                    id: id.to_string(),
                    name,
                    disabled,
                    config,
                    layer: Some(layer.to_string()),
                };
                if let Some(existing) = rows.iter_mut().find(|r| r.id == id) {
                    *existing = new_row;
                } else {
                    rows.push(new_row);
                }
            }
        } else {
            let id = obj.get("id").and_then(Value::as_str).ok_or_else(|| {
                HarnessError::new(
                    "INVALID_CONFIG",
                    format!("layer {layer}: patch entry needs id or insert"),
                )
            })?;
            let existing = rows.iter_mut().find(|r| r.id == id).ok_or_else(|| {
                HarnessError::new(
                    "INVALID_CONFIG",
                    format!("layer {layer}: patch targets unknown row \"{id}\""),
                )
            })?;
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                existing.name = name.to_string();
            }
            if let Some(disabled) = obj.get("disabled") {
                existing.disabled = eval_bool_js(disabled, layer);
            }
            if let Some(config) = obj.get("config") {
                existing.config = eval_value_js(config);
            }
            existing.layer = Some(layer.to_string());
        }
    }
    Ok(())
}

fn eval_bool_js(v: &Value, profile: &str) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Object(m) => {
            if let Some(expr) = m.get("$js").and_then(Value::as_str) {
                eval_js_bool(expr, profile)
            } else {
                true
            }
        }
        _ => false,
    }
}

fn eval_js_bool(expr: &str, profile: &str) -> bool {
    let e = expr.trim();
    if let Some(inner) = e.strip_prefix('!') {
        return !eval_js_bool(inner, profile);
    }
    if e.contains("ctx.get('profileContext')")
        || e.contains("ctx.get(\"profileContext\")")
    {
        let is_desktop = profile == "desktop";
        if e.contains("?.name === 'desktop'") || e.contains("?.name === \"desktop\"") {
            return is_desktop;
        }
        if e.contains("?.name !== 'desktop'") || e.contains("?.name !== \"desktop\"") {
            return !is_desktop;
        }
        return true;
    }
    if e.contains("process.env") {
        return eval_js_env(expr).map(|s| !s.is_empty()).unwrap_or(false);
    }
    matches!(e, "true" | "1")
}

fn eval_js_env(expr: &str) -> Option<String> {
    // process.env.NAME ?? 'default'  |  process.env.NAME
    let rest = expr.split("process.env.").nth(1)?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }
    if let Some(default_idx) = expr.find("??") {
        let after = expr[default_idx + 2..].trim();
        let val = std::env::var(&name).ok();
        return match val {
            Some(v) => Some(v),
            None => Some(js_unquote(default_js(after))),
        };
    }
    std::env::var(name).ok()
}

fn default_js(after: &str) -> &str {
    let end = after.find("||").or_else(|| after.find(';')).unwrap_or(after.len());
    after[..end].trim()
}

fn js_unquote(s: &str) -> String {
    let t = s.trim();
    if (t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')) {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

/// Resolve simple `!!js` expressions into concrete JSON values.
pub fn eval_value_js(v: &Value) -> Value {
    match v {
        Value::Object(m) if m.len() == 1 && m.contains_key("$js") => {
            let expr = m.get("$js").and_then(Value::as_str).unwrap_or("");
            let e = expr.trim();
            if let Some(inner) = e
                .strip_prefix("dshHomePath(")
                .and_then(|s| s.strip_suffix(')'))
            {
                let seg = js_unquote(inner);
                return Value::String(dsh_home().join(seg).to_string_lossy().to_string());
            }
            if e.starts_with("process.env") {
                return eval_js_env(e).map(Value::String).unwrap_or(Value::Null);
            }
            if e == "process.cwd()" {
                return Value::String(
                    std::env::current_dir()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string(),
                );
            }
            if e.contains("ctx.get('profileContext')") {
                return Value::Bool(eval_js_bool(e, "web"));
            }
            if e == "true" {
                return Value::Bool(true);
            }
            if e == "false" {
                return Value::Bool(false);
            }
            js_unquote(e).into()
        }
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, val) in m {
                out.insert(k.clone(), eval_value_js(val));
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(eval_value_js).collect()),
        other => other.clone(),
    }
}

/// Load `.env` values without modifying the process environment.
pub fn parse_dotenv(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim().to_string();
            let mut val = v.trim().to_string();
            if (val.starts_with('"') && val.ends_with('"')) || (val.starts_with('\'') && val.ends_with('\'')) {
                val = val[1..val.len() - 1].to_string();
            }
            map.insert(key, val);
        }
    }
    map
}

pub fn dotenv_get(path: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let map = parse_dotenv(&text);
    map.get(key).cloned()
}

fn opencode_db_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let xdg = xdg.trim();
        if !xdg.is_empty() {
            out.push(expand_tilde(xdg).join("opencode").join("opencode.db"));
        }
    }
    let home = home_dir();
    out.push(home.join(".local/share/opencode/opencode.db"));
    out.push(home.join(".local/share/oc-go/opencode/opencode.db"));
    out.sort();
    out.dedup();
    out
}

fn opencode_auth_json_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for db in opencode_db_candidates() {
        if let Some(dir) = db.parent() {
            out.push(dir.join("auth.json"));
        }
    }
    out.sort();
    out.dedup();
    out
}

fn parse_opencode_credential_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        for key in ["key", "access", "access_token", "token"] {
            if let Some(s) = value.get(key).and_then(Value::as_str) {
                if !s.trim().is_empty() {
                    return Some(s.trim().to_string());
                }
            }
        }
        if let Some(inner) = value.get("credential") {
            return match inner {
                Value::String(s) => parse_opencode_credential_value(s),
                other => parse_opencode_credential_value(&other.to_string()),
            };
        }
        return None;
    }
    Some(trimmed.to_string())
}

/// Read the active `opencode-go` (or `opencode`) credential from an OpenCode
/// SQLite state database. Opened strictly read-only so a running OpenCode
/// instance keeps ownership of its store.
pub fn opencode_credential_from_db(path: &Path) -> Option<String> {
    if !path.is_file() {
        return None;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = rusqlite::Connection::open_with_flags(path, flags).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(250));
    for integration in ["opencode-go", "opencode"] {
        let value: Option<String> = conn
            .query_row(
                "SELECT value FROM credential WHERE integration_id = ?1 AND active = 1 ORDER BY time_updated DESC LIMIT 1",
                [integration],
                |row| row.get(0),
            )
            .ok();
        if let Some(raw) = value {
            if let Some(key) = parse_opencode_credential_value(&raw) {
                return Some(key);
            }
        }
    }
    None
}

/// Legacy OpenCode `auth.json` reader (`{"opencode-go":{"type":"api","key":"..."}}`).
pub fn opencode_credential_from_auth_json(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(&text).ok()?;
    for integration in ["opencode-go", "opencode"] {
        if let Some(entry) = data.get(integration) {
            if let Some(s) = entry.as_str() {
                if !s.trim().is_empty() {
                    return Some(s.trim().to_string());
                }
            }
            for key in ["key", "access", "access_token", "token"] {
                if let Some(s) = entry.get(key).and_then(Value::as_str) {
                    if !s.trim().is_empty() {
                        return Some(s.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

/// Active OpenCode Go credential from OpenCode's local store. Set
/// `DSH_OPENCODE_DB` to point at a specific `opencode.db` (or `OPENCODE_API_KEY`
/// remains the explicit env override). No secret is copied or logged.
pub fn opencode_stored_credential() -> Option<String> {
    if let Ok(explicit) = std::env::var("DSH_OPENCODE_DB") {
        let raw = explicit.trim();
        if !raw.is_empty() {
            let path = expand_tilde(raw);
            if let Some(key) = opencode_credential_from_db(&path) {
                return Some(key);
            }
            if let Some(parent) = path.parent() {
                return opencode_credential_from_auth_json(&parent.join("auth.json"));
            }
            return None;
        }
    }
    for path in opencode_db_candidates() {
        if let Some(key) = opencode_credential_from_db(&path) {
            return Some(key);
        }
    }
    for path in opencode_auth_json_candidates() {
        if let Some(key) = opencode_credential_from_auth_json(&path) {
            return Some(key);
        }
    }
    None
}

/// Read a managed credential from `$DSH_HOME/.credentials.yaml` (supports a
/// top-level map and `apiKeys: { ENV_NAME: key }`).
pub fn managed_credential(env_name: &str) -> Option<String> {
    let path = dsh_home().join(".credentials.yaml");
    let text = std::fs::read_to_string(path).ok()?;
    let parsed = parse_yaml(&text).ok()?;
    if let Some(v) = parsed.get("apiKeys").and_then(|m| m.get(env_name)).and_then(Value::as_str) {
        return Some(v.to_string());
    }
    if let Some(v) = parsed.get(env_name).and_then(Value::as_str) {
        return Some(v.to_string());
    }
    None
}

/// Ensure `$DSH_HOME/profiles/<name>` exists, initialized from shipped defaults.
pub fn ensure_profile(profile: &str) -> Result<PathBuf> {
    let dir = profile_dir(profile);
    let pkg = dir.join("package.json");
    if !pkg.exists() {
        std::fs::create_dir_all(&dir)?;
        let bundles: Vec<String> = match profile {
            "headless" => vec!["@deepseek-ai/dsh-headless".into()],
            "web" => vec!["@deepseek-ai/dsh-web-app".into()],
            "sdk" | "sdk-minimal" | "sdk-preset" => vec!["@deepseek-ai/dsh-sdk-app".into()],
            "acp" => vec!["@deepseek-ai/dsh-acp-app".into()],
            _ => vec!["@deepseek-ai/dsh-base".into()],
        };
        let manifest = json!({
            "name": format!("dsh-profile-{profile}"),
            "private": true,
            "dsh": {"profile": {"bundles": bundles}},
            "dependencies": {}
        });
        std::fs::write(&pkg, serde_json::to_string_pretty(&manifest)? + "\n")?;
        let patch = dir.join("cordis.patch.yml");
        if !patch.exists() {
            std::fs::write(&patch, "[]\n")?;
        }
    }
    Ok(dir)
}

/// Compose profile rows: built-in bundle rows + the profile's user
/// `cordis.patch.yml` + ordered `--patch` overlays. `default_only` skips the
/// user layer and overlays.
pub fn compose_profile(profile: &str, patch_paths: &[String], default_only: bool) -> Result<Vec<ConfigRow>> {
    let mut rows = builtin_rows(profile);
    if default_only {
        return Ok(rows);
    }
    // Shipped template yaml patches (when running from a repository checkout)
    // apply first so user rows can override them.
    if let Ok(root) = std::env::var("DSH_REPO_ROOT") {
        let root = PathBuf::from(root);
        for bundle in ["base", profile] {
            let p = root
                .join("packages")
                .join("bundle")
                .join(bundle)
                .join("cordis.patch.yml");
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(parsed) = parse_yaml(&text) {
                    let _ = apply_patch(&mut rows, &parsed, &format!("bundle:{bundle}"));
                }
            }
        }
    }
    let user_patch = profile_dir(profile).join("cordis.patch.yml");
    if let Ok(text) = std::fs::read_to_string(&user_patch) {
        let parsed = parse_yaml(&text)
            .map_err(|e| HarnessError::new("INVALID_CONFIG", format!("{}: {e}", user_patch.display())))?;
        apply_patch(&mut rows, &parsed, "profile")?;
    }
    for p in patch_paths {
        let path = PathBuf::from(p);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| HarnessError::new("INVALID_CONFIG", format!("cannot read patch {}: {e}", path.display())))?;
        let parsed = parse_yaml(&text)
            .map_err(|e| HarnessError::new("INVALID_CONFIG", format!("{}: {e}", path.display())))?;
        apply_patch(&mut rows, &parsed, &format!("overlay:{}", path.display()))?;
    }
    Ok(rows)
}

/// Build a `RuntimeConfig` from the composed profile rows, settings file, and
/// CLI overrides. Unknown plugin configs are collectible through `plugins`.
pub fn resolve_runtime_config(
    profile: &str,
    cwd: &Path,
    patch_paths: &[String],
    default_only: bool,
) -> Result<RuntimeConfig> {
    let rows = compose_profile(profile, patch_paths, default_only)?;
    let mut cfg = RuntimeConfig::for_profile(profile, cwd);
    cfg.rows = rows.clone();
    for row in &rows {
        if row.disabled {
            continue;
        }
        let cfg_eval = eval_value_js(&row.config);
        match row.id.as_str() {
            "system-prompt" => {
                if let Some(p) = cfg_eval.get("personaPrefix").and_then(Value::as_str) {
                    cfg.persona_prefix = p.to_string();
                }
            }
            "agent-default-model" => {
                if let Some(p) = cfg_eval.get("provider").and_then(Value::as_str) {
                    cfg.model.provider = p.to_string();
                }
                if let Some(m) = cfg_eval.get("model").and_then(Value::as_str) {
                    cfg.model.model = m.to_string();
                }
                if let Some(e) = cfg_eval.get("reasoningEffort").and_then(Value::as_str) {
                    cfg.model.reasoning_effort = e.to_string();
                }
                if let Some(t) = cfg_eval.get("maxTokens").and_then(Value::as_u64) {
                    cfg.model.max_tokens = t;
                }
            }
            "llm-deepseek" | "llm-deepseek-api-key" => {
                if let Some(b) = cfg_eval.get("baseURL").and_then(Value::as_str) {
                    cfg.model.base_url = Some(b.to_string());
                }
                if let Some(e) = cfg_eval.get("apiKeyEnv").and_then(Value::as_str) {
                    cfg.model.api_key_env = e.to_string();
                }
                if let Some(t) = cfg_eval.get("thinking").and_then(Value::as_str) {
                    cfg.model.thinking = t != "disabled";
                }
                if let Some(e) = cfg_eval.get("reasoningEffort").and_then(Value::as_str) {
                    cfg.model.reasoning_effort = e.to_string();
                }
                if let Some(t) = cfg_eval.get("maxTokens").and_then(Value::as_u64) {
                    cfg.model.max_tokens = t;
                }
                if let Some(proto) = cfg_eval.get("protocol").and_then(Value::as_str) {
                    cfg.model.protocol = Some(proto.to_string());
                }
            }
            "sandbox-policy" => {
                if let Some(m) = cfg_eval.get("mode").and_then(Value::as_str) {
                    cfg.permission_mode = m.to_string();
                }
                if let Some(arr) = cfg_eval.get("additionalWritableRoots").and_then(Value::as_array) {
                    for v in arr {
                        if let Some(s) = v.as_str() {
                            cfg.additional_writable_roots.push(PathBuf::from(s));
                        }
                    }
                }
            }
            "user-approval" => {
                if let Some(p) = cfg_eval.get("policy").and_then(Value::as_str) {
                    cfg.approval_policy = p.to_string();
                }
            }
            "compaction-basic" => {
                if let Some(e) = cfg_eval.get("enabled").and_then(Value::as_bool) {
                    cfg.compaction.enabled = e;
                } else if !cfg_eval.is_null() {
                    cfg.compaction.enabled = true;
                }
                if let Some(r) = cfg_eval.get("thresholdRatio").and_then(Value::as_f64) {
                    cfg.compaction.threshold_ratio = r;
                }
                if let Some(k) = cfg_eval
                    .get("keepTailMessages")
                    .or_else(|| cfg_eval.get("keep_tail_messages"))
                    .and_then(Value::as_u64)
                {
                    cfg.compaction.keep_tail_messages = k as usize;
                }
            }
            "tool-subagent" => {
                if let Some(d) = cfg_eval.get("maxDepth").and_then(Value::as_u64) {
                    cfg.subagent.max_depth = d as u32;
                }
            }
            "mcp-manager" => {
                if let Some(servers) = cfg_eval.get("servers").and_then(Value::as_object) {
                    for (name, s) in servers {
                        if let Ok(sc) = serde_json::from_value::<McpServerConfig>(s.clone()) {
                            if sc.enabled.unwrap_or(true) {
                                cfg.mcp_servers.insert(name.clone(), sc);
                            }
                        }
                    }
                }
            }
            "web" => {
                if let Some(p) = cfg_eval.get("searchProvider").and_then(Value::as_str) {
                    cfg.web.search_provider = Some(p.to_string());
                }
                if let Some(p) = cfg_eval.get("fetchProvider").and_then(Value::as_str) {
                    cfg.web.fetch_provider = Some(p.to_string());
                }
            }
            "skill-filesystem" => {
                if let Some(roots) = cfg_eval.get("roots").and_then(Value::as_array) {
                    for r in roots {
                        if let Some(s) = r.as_str() {
                            cfg.skill_roots.push(PathBuf::from(s));
                        }
                    }
                }
                if cfg_eval.get("includeDefaultRoots").and_then(Value::as_bool) == Some(false) {
                    cfg.skill_roots.retain(|p| !p.starts_with(Path::new(&home_dir())));
                }
            }
            _ => {}
        }
        if !cfg_eval.is_null() && !row.name.starts_with("@deepseek-ai/dsh-tool-") {
            cfg.plugins.push(PluginConfig {
                id: row.id.clone(),
                name: row.name.clone(),
                config: cfg_eval,
            });
        }
    }
    // Settings overrides persisted by Web/SDK interfaces.
    apply_settings(&mut cfg)?;
    cfg.model.apply_provider_defaults();
    // Environment overrides used by headless/SDK deployments.
    if let Ok(mode) = std::env::var("DSH_PERMISSION_MODE") {
        if !mode.trim().is_empty() {
            cfg.permission_mode = mode.trim().to_string();
        }
    }
    if let Ok(model) = std::env::var("DSH_MODEL") {
        if !model.trim().is_empty() {
            cfg.model.model = model.trim().to_string();
        }
    }
    if let Ok(provider) = std::env::var("DSH_PROVIDER") {
        if !provider.trim().is_empty() {
            cfg.model.provider = provider.trim().to_string();
        }
    }
    cfg.model.apply_provider_defaults();
    if let Ok(url) = std::env::var("DEEPSEEK_BASE_URL") {
        if !url.trim().is_empty() && cfg.model.base_url.is_none() {
            cfg.model.base_url = Some(url.trim().to_string());
        }
    }
    Ok(cfg)
}

/// Settings document shape (`$DSH_HOME/settings.json`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Settings {
    #[serde(default)]
    pub model: Option<SettingsModel>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderSettings>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub approval_policy: Option<String>,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    #[serde(default)]
    pub web_search_provider: Option<String>,
    #[serde(default)]
    pub web_fetch_provider: Option<String>,
    #[serde(default)]
    pub lsp_servers: BTreeMap<String, LspServerSettings>,
    #[serde(default)]
    pub ssh_hosts: BTreeMap<String, SshHostSettings>,
    #[serde(default)]
    pub telemetry: Option<TelemetrySettings>,
    #[serde(default)]
    pub im_connectors: BTreeMap<String, ImConnectorSettings>,
    #[serde(default)]
    pub account: Option<AccountSettings>,
    #[serde(default)]
    pub plugin_market_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SettingsModel {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountSettings {
    #[serde(default)]
    pub device_authorization_endpoint: String,
    #[serde(default)]
    pub token_endpoint: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub api_base_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ImConnectorSettings {
    pub kind: String,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TelemetrySettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub service_name: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SshHostSettings {
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub identity_file: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LspServerSettings {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderSettings {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub protocol: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

pub fn settings_path() -> PathBuf {
    dsh_home().join("settings.json")
}

pub fn load_settings() -> Settings {
    let path = settings_path();
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Ok(s) = serde_json::from_str::<Settings>(&text) {
            return s;
        }
        if let Ok(v) = parse_yaml(&text) {
            if let Ok(s) = serde_json::from_value::<Settings>(v) {
                return s;
            }
        }
    }
    Settings::default()
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(settings)? + "\n")?;
    Ok(())
}

fn apply_settings(cfg: &mut RuntimeConfig) -> Result<()> {
    let settings = load_settings();
    if let Some(m) = &settings.model {
        if let Some(p) = &m.provider {
            cfg.model.provider = p.clone();
        }
        if let Some(mo) = &m.model {
            cfg.model.model = mo.clone();
        }
        if let Some(e) = &m.reasoning_effort {
            cfg.model.reasoning_effort = e.clone();
        }
        if let Some(t) = m.max_tokens {
            cfg.model.max_tokens = t;
        }
    }
    if let Some(p) = settings
        .providers
        .get(&cfg.model.provider)
        .or_else(|| settings.providers.get("deepseek"))
    {
        if let Some(u) = &p.base_url {
            cfg.model.base_url = Some(u.clone());
        }
        if let Some(k) = &p.api_key {
            cfg.model.api_key = Some(k.clone());
        }
        if let Some(e) = &p.api_key_env {
            cfg.model.api_key_env = e.clone();
        }
        if let Some(proto) = &p.protocol {
            cfg.model.protocol = Some(proto.clone());
        }
    }
    if let Some(m) = &settings.permission_mode {
        cfg.permission_mode = m.clone();
    }
    if let Some(a) = &settings.approval_policy {
        cfg.approval_policy = a.clone();
    }
    for (name, server) in &settings.mcp_servers {
        if server.enabled.unwrap_or(true) {
            cfg.mcp_servers.insert(name.clone(), server.clone());
        }
    }
    if let Some(p) = &settings.web_search_provider {
        cfg.web.search_provider = Some(p.clone());
    }
    if let Some(p) = &settings.web_fetch_provider {
        cfg.web.fetch_provider = Some(p.clone());
    }
    Ok(())
}

/// Print a `dump-config` document for a composed profile.
pub fn dump_config(profile: &str, patch_paths: &[String], default_only: bool) -> Result<String> {
    let rows = compose_profile(profile, patch_paths, default_only)?;
    let value = serde_json::to_value(&rows)?;
    let mut out = format!("# composed dsh profile: {profile}\n");
    out.push_str(&to_yaml(&value));
    Ok(out)
}

/// JSON schema describing profile entries and patches (`--dump-config-schema`).
pub fn dump_config_schema() -> String {
    serde_json::to_string_pretty(&json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "dsh://config-schema",
        "title": "DeepSeek Harness profile configuration",
        "type": "array",
        "items": {
            "oneOf": [
                {
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "string"},
                        "name": {"type": "string"},
                        "disabled": {"type": "boolean"},
                        "config": {"type": "object"},
                        "inject": {"type": "array", "items": {"type": "string"}}
                    },
                    "additionalProperties": true
                },
                {
                    "type": "object",
                    "required": ["insert"],
                    "properties": {
                        "insert": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "required": ["id"],
                                "properties": {
                                    "id": {"type": "string"},
                                    "name": {"type": "string"},
                                    "disabled": {"type": "boolean"},
                                    "config": {"type": "object"}
                                },
                                "additionalProperties": true
                            }
                        }
                    },
                    "additionalProperties": false
                }
            ]
        }
    }))
    .unwrap_or_else(|_| "{}".into())
}

/// Manage profile plugin dependencies without a Node package manager. Records
/// declarative plugins in the profile manifest and keeps an inventory list.
pub fn plugin_command(profile: &str, args: &[String]) -> Result<String> {
    let dir = ensure_profile(profile)?;
    let pkg_path = dir.join("package.json");
    let mut manifest: Value = std::fs::read_to_string(&pkg_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({"name": format!("dsh-profile-{profile}"), "private": true, "dependencies": {}}));
    let action = args.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" | "ls" => {
            let deps = manifest
                .get("dependencies")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut out = format!("profile {profile} plugins:\n");
            for (name, ver) in deps {
                out.push_str(&format!("  {name} {}\n", ver.as_str().unwrap_or("")));
            }
            if out.ends_with(":\n") {
                out.push_str("  (none)\n");
            }
            Ok(out)
        }
        "add" | "install" | "i" => {
            let specs: Vec<&String> = args[1..].iter().filter(|a| !a.starts_with('-')).collect();
            if specs.is_empty() {
                return Err(HarnessError::new("INVALID_ARGS", "dsh plugin add requires a package name"));
            }
            let deps = manifest
                .as_object_mut()
                .unwrap()
                .entry("dependencies")
                .or_insert_with(|| json!({}));
            let deps_obj = deps.as_object_mut().unwrap();
            for spec in &specs {
                let (name, ver) = split_pkg_spec(spec);
                deps_obj.insert(name.clone(), Value::String(ver));
            }
            std::fs::write(&pkg_path, serde_json::to_string_pretty(&manifest)? + "\n")?;
            Ok(format!("installed into profile {profile}: {}", specs.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")))
        }
        "remove" | "rm" | "uninstall" => {
            let specs: Vec<&String> = args[1..].iter().filter(|a| !a.starts_with('-')).collect();
            if specs.is_empty() {
                return Err(HarnessError::new("INVALID_ARGS", "dsh plugin remove requires a package name"));
            }
            if let Some(deps) = manifest.get_mut("dependencies").and_then(Value::as_object_mut) {
                for spec in &specs {
                    let (name, _) = split_pkg_spec(spec);
                    deps.remove(&name);
                }
            }
            std::fs::write(&pkg_path, serde_json::to_string_pretty(&manifest)? + "\n")?;
            Ok(format!("removed from profile {profile}: {}", specs.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")))
        }
        other => Err(HarnessError::new(
            "INVALID_ARGS",
            format!("unsupported dsh plugin command: {other}"),
        )),
    }
}

fn split_pkg_spec(spec: &str) -> (String, String) {
    // Handle scoped names: @scope/name@version
    if let Some(rest) = spec.strip_prefix('@') {
        if let Some(at) = rest.find('@') {
            let idx = at + 1;
            return (spec[..idx].to_string(), spec[idx + 1..].to_string());
        }
        return (spec.to_string(), "latest".to_string());
    }
    if let Some((n, v)) = spec.split_once('@') {
        return (n.to_string(), v.to_string());
    }
    (spec.to_string(), "latest".to_string())
}

/// List known session directories for diagnostics and profile tests.
pub fn profile_exists(profile: &str) -> bool {
    profile_dir(profile).join("package.json").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_parsing() {
        let map = parse_dotenv("# c\nexport A=1\nB='two'\nC=\"three\"\n");
        assert_eq!(map.get("A").unwrap(), "1");
        assert_eq!(map.get("B").unwrap(), "two");
        assert_eq!(map.get("C").unwrap(), "three");
    }

    #[test]
    fn js_eval_home_path() {
        let v = json!({"$js": "dshHomePath('sessions')"});
        let out = eval_value_js(&v);
        assert!(out.as_str().unwrap().ends_with("/sessions"));
    }

    #[test]
    fn split_scoped_spec() {
        assert_eq!(split_pkg_spec("@scope/pkg@1.2.3"), ("@scope/pkg".into(), "1.2.3".into()));
        assert_eq!(split_pkg_spec("foo"), ("foo".into(), "latest".into()));
    }

    #[test]
    fn opencode_credential_reads_active_sqlite_credential() {
        let dir = std::env::temp_dir().join(format!("dsh-opencode-db-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("opencode.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE credential (
                id text PRIMARY KEY,
                integration_id text,
                label text NOT NULL,
                value text NOT NULL,
                active integer,
                time_updated integer NOT NULL
            );
            INSERT INTO credential VALUES ('old','opencode-go','API key','{\"type\":\"key\",\"key\":\"expired-key\"}',0,1);
            INSERT INTO credential VALUES ('new','opencode-go','OpenCode Go','{\"type\":\"key\",\"key\":\"active-key\"}',1,2);",
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            opencode_credential_from_db(&db).as_deref(),
            Some("active-key")
        );
        let auth = dir.join("auth.json");
        std::fs::write(&auth, r#"{"opencode-go":{"type":"api","key":"legacy-key"}}"#).unwrap();
        assert_eq!(
            opencode_credential_from_auth_json(&auth).as_deref(),
            Some("legacy-key")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_provider_defaults_are_applied() {
        let mut cfg = ModelConfig::default();
        cfg.provider = "opencode-go".into();
        cfg.model = "qwen3.8-max".into();
        cfg.apply_provider_defaults();
        assert_eq!(cfg.base_url.as_deref(), Some(OPENCODE_BASE_URL));
        assert_eq!(cfg.protocol.as_deref(), Some("openai"));
        assert_eq!(cfg.api_key_env, "OPENCODE_API_KEY");
        assert!(is_opencode_provider("opencode-go"));
        assert!(is_opencode_provider("opencode"));
        assert!(!is_opencode_provider("deepseek-official"));
    }
}
