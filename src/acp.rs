//! Agent Client Protocol (ACP) server mode: `claude-code-rs acp`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout, the framing Hermes'
//! `ACPClient` and other ACP clients use. Methods implemented:
//!
//! - `initialize` → protocol version, agent capabilities, agent info
//! - `session/new` → `{sessionId, configOptions, models}` (advertises the
//!   `sonnet`, `opus`, `haiku` and `fable` model aliases)
//! - `session/prompt` → streams `session/update` notifications
//!   (`agent_message_chunk`, `agent_thought_chunk`, `tool_call`,
//!   `tool_call_update`) and returns `{stopReason}`
//! - `session/cancel` → cancels the in-flight turn (notification or request)
//! - `session/set_config_option` / `session/set_model` → change the session model
//!
//! File access happens in-process through this CLI's own tools; client-side
//! `fs/read_text_file` / `fs/write_text_file` are never requested. Permission
//! `Ask` decisions are auto-allowed in ACP sessions (the ACP client has no
//! interactive approval channel here); explicit deny rules and plan mode still
//! deny, and `--permission-mode` / settings `defaultMode` still choose the mode.

use crate::agent::{self, AgentRuntime, Sink, StopReason};
use crate::agents;
use crate::api::{self, Client};
use crate::commands;
use crate::config::{self, Settings};
use crate::mcp::{self, McpHub};
use crate::memory;
use crate::output_style::{self, OutputStyle};
use crate::permission::{PermissionMode, Rules, ToolKind};
use crate::repl;
use crate::session::{Conversation, SessionStore};
use crate::skills;
use crate::tools::{ToolOutcome, ToolState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// ACP protocol version this server speaks.
pub const PROTOCOL_VERSION: u32 = 1;

/// Model aliases advertised by `session/new`, in picker order.
pub const ACP_MODELS: [(&str, &str); 4] = [
    ("sonnet", "Sonnet"),
    ("opus", "Opus"),
    ("haiku", "Haiku"),
    ("fable", "Fable"),
];

/// Options passed to :func:`serve` from the `acp` subcommand.
#[derive(Debug, Clone, Default)]
pub struct AcpOptions {
    /// Model id or alias override from the command line.
    pub model: Option<String>,
    /// Permission mode override (`default`, `plan`, `acceptEdits`, `bypassPermissions`).
    pub permission_mode: Option<PermissionMode>,
    /// Cap on model calls per `session/prompt` turn.
    pub max_turns: Option<u32>,
}

type SharedWriter = Arc<Mutex<std::io::Stdout>>;

struct Shared {
    writer: SharedWriter,
    home: PathBuf,
    config_dir: PathBuf,
    session_root: PathBuf,
    opts: AcpOptions,
    sessions: Mutex<HashMap<String, Arc<SessionHandle>>>,
}

struct SessionHandle {
    id: String,
    cancel: Arc<AtomicBool>,
    busy: AtomicBool,
    inner: Mutex<SessionInner>,
}

struct SessionInner {
    cwd: PathBuf,
    settings: Settings,
    rules: Rules,
    mode: PermissionMode,
    model: String,
    model_value: String,
    max_turns: u32,
    skills: Vec<skills::Skill>,
    agents: Vec<agents::AgentDef>,
    commands: Vec<commands::Command>,
    memory_text: String,
    memory_files: Vec<PathBuf>,
    conv: Conversation,
    state: ToolState,
    mcp: Option<Arc<McpHub>>,
    output_style: OutputStyle,
    thinking: Option<u32>,
}

fn send_message(writer: &SharedWriter, value: &Value) {
    let Ok(text) = serde_json::to_string(value) else {
        return;
    };
    if let Ok(mut out) = writer.lock() {
        let _ = out.write_all(text.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

fn send_result(writer: &SharedWriter, id: Value, result: Value) {
    send_message(writer, &json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn send_error(writer: &SharedWriter, id: Value, code: i64, message: String) {
    send_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        }),
    );
}

fn send_notification(writer: &SharedWriter, method: &str, params: Value) {
    send_message(writer, &json!({"jsonrpc": "2.0", "method": method, "params": params}));
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}...")
    }
}

/// Canonical alias for a concrete model id, if it has one.
fn model_alias_for(id: &str) -> Option<&'static str> {
    api::MODEL_ALIASES
        .iter()
        .find(|(_, model_id)| *model_id == id)
        .map(|(alias, _)| *alias)
}

