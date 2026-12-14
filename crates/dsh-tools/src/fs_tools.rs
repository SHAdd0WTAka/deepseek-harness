//! Model-facing filesystem tools: `read`, `write`, `edit`, `apply_patch`,
//! `read_image`. Results follow the harness envelopes and error vocabulary.

use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use dsh_core::util::resolve_path;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};

use crate::registry::object_schema;
use crate::sandbox::SandboxPolicy;

pub const READ_LIMIT_MAX: usize = 2000;
pub const READ_MAX_LINE_LENGTH: usize = 2000;
pub const READ_MAX_BYTES: usize = 50 * 1024;

fn policy(ctx: &ToolContext) -> SandboxPolicy {
    SandboxPolicy::new(&ctx.permission_mode, &ctx.workspace_root, &ctx.additional_writable_roots)
}

fn display_path(path: &Path) -> String {
    crate::sandbox::resolve_real(path).to_string_lossy().to_string()
}

fn read_text_file(path: &Path) -> Result<String> {
    let display = path.to_string_lossy();
    let meta = fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            HarnessError::new("FS_NOT_FOUND", format!("cannot read \"{display}\": not found"))
        } else {
            HarnessError::new("FS_IO_ERROR", format!("cannot read \"{display}\": {e}"))
        }
    })?;
    if !meta.is_file() {
        return Err(HarnessError::new(
            "FS_NOT_FILE",
            format!("cannot read \"{display}\": not a regular file"),
        ));
    }
    let bytes = fs::read(path).map_err(|e| HarnessError::new("FS_IO_ERROR", format!("cannot read \"{display}\": {e}")))?;
    String::from_utf8(bytes).map_err(|_| {
        HarnessError::new(
            "FS_NOT_UTF8",
            format!("cannot read \"{display}\": file is not valid UTF-8"),
        )
    })
}

pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let display = path.to_string_lossy();
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| {
                HarnessError::new("FS_IO_ERROR", format!("cannot create directory for \"{display}\": {e}"))
            })?;
        }
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", dsh_core::random_id("w")));
    fs::write(&tmp, content.as_bytes())
        .map_err(|e| HarnessError::new("FS_IO_ERROR", format!("cannot write \"{display}\": {e}")))?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(&tmp, meta.permissions());
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(HarnessError::new(
            "FS_IO_ERROR",
            format!("cannot write \"{display}\": {e}"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// read

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "read".into(),
            description: "Read a UTF-8 text file and return line-numbered content.".into(),
            parameters: object_schema(
                json!({
                    "file_path": {"type": "string", "description": "Path to read, resolved by the filesystem backend."},
                    "offset": {"type": "number", "description": "1-based first line to return. Defaults to 1."},
                    "limit": {"type": "number", "description": "Maximum number of lines to return. Defaults to 2000."}
                }),
                &["file_path"],
            ),
            defer_loading: None,
        }
    }

    fn prompt_section(&self) -> Option<String> {
        Some("Read files before editing them. Prefer the read tool to inspect file contents; results are line-numbered and paginated.".into())
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = args.get("file_path").and_then(Value::as_str).unwrap_or("");
        if raw_path.trim().is_empty() {
            return Err(HarnessError::invalid_args(
                "invalid arguments: file_path must be a non-empty string",
            ));
        }
        let offset = match args.get("offset") {
            None | Some(Value::Null) => 1usize,
            Some(v) => {
                let n = v.as_f64().filter(|f| f.is_finite() && *f >= 1.0 && f.fract() == 0.0).ok_or_else(|| {
                    HarnessError::invalid_args("invalid arguments: offset must be a positive integer")
                })?;
                n as usize
            }
        };
        let limit = match args.get("limit") {
            None | Some(Value::Null) => READ_LIMIT_MAX,
            Some(v) => {
                let n = v.as_f64().filter(|f| f.is_finite() && *f >= 1.0 && f.fract() == 0.0).ok_or_else(|| {
                    HarnessError::invalid_args("invalid arguments: limit must be a positive integer")
                })?;
                if n as usize > READ_LIMIT_MAX {
                    return Err(HarnessError::invalid_args(format!(
                        "invalid arguments: limit must be less than or equal to {READ_LIMIT_MAX}"
                    )));
                }
                n as usize
            }
        };
        let remote = crate::host_tools::remote_host(ctx)?;
        let path = resolve_path(&ctx.cwd_path(), raw_path);
        let (content, display) = if let Some(host) = &remote {
            let rp = crate::host_tools::resolve_remote_path(ctx, host, raw_path);
            let content = host.read_file(&rp).await?;
            (content, rp)
        } else {
            let content = read_text_file(&path)?;
            let display = display_path(&path);
            (content, display)
        };
        let all_lines: Vec<&str> = content
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        // A trailing newline does not create an extra line.
        let total_lines = if content.is_empty() {
            0
        } else if content.ends_with('\n') {
            all_lines.len() - 1
        } else {
            all_lines.len()
        };
        if total_lines == 0 && offset == 1 {
            let footer = "(End of file - total 0 lines)".to_string();
            let text = format!("<path>{display}</path>\n<type>file</type>\n<content>\n{footer}\n</content>");
            return Ok(ToolOutput::ok(text).with_meta(json!({
                "path": display, "offset": 1, "lines": [], "totalLines": 0
            })));
        }
        if offset > total_lines {
            return Err(HarnessError::new(
                "FS_NOT_FOUND",
                format!("offset {offset} is out of range for \"{display}\" ({total_lines} lines)"),
            ));
        }
        let mut lines_out: Vec<Value> = Vec::new();
        let mut output_bytes = 0usize;
        let mut truncated_by_bytes = false;
        for idx in (offset - 1)..total_lines {
            if lines_out.len() >= limit {
                break;
            }
            let raw = all_lines.get(idx).copied().unwrap_or("");
            let chars: Vec<char> = raw.chars().collect();
            let line_text = if chars.len() > READ_MAX_LINE_LENGTH {
                format!(
                    "{}... (line truncated to {} chars)",
                    chars[..READ_MAX_LINE_LENGTH].iter().collect::<String>(),
                    READ_MAX_LINE_LENGTH
                )
            } else {
                raw.to_string()
            };
            let bytes = line_text.len() + if lines_out.is_empty() { 0 } else { 1 };
            if output_bytes + bytes > READ_MAX_BYTES && !lines_out.is_empty() {
                truncated_by_bytes = true;
                break;
            }
            output_bytes += bytes;
            lines_out.push(json!({"number": idx + 1, "text": line_text}));
        }
        let end_line = lines_out
            .last()
            .and_then(|v| v.get("number"))
            .and_then(Value::as_u64)
            .unwrap_or((offset - 1) as u64) as usize;
        let footer = if truncated_by_bytes {
            format!(
                "(Output capped. Showing lines {offset}-{end_line}. Use offset={} to continue.)",
                end_line + 1
            )
        } else if end_line < total_lines {
            format!(
                "(Showing lines {offset}-{end_line} of {total_lines}. Use offset={} to continue.)",
                end_line + 1
            )
        } else {
            format!("(End of file - total {total_lines} lines)")
        };
        let body = if lines_out.is_empty() {
            footer.clone()
        } else {
            let joined = lines_out
                .iter()
                .map(|l| {
                    format!(
                        "{}: {}",
                        l.get("number").and_then(Value::as_u64).unwrap_or(0),
                        l.get("text").and_then(Value::as_str).unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!("{joined}\n\n{footer}")
        };
        let text = format!("<path>{display}</path>\n<type>file</type>\n<content>\n{body}\n</content>");
        Ok(ToolOutput::ok(text).with_meta(json!({
            "path": display,
            "offset": offset,
            "lines": lines_out,
            "totalLines": total_lines,
            "truncatedByBytes": truncated_by_bytes,
        })))
    }
}

// ---------------------------------------------------------------------------
// write

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "write".into(),
            description: "Create or fully replace a UTF-8 text file.".into(),
            parameters: object_schema(
                json!({
                    "file_path": {"type": "string", "description": "Path to write, resolved by the filesystem backend. Provide `file_path` before `content` in the arguments."},
                    "content": {"type": "string", "description": "Full UTF-8 text content to write."}
                }),
                &["file_path", "content"],
            ),
            defer_loading: None,
        }
    }

    fn prompt_section(&self) -> Option<String> {
        Some("Read an existing file before overwriting it with write and prefer edit for targeted changes.".into())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = args.get("file_path").and_then(Value::as_str).unwrap_or("");
        if raw_path.trim().is_empty() {
            return Err(HarnessError::invalid_args(
                "invalid arguments: file_path must be a non-empty string",
            ));
        }
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::invalid_args("invalid arguments: content must be a string"))?;
        let path = resolve_path(&ctx.cwd_path(), raw_path);
        let remote = crate::host_tools::remote_host(ctx)?;
        if let Some(host) = &remote {
            let rp = crate::host_tools::resolve_remote_path(ctx, host, raw_path);
            let existed = host
                .exec(&format!("test -f {} && echo yes", dsh_ssh::shell_quote(&rp)), 15_000)
                .await
                .map(|o| o.stdout.contains("yes"))
                .unwrap_or(false);
            host.write_file(&rp, content).await?;
            let verb = if existed { "Updated" } else { "Created" };
            let text = format!("<path>{rp}</path>\n<type>file</type>\n<content>\n{verb} file\n</content>");
            return Ok(ToolOutput::ok(text).with_meta(json!({
                "path": rp,
                "operation": if existed { "update" } else { "create" },
                "host": host.name,
            })));
        }
        policy(ctx).check_write(&path)?;
        let existed = path.exists();
        let old_text = if existed {
            fs::read_to_string(&path).ok()
        } else {
            None
        };
        atomic_write(&path, content)?;
        let display = display_path(&path);
        let verb = if existed { "Updated" } else { "Created" };
        let text = format!(
            "<path>{display}</path>\n<type>file</type>\n<content>\n{verb} file\n</content>"
        );
        let mut meta = json!({
            "path": display,
            "operation": if existed { "update" } else { "create" },
        });
        if let Some(old) = old_text {
            meta["diffs"] = json!([{
                "path": display,
                "oldText": old,
                "newText": content,
            }]);
        }
        Ok(ToolOutput::ok(text).with_meta(meta))
    }
}

