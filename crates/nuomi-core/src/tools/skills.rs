//! Skills loader (ADR-0045 P3 / T3.3): SKILL.md discovery with resident
//! metadata and on-demand body loading.
//!
//! A skill directory is any directory containing `SKILL.md` (depth-bounded).
//! Only name/description/triggers stay in memory; the body is read when the
//! model asks for it, so a large skill library costs no context.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::providers::ToolDef;
use crate::tools::catalog::tokenize;
use crate::tools::{Tool, ToolAnnotations, ToolContext, ToolError, ToolResult};

const SKILL_FILE: &str = "SKILL.md";
const MAX_DEPTH: usize = 4;
const MAX_SKILLS: usize = 500;

/// Metadata kept for every discovered skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    pub triggers: Vec<String>,
    pub path: PathBuf,
}

/// Resident skill index.
#[derive(Debug, Clone, Default)]
pub struct SkillCatalog {
    skills: Vec<SkillMeta>,
}

impl SkillCatalog {
    /// Scans `root` recursively for SKILL.md files. Unreadable directories
    /// are skipped; malformed frontmatter degrades to the directory name.
    pub fn scan(root: &Path) -> Self {
        let mut skills = Vec::new();
        walk(root, 0, &mut skills);
        skills.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        skills.dedup_by(|a, b| a.name == b.name);
        Self { skills }
    }

    pub fn from_skills(skills: Vec<SkillMeta>) -> Self {
        Self { skills }
    }

    pub fn len(&self) -> usize {
        self.skills.len()
    }

    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    pub fn all(&self) -> &[SkillMeta] {
        &self.skills
    }

    /// Ranks skills by keyword overlap over name/description/triggers.
    pub fn search(&self, query: &str, limit: usize) -> Vec<&SkillMeta> {
        let terms = tokenize(query);
        if terms.is_empty() {
            return self.skills.iter().take(limit).collect();
        }
        let mut scored: Vec<(usize, &SkillMeta)> = self
            .skills
            .iter()
            .filter_map(|skill| {
                let mut document = tokenize(&skill.name);
                document.extend(tokenize(&skill.description));
                for trigger in &skill.triggers {
                    document.extend(tokenize(trigger));
                }
                let hits = terms
                    .iter()
                    .filter(|term| document.iter().any(|token| token == *term))
                    .count();
                (hits > 0).then_some((hits, skill))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, skill)| skill)
            .collect()
    }

    pub fn load(&self, name: &str) -> Result<String, String> {
        let skill = self
            .skills
            .iter()
            .find(|skill| skill.name == name)
            .ok_or_else(|| format!("unknown skill '{name}'"))?;
        let text = std::fs::read_to_string(&skill.path)
            .map_err(|error| format!("read {}: {error}", skill.path.display()))?;
        Ok(strip_frontmatter(&text).to_string())
    }
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<SkillMeta>) {
    if depth > MAX_DEPTH || out.len() >= MAX_SKILLS {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            let name = path.file_name().map(|n| n.to_string_lossy().to_string());
            if matches!(name.as_deref(), Some(".git" | "node_modules" | "target")) {
                continue;
            }
            walk(&path, depth + 1, out);
        } else if metadata.is_file() && path.file_name().is_some_and(|n| n == SKILL_FILE) {
            if let Some(skill) = parse_skill(&path) {
                out.push(skill);
            }
        }
    }
}

fn parse_skill(path: &Path) -> Option<SkillMeta> {
    let text = std::fs::read_to_string(path).ok()?;
    let fallback = path
        .parent()
        .and_then(|parent| parent.file_name())
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "skill".to_string());
    let (front, _) = split_frontmatter(&text);
    let mut name = fallback;
    let mut description = String::new();
    let mut triggers = Vec::new();
    for line in front.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        match key.trim() {
            "name" if !value.is_empty() => name = value.to_string(),
            "description" => description = value.to_string(),
            "triggers" => {
                triggers = value
                    .trim_matches('[')
                    .trim_matches(']')
                    .split(',')
                    .map(|item| item.trim().trim_matches('"').trim_matches('\'').to_string())
                    .filter(|item| !item.is_empty())
                    .collect();
            }
            _ => {}
        }
    }
    Some(SkillMeta {
        name,
        description,
        triggers,
        path: path.to_path_buf(),
    })
}

/// Splits `---\nfrontmatter\n---\nbody`; no frontmatter means empty front.
fn split_frontmatter(text: &str) -> (&str, &str) {
    let Some(rest) = text.strip_prefix("---") else {
        return ("", text);
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    match rest.find("\n---") {
        Some(end) => {
            let front = &rest[..end];
            let body = &rest[end + 4..];
            (front, body.trim_start_matches(['\r', '\n']))
        }
        None => ("", text),
    }
}

fn strip_frontmatter(text: &str) -> &str {
    split_frontmatter(text).1
}

/// `list_skills` — resident metadata only (no bodies).
pub struct SkillListTool {
    catalog: std::sync::Arc<SkillCatalog>,
}

#[async_trait]
impl Tool for SkillListTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "list_skills".to_string(),
            description: "List installed skills (name + description). Load one with load_skill when its instructions are needed.".to_string(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            reproducible: true,
        }
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations::declared(true, false, true, false).with_max_output_chars(8_000))
    }

    async fn call(&self, _ctx: &ToolContext, _arguments: &serde_json::Value) -> ToolResult {
        ToolResult::ok(metadata_lines(&self.catalog))
    }
}

