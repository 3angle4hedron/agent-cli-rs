//! Command hooks: `PreToolUse`, `PostToolUse` and `Notification`.
//!
//! Each event in `settings.json` holds matcher groups:
//!
//! ```json
//! "hooks": {
//!   "PreToolUse": [
//!     {"matcher": "Bash", "hooks": [{"type": "command", "command": "...", "timeout": 10}]}
//!   ]
//! }
//! ```
//!
//! The matcher is a regex on the tool name (empty or absent matches every
//! tool). A hook receives a JSON object on stdin and has its stdout and stderr
//! captured. Exit code 2 **blocks** the action and its stderr is fed back as
//! the reason; any other non-zero exit is a non-blocking warning. Hooks run
//! with `sh -c` in the session directory and see `CLAUDE_PROJECT_DIR` plus
//! `CLAUDE_CODE_RS_HOOK_EVENT` in their environment.

use crate::config::{HookDef, Settings};
use regex::Regex;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Default hook timeout in seconds when the settings entry has none.
pub const DEFAULT_HOOK_TIMEOUT_SECS: u64 = 60;

/// Aggregated result of running every hook for an event.
#[derive(Debug, Clone, Default)]
pub struct HookOutcome {
    /// True when a hook exited with code 2.
    pub blocked: bool,
    /// Why the action was blocked (hook stderr), or empty.
    pub reason: String,
    /// Collected stdout from hooks that ran, for showing to the user or model.
    pub output: String,
    /// Number of hook commands that were executed.
    pub ran: usize,
}

/// Build the JSON payload handed to hooks on stdin.
pub fn payload(event: &str, tool_name: Option<&str>, extra: &[(&str, serde_json::Value)]) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert(
        "hook_event_name".to_string(),
        serde_json::Value::String(event.to_string()),
    );
    if let Some(name) = tool_name {
        map.insert("tool_name".to_string(), serde_json::Value::String(name.to_string()));
    }
    for (key, value) in extra {
        map.insert((*key).to_string(), value.clone());
    }
    serde_json::Value::Object(map)
}

fn matcher_matches(matcher: Option<&str>, tool_name: Option<&str>) -> bool {
    let pattern = matcher.map(str::trim).unwrap_or("");
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    let Some(tool) = tool_name else {
        // Non-tool events only run hooks without a matcher.
        return false;
    };
    match Regex::new(pattern) {
        Ok(re) => re.is_match(tool),
        Err(_) => pattern == tool,
    }
}

/// Kill the hook shell and its children so orphaned processes cannot keep the
/// output pipes open after a timeout.
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_hook_command(
    command: &str,
    stdin_payload: &str,
    cwd: &Path,
    event: &str,
    timeout: Duration,
) -> (Option<i32>, String, String) {
    let mut builder = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", command]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        c
    };
    builder
        .current_dir(cwd)
        .env("CLAUDE_PROJECT_DIR", cwd)
        .env("CLAUDE_CODE_RS_HOOK_EVENT", event)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(err) => return (Some(127), String::new(), format!("cannot start hook: {err}")),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_payload.as_bytes());
    }
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    kill_tree(&mut child);
                    return (
                        None,
                        String::new(),
                        format!("hook timed out after {}s", timeout.as_secs()),
                    );
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => return (Some(127), String::new(), format!("cannot wait for hook: {err}")),
        }
    }
    match child.wait_with_output() {
        Ok(output) => (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ),
        Err(err) => (Some(127), String::new(), format!("cannot read hook output: {err}")),
    }
}