/// Canonical alias text for a requested model value.
fn canonical_model_value(requested: &str) -> Option<&'static str> {
    api::MODEL_ALIASES
        .iter()
        .find(|(alias, id)| alias.eq_ignore_ascii_case(requested.trim()) || *id == requested.trim())
        .map(|(alias, _)| *alias)
}

fn display_model_value(concrete: &str) -> String {
    model_alias_for(concrete).unwrap_or(concrete).to_string()
}

fn model_options_value(current: &str) -> Value {
    let options: Vec<Value> = ACP_MODELS
        .iter()
        .map(|(alias, name)| json!({"value": alias, "name": name}))
        .collect();
    json!([{
        "id": "model",
        "name": "Model",
        "description": "Model alias or id",
        "category": "model",
        "type": "select",
        "currentValue": current,
        "options": options
    }])
}

fn model_entry_disabled_kind(name: &str) -> &'static str {
    match name {
        "Read" | "LS" | "Glob" => "read",
        "Grep" => "search",
        "Write" | "Edit" | "MultiEdit" => "edit",
        "Bash" => "execute",
        "WebFetch" => "fetch",
        "Think" | "TodoRead" | "TodoWrite" => "think",
        _ => match crate::permission::tool_kind(name) {
            ToolKind::ReadOnly => "read",
            ToolKind::Edit => "edit",
            ToolKind::Execute => "execute",
        },
    }
}

/// Sink that streams the agent loop as ACP `session/update` notifications.
struct AcpSink {
    writer: SharedWriter,
    session_id: String,
    active_tools: Vec<(String, String)>,
    next_tool_id: u64,
}

impl AcpSink {
    fn new(writer: SharedWriter, session_id: String) -> AcpSink {
        AcpSink {
            writer,
            session_id,
            active_tools: Vec::new(),
            next_tool_id: 1,
        }
    }

    fn update(&self, update: Value) {
        send_notification(
            &self.writer,
            "session/update",
            json!({"sessionId": self.session_id, "update": update}),
        );
    }
}

impl Sink for AcpSink {
    fn on_tool_start(&mut self, name: &str, input: &Value) {
        let short = crate::tools::short_input(name, input);
        let tool_id = format!("call-{}", self.next_tool_id);
        self.next_tool_id += 1;
        let title = if short.is_empty() {
            name.to_string()
        } else {
            format!("{name}({})", truncate(&short, 120))
        };
        self.active_tools.push((name.to_string(), tool_id.clone()));
        self.update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_id,
            "title": title,
            "kind": model_entry_disabled_kind(name),
            "status": "in_progress"
        }));
    }

    fn on_tool_end(&mut self, name: &str, outcome: &ToolOutcome) {
        let tool_id = match self
            .active_tools
            .iter()
            .rposition(|(tool, _)| tool == name)
            .map(|index| self.active_tools.remove(index))
        {
            Some((_, id)) => id,
            None => {
                let id = format!("call-{}", self.next_tool_id);
                self.next_tool_id += 1;
                id
            }
        };
        self.update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": tool_id,
            "status": if outcome.is_error { "failed" } else { "completed" },
            "content": [{
                "type": "content",
                "content": {"type": "text", "text": truncate(&outcome.content, 4000)}
            }]
        }));
    }

    fn on_text(&mut self, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        self.update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text}
        }));
    }

    fn on_text_delta(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.update(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text}
        }));
    }

    fn on_thinking_delta(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": text}
        }));
    }

    fn on_note(&mut self, text: &str) {
        self.update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {"type": "text", "text": text}
        }));
    }
}

