//! Server-sent events (SSE) parsing and Anthropic Messages stream assembly.
//!
//! The API's streaming mode sends `text/event-stream`: named events
//! (`message_start`, `content_block_start`, `content_block_delta`,
//! `content_block_stop`, `message_delta`, `message_stop`, `ping`, `error`)
//! whose `data:` line is a JSON object. [`read_events`] turns a byte stream
//! into `(event, data)` callbacks and [`Accumulator`] rebuilds the same
//! `MessagesResponse` the non-streaming path returns, surfacing text and
//! thinking deltas as they arrive and accumulating tool-use input JSON from
//! `input_json_delta` fragments.

use crate::types::{Block, MessagesResponse, Usage};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;

/// A piece of assistant output surfaced while the response is still streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delta<'a> {
    /// A text delta (`text_delta`).
    Text(&'a str),
    /// A thinking delta (`thinking_delta`).
    Thinking(&'a str),
}

#[derive(Default)]
struct PendingEvent {
    name: String,
    data: Vec<String>,
    has_data: bool,
}

impl PendingEvent {
    fn reset(&mut self) {
        self.name.clear();
        self.data.clear();
        self.has_data = false;
    }
}

fn dispatch(
    pending: &mut PendingEvent,
    on_event: &mut dyn FnMut(&str, &str) -> Result<(), String>,
) -> Result<(), String> {
    if !pending.has_data && pending.name.is_empty() {
        return Ok(());
    }
    let name = if pending.name.is_empty() {
        "message".to_string()
    } else {
        pending.name.clone()
    };
    let data = pending.data.join("\n");
    let result = on_event(&name, &data);
    pending.reset();
    result
}

fn handle_line(
    line: &str,
    pending: &mut PendingEvent,
    on_event: &mut dyn FnMut(&str, &str) -> Result<(), String>,
) -> Result<(), String> {
    if line.is_empty() {
        return dispatch(pending, on_event);
    }
    if line.starts_with(':') {
        return Ok(());
    }
    let (field, raw_value) = match line.split_once(':') {
        Some((field, value)) => (field, value),
        None => (line, ""),
    };
    let value = raw_value.strip_prefix(' ').unwrap_or(raw_value);
    match field {
        "event" => pending.name = value.to_string(),
        "data" => {
            pending.data.push(value.to_string());
            pending.has_data = true;
        }
        // `id`, `retry` and unknown fields are ignored.
        _ => {}
    }
    Ok(())
}

/// Read an SSE byte stream and call `on_event(event_name, data)` for every
/// event. Lines may be split across reads; `\r\n` and `\n` both end a line.
/// Comments (`:...`) and fields other than `event` / `data` are skipped.
pub fn read_events<R: Read>(
    reader: &mut R,
    on_event: &mut dyn FnMut(&str, &str) -> Result<(), String>,
) -> Result<(), String> {
    let mut buf = [0u8; 8192];
    let mut pending_bytes: Vec<u8> = Vec::new();
    let mut pending = PendingEvent::default();
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|err| format!("cannot read event stream: {err}"))?;
        if read == 0 {
            break;
        }
        pending_bytes.extend_from_slice(&buf[..read]);
        while let Some(pos) = pending_bytes.iter().position(|b| *b == b'\n') {
            let mut line_bytes: Vec<u8> = pending_bytes.drain(..=pos).collect();
            line_bytes.pop();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes).to_string();
            handle_line(&line, &mut pending, on_event)?;
        }
    }
    if !pending_bytes.is_empty() {
        if pending_bytes.last() == Some(&b'\r') {
            pending_bytes.pop();
        }
        let line = String::from_utf8_lossy(&pending_bytes).to_string();
        handle_line(&line, &mut pending, on_event)?;
    }
    dispatch(&mut pending, on_event)?;
    Ok(())
}

enum Builder {
    Text(String),
    Thinking(String),
    Tool { id: String, name: String, json: String },
    Ignored,
}

/// Rebuilds a full `MessagesResponse` from streamed events.
#[derive(Default)]
pub struct Accumulator {
    id: String,
    model: String,
    blocks: Vec<Block>,
    builders: HashMap<u64, Builder>,
    stop_reason: Option<String>,
    usage: Usage,
    started: bool,
    done: bool,
}

impl Accumulator {
    /// Fresh accumulator.
    pub fn new() -> Accumulator {
        Accumulator::default()
    }

