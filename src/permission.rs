//! Permission modes and allow/deny rules.
//!
//! Rule syntax: `Tool` matches every call of that tool, `Tool(spec)` matches a
//! tool-specific target:
//!
//! - `Bash(git:*)` — command prefix match (`git status` and `git:` pass;
//!   `gitk` does not). `Bash(ls -la)` — exact command match.
//! - `Read(~/secrets/*)`, `Edit(/tmp/**)`, `Write(notes.md)` — path match with
//!   `~` expansion and glob support; a spec with no wildcard matches the path
//!   itself and anything under it.
//! - `WebFetch(domain:example.com)` — host match.
//!
//! Deny rules win over allow rules; allow rules win over the mode default.

use crate::config::PermissionsConfig;
use clap::ValueEnum;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

/// Permission mode for tool calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "camelCase")]
pub enum PermissionMode {
    /// Ask for edits and shell commands, allow read-only tools.
    Default,
    /// Read-only: plan, never modify.
    Plan,
    /// Auto-accept file edits; ask for shell commands.
    AcceptEdits,
    /// Allow everything that is not explicitly denied.
    BypassPermissions,
}

impl PermissionMode {
    /// All modes, in a stable display order.
    pub fn all() -> &'static [PermissionMode] {
        &[
            PermissionMode::Default,
            PermissionMode::Plan,
            PermissionMode::AcceptEdits,
            PermissionMode::BypassPermissions,
        ]
    }

    /// Canonical name, as accepted on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionMode::Default => "default",
            PermissionMode::Plan => "plan",
            PermissionMode::AcceptEdits => "acceptEdits",
            PermissionMode::BypassPermissions => "bypassPermissions",
        }
    }

    /// Parse a mode name; unknown names are an error.
    pub fn parse(text: &str) -> Result<PermissionMode, String> {
        for mode in PermissionMode::all() {
            if mode.as_str() == text.trim() {
                return Ok(*mode);
            }
        }
        Err(format!(
            "unknown permission mode '{text}': expected default, plan, acceptEdits or bypassPermissions"
        ))
    }
}

impl std::fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        PermissionMode::parse(s)
    }
}

/// How dangerous a tool is, for the mode defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    /// Reads state only; safe to run in plan mode and without asking.
    ReadOnly,
    /// Modifies files.
    Edit,
    /// Runs a shell command.
    Execute,
}

/// Classify a tool by name. Unknown tools (including MCP tools) are treated as
/// `Execute` so they ask unless an allow rule names them.
pub fn tool_kind(tool: &str) -> ToolKind {
    match tool {
        "Read" | "Glob" | "Grep" | "LS" | "TodoWrite" | "Task" | "WebFetch" | "WebSearch" | "Skill" | "TaskList"
        | "TaskOutput" => ToolKind::ReadOnly,
        "Write" | "Edit" | "MultiEdit" => ToolKind::Edit,
        _ => ToolKind::Execute,
    }
}

/// One parsed permission rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Tool name the rule applies to.
    pub tool: String,
    /// Optional spec inside parentheses.
    pub spec: Option<String>,
}

impl Rule {
    /// Text form of the rule, e.g. `Bash(git:*)`.
    pub fn label(&self) -> String {
        match &self.spec {
            Some(spec) => format!("{}({})", self.tool, spec),
            None => self.tool.clone(),
        }
    }