fn session_new(shared: &Shared, params: &Value) -> Result<(String, Value), (i64, String)> {
    let cwd_text = params
        .get("cwd")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or((-32602, "session/new requires a non-empty 'cwd' string".to_string()))?;
    let cwd = std::fs::canonicalize(cwd_text).map_err(|err| (-32602, format!("cannot use cwd '{cwd_text}': {err}")))?;
    if !cwd.is_dir() {
        return Err((-32602, format!("cwd {} is not a directory", cwd.display())));
    }
    let settings = Settings::load_merged(&cwd, &shared.config_dir)
        .map_err(|err| (-32603, format!("cannot load settings: {err}")))?;
    let rules = Rules::from_config(&settings.permissions);
    let mode = match shared.opts.permission_mode {
        Some(mode) => mode,
        None => match &settings.permissions.default_mode {
            Some(text) => PermissionMode::parse(text)
                .map_err(|err| (-32603, format!("settings.json permissions.defaultMode: {err}")))?,
            None => PermissionMode::Default,
        },
    };
    let model = api::resolve_model(shared.opts.model.as_deref().or(settings.model.as_deref()));
    let model_value = display_model_value(&model);
    let output_style = output_style::resolve(settings.output_style.as_deref(), &cwd, &shared.config_dir)
        .map_err(|err| (-32603, err))?;
    let (thinking, _thinking_note) = agent::resolve_thinking(&model, settings.thinking_budget);
    let (mcp_configs, mcp_notes) = match params.get("mcpServers") {
        Some(value) => mcp::configs_from_acp(value),
        None => mcp::load_configs(&cwd, &shared.config_dir, &shared.home),
    };
    let mcp_hub: Option<Arc<McpHub>> = if mcp_configs.is_empty() && mcp_notes.is_empty() {
        None
    } else {
        Some(Arc::new(McpHub::connect_with(mcp_configs, mcp_notes)))
    };
    let memory = memory::collect_memory(&cwd, &shared.config_dir);
    let commands = commands::load_commands(&cwd, &shared.config_dir);
    let agents = agents::load_agents(&cwd, &shared.config_dir);
    let loaded_skills = skills::load_skills(&cwd, &shared.config_dir);
    let max_turns = shared.opts.max_turns.unwrap_or(agent::DEFAULT_MAX_TURNS).max(1);

    let mut sessions = shared.sessions.lock().unwrap();
    let mut id = String::new();
    let mut conv = None;
    for _ in 0..8 {
        let store = SessionStore::new(&shared.session_root, &cwd);
        let candidate = Conversation::new(store, &cwd, &model);
        if !sessions.contains_key(&candidate.session_id) {
            id = candidate.session_id.clone();
            conv = Some(candidate);
            break;
        }
    }
    let conv = conv.ok_or((-32603, "cannot allocate a unique session id".to_string()))?;
    let handle = Arc::new(SessionHandle {
        id: id.clone(),
        cancel: Arc::new(AtomicBool::new(false)),
        busy: AtomicBool::new(false),
        inner: Mutex::new(SessionInner {
            cwd,
            settings,
            rules,
            mode,
            model,
            model_value: model_value.clone(),
            max_turns,
            skills: loaded_skills,
            agents,
            commands,
            memory_text: memory.text.clone(),
            memory_files: memory.files.clone(),
            conv,
            state: ToolState {
                mcp: mcp_hub.clone(),
                ..ToolState::default()
            },
            mcp: mcp_hub,
            output_style,
            thinking,
        }),
    });
    sessions.insert(id.clone(), handle);
    Ok((
        id.clone(),
        json!({
            "sessionId": id,
            "configOptions": model_options_value(&model_value),
            "models": {
                "currentModelId": model_value,
                "availableModels": ACP_MODELS
                    .iter()
                    .map(|(alias, _)| json!({"modelId": alias, "name": alias}))
                    .collect::<Vec<_>>()
            }
        }),
    ))
}

fn session_set_model(shared: &Shared, params: &Value, config_response: bool) -> Result<Value, (i64, String)> {
    let session_id = params
        .get("sessionId")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim();
    let value = params
        .get(if config_response { "value" } else { "modelId" })
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or((-32602, "missing model value".to_string()))?;
    let handle = shared
        .sessions
        .lock()
        .unwrap()
        .get(session_id)
        .cloned()
        .ok_or((-32602, format!("unknown sessionId '{session_id}'")))?;
    let mut inner = handle.inner.lock().unwrap();
    let concrete = api::resolve_model(Some(value));
    let display = canonical_model_value(value)
        .map(str::to_string)
        .unwrap_or_else(|| display_model_value(&concrete));
    inner.model = concrete.clone();
    inner.model_value = display.clone();
    inner.conv.set_model(&concrete);
    if config_response {
        Ok(json!({"configOptions": model_options_value(&display)}))
    } else {
        Ok(json!({}))
    }
}

