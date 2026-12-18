//! MCP (Model Context Protocol) client over stdio.
//!
//! Server definitions are read from the same places Claude Code reads them:
//!
//! - `~/.claude.json` (`mcpServers`, and `projects["<cwd>"].mcpServers`)
//! - `<config dir>/settings.json` (`~/.claude/settings.json`) `mcpServers`
//! - `<cwd>/.claude/settings.json` `mcpServers`
//! - `<cwd>/.mcp.json` `mcpServers`
//!
//! Later files override earlier ones by server name. Only stdio servers
//! (`command` + `args` + `env`) are supported; `http` / `sse` / `url` entries
//! are skipped with a note.
//!
//! Each server is spoken to with newline-delimited JSON-RPC 2.0 on its
//! stdin/stdout: `initialize`, `notifications/initialized`, `tools/list`
//! (paged with `cursor`) and `tools/call`. Server requests such as `ping`
//! and `roots/list` are answered. Tools are registered in the agent loop as
//! `mcp__<server>__<tool>` (characters outside `[A-Za-z0-9_-]` become `_`),
//! appear in the model's tool list with their JSON input schema, and are
//! checked by the normal permission rules (deny/allow a name such as
//! `mcp__files__read_file`, or the prefix `mcp__files`).

use crate::tools::ToolOutcome;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// MCP protocol version sent in `initialize`.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Default per-request timeout.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Prefix of every tool exposed from an MCP server.
pub const TOOL_PREFIX: &str = "mcp__";
/// Output cap for one tool result.
pub const OUTPUT_CHAR_LIMIT: usize = 30_000;

/// One stdio MCP server definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// Server name used in the tool name and in diagnostics.
    pub name: String,
    /// Executable to spawn.
    pub command: String,
    /// Arguments passed to the executable.
    pub args: Vec<String>,
    /// Extra environment variables.
    pub env: BTreeMap<String, String>,
    /// Where the definition came from.
    pub source: String,
}

/// One tool discovered from an MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// Registered name (`mcp__server__tool`).
    pub exposed_name: String,
    /// Server name as written in the config.
    pub server: String,
    /// Tool name as the server calls it.
    pub tool: String,
    /// Description shown to the model.
    pub description: String,
    /// JSON schema of the arguments object.
    pub input_schema: Value,
}

fn sanitize_part(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Registered tool name for a server tool.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    format!("{TOOL_PREFIX}{}__{}", sanitize_part(server), sanitize_part(tool))
}

/// True for a name registered from an MCP server.
pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with(TOOL_PREFIX) && name[TOOL_PREFIX.len()..].contains("__")
}

/// Transport used by [`McpClient`]. Implemented for child processes
/// ([`StdioTransport`]) and for in-memory test doubles.
pub trait McpTransport: Send {
    /// Write one JSON-RPC line.
    fn send_line(&mut self, line: &str) -> Result<(), String>;
    /// Read one line, waiting at most `timeout`; `Ok(None)` on timeout.
    fn recv_line(&mut self, timeout: Duration) -> Result<Option<String>, String>;
    /// Stop the server.
    fn close(&mut self);
}

/// Child-process transport: JSON-RPC lines over the child's stdin/stdout.
pub struct StdioTransport {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
}

impl StdioTransport {
    fn spawn(config: &ServerConfig) -> Result<StdioTransport, String> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .envs(&config.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command
            .spawn()
            .map_err(|err| format!("cannot start '{}': {err}", config.command))?;
        let stdin = child.stdin.take().ok_or_else(|| "no stdin pipe".to_string())?;
        let stdout = child.stdout.take().ok_or_else(|| "no stdout pipe".to_string())?;
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(StdioTransport { child, stdin, rx })
    }
}

impl McpTransport for StdioTransport {
    fn send_line(&mut self, line: &str) -> Result<(), String> {
        writeln!(self.stdin, "{line}").map_err(|err| format!("write failed: {err}"))?;
        self.stdin.flush().map_err(|err| format!("flush failed: {err}"))
    }