    /// True once a `message_stop` event has been seen.
    pub fn is_done(&self) -> bool {
        self.done
    }

    fn append_delta(&mut self, index: u64, delta: &Value, on_delta: &mut dyn FnMut(Delta<'_>)) {
        let kind = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let builder = self.builders.entry(index).or_insert(Builder::Ignored);
        match (kind, builder) {
            ("text_delta", Builder::Text(text)) => {
                if let Some(chunk) = delta.get("text").and_then(|v| v.as_str()) {
                    text.push_str(chunk);
                    if !chunk.is_empty() {
                        on_delta(Delta::Text(chunk));
                    }
                }
            }
            ("thinking_delta", Builder::Thinking(text)) => {
                if let Some(chunk) = delta.get("thinking").and_then(|v| v.as_str()) {
                    text.push_str(chunk);
                    if !chunk.is_empty() {
                        on_delta(Delta::Thinking(chunk));
                    }
                }
            }
            ("input_json_delta", Builder::Tool { json, .. }) => {
                if let Some(chunk) = delta.get("partial_json").and_then(|v| v.as_str()) {
                    json.push_str(chunk);
                }
            }
            // signature_delta, citations_delta and anything else need no state.
            _ => {}
        }
    }

    fn finish_block(&mut self, index: u64) -> Result<(), String> {
        let Some(builder) = self.builders.remove(&index) else {
            return Ok(());
        };
        match builder {
            Builder::Text(text) => {
                if !text.is_empty() {
                    self.blocks.push(Block::text(text));
                }
            }
            Builder::Thinking(text) => {
                if !text.trim().is_empty() {
                    self.blocks.push(Block::Thinking { thinking: text });
                }
            }
            Builder::Tool { id, name, json } => {
                let input = if json.trim().is_empty() {
                    serde_json::json!({})
                } else {
                    serde_json::from_str::<Value>(&json)
                        .map_err(|err| format!("invalid tool input JSON in stream: {err}"))?
                };
                self.blocks.push(Block::tool_use(id, name, input));
            }
            Builder::Ignored => {}
        }
        Ok(())
    }

    /// Feed one SSE event. Deltas are passed to `on_delta` as they are parsed.
    pub fn feed(&mut self, event: &str, data: &str, on_delta: &mut dyn FnMut(Delta<'_>)) -> Result<(), String> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(());
        }
        let value: Value =
            serde_json::from_str(data).map_err(|err| format!("invalid JSON in '{event}' event: {err}"))?;
        let kind = if event.is_empty() || event == "message" {
            value.get("type").and_then(|v| v.as_str()).unwrap_or(event)
        } else {
            event
        };
        match kind {
            "message_start" => {
                self.started = true;
                let message = value.get("message").cloned().unwrap_or(Value::Null);
                if let Some(id) = message.get("id").and_then(|v| v.as_str()) {
                    self.id = id.to_string();
                }
                if let Some(model) = message.get("model").and_then(|v| v.as_str()) {
                    self.model = model.to_string();
                }
                if let Some(usage) = message.get("usage") {
                    merge_usage(&mut self.usage, usage, true);
                }
            }
            "content_block_start" => {
                self.started = true;
                let index = value
                    .get("index")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(self.builders.len() as u64);
                let block = value.get("content_block").cloned().unwrap_or(Value::Null);
                let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                let builder = match block_type {
                    "text" => Builder::Text(block.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string()),
                    "thinking" => {
                        Builder::Thinking(block.get("thinking").and_then(|v| v.as_str()).unwrap_or("").to_string())
                    }
                    "tool_use" => Builder::Tool {
                        id: block.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        name: block.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        json: String::new(),
                    },
                    _ => Builder::Ignored,
                };
                self.builders.insert(index, builder);
            }
            "content_block_delta" => {
                let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                if let Some(delta) = value.get("delta") {
                    self.append_delta(index, delta, on_delta);
                }
            }
            "content_block_stop" => {
                let index = value.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                self.finish_block(index)?;
            }
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(|v| v.as_str())
                {
                    self.stop_reason = Some(reason.to_string());
                }
                if let Some(usage) = value.get("usage") {
                    merge_usage(&mut self.usage, usage, false);
                }
            }
            "message_stop" => {
                self.done = true;
            }
            "ping" => {}
            "error" => {
                let message = value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .or_else(|| value.get("message").and_then(|v| v.as_str()))
                    .unwrap_or("stream error");
                return Err(format!("API stream error: {message}"));
            }
            _ => {}
        }
        Ok(())
    }