fn prompt_text(params: &Value) -> Result<String, (i64, String)> {
    let blocks = params
        .get("prompt")
        .and_then(|value| value.as_array())
        .ok_or((-32602, "session/prompt requires a 'prompt' array".to_string()))?;
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        if block.get("type").and_then(|value| value.as_str()) == Some("text") {
            if let Some(text) = block.get("text").and_then(|value| value.as_str()) {
                if !text.trim().is_empty() {
                    parts.push(text.to_string());
                }
            }
        }
    }
    if parts.is_empty() {
        return Err((
            -32602,
            "session/prompt needs at least one non-empty text block".to_string(),
        ));
    }
    Ok(parts.join("\n"))
}

fn run_prompt(shared: &Arc<Shared>, handle: &Arc<SessionHandle>, prompt: String) -> Result<Value, (i64, String)> {
    let mut inner = handle.inner.lock().unwrap();
    let cwd = inner.cwd.clone();
    let model = inner.model.clone();
    let client = match Client::from_env(&model) {
        Ok(client) => client,
        Err(err) => return Err((-32000, format!("authentication required: {err}"))),
    };
    let rt = AgentRuntime {
        client: Some(client),
        settings: inner.settings.clone(),
        rules: inner.rules.clone(),
        mode: inner.mode,
        cwd: cwd.clone(),
        home: shared.home.clone(),
        config_dir: shared.config_dir.clone(),
        model: model.clone(),
        max_turns: inner.max_turns,
        interactive: false,
        skills: inner.skills.clone(),
        agents: inner.agents.clone(),
        commands: inner.commands.clone(),
        memory_text: inner.memory_text.clone(),
        memory_files: inner.memory_files.clone(),
        spawn_depth: 0,
        agent_prompt: None,
        allowed_tools: None,
        subagent_name: None,
        auto_allow_asks: true,
        cancel: Some(handle.cancel.clone()),
        output_style: inner.output_style.clone(),
        thinking: inner.thinking,
        stream: true,
        mcp: inner.mcp.clone(),
    };
    let expansion = if prompt.trim_start().starts_with('/') {
        repl::expand_slash(&rt, &prompt)
    } else {
        None
    };
    let (run_rt, expanded) = match &expansion {
        Some(expanded) => (agent::apply_expansion(&rt, expanded), expanded.prompt.clone()),
        None => (rt, prompt),
    };
    let mut sink = AcpSink::new(Arc::clone(&shared.writer), handle.id.clone());
    let SessionInner { conv, state, .. } = &mut *inner;
    let outcome = agent::run_turn(&run_rt, conv, state, &expanded, &mut sink).map_err(|err| (-32603, err))?;
    let stop_reason = match outcome.stop {
        StopReason::Complete => "end_turn",
        StopReason::MaxTurns => "max_turn_requests",
        StopReason::Cancelled => "cancelled",
    };
    Ok(json!({"stopReason": stop_reason}))
}

fn handle_cancel(shared: &Arc<Shared>, params: &Value) -> Result<Value, (i64, String)> {
    let session_id = params
        .get("sessionId")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .trim();
    if let Some(handle) = shared.sessions.lock().unwrap().get(session_id).cloned() {
        handle.cancel.store(true, Ordering::Relaxed);
        Ok(json!({}))
    } else {
        Err((-32602, format!("unknown sessionId '{session_id}'")))
    }
}

