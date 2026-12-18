//! MCP client integration tests: the real binary connects to the bundled
//! `examples/mock_mcp` stdio server through `.mcp.json`, registers
//! `mcp__mock__*` tools and obeys permission rules on their names.

mod common;

use claude_code_rs::mock::{self, MockServer};
use common::{example_binary, stderr_text, stdout_text, Workspace};
use serde_json::{json, Value};
use std::process::Output;

fn parse_json(output: &Output) -> Value {
    serde_json::from_str(stdout_text(output).trim())
        .unwrap_or_else(|err| panic!("stdout was not JSON ({err}): {}", stdout_text(output)))
}

fn tool_result_blocks(request: &Value) -> Vec<Value> {
    request["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .flat_map(|msg| msg["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == "tool_result")
        .collect()
}

fn workspace_with_mock_mcp(tag: &str) -> Workspace {
    let ws = Workspace::new(tag);
    let binary = example_binary("mock_mcp");
    assert!(
        binary.is_file(),
        "examples/mock_mcp was not built at {} (cargo test builds examples)",
        binary.display()
    );
    let config = json!({
        "mcpServers": {
            "mock": {"command": binary.to_string_lossy(), "args": []}
        }
    });
    ws.write(".mcp.json", &config.to_string());
    ws
}

#[test]
fn mcp_stdio_tools_register_and_run() {
    let ws = workspace_with_mock_mcp("mcp-run");
    ws.write(".claude/settings.json", r#"{"permissions":{"allow":["mcp__mock"]}}"#);
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_m1", "mcp__mock__echo", json!({"message": "hello mcp"}))]),
        mock::text_response("mcp done"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "use mcp", "--output-format", "json"]);
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    let result = parse_json(&output);
    assert_eq!(result["result"], "mcp done");
    assert_eq!(result["tool_calls"], 1);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let tools = requests[0].body["tools"].as_array().unwrap();
    let echo = tools
        .iter()
        .find(|tool| tool["name"] == "mcp__mock__echo")
        .expect("mcp__mock__echo must be in the model's tool list");
    assert_eq!(echo["description"], "Echo the message back");
    assert_eq!(echo["input_schema"]["type"], "object");
    assert_eq!(echo["input_schema"]["required"][0], "message");
    assert!(tools.iter().any(|tool| tool["name"] == "mcp__mock__fail"));
    assert_eq!(tools.len(), 18, "16 built-ins + 2 MCP tools");

    let blocks = tool_result_blocks(&requests[1].body);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["tool_use_id"], "toolu_m1");
    assert_eq!(blocks[0]["content"], "echo: hello mcp");
    assert!(blocks[0].get("is_error").is_none());
}

#[test]
fn mcp_tool_deny_rule_wins_over_allow() {
    let ws = workspace_with_mock_mcp("mcp-deny");
    ws.write(
        ".claude/settings.json",
        r#"{"permissions":{"allow":["mcp__mock"],"deny":["mcp__mock__echo"]}}"#,
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_m2", "mcp__mock__echo", json!({"message": "blocked"}))]),
        mock::text_response("denied"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "try mcp", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let blocks = tool_result_blocks(&requests[1].body);
    assert_eq!(blocks[0]["is_error"], true);
    let content = blocks[0]["content"].as_str().unwrap();
    assert!(content.contains("Permission denied"), "{content}");
    assert!(content.contains("mcp__mock__echo"), "{content}");
}

#[test]
fn mcp_tool_error_result_is_an_error() {
    let ws = workspace_with_mock_mcp("mcp-fail");
    ws.write(".claude/settings.json", r#"{"permissions":{"allow":["mcp__mock"]}}"#);
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_m3", "mcp__mock__fail", json!({}))]),
        mock::text_response("handled failure"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "call fail", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let blocks = tool_result_blocks(&requests[1].body);
    assert_eq!(blocks[0]["content"], "the mock tool failed");
    assert_eq!(blocks[0]["is_error"], true);
}

#[test]
fn broken_mcp_server_is_skipped_with_a_note() {
    let ws = Workspace::new("mcp-broken");
    ws.write(
        ".mcp.json",
        r#"{"mcpServers":{"broken":{"command":"/nonexistent/ccrs-no-such-mcp-server"}}}"#,
    );
    let server = MockServer::start(vec![mock::text_response("still works")]).unwrap();
    let output = ws.run(&server.url, &["-p", "hi", "--output-format", "json"]);
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    let result = parse_json(&output);
    assert_eq!(result["result"], "still works");
    let err = stderr_text(&output);
    assert!(err.contains("mcp:"), "{err}");
    assert!(err.contains("broken"), "{err}");
    assert!(err.contains("skipped"), "{err}");
    // No MCP tool reached the request.
    let tools = server.requests()[0].body["tools"].as_array().unwrap().len();
    assert_eq!(tools, 16);
}