    /// The rebuilt response. Errors when the stream carried no content at all.
    pub fn finish(mut self) -> Result<MessagesResponse, String> {
        let leftover: Vec<u64> = self.builders.keys().copied().collect();
        for index in leftover {
            self.finish_block(index)?;
        }
        if !self.started && self.blocks.is_empty() {
            return Err("stream ended before any response content arrived".to_string());
        }
        Ok(MessagesResponse {
            id: self.id,
            model: self.model,
            content: self.blocks,
            stop_reason: self.stop_reason,
            usage: self.usage,
        })
    }
}

/// Merge a usage object into the running totals. With `replace` false (the
/// `message_delta` case) values overwrite only when present, because the API
/// sends the final output token count there.
fn merge_usage(target: &mut Usage, value: &Value, replace: bool) {
    type UsageField = (&'static str, fn(&mut Usage) -> &mut u64);
    let fields: [UsageField; 4] = [
        ("input_tokens", |u| &mut u.input_tokens),
        ("output_tokens", |u| &mut u.output_tokens),
        ("cache_creation_input_tokens", |u| &mut u.cache_creation_input_tokens),
        ("cache_read_input_tokens", |u| &mut u.cache_read_input_tokens),
    ];
    for (name, slot) in fields {
        if let Some(number) = value.get(name).and_then(|v| v.as_u64()) {
            let cell = slot(target);
            if replace || *cell == 0 || number > 0 {
                *cell = number;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sse(events: &[(&str, Value)]) -> String {
        let mut out = String::new();
        for (name, data) in events {
            out.push_str(&format!("event: {name}\ndata: {data}\n\n"));
        }
        out
    }

    type EventList = Vec<(String, String)>;
    type SplitList = Vec<(bool, String)>;

    fn parse(stream: &str) -> (EventList, SplitList) {
        let mut events = Vec::new();
        {
            let mut on_event = |name: &str, data: &str| {
                events.push((name.to_string(), data.to_string()));
                Ok(())
            };
            read_events(&mut stream.as_bytes(), &mut on_event).unwrap();
        }
        // Re-run through the accumulator to collect deltas for assertions.
        let mut acc = Accumulator::new();
        let mut deltas: Vec<(bool, String)> = Vec::new();
        for (name, data) in &events {
            acc.feed(name, data, &mut |delta| match delta {
                Delta::Text(text) => deltas.push((false, text.to_string())),
                Delta::Thinking(text) => deltas.push((true, text.to_string())),
            })
            .unwrap();
        }
        (events, deltas)
    }

    #[test]
    fn reader_splits_lines_and_handles_crlf_comments_and_multidata() {
        let raw = ": keep-alive\r\nevent: ping\r\ndata: {\"type\":\"ping\"}\r\n\r\nevent: message\r\ndata: line one\ndata: line two\n\n";
        let mut events = Vec::new();
        let mut on_event = |name: &str, data: &str| {
            events.push((name.to_string(), data.to_string()));
            Ok(())
        };
        read_events(&mut raw.as_bytes(), &mut on_event).unwrap();
        assert_eq!(
            events,
            vec![
                ("ping".to_string(), "{\"type\":\"ping\"}".to_string()),
                ("message".to_string(), "line one\nline two".to_string())
            ]
        );
    }

    #[test]
    fn reader_handles_events_split_across_reads() {
        struct Trickle<'a> {
            bytes: &'a [u8],
            step: usize,
        }
        impl Read for Trickle<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.step.min(self.bytes.len()).min(buf.len());
                buf[..n].copy_from_slice(&self.bytes[..n]);
                self.bytes = &self.bytes[n..];
                Ok(n)
            }
        }
        let raw = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"héllo\"}}\n\n";
        let mut reader = Trickle {
            bytes: raw.as_bytes(),
            step: 3,
        };
        let mut events = Vec::new();
        read_events(&mut reader, &mut |name, data| {
            events.push((name.to_string(), data.to_string()));
            Ok(())
        })
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "content_block_delta");
        assert!(events[0].1.contains("héllo"));
    }

    #[test]
    fn accumulator_rebuilds_text_and_tool_calls() {
        let stream = sse(&[
            (
                "message_start",
                json!({"type":"message_start","message":{"id":"msg_1","model":"claude-sonnet-5-5","usage":{"input_tokens":10,"cache_read_input_tokens":4,"output_tokens":0}}}),
            ),
            ("ping", json!({"type":"ping"})),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}),
            ),
            ("content_block_stop", json!({"type":"content_block_stop","index":0})),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"Read","input":{}}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file_"}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"path\":\"a.txt\"}"}}),
            ),
            ("content_block_stop", json!({"type":"content_block_stop","index":1})),
            (
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":21}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ]);
        let mut acc = Accumulator::new();
        let mut text = String::new();
        let mut on_event = |name: &str, data: &str| {
            acc.feed(name, data, &mut |delta| match delta {
                Delta::Text(chunk) => text.push_str(chunk),
                Delta::Thinking(chunk) => text.push_str(chunk),
            })
        };
        read_events(&mut stream.as_bytes(), &mut on_event).unwrap();
        assert_eq!(text, "Hello");
        assert!(acc.is_done());
        let response = acc.finish().unwrap();
        assert_eq!(response.id, "msg_1");
        assert_eq!(response.model, "claude-sonnet-5-5");
        assert_eq!(response.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(response.usage.input_tokens, 10);
        assert_eq!(response.usage.cache_read_input_tokens, 4);
        assert_eq!(response.usage.output_tokens, 21);
        assert_eq!(
            response.content,
            vec![
                Block::text("Hello"),
                Block::tool_use("toolu_1", "Read", json!({"file_path":"a.txt"}))
            ]
        );
    }

    #[test]
    fn accumulator_keeps_thinking_and_handles_empty_tool_input() {
        let events = vec![
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me check."}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"abc"}}),
            ),
            ("content_block_stop", json!({"type":"content_block_stop","index":0})),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_2","name":"LS","input":{}}}),
            ),
            ("content_block_stop", json!({"type":"content_block_stop","index":1})),
            (
                "message_delta",
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
            ),
            ("message_stop", json!({"type":"message_stop"})),
        ];
        let mut acc = Accumulator::new();
        let mut thinking = String::new();
        for (name, data) in &events {
            acc.feed(name, &data.to_string(), &mut |delta| {
                if let Delta::Thinking(chunk) = delta {
                    thinking.push_str(chunk);
                }
            })
            .unwrap();
        }
        assert_eq!(thinking, "Let me check.");
        let response = acc.finish().unwrap();
        assert_eq!(
            response.content,
            vec![
                Block::Thinking {
                    thinking: "Let me check.".to_string()
                },
                Block::tool_use("toolu_2", "LS", json!({}))
            ]
        );
    }

    #[test]
    fn error_event_and_data_only_events_are_handled() {
        let mut acc = Accumulator::new();
        let err = acc
            .feed(
                "error",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
                &mut |_| {},
            )
            .unwrap_err();
        assert!(err.contains("busy"));

        // Some proxies drop the `event:` line and rely on `type` in the data.
        let mut acc = Accumulator::new();
        acc.feed(
            "message",
            r#"{"type":"message_start","message":{"id":"m","model":"x","usage":{"input_tokens":1}}}"#,
            &mut |_| {},
        )
        .unwrap();
        acc.feed("message", r#"{"type":"message_stop"}"#, &mut |_| {}).unwrap();
        assert!(acc.is_done());
        let response = acc.finish().unwrap();
        assert_eq!(response.id, "m");
    }

    #[test]
    fn invalid_json_and_empty_stream_are_errors() {
        let mut acc = Accumulator::new();
        assert!(acc.feed("content_block_delta", "not json", &mut |_| {}).is_err());
        assert!(Accumulator::new().finish().is_err());
        let mut acc = Accumulator::new();
        acc.feed(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"X","input":{}}}"#,
            &mut |_| {},
        )
        .unwrap();
        acc.feed(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{broken"}}"#,
            &mut |_| {},
        )
        .unwrap();
        assert!(acc
            .feed(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
                &mut |_| {}
            )
            .is_err());
    }

    #[test]
    fn parse_helper_collects_deltas() {
        let stream = sse(&[
            (
                "message_start",
                json!({"type":"message_start","message":{"id":"m","model":"x","usage":{}}}),
            ),
            (
                "content_block_start",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            ),
            (
                "content_block_delta",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
            ),
            ("content_block_stop", json!({"type":"content_block_stop","index":0})),
            ("message_stop", json!({"type":"message_stop"})),
        ]);
        let (events, deltas) = parse(&stream);
        assert_eq!(events.len(), 5);
        assert_eq!(deltas, vec![(false, "hi".to_string())]);
    }
}