    /// Parse `Tool` or `Tool(spec)`. The tool name must be non-empty.
    pub fn parse(text: &str) -> Result<Rule, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("empty permission rule".to_string());
        }
        match text.find('(') {
            Some(open) if text.ends_with(')') => {
                let tool = text[..open].trim();
                let spec = text[open + 1..text.len() - 1].trim();
                if tool.is_empty() {
                    return Err(format!("permission rule '{text}' has no tool name"));
                }
                if spec.is_empty() {
                    Ok(Rule {
                        tool: tool.to_string(),
                        spec: None,
                    })
                } else {
                    Ok(Rule {
                        tool: tool.to_string(),
                        spec: Some(spec.to_string()),
                    })
                }
            }
            Some(_) => Err(format!("permission rule '{text}' is missing a closing ')'")),
            None => {
                if text.chars().any(char::is_whitespace) {
                    return Err(format!("permission rule '{text}' is not a tool name"));
                }
                Ok(Rule {
                    tool: text.to_string(),
                    spec: None,
                })
            }
        }
    }

    /// True when this rule matches a tool call.
    ///
    /// `target` is the tool-specific string: the command for Bash, the path
    /// for file tools, the host for WebFetch, empty otherwise.
    pub fn matches(&self, tool: &str, target: &str, cwd: &Path, home: &Path) -> bool {
        let mcp_prefix_match = self.tool.starts_with(crate::mcp::TOOL_PREFIX)
            && tool != self.tool
            && tool.starts_with(&format!("{}__", self.tool));
        if !self.tool.eq_ignore_ascii_case(tool) && self.tool != "*" && !mcp_prefix_match {
            return false;
        }
        let Some(spec) = &self.spec else {
            return true;
        };
        match tool {
            "Bash" => matches_shell(spec, target),
            "WebFetch" => matches_host(spec, target),
            _ => matches_path(spec, target, cwd, home),
        }
    }
}

/// Shell rule: `prefix:*` matches commands starting with `prefix`; anything
/// else must equal the command exactly.
pub fn matches_shell(spec: &str, command: &str) -> bool {
    let command = command.trim();
    let spec = spec.trim();
    match spec.strip_suffix(":*") {
        Some(prefix) => {
            let Some(rest) = command.strip_prefix(prefix) else {
                return false;
            };
            rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') || rest.starts_with(':')
        }
        None => command == spec,
    }
}

/// Host rule: `domain:example.com` (or plain `example.com`) matches the host
/// itself and its subdomains.
pub fn matches_host(spec: &str, host: &str) -> bool {
    let wanted = spec.trim().strip_prefix("domain:").unwrap_or(spec.trim());
    let host = host.trim().to_ascii_lowercase();
    let wanted = wanted.to_ascii_lowercase();
    host == wanted || host.ends_with(&format!(".{wanted}"))
}

