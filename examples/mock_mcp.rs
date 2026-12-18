//! Minimal MCP (Model Context Protocol) server over stdio for tests and the demo.
//!
//! Speaks newline-delimited JSON-RPC 2.0 on stdin/stdout: `initialize`,
//! `tools/list` (two tools: `echo` and `fail`) and `tools/call`. Nothing here
//! touches the network. Used by `tests/mcp.rs` and the ACP mcpServers test via
//! `.mcp.json` / `session/new.mcpServers`.

use serde_json::{json, Value};
use std::io::{BufRead, Write};

fn handle(message: &Value) -> Option<Value> {
    let method = message.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = message.get("id").cloned()?; // notifications have no id: no reply
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock-mcp", "version": env!("CARGO_PKG_VERSION")}
        }),
        "tools/list" => json!({
            "tools": [
                {
                    "name": "echo",
                    "description": "Echo the message back",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"message": {"type": "string"}},
                        "required": ["message"]
                    }
                },
                {
                    "name": "fail",
                    "description": "Always returns an error",
                    "inputSchema": {"type": "object"}
                }
            ]
        }),
        "tools/call" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let tool = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            match tool {
                "echo" => json!({
                    "content": [{
                        "type": "text",
                        "text": format!("echo: {}", arguments.get("message").and_then(|v| v.as_str()).unwrap_or(""))
                    }]
                }),
                "fail" => json!({
                    "content": [{"type": "text", "text": "the mock tool failed"}],
                    "isError": true
                }),
                other => json!({
                    "content": [{"type": "text", "text": format!("unknown tool '{other}'")}],
                    "isError": true
                }),
            }
        }
        other => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("method '{other}' is not supported")}
            }))
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn main() {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(reply) = handle(&message) else {
            continue;
        };
        if writeln!(stdout, "{reply}").is_err() {
            break;
        }
        let _ = stdout.flush();
    }
}
