//! Local filesystem skill catalog: discovers `SKILL.md` files under the
//! configured roots, parses YAML frontmatter, and loads full instructions.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use dsh_core::{HarnessError, Result};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub path: String,
}

#[derive(Clone)]
pub struct SkillCatalog {
    roots: Vec<PathBuf>,
    cache: Arc<RwLock<Option<Vec<(SkillInfo, String)>>>>,
}

impl SkillCatalog {
    pub fn new(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            cache: Arc::new(RwLock::new(None)),
        }
    }

    pub fn refresh(&self) -> Vec<SkillInfo> {
        let entries = self.scan_entries();
        let infos = entries.iter().map(|(i, _)| i.clone()).collect();
        *self.cache.write().unwrap() = Some(entries);
        infos
    }

    fn scan_entries(&self) -> Vec<(SkillInfo, String)> {
        let mut out: Vec<(SkillInfo, String)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for root in &self.roots {
            if !root.exists() {
                continue;
            }
            for entry in WalkDir::new(root)
                .max_depth(5)
                .follow_links(false)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                if entry.file_name() != "SKILL.md" {
                    continue;
                }
                let path = entry.path();
                let Ok(content) = std::fs::read_to_string(path) else { continue };
                let (name, description, body) = parse_skill(path, &content);
                if name.is_empty() || !seen.insert(name.clone()) {
                    continue;
                }
                let info = SkillInfo {
                    name,
                    description,
                    path: path.to_string_lossy().to_string(),
                };
                out.push((info, body));
            }
        }
        out.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        out
    }

    pub fn list(&self) -> Vec<SkillInfo> {
        {
            let guard = self.cache.read().unwrap();
            if let Some(entries) = guard.as_ref() {
                return entries.iter().map(|(i, _)| i.clone()).collect();
            }
        }
        self.refresh()
    }

    pub fn load(&self, name: &str) -> Result<(SkillInfo, String)> {
        self.list();
        let guard = self.cache.read().unwrap();
        if let Some(entries) = guard.as_ref() {
            if let Some((info, content)) = entries.iter().find(|(i, _)| i.name == name) {
                return Ok((info.clone(), content.clone()));
            }
        }
        Err(HarnessError::new(
            "SKILL_NOT_FOUND",
            format!("skill \"{name}\" is not available in this session"),
        ))
    }

    /// Model-facing skill catalog reminder text, matching the harness format.
    pub fn catalog_reminder(&self) -> Option<String> {
        let skills = self.list();
        if skills.is_empty() {
            return None;
        }
        let mut out = String::from(
            "<system-reminder>\nA skill is a reusable set of task-specific instructions. The following skills are available in this session:\n\n<available_skills>\n",
        );
        for s in &skills {
            let desc = s.description.replace('\n', " ");
            out.push_str(&format!("- `{}`: {}\n", s.name, desc));
        }
        out.push_str(
            "</available_skills>\n\nIf the user names a skill, or the task clearly matches a skill's description, call the `skill` tool with the exact skill name before taking task actions. Load all applicable skills, then follow their full instructions. This catalog contains summaries only; do not infer or follow a skill's instructions until it has been loaded.\nA user may also invoke a skill directly; its <skill_content> block then appears in this conversation. Follow it, and do not call the `skill` tool again for that skill.\n</system-reminder>",
        );
        Some(out)
    }
}

fn parse_skill(path: &Path, content: &str) -> (String, String, String) {
    let mut name = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut description = String::new();
    let body;
    if let Some(rest) = content.strip_prefix("---") {
        let rest = rest.strip_prefix('\r').unwrap_or(rest);
        let rest = rest.strip_prefix('\n').unwrap_or(rest);
        if let Some(end_idx) = rest.find("\n---") {
            let front = &rest[..end_idx];
            body = rest[end_idx + 4..].trim_start_matches(['\r', '\n']).to_string();
            let lines: Vec<&str> = front.lines().collect();
            let mut i = 0;
            while i < lines.len() {
                let line = lines[i];
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim();
                    let mut val = v.trim().to_string();
                    if val == ">" || val == "|" || val == ">-" || val == "|-" {
                        let folded = val.starts_with('>');
                        let mut parts = Vec::new();
                        i += 1;
                        while i < lines.len() && (lines[i].starts_with(' ') || lines[i].starts_with('\t')) {
                            parts.push(lines[i].trim().to_string());
                            i += 1;
                        }
                        val = if folded { parts.join(" ") } else { parts.join("\n") };
                        if key == "name" {
                            name = unquote(&val);
                        } else if key == "description" {
                            description = unquote(&val);
                        }
                        continue;
                    }
                    if val.starts_with('>') || val.starts_with('|') {
                        let folded = val.starts_with('>');
                        let mut parts = Vec::new();
                        i += 1;
                        while i < lines.len() && (lines[i].starts_with(' ') || lines[i].starts_with('\t')) {
                            parts.push(lines[i].trim().to_string());
                            i += 1;
                        }
                        val = if folded { parts.join(" ") } else { parts.join("\n") };
                    } else {
                        val = unquote(&val);
                    }
                    match key {
                        "name" if !val.is_empty() => name = val,
                        "description" => description = val,
                        _ => {}
                    }
                }
                i += 1;
            }
            return (name, description, body);
        }
    }
    (name, description, content.to_string())
}

fn unquote(v: &str) -> String {
    let t = v.trim();
    if (t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')) {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}