    fn recv_line(&mut self, timeout: Duration) -> Result<Option<String>, String> {
        match self.rx.recv_timeout(timeout) {
            Ok(line) => Ok(Some(line)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err("server closed the connection".to_string()),
        }
    }

    fn close(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// JSON-RPC 2.0 client for one MCP server.
pub struct McpClient {
    name: String,
    transport: Box<dyn McpTransport>,
    next_id: u64,
    timeout: Duration,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("name", &self.name)
            .field("next_id", &self.next_id)
            .finish()
    }
}

impl McpClient {
    /// Spawn a stdio server and wrap it in a client (no handshake yet).
    pub fn connect(config: &ServerConfig) -> Result<McpClient, String> {
        let transport = StdioTransport::spawn(config)?;
        Ok(McpClient {
            name: config.name.clone(),
            transport: Box::new(transport),
            next_id: 1,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        })
    }

    /// Wrap an existing transport (tests, alternate transports).
    pub fn from_transport(name: &str, transport: Box<dyn McpTransport>, timeout: Duration) -> McpClient {
        McpClient {
            name: name.to_string(),
            transport,
            next_id: 1,
            timeout,
        }
    }

    /// Server name.
    pub fn name(&self) -> &str {
        &self.name
    }

    fn write_message(&mut self, message: &Value) -> Result<(), String> {
        self.transport
            .send_line(&message.to_string())
            .map_err(|err| format!("MCP server '{}': {err}", self.name))
    }

    fn answer_server_request(&mut self, message: &Value, method: &str) {
        let Some(id) = message.get("id").cloned() else {
            return; // notification: nothing to answer
        };
        let reply = match method {
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            "roots/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"roots": []}}),
            other => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("method '{other}' is not supported by this client")}
            }),
        };
        let _ = self.write_message(&reply);
    }

    /// Send a request and wait for its matching response. Server requests
    /// (`ping`, `roots/list`) and notifications seen meanwhile are handled.
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_message(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;
        let deadline = Instant::now() + self.timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "MCP server '{}' timed out after {} ms waiting for '{method}'",
                    self.name,
                    self.timeout.as_millis()
                ));
            }
            let line = match self.transport.recv_line(deadline - now) {
                Ok(Some(line)) => line,
                Ok(None) => continue,
                Err(err) => return Err(format!("MCP server '{}': {err}", self.name)),
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(server_method) = message.get("method").and_then(|v| v.as_str()) {
                self.answer_server_request(&message, server_method);
                continue;
            }
            if message.get("id").and_then(|v| v.as_u64()) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                let code = error.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                let text = error.get("message").and_then(|m| m.as_str()).unwrap_or("unknown error");
                return Err(format!(
                    "MCP server '{}' returned an error for '{method}' ({code}): {text}",
                    self.name
                ));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.write_message(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    /// Perform the MCP handshake (`initialize` + `notifications/initialized`).
    pub fn initialize(&mut self) -> Result<(), String> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "claude-code-rs", "version": env!("CARGO_PKG_VERSION")}
            }),
        )?;
        self.notify("notifications/initialized", json!({}))?;
        Ok(())
    }

    /// Fetch every tool the server exposes (follows `nextCursor`).
    pub fn list_tools(&mut self) -> Result<Vec<McpTool>, String> {
        let mut tools: Vec<McpTool> = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(value) => json!({"cursor": value}),
                None => json!({}),
            };
            let result = self.request("tools/list", params)?;
            if let Some(list) = result.get("tools").and_then(|v| v.as_array()) {
                for tool in list {
                    let Some(name) = tool.get("name").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let description = tool
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let input_schema = tool
                        .get("inputSchema")
                        .cloned()
                        .filter(|schema| schema.is_object())
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
                    tools.push(McpTool {
                        exposed_name: mcp_tool_name(&self.name, name),
                        server: self.name.clone(),
                        tool: name.to_string(),
                        description,
                        input_schema,
                    });
                }
            }
            let next = result
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .filter(|c| !c.is_empty())
                .map(|c| c.to_string());
            match next {
                Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(tools)
    }

    /// Call one tool and convert the MCP content array into a tool outcome.
    pub fn call_tool(&mut self, tool: &str, arguments: &Value) -> Result<ToolOutcome, String> {
        let arguments = if arguments.is_object() {
            arguments.clone()
        } else {
            json!({})
        };
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        let is_error = result.get("isError").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut parts: Vec<String> = Vec::new();
        if let Some(content) = result.get("content").and_then(|v| v.as_array()) {
            for item in content {
                let kind = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match kind {
                    "text" => {
                        if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                            parts.push(text.to_string());
                        }
                    }
                    "image" => {
                        let mime = item.get("mimeType").and_then(|v| v.as_str()).unwrap_or("image");
                        parts.push(format!("[image content: {mime}]"));
                    }
                    "audio" => parts.push("[audio content]".to_string()),
                    "resource" => {
                        if let Some(resource) = item.get("resource") {
                            if let Some(text) = resource.get("text").and_then(|v| v.as_str()) {
                                parts.push(text.to_string());
                            } else if let Some(uri) = resource.get("uri").and_then(|v| v.as_str()) {
                                parts.push(format!("[resource: {uri}]"));
                            }
                        }
                    }
                    "resource_link" => {
                        if let Some(uri) = item.get("uri").and_then(|v| v.as_str()) {
                            parts.push(format!("[resource link: {uri}]"));
                        }
                    }
                    other => parts.push(format!("[{other} content]")),
                }
            }
        }
        if parts.is_empty() {
            if let Some(structured) = result.get("structuredContent") {
                parts.push(serde_json::to_string_pretty(structured).unwrap_or_default());
            }
        }
        let mut text = parts.join("\n");
        if text.trim().is_empty() {
            text = "(no output)".to_string();
        }
        if text.chars().count() > OUTPUT_CHAR_LIMIT {
            let cut: String = text.chars().take(OUTPUT_CHAR_LIMIT).collect();
            text = format!("{cut}\n(output truncated at {OUTPUT_CHAR_LIMIT} characters)");
        }
        if is_error {
            Ok(ToolOutcome::err(text))
        } else {
            Ok(ToolOutcome::ok(text))
        }
    }

    /// Stop the server.
    pub fn close(&mut self) {
        self.transport.close();
    }
}

