//! Host Office document service: converts, recalculates, and renders
//! documents with a host LibreOffice (`soffice`) and `pdftoppm` installation.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use dsh_core::{HarnessError, Result, random_id};
use tokio::process::Command;

pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn soffice_bin() -> Option<PathBuf> {
    which("soffice").or_else(|| which("libreoffice"))
}

pub fn office_available() -> bool {
    soffice_bin().is_some()
}

pub fn unavailable_error() -> HarnessError {
    HarnessError::new(
        "OFFICE_UNAVAILABLE",
        "Office service unavailable: LibreOffice Kit is not installed or soffice is not on PATH",
    )
}

pub fn output_dir() -> PathBuf {
    dsh_config::dsh_home()
        .join("tmp")
        .join(format!("office-{}", random_id("out")))
}

pub async fn convert(input: &Path, format: &str, out_dir: &Path) -> Result<PathBuf> {
    if !input.is_file() {
        return Err(HarnessError::new(
            "FS_NOT_FOUND",
            format!("input \"{}\" does not exist", input.display()),
        ));
    }
    let Some(soffice) = soffice_bin() else {
        return Err(unavailable_error());
    };
    tokio::fs::create_dir_all(out_dir).await?;
    let status = tokio::time::timeout(
        Duration::from_secs(120),
        Command::new(soffice)
            .args(["--headless", "--norestore", "--convert-to", format, "--outdir"])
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

pub async fn recalculate(input: &Path, format: &str, out_dir: &Path) -> Result<PathBuf> {
    let filter = match format {
        "xlsx" => "xlsx:Calc MS Excel 2007 XML",
        "ods" => "ods:calc8",
        other => {
            return Err(HarnessError::invalid_args(format!(
                "invalid arguments: unsupported workbook format \"{other}\""
            )));
        }
    };
    convert(input, filter, out_dir).await
}

pub async fn render(input: &Path, pages: Option<&[u64]>, dpi: u32, out_dir: &Path) -> Result<(PathBuf, Vec<PathBuf>)> {
    if !input.is_file() {
        return Err(HarnessError::new(
            "FS_NOT_FOUND",
            format!("input \"{}\" does not exist", input.display()),
        ));
    }
    tokio::fs::create_dir_all(out_dir).await?;
    let pdf = if input
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("pdf"))
        .unwrap_or(false)
    {
        input.to_path_buf()
    } else {
        convert(input, "pdf", out_dir).await?
    };
    let Some(pdftoppm) = which("pdftoppm") else {
        return Ok((pdf, Vec::new()));
    };
    let prefix = out_dir.join("page");
    let mut cmd = Command::new(pdftoppm);
    cmd.args(["-png", "-r", &dpi.clamp(24, 600).to_string()]);
    if let Some(pages) = pages {
        if let Some(first) = pages.first() {
            cmd.arg("-f").arg(first.to_string());
        }
        if let Some(last) = pages.last() {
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
    if let Ok(mut rd) = tokio::fs::read_dir(out_dir).await {
        while let Ok(Some(entry)) = rd.next_entry().await {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) == Some("png") {
                images.push(p);
            }
        }
    }
    images.sort();
    Ok((pdf, images))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn converts_html_to_pdf_when_soffice_available() {
        if !office_available() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("dsh-office-test-{}", random_id("t")));
        std::fs::create_dir_all(&tmp).unwrap();
        let input = tmp.join("doc.html");
        std::fs::write(&input, "<html><body><h1>Hello Office</h1><p>Rust test</p></body></html>").unwrap();
        let out_dir = tmp.join("out");
        let out = convert(&input, "pdf", &out_dir).await.expect("convert html to pdf");
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.starts_with(b"%PDF"), "output is not a PDF");
        let (pdf, images) = render(&out, Some(&[1]), 72, &tmp.join("render")).await.expect("render pdf");
        assert!(pdf.exists());
        if which("pdftoppm").is_some() {
            assert!(!images.is_empty(), "expected rendered page image");
            assert_eq!(images[0].extension().and_then(|e| e.to_str()), Some("png"));
        }
    }
}
