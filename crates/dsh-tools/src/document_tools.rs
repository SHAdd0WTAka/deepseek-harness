//! Office document tools backed by a host LibreOffice (`soffice`) installation
//! when available. Mirrors the failure when the Office kit is missing.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use dsh_core::util::resolve_path;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::registry::object_schema;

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

fn soffice_bin() -> Option<PathBuf> {
    which("soffice").or_else(|| which("libreoffice"))
}

fn office_unavailable() -> HarnessError {
    HarnessError::new(
        "OFFICE_UNAVAILABLE",
        "Office service unavailable: LibreOffice Kit is not installed or soffice is not on PATH",
    )
}

fn output_dir() -> PathBuf {
    let dir = dsh_config::dsh_home()
        .join("tmp")
        .join(format!("office-{}", dsh_core::random_id("out")));
    dir
}

async fn run_soffice(input: &std::path::Path, format: &str, out_dir: &std::path::Path) -> Result<PathBuf> {
    let Some(soffice) = soffice_bin() else {
        return Err(office_unavailable());
    };
    tokio::fs::create_dir_all(out_dir).await?;
    let status = tokio::time::timeout(
        Duration::from_secs(120),
        Command::new(soffice)
            .args(["--headless", "--norestore"])
            .arg(format!("--convert-to"))
            .arg(format)
            .arg("--outdir")
            .arg(out_dir)
            .arg(input)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await
    .map_err(|_| HarnessError::new("OFFICE_TIMEOUT", "LibreOffice conversion timed out"))?
    .map_err(|e| HarnessError::new("OFFICE_FAILED", format!("failed to start soffice: {e}")))?;
    if !status.success() {
        return Err(HarnessError::new(
            "OFFICE_FAILED",
            format!("LibreOffice conversion failed with status {status}"),
        ));
    }
    let target_ext = format.split(':').next().unwrap_or(format);
    let mut candidates = Vec::new();
    if let Ok(mut rd) = tokio::fs::read_dir(out_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let p = entry.path();
            if p.is_file() {
                candidates.push(p);
            }
        }
    }
    candidates
        .into_iter()
        .find(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case(target_ext))
                .unwrap_or(false)
        })
        .ok_or_else(|| HarnessError::new("OFFICE_FAILED", "LibreOffice produced no output file"))
}

pub struct DocumentConvertTool;

#[async_trait]
impl Tool for DocumentConvertTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "document_convert".into(),
            description: "Convert a document to another format. Return a temporary file to copy to its destination with the shell.".into(),
            parameters: object_schema(
                json!({
                    "input": {"type": "string", "description": "Path to doc, docx, odt, xls, xlsx, ods, ppt, pptx, or odp; not modified."},
                    "format": {"type": "string", "description": "Word: pdf, docx, odt, txt. Excel: pdf, xlsx, ods, csv. PowerPoint: pdf, pptx, odp.", "enum": ["pdf", "docx", "odt", "txt", "xlsx", "ods", "csv", "pptx", "odp"]},
                    "sheet": {"type": "string", "description": "Exact worksheet name for CSV only; required when the workbook has several sheets."}
                }),
                &["input", "format"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_input = args.get("input").and_then(Value::as_str).unwrap_or("");
        let format = args.get("format").and_then(Value::as_str).unwrap_or("");
        if raw_input.trim().is_empty() || format.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: input and format are required"));
        }
        let input = resolve_path(&ctx.cwd_path(), raw_input);
        if !input.is_file() {
            return Err(HarnessError::new("FS_NOT_FOUND", format!("input \"{}\" does not exist", input.display())));
        }
        let out_dir = output_dir();
        let output = run_soffice(&input, format, &out_dir).await?;
        let result = json!({
            "path": output.to_string_lossy().to_string(),
            "format": format,
            "input": input.to_string_lossy().to_string(),
        });
        Ok(ToolOutput::ok(format!(
            "Converted {} to {}:\n{}",
            input.display(),
            format,
            output.display()
        ))
        .with_meta(result))
    }
}

pub struct DocumentRecalculateTool;

