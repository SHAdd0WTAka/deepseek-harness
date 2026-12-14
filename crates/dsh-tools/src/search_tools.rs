//! Model-facing discovery tools: `glob` and `grep`.

use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use async_trait::async_trait;
use dsh_core::util::resolve_path;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use regex::Regex;
use serde_json::{Value, json};
use walkdir::WalkDir;

use crate::registry::object_schema;

const GLOB_MAX_RESULTS: usize = 100;
const GREP_MAX_MATCHES: usize = 250;
const GREP_MAX_LINE_BYTES: usize = 2000;

fn is_vcs_dir(name: &str) -> bool {
    matches!(name, ".git" | ".hg" | ".svn" | ".jj")
}

fn spill_dir() -> PathBuf {
    let dir = dsh_config::dsh_home().join("spill");
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Convert a glob pattern (`*`, `?`, `**`, `[...]`, `{a,b}`) into an anchored
/// regular expression. `*` does not cross `/`; `**` does.
pub fn glob_to_regex(pattern: &str) -> std::result::Result<Regex, String> {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // `**/` matches zero or more directories.
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        out.push_str("(?:.*/)?");
                        i += 3;
                        continue;
                    }
                    out.push_str(".*");
                    i += 2;
                    continue;
                }
                out.push_str("[^/]*");
            }
            '?' => out.push_str("[^/]"),
            '[' => {
                // Character class; copy until closing bracket.
                let mut j = i + 1;
                let mut class = String::from("[");
                if j < chars.len() && (chars[j] == '!' || chars[j] == '^') {
                    class.push('^');
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    let ch = chars[j];
                    if ch == '\\' {
                        class.push('\\');
                    }
                    class.push(ch);
                    j += 1;
                }
                if j >= chars.len() {
                    return Err("unterminated character class in glob pattern".into());
                }
                class.push(']');
                out.push_str(&class);
                i = j;
            }
            '{' => {
                // Brace alternation (non-nested).
                let mut j = i + 1;
                let mut depth = 1;
                let mut inner = String::new();
                while j < chars.len() && depth > 0 {
                    match chars[j] {
                        '{' => {
                            depth += 1;
                            inner.push('{');
                        }
                        '}' => {
                            depth -= 1;
                            if depth > 0 {
                                inner.push('}');
                            }
                        }
                        other => inner.push(other),
                    }
                    j += 1;
                }
                if depth != 0 {
                    return Err("unterminated brace group in glob pattern".into());
                }
                let alts: Vec<String> = inner
                    .split(',')
                    .map(|a| glob_to_regex(a).map(|_| glob_fragment(a)))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                out.push_str("(?:");
                out.push_str(&alts.join("|"));
                out.push_str(")");
                i = j - 1;
            }
            '\\' => {
                if i + 1 < chars.len() {
                    out.push_str(&regex::escape(&chars[i + 1].to_string()));
                    i += 1;
                } else {
                    out.push_str("\\\\");
                }
            }
            other => out.push_str(&regex::escape(&other.to_string())),
        }
        i += 1;
    }
    out.push('$');
    Regex::new(&out).map_err(|e| format!("invalid glob pattern: {e}"))
}

fn glob_fragment(pattern: &str) -> String {
    let full = glob_to_regex(pattern).map(|r| r.as_str().to_string()).unwrap_or_default();
    full.trim_start_matches('^').trim_end_matches('$').to_string()
}

fn compile_matcher(pattern: &str) -> Result<(Regex, bool)> {
    if pattern.trim().is_empty() {
        return Err(HarnessError::invalid_args("invalid arguments: pattern must be a non-empty string"));
    }
    let has_slash = pattern.contains('/');
    // If pattern has no slash, match against basenames at any depth.
    let re = glob_to_regex(pattern).map_err(|e| HarnessError::invalid_args(format!("invalid arguments: {e}")))?;
    Ok((re, has_slash))
}

fn matches_pattern(re: &Regex, anchored_slash: bool, rel: &str) -> bool {
    if anchored_slash {
        re.is_match(rel)
    } else {
        let base = rel.rsplit('/').next().unwrap_or(rel);
        re.is_match(base)
    }
}

pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "glob".into(),
            description: "Find files, not directories, whose paths match a glob pattern, including hidden and ignored files. Returns up to 100 paths in modification-time order; a larger result is sampled across top-level entries and reports where the complete list was saved.".into(),
            parameters: object_schema(
                json!({
                    "pattern": {"type": "string", "description": "Glob pattern to match file paths against (e.g. \"**/*.ts\", \"src/**/*.test.js\"). A pattern with no \"/\" matches the basename at any depth, so \"*\" and \"*.ts\" both search the whole tree; include a separator to anchor the depth."},
                    "path": {"type": "string", "description": "Directory to search in. Defaults to the session workspace; a relative path resolves against it."}
                }),
                &["pattern"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
        let (re, anchored_slash) = compile_matcher(pattern)?;
        let root = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd_path(), p),
            _ => ctx.cwd_path(),
        };
        if !root.is_dir() {
            return Err(HarnessError::invalid_args(format!(
                "invalid arguments: path \"{}\" is not a directory",
                root.display()
            )));
        }
        let cwd = crate::sandbox::resolve_real(&ctx.cwd_path());
        let mut found: Vec<(SystemTime, String)> = Vec::new();
        for entry in WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                !(e.file_type().is_dir() && is_vcs_dir(&name))
            })
            .flatten()
        {
            if ctx.cancel.is_cancelled() {
                return Err(HarnessError::aborted());
            }
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let rel_root = path.strip_prefix(&root).unwrap_or(path);
            let rel_str = rel_root.to_string_lossy().replace('\\', "/");
            if !matches_pattern(&re, anchored_slash, &rel_str) {
                continue;
            }
            let mtime = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let display = if let Ok(rel_cwd) = path.strip_prefix(&cwd) {
                rel_cwd.to_string_lossy().replace('\\', "/")
            } else {
                path.to_string_lossy().to_string()
            };
            found.push((mtime, display));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let total = found.len();
        let mut lines: Vec<String> = found.iter().take(GLOB_MAX_RESULTS).map(|(_, p)| p.clone()).collect();
        let mut spill_path = None;
        if total == 0 {
            lines.push("(no matches)".into());
        } else if total > GLOB_MAX_RESULTS {
            let path = spill_dir().join(format!("glob-{}.txt", dsh_core::random_id("g")));
            let full = found.iter().map(|(_, p)| p.as_str()).collect::<Vec<_>>().join("\n");
            let _ = fs::write(&path, full + "\n");
            lines.push(format!(
                "[showing {} of {} matches; full list: {}]",
                GLOB_MAX_RESULTS,
                total,
                path.display()
            ));
            spill_path = Some(path.to_string_lossy().to_string());
        }
        Ok(ToolOutput::ok(lines.join("\n")).with_meta(json!({
            "paths": found.iter().take(GLOB_MAX_RESULTS).map(|(_, p)| p.clone()).collect::<Vec<_>>(),
            "total": total,
            "truncated": total > GLOB_MAX_RESULTS,
            "spillPath": spill_path,
            "pattern": pattern,
        })))
    }
}

pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "grep".into(),
            description: "Search file contents with a ripgrep regular expression. Returns matching lines with line numbers, grouped by file. Returns up to 250 matches; a larger result reports where the complete match list was saved.".into(),
            parameters: object_schema(
                json!({
                    "pattern": {"type": "string", "description": "Regular expression to search for (ripgrep syntax)."},
                    "path": {"type": "string", "description": "File or directory to search. Defaults to the session workspace; a relative path resolves against it."},
                    "include": {"type": "string", "description": "One glob filter for which files to search (e.g. \"*.ts\", \"*.{js,jsx}\"). Not a list; negation is not supported."}
                }),
                &["pattern"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
        if pattern.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: pattern must be a non-empty string"));
        }
        let re = Regex::new(pattern)
            .map_err(|e| HarnessError::invalid_args(format!("invalid arguments: invalid regular expression: {e}")))?;
        let include = match args.get("include").and_then(Value::as_str) {
            None => None,
            Some(s) if s.is_empty() => None,
            Some(s) => {
                if s.trim().is_empty() || s.contains(',') || s.starts_with('!') {
                    return Err(HarnessError::invalid_args(
                        "invalid arguments: include must be one positive glob without commas, negation, or surrounding whitespace",
                    ));
                }
                if s.trim() != s {
                    return Err(HarnessError::invalid_args(
                        "invalid arguments: include must not have surrounding whitespace",
                    ));
                }
                let (re_inc, slash) = compile_matcher(s)?;
                Some((re_inc, slash))
            }
        };
        let target = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => resolve_path(&ctx.cwd_path(), p),
            _ => ctx.cwd_path(),
        };
        if !target.exists() {
            return Err(HarnessError::new(
                "SEARCH_FAILED",
                format!("search path \"{}\" does not exist", target.display()),
            ));
        }
        let cwd = crate::sandbox::resolve_real(&ctx.cwd_path());
        let files: Vec<PathBuf> = if target.is_file() {
            vec![target.clone()]
        } else {
            WalkDir::new(&target)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 {
                        return true;
                    }
                    let name = e.file_name().to_string_lossy();
                    !(e.file_type().is_dir() && is_vcs_dir(&name))
                })
                .flatten()
                .filter(|e| e.file_type().is_file())
                .map(|e| e.into_path())
                .collect()
        };
        #[derive(Debug)]
        struct MatchRow {
            path: String,
            line: usize,
            text: String,
        }
        let mut matches: Vec<MatchRow> = Vec::new();
        let mut truncated = false;
        'files: for file in files {
            if ctx.cancel.is_cancelled() {
                return Err(HarnessError::aborted());
            }
            let rel_for_filter = if target.is_file() {
                file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
            } else {
                file.strip_prefix(&target)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/")
            };
            if let Some((inc_re, inc_slash)) = &include {
                if !matches_pattern(inc_re, *inc_slash, &rel_for_filter) {
                    continue;
                }
            }
            let Ok(bytes) = fs::read(&file) else { continue };
            if bytes.iter().take(8192).any(|b| *b == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let display = if let Ok(rel) = file.strip_prefix(&cwd) {
                rel.to_string_lossy().replace('\\', "/")
            } else {
                file.to_string_lossy().to_string()
            };
            for (idx, line) in text.lines().enumerate() {
                let line = line.strip_suffix('\r').unwrap_or(line);
                if re.is_match(line) {
                    let preview = if line.len() > GREP_MAX_LINE_BYTES {
                        let mut end = GREP_MAX_LINE_BYTES;
                        while !line.is_char_boundary(end) {
                            end -= 1;
                        }
                        format!("{}…", &line[..end])
                    } else {
                        line.to_string()
                    };
                    matches.push(MatchRow {
                        path: display.clone(),
                        line: idx + 1,
                        text: preview,
                    });
                    if matches.len() >= GREP_MAX_MATCHES {
                        truncated = true;
                        break 'files;
                    }
                }
            }
        }
        let mut grouped: Vec<(String, Vec<(usize, String)>)> = Vec::new();
        for m in &matches {
            if let Some(last) = grouped.last_mut() {
                if last.0 == m.path {
                    last.1.push((m.line, m.text.clone()));
                    continue;
                }
            }
            grouped.push((m.path.clone(), vec![(m.line, m.text.clone())]));
        }
        let mut out_lines = Vec::new();
        for (path, rows) in &grouped {
            out_lines.push(path.clone());
            for (line, text) in rows {
                out_lines.push(format!("  Line {line}: {text}"));
            }
        }
        let mut spill_path = None;
        if matches.is_empty() {
            out_lines.push("(no matches)".into());
        } else if truncated {
            let path = spill_dir().join(format!("grep-{}.txt", dsh_core::random_id("g")));
            let full = out_lines.join("\n");
            let _ = fs::write(&path, full.clone() + "\n");
            out_lines.push(format!(
                "[showing {} matches; full list: {}]",
                matches.len(),
                path.display()
            ));
            spill_path = Some(path.to_string_lossy().to_string());
        }
        let rows_json: Vec<Value> = matches
            .iter()
            .map(|m| json!({"path": m.path, "line": m.line, "text": m.text}))
            .collect();
        Ok(ToolOutput::ok(out_lines.join("\n")).with_meta(json!({
            "matches": rows_json,
            "truncated": truncated,
            "spillPath": spill_path,
            "pattern": pattern,
        })))
    }
}
