//! A tiny local HTTP server that stands in for the Anthropic Messages API.
//!
//! Used by the integration tests, `examples/mock_server.rs` and the demo
//! script. It listens on 127.0.0.1, accepts `POST` requests, records each
//! request (headers and JSON body) and answers with the next scripted response
//! (repeating the last one once the script runs out). No network access is
//! needed to test the full tool loop.
//!
//! Script entries are JSON response bodies, with optional control keys:
//! - `__status`: HTTP status to send (removed from the body).
//! - `__path`: path prefix this entry answers (default `/v1/messages`).
//! - `__sse`: array of raw SSE event blocks (`"event: ...\ndata: ...\n\n"`);
//!   sent as an `event-stream` instead of JSON.
//!
//! When the request body has `"stream": true` and the scripted entry is a
//! normal Messages JSON response, the mock converts that response into an
//! equivalent SSE event sequence (text and tool input split into chunks), so
//! streaming clients are exercised by every script.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the mock received for one request.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// HTTP method.
    pub method: String,
    /// Request path.
    pub path: String,
    /// Lower-cased header names to values.
    pub headers: BTreeMap<String, String>,
    /// Parsed JSON body (or `Null` when the body was not JSON).
    pub body: Value,
}

/// Handle to a running mock server. Shuts down when dropped or on `shutdown`.
pub struct MockServer {
    /// Base URL to pass as `CLAUDE_CODE_RS_BASE_URL` (e.g. `http://127.0.0.1:34567`).
    pub url: String,
    /// Port the server listens on.
    pub port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for MockServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockServer").field("url", &self.url).finish()
    }
}

struct RawRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn read_request(stream: &mut TcpStream) -> Option<RawRequest> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(end) = find_header_end(&buf) {
            header_end = end;
            break;
        }
        if buf.len() > 1024 * 1024 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Some(RawRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_response(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        400 => "Bad Request",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Write SSE events as a chunked `text/event-stream` response, flushing each
/// event separately so a streaming client can surface deltas as they arrive.
fn write_sse(stream: &mut TcpStream, events: &[String]) {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.flush();
    for event in events {
        let chunk = format!("{:x}\r\n{}\r\n", event.len(), event);
        let _ = stream.write_all(chunk.as_bytes());
        let _ = stream.flush();
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

fn split_chunks(text: &str, parts: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let size = (chars.len() / parts.max(1)).max(1);
    chars.chunks(size).map(|chunk| chunk.iter().collect()).collect()
}

fn sse_event(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// Convert a non-streaming Messages response into the SSE events the API
/// would send for it (text and tool input split into chunks).
pub fn to_sse_events(message: &Value) -> Vec<String> {
    let mut events: Vec<String> = Vec::new();
    let usage = message.get("usage").cloned().unwrap_or_else(|| json!({}));
    let start_usage = json!({
        "input_tokens": usage.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        "output_tokens": 0,
        "cache_creation_input_tokens": usage.get("cache_creation_input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        "cache_read_input_tokens": usage.get("cache_read_input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
    });
    events.push(sse_event(
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": message.get("id").cloned().unwrap_or(json!("msg_mock")),
                "type": "message",
                "role": "assistant",
                "model": message.get("model").cloned().unwrap_or(json!("claude-sonnet-5-5")),
                "content": [],
                "stop_reason": null,
                "usage": start_usage,
            }
        }),
    ));
    if let Some(blocks) = message.get("content").and_then(|c| c.as_array()) {
        for (index, block) in blocks.iter().enumerate() {
            let kind = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match kind {
                "text" => {
                    let text = block.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    events.push(sse_event(
                        "content_block_start",
                        json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
                    ));
                    for chunk in split_chunks(text, 3) {
                        events.push(sse_event(
                            "content_block_delta",
                            json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":chunk}}),
                        ));
                    }
                }
                "thinking" => {
                    let text = block.get("thinking").and_then(|v| v.as_str()).unwrap_or("");
                    events.push(sse_event(
                        "content_block_start",
                        json!({"type":"content_block_start","index":index,"content_block":{"type":"thinking","thinking":""}}),
                    ));
                    for chunk in split_chunks(text, 3) {
                        events.push(sse_event(
                            "content_block_delta",
                            json!({"type":"content_block_delta","index":index,"delta":{"type":"thinking_delta","thinking":chunk}}),
                        ));
                    }
                }
                "tool_use" => {
                    let id = block.get("id").cloned().unwrap_or(json!("toolu_mock"));
                    let name = block.get("name").cloned().unwrap_or(json!("Read"));
                    events.push(sse_event(
                        "content_block_start",
                        json!({
                            "type": "content_block_start",
                            "index": index,
                            "content_block": {"type": "tool_use", "id": id, "name": name, "input": {}}
                        }),
                    ));
                    let input = block.get("input").cloned().unwrap_or(json!({}));
                    let serialized = if input.is_object() && input.as_object().map(|m| m.is_empty()).unwrap_or(false) {
                        String::new()
                    } else {
                        input.to_string()
                    };
                    for chunk in split_chunks(&serialized, 2) {
                        events.push(sse_event(
                            "content_block_delta",
                            json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":chunk}}),
                        ));
                    }
                }
                _ => {
                    events.push(sse_event(
                        "content_block_start",
                        json!({"type":"content_block_start","index":index,"content_block":block}),
                    ));
                }
            }
            events.push(sse_event(
                "content_block_stop",
                json!({"type":"content_block_stop","index":index}),
            ));
        }
    }
    events.push(sse_event(
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": message.get("stop_reason").cloned().unwrap_or(json!("end_turn")),
                "stop_sequence": null
            },
            "usage": {"output_tokens": usage.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0)}
        }),
    ));
    events.push(sse_event("message_stop", json!({"type": "message_stop"})));
    events
}

