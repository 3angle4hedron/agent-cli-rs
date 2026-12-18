//! Settings loading and merging.
//!
//! Reads `~/.claude/settings.json` (or `$CLAUDE_CONFIG_DIR/settings.json`) and
//! the project `<cwd>/.claude/settings.json`, then merges them: the project
//! wins on scalars, permission rule lists are concatenated (global first) and
//! hook matchers for the same event are joined.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Home directory from `HOME` (or `USERPROFILE` on Windows).
pub fn home_dir() -> Result<PathBuf, String> {
    for key in ["HOME", "USERPROFILE"] {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                return Ok(PathBuf::from(value));
            }
        }
    }
    Err("cannot find the home directory: set HOME".to_string())
}

/// Claude Code config directory: `$CLAUDE_CONFIG_DIR` or `<home>/.claude`.
pub fn claude_config_dir(home: &Path) -> PathBuf {
    match std::env::var("CLAUDE_CONFIG_DIR") {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => home.join(".claude"),
    }
}

/// Root of this tool's own state: `$CLAUDE_CODE_RS_HOME` or `<home>/.claude-code-rs`.
pub fn session_root(home: &Path) -> PathBuf {
    match std::env::var("CLAUDE_CODE_RS_HOME") {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => home.join(".claude-code-rs"),
    }
}

/// Permission-related settings under the `permissions` key.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct PermissionsConfig {
    /// Default permission mode when `--permission-mode` is absent.
    #[serde(default, rename = "defaultMode")]
    pub default_mode: Option<String>,
    /// Rules that allow a tool call without asking.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Rules that always deny a tool call.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Extra directories the tool may touch. Kept for compatibility; paths in
    /// allow rules are matched as written.
    #[serde(default, rename = "additionalDirectories")]
    pub additional_directories: Vec<String>,
}

/// One command hook definition inside a matcher group.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct HookDef {
    /// Hook kind; only `command` is executed.
    #[serde(rename = "type", default = "default_hook_type")]
    pub kind: String,
    /// Shell command line.
    #[serde(default)]
    pub command: String,
    /// Timeout in seconds.
    #[serde(default)]
    pub timeout: Option<u64>,
}

fn default_hook_type() -> String {
    "command".to_string()
}

/// A matcher group: an optional tool-name regex plus the hooks to run.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct HookMatcher {
    /// Regex matched against the tool name. Empty or absent matches every tool.
    #[serde(default)]
    pub matcher: Option<String>,
    /// Hooks run in order when the matcher matches.
    #[serde(default)]
    pub hooks: Vec<HookDef>,
}

