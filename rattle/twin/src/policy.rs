//! Differential oracle for the Rattle permission policy core.
//!
//! Every decision delegates to the real `claude_code_rs::permission` module, so the
//! twin is the crate's own behaviour rather than a second hand-copied implementation.

use claude_code_rs::config::PermissionsConfig;
use claude_code_rs::permission::{self, Decision, PermissionMode, Rule, Rules, ToolKind};
use std::path::Path;

fn rule_list(csv: &str) -> Vec<String> {
    if csv == "-" || csv.trim().is_empty() {
        return Vec::new();
    }
    csv.split(";;").map(|part| part.trim().to_string()).collect()
}

fn rules(allow: &str, deny: &str) -> Rules {
    Rules::from_config(&PermissionsConfig {
        default_mode: None,
        allow: rule_list(allow),
        deny: rule_list(deny),
        additional_directories: Vec::new(),
    })
}

pub fn mode_parse(text: &str) -> String {
    match PermissionMode::parse(text) {
        Ok(mode) => mode.as_str().to_string(),
        Err(err) => format!("ERR {err}"),
    }
}

pub fn parse_rule(text: &str) -> String {
    match Rule::parse(text) {
        Ok(rule) => format!("OK {}", rule.label()),
        Err(err) => format!("ERR {err}"),
    }
}

pub fn tool_kind(tool: &str) -> &'static str {
    match permission::tool_kind(tool) {
        ToolKind::ReadOnly => "readonly",
        ToolKind::Edit => "edit",
        ToolKind::Execute => "execute",
    }
}

pub fn matches_shell(spec: &str, command: &str) -> bool {
    permission::matches_shell(spec, command)
}

pub fn matches_host(spec: &str, host: &str) -> bool {
    permission::matches_host(spec, host)
}

pub fn expand_spec(spec: &str, cwd: &str, home: &str) -> String {
    permission::expand_spec(spec, Path::new(cwd), Path::new(home))
        .to_string_lossy()
        .into_owned()
}

pub fn matches_path(spec: &str, target: &str, cwd: &str, home: &str) -> bool {
    permission::matches_path(spec, target, Path::new(cwd), Path::new(home))
}

pub fn evaluate(
    mode_raw: &str,
    tool: &str,
    target: &str,
    cwd: &str,
    home: &str,
    allow_csv: &str,
    deny_csv: &str,
) -> String {
    let mode = match PermissionMode::parse(mode_raw) {
        Ok(mode) => mode,
        Err(err) => return format!("ERR {err}"),
    };
    let decision = permission::evaluate(
        mode,
        &rules(allow_csv, deny_csv),
        tool,
        target,
        Path::new(cwd),
        Path::new(home),
    );
    match decision {
        Decision::Allow => "ALLOW".to_string(),
        Decision::Deny(msg) => format!("DENY {msg}"),
        Decision::Ask(msg) => format!("ASK {msg}"),
    }
}

