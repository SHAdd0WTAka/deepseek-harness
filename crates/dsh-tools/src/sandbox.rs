//! File sandbox policy shared by filesystem and shell tools.
//! Modes: `read-only`, `workspace-write` (default), `danger-full-access`
//! (aliases `full-access`, `bypass`, `never`).

use std::path::{Component, Path, PathBuf};

use dsh_core::util::lexical_clean;
use dsh_core::{HarnessError, Result};

#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub mode: String,
    pub workspace_root: PathBuf,
    pub additional_roots: Vec<PathBuf>,
}

impl SandboxPolicy {
    pub fn new(mode: &str, workspace_root: &Path, additional_roots: &[PathBuf]) -> Self {
        Self {
            mode: mode.to_string(),
            workspace_root: workspace_root.to_path_buf(),
            additional_roots: additional_roots.to_vec(),
        }
    }

    pub fn is_read_only(&self) -> bool {
        self.mode == "read-only" || self.mode == "readonly"
    }

    pub fn is_full_access(&self) -> bool {
        matches!(
            self.mode.as_str(),
            "danger-full-access" | "full-access" | "bypass" | "unrestricted"
        )
    }

    pub fn denial_marker(&self) -> String {
        format!("[sandbox: file access denied under {} mode]", self.mode)
    }

    /// Check that a mutation of `path` is permitted. Returns a structured
    /// sandbox denial with the canonical marker on violation.
    pub fn check_write(&self, path: &Path) -> Result<()> {
        if self.is_full_access() {
            return Ok(());
        }
        if self.is_read_only() {
            return Err(
                HarnessError::new(
                    "FS_SANDBOX_DENIED",
                    format!("cannot modify \"{}\": {}", path.display(), self.denial_marker()),
                )
                .with_reason(self.denial_marker()),
            );
        }
        let target = resolve_real(path);
        let mut roots = vec![self.workspace_root.clone()];
        roots.extend(self.additional_roots.iter().cloned());
        // Platform temporary areas are writable under workspace-write.
        roots.push(std::env::temp_dir());
        roots.push(PathBuf::from("/tmp"));
        roots.push(PathBuf::from("/var/tmp"));
        for root in roots {
            let root_real = resolve_real(&root);
            if target.starts_with(&root_real) || target.starts_with(lexical_clean(&root)) {
                return Ok(());
            }
        }
        Err(
            HarnessError::new(
                "FS_SANDBOX_DENIED",
                format!("cannot modify \"{}\": {}", path.display(), self.denial_marker()),
            )
            .with_reason(self.denial_marker()),
        )
    }

    pub fn check_write_opt(&self, path: &Path) -> Option<String> {
        self.check_write(path).err().map(|e| e.message)
    }
}

/// Resolve a path to its real location even when the final components do not
/// exist yet by canonicalizing the nearest existing ancestor.
pub fn resolve_real(path: &Path) -> PathBuf {
    let cleaned = if path.is_absolute() {
        lexical_clean(path)
    } else {
        lexical_clean(&std::env::current_dir().unwrap_or_default().join(path))
    };
    if let Ok(real) = std::fs::canonicalize(&cleaned) {
        return real;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = cleaned.clone();
    loop {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        if !cur.pop() {
            break;
        }
        if let Ok(real) = std::fs::canonicalize(&cur) {
            let mut out = real;
            for part in missing.into_iter().rev() {
                out.push(part);
            }
            return lexical_clean(&out);
        }
    }
    cleaned
}

/// Whether a pending patch target escapes via a `..` traversal relative to the
/// session workspace; used for helpful diagnostics.
pub fn has_parent_traversal(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}
