//! Office document tools backed by the shared `dsh-office` host service.

use std::process::Stdio;

use async_trait::async_trait;
use dsh_core::util::resolve_path;
use dsh_core::{HarnessError, Result, Tool, ToolContext, ToolOutput, ToolSchema};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::registry::object_schema;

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
        let out_dir = dsh_office::output_dir();
        let output = dsh_office::convert(&input, format, &out_dir).await?;
        let result = json!({
            "path": output.to_string_lossy().to_string(),
            "format": format,
            "input": input.to_string_lossy().to_string(),
        });
        Ok(ToolOutput::ok(format!("Converted {} to {}:\n{}", input.display(), format, output.display()))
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
        let out_dir = dsh_office::output_dir();
        let output = dsh_office::recalculate(&input, format, &out_dir).await?;
        let result = json!({
            "path": output.to_string_lossy().to_string(),
            "format": format,
            "input": input.to_string_lossy().to_string(),
        });
        Ok(ToolOutput::ok(format!("Recalculated workbook:\n{}", output.display())).with_meta(result))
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
        let dpi = args.get("dpi").and_then(Value::as_u64).unwrap_or(144) as u32;
        let pages: Option<Vec<u64>> = args
            .get("pages")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_u64).collect());
        let out_dir = dsh_office::output_dir();
        let (pdf, images) = dsh_office::render(&input, pages.as_deref(), dpi, &out_dir).await?;
        let image_strings: Vec<String> = images.iter().map(|p| p.to_string_lossy().to_string()).collect();
        let result = json!({"pdf": pdf.to_string_lossy().to_string(), "images": image_strings});
        Ok(ToolOutput::ok(serde_json::to_string_pretty(&result).unwrap_or_default()).with_meta(result))
    }
}

// Keep Command/Stdio imported for potential renderer extensions.
#[allow(dead_code)]
fn _cmd(_: Command, _: Stdio) {}
