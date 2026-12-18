//! Subagent definitions loaded from markdown files.
//!
//! Locations: `<config>/agents/**/*.md` and `<cwd>/.claude/agents/**/*.md`.
//! Frontmatter: `name`, `description`, `tools` (comma or space separated tool
//! names, optional rule specs allowed), `model`. The body becomes the
//! subagent's system prompt. Project agents replace global ones by name.

use crate::frontmatter;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A parsed subagent definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDef {
    /// Agent name used as `subagent_type` in the Task tool.
    pub name: String,
    /// What the agent is for.
    pub description: String,
    /// Allowed tools, when restricted.
    pub tools: Option<Vec<String>>,
    /// Model alias or id for the subagent.
    pub model: Option<String>,
    /// System prompt body for the subagent.
    pub body: String,
    /// File it was read from.
    pub source: PathBuf,
}

impl AgentDef {
    /// Parse an agent file's text; `fallback_name` is the filename stem.
    pub fn parse(fallback_name: &str, text: &str, source: PathBuf) -> AgentDef {
        let parsed = frontmatter::parse(text);
        let name = parsed
            .fields
            .get("name")
            .filter(|n| !n.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| fallback_name.to_string());
        let tools = parsed
            .fields
            .get("tools")
            .map(|value| frontmatter::split_list(value))
            .filter(|list| !list.is_empty());
        AgentDef {
            name,
            description: parsed.fields.get("description").cloned().unwrap_or_default(),
            tools,
            model: parsed.fields.get("model").cloned().filter(|m| !m.is_empty()),
            body: parsed.body,
            source,
        }
    }

    /// Tool names from the `tools` list without rule specs (`Bash(git:*)` -> `Bash`).
    pub fn tool_names(&self) -> Option<Vec<String>> {
        self.tools.as_ref().map(|list| {
            list.iter()
                .map(|item| match item.find('(') {
                    Some(index) => item[..index].trim().to_string(),
                    None => item.trim().to_string(),
                })
                .collect()
        })
    }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in walkdir::WalkDir::new(dir).max_depth(4).into_iter().flatten() {
        if entry.file_type().is_file() && entry.path().extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(entry.path().to_path_buf());
        }
    }
}

/// Load agents from the global and project directories; project wins.
pub fn load_agents(cwd: &Path, config_dir: &Path) -> Vec<AgentDef> {
    let mut files: Vec<PathBuf> = Vec::new();
    let global = config_dir.join("agents");
    if global.is_dir() {
        collect(&global, &mut files);
    }
    let project = cwd.join(".claude").join("agents");
    if project.is_dir() && project != global {
        collect(&project, &mut files);
    }
    files.sort();
    let mut map: BTreeMap<String, AgentDef> = BTreeMap::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("agent").to_string();
        let agent = AgentDef::parse(&stem, &text, path);
        map.insert(agent.name.clone(), agent);
    }
    map.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-agent-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_agent_file() {
        let agent = AgentDef::parse(
            "reviewer",
            "---\nname: reviewer\ndescription: Reviews code\ntools: Read, Grep, Bash(git:*)\nmodel: sonnet\n---\nYou review diffs carefully.\n",
            PathBuf::from("/x/reviewer.md"),
        );
        assert_eq!(agent.name, "reviewer");
        assert_eq!(agent.description, "Reviews code");
        assert_eq!(agent.model.as_deref(), Some("sonnet"));
        assert_eq!(agent.body, "You review diffs carefully.");
        assert_eq!(
            agent.tool_names().unwrap(),
            vec!["Read".to_string(), "Grep".to_string(), "Bash".to_string()]
        );
    }

    #[test]
    fn loads_global_and_project_with_override() {
        let dir = tmp("load");
        let cwd = dir.join("p");
        let cfg = dir.join("c");
        std::fs::create_dir_all(cfg.join("agents")).unwrap();
        std::fs::create_dir_all(cwd.join(".claude/agents")).unwrap();
        std::fs::write(
            cfg.join("agents/reviewer.md"),
            "---\ndescription: global\n---\nglobal body",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".claude/agents/reviewer.md"),
            "---\ndescription: local\n---\nlocal body",
        )
        .unwrap();
        std::fs::write(cfg.join("agents/helper.md"), "helper body without frontmatter").unwrap();
        let agents = load_agents(&cwd, &cfg);
        assert_eq!(agents.len(), 2);
        let reviewer = agents.iter().find(|a| a.name == "reviewer").unwrap();
        assert_eq!(reviewer.description, "local");
        assert_eq!(reviewer.body, "local body");
        let helper = agents.iter().find(|a| a.name == "helper").unwrap();
        assert!(helper.body.contains("helper body"));
        assert!(helper.tools.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
