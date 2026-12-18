//! Skills: `<config>/skills/<name>/SKILL.md` and `<cwd>/.claude/skills/<name>/SKILL.md`.
//!
//! The frontmatter `name` and `description` are listed in the system prompt so
//! the model knows what is available; the body is loaded on demand by the
//! `Skill` tool. A project skill with the same name replaces a global one.

use crate::frontmatter;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A parsed skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Skill name.
    pub name: String,
    /// Short description.
    pub description: String,
    /// Instructions body.
    pub body: String,
    /// Path of the SKILL.md file.
    pub path: PathBuf,
}

fn is_skill_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.eq_ignore_ascii_case("SKILL.md"))
        .unwrap_or(false)
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in walkdir::WalkDir::new(dir).max_depth(3).into_iter().flatten() {
        if entry.file_type().is_file() && is_skill_file(entry.path()) {
            out.push(entry.path().to_path_buf());
        }
    }
}

/// Load skills from the global and project directories; project wins.
pub fn load_skills(cwd: &Path, config_dir: &Path) -> Vec<Skill> {
    let mut files: Vec<PathBuf> = Vec::new();
    let global = config_dir.join("skills");
    if global.is_dir() {
        collect(&global, &mut files);
    }
    let project = cwd.join(".claude").join("skills");
    if project.is_dir() && project != global {
        collect(&project, &mut files);
    }
    files.sort();
    let mut map: BTreeMap<String, Skill> = BTreeMap::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let parsed = frontmatter::parse(&text);
        let dir_name = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("skill")
            .to_string();
        let name = parsed
            .fields
            .get("name")
            .filter(|n| !n.trim().is_empty())
            .cloned()
            .unwrap_or(dir_name);
        let skill = Skill {
            description: parsed.fields.get("description").cloned().unwrap_or_default(),
            body: parsed.body,
            name: name.clone(),
            path,
        };
        map.insert(name, skill);
    }
    map.into_values().collect()
}

/// Find a skill by name (case-insensitive).
pub fn find_skill<'a>(skills: &'a [Skill], name: &str) -> Option<&'a Skill> {
    skills.iter().find(|skill| skill.name.eq_ignore_ascii_case(name.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-skill-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_skill_with_frontmatter_and_override() {
        let dir = tmp("load");
        let cwd = dir.join("p");
        let cfg = dir.join("c");
        std::fs::create_dir_all(cfg.join("skills/deploy")).unwrap();
        std::fs::create_dir_all(cwd.join(".claude/skills/deploy")).unwrap();
        std::fs::create_dir_all(cfg.join("skills/notes")).unwrap();
        std::fs::write(
            cfg.join("skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: global deploy\n---\nsteps for deploy",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".claude/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: project deploy\n---\nproject deploy steps",
        )
        .unwrap();
        std::fs::write(cfg.join("skills/notes/SKILL.md"), "no frontmatter skill body").unwrap();
        let skills = load_skills(&cwd, &cfg);
        assert_eq!(skills.len(), 2);
        let deploy = find_skill(&skills, "deploy").unwrap();
        assert_eq!(deploy.description, "project deploy");
        assert_eq!(deploy.body, "project deploy steps");
        let notes = find_skill(&skills, "notes").unwrap();
        assert!(notes.description.is_empty());
        assert!(find_skill(&skills, "missing").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