/// Script entry that answers with an explicit list of SSE event blocks.
pub fn stream_response(events: Vec<String>) -> Value {
    json!({"__sse": events})
}

impl MockServer {
    /// Start on an ephemeral port with a response script.
    pub fn start(responses: Vec<Value>) -> std::io::Result<MockServer> {
        MockServer::start_with(responses, 0, None, 0)
    }

    /// Start with full control: `port` 0 picks a free port, `max_requests`
    /// 0 means keep serving until dropped, and `log` appends each recorded
    /// request as a JSON line.
    pub fn start_with(
        responses: Vec<Value>,
        max_requests: usize,
        log: Option<PathBuf>,
        port: u16,
    ) -> std::io::Result<MockServer> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        listener.set_nonblocking(true)?;
        let local = listener.local_addr()?;
        let port = local.port();
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut total = 0usize;
            let mut path_counts: HashMap<String, usize> = HashMap::new();
            loop {
                if thread_stop.load(Ordering::Relaxed) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let Some(raw) = read_request(&mut stream) else {
                            continue;
                        };
                        let body: Value = serde_json::from_slice(&raw.body).unwrap_or(Value::Null);
                        let wants_stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
                        let recorded = RecordedRequest {
                            method: raw.method.clone(),
                            path: raw.path.clone(),
                            headers: raw.headers.clone(),
                            body,
                        };
                        if let Some(log_path) = &log {
                            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(log_path) {
                                let line = json!({
                                    "method": recorded.method,
                                    "path": recorded.path,
                                    "headers": recorded.headers,
                                    "body": recorded.body,
                                });
                                let _ = writeln!(file, "{line}");
                            }
                        }
                        let candidates: Vec<usize> = (0..responses.len())
                            .filter(|i| {
                                let prefix = responses[*i]
                                    .get("__path")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("/v1/messages");
                                raw.path.starts_with(prefix)
                            })
                            .collect();
                        if raw.method == "POST" && !candidates.is_empty()
                            || (raw.method == "POST" && raw.path.starts_with("/v1/messages"))
                        {
                            if let Ok(mut list) = thread_requests.lock() {
                                list.push(recorded);
                            }
                            let response = if candidates.is_empty() {
                                text_response("(mock has no scripted response)")
                            } else {
                                let slot = path_counts.entry(raw.path.clone()).or_insert(0);
                                let choice = candidates[(*slot).min(candidates.len() - 1)];
                                *slot += 1;
                                responses[choice].clone()
                            };
                            let status = response
                                .get("__status")
                                .and_then(|s| s.as_u64())
                                .map(|s| s as u16)
                                .unwrap_or(200);
                            let explicit_sse: Option<Vec<String>> = response
                                .get("__sse")
                                .and_then(|s| s.as_array())
                                .map(|list| list.iter().filter_map(|e| e.as_str().map(|s| s.to_string())).collect());
                            let mut payload = response;
                            if let Some(map) = payload.as_object_mut() {
                                map.remove("__status");
                                map.remove("__path");
                                map.remove("__sse");
                            }
                            if let Some(events) = explicit_sse {
                                write_sse(&mut stream, &events);
                            } else if wants_stream && status == 200 && payload.get("content").is_some() {
                                write_sse(&mut stream, &to_sse_events(&payload));
                            } else {
                                write_response(&mut stream, status, &payload.to_string());
                            }
                            total += 1;
                            if max_requests > 0 && total >= max_requests {
                                break;
                            }
                        } else {
                            let not_found = json!({"type": "error", "error": {"type": "not_found", "message": "mock has no scripted response for this path"}});
                            write_response(&mut stream, 404, &not_found.to_string());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Ok(MockServer {
            url: format!("http://127.0.0.1:{port}"),
            port,
            requests,
            stop,
            handle: Some(handle),
        })
    }

    /// Recorded requests so far, in order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().map(|list| list.clone()).unwrap_or_default()
    }