/// Run every matching hook for `event` and aggregate the results.
pub fn run_event(
    settings: &Settings,
    event: &str,
    tool_name: Option<&str>,
    payload_json: &serde_json::Value,
    cwd: &Path,
) -> HookOutcome {
    let Some(matchers) = settings.hooks.get(event) else {
        return HookOutcome::default();
    };
    let payload_text = payload_json.to_string();
    let mut outcome = HookOutcome::default();
    for group in matchers {
        if !matcher_matches(group.matcher.as_deref(), tool_name) {
            continue;
        }
        for hook in &group.hooks {
            let def: &HookDef = hook;
            if !def.kind.is_empty() && def.kind != "command" {
                continue;
            }
            if def.command.trim().is_empty() {
                continue;
            }
            let timeout = Duration::from_secs(def.timeout.unwrap_or(DEFAULT_HOOK_TIMEOUT_SECS).max(1));
            let (code, stdout, stderr) = run_hook_command(&def.command, &payload_text, cwd, event, timeout);
            outcome.ran += 1;
            if !stdout.is_empty() {
                if !outcome.output.is_empty() {
                    outcome.output.push('\n');
                }
                outcome.output.push_str(&stdout);
            }
            match code {
                Some(2) => {
                    outcome.blocked = true;
                    let message = if stderr.is_empty() {
                        "blocked by hook (exit 2)".to_string()
                    } else {
                        stderr
                    };
                    if outcome.reason.is_empty() {
                        outcome.reason = message;
                    } else {
                        outcome.reason.push_str("; ");
                        outcome.reason.push_str(&message);
                    }
                }
                Some(0) => {}
                other => {
                    let label = match other {
                        Some(code) => format!("exit {code}"),
                        None => "killed".to_string(),
                    };
                    if !outcome.output.is_empty() {
                        outcome.output.push('\n');
                    }
                    outcome.output.push_str(&format!(
                        "hook warning ({label}): {}",
                        if stderr.is_empty() { "no output" } else { &stderr }
                    ));
                }
            }
        }
    }
    outcome
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HookMatcher;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-hook-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn settings_with(command: &str, matcher: Option<&str>, timeout: Option<u64>) -> Settings {
        let mut settings = Settings::default();
        settings.hooks.insert(
            "PreToolUse".to_string(),
            vec![HookMatcher {
                matcher: matcher.map(|m| m.to_string()),
                hooks: vec![HookDef {
                    kind: "command".to_string(),
                    command: command.to_string(),
                    timeout,
                }],
            }],
        );
        settings
    }

    #[test]
    fn exit_two_blocks_and_receives_json_on_stdin() {
        let dir = tmp("block");
        let settings = settings_with(
            "cat > hook_in.json; echo denied-by-hook >&2; exit 2",
            Some("Bash"),
            None,
        );
        let payload = payload("PreToolUse", Some("Bash"), &[("tool_name", serde_json::json!("Bash"))]);
        let out = run_event(&settings, "PreToolUse", Some("Bash"), &payload, &dir);
        assert!(out.blocked);
        assert_eq!(out.ran, 1);
        assert_eq!(out.reason, "denied-by-hook");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("hook_in.json")).unwrap()).unwrap();
        assert_eq!(written["hook_event_name"], "PreToolUse");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exit_zero_allows_and_captures_stdout_other_exit_warns() {
        let dir = tmp("allow");
        let settings = settings_with("echo hello-from-hook; cat >/dev/null", None, None);
        let payload = payload("PreToolUse", Some("Read"), &[]);
        let out = run_event(&settings, "PreToolUse", Some("Read"), &payload, &dir);
        assert!(!out.blocked);
        assert_eq!(out.output, "hello-from-hook");

        let warn_settings = settings_with("echo oops >&2; exit 3", Some("Read"), None);
        let warn = run_event(&warn_settings, "PreToolUse", Some("Read"), &payload, &dir);
        assert!(!warn.blocked);
        assert!(warn.output.contains("exit 3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn matcher_filters_events_and_missing_event_is_quiet() {
        let dir = tmp("match");
        let settings = settings_with("exit 2", Some("^Write$"), None);
        let payload = payload("PreToolUse", Some("Read"), &[]);
        let skipped = run_event(&settings, "PreToolUse", Some("Read"), &payload, &dir);
        assert!(!skipped.blocked);
        assert_eq!(skipped.ran, 0);

        let other = run_event(&settings, "PostToolUse", Some("Write"), &payload, &dir);
        assert_eq!(other.ran, 0);

        let notification = run_event(&settings, "Notification", None, &payload, &dir);
        assert_eq!(notification.ran, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