// ---------------------------------------------------------------------------
// edit

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "edit".into(),
            description: "Edit an existing UTF-8 text file by replacing literal text.".into(),
            parameters: object_schema(
                json!({
                    "file_path": {"type": "string", "description": "Path to edit, resolved by the filesystem backend. Provide `file_path` before `old_string` and `new_string` in the arguments."},
                    "old_string": {"type": "string", "description": "Literal text to replace."},
                    "new_string": {"type": "string", "description": "Literal replacement text. Use an empty string to delete the match."},
                    "replace_all": {"type": "boolean", "description": "Replace all matches. Defaults to false; when false, old_string must appear exactly once."}
                }),
                &["file_path", "old_string", "new_string"],
            ),
            defer_loading: None,
        }
    }

    fn prompt_section(&self) -> Option<String> {
        Some("Read a file before editing it unless you just created or edited it in this session.".into())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = args.get("file_path").and_then(Value::as_str).unwrap_or("");
        if raw_path.trim().is_empty() {
            return Err(HarnessError::invalid_args(
                "invalid arguments: file_path must be a non-empty string",
            ));
        }
        let old_string = args.get("old_string").and_then(Value::as_str).unwrap_or("");
        let new_string = args.get("new_string").and_then(Value::as_str).ok_or_else(|| {
            HarnessError::invalid_args("invalid arguments: new_string must be a string")
        })?;
        if old_string.is_empty() {
            return Err(HarnessError::invalid_args(
                "invalid arguments: old_string must be a non-empty string",
            ));
        }
        if old_string == new_string {
            return Err(HarnessError::invalid_args(
                "invalid arguments: old_string and new_string must differ",
            ));
        }
        let replace_all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
        let path = resolve_path(&ctx.cwd_path(), raw_path);
        let remote = crate::host_tools::remote_host(ctx)?;
        let (content, remote_display) = if let Some(host) = &remote {
            let rp = crate::host_tools::resolve_remote_path(ctx, host, raw_path);
            let content = host.read_file(&rp).await?;
            (content, Some(rp))
        } else {
            (read_text_file(&path)?, None)
        };
        let count = content.matches(old_string).count();
        if count == 0 {
            return Err(HarnessError::new(
                "FS_EDIT_MISMATCH",
                format!("cannot edit \"{}\": old_string not found", path.to_string_lossy()),
            ));
        }
        if count > 1 && !replace_all {
            return Err(HarnessError::new(
                "FS_EDIT_MISMATCH",
                format!(
                    "cannot edit \"{}\": old_string appears {count} times; set replace_all to true or provide more context",
                    path.to_string_lossy()
                ),
            ));
        }
        let updated = if replace_all {
            content.replace(old_string, new_string)
        } else {
            match content.find(old_string) {
                Some(idx) => {
                    let mut s = String::with_capacity(content.len() + new_string.len());
                    s.push_str(&content[..idx]);
                    s.push_str(new_string);
                    s.push_str(&content[idx + old_string.len()..]);
                    s
                }
                None => unreachable!(),
            }
        };
        let display = if let (Some(host), Some(rp)) = (&remote, &remote_display) {
            host.write_file(rp, &updated).await?;
            rp.clone()
        } else {
            policy(ctx).check_write(&path)?;
            atomic_write(&path, &updated)?;
            display_path(&path)
        };
        let text = if replace_all {
            format!("The file {display} has been updated. All occurrences were successfully replaced.")
        } else {
            format!("The file {display} has been updated successfully.")
        };
        Ok(ToolOutput::ok(text).with_meta(json!({
            "path": display,
            "replaceAll": replace_all,
            "diffs": [{"path": display, "oldText": old_string, "newText": new_string}],
        })))
    }
}