    /// Number of requests recorded so far.
    pub fn request_count(&self) -> usize {
        self.requests.lock().map(|list| list.len()).unwrap_or(0)
    }

    /// Wait until `count` requests have been recorded or the timeout passes.
    pub fn wait_for(&self, count: usize, timeout: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if self.request_count() >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.request_count() >= count
    }

    /// Stop the accept loop and wait for the thread.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A plain text response with end_turn.
pub fn text_response(text: &str) -> Value {
    json!({
        "id": "msg_mock_text",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 12, "output_tokens": 8, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0}
    })
}

/// A response asking for tool calls: `(id, tool_name, input)` triples.
pub fn tool_use_response(calls: &[(&str, &str, Value)]) -> Value {
    let mut content: Vec<Value> = Vec::new();
    for (id, name, input) in calls {
        content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
    }
    json!({
        "id": "msg_mock_tools",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": content,
        "stop_reason": "tool_use",
        "stop_sequence": null,
        "usage": {"input_tokens": 20, "output_tokens": 10, "cache_creation_input_tokens": 5, "cache_read_input_tokens": 0}
    })
}

/// An API error response: the mock sends this with HTTP `status` and the
/// standard error body. The `__status` key is consumed by the mock and not
/// sent to the client.
pub fn error_response(status: u16, kind: &str, message: &str) -> Value {
    json!({"__status": status, "type": "error", "error": {"type": kind, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_script_and_records_requests() {
        let server = MockServer::start(vec![
            tool_use_response(&[("toolu_1", "Read", json!({"file_path": "a.txt"}))]),
            text_response("done"),
        ])
        .unwrap();
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let first = http
            .post(format!("{}/v1/messages", server.url))
            .header("x-api-key", "test")
            .json(&json!({"model": "m", "messages": []}))
            .send()
            .unwrap();
        assert_eq!(first.status().as_u16(), 200);
        let body: Value = first.json().unwrap();
        assert_eq!(body["stop_reason"], "tool_use");
        assert_eq!(body["content"][0]["id"], "toolu_1");

        let second = http
            .post(format!("{}/v1/messages", server.url))
            .json(&json!({"model": "m", "messages": []}))
            .send()
            .unwrap();
        let body: Value = second.json().unwrap();
        assert_eq!(body["content"][0]["text"], "done");
        let third = http
            .post(format!("{}/v1/messages", server.url))
            .json(&json!({"model": "m", "messages": []}))
            .send()
            .unwrap();
        let body: Value = third.json().unwrap();
        assert_eq!(body["content"][0]["text"], "done", "script repeats its last response");

        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/v1/messages");
        assert_eq!(requests[0].headers.get("x-api-key").map(String::as_str), Some("test"));
        assert_eq!(requests[0].body["model"], "m");
    }

    #[test]
    fn unknown_path_is_404() {
        let server = MockServer::start(vec![text_response("x")]).unwrap();
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let response = http.get(format!("{}/nope", server.url)).send().unwrap();
        assert_eq!(response.status().as_u16(), 404);
        assert_eq!(server.request_count(), 0);
    }
}
