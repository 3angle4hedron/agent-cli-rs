//! Custom slash commands loaded from markdown files.
//!
//! Locations: `<config>/commands/**/*.md` and `<cwd>/.claude/commands/**/*.md`.
//! A filename becomes the command name; subdirectories become namespaces with
//! `:` (`git/push.md` is `/git:push`). Frontmatter may set `description`,
//! `argument-hint`, `allowed-tools`, `model` and `disable-model-invocation`.
//! `$ARGUMENTS` and `$1`..`$9` in the body are replaced when the command runs.
//! A project command with the same name replaces the global one.

use crate::frontmatter;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A parsed custom slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// Command name without the leading slash (`git:push`).
    pub name: String,
    /// One-line description shown in /help.
    pub description: String,
    /// Hint for the argument syntax.
    pub argument_hint: Option<String>,
    /// Tools the command is allowed to use, when listed.
    pub allowed_tools: Vec<String>,
    /// Model override for the command.
    pub model: Option<String>,
    /// True when the command is purely local and should not call the model.
    pub disable_model_invocation: bool,
    /// Template body.
    pub body: String,
    /// File it was read from.
    pub source: PathBuf,
}

impl Command {
    /// Parse a command file's text.
    pub fn parse(name: &str, text: &str, source: PathBuf) -> Command {
        let parsed = frontmatter::parse(text);
        let description = parsed.fields.get("description").cloned().unwrap_or_default();
        let argument_hint = parsed.fields.get("argument-hint").cloned();
        let allowed_tools = parsed
            .fields
            .get("allowed-tools")
            .map(|value| frontmatter::split_list(value))
            .unwrap_or_default();
        let model = parsed.fields.get("model").cloned().filter(|m| !m.is_empty());
        let disable_model_invocation = parsed
            .fields
            .get("disable-model-invocation")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        Command {
            name: name.to_string(),
            description,
            argument_hint,
            allowed_tools,
            model,
            disable_model_invocation,
            body: parsed.body,
            source,
        }
    }

    /// Expand `$ARGUMENTS` and `$1`..`$9` in the body with the given argument string.
    pub fn expand(&self, args: &str) -> String {
        let words: Vec<&str> = args.split_whitespace().collect();
        let mut out = self.body.replace("$ARGUMENTS", args.trim());
        for index in 1..=9usize {
            let value = words.get(index - 1).copied().unwrap_or("");
            out = out.replace(&format!("${index}"), value);
        }
        out
    }

    /// Slash form, e.g. `/commit`.
    pub fn slash(&self) -> String {
        format!("/{}", self.name)
    }

    /// Tool names from `allowed-tools` without rule specs (`Bash(git:*)` ->
    /// `Bash`), or `None` when the command does not restrict tools.
    pub fn allowed_tool_names(&self) -> Option<Vec<String>> {
        if self.allowed_tools.is_empty() {
            return None;
        }
        Some(
            self.allowed_tools
                .iter()
                .map(|item| match item.find('(') {
                    Some(index) => item[..index].trim().to_string(),
                    None => item.trim().to_string(),
                })
                .filter(|name| !name.is_empty())
                .collect(),
        )
    }

    /// Expand the command for a run, carrying its frontmatter enforcement:
    /// `model` overrides the model and `allowed-tools` restricts the tool set
    /// for this turn.
    pub fn expansion(&self, args: &str) -> Expansion {
        Expansion {
            prompt: self.expand(args),
            model: self.model.clone(),
            allowed_tools: self.allowed_tool_names(),
            source: Some(self.slash()),
        }
    }
}

/// What a slash command or skill expands to, including the frontmatter
/// overrides that apply to the turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expansion {
    /// Prompt text sent to the model.
    pub prompt: String,
    /// Model override from `model:` frontmatter.
    pub model: Option<String>,
    /// Tool restriction from `allowed-tools:` frontmatter (names only).
    pub allowed_tools: Option<Vec<String>>,
    /// Command that produced it (`/fix`), for notes.
    pub source: Option<String>,
}

