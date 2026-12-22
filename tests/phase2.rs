//! Phase-2 integration tests: SSE streaming, OAuth refresh, WebSearch,
//! WebFetch, output styles, extended thinking, custom-command frontmatter
//! enforcement and the new slash commands. No network, no real credentials.

#![cfg(unix)] // unix-only test harness (chmod +x shims)

mod common;

use claude_code_rs::mock::{self, MockServer};
use common::{stderr_text, stdout_text, Workspace};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Output;

fn event(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn tool_result_contents(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .flat_map(|msg| msg["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == "tool_result")
        .filter_map(|block| block["content"].as_str().map(str::to_string))
        .collect()
}

fn parse_json(output: &Output) -> Value {
    serde_json::from_str(stdout_text(output).trim())
        .unwrap_or_else(|err| panic!("stdout was not JSON ({err}): {}", stdout_text(output)))
}

fn serve_once(body: &'static str, content_type: &'static str) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://127.0.0.1:{port}"), handle)
}

#[test]
fn streaming_sse_rebuilds_text_and_tool_input() {
    let ws = Workspace::new("sse");
    ws.write("a.txt", "file body line\n");
    let events = vec![
        event(
            "message_start",
            json!({"type":"message_start","message":{"id":"msg_stream","model":"claude-sonnet-5-5","usage":{"input_tokens":7,"cache_creation_input_tokens":0,"cache_read_input_tokens":3,"output_tokens":0}}}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Stream"}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ing works"}}),
        ),
        event("content_block_stop", json!({"type":"content_block_stop","index":0})),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_s1","name":"Read","input":{}}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file_"}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"path\":\"a.txt\"}"}}),
        ),
        event("content_block_stop", json!({"type":"content_block_stop","index":1})),
        event(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}),
        ),
        event("message_stop", json!({"type":"message_stop"})),
    ];
    let server = MockServer::start(vec![
        mock::stream_response(events),
        mock::text_response("streamed and read"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "read it", "--output-format", "json"]);
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    let result = parse_json(&output);
    assert_eq!(result["result"], "streamed and read");
    assert_eq!(result["num_turns"], 2);
    assert_eq!(result["tool_calls"], 1);
    assert_eq!(result["usage"]["input_tokens"], 19);
    assert_eq!(result["usage"]["cache_read_input_tokens"], 3);
    assert_eq!(result["usage"]["output_tokens"], 20);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["stream"], true);
    let assistant = &requests[1].body["messages"][1];
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["content"][0]["type"], "text");
    assert_eq!(assistant["content"][0]["text"], "Streaming works");
    assert_eq!(assistant["content"][1]["type"], "tool_use");
    assert_eq!(assistant["content"][1]["id"], "toolu_s1");
    assert_eq!(assistant["content"][1]["name"], "Read");
    assert_eq!(assistant["content"][1]["input"]["file_path"], "a.txt");
    let results = tool_result_contents(&requests[1].body);
    assert!(results[0].contains("1\u{2192}file body line"), "{}", results[0]);
}