/// Merged settings from the user and project files.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Settings {
    /// Default model id or alias.
    #[serde(default)]
    pub model: Option<String>,
    /// Output style name (`default`, `explanatory`, `concise`, or a custom style).
    #[serde(default, rename = "outputStyle")]
    pub output_style: Option<String>,
    /// Extended thinking budget in tokens (absent or 0 = off).
    #[serde(default, rename = "thinkingBudget")]
    pub thinking_budget: Option<u32>,
    /// Permission settings.
    #[serde(default)]
    pub permissions: PermissionsConfig,
    /// Command hooks keyed by event name (PreToolUse, PostToolUse, Notification).
    #[serde(default)]
    pub hooks: HashMap<String, Vec<HookMatcher>>,
    /// Top-level keys this struct does not model, kept so nothing is lost.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Settings {
    /// Read one settings file. A missing file is an empty `Settings`; invalid
    /// JSON is an error naming the file.
    pub fn load_file(path: &Path) -> Result<Settings, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str::<Settings>(&text)
                .map_err(|err| format!("invalid JSON in {}: {err}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
            Err(err) => Err(format!("cannot read {}: {err}", path.display())),
        }
    }

    /// Merge `project` on top of `global`.
    pub fn merge(global: Settings, project: Settings) -> Settings {
        let mut permissions = PermissionsConfig {
            default_mode: project.permissions.default_mode.or(global.permissions.default_mode),
            allow: global.permissions.allow.clone(),
            deny: global.permissions.deny.clone(),
            additional_directories: global.permissions.additional_directories.clone(),
        };
        permissions.allow.extend(project.permissions.allow.iter().cloned());
        permissions.deny.extend(project.permissions.deny.iter().cloned());
        permissions
            .additional_directories
            .extend(project.permissions.additional_directories.iter().cloned());

        let mut hooks = global.hooks;
        for (event, mut matchers) in project.hooks {
            let entry = hooks.entry(event).or_default();
            entry.append(&mut matchers);
        }

        let mut extra = global.extra;
        for (key, value) in project.extra {
            extra.insert(key, value);
        }

        Settings {
            model: project.model.or(global.model),
            output_style: project.output_style.or(global.output_style),
            thinking_budget: project.thinking_budget.or(global.thinking_budget),
            permissions,
            hooks,
            extra,
        }
    }

    /// Load the global and project settings for `project_dir` and merge them.
    /// When the project file is the same path as the global file it is read once.
    pub fn load_merged(project_dir: &Path, config_dir: &Path) -> Result<Settings, String> {
        let global_path = config_dir.join("settings.json");
        let project_path = project_dir.join(".claude").join("settings.json");
        let global = Settings::load_file(&global_path)?;
        if project_path == global_path {
            return Ok(global);
        }
        let project = Settings::load_file(&project_path)?;
        Ok(Settings::merge(global, project))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-config-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_permissions_and_hooks() {
        let dir = tmp("parse");
        let cfg = dir.join(".claude");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("settings.json"),
            r#"{
                "model": "sonnet",
                "permissions": {"defaultMode": "plan", "allow": ["Bash(git:*)"], "deny": ["Read(~/.ssh/*)"]},
                "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "echo hi", "timeout": 3}]}]},
                "theme": "dark"
            }"#,
        )
        .unwrap();
        let s = Settings::load_merged(&dir, &cfg).unwrap();
        assert_eq!(s.model.as_deref(), Some("sonnet"));
        assert_eq!(s.permissions.default_mode.as_deref(), Some("plan"));
        assert_eq!(s.permissions.allow, vec!["Bash(git:*)".to_string()]);
        assert_eq!(s.permissions.deny, vec!["Read(~/.ssh/*)".to_string()]);
        assert_eq!(s.hooks["PreToolUse"].len(), 1);
        assert_eq!(s.hooks["PreToolUse"][0].hooks[0].command, "echo hi");
        assert_eq!(s.hooks["PreToolUse"][0].hooks[0].timeout, Some(3));
        assert_eq!(s.extra["theme"], "dark");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_empty_and_bad_json_is_error() {
        let dir = tmp("bad");
        assert!(Settings::load_file(&dir.join("nope.json")).unwrap().model.is_none());
        std::fs::write(dir.join("settings.json"), "{not json").unwrap();
        let err = Settings::load_file(&dir.join("settings.json")).unwrap_err();
        assert!(err.contains("invalid JSON"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_wins_scalars_and_concatenates_rules() {
        let global: Settings = serde_json::from_str(
            r#"{"model":"opus","permissions":{"defaultMode":"default","allow":["Bash(git:*)"],"deny":["Bash(rm:*)"]},"hooks":{"PreToolUse":[{"hooks":[{"command":"g"}]}]}}"#,
        )
        .unwrap();
        let project: Settings = serde_json::from_str(
            r#"{"permissions":{"allow":["Read(~/x)"],"deny":["Write(/etc/*)"]},"hooks":{"PreToolUse":[{"matcher":"Edit","hooks":[{"command":"p"}]}],"Notification":[{"hooks":[{"command":"n"}]}]}}"#,
        )
        .unwrap();
        let merged = Settings::merge(global, project);
        assert_eq!(merged.model.as_deref(), Some("opus"));
        assert_eq!(merged.permissions.default_mode.as_deref(), Some("default"));
        assert_eq!(
            merged.permissions.allow,
            vec!["Bash(git:*)".to_string(), "Read(~/x)".to_string()]
        );
        assert_eq!(merged.permissions.deny.len(), 2);
        assert_eq!(merged.hooks["PreToolUse"].len(), 2);
        assert_eq!(merged.hooks["PreToolUse"][0].hooks[0].command, "g");
        assert_eq!(merged.hooks["Notification"].len(), 1);
    }
}
