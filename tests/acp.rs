//! ACP server integration tests: spawn the real binary with `acp` and speak
//! newline-delimited JSON-RPC over stdio exactly as an ACP client (Hermes'
//! `ACPClient`) does.

use claude_code_rs::mock::{self, MockServer};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

static COUNTER: AtomicU32 = AtomicU32::new(1);

struct Workspace {
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
}

impl Workspace {
    fn new(tag: &str) -> Workspace {
        let root = std::env::temp_dir().join(format!(
            "ccrs-acp-{}-{}-{}",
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

    fn command(&self, server_url: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_claude-code-rs"));
        cmd.args(args);
        cmd.env("HOME", &self.home);
        cmd.env("CLAUDE_CODE_RS_BASE_URL", server_url);
        cmd.env("ANTHROPIC_API_KEY", "test-key");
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

struct AcpProc {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    next_id: i64,
}

impl AcpProc {
    fn spawn(ws: &Workspace, server_url: &str) -> AcpProc {
        let mut cmd = ws.command(server_url, &["acp"]);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn claude-code-rs acp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let line = match line {
                    Ok(line) => line,
                    Err(_) => break,
                };
                if line.trim().is_empty() {
                    continue;
                }
                let value: Value = serde_json::from_str(&line).unwrap_or_else(|_| json!({"raw": line}));
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            let _ = BufReader::new(stderr).lines().count();
        });
        AcpProc {
            child,
            stdin: Some(stdin),
            rx,
            next_id: 1,
        }
    }

    fn send(&mut self, value: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{}", serde_json::to_string(value).unwrap()).unwrap();
        stdin.flush().unwrap();
    }

    fn begin_request(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id.max(1);
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.begin_request(method, params);
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut notifications = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let msg = self
                .rx
                .recv_timeout(remaining)
                .unwrap_or_else(|_| panic!("timed out waiting for {method} response id {id}"));
            if msg.get("id").and_then(|value| value.as_i64()) == Some(id) {
                return (msg, notifications);
            }
            notifications.push(msg);
        }
    }

    fn initialize(&mut self) -> Value {
        let (response, _) = self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": true, "writeTextFile": true}},
                "clientInfo": {"name": "hermes-agent", "title": "Hermes Agent", "version": "0.0.0"}
            }),
        );
        assert!(response.get("error").is_none(), "initialize error: {response}");
        response["result"].clone()
    }

    fn session_new(&mut self, cwd: &std::path::Path) -> Value {
        let (response, _) = self.request("session/new", json!({"cwd": cwd.to_string_lossy(), "mcpServers": []}));
        assert!(response.get("error").is_none(), "session/new error: {response}");
        response["result"].clone()
    }

    fn finish(mut self) -> ExitStatus {
        drop(self.stdin.take());
        self.child.wait().expect("wait for acp process")
    }
}

impl Drop for AcpProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn update_types(notifications: &[Value]) -> Vec<String> {
    notifications
        .iter()
        .filter(|msg| msg.get("method").and_then(|value| value.as_str()) == Some("session/update"))
        .filter_map(|msg| {
            msg.get("params")
                .and_then(|params| params.get("update"))
                .and_then(|update| update.get("sessionUpdate"))
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
        .collect()
}

fn message_text(notifications: &[Value]) -> String {
    notifications
        .iter()
        .filter_map(|msg| {
            let update = msg.get("params")?.get("update")?;
            if update.get("sessionUpdate")?.as_str()? != "agent_message_chunk" {
                return None;
            }
            update.get("content")?.get("text")?.as_str().map(str::to_string)
        })
        .collect::<Vec<_>>()
        .join("")
}

#[test]
fn acp_initialize_new_set_model_and_prompt_with_tool_loop() {
    let ws = Workspace::new("loop");
    ws.write("notes.txt", "hello from file\n");
    let write_cmd = if cfg!(windows) {
        "echo acp-ran> out.txt"
    } else {
        "printf 'acp-ran\\n' > out.txt"
    };
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_1", "Bash", json!({"command": write_cmd}))]),
        mock::text_response("ACP finished: acp-ran"),
    ])
    .unwrap();

    let mut proc = AcpProc::spawn(&ws, &server.url);

    let init = proc.initialize();
    assert_eq!(init["protocolVersion"], 1);
    assert_eq!(init["agentInfo"]["name"], "claude-code-rs");
    assert_eq!(init["agentCapabilities"]["promptCapabilities"]["image"], false);

    let session = proc.session_new(&ws.cwd);
    let session_id = session["sessionId"].as_str().unwrap().to_string();
    assert!(!session_id.is_empty());
    let options = session["configOptions"][0]["options"].as_array().unwrap();
    let values: Vec<&str> = options.iter().map(|o| o["value"].as_str().unwrap()).collect();
    assert_eq!(values, vec!["sonnet", "opus", "haiku", "fable"]);
    assert_eq!(session["configOptions"][0]["id"], "model");
    assert_eq!(session["configOptions"][0]["category"], "model");
    assert_eq!(session["configOptions"][0]["currentValue"], "sonnet");
    assert_eq!(session["models"]["availableModels"].as_array().unwrap().len(), 4);