#[test]
fn streamed_text_reaches_stdout_once() {
    let ws = Workspace::new("sse-stdout");
    let events = vec![
        event(
            "message_start",
            json!({"type":"message_start","message":{"id":"m","model":"claude-sonnet-5-5","usage":{"input_tokens":3,"output_tokens":0}}}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello streamed "}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"world"}}),
        ),
        event("content_block_stop", json!({"type":"content_block_stop","index":0})),
        event(
            "content_block_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
        ),
        event("message_stop", json!({"type":"message_stop"})),
    ];
    let server = MockServer::start(vec![mock::stream_response(events)]).unwrap();
    let output = ws.run(&server.url, &["-p", "hi"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let stdout = stdout_text(&output);
    assert_eq!(stdout.trim_end(), "Hello streamed world");
    assert_eq!(
        stdout.matches("Hello").count(),
        1,
        "text must not be printed twice: {stdout:?}"
    );
}

#[test]
fn non_stream_path_still_works() {
    let ws = Workspace::new("nostream");
    let server = MockServer::start(vec![mock::text_response("plain reply")]).unwrap();
    let output = ws.run(&server.url, &["-p", "hi", "--no-stream", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let result = parse_json(&output);
    assert_eq!(result["result"], "plain reply");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].body.get("stream").is_none(),
        "no-stream must not send stream: true"
    );
}

#[test]
fn stream_error_event_is_reported() {
    let ws = Workspace::new("sse-error");
    let events = vec![
        event(
            "message_start",
            json!({"type":"message_start","message":{"id":"m","model":"claude-sonnet-5-5","usage":{"input_tokens":1}}}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
        ),
        event(
            "error",
            json!({"type":"error","error":{"type":"overloaded_error","message":"overloaded mid-stream"}}),
        ),
    ];
    let server = MockServer::start(vec![mock::stream_response(events)]).unwrap();
    let output = ws.run(&server.url, &["-p", "hi"]);
    assert_eq!(output.status.code(), Some(1));
    let err = stderr_text(&output);
    assert!(err.contains("overloaded mid-stream"), "{err}");
    assert!(err.contains("API stream error"), "{err}");
}

#[test]
fn oauth_refresh_updates_file_and_uses_new_token() {
    let ws = Workspace::new("oauth-refresh");
    ws.write_home(
        ".claude/.credentials.json",
        r#"{"claudeAiOauth":{"accessToken":"old-token","refreshToken":"r-token","expiresAt":1,"scopes":["user:inference"],"subscriptionType":"max"}}"#,
    );
    let server = MockServer::start(vec![
        json!({
            "__path": "/v1/oauth/token",
            "access_token": "fresh-token",
            "refresh_token": "fresh-refresh",
            "expires_in": 3600,
            "token_type": "Bearer"
        }),
        mock::text_response("refreshed ok"),
    ])
    .unwrap();
    let mut cmd = ws.command(&server.url, &["-p", "hi", "--output-format", "json"]);
    cmd.env_remove("ANTHROPIC_API_KEY");
    cmd.env("CLAUDE_CODE_RS_OAUTH_URL", format!("{}/v1/oauth/token", server.url));
    let output = cmd.output().expect("binary runs");
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    let result = parse_json(&output);
    assert_eq!(result["result"], "refreshed ok");

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "each: {requests:?}");
    assert_eq!(requests[0].path, "/v1/oauth/token");
    assert_eq!(requests[0].body["grant_type"], "refresh_token");
    assert_eq!(requests[0].body["refresh_token"], "r-token");
    assert_eq!(requests[0].body["client_id"], claude_code_rs::oauth::CLIENT_ID);
    assert_eq!(requests[1].path, "/v1/messages");
    assert_eq!(
        requests[1].headers.get("authorization").map(String::as_str),
        Some("Bearer fresh-token")
    );
    assert_eq!(
        requests[1].headers.get("anthropic-beta").map(String::as_str),
        Some(claude_code_rs::api::OAUTH_BETA)
    );
    assert!(!requests[1].headers.contains_key("x-api-key"));

    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(ws.home.join(".claude/.credentials.json")).unwrap()).unwrap();
    assert_eq!(written["claudeAiOauth"]["accessToken"], "fresh-token");
    assert_eq!(written["claudeAiOauth"]["refreshToken"], "fresh-refresh");
    assert_eq!(written["claudeAiOauth"]["subscriptionType"], "max");
    assert!(written["claudeAiOauth"]["expiresAt"].as_u64().unwrap() > 1_000_000_000_000);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(ws.home.join(".claude/.credentials.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}

#[test]
fn oauth_refresh_failure_is_explained() {
    let ws = Workspace::new("oauth-fail");
    ws.write_home(
        ".claude/.credentials.json",
        r#"{"claudeAiOauth":{"accessToken":"old-token","refreshToken":"r-token","expiresAt":1}}"#,
    );
    let server = MockServer::start(vec![
        json!({
            "__path": "/v1/oauth/token",
            "__status": 400,
            "error": "invalid_grant",
            "error_description": "refresh token revoked"
        }),
        mock::text_response("should not be reached"),
    ])
    .unwrap();
    let mut cmd = ws.command(&server.url, &["-p", "hi"]);
    cmd.env_remove("ANTHROPIC_API_KEY");
    cmd.env("CLAUDE_CODE_RS_OAUTH_URL", format!("{}/v1/oauth/token", server.url));
    let output = cmd.output().expect("binary runs");
    assert_eq!(output.status.code(), Some(1));
    let err = stderr_text(&output);
    assert!(err.contains("OAuth token refresh failed"), "{err}");
    assert!(err.contains("invalid_grant"), "{err}");
    assert!(err.contains("run `claude` to sign in again"), "{err}");
    assert_eq!(server.requests().len(), 1, "no message request after a failed refresh");
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(ws.home.join(".claude/.credentials.json")).unwrap()).unwrap();
    assert_eq!(written["claudeAiOauth"]["accessToken"], "old-token");
}

#[test]
fn websearch_uses_tavily_key_against_a_local_mock() {
    let ws = Workspace::new("websearch");
    let server = MockServer::start(vec![
        json!({
            "__path": "/search",
            "answer": "Rust is a systems language.",
            "results": [
                {"title": "Rust", "url": "https://example.com/rust", "content": "A snippet about rust"}
            ]
        }),
        mock::tool_use_response(&[("toolu_w1", "WebSearch", json!({"query": "rust cli", "max_results": 3}))]),
        mock::text_response("searched"),
    ])
    .unwrap();
    let mut cmd = ws.command(&server.url, &["-p", "search it", "--output-format", "json"]);
    cmd.env("TAVILY_API_KEY", "test-key");
    cmd.env("CLAUDE_CODE_RS_WEBSEARCH_URL", format!("{}/search", server.url));
    let output = cmd.output().expect("binary runs");
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    let result = parse_json(&output);
    assert_eq!(result["result"], "searched");
    assert_eq!(result["tool_calls"], 1);
    let requests = server.requests();
    assert_eq!(requests.len(), 3, "two model calls + the search");
    let search = requests
        .iter()
        .find(|r| r.path.starts_with("/search"))
        .unwrap_or_else(|| {
            panic!(
                "no search request in {:?}",
                requests.iter().map(|r| &r.path).collect::<Vec<_>>()
            )
        });
    assert_eq!(search.body["query"], "rust cli");
    assert_eq!(search.body["api_key"], "test-key");
    assert_eq!(search.body["max_results"], 3);
    let results = tool_result_contents(&requests[2].body);
    assert!(results[0].contains("Search results for \"rust cli\""), "{}", results[0]);
    assert!(results[0].contains("Rust is a systems language."), "{}", results[0]);
    assert!(results[0].contains("https://example.com/rust"), "{}", results[0]);
    assert!(results[0].contains("A snippet about rust"), "{}", results[0]);
}

#[test]
fn websearch_without_key_explains_what_to_set() {
    let ws = Workspace::new("websearch-nokey");
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_w2", "WebSearch", json!({"query": "anything"}))]),
        mock::text_response("explained"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "search", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let results = tool_result_contents(&requests[1].body);
    assert!(results[0].contains("WebSearch is not configured"), "{}", results[0]);
    assert!(results[0].contains("TAVILY_API_KEY"), "{}", results[0]);
    assert!(results[0].contains("BRAVE_SEARCH_API_KEY"), "{}", results[0]);
}

#[test]
fn webfetch_reads_a_local_http_server() {
    let ws = Workspace::new("webfetch");
    let (url, handle) = serve_once(
        "<html><head><style>p{color:red}</style><script>bad()</script></head><body><h1>Hello fetch</h1><p>Second &amp; last</p></body></html>",
        "text/html",
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_f1", "WebFetch", json!({"url": format!("{url}/page")}))]),
        mock::text_response("fetched"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "fetch", "--output-format", "json"]);
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    handle.join().ok();
    let requests = server.requests();
    let results = tool_result_contents(&requests[1].body);
    assert!(results[0].contains("Fetched http://127.0.0.1"), "{}", results[0]);
    assert!(results[0].contains("Hello fetch"), "{}", results[0]);
    assert!(results[0].contains("Second & last"), "{}", results[0]);
    assert!(!results[0].contains("<html>"), "{}", results[0]);
    assert!(!results[0].contains("bad()"), "{}", results[0]);
}

#[test]
fn webfetch_obeys_a_host_deny_rule() {
    let ws = Workspace::new("webfetch-deny");
    ws.write(
        ".claude/settings.json",
        r#"{"permissions":{"deny":["WebFetch(domain:127.0.0.1)"]}}"#,
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_f2", "WebFetch", json!({"url": "http://127.0.0.1:9/blocked"}))]),
        mock::text_response("denied"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "fetch", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let results = tool_result_contents(&requests[1].body);
    assert!(results[0].contains("Permission denied"), "{}", results[0]);
    assert!(results[0].contains("WebFetch(domain:127.0.0.1)"), "{}", results[0]);
}

#[test]
fn custom_command_frontmatter_is_enforced() {
    let ws = Workspace::new("frontmatter");
    ws.write(
        ".claude/commands/limited.md",
        "---\ndescription: Fix with limited tools\nmodel: haiku\nallowed-tools: Read, Grep(**) \n---\nFix $ARGUMENTS now\n",
    );
    let server = MockServer::start(vec![
        mock::tool_use_response(&[("toolu_b1", "Bash", json!({"command": "echo should-not-run"}))]),
        mock::text_response("done"),
    ])
    .unwrap();
    let output = ws.run(&server.url, &["-p", "/limited the file", "--output-format", "json"]);
    assert!(
        output.status.success(),
        "exit {:?}\nstderr: {}\nstdout: {}",
        output.status.code(),
        stderr_text(&output),
        stdout_text(&output)
    );
    let result = parse_json(&output);
    assert_eq!(result["result"], "done");
    assert_eq!(result["model"], "claude-haiku-5-5");
    let requests = server.requests();
    let first = &requests[0];
    assert_eq!(first.body["model"], "claude-haiku-5-5");
    assert_eq!(first.body["messages"][0]["content"][0]["text"], "Fix the file now");
    let tool_names: Vec<&str> = first.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tool_names,
        vec!["Read", "Grep"],
        "allowed-tools must restrict the tool list"
    );
    let results = tool_result_contents(&requests[1].body);
    assert!(results[0].contains("not allowed for this turn"), "{}", results[0]);
    assert!(results[0].contains("Bash"), "{}", results[0]);
}

#[test]
fn output_styles_shape_the_system_prompt() {
    let ws = Workspace::new("styles");
    let server = MockServer::start(vec![mock::text_response("ok")]).unwrap();
    // default: no Output style section.
    let output = ws.run(&server.url, &["-p", "hi", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let default_system = requests[0].body["system"][0]["text"].as_str().unwrap().to_string();
    // Match the exact generated section heading: ancestor CLAUDE.md memory on
    // this machine may itself contain a "## Output style" line.
    assert!(!default_system.contains("\n\n# Output style\n"), "{default_system}");
    assert!(default_system.contains("claude-code-rs, an independent coding agent"));

    // concise built-in.
    let output = ws.run(
        &server.url,
        &["-p", "hi", "--output-style", "concise", "--output-format", "json"],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let concise = requests[1].body["system"][0]["text"].as_str().unwrap().to_string();
    assert!(concise.contains("# Output style"), "{concise}");
    assert!(concise.contains("fewest words"), "{concise}");

    // explanatory built-in.
    let output = ws.run(
        &server.url,
        &["-p", "hi", "--output-style", "explanatory", "--output-format", "json"],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let explanatory = requests[2].body["system"][0]["text"].as_str().unwrap().to_string();
    assert!(explanatory.contains("Explain your work as you go"), "{explanatory}");

    // custom style without keep-coding-instructions replaces the core prompt.
    ws.write(
        ".claude/output-styles/terse.md",
        "---\nname: terse\ndescription: Terse project style\n---\nTERSE STYLE PROMPT ONLY. Keep answers to one line.\n",
    );
    let output = ws.run(
        &server.url,
        &["-p", "hi", "--output-style", "terse", "--output-format", "json"],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let terse = requests[3].body["system"][0]["text"].as_str().unwrap().to_string();
    assert!(terse.starts_with("TERSE STYLE PROMPT ONLY."), "{terse}");
    assert!(!terse.contains("an independent coding agent"), "{terse}");
    assert!(terse.contains("Working directory:"), "{terse}");

    // settings.outputStyle is honoured when the flag is absent.
    ws.write(".claude/settings.json", r#"{"outputStyle":"concise"}"#);
    let output = ws.run(&server.url, &["-p", "hi", "--output-format", "json"]);
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let from_settings = requests[4].body["system"][0]["text"].as_str().unwrap().to_string();
    assert!(from_settings.contains("fewest words"), "{from_settings}");

    // Unknown style is a clear error listing the available names.
    let output = ws.run(&server.url, &["-p", "hi", "--output-style", "loud"]);
    assert_eq!(output.status.code(), Some(1));
    let err = stderr_text(&output);
    assert!(err.contains("unknown output style 'loud'"), "{err}");
    assert!(err.contains("default, explanatory, concise, terse"), "{err}");
}

#[test]
fn thinking_budget_is_sent_and_haiku_is_explained() {
    let ws = Workspace::new("thinking");
    let server = MockServer::start(vec![mock::text_response("thought")]).unwrap();
    let output = ws.run(
        &server.url,
        &["-p", "hi", "--thinking", "8000", "--output-format", "json"],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    let requests = server.requests();
    let body = &requests[0].body;
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 8000);
    assert!(body["max_tokens"].as_u64().unwrap() > 8000);

    let output = ws.run(
        &server.url,
        &[
            "-p",
            "hi",
            "--model",
            "haiku",
            "--thinking",
            "8000",
            "--output-format",
            "json",
        ],
    );
    assert!(output.status.success(), "stderr: {}", stderr_text(&output));
    assert!(
        stderr_text(&output).contains("extended thinking is not enabled"),
        "{}",
        stderr_text(&output)
    );
    let requests = server.requests();
    assert!(
        requests[1].body.get("thinking").is_none(),
        "haiku must not get the thinking parameter"
    );
}

#[test]
fn slash_commands_show_state_and_export_in_the_repl() {
    let ws = Workspace::new("slash");
    let server = MockServer::start(vec![mock::text_response("unused")]).unwrap();
    let mut cmd = ws.command(&server.url, &[]);
    cmd.env_remove("ANTHROPIC_API_KEY");
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().expect("binary runs");
    {
        use std::io::Write as _;
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(b"/help\n/login\n/config\n/status\n/export\n/diff\n/exit\n")
            .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    let out = stdout_text(&output);
    assert!(out.contains("/login"), "{out}");
    assert!(out.contains("Credentials: none found"), "{out}");
    assert!(out.contains("Credential file:"), "{out}");
    assert!(out.contains("run `claude`"), "{out}");
    assert!(out.contains("Model: claude-sonnet-5-5"), "{out}");
    assert!(out.contains("Permission mode: default"), "{out}");
    assert!(out.contains("Output style: default"), "{out}");
    assert!(out.contains("Streaming: on (SSE)"), "{out}");
    assert!(out.contains("Session: "), "{out}");
    assert!(out.contains("Background tasks: none"), "{out}");
    assert!(out.contains("Exported 0 message(s) to"), "{out}");
    assert!(
        out.contains("git status:") || out.contains("Not a git repository"),
        "{out}"
    );
    // The export file landed under the tool's own state directory.
    let exports = ws.home.join(".claude-code-rs").join("exports");
    let files: Vec<_> = std::fs::read_dir(&exports)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert_eq!(files.len(), 1, "exports: {files:?}");
    let markdown = std::fs::read_to_string(&files[0]).unwrap();
    assert!(markdown.starts_with("# claude-code-rs transcript"));
    assert_eq!(server.requests().len(), 0, "local commands must not call the model");
}