struct HubServer {
    name: String,
    client: Mutex<McpClient>,
}

/// Connected MCP servers and their tools.
pub struct McpHub {
    servers: Vec<HubServer>,
    tools: Vec<McpTool>,
    notes: Vec<String>,
}

impl std::fmt::Debug for McpHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpHub")
            .field(
                "servers",
                &self.servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            )
            .field("tools", &self.tools.len())
            .finish()
    }
}

impl McpHub {
    /// Connect to every config, handshake and list tools. A server that fails
    /// is skipped and its reason recorded in [`McpHub::notes`].
    pub fn connect(configs: Vec<ServerConfig>) -> McpHub {
        McpHub::connect_with(configs, Vec::new())
    }

    /// Like [`McpHub::connect`] but keeps earlier notes (e.g. skipped http
    /// servers from config loading).
    pub fn connect_with(configs: Vec<ServerConfig>, mut notes: Vec<String>) -> McpHub {
        let mut servers: Vec<HubServer> = Vec::new();
        let mut tools: Vec<McpTool> = Vec::new();
        for config in configs {
            if servers.iter().any(|s| s.name == config.name) {
                continue;
            }
            let mut client = match McpClient::connect(&config) {
                Ok(client) => client,
                Err(err) => {
                    notes.push(format!("MCP server '{}' skipped: {err}", config.name));
                    continue;
                }
            };
            if let Err(err) = client.initialize() {
                notes.push(format!("MCP server '{}' skipped: {err}", config.name));
                client.close();
                continue;
            }
            match client.list_tools() {
                Ok(mut discovered) => {
                    notes.push(format!(
                        "MCP server '{}' connected ({} tool(s))",
                        config.name,
                        discovered.len()
                    ));
                    tools.append(&mut discovered);
                    servers.push(HubServer {
                        name: config.name.clone(),
                        client: Mutex::new(client),
                    });
                }
                Err(err) => {
                    notes.push(format!("MCP server '{}' skipped: {err}", config.name));
                    client.close();
                }
            }
        }
        McpHub { servers, tools, notes }
    }