// ---------------------------------------------------------------------------
// apply_patch

pub struct ApplyPatchTool;

#[derive(Debug, Clone)]
enum PatchOp {
    Add { path: String, lines: Vec<String> },
    Delete { path: String },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<PatchHunk>,
    },
}

#[derive(Debug, Clone)]
struct PatchHunk {
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    end_of_file: bool,
}

fn parse_patch(input: &str) -> Result<Vec<PatchOp>> {
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0;
    // Allow leading whitespace/blank lines.
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    if i >= lines.len() || lines[i].trim() != "*** Begin Patch" {
        return Err(HarnessError::new("PATCH_SYNTAX", "patch must start with *** Begin Patch"));
    }
    i += 1;
    let mut ops = Vec::new();
    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "*** End Patch" {
            return Ok(ops);
        }
        if let Some(path) = line.strip_prefix("*** Add File:") {
            let path = path.trim().to_string();
            i += 1;
            let mut content_lines = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                let l = lines[i];
                if let Some(rest) = l.strip_prefix('+') {
                    content_lines.push(rest.to_string());
                } else if l.trim().is_empty() {
                    content_lines.push(String::new());
                } else {
                    return Err(HarnessError::new(
                        "PATCH_SYNTAX",
                        format!("patch line {}: add-file lines must start with +", i + 1),
                    ));
                }
                i += 1;
            }
            ops.push(PatchOp::Add { path, lines: content_lines });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Delete File:") {
            ops.push(PatchOp::Delete { path: path.trim().to_string() });
            i += 1;
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Update File:") {
            let path = path.trim().to_string();
            i += 1;
            let mut move_to = None;
            if i < lines.len() {
                if let Some(dest) = lines[i].strip_prefix("*** Move to:") {
                    move_to = Some(dest.trim().to_string());
                    i += 1;
                }
            }
            let mut hunks: Vec<PatchHunk> = Vec::new();
            let mut current: Option<PatchHunk> = None;
            while i < lines.len() && !lines[i].starts_with("*** ") {
                let l = lines[i];
                if l.starts_with("@@") {
                    if let Some(h) = current.take() {
                        hunks.push(h);
                    }
                    current = Some(PatchHunk { old_lines: Vec::new(), new_lines: Vec::new(), end_of_file: false });
                    i += 1;
                    continue;
                }
                if current.is_none() {
                    current = Some(PatchHunk { old_lines: Vec::new(), new_lines: Vec::new(), end_of_file: false });
                }
                let h = current.as_mut().unwrap();
                if l == "*** End of File" {
                    h.end_of_file = true;
                    i += 1;
                    continue;
                }
                if let Some(rest) = l.strip_prefix(' ') {
                    h.old_lines.push(rest.to_string());
                    h.new_lines.push(rest.to_string());
                } else if let Some(rest) = l.strip_prefix('-') {
                    h.old_lines.push(rest.to_string());
                } else if let Some(rest) = l.strip_prefix('+') {
                    h.new_lines.push(rest.to_string());
                } else if l.trim().is_empty() {
                    h.old_lines.push(String::new());
                    h.new_lines.push(String::new());
                } else {
                    return Err(HarnessError::new(
                        "PATCH_SYNTAX",
                        format!("patch line {}: unexpected line in update hunk: {l}", i + 1),
                    ));
                }
                i += 1;
            }
            if let Some(h) = current.take() {
                if !h.old_lines.is_empty() || !h.new_lines.is_empty() {
                    hunks.push(h);
                }
            }
            ops.push(PatchOp::Update { path, move_to, hunks });
            continue;
        }
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        return Err(HarnessError::new(
            "PATCH_SYNTAX",
            format!("patch line {}: unknown patch directive: {line}", i + 1),
        ));
    }
    Err(HarnessError::new("PATCH_SYNTAX", "patch must end with *** End Patch"))
}

