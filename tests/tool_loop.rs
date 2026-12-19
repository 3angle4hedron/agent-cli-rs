//! End-to-end tests: the real binary against a local mock Messages API server.
//!
//! No network and no real credentials are used. Each test gets its own HOME,
//! working directory and mock server on an ephemeral port.

use claude_code_rs::mock::{self, MockServer};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

static COUNTER: AtomicU32 = AtomicU32::new(1);

struct Workspace {
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
}

impl Workspace {
    fn new(tag: &str) -> Workspace {
        let root = std::env::temp_dir().join(format!(
            "ccrs-it-{}-{}-{}",
            std::process::id(),
            tag,
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let cwd = root.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        Workspace { root, home, cwd }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.cwd.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
    }

    fn write_home(&self, rel: &str, content: &str) {
        let path = self.home.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, content).unwrap();
    }

    fn command(&self, server_url: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_claude-code-rs"));
        cmd.args(args);
        cmd.env("HOME", &self.home);
        cmd.env("CLAUDE_CODE_RS_BASE_URL", server_url);
        cmd.env("ANTHROPIC_API_KEY", "sk-ant-test-key");
        for key in [
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_RS_HOME",
            "ANTHROPIC_MODEL",
        ] {
            cmd.env_remove(key);
        }
        cmd.current_dir(&self.cwd);
        cmd
    }

    fn run(&self, server_url: &str, args: &[&str]) -> Output {
        self.command(server_url, args).output().expect("binary runs")
    }

    fn project_dir(&self) -> PathBuf {
        let encoded: String = self
            .cwd
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' })
            .collect();
        self.home.join(".claude-code-rs").join("projects").join(encoded)
    }

    fn transcripts(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(self.project_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).to_string()
}

fn stdout_json(output: &Output) -> Value {
    serde_json::from_str(stdout_text(output).trim())
        .unwrap_or_else(|err| panic!("stdout was not JSON ({err}): {}", stdout_text(output)))
}

fn tool_result_blocks(request: &Value) -> Vec<Value> {
    request["messages"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .flat_map(|msg| msg["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == "tool_result")
        .collect()
}

#[test]
fn full_tool_loop_runs_tools_and_sends_results_back() {
    let ws = Workspace::new("loop");
    ws.write("notes.txt", "hello from file\nsecond line\n");
    let server = MockServer::start(vec![
        mock::tool_use_response(&[
            ("toolu_1", "Bash", json!({"command": "echo hi-there"})),
            ("toolu_2", "Read", json!({"file_path": "notes.txt"})),
        ]),
        mock::text_response("All done: hi-there"),
    ])
    .unwrap();

    let output = ws.run(
        &server.url,
        &[
            "-p",
            "do it",
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "json",
        ],
    );
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    let result = stdout_json(&output);
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "success");
    assert_eq!(result["result"], "All done: hi-there");
    assert_eq!(result["num_turns"], 2);
    assert_eq!(result["tool_calls"], 2);
    assert_eq!(result["model"], "claude-sonnet-5-5");
    assert_eq!(result["permission_mode"], "bypassPermissions");
    assert_eq!(result["usage"]["input_tokens"], 32);
    assert_eq!(result["usage"]["output_tokens"], 18);
    assert_eq!(result["usage"]["cache_creation_input_tokens"], 5);
    assert_eq!(result["usage"]["requests"], 2);
    assert!(result["total_cost_usd_estimate"].as_f64().unwrap() > 0.0);
    assert!(result["cost_note"].as_str().unwrap().contains("estimate"));

    // The mock saw two requests, both POST /v1/messages.
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "stderr: {}", stderr_text(&output));
    let first = &requests[0];
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/v1/messages");
    assert_eq!(first.body["model"], "claude-sonnet-5-5");
    // System prompt with a cache breakpoint, and the tool list with a cached tail.
    let system = first.body["system"].as_array().unwrap();
    assert!(system[0]["text"].as_str().unwrap().contains("Working directory:"));
    assert!(!system[0]["text"].as_str().unwrap().contains("notes.txt"));
    assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
    let tools = first.body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);
    assert!(tools.last().unwrap()["cache_control"].is_object());
    assert_eq!(first.body["stream"], true, "agent turns stream by default");
    assert_eq!(first.body["messages"][0]["role"], "user");
    assert_eq!(first.body["messages"][0]["content"][0]["text"], "do it");
    assert_eq!(
        first.body["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );

    // Second request carries the assistant tool calls and both tool results.
    let second = &requests[1];
    let messages = second.body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
    let results = tool_result_blocks(&second.body);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["tool_use_id"], "toolu_1");
    assert!(
        results[0]["content"].as_str().unwrap().contains("hi-there"),
        "{:?}",
        results[0]
    );
    assert_eq!(results[1]["tool_use_id"], "toolu_2");
    assert!(results[1]["content"]
        .as_str()
        .unwrap()
        .contains("1\u{2192}hello from file"));
    assert!(results[1].get("is_error").is_none());

    // Transcript written under our own directory, not ~/.claude.
    let files = ws.transcripts();
    assert_eq!(files.len(), 1, "files: {files:?}");
    assert!(files[0].to_string_lossy().contains(".claude-code-rs"));
    let lines: Vec<Value> = std::fs::read_to_string(&files[0])
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["type"], "meta");
    assert_eq!(lines[0]["model"], "claude-sonnet-5-5");
    assert_eq!(lines[0]["cwd"].as_str().unwrap(), ws.cwd.to_string_lossy());
    let message_count = lines.iter().filter(|l| l["type"] == "message").count();
    assert_eq!(
        message_count, 4,
        "user, assistant tool calls, user tool results, assistant text"
    );
    assert!(files[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(&result["session_id"].as_str().unwrap().to_string()));
    assert!(!ws.home.join(".claude").join("projects").exists());
}

#[test]
fn deny_rule_blocks_bash_even_in_bypass_mode() {
    let ws = Workspace::new("deny");
    ws.write("demo.txt", "keep me\n");
    ws.write(".claude/settings.json", r#"{"permissions":{"deny":["Bash(rm:*)"]}}"#);
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_9", "Bash", json!({"command": "rm -rf demo.txt"}))]),
        mock::text_response("blocked"),
    ])
    .unwrap();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "delete demo",
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "json",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    assert!(ws.cwd.join("demo.txt").exists(), "the denied command must not run");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_result_blocks(&requests[1].body);
    assert_eq!(results.len(), 1);
    assert!(results[0]["content"].as_str().unwrap().contains("Permission denied"));
    assert!(results[0]["content"].as_str().unwrap().contains("Bash(rm:*)"));
    assert_eq!(results[0]["is_error"], true);
    let result = stdout_json(&output);
    assert_eq!(result["result"], "blocked");
}

#[test]
fn ask_in_non_interactive_mode_is_denied_with_a_hint() {
    let ws = Workspace::new("ask");
    ws.write("a.txt", "x\n");
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_1", "Write", json!({"file_path": "out.txt", "content": "hi"}))]),
        mock::text_response("could not write"),
    ])
    .unwrap();
    // Default mode, no --print stdin prompt: ask is impossible -> denied.
    let output = ws.run(&server.url, &["-p", "write out.txt", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    assert!(!ws.cwd.join("out.txt").exists());
    let requests = server.requests();
    let results = tool_result_blocks(&requests[1].body);
    assert!(results[0]["content"].as_str().unwrap().contains("Permission denied"));
    assert!(results[0]["content"].as_str().unwrap().contains("non-interactive"));
    assert_eq!(results[0]["is_error"], true);
}

#[test]
fn allow_rule_permits_write_in_default_mode() {
    let ws = Workspace::new("allow");
    ws.write(
        ".claude/settings.json",
        r#"{"permissions":{"allow":["Write(out.txt)","Read(~/notes/*)"]}}"#,
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[(
            "toolu_1",
            "Write",
            json!({"file_path": "out.txt", "content": "written by test\n"}),
        )]),
        mock::text_response("wrote it"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "write out.txt", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    assert_eq!(
        std::fs::read_to_string(ws.cwd.join("out.txt")).unwrap(),
        "written by test\n"
    );
    let requests = server.requests();
    let results = tool_result_blocks(&requests[1].body);
    assert!(!results[0]["content"].as_str().unwrap().starts_with("Permission denied"));
    assert!(results[0].get("is_error").is_none());
}

#[test]
fn oauth_credentials_file_is_used_when_no_api_key() {
    let ws = Workspace::new("oauth");
    ws.write_home(
        ".claude/.credentials.json",
        r#"{"claudeAiOauth":{"accessToken":"oauth-token-value","refreshToken":"r","expiresAt":9999999999999,"scopes":["user:inference"]}}"#,
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_1", "Bash", json!({"command": "echo from-bash"}))]),
        mock::text_response("done"),
    ])
    .unwrap();
    let mut cmd = ws.command(&server.url, &["-p", "run it", "--permission-mode", "bypassPermissions"]);
    cmd.env_remove("ANTHROPIC_API_KEY");
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let headers = &requests[0].headers;
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer oauth-token-value")
    );
    assert_eq!(
        headers.get("anthropic-beta").map(String::as_str),
        Some("oauth-2025-04-20")
    );
    assert_eq!(headers.get("anthropic-version").map(String::as_str), Some("2023-06-01"));
    assert!(!headers.contains_key("x-api-key"));
    assert!(headers
        .get("user-agent")
        .map(|ua| ua.starts_with("claude-code-rs/"))
        .unwrap_or(false));
}

#[test]
fn api_key_header_is_used_when_env_is_set() {
    let ws = Workspace::new("apikey");
    let server = MockServer::start(vec![mock::text_response("ok")]).unwrap();
    let output = ws.run(&server.url, &["-p", "hi", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers.get("x-api-key").map(String::as_str),
        Some("sk-ant-test-key")
    );
    assert!(!requests[0].headers.contains_key("anthropic-beta"));
}

#[test]
fn hooks_receive_json_and_exit_two_blocks_bash() {
    let ws = Workspace::new("hooks");
    let blocked_command =
        if cfg!(windows) { "echo side effect > side_effect.txt" } else { "touch side_effect.txt" };
    let pre_hook_command = if cfg!(windows) {
        "%SystemRoot%\\System32\\more.com > pre_hook.json & echo hook-denied 1>&2 & exit /b 2"
    } else {
        "cat > \"$CLAUDE_PROJECT_DIR/pre_hook.json\"; echo hook-denied >&2; exit 2"
    };
    let notification_command = if cfg!(windows) {
        "%SystemRoot%\\System32\\more.com > notification.json"
    } else {
        "cat > \"$CLAUDE_PROJECT_DIR/notification.json\""
    };
    ws.write(
        ".claude/settings.json",
        &json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{"type": "command", "command": pre_hook_command}]
                    }
                ],
                "Notification": [
                    {"hooks": [{"type": "command", "command": notification_command}]}
                ]
            }
        })
        .to_string(),
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_1", "Bash", json!({"command": blocked_command}))]),
        mock::text_response("stopped by hook"),
    ])
    .unwrap();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "touch it",
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "json",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    assert!(
        !ws.cwd.join("side_effect.txt").exists(),
        "hook exit 2 must block the command"
    );
    let hook_file = std::fs::read_to_string(ws.cwd.join("pre_hook.json")).unwrap();
    let payload: Value = serde_json::from_str(&hook_file)
        .unwrap_or_else(|e| panic!("pre_hook.json parse failed ({e}): {hook_file:?}"));
    assert_eq!(payload["hook_event_name"], "PreToolUse");
    assert_eq!(payload["tool_name"], "Bash");
    assert_eq!(payload["tool_input"]["command"], blocked_command);
    assert_eq!(payload["permission_mode"], "bypassPermissions");
    assert!(payload["session_id"].as_str().unwrap().len() > 10);
    let requests = server.requests();
    let results = tool_result_blocks(&requests[1].body);
    assert!(
        results[0]["content"]
            .as_str()
            .unwrap()
            .contains("Blocked by PreToolUse hook: hook-denied"),
        "{:?}",
        results[0]
    );
    assert_eq!(results[0]["is_error"], true);
    assert_eq!(stdout_json(&output)["result"], "stopped by hook");
}