    /// Connection notes (one line per server).
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Discovered tools.
    pub fn tools(&self) -> &[McpTool] {
        &self.tools
    }

    /// True when no server connected.
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Server name and tool count pairs, for /status and /config.
    pub fn server_summaries(&self) -> Vec<(String, usize)> {
        self.servers
            .iter()
            .map(|server| {
                let count = self.tools.iter().filter(|t| t.server == server.name).count();
                (server.name.clone(), count)
            })
            .collect()
    }

    /// Tool definitions in the shape the Messages API expects.
    pub fn tool_specs(&self) -> Vec<Value> {
        self.tools
            .iter()
            .map(|tool| {
                let description = if tool.description.trim().is_empty() {
                    format!("MCP tool '{}' from server '{}'.", tool.tool, tool.server)
                } else {
                    tool.description.clone()
                };
                json!({
                    "name": tool.exposed_name,
                    "description": description,
                    "input_schema": tool.input_schema
                })
            })
            .collect()
    }

    /// Call a registered tool by its `mcp__server__tool` name.
    pub fn call_tool(&self, exposed_name: &str, input: &Value) -> ToolOutcome {
        let Some(tool) = self.tools.iter().find(|t| t.exposed_name == exposed_name) else {
            return ToolOutcome::err(format!("unknown MCP tool '{exposed_name}'"));
        };
        let Some(server) = self.servers.iter().find(|s| s.name == tool.server) else {
            return ToolOutcome::err(format!("MCP server '{}' is not connected", tool.server));
        };
        let mut client = match server.client.lock() {
            Ok(client) => client,
            Err(_) => return ToolOutcome::err(format!("MCP server '{}' client is poisoned", tool.server)),
        };
        match client.call_tool(&tool.tool, input) {
            Ok(outcome) => outcome,
            Err(err) => ToolOutcome::err(err.to_string()),
        }
    }

    /// Stop every server.
    pub fn close(&self) {
        for server in &self.servers {
            if let Ok(mut client) = server.client.lock() {
                client.close();
            }
        }
    }
}

impl Drop for McpHub {
    fn drop(&mut self) {
        self.close();
    }
}

fn parse_env(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    match value {
        Some(Value::Object(map)) => {
            for (key, item) in map {
                let text = match item {
                    Value::String(text) => text.clone(),
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    _ => continue,
                };
                env.insert(key.clone(), text);
            }
        }
        Some(Value::Array(list)) => {
            for item in list {
                if let (Some(name), Some(value)) = (
                    item.get("name").and_then(|v| v.as_str()),
                    item.get("value").and_then(|v| v.as_str()),
                ) {
                    env.insert(name.to_string(), value.to_string());
                }
            }
        }
        _ => {}
    }
    env
}

fn parse_args(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|item| item.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_server_entry(name: &str, entry: &Value, source: &str) -> Result<ServerConfig, String> {
    if entry.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Err("disabled".to_string());
    }
    let kind = entry.get("type").and_then(|v| v.as_str()).unwrap_or("stdio");
    if kind != "stdio" {
        return Err(format!("transport '{kind}' is not supported (only stdio)"));
    }
    if entry.get("command").is_none() && entry.get("url").is_some() {
        return Err("url transport is not supported (only stdio)".to_string());
    }
    let command = entry
        .get("command")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing 'command'".to_string())?;
    Ok(ServerConfig {
        name: name.to_string(),
        command,
        args: parse_args(entry.get("args")),
        env: parse_env(entry.get("env")),
        source: source.to_string(),
    })
}

