//! Project memory: the `CLAUDE.md` hierarchy and `@import` expansion.
//!
//! Load order: the global `<config>/CLAUDE.md` first, then for every directory
//! from the filesystem root down to the working directory: `CLAUDE.md`,
//! `.claude/CLAUDE.md` and `CLAUDE.local.md` when present. Files are
//! concatenated in that order and any `@path` reference outside a fenced code
//! block is replaced with the referenced file's (recursively expanded) text.
//! Imports are limited to depth 5 and cycles are skipped.

use regex::Regex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Maximum nesting depth for `@import` expansion.
pub const MAX_IMPORT_DEPTH: usize = 5;

/// Collected memory for a working directory.
#[derive(Debug, Clone, Default)]
pub struct Memory {
    /// Files that contributed text, in load order.
    pub files: Vec<PathBuf>,
    /// Concatenated, import-expanded memory text.
    pub text: String,
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Candidate memory files for `cwd`, deduplicated, in load order.
pub fn memory_files(cwd: &Path, config_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let push = |path: PathBuf, files: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>| {
        if !path.is_file() {
            return;
        }
        let key = canonical(&path);
        if seen.insert(key) {
            files.push(path);
        }
    };

    push(config_dir.join("CLAUDE.md"), &mut files, &mut seen);

    let mut chain: Vec<PathBuf> = cwd.ancestors().map(|p| p.to_path_buf()).collect();
    chain.reverse();
    for dir in chain {
        push(dir.join("CLAUDE.md"), &mut files, &mut seen);
        push(dir.join(".claude").join("CLAUDE.md"), &mut files, &mut seen);
        push(dir.join("CLAUDE.local.md"), &mut files, &mut seen);
    }
    files
}

fn resolve_import(token: &str, base_dir: &Path, home: &Path) -> Option<PathBuf> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return None;
    }
    let candidate = if let Some(rest) = trimmed.strip_prefix("~/") {
        home.join(rest)
    } else if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        base_dir.join(trimmed)
    };
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

fn trim_token(raw: &str) -> &str {
    raw.trim_end_matches(|c: char| ".,;:)]}\"'".contains(c))
}

/// Expand `@imports` in one document. `seen` guards against cycles.
pub fn expand_imports(path: &Path, text: &str, home: &Path, depth: usize, seen: &mut HashSet<PathBuf>) -> String {
    if depth >= MAX_IMPORT_DEPTH {
        return text.to_string();
    }
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let re = Regex::new(r"(^|[\s(])@([^\s()]+)").expect("import regex is valid");
    let mut out = String::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_fence || !line.contains('@') {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let expanded = re.replace_all(line, |caps: &regex::Captures| {
            let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            let token = trim_token(raw);
            let suffix = &raw[token.len()..];
            match resolve_import(token, base_dir, home) {
                Some(target) => {
                    let key = canonical(&target);
                    if !seen.insert(key) {
                        return format!("{lead}@{raw}");
                    }
                    match std::fs::read_to_string(&target) {
                        Ok(content) => {
                            let expanded = expand_imports(&target, &content, home, depth + 1, seen);
                            format!(
                                "{lead}<!-- imported from {} -->\n{}\n{suffix}",
                                target.display(),
                                expanded.trim_end()
                            )
                        }
                        Err(_) => format!("{lead}@{raw}"),
                    }
                }
                None => format!("{lead}@{raw}"),
            }
        });
        out.push_str(&expanded);
        out.push('\n');
    }
    out
}

/// Collect and expand all memory files for `cwd`.
pub fn collect_memory(cwd: &Path, config_dir: &Path) -> Memory {
    let home = config_dir.parent().unwrap_or_else(|| Path::new("/"));
    let mut files = memory_files(cwd, config_dir);
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut text = String::new();
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in files.drain(..) {
        seen.insert(canonical(&path));
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let expanded = expand_imports(&path, &content, home, 1, &mut seen);
        if expanded.trim().is_empty() {
            continue;
        }
        text.push_str(&format!(
            "\n<!-- memory: {} -->\n{}\n",
            path.display(),
            expanded.trim_end()
        ));
        kept.push(path);
    }
    Memory { files: kept, text }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-mem-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hierarchy_order_and_imports() {
        let root = tmp("hier");
        let home = root.join("home");
        let cfg = home.join(".claude");
        let proj = home.join("work/app");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(proj.join("src/deep")).unwrap();
        std::fs::write(cfg.join("CLAUDE.md"), "GLOBAL RULE").unwrap();
        std::fs::write(home.join("work/CLAUDE.md"), "WORK RULE").unwrap();
        std::fs::write(proj.join("CLAUDE.md"), "PROJECT RULE\nSee @notes.md for details").unwrap();
        std::fs::write(proj.join("notes.md"), "NOTE BODY").unwrap();
        std::fs::write(proj.join("CLAUDE.local.md"), "LOCAL RULE").unwrap();
        std::fs::write(proj.join("src/deep/CLAUDE.md"), "DEEP RULE").unwrap();
        let mem = collect_memory(&proj.join("src/deep"), &cfg);
        let idx = |needle: &str| {
            mem.text
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle} in {}", mem.text))
        };
        assert!(idx("GLOBAL RULE") < idx("WORK RULE"));
        assert!(idx("WORK RULE") < idx("PROJECT RULE"));
        assert!(idx("PROJECT RULE") < idx("LOCAL RULE"));
        assert!(idx("LOCAL RULE") < idx("DEEP RULE"));
        assert!(mem.text.contains("NOTE BODY"));
        assert!(mem.text.contains("imported from"));
        assert!(mem.files.len() >= 5);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn imports_skip_fences_cycles_and_missing() {
        let root = tmp("imports");
        std::fs::create_dir_all(&root).unwrap();
        let a = root.join("a.md");
        let b = root.join("b.md");
        std::fs::write(&a, "top\n```\n@b.md\n```\nreal: @b.md and email x@y.com\n@missing.md").unwrap();
        std::fs::write(&b, "B CONTENT\n@a.md").unwrap();
        let mut seen = HashSet::new();
        seen.insert(canonical(&a));
        let out = expand_imports(&a, &std::fs::read_to_string(&a).unwrap(), &root, 1, &mut seen);
        assert!(out.contains("```\n@b.md\n```"));
        assert!(out.contains("B CONTENT"));
        assert!(out.contains("email x@y.com"));
        assert!(out.contains("@missing.md"));
        // The cycle back to a.md was not expanded again.
        assert_eq!(out.matches("B CONTENT").count(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