/// Expand `~`, resolve relative specs against `cwd`, and normalise `.`/`..`.
pub fn expand_spec(spec: &str, cwd: &Path, home: &Path) -> PathBuf {
    let trimmed = spec.trim();
    let raw = if trimmed == "~" {
        home.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home.join(rest)
    } else if let Some(rest) = trimmed.strip_prefix("//") {
        PathBuf::from(format!("/{rest}"))
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_absolute() {
            p
        } else {
            cwd.join(p)
        }
    };
    normalize(&raw)
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn has_glob_chars(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[') || s.contains('{')
}

/// Path rule: tilde expansion, glob support, or prefix match for plain paths.
pub fn matches_path(spec: &str, target: &str, cwd: &Path, home: &Path) -> bool {
    if target.is_empty() {
        return false;
    }
    let expanded = expand_spec(spec, cwd, home);
    let target_path = expand_spec(target, cwd, home);
    let spec_str = spec.trim();

    if !has_glob_chars(spec_str) {
        return target_path == expanded || target_path.starts_with(&expanded);
    }
    let Some(pattern) = expanded.to_str() else {
        return false;
    };
    // Glob patterns use `/` as separator; normalise Windows `\` separators so
    // `literal_separator` and the `/**` suffix check behave the same on both platforms.
    let pattern = pattern.replace(std::path::MAIN_SEPARATOR, "/");
    let target_str = target_path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
    let Ok(glob) = globset::GlobBuilder::new(&pattern).literal_separator(true).build() else {
        return false;
    };
    let matcher = glob.compile_matcher();
    if matcher.is_match(&target_str) {
        return true;
    }
    // `dir/**` should also match `dir` itself.
    if let Some(stripped) = pattern.strip_suffix("/**").or_else(|| pattern.strip_suffix("\\**")) {
        if target_path == Path::new(stripped) {
            return true;
        }
    }
    false
}

/// Parsed allow and deny rule lists.
#[derive(Debug, Clone, Default)]
pub struct Rules {
    /// Allow rules, in order.
    pub allow: Vec<Rule>,
    /// Deny rules, in order.
    pub deny: Vec<Rule>,
    /// Rule strings that failed to parse; reported by doctor.
    pub invalid: Vec<String>,
}

impl Rules {
    /// Build from settings; unparseable rules are skipped and recorded.
    pub fn from_config(config: &PermissionsConfig) -> Rules {
        let mut rules = Rules::default();
        for text in &config.allow {
            match Rule::parse(text) {
                Ok(rule) => rules.allow.push(rule),
                Err(_) => rules.invalid.push(text.clone()),
            }
        }
        for text in &config.deny {
            match Rule::parse(text) {
                Ok(rule) => rules.deny.push(rule),
                Err(_) => rules.invalid.push(text.clone()),
            }
        }
        rules
    }
}

/// Outcome of a permission check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Run the tool.
    Allow,
    /// Refuse with a message for the model.
    Deny(String),
    /// Ask the user; the reason says what would be done.
    Ask(String),
}

/// Evaluate a tool call against deny rules, allow rules, then the mode default.
pub fn evaluate(mode: PermissionMode, rules: &Rules, tool: &str, target: &str, cwd: &Path, home: &Path) -> Decision {
    for rule in &rules.deny {
        if rule.matches(tool, target, cwd, home) {
            return Decision::Deny(format!("denied by permission rule {}", rule.label()));
        }
    }
    for rule in &rules.allow {
        if rule.matches(tool, target, cwd, home) {
            return Decision::Allow;
        }
    }
    match mode {
        PermissionMode::BypassPermissions => Decision::Allow,
        PermissionMode::Plan => match tool_kind(tool) {
            ToolKind::ReadOnly => Decision::Allow,
            ToolKind::Edit => Decision::Deny(format!("plan mode is read-only: {tool} is not allowed")),
            ToolKind::Execute => Decision::Deny(format!(
                "plan mode is read-only: {tool} is not allowed (exit plan mode to run it)"
            )),
        },
        PermissionMode::AcceptEdits => match tool_kind(tool) {
            ToolKind::ReadOnly | ToolKind::Edit => Decision::Allow,
            ToolKind::Execute => Decision::Ask(format!(
                "{tool} needs your approval (acceptEdits mode asks before shell commands)"
            )),
        },
        PermissionMode::Default => match tool_kind(tool) {
            ToolKind::ReadOnly => Decision::Allow,
            ToolKind::Edit | ToolKind::Execute => Decision::Ask(format!(
                "{tool} needs your approval (default mode asks before edits and shell commands)"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rules() {
        assert_eq!(
            Rule::parse("Bash(git:*)").unwrap(),
            Rule {
                tool: "Bash".to_string(),
                spec: Some("git:*".to_string())
            }
        );
        assert_eq!(
            Rule::parse("Read").unwrap(),
            Rule {
                tool: "Read".to_string(),
                spec: None
            }
        );
        assert!(Rule::parse("Read(~/x").is_err());
        assert!(Rule::parse("Bash rm -rf").is_err());
        assert!(Rule::parse("").is_err());
    }

    #[test]
    fn shell_prefix_matching() {
        assert!(matches_shell("git:*", "git status"));
        assert!(matches_shell("git:*", "git"));
        assert!(matches_shell("git:*", "git:foo"));
        assert!(!matches_shell("git:*", "gitk"));
        assert!(!matches_shell("git:*", "sudo git status"));
        assert!(matches_shell("npm run test:*", "npm run test -- --watch"));
        assert!(!matches_shell("npm run test:*", "npm run testx"));
        assert!(matches_shell("ls -la", "ls -la"));
        assert!(!matches_shell("ls -la", "ls -la /tmp"));
    }

    #[test]
    fn path_rules_expand_tilde_glob_and_prefix() {
        let home = Path::new("/home/u");
        let cwd = Path::new("/work/repo");
        assert!(matches_path("~/.ssh/*", "/home/u/.ssh/id_ed25519", cwd, home));
        assert!(!matches_path("~/.ssh/*", "/home/u/.other/id_ed25519", cwd, home));
        assert!(matches_path("~/x", "/home/u/x", cwd, home));
        assert!(matches_path("~/x", "/home/u/x/y.txt", cwd, home));
        assert!(!matches_path("~/x", "/home/u/xy", cwd, home));
        assert!(matches_path("/etc/**", "/etc/nginx/nginx.conf", cwd, home));
        assert!(matches_path("/etc/**", "/etc", cwd, home));
        assert!(matches_path("notes.md", "/work/repo/notes.md", cwd, home));
    }

    #[test]
    fn deny_wins_allow_then_mode() {
        let rules = Rules::from_config(&PermissionsConfig {
            default_mode: None,
            allow: vec!["Bash(git:*)".to_string()],
            deny: vec!["Bash(git push:*)".to_string()],
            additional_directories: vec![],
        });
        let cwd = Path::new("/work");
        let home = Path::new("/home/u");
        assert_eq!(
            evaluate(PermissionMode::Default, &rules, "Bash", "git status", cwd, home),
            Decision::Allow
        );
        assert!(matches!(
            evaluate(
                PermissionMode::Default,
                &rules,
                "Bash",
                "git push origin main",
                cwd,
                home
            ),
            Decision::Deny(_)
        ));
        assert!(matches!(
            evaluate(PermissionMode::Default, &rules, "Bash", "curl example.com", cwd, home),
            Decision::Ask(_)
        ));
        assert_eq!(
            evaluate(PermissionMode::Plan, &rules, "Read", "/work/a.txt", cwd, home),
            Decision::Allow
        );
        assert!(matches!(
            evaluate(PermissionMode::Plan, &rules, "Write", "/work/a.txt", cwd, home),
            Decision::Deny(_)
        ));
        assert_eq!(
            evaluate(PermissionMode::AcceptEdits, &rules, "Write", "/work/a.txt", cwd, home),
            Decision::Allow
        );
        assert!(matches!(
            evaluate(PermissionMode::AcceptEdits, &rules, "Bash", "curl x", cwd, home),
            Decision::Ask(_)
        ));
        assert_eq!(
            evaluate(PermissionMode::BypassPermissions, &rules, "Bash", "curl x", cwd, home),
            Decision::Allow
        );
        assert!(matches!(
            evaluate(
                PermissionMode::BypassPermissions,
                &rules,
                "Bash",
                "git push origin main",
                cwd,
                home
            ),
            Decision::Deny(_)
        ));
    }

    #[test]
    fn mode_names_roundtrip() {
        for mode in PermissionMode::all() {
            assert_eq!(PermissionMode::parse(mode.as_str()).unwrap(), *mode);
        }
        assert!(PermissionMode::parse("yolo").is_err());
        assert_eq!(
            PermissionMode::parse("acceptEdits").unwrap(),
            PermissionMode::AcceptEdits
        );
    }

    #[test]
    fn host_rules() {
        assert!(matches_host("domain:example.com", "example.com"));
        assert!(matches_host("domain:example.com", "docs.example.com"));
        assert!(!matches_host("domain:example.com", "notexample.com"));
    }

    #[test]
    fn mcp_tool_rules_match_exact_and_server_prefix() {
        let cwd = Path::new("/work");
        let home = Path::new("/home/u");
        let exact = Rule::parse("mcp__files__read_file").unwrap();
        assert!(exact.matches("mcp__files__read_file", "", cwd, home));
        assert!(!exact.matches("mcp__files__write_file", "", cwd, home));
        let prefix = Rule::parse("mcp__files").unwrap();
        assert!(prefix.matches("mcp__files__read_file", "", cwd, home));
        assert!(!prefix.matches("mcp__files2__read_file", "", cwd, home));
        assert!(!prefix.matches("Read", "", cwd, home));

        let rules = Rules::from_config(&PermissionsConfig {
            default_mode: None,
            allow: vec!["mcp__files".to_string()],
            deny: vec!["mcp__files__delete".to_string()],
            additional_directories: vec![],
        });
        assert_eq!(
            evaluate(PermissionMode::Default, &rules, "mcp__files__read_file", "", cwd, home),
            Decision::Allow
        );
        assert!(matches!(
            evaluate(PermissionMode::Default, &rules, "mcp__files__delete", "", cwd, home),
            Decision::Deny(_)
        ));
        // Without a rule an MCP tool is treated like a command and asks.
        let empty = Rules::default();
        assert!(matches!(
            evaluate(PermissionMode::Default, &empty, "mcp__other__run", "", cwd, home),
            Decision::Ask(_)
        ));
    }
}