#[test]
fn post_tool_use_hook_appends_output_to_result() {
    let ws = Workspace::new("posthook");
    ws.write(
        ".claude/settings.json",
        &json!({
            "hooks": {
                "PostToolUse": [
                    {"matcher": "Read|Bash", "hooks": [{"type": "command", "command": "echo post-hook-ran"}]}
                ]
            }
        })
        .to_string(),
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_1", "Bash", json!({"command": "echo body"}))]),
        mock::text_response("done"),
    ])
    .unwrap();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "run",
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "json",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let results = tool_result_blocks(&requests[1].body);
    assert!(
        results[0]["content"].as_str().unwrap().contains("post-hook-ran"),
        "{:?}",
        results[0]
    );
    assert!(results[0]["content"].as_str().unwrap().contains("body"));
}

#[test]
fn resume_and_continue_replay_the_transcript() {
    let ws = Workspace::new("resume");
    let server = MockServer::start(vec![mock::text_response("first answer")]).unwrap();
    let first = ws.run(&server.url, &["-p", "remember the number 7", "--output-format", "json"]);
    assert!(first.status.success(), "stderr: {}", stderr_text(&first));
    let session_id = stdout_json(&first)["session_id"].as_str().unwrap().to_string();
    assert!(server.requests()[0].body["messages"].as_array().unwrap().len() == 1);

    let server2 = MockServer::start(vec![mock::text_response("second answer")]).unwrap();
    let second = ws.run(
        &server2.url,
        &["--resume", &session_id, "-p", "what number?", "--output-format", "json"],
    );
    assert!(second.status.success(), "stderr: {}", stderr_text(&second));
    let second_json = stdout_json(&second);
    assert_eq!(second_json["session_id"], session_id);
    assert_eq!(second_json["result"], "second answer");
    let messages = server2.requests()[0].body["messages"].as_array().unwrap().clone();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["content"][0]["text"], "remember the number 7");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["text"], "first answer");
    assert_eq!(messages[2]["content"][0]["text"], "what number?");

    let server3 = MockServer::start(vec![mock::text_response("third answer")]).unwrap();
    let third = ws.run(&server3.url, &["--continue", "-p", "again", "--output-format", "json"]);
    assert!(third.status.success(), "stderr: {}", stderr_text(&third));
    assert_eq!(stdout_json(&third)["session_id"], session_id);
    let messages = server3.requests()[0].body["messages"].as_array().unwrap().clone();
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[4]["content"][0]["text"], "again");

    // One session file, with every message logged and append-only.
    let files = ws.transcripts();
    assert_eq!(files.len(), 1);
    let lines: Vec<Value> = std::fs::read_to_string(&files[0])
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.iter().filter(|l| l["type"] == "message").count(), 6);
    assert!(files[0].file_name().unwrap().to_string_lossy().starts_with(&session_id));
}