fn collect(dir: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) {
    let walker = walkdir::WalkDir::new(dir).max_depth(6).into_iter();
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in walker.flatten() {
        if entry.file_type().is_file() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md") {
                files.push(path.to_path_buf());
            }
        }
    }
    files.sort();
    for path in files {
        let rel = path.strip_prefix(base).unwrap_or(&path);
        let mut name = rel.to_string_lossy().replace('\\', "/");
        if let Some(stem) = name.strip_suffix(".md") {
            name = stem.to_string();
        }
        let name = name.replace('/', ":");
        out.push((name, path));
    }
}

/// Load commands from the global and project directories; project wins.
pub fn load_commands(cwd: &Path, config_dir: &Path) -> Vec<Command> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let global = config_dir.join("commands");
    if global.is_dir() {
        collect(&global, &global, &mut found);
    }
    let project = cwd.join(".claude").join("commands");
    if project.is_dir() && project != global {
        collect(&project, &project, &mut found);
    }
    let mut map: BTreeMap<String, Command> = BTreeMap::new();
    for (name, path) in found {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        map.insert(name.clone(), Command::parse(&name, &text, path));
    }
    map.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-cmd-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_frontmatter_and_expands_arguments() {
        let cmd = Command::parse(
            "fix",
            "---\ndescription: Fix an issue\nargument-hint: <file> <issue>\nallowed-tools: Read, Edit\nmodel: haiku\n---\nFix $1 for issue $2. All: $ARGUMENTS\n",
            PathBuf::from("/x/fix.md"),
        );
        assert_eq!(cmd.description, "Fix an issue");
        assert_eq!(cmd.argument_hint.as_deref(), Some("<file> <issue>"));
        assert_eq!(cmd.allowed_tools, vec!["Read", "Edit"]);
        assert_eq!(cmd.model.as_deref(), Some("haiku"));
        assert!(!cmd.disable_model_invocation);
        assert_eq!(cmd.expand("src/a.rs 42"), "Fix src/a.rs for issue 42. All: src/a.rs 42");
        assert_eq!(cmd.slash(), "/fix");
        assert_eq!(
            cmd.allowed_tool_names(),
            Some(vec!["Read".to_string(), "Edit".to_string()])
        );
        let expansion = cmd.expansion("src/a.rs 42");
        assert_eq!(expansion.prompt, "Fix src/a.rs for issue 42. All: src/a.rs 42");
        assert_eq!(expansion.model.as_deref(), Some("haiku"));
        assert_eq!(
            expansion.allowed_tools,
            Some(vec!["Read".to_string(), "Edit".to_string()])
        );
        assert_eq!(expansion.source.as_deref(), Some("/fix"));

        let plain = Command::parse("plain", "no frontmatter", PathBuf::from("/x/plain.md"));
        assert_eq!(plain.allowed_tool_names(), None);
        let plain_expansion = plain.expansion("x");
        assert_eq!(plain_expansion.model, None);
        assert_eq!(plain_expansion.allowed_tools, None);
    }

    #[test]
    fn namespaced_and_project_override() {
        let dir = tmp("ns");
        let cwd = dir.join("proj");
        let global = dir.join("cfg");
        std::fs::create_dir_all(global.join("commands/git")).unwrap();
        std::fs::create_dir_all(cwd.join(".claude/commands")).unwrap();
        std::fs::write(global.join("commands/git/push.md"), "push body $ARGUMENTS").unwrap();
        std::fs::write(global.join("commands/review.md"), "global review").unwrap();
        std::fs::write(
            cwd.join(".claude/commands/review.md"),
            "---\ndescription: project review\ndisable-model-invocation: true\n---\nproject review",
        )
        .unwrap();
        let cmds = load_commands(&cwd, &global);
        let names: Vec<&str> = cmds.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["git:push", "review"]);
        let review = cmds.iter().find(|c| c.name == "review").unwrap();
        assert_eq!(review.description, "project review");
        assert!(review.disable_model_invocation);
        assert_eq!(review.body, "project review");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