    // Hermes selects the model with session/set_config_option (configId + value).
    let (selected, _) = proc.request(
        "session/set_config_option",
        json!({"sessionId": session_id, "configId": "model", "value": "haiku"}),
    );
    assert!(selected.get("error").is_none(), "set_config_option error: {selected}");
    assert_eq!(selected["result"]["configOptions"][0]["currentValue"], "haiku");

    let (response, notifications) = proc.request(
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": "do it"}]
        }),
    );
    assert!(response.get("error").is_none(), "prompt error: {response}");
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let kinds = update_types(&notifications);
    assert!(kinds.contains(&"agent_message_chunk".to_string()), "kinds: {kinds:?}");
    assert!(kinds.contains(&"tool_call".to_string()), "kinds: {kinds:?}");
    assert!(kinds.contains(&"tool_call_update".to_string()), "kinds: {kinds:?}");
    assert!(message_text(&notifications).contains("ACP finished: acp-ran"));
    // Streaming surfaces the answer as several agent_message_chunk updates.
    let chunk_count = notifications
        .iter()
        .filter(|msg| {
            msg.get("params")
                .and_then(|params| params.get("update"))
                .and_then(|update| update.get("sessionUpdate"))
                .and_then(|kind| kind.as_str())
                == Some("agent_message_chunk")
        })
        .count();
    assert!(chunk_count >= 2, "expected streamed message chunks, got {chunk_count}");
    let expected_out = if cfg!(windows) { "acp-ran\r\n" } else { "acp-ran\n" };
    assert_eq!(std::fs::read_to_string(ws.cwd.join("out.txt")).unwrap(), expected_out);

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "mock requests: {}", requests.len());
    assert_eq!(requests[0].body["model"], "claude-haiku-5-5");
    assert_eq!(requests[0].body["messages"][0]["content"][0]["text"], "do it");
    assert_eq!(requests[0].body["tools"].as_array().unwrap().len(), 16);
    assert_eq!(requests[1].body["messages"].as_array().unwrap().len(), 3);

    // Legacy session/set_model also works and changes the next prompt's model.
    let (set_model, _) = proc.request("session/set_model", json!({"sessionId": session_id, "modelId": "opus"}));
    assert!(set_model.get("error").is_none(), "set_model error: {set_model}");
    let (response, _) = proc.request(
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "again"}]}),
    );
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].body["model"], "claude-opus-5-5");

    // Unknown methods answer with JSON-RPC method-not-found.
    let (unknown, _) = proc.request("session/load", json!({"sessionId": session_id}));
    assert_eq!(unknown["error"]["code"], -32601);

    let transcripts = ws.transcripts();
    assert_eq!(transcripts.len(), 1, "transcripts: {transcripts:?}");
    assert!(transcripts[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with(&session_id));
    assert!(!ws.home.join(".claude").join("projects").exists());

    let status = proc.finish();
    assert!(status.success(), "exit status: {status:?}");
}

#[test]
fn acp_permission_deny_rule_still_blocks() {
    let ws = Workspace::new("deny");
    ws.write("keep.txt", "keep\n");
    ws.write(".claude/settings.json", r#"{"permissions":{"deny":["Bash(rm:*)"]}}"#);
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_9", "Bash", json!({"command": "rm -rf keep.txt"}))]),
        mock::text_response("blocked"),
    ])
    .unwrap();
    let mut proc = AcpProc::spawn(&ws, &server.url);
    proc.initialize();
    let session = proc.session_new(&ws.cwd);
    let session_id = session["sessionId"].as_str().unwrap();
    let (response, _) = proc.request(
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "delete it"}]}),
    );
    assert!(response.get("error").is_none(), "prompt error: {response}");
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert!(ws.cwd.join("keep.txt").exists(), "deny rule must keep the file");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let tool_result = requests[1].body["messages"][2]["content"][0]["content"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(
        tool_result.contains("Permission denied") && tool_result.contains("denied by permission rule"),
        "tool result: {tool_result}"
    );
    proc.finish();
}