fn handle_message(shared: &Arc<Shared>, message: Value) {
    let Some(object) = message.as_object() else {
        send_error(
            &shared.writer,
            Value::Null,
            -32600,
            "invalid request: expected a JSON object".to_string(),
        );
        return;
    };
    let id = object.get("id").cloned();
    let Some(method) = object.get("method").and_then(|value| value.as_str()) else {
        if let Some(id) = id {
            send_error(
                &shared.writer,
                id,
                -32600,
                "invalid request: missing method".to_string(),
            );
        }
        return;
    };
    let params = object.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => {
            if let Some(id) = id {
                send_result(
                    &shared.writer,
                    id,
                    json!({
                        "protocolVersion": PROTOCOL_VERSION,
                        "agentCapabilities": {
                            "loadSession": false,
                            "promptCapabilities": {
                                "image": false,
                                "audio": false,
                                "embeddedContext": false
                            },
                            "mcpCapabilities": {"http": false, "sse": false}
                        },
                        "agentInfo": {
                            "name": "claude-code-rs",
                            "title": "claude-code-rs",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "authMethods": []
                    }),
                );
            }
        }
        "session/new" => match session_new(shared, &params) {
            Ok((_, result)) => {
                if let Some(id) = id {
                    send_result(&shared.writer, id, result);
                }
            }
            Err((code, message)) => {
                if let Some(id) = id {
                    send_error(&shared.writer, id, code, message);
                }
            }
        },
        "session/prompt" => {
            let Some(id) = id else {
                return;
            };
            let session_id = params
                .get("sessionId")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let handle = match shared.sessions.lock().unwrap().get(&session_id).cloned() {
                Some(handle) => handle,
                None => {
                    send_error(&shared.writer, id, -32602, format!("unknown sessionId '{session_id}'"));
                    return;
                }
            };
            let text = match prompt_text(&params) {
                Ok(text) => text,
                Err((code, message)) => {
                    send_error(&shared.writer, id, code, message);
                    return;
                }
            };
            if handle
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                send_error(
                    &shared.writer,
                    id,
                    -32603,
                    "session is busy with another prompt".to_string(),
                );
                return;
            }
            handle.cancel.store(false, Ordering::Relaxed);
            let shared_clone = Arc::clone(shared);
            let handle_clone = Arc::clone(&handle);
            thread::spawn(move || {
                let result = run_prompt(&shared_clone, &handle_clone, text);
                match result {
                    Ok(result) => send_result(&shared_clone.writer, id, result),
                    Err((code, message)) => send_error(&shared_clone.writer, id, code, message),
                }
                handle_clone.busy.store(false, Ordering::Release);
            });
        }
        "session/cancel" => match handle_cancel(shared, &params) {
            Ok(result) => {
                if let Some(id) = id {
                    send_result(&shared.writer, id, result);
                }
            }
            Err((code, message)) => {
                if let Some(id) = id {
                    send_error(&shared.writer, id, code, message);
                }
            }
        },
        "session/set_config_option" => match session_set_model(shared, &params, true) {
            Ok(result) => {
                if let Some(id) = id {
                    send_result(&shared.writer, id, result);
                }
            }
            Err((code, message)) => {
                if let Some(id) = id {
                    send_error(&shared.writer, id, code, message);
                }
            }
        },
        "session/set_model" => match session_set_model(shared, &params, false) {
            Ok(result) => {
                if let Some(id) = id {
                    send_result(&shared.writer, id, result);
                }
            }
            Err((code, message)) => {
                if let Some(id) = id {
                    send_error(&shared.writer, id, code, message);
                }
            }
        },
        "session/update" | "initialized" => {}
        other => {
            if let Some(id) = id {
                send_error(
                    &shared.writer,
                    id,
                    -32601,
                    format!("ACP server method '{other}' is not supported"),
                );
            }
        }
    }
}

/// Run the ACP server over stdin/stdout until stdin closes.
pub fn serve(options: AcpOptions) -> Result<i32, String> {
    let home = config::home_dir()?;
    let config_dir = config::claude_config_dir(&home);
    let session_root = config::session_root(&home);
    let shared = Arc::new(Shared {
        writer: Arc::new(Mutex::new(std::io::stdout())),
        home,
        config_dir,
        session_root,
        opts: options,
        sessions: Mutex::new(HashMap::new()),
    });
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(err) => {
                send_error(&shared.writer, Value::Null, -32700, format!("parse error: {err}"));
                continue;
            }
        };
        handle_message(&shared, message);
    }
    Ok(0)
}
