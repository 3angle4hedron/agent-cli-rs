//! Output styles: how the assistant should answer.
//!
//! Three built-in styles ship with their own prompt text written for this
//! project (`default`, `explanatory`, `concise`). Custom styles are markdown
//! files in `<config dir>/output-styles/*.md` or
//! `<cwd>/.claude/output-styles/*.md`; frontmatter may set `name`,
//! `description` and `keep-coding-instructions`.
//!
//! A built-in style and a custom style with `keep-coding-instructions: true`
//! add their text to the core prompt under an "Output style" heading. A custom
//! style without that flag replaces the core prompt (its body becomes the
//! behavioural prompt, the session sections are still appended). Selection:
//! `--output-style <name>`, then `settings.outputStyle`, then `default`.

use crate::frontmatter;
use std::path::{Path, PathBuf};

/// One resolved output style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputStyle {
    /// Style name (`default`, `explanatory`, `concise`, or a custom name).
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Prompt text; empty for `default`.
    pub prompt: String,
    /// When true the style text is appended to the core prompt; when false it
    /// replaces the core prompt.
    pub keep_core: bool,
    /// True for built-in styles.
    pub builtin: bool,
    /// Source file for custom styles.
    pub source: Option<PathBuf>,
}

/// Names of the built-in styles.
pub const BUILTIN_NAMES: [&str; 3] = ["default", "explanatory", "concise"];

const EXPLANATORY_PROMPT: &str = "\
Explain your work as you go. Before each tool call, say briefly why you are making it. After a
tool result, say what it showed and what you will do next. When you finish, give a compact recap
of the main decisions and trade-offs behind the result. Keep the explanation plain and tied to
what actually happened; no praise, no filler.";

const CONCISE_PROMPT: &str = "\
Answer in the fewest words that still carry the result. Lead with the outcome, then only the
details the user needs to act on. Skip preamble, restated steps and closings. Use a short list
only when it prevents ambiguity. Never claim anything you did not observe in tool output.";

/// Built-in style by name.
pub fn builtin(name: &str) -> Option<OutputStyle> {
    match name.trim().to_ascii_lowercase().as_str() {
        "default" => Some(OutputStyle {
            name: "default".to_string(),
            description: "Standard coding answers".to_string(),
            prompt: String::new(),
            keep_core: true,
            builtin: true,
            source: None,
        }),
        "explanatory" => Some(OutputStyle {
            name: "explanatory".to_string(),
            description: "Explains the reasoning behind each step".to_string(),
            prompt: EXPLANATORY_PROMPT.to_string(),
            keep_core: true,
            builtin: true,
            source: None,
        }),
        "concise" => Some(OutputStyle {
            name: "concise".to_string(),
            description: "Shortest answer that carries the result".to_string(),
            prompt: CONCISE_PROMPT.to_string(),
            keep_core: true,
            builtin: true,
            source: None,
        }),
        _ => None,
    }
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

fn parse_style(name: &str, text: &str, path: PathBuf) -> OutputStyle {
    let parsed = frontmatter::parse(text);
    let style_name = parsed
        .fields
        .get("name")
        .filter(|n| !n.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| name.to_string());
    let description = parsed
        .fields
        .get("description")
        .cloned()
        .unwrap_or_else(|| format!("Custom {style_name} output style"));
    let keep_core = parsed
        .fields
        .get("keep-coding-instructions")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"))
        .unwrap_or(false);
    OutputStyle {
        name: style_name,
        description,
        prompt: parsed.body.trim().to_string(),
        keep_core,
        builtin: false,
        source: Some(path),
    }
}

/// Load custom styles from the global and project directories; project wins.
pub fn load_custom(cwd: &Path, config_dir: &Path) -> Vec<OutputStyle> {
    let mut files: Vec<PathBuf> = Vec::new();
    let global = config_dir.join("output-styles");
    collect(&global, &mut files);
    let project = cwd.join(".claude").join("output-styles");
    if project != global {
        collect(&project, &mut files);
    }
    files.sort();
    let mut styles: Vec<OutputStyle> = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("style").to_string();
        let style = parse_style(&stem, &text, path);
        if let Some(existing) = styles.iter_mut().find(|s| s.name.eq_ignore_ascii_case(&style.name)) {
            *existing = style;
        } else {
            styles.push(style);
        }
    }
    styles
}

/// Every style name available to this project.
pub fn available(cwd: &Path, config_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = BUILTIN_NAMES.iter().map(|n| n.to_string()).collect();
    for style in load_custom(cwd, config_dir) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&style.name)) {
            names.push(style.name);
        }
    }
    names
}

/// Resolve a style name. Unknown names are an error listing the available
/// styles.
pub fn resolve(name: Option<&str>, cwd: &Path, config_dir: &Path) -> Result<OutputStyle, String> {
    let wanted = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or("default");
    let custom = load_custom(cwd, config_dir);
    if let Some(style) = custom.into_iter().find(|s| s.name.eq_ignore_ascii_case(wanted)) {
        return Ok(style);
    }
    if let Some(style) = builtin(wanted) {
        return Ok(style);
    }
    Err(format!(
        "unknown output style '{wanted}'; available: {}",
        available(cwd, config_dir).join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-style-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn builtins_and_default_resolution() {
        let dir = tmp("builtin");
        let default = resolve(None, &dir, &dir.join(".claude")).unwrap();
        assert_eq!(default.name, "default");
        assert!(default.prompt.is_empty());
        assert!(default.keep_core);
        let concise = resolve(Some("concise"), &dir, &dir.join(".claude")).unwrap();
        assert!(concise.prompt.contains("fewest words"));
        let explanatory = resolve(Some("explanatory"), &dir, &dir.join(".claude")).unwrap();
        assert!(explanatory.prompt.contains("Explain your work"));
        let err = resolve(Some("loud"), &dir, &dir.join(".claude")).unwrap_err();
        assert!(err.contains("unknown output style 'loud'"));
        assert!(err.contains("concise"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_styles_load_with_project_override() {
        let dir = tmp("custom");
        let cwd = dir.join("proj");
        let cfg = dir.join("cfg");
        std::fs::create_dir_all(cfg.join("output-styles")).unwrap();
        std::fs::create_dir_all(cwd.join(".claude/output-styles")).unwrap();
        std::fs::write(
            cfg.join("output-styles/brief.md"),
            "---\ndescription: global brief\n---\nBe brief globally.\n",
        )
        .unwrap();
        std::fs::write(
            cwd.join(".claude/output-styles/brief.md"),
            "---\nname: brief\ndescription: project brief\nkeep-coding-instructions: true\n---\nBe brief locally.\n",
        )
        .unwrap();
        std::fs::write(
            cfg.join("output-styles/poet.md"),
            "---\nname: poet\n---\nAnswer only in verse.\n",
        )
        .unwrap();
        let names = available(&cwd, &cfg);
        assert_eq!(names, vec!["default", "explanatory", "concise", "brief", "poet"]);
        let brief = resolve(Some("brief"), &cwd, &cfg).unwrap();
        assert_eq!(brief.description, "project brief");
        assert_eq!(brief.prompt, "Be brief locally.");
        assert!(brief.keep_core);
        assert!(!brief.builtin);
        let poet = resolve(Some("poet"), &cwd, &cfg).unwrap();
        assert!(!poet.keep_core);
        assert_eq!(poet.prompt, "Answer only in verse.");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