#[test]
fn acp_session_cancel_stops_the_turn() {
    let ws = Workspace::new("cancel");
    let sleep_cmd = if cfg!(windows) {
        "%SystemRoot%\\System32\\ping.exe -n 3 127.0.0.1 >nul"
    } else {
        "sleep 2"
    };
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_1", "Bash", json!({"command": sleep_cmd}))]),
        mock::text_response("should not run"),
    ])
    .unwrap();
    let mut proc = AcpProc::spawn(&ws, &server.url);
    proc.initialize();
    let session = proc.session_new(&ws.cwd);
    let session_id = session["sessionId"].as_str().unwrap().to_string();

    let prompt_id = proc.begin_request(
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "sleep"}]}),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_tool_call = false;
    let response = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let msg = proc
            .rx
            .recv_timeout(remaining)
            .expect("waiting for tool_call notification or prompt response");
        if !saw_tool_call
            && msg.get("method").and_then(|value| value.as_str()) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "tool_call"
        {
            saw_tool_call = true;
            proc.notify("session/cancel", json!({"sessionId": session_id}));
            continue;
        }
        if msg.get("id").and_then(|value| value.as_i64()) == Some(prompt_id) {
            break msg;
        }
    };
    assert!(saw_tool_call, "expected a tool_call notification before cancelling");
    assert!(response.get("error").is_none(), "cancel response error: {response}");
    assert_eq!(response["result"]["stopReason"], "cancelled");
    assert_eq!(
        server.request_count(),
        1,
        "cancelled turn must not call the model again"
    );
    proc.finish();
}

#[test]
fn acp_sessions_keep_separate_history() {
    let ws = Workspace::new("isolation");
    let server = MockServer::start(vec![
        mock::text_response("answer-one"),
        mock::text_response("answer-two"),
    ])
    .unwrap();
    let mut proc = AcpProc::spawn(&ws, &server.url);
    proc.initialize();
    let first = proc.session_new(&ws.cwd);
    let second = proc.session_new(&ws.cwd);
    let first_id = first["sessionId"].as_str().unwrap().to_string();
    let second_id = second["sessionId"].as_str().unwrap().to_string();
    assert_ne!(first_id, second_id);

    let (r1, _) = proc.request(
        "session/prompt",
        json!({"sessionId": first_id, "prompt": [{"type": "text", "text": "first prompt"}]}),
    );
    assert_eq!(r1["result"]["stopReason"], "end_turn");
    let (r2, _) = proc.request(
        "session/prompt",
        json!({"sessionId": second_id, "prompt": [{"type": "text", "text": "second prompt"}]}),
    );
    assert_eq!(r2["result"]["stopReason"], "end_turn");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(requests[1].body["messages"].as_array().unwrap().len(), 1);
    assert_eq!(requests[1].body["messages"][0]["content"][0]["text"], "second prompt");
    proc.finish();
}

fn example_binary(name: &str) -> std::path::PathBuf {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Walk up from the test executable to the cargo target dir and look in its
    // `examples/` directory: the test binary sits in target/<profile>/deps or
    // target/<profile>/build/<crate>/<hash>/out depending on the cargo layout.
    let mut dir = std::env::current_exe().expect("test exe path");
    for _ in 0..8 {
        if !dir.pop() {
            break;
        }
        let mut candidate = dir.join("examples").join(name);
        if cfg!(windows) {
            candidate.set_extension("exe");
        }
        if candidate.is_file() {
            return candidate;
        }
    }
    let status = std::process::Command::new("cargo")
        .args(["build", "--locked", "--example", name])
        .current_dir(&manifest)
        .status()
        .expect("run cargo build --example");
    assert!(status.success(), "cargo build --example {name} failed");
    let mut built = manifest.join("target").join("debug").join("examples").join(name);
    if cfg!(windows) {
        built.set_extension("exe");
    }
    assert!(built.is_file(), "built example {name} missing at {}", built.display());
    built
}

#[test]
fn acp_mcp_servers_are_passed_through() {
    let ws = Workspace::new("mcp");
    let binary = example_binary("mock_mcp");
    assert!(binary.is_file(), "examples/mock_mcp missing at {}", binary.display());
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_a1", "mcp__mock__echo", json!({"message": "acp mcp"}))]),
        mock::text_response("acp mcp done"),
    ])
    .unwrap();
    let mut proc = AcpProc::spawn(&ws, &server.url);
    proc.initialize();
    let (response, _) = proc.request(
        "session/new",
        json!({
            "cwd": ws.cwd.to_string_lossy(),
            "mcpServers": [{
                "name": "mock",
                "command": binary.to_string_lossy(),
                "args": [],
                "env": []
            }]
        }),
    );
    assert!(response.get("error").is_none(), "session/new error: {response}");
    let session_id = response["result"]["sessionId"].as_str().unwrap().to_string();
    let (prompt, notifications) = proc.request(
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "use the mcp tool"}]}),
    );
    assert!(prompt.get("error").is_none(), "prompt error: {prompt}");
    assert_eq!(prompt["result"]["stopReason"], "end_turn");
    assert!(message_text(&notifications).contains("acp mcp done"));
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "stderr?");
    let tools = requests[0].body["tools"].as_array().unwrap();
    assert!(
        tools.iter().any(|tool| tool["name"] == "mcp__mock__echo"),
        "tools: {tools:?}"
    );
    let blocks: Vec<Value> = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|msg| msg["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == "tool_result")
        .collect();
    assert_eq!(blocks[0]["content"], "echo: acp mcp");
    assert_eq!(proc.finish().code(), Some(0));
}