fn add_mcp_servers(
    value: Option<&Value>,
    source: &str,
    map: &mut BTreeMap<String, ServerConfig>,
    notes: &mut Vec<String>,
) {
    let Some(servers) = value.and_then(|v| v.as_object()) else {
        return;
    };
    for (name, entry) in servers {
        match parse_server_entry(name, entry, source) {
            Ok(config) => {
                map.insert(name.clone(), config);
            }
            Err(reason) if reason == "disabled" => {
                notes.push(format!("MCP server '{name}' in {source} is disabled; skipped"));
            }
            Err(reason) => {
                notes.push(format!("MCP server '{name}' in {source} skipped: {reason}"));
            }
        }
    }
}

fn add_from_file(
    path: &Path,
    label: &str,
    map: &mut BTreeMap<String, ServerConfig>,
    notes: &mut Vec<String>,
    project_key: Option<&str>,
) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        notes.push(format!("cannot parse MCP config in {label}; skipped"));
        return;
    };
    add_mcp_servers(value.get("mcpServers"), label, map, notes);
    if let Some(key) = project_key {
        if let Some(project) = value.get("projects").and_then(|p| p.get(key)) {
            add_mcp_servers(
                project.get("mcpServers"),
                &format!("{label} projects[\"{key}\"]"),
                map,
                notes,
            );
        }
    }
}

/// Read MCP server definitions from the Claude Code locations. Later files
/// override earlier ones by name.
pub fn load_configs(cwd: &Path, config_dir: &Path, home: &Path) -> (Vec<ServerConfig>, Vec<String>) {
    let mut map: BTreeMap<String, ServerConfig> = BTreeMap::new();
    let mut notes: Vec<String> = Vec::new();
    let cwd_text = cwd.to_string_lossy().to_string();
    let user_json = home.join(".claude.json");
    add_from_file(&user_json, "~/.claude.json", &mut map, &mut notes, Some(&cwd_text));
    if let Ok(canonical) = std::fs::canonicalize(cwd) {
        let canonical_text = canonical.to_string_lossy().to_string();
        if canonical_text != cwd_text {
            add_from_file(
                &user_json,
                "~/.claude.json",
                &mut map,
                &mut notes,
                Some(&canonical_text),
            );
        }
    }
    add_from_file(
        &config_dir.join("settings.json"),
        "~/.claude/settings.json",
        &mut map,
        &mut notes,
        None,
    );
    add_from_file(
        &cwd.join(".claude").join("settings.json"),
        ".claude/settings.json",
        &mut map,
        &mut notes,
        None,
    );
    add_from_file(&cwd.join(".mcp.json"), ".mcp.json", &mut map, &mut notes, None);
    (map.into_values().collect(), notes)
}