/// `load_skill` — reads one skill body on demand.
pub struct SkillLoadTool {
    catalog: std::sync::Arc<SkillCatalog>,
}

impl SkillLoadTool {
    pub fn new(catalog: std::sync::Arc<SkillCatalog>) -> Self {
        Self { catalog }
    }
}

#[async_trait]
impl Tool for SkillLoadTool {
    fn def(&self) -> ToolDef {
        ToolDef {
            name: "load_skill".to_string(),
            description: "Load the full instructions of an installed skill after tool_search or the skill index named it.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Skill name from the index." }
                },
                "required": ["name"]
            }),
            reproducible: true,
        }
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations::declared(true, false, true, false).with_max_output_chars(20_000))
    }

    async fn call(&self, _ctx: &ToolContext, arguments: &serde_json::Value) -> ToolResult {
        let Some(name) = arguments.get("name").and_then(|value| value.as_str()) else {
            return ToolResult::Err(ToolError::invalid_arguments("missing 'name'"));
        };
        match self.catalog.load(name) {
            Ok(body) => ToolResult::ok(body),
            Err(message) => ToolResult::Err(ToolError::new(
                crate::tools::ToolErrorCode::NotFound,
                message,
            )),
        }
    }
}

/// Tool set for a scanned catalog (empty when no skills are installed).
pub fn skill_tools(catalog: std::sync::Arc<SkillCatalog>) -> Vec<std::sync::Arc<dyn Tool>> {
    if catalog.is_empty() {
        return Vec::new();
    }
    vec![
        std::sync::Arc::new(SkillListTool {
            catalog: std::sync::Arc::clone(&catalog),
        }),
        std::sync::Arc::new(SkillLoadTool::new(catalog)),
    ]
}

/// Renders resident metadata for the system prompt / discovery listing.
pub fn metadata_lines(catalog: &SkillCatalog) -> String {
    catalog
        .all()
        .iter()
        .map(|skill| {
            if skill.description.is_empty() {
                format!("- {}", skill.name)
            } else {
                format!("- {}: {}", skill.name, skill.description)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_skill(root: &Path, dir: &str, front: &str, body: &str) {
        let path = root.join(dir);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join(SKILL_FILE), format!("---\n{front}\n---\n{body}")).unwrap();
    }

    #[test]
    fn scans_and_parses_frontmatter() {
        let tmp = tempfile::tempdir().unwrap();
        write_skill(
            tmp.path(),
            "pdf",
            "name: pdf-tools\ndescription: Fill and extract PDF forms\ntriggers: [pdf, form]",
            "Use pdftk.",
        );
        write_skill(tmp.path(), "plain", "description: No name here", "Body");
        let catalog = SkillCatalog::scan(tmp.path());
        assert_eq!(catalog.len(), 2);
        let pdf = catalog
            .all()
            .iter()
            .find(|s| s.name == "pdf-tools")
            .unwrap();
        assert_eq!(pdf.triggers, vec!["pdf".to_string(), "form".to_string()]);
        assert_eq!(catalog.load("pdf-tools").unwrap(), "Use pdftk.");
        assert!(catalog.all().iter().any(|s| s.name == "plain"));
    }

    #[test]
    fn searches_by_name_description_and_trigger() {
        let tmp = tempfile::tempdir().unwrap();
        write_skill(tmp.path(), "a", "name: pdf-tools\ndescription: forms", "x");
        write_skill(
            tmp.path(),
            "b",
            "name: slides\ndescription: decks\ntriggers: [pptx]",
            "y",
        );
        let catalog = SkillCatalog::scan(tmp.path());
        assert_eq!(catalog.search("pptx", 3)[0].name, "slides");
        assert_eq!(catalog.search("forms", 3)[0].name, "pdf-tools");
        assert!(catalog.search("nothing", 3).is_empty());
    }

    #[test]
    fn missing_skill_is_not_found() {
        let catalog = SkillCatalog::default();
        let error = catalog.load("ghost").unwrap_err();
        assert!(error.contains("unknown skill"));
        assert!(skill_tools(std::sync::Arc::new(catalog)).is_empty());
    }

    #[test]
    fn metadata_lines_render_names_and_descriptions() {
        let tmp = tempfile::tempdir().unwrap();
        write_skill(tmp.path(), "a", "name: alpha\ndescription: first", "x");
        let catalog = SkillCatalog::scan(tmp.path());
        assert_eq!(metadata_lines(&catalog), "- alpha: first");
    }
}
