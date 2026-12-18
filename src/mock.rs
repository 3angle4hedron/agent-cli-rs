//! A tiny local HTTP server that stands in for the Anthropic Messages API.
//!
//! Used by the integration tests, `examples/mock_server.rs` and the demo
//! script. It listens on 127.0.0.1, accepts `POST /v1/messages`, records each
//! request (headers and JSON body) and answers with the next scripted response
//! (repeating the last one once the script runs out). No network access is
//! needed to test the full tool loop.

use serde_json::{json, Value};
use std::collections::BTreeMap;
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
            let mut index = 0usize;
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
                        if raw.method == "POST" && raw.path.starts_with("/v1/messages") {
                            if let Ok(mut list) = thread_requests.lock() {
                                list.push(recorded);
                            }
                            let response = if responses.is_empty() {
                                text_response("(mock has no scripted response)")
                            } else {
                                responses[index.min(responses.len() - 1)].clone()
                            };
                            let status = response
                                .get("__status")
                                .and_then(|s| s.as_u64())
                                .map(|s| s as u16)
                                .unwrap_or(200);
                            let mut payload = response;
                            if let Some(map) = payload.as_object_mut() {
                                map.remove("__status");
                            }
                            write_response(&mut stream, status, &payload.to_string());
                            index += 1;
                            if max_requests > 0 && index >= max_requests {
                                break;
                            }
                        } else {
                            let not_found = json!({"type": "error", "error": {"type": "not_found", "message": "mock only serves POST /v1/messages"}});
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