/// Parse the `mcpServers` array an ACP `session/new` request passes
/// (`{name, command, args, env:[{name,value}]}`).
pub fn configs_from_acp(value: &Value) -> (Vec<ServerConfig>, Vec<String>) {
    let mut configs: Vec<ServerConfig> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let Some(list) = value.as_array() else {
        return (configs, notes);
    };
    for entry in list {
        let Some(name) = entry
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            notes.push("ACP mcpServers entry without a name skipped".to_string());
            continue;
        };
        let kind = entry.get("type").and_then(|v| v.as_str()).unwrap_or("stdio");
        if kind != "stdio" {
            notes.push(format!(
                "ACP MCP server '{name}' skipped: transport '{kind}' is not supported (only stdio)"
            ));
            continue;
        }
        let Some(command) = entry
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty())
        else {
            notes.push(format!("ACP MCP server '{name}' skipped: missing 'command'"));
            continue;
        };
        configs.push(ServerConfig {
            name: name.to_string(),
            command: command.to_string(),
            args: parse_args(entry.get("args")),
            env: parse_env(entry.get("env")),
            source: "ACP session/new mcpServers".to_string(),
        });
    }
    (configs, notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-mcp-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct ChannelTransport {
        out: Sender<String>,
        incoming: Receiver<String>,
    }

    impl McpTransport for ChannelTransport {
        fn send_line(&mut self, line: &str) -> Result<(), String> {
            self.out.send(line.to_string()).map_err(|_| "server gone".to_string())
        }
        fn recv_line(&mut self, timeout: Duration) -> Result<Option<String>, String> {
            match self.incoming.recv_timeout(timeout) {
                Ok(line) => Ok(Some(line)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => Err("server closed the connection".to_string()),
            }
        }
        fn close(&mut self) {}
    }

    /// In-process MCP server: initialize, tools/list (paged), tools/call, and
    /// a server-to-client ping before answering.
    fn mock_server(req_rx: Receiver<String>, resp_tx: Sender<String>) {
        std::thread::spawn(move || {
            while let Ok(line) = req_rx.recv() {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let method = message.get("method").and_then(|v| v.as_str()).unwrap_or("");
                let id = message.get("id").cloned();
                let Some(id) = id else {
                    continue; // notification
                };
                // Ask the client a ping first; the client must answer it and
                // keep waiting for its own response.
                let _ = resp_tx.send(json!({"jsonrpc":"2.0","id":"srv-ping-1","method":"ping"}).to_string());
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "mock-mcp", "version": "0.1.0"}
                    }),
                    "tools/list" => {
                        let cursor = message
                            .get("params")
                            .and_then(|p| p.get("cursor"))
                            .and_then(|c| c.as_str());
                        match cursor {
                            None => json!({
                                "tools": [{
                                    "name": "echo",
                                    "description": "Echo a message",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {"message": {"type": "string"}},
                                        "required": ["message"]
                                    }
                                }],
                                "nextCursor": "page-2"
                            }),
                            Some("page-2") => json!({
                                "tools": [{
                                    "name": "fail_tool",
                                    "description": "Always fails",
                                    "inputSchema": {"type": "object"}
                                }]
                            }),
                            _ => json!({"tools": []}),
                        }
                    }
                    "tools/call" => {
                        let params = message.get("params").cloned().unwrap_or(Value::Null);
                        let tool = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
                        match tool {
                            "echo" => json!({
                                "content": [{"type": "text", "text": format!("echo: {}", arguments.get("message").and_then(|v| v.as_str()).unwrap_or(""))}]
                            }),
                            "fail_tool" => json!({
                                "content": [{"type": "text", "text": "boom"}],
                                "isError": true
                            }),
                            _ => json!({"content": [{"type": "text", "text": "unknown"}], "isError": true}),
                        }
                    }
                    other => {
                        let _ = resp_tx.send(
                            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("nope {other}")}})
                                .to_string(),
                        );
                        continue;
                    }
                };
                let _ = resp_tx.send(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string());
            }
        });
    }

    fn test_client() -> McpClient {
        let (req_tx, req_rx) = mpsc::channel::<String>();
        let (resp_tx, resp_rx) = mpsc::channel::<String>();
        mock_server(req_rx, resp_tx);
        let transport = ChannelTransport {
            out: req_tx,
            incoming: resp_rx,
        };
        McpClient::from_transport("mock", Box::new(transport), Duration::from_secs(3))
    }

    #[test]
    fn names_are_sanitized_and_prefixed() {
        assert_eq!(mcp_tool_name("files", "read_file"), "mcp__files__read_file");
        assert_eq!(mcp_tool_name("my server", "get item"), "mcp__my_server__get_item");
        assert!(is_mcp_tool_name("mcp__files__read_file"));
        assert!(!is_mcp_tool_name("Read"));
        assert!(!is_mcp_tool_name("mcp__onlyserver"));
    }

    #[test]
    fn client_handshakes_lists_paged_tools_and_calls_them() {
        let mut client = test_client();
        client.initialize().unwrap();
        let tools = client.list_tools().unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].exposed_name, "mcp__mock__echo");
        assert_eq!(tools[0].description, "Echo a message");
        assert_eq!(tools[0].input_schema["required"][0], "message");
        assert_eq!(tools[1].exposed_name, "mcp__mock__fail_tool");

        let echo = client.call_tool("echo", &json!({"message": "hi"})).unwrap();
        assert!(!echo.is_error);
        assert_eq!(echo.content, "echo: hi");

        let failed = client.call_tool("fail_tool", &json!({})).unwrap();
        assert!(failed.is_error);
        assert_eq!(failed.content, "boom");

        let unknown = client.call_tool("nope", &json!({})).unwrap();
        assert!(unknown.is_error);
    }

    #[test]
    fn hub_registers_tools_and_routes_calls() {
        let (req_tx, req_rx) = mpsc::channel::<String>();
        let (resp_tx, resp_rx) = mpsc::channel::<String>();
        mock_server(req_rx, resp_tx);
        let transport = ChannelTransport {
            out: req_tx,
            incoming: resp_rx,
        };
        let mut client = McpClient::from_transport("mock", Box::new(transport), Duration::from_secs(3));
        client.initialize().unwrap();
        let tools = client.list_tools().unwrap();
        let hub = McpHub {
            servers: vec![HubServer {
                name: "mock".to_string(),
                client: Mutex::new(client),
            }],
            tools,
            notes: Vec::new(),
        };
        let specs = hub.tool_specs();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0]["name"], "mcp__mock__echo");
        assert_eq!(specs[0]["input_schema"]["type"], "object");
        assert_eq!(hub.server_summaries(), vec![("mock".to_string(), 2)]);
        let ok = hub.call_tool("mcp__mock__echo", &json!({"message": "yo"}));
        assert!(!ok.is_error);
        assert_eq!(ok.content, "echo: yo");
        assert!(hub.call_tool("mcp__mock__missing", &json!({})).is_error);
        hub.close();
    }

    #[test]
    fn config_locations_merge_with_project_winning() {
        let dir = tmp("configs");
        let home = dir.join("home");
        let cwd = dir.join("work");
        let cfg = home.join(".claude");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_text = cwd.to_string_lossy().to_string();
        std::fs::write(
            home.join(".claude.json"),
            json!({
                "mcpServers": {"shared": {"command": "user-shared"}, "user-only": {"command": "u", "args": ["-x"], "env": {"K": "V"}}},
                "projects": {cwd_text.clone(): {"mcpServers": {"project-json": {"command": "pj"}}}}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            cfg.join("settings.json"),
            json!({"mcpServers": {"shared": {"command": "settings-shared"}, "http-one": {"type": "http", "url": "https://x"}, "off": {"command": "x", "disabled": true}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            cwd.join(".mcp.json"),
            json!({"mcpServers": {"shared": {"command": "project-shared", "args": ["a", "b"]}}}).to_string(),
        )
        .unwrap();
        let (configs, notes) = load_configs(&cwd, &cfg, &home);
        let names: Vec<&str> = configs.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["project-json", "shared", "user-only"]);
        let shared = configs.iter().find(|c| c.name == "shared").unwrap();
        assert_eq!(shared.command, "project-shared");
        assert_eq!(shared.args, vec!["a", "b"]);
        assert_eq!(shared.source, ".mcp.json");
        let user_only = configs.iter().find(|c| c.name == "user-only").unwrap();
        assert_eq!(user_only.args, vec!["-x"]);
        assert_eq!(user_only.env.get("K").map(String::as_str), Some("V"));
        assert!(notes
            .iter()
            .any(|n| n.contains("http-one") && n.contains("not supported")));
        assert!(notes.iter().any(|n| n.contains("off") && n.contains("disabled")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_mcp_servers_array_is_parsed() {
        let value = json!([
            {"name": "tools", "command": "/bin/mcp", "args": ["--stdio"], "env": [{"name": "TOKEN", "value": "x"}]},
            {"name": "remote", "type": "http", "url": "https://example.com/mcp"},
            {"name": "bad"}
        ]);
        let (configs, notes) = configs_from_acp(&value);
        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].name, "tools");
        assert_eq!(configs[0].command, "/bin/mcp");
        assert_eq!(configs[0].args, vec!["--stdio"]);
        assert_eq!(configs[0].env.get("TOKEN").map(String::as_str), Some("x"));
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("only stdio"));
        assert!(notes[1].contains("missing 'command'"));
    }
}