#[async_trait]
impl Tool for DocumentRecalculateTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "document_recalculate".into(),
            description: "Recalculate spreadsheet formulas. Return a temporary workbook to copy to its destination with the shell.".into(),
            parameters: object_schema(
                json!({
                    "input": {"type": "string", "description": "Path to an xls, xlsx, or ods workbook; not modified."},
                    "format": {"type": "string", "description": "Output workbook format.", "enum": ["xlsx", "ods"]}
                }),
                &["input", "format"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_input = args.get("input").and_then(Value::as_str).unwrap_or("");
        let format = args.get("format").and_then(Value::as_str).unwrap_or("");
        if raw_input.trim().is_empty() || format.is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: input and format are required"));
        }
        let input = resolve_path(&ctx.cwd_path(), raw_input);
        if !input.is_file() {
            return Err(HarnessError::new("FS_NOT_FOUND", format!("input \"{}\" does not exist", input.display())));
        }
        let out_dir = output_dir();
        // LibreOffice recalculates formulas on load when converting the workbook.
        let filter = match format {
            "xlsx" => "xlsx:Calc MS Excel 2007 XML",
            "ods" => "ods:calc8",
            other => {
                return Err(HarnessError::invalid_args(format!(
                    "invalid arguments: unsupported workbook format \"{other}\""
                )));
            }
        };
        let output = run_soffice(&input, filter, &out_dir).await?;
        let result = json!({
            "path": output.to_string_lossy().to_string(),
            "format": format,
            "input": input.to_string_lossy().to_string(),
        });
        Ok(ToolOutput::ok(format!(
            "Recalculated workbook:\n{}",
            output.display()
        ))
        .with_meta(result))
    }
}

pub struct DocumentRenderTool;

#[async_trait]
impl Tool for DocumentRenderTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "document_render".into(),
            description: "Render document pages, slides, or worksheet areas as images you can view.".into(),
            parameters: object_schema(
                json!({
                    "input": {"type": "string", "description": "Path to doc, docx, odt, xls, xlsx, ods, ppt, pptx, odp, or pdf; not modified."},
                    "pages": {"type": "array", "description": "Distinct one-based pages or slides; omit for all.", "items": {"type": "integer"}},
                    "sheet": {"type": "string", "description": "Exact worksheet name; omit to render every visible sheet."},
                    "range": {"type": "string", "description": "A1 range, such as A1:H40; requires sheet."},
                    "dpi": {"type": "integer", "description": "Resolution from 24 to 600; default 144."},
                    "renderer": {"type": "string", "enum": ["libreoffice", "poppler"]}
                }),
                &["input"],
            ),
            defer_loading: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let raw_input = args.get("input").and_then(Value::as_str).unwrap_or("");
        if raw_input.trim().is_empty() {
            return Err(HarnessError::invalid_args("invalid arguments: input is required"));
        }
        let input = resolve_path(&ctx.cwd_path(), raw_input);
        if !input.is_file() {
            return Err(HarnessError::new("FS_NOT_FOUND", format!("input \"{}\" does not exist", input.display())));
        }
        let dpi = args.get("dpi").and_then(Value::as_u64).unwrap_or(144).clamp(24, 600);
        let out_dir = output_dir();
        tokio::fs::create_dir_all(&out_dir).await?;
        let pdf = if input.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("pdf")).unwrap_or(false) {
            input.clone()
        } else {
            let out = run_soffice(&input, "pdf", &out_dir).await?;
            out
        };
        let pdftoppm = which("pdftoppm");
        let Some(pdftoppm) = pdftoppm else {
            // Keep the generated PDF as the best available artifact.
            let result = json!({"pdf": pdf.to_string_lossy().to_string(), "images": []});
            return Ok(ToolOutput::ok(format!(
                "Rendered PDF:\n{}",
                pdf.display()
            ))
            .with_meta(result));
        };
        let prefix = out_dir.join("page");
        let mut cmd = Command::new(pdftoppm);
        cmd.args(["-png", "-r", &dpi.to_string()]);
        if let Some(pages) = args.get("pages").and_then(Value::as_array) {
            if let Some(first) = pages.first().and_then(Value::as_u64) {
                cmd.arg("-f").arg(first.to_string());
            }
            if let Some(last) = pages.last().and_then(Value::as_u64) {
                cmd.arg("-l").arg(last.to_string());
            }
        }
        cmd.arg(&pdf).arg(&prefix);
        let status = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .map_err(|e| HarnessError::new("OFFICE_FAILED", format!("failed to run pdftoppm: {e}")))?;
        if !status.success() {
            return Err(HarnessError::new("OFFICE_FAILED", format!("pdftoppm failed: {status}")));
        }
        let mut images = Vec::new();
        if let Ok(mut rd) = tokio::fs::read_dir(&out_dir).await {
            while let Ok(Some(entry)) = rd.next_entry().await {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("png") {
                    images.push(p.to_string_lossy().to_string());
                }
            }
        }
        images.sort();
        let result = json!({"pdf": pdf.to_string_lossy().to_string(), "images": images});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
    }
}