/// Same names and checks as `agent_policy::selftest` in the Rattle core.
pub fn selftest() -> Vec<(&'static str, bool)> {
    let r = Rule::parse("Bash(git:*)");
    let r_plain = Rule::parse("Read");
    let r_empty = Rule::parse("");
    let r_open = Rule::parse("Read(~/x");
    let r_space = Rule::parse("Bash rm -rf");
    let r_notool = Rule::parse("(x)");
    let home = "/home/u";
    let cwd = "/work";
    let allow = "Bash(git:*);;Read(~/x)";
    let deny = "Bash(git push:*)";
    let mcp_allow = "mcp__files";
    let mcp_deny = "mcp__files__delete";
    vec![
        (
            "tool-kind-readonly",
            tool_kind("Read") == "readonly" && tool_kind("Grep") == "readonly" && tool_kind("WebFetch") == "readonly",
        ),
        (
            "tool-kind-edit",
            tool_kind("Write") == "edit" && tool_kind("Edit") == "edit" && tool_kind("MultiEdit") == "edit",
        ),
        (
            "tool-kind-unknown-execute",
            tool_kind("Bash") == "execute" && tool_kind("mcp__x__y") == "execute",
        ),
        (
            "mode-parse",
            mode_parse(" plan ") == "plan"
                && mode_parse("default") == "default"
                && mode_parse("acceptEdits") == "acceptEdits"
                && mode_parse("bypassPermissions") == "bypassPermissions",
        ),
        (
            "mode-parse-unknown",
            mode_parse("yolo")
                == "ERR unknown permission mode 'yolo': expected default, plan, acceptEdits or bypassPermissions",
        ),
        (
            "rule-parse",
            r.is_ok()
                && r.as_ref().map(|r| r.tool.as_str()) == Ok("Bash")
                && r.as_ref().map(|r| r.spec.as_deref()) == Ok(Some("git:*"))
                && r_plain.as_ref().map(|r| r.tool.as_str()) == Ok("Read")
                && r_plain.as_ref().map(|r| r.spec.is_none()) == Ok(true),
        ),
        (
            "rule-parse-errors",
            r_empty.as_ref().err().map(String::as_str) == Some("empty permission rule")
                && r_open.as_ref().err().map(String::as_str)
                    == Some("permission rule 'Read(~/x' is missing a closing ')'")
                && r_space.as_ref().err().map(String::as_str)
                    == Some("permission rule 'Bash rm -rf' is not a tool name")
                && r_notool.as_ref().err().map(String::as_str) == Some("permission rule '(x)' has no tool name"),
        ),
        (
            "shell-matching",
            matches_shell("git:*", "git status")
                && matches_shell("git:*", "git")
                && matches_shell("git:*", "git:foo")
                && !matches_shell("git:*", "gitk")
                && !matches_shell("git:*", "sudo git status")
                && matches_shell("npm run test:*", "npm run test -- --watch")
                && !matches_shell("npm run test:*", "npm run testx")
                && matches_shell("ls -la", "ls -la")
                && !matches_shell("ls -la", "ls -la /tmp"),
        ),
        (
            "host-matching",
            matches_host("domain:example.com", "example.com")
                && matches_host("domain:example.com", "docs.example.com")
                && matches_host("example.com", "example.com")
                && !matches_host("domain:example.com", "notexample.com"),
        ),
        (
            "path-expand",
            expand_spec("~/x", cwd, home) == "/home/u/x"
                && expand_spec("notes.md", cwd, home) == "/work/notes.md"
                && expand_spec("/a/b/../c", cwd, home) == "/a/c"
                && expand_spec("//x", cwd, home) == "/x"
                && expand_spec("~", cwd, home) == "/home/u",
        ),
        (
            "path-prefix",
            matches_path("~/x", "/home/u/x", cwd, home)
                && matches_path("~/x", "/home/u/x/y.txt", cwd, home)
                && !matches_path("~/x", "/home/u/xy", cwd, home)
                && matches_path("notes.md", "/work/notes.md", cwd, home)
                && !matches_path("notes.md", "/work/notes.md.bak", cwd, home),
        ),
        (
            "path-glob",
            matches_path("~/.ssh/*", "/home/u/.ssh/id_ed25519", cwd, home)
                && !matches_path("~/.ssh/*", "/home/u/.other/id_ed25519", cwd, home)
                && matches_path("/etc/**", "/etc/nginx/nginx.conf", cwd, home)
                && matches_path("/etc/**", "/etc", cwd, home)
                && !matches_path("/etc/**", "/etcetera", cwd, home),
        ),
        (
            "evaluate-allow-deny",
            evaluate("default", "Bash", "git status", cwd, home, allow, deny) == "ALLOW"
                && evaluate("default", "Bash", "git push origin main", cwd, home, allow, deny)
                    == "DENY denied by permission rule Bash(git push:*)"
                && evaluate("default", "Bash", "curl example.com", cwd, home, allow, deny)
                    == "ASK Bash needs your approval (default mode asks before edits and shell commands)",
        ),
        (
            "evaluate-plan",
            evaluate("plan", "Read", "/work/a.txt", cwd, home, "-", "-") == "ALLOW"
                && evaluate("plan", "Write", "/work/a.txt", cwd, home, "-", "-")
                    == "DENY plan mode is read-only: Write is not allowed"
                && evaluate("plan", "Bash", "ls", cwd, home, "-", "-")
                    == "DENY plan mode is read-only: Bash is not allowed (exit plan mode to run it)",
        ),
        (
            "evaluate-accept-edits",
            evaluate("acceptEdits", "Write", "/work/a.txt", cwd, home, "-", "-") == "ALLOW"
                && evaluate("acceptEdits", "Bash", "curl x", cwd, home, "-", "-")
                    == "ASK Bash needs your approval (acceptEdits mode asks before shell commands)",
        ),
        (
            "evaluate-bypass",
            evaluate("bypassPermissions", "Bash", "curl x", cwd, home, "-", "-") == "ALLOW"
                && evaluate(
                    "bypassPermissions",
                    "Bash",
                    "git push origin main",
                    cwd,
                    home,
                    allow,
                    deny,
                ) == "DENY denied by permission rule Bash(git push:*)",
        ),
        (
            "evaluate-mcp",
            evaluate("default", "mcp__files__read_file", "", cwd, home, mcp_allow, mcp_deny) == "ALLOW"
                && evaluate("default", "mcp__files__delete", "", cwd, home, mcp_allow, mcp_deny)
                    == "DENY denied by permission rule mcp__files__delete"
                && evaluate("default", "mcp__other__run", "", cwd, home, mcp_allow, mcp_deny)
                    == "ASK mcp__other__run needs your approval (default mode asks before edits and shell commands)",
        ),
        (
            "evaluate-invalid-mode",
            evaluate("yolo", "Read", "/work/a.txt", cwd, home, "-", "-")
                == "ERR unknown permission mode 'yolo': expected default, plan, acceptEdits or bypassPermissions",
        ),
    ]
}