fn apply_hunks(path: &str, content: &str, hunks: &[PatchHunk]) -> Result<String> {
    let trailing = content.ends_with('\n');
    let mut lines: Vec<String> = if content.is_empty() {
        Vec::new()
    } else {
        let mut split: Vec<String> = content.split('\n').map(str::to_string).collect();
        if trailing {
            split.pop();
        }
        split
    };
    let mut search_from = 0usize;
    for hunk in hunks {
        if hunk.old_lines.is_empty() {
            // Pure insertion: append at end or after @@ anchor (we append).
            lines.extend(hunk.new_lines.clone());
            continue;
        }
        let mut found: Option<usize> = None;
        let max_start = lines.len().saturating_sub(hunk.old_lines.len());
        for start in search_from..=max_start {
            if hunk.end_of_file && start + hunk.old_lines.len() != lines.len() {
                continue;
            }
            if lines[start..start + hunk.old_lines.len()] == hunk.old_lines[..] {
                found = Some(start);
                break;
            }
        }
        let Some(start) = found else {
            return Err(HarnessError::new(
                "FS_PATCH_MISMATCH",
                format!(
                    "cannot patch \"{path}\": hunk does not match — {}",
                    hunk.old_lines.first().cloned().unwrap_or_default()
                ),
            ));
        };
        lines.splice(start..start + hunk.old_lines.len(), hunk.new_lines.iter().cloned());
        search_from = start + hunk.new_lines.len();
    }
    let mut out = lines.join("\n");
    if trailing || !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "apply_patch".into(),
            description: "Create, update, delete, or move UTF-8 text files with one patch; prefer it over multiple edit calls when a change spans several files or separated regions.".into(),
            parameters: object_schema(
                json!({
                    "input": {
                        "type": "string",
                        "description": "Patch text: start with *** Begin Patch and end with *** End Patch. Use *** Add File: path with + lines; *** Update File: path, optionally followed by *** Move to: path, with @@ or @@ context and space-prefixed context, + added, or - removed lines; *** End of File anchors the last hunk to the file end. Use *** Delete File: path to delete. Paths are relative to the Session working directory."
                    }
                }),
                &["input"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let input = args.get("input").and_then(Value::as_str).unwrap_or("");
        let ops = parse_patch(input)?;
        if ops.is_empty() {
            return Err(HarnessError::new("PATCH_SYNTAX", "patch contains no file operations"));
        }
        let pol = policy(ctx);
        // Preflight: compute all target contents in memory without mutation.
        let mut plan: Vec<(PathBuf, Option<String>, &'static str, String)> = Vec::new();
        let mut simulated: std::collections::HashMap<PathBuf, String> = std::collections::HashMap::new();
        for op in &ops {
            match op {
                PatchOp::Add { path, lines } => {
                    let p = resolve_path(&ctx.cwd_path(), path);
                    pol.check_write(&p)?;
                    if p.exists() || simulated.contains_key(&p) {
                        return Err(HarnessError::new(
                            "FS_PATCH_CONFLICT",
                            format!("cannot add \"{path}\": file already exists"),
                        ));
                    }
                    let content = if lines.is_empty() {
                        String::new()
                    } else {
                        format!("{}\n", lines.join("\n"))
                    };
                    simulated.insert(p.clone(), content.clone());
                    plan.push((p, None, "A", path.clone()));
                    // Store content separately via simulated map at commit.
                    let _ = content;
                }
                PatchOp::Delete { path } => {
                    let p = resolve_path(&ctx.cwd_path(), path);
                    pol.check_write(&p)?;
                    let existing = simulated
                        .get(&p)
                        .cloned()
                        .or_else(|| fs::read_to_string(&p).ok())
                        .ok_or_else(|| HarnessError::new("FS_NOT_FOUND", format!("cannot delete \"{path}\": not found")))?;
                    let _ = existing;
                    simulated.remove(&p);
                    plan.push((p, None, "D", path.clone()));
                }
                PatchOp::Update { path, move_to, hunks } => {
                    let src = resolve_path(&ctx.cwd_path(), path);
                    pol.check_write(&src)?;
                    let base = simulated
                        .get(&src)
                        .cloned()
                        .or_else(|| fs::read_to_string(&src).ok())
                        .ok_or_else(|| HarnessError::new("FS_NOT_FOUND", format!("cannot update \"{path}\": not found")))?;
                    let updated = apply_hunks(path, &base, hunks)?;
                    let dest = match move_to {
                        Some(m) => {
                            let dp = resolve_path(&ctx.cwd_path(), m);
                            pol.check_write(&dp)?;
                            plan.push((src.clone(), None, "D", path.clone()));
                            simulated.remove(&src);
                            dp
                        }
                        None => src.clone(),
                    };
                    simulated.insert(dest.clone(), updated);
                    plan.push((dest, None, "M", move_to.clone().unwrap_or_else(|| path.clone())));
                }
            }
        }
        // Commit sequentially using the simulated final contents.
        let mut summary = Vec::new();
        let mut committed: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for (path, _, kind, display) in &plan {
            if !committed.insert(path.clone()) && *kind != "M" {
                continue;
            }
            match *kind {
                "A" | "M" => {
                    if let Some(content) = simulated.get(path) {
                        atomic_write(path, content)?;
                        summary.push(format!("{kind} {display}"));
                    }
                }
                "D" => {
                    if path.exists() {
                        fs::remove_file(path).map_err(|e| {
                            HarnessError::new("FS_IO_ERROR", format!("cannot delete \"{display}\": {e}"))
                        })?;
                    }
                    summary.push(format!("D {display}"));
                }
                _ => {}
            }
        }
        // Moves may delete source (already handled) and keep destination (M).
        Ok(ToolOutput::ok(format!(
            "Success. Updated the following files:\n{}",
            summary.join("\n")
        ))
        .with_meta(json!({"operations": summary})))
    }
}

// ---------------------------------------------------------------------------
// read_image

pub struct ReadImageTool;

#[async_trait]
impl Tool for ReadImageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "read_image".into(),
            description: "Read a PNG, JPEG, WebP, or GIF image from the filesystem so it can be inspected.".into(),
            parameters: object_schema(
                json!({
                    "file_path": {"type": "string", "description": "Path to the image file."}
                }),
                &["file_path"],
            ),
            defer_loading: None,
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_path = args.get("file_path").and_then(Value::as_str).unwrap_or("");
        if raw_path.trim().is_empty() {
            return Err(HarnessError::invalid_args(
                "invalid arguments: file_path must be a non-empty string",
            ));
        }
        let path = resolve_path(&ctx.cwd_path(), raw_path);
        if !path.is_file() {
            return Err(HarnessError::new(
                "FS_NOT_FOUND",
                format!("cannot read \"{}\": not found", path.to_string_lossy()),
            ));
        }
        if !ctx.model_supports_images {
            return Err(HarnessError::new(
                "MODEL_DOES_NOT_SUPPORT_IMAGES",
                format!(
                    "cannot read \"{}\" as an image: model \"{}\" does not declare image input; switch to an image-capable model to read images",
                    path.to_string_lossy(),
                    ctx.model
                ),
            ));
        }
        let bytes = fs::read(&path)?;
        let media_type = match bytes.as_slice() {
            [0x89, b'P', b'N', b'G', ..] => "image/png",
            [0xFF, 0xD8, ..] => "image/jpeg",
            [b'G', b'I', b'F', ..] => "image/gif",
            [b'R', b'I', b'F', b'F', ..] if bytes.len() >= 12 && &bytes[8..12] == b"WEBP" => "image/webp",
            _ => {
                return Err(HarnessError::new(
                    "IMAGE_UNSUPPORTED_FORMAT",
                    format!(
                        "cannot read \"{}\": unsupported image format; convert it to PNG, JPEG, WebP, or GIF",
                        path.to_string_lossy()
                    ),
                ));
            }
        };
        let display = display_path(&path);
        let id = dsh_core::random_id("image");
        // Persist the attachment bytes content-addressed under $DSH_HOME/attachments.
        let att_dir = dsh_config::dsh_home().join("attachments");
        let _ = fs::create_dir_all(&att_dir);
        let save_path = att_dir.join(&id);
        let _ = fs::write(&save_path, &bytes);
        let dims = image_dimensions(&bytes, media_type);
        let text = format!(
            "<path>{display}</path>\n<type>image</type>\n<content>\n[image attachment {id}: {media_type}, {} bytes{}]\n</content>",
            bytes.len(),
            dims.map(|(w, h)| format!(", {w}x{h}")).unwrap_or_default()
        );
        Ok(ToolOutput::ok(text).with_meta(json!({
            "path": display,
            "attachmentId": id,
            "mediaType": media_type,
            "bytes": bytes.len(),
            "readOnlyPath": save_path,
            "dims": dims.map(|(w, h)| json!({"width": w, "height": h})),
        })))
    }
}

fn image_dimensions(bytes: &[u8], media_type: &str) -> Option<(u32, u32)> {
    match media_type {
        "image/png" if bytes.len() >= 24 => {
            let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
            let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
            Some((w, h))
        }
        "image/gif" if bytes.len() >= 10 => {
            let w = u16::from_le_bytes(bytes[6..8].try_into().ok()?) as u32;
            let h = u16::from_le_bytes(bytes[8..10].try_into().ok()?) as u32;
            Some((w, h))
        }
        _ => None,
    }
}