#[test]
fn settings_memory_command_and_skill_reach_the_request() {
    let ws = Workspace::new("config");
    ws.write("CLAUDE.md", "PROJECT RULE: answer in one short line.\n@extra.md\n");
    ws.write("extra.md", "IMPORTED NOTE: use tabs.\n");
    ws.write(
        ".claude/commands/fix.md",
        "---\ndescription: Fix something\nallowed-tools: Read, Edit\n---\nFix $ARGUMENTS and nothing else.\n",
    );
    ws.write(
        ".claude/skills/demo/SKILL.md",
        "---\nname: demo\ndescription: Demo skill for tests\n---\nDemo skill body.\n",
    );
    ws.write(
        ".claude/agents/helper.md",
        "---\nname: helper\ndescription: Helps with tests\ntools: Read, Grep\n---\nYou are a test helper.\n",
    );
    ws.write(".claude/settings.json", r#"{"model":"sonnet"}"#);
    let server = MockServer::start(vec![mock::text_response("fixed")]).unwrap();
    let output = ws.run(&server.url, &["-p", "/fix the tests", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let request = &server.requests()[0].body;
    assert_eq!(
        request["model"], "claude-sonnet-5-5",
        "settings model alias is resolved"
    );
    let system = request["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("PROJECT RULE: answer in one short line."), "{system}");
    assert!(system.contains("IMPORTED NOTE: use tabs."), "{system}");
    assert!(system.contains("- demo: Demo skill for tests"), "{system}");
    assert!(system.contains("- helper: Helps with tests"), "{system}");
    assert!(system.contains("Permission mode: default"), "{system}");
    assert_eq!(
        request["messages"][0]["content"][0]["text"],
        "Fix the tests and nothing else."
    );
}

#[test]
fn plan_mode_blocks_writes_and_bash() {
    let ws = Workspace::new("plan");
    ws.write("f.txt", "original\n");
    let server = MockServer::start(vec![
        mock::tool_use_response(&[
            ("t1", "Write", json!({"file_path": "f.txt", "content": "changed"})),
            ("t2", "Bash", json!({"command": "echo nope > g.txt"})),
            ("t3", "Read", json!({"file_path": "f.txt"})),
        ]),
        mock::text_response("planned"),
    ])
    .unwrap();
    let output = ws.run(
        &server.url,
        &["-p", "plan it", "--permission-mode", "plan", "--output-format", "json"],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    assert_eq!(std::fs::read_to_string(ws.cwd.join("f.txt")).unwrap(), "original\n");
    assert!(!ws.cwd.join("g.txt").exists());
    let requests = server.requests();
    let results = tool_result_blocks(&requests[1].body);
    assert_eq!(results.len(), 3);
    assert!(results[0]["content"]
        .as_str()
        .unwrap()
        .contains("plan mode is read-only"));
    assert!(results[1]["content"]
        .as_str()
        .unwrap()
        .contains("plan mode is read-only"));
    assert!(results[2]["content"].as_str().unwrap().contains("original"));
    let system = requests[0].body["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("You are in plan mode"));
}

#[test]
fn max_turns_caps_the_loop_and_reports_error_max_turns() {
    let ws = Workspace::new("maxturns");
    let forever = mock::tool_use_response(&[("t1", "LS", json!({}))]);
    let server = MockServer::start(vec![forever]).unwrap();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "keep going",
            "--permission-mode",
            "plan",
            "--max-turns",
            "2",
            "--output-format",
            "json",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(server.requests().len(), 2);
    let result = stdout_json(&output);
    assert_eq!(result["subtype"], "error_max_turns");
    assert_eq!(result["num_turns"], 2);
}

#[test]
fn missing_credentials_is_a_clear_error() {
    let ws = Workspace::new("nocreds");
    let server = MockServer::start(vec![mock::text_response("unused")]).unwrap();
    let mut cmd = ws.command(&server.url, &["-p", "hi"]);
    cmd.env_remove("ANTHROPIC_API_KEY");
    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = stderr_text(&output);
    assert!(err.contains("no credentials"), "{err}");
    assert_eq!(server.requests().len(), 0);
}

#[test]
fn api_error_is_reported_not_hidden() {
    let ws = Workspace::new("apierr");
    let server = MockServer::start(vec![mock::error_response(400, "invalid_request_error", "bad things")]).unwrap();
    let output = ws.run(&server.url, &["-p", "hi"]);
    assert_eq!(output.status.code(), Some(1));
    let err = stderr_text(&output);
    assert!(err.contains("API error (400)") || err.contains("bad things"), "{err}");
}

#[test]
fn repl_handles_slash_commands_from_piped_stdin() {
    let ws = Workspace::new("repl");
    ws.write("CLAUDE.md", "REPL MEMORY LINE\n");
    let server = MockServer::start(vec![mock::text_response("unused")]).unwrap();
    let mut cmd = ws.command(&server.url, &[]);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(b"/help\n/doctor\n/permissions\n/cost\n/model haiku\n/agents\n/skills\n/memory\n/exit\n")
            .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let out = stdout_text(&output);
    let err = stderr_text(&output);
    assert!(out.contains("/compact"), "help output: {out}");
    assert!(out.contains("[ok] credentials"), "doctor output: {out}");
    assert!(out.contains("Mode: default"), "permissions output: {out}");
    assert!(out.contains("Model set to claude-haiku-5-5."), "{out}");
    assert!(
        out.contains("REPL MEMORY LINE") || out.contains("characters loaded"),
        "{out}"
    );
    assert!(err.contains('>'), "REPL prompt should be on stderr: {err}");
    assert_eq!(server.requests().len(), 0, "no model call was made");
}

#[test]
fn help_and_version_work_without_credentials() {
    let ws = Workspace::new("help");
    let output = ws.run("http://127.0.0.1:9", &["--help"]);
    assert!(output.status.success());
    let text = stdout_text(&output);
    for flag in [
        "--print",
        "--model",
        "--permission-mode",
        "--resume",
        "--continue",
        "--cwd",
        "--max-turns",
        "--output-format",
    ] {
        assert!(text.contains(flag), "help misses {flag}");
    }
    let version = ws.run("http://127.0.0.1:9", &["--version"]);
    assert!(version.status.success());
    let vtext = stdout_text(&version);
    let expected = format!("claude-code-rs {}", env!("CARGO_PKG_VERSION"));
    assert!(vtext.contains(&expected), "{vtext}");
}

#[test]
fn parallel_read_only_calls_run_in_one_batch() {
    let ws = Workspace::new("parallel");
    ws.write("a.txt", "alpha body\n");
    ws.write("b.txt", "beta body\n");
    let server = MockServer::start(vec![
        mock::tool_use_response(&[
            ("t1", "Read", json!({"file_path": "a.txt"})),
            ("t2", "Read", json!({"file_path": "b.txt"})),
        ]),
        mock::text_response("both read"),
    ])
    .unwrap();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "read both",
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "json",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_result_blocks(&requests[1].body);
    assert_eq!(results.len(), 2);
    assert!(results[0]["content"].as_str().unwrap().contains("alpha body"));
    assert!(results[1]["content"].as_str().unwrap().contains("beta body"));
}

#[test]
fn task_tool_spawns_a_subagent_with_its_own_context() {
    let ws = Workspace::new("task");
    ws.write("data.txt", "subagent sees this\n");
    let server = MockServer::start(vec![
        // Main agent asks for a Task.
        mock::tool_use_response(&[(
            "t1",
            "Task",
            json!({"description": "read data", "prompt": "Read data.txt and summarise it."}),
        )]),
        // Subagent reads the file.
        mock::tool_use_response(&[("s1", "Read", json!({"file_path": "data.txt"}))]),
        // Subagent finishes.
        mock::text_response("Subagent summary: the file says subagent sees this."),
        // Main agent finishes with the summary.
        mock::text_response("Main done."),
    ])
    .unwrap();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "use a subagent",
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "json",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    assert_eq!(requests.len(), 4, "stderr: {}", stderr_text(&output));

    // The subagent request starts from a fresh context: only its prompt.
    let sub_request = &requests[1].body;
    let sub_messages = sub_request["messages"].as_array().unwrap();
    assert_eq!(sub_messages.len(), 1);
    assert_eq!(sub_messages[0]["content"][0]["text"], "Read data.txt and summarise it.");
    assert!(sub_request["system"][0]["text"]
        .as_str()
        .unwrap()
        .contains("You are a subagent launched by claude-code-rs"));
    // The subagent cannot spawn another subagent at depth 1.
    let sub_tools: Vec<String> = sub_request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(!sub_tools.contains(&"Task".to_string()), "tools: {sub_tools:?}");

    // The main agent receives the subagent summary as the tool result.
    let main_second = &requests[3].body;
    let results = tool_result_blocks(main_second);
    assert!(results[0]["content"]
        .as_str()
        .unwrap()
        .contains("Subagent summary: the file says subagent sees this."));
    assert!(results[0]["content"]
        .as_str()
        .unwrap()
        .contains("Subagent 'general-purpose' finished"));
    assert_eq!(stdout_json(&output)["result"], "Main done.");
}

#[test]
fn max_turns_can_stop_before_any_api_call_when_zero_is_clamped() {
    // --max-turns 0 is clamped to 1: one model call, then the cap stops the loop.
    let ws = Workspace::new("clamp");
    let respond = mock::tool_use_response(&[("t1", "LS", json!({}))]);
    let server = MockServer::start(vec![respond]).unwrap();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "x",
            "--permission-mode",
            "plan",
            "--max-turns",
            "0",
            "--output-format",
            "json",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(server.requests().len(), 1);
    assert_eq!(stdout_json(&output)["subtype"], "error_max_turns");
}

#[test]
fn bash_timeout_is_enforced() {
    let ws = Workspace::new("timeout");
    let sleep_cmd = if cfg!(windows) {
        "%SystemRoot%\\System32\\ping.exe -n 31 127.0.0.1 >nul"
    } else {
        "sleep 30"
    };
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("t1", "Bash", json!({"command": sleep_cmd, "timeout": 1000}))]),
        mock::text_response("timed out"),
    ])
    .unwrap();
    let started = std::time::Instant::now();
    let output = ws.run(
        &server.url,
        &[
            "-p",
            "sleep",
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "json",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    assert!(started.elapsed() < Duration::from_secs(15), "timeout not enforced");
    let requests = server.requests();
    let results = tool_result_blocks(&requests[1].body);
    let content = results[0]["content"].as_str().unwrap();
    assert!(content.contains("timed out after 1000 ms"), "{content}");
    assert_eq!(results[0]["is_error"], true);
}
