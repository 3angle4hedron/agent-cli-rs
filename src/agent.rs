//! The agent loop: model call -> tool calls -> permission + hooks -> execute ->
//! tool results -> model call, until the model stops or the turn cap is hit.

use crate::agents::AgentDef;
use crate::api::{self, Client, MessageRequest, DEFAULT_MAX_TOKENS};
use crate::commands::{self, Command};
use crate::config::{self, Settings};
use crate::cost::{self, CostTotals};
use crate::hooks;
use crate::mcp::McpHub;
use crate::output_style::OutputStyle;
use crate::permission::{self, Decision, PermissionMode, Rules, ToolKind};
use crate::prompt::{self, PromptParts};
use crate::session::{self, Conversation, SessionStore};
use crate::skills::Skill;
use crate::sse;
use crate::tools::{self, ToolOutcome, ToolState};
use crate::types::{Block, Msg, Role, Usage};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

/// Default cap on model calls per user turn when `--max-turns` is not given.
pub const DEFAULT_MAX_TURNS: u32 = 50;
/// Cap for a subagent spawned by the Task tool.
pub const SUBAGENT_MAX_TURNS: u32 = 25;
/// Depth at which subagents can no longer spawn subagents.
pub const MAX_SPAWN_DEPTH: u32 = 2;

/// Everything the loop needs to talk to the model and apply policy.
#[derive(Debug, Clone)]
pub struct AgentRuntime {
    /// API client; `None` when no credentials were found (the REPL still works
    /// for local commands).
    pub client: Option<Client>,
    /// Merged settings.
    pub settings: Settings,
    /// Parsed permission rules.
    pub rules: Rules,
    /// Permission mode.
    pub mode: PermissionMode,
    /// Working directory.
    pub cwd: PathBuf,
    /// Home directory.
    pub home: PathBuf,
    /// Claude config directory.
    pub config_dir: PathBuf,
    /// Model id in use.
    pub model: String,
    /// Cap on model calls per user turn.
    pub max_turns: u32,
    /// True when a human is at the terminal and may be asked for approval.
    pub interactive: bool,
    /// Loaded skills.
    pub skills: Vec<Skill>,
    /// Loaded subagents.
    pub agents: Vec<AgentDef>,
    /// Loaded custom slash commands.
    pub commands: Vec<Command>,
    /// Expanded CLAUDE.md text.
    pub memory_text: String,
    /// Files that produced the memory text.
    pub memory_files: Vec<PathBuf>,
    /// Subagent nesting depth (0 = top level).
    pub spawn_depth: u32,
    /// Replaces the core prompt when set (subagent body).
    pub agent_prompt: Option<String>,
    /// Allowed tool names; `None` means all tools.
    pub allowed_tools: Option<Vec<String>>,
    /// Name of the subagent definition in use, if any.
    pub subagent_name: Option<String>,
    /// Allow `Ask` permission decisions without a human prompt (ACP sessions).
    pub auto_allow_asks: bool,
    /// Optional cancellation flag checked between model and tool steps (ACP session/cancel).
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Output style applied to the system prompt.
    pub output_style: OutputStyle,
    /// Extended thinking budget in tokens, when enabled.
    pub thinking: Option<u32>,
    /// Stream responses with SSE (default true; `--no-stream` turns it off).
    pub stream: bool,
    /// Connected MCP servers, when any.
    pub mcp: Option<Arc<McpHub>>,
}

/// Minimum extended-thinking budget accepted by the Messages API.
pub const MIN_THINKING_BUDGET: u32 = 1024;
/// Maximum extended-thinking budget this CLI will request.
pub const MAX_THINKING_BUDGET: u32 = 64_000;

/// True when the model is known to accept the extended-thinking parameter.
/// Haiku models are excluded; any other id is allowed through.
pub fn model_supports_thinking(model: &str) -> bool {
    !model.to_ascii_lowercase().contains("haiku")
}

/// Resolve a requested thinking budget: clamped to the API range, dropped
/// with an explanatory note for models that do not take the parameter.
pub fn resolve_thinking(model: &str, requested: Option<u32>) -> (Option<u32>, Option<String>) {
    let Some(value) = requested else {
        return (None, None);
    };
    if value == 0 {
        return (None, None);
    }
    if !model_supports_thinking(model) {
        return (
            None,
            Some(format!(
                "extended thinking is not enabled for {model}; the budget {value} was ignored"
            )),
        );
    }
    let budget = value.clamp(MIN_THINKING_BUDGET, MAX_THINKING_BUDGET);
    let note = if budget != value {
        Some(format!("thinking budget {value} clamped to {budget}"))
    } else {
        None
    };
    (Some(budget), note)
}

impl AgentRuntime {
    /// Build the system prompt for the current state.
    pub fn system_prompt(&self) -> String {
        let mode_note = match self.mode {
            PermissionMode::Plan => Some(prompt::PLAN_NOTE.to_string()),
            PermissionMode::BypassPermissions => Some(prompt::BYPASS_NOTE.to_string()),
            _ => None,
        };
        let agents = if self.spawn_depth == 0 {
            self.agents
                .iter()
                .map(|a| (a.name.clone(), a.description.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let style_prompt = if self.output_style.prompt.trim().is_empty() {
            None
        } else {
            Some(self.output_style.prompt.clone())
        };
        let parts = PromptParts {
            cwd: self.cwd.display().to_string(),
            platform: prompt::platform_string(),
            date: Some(session::utc_date(session::unix_secs(SystemTime::now()))),
            model: self.model.clone(),
            mode: self.mode.as_str().to_string(),
            mode_note,
            memory: if self.memory_text.trim().is_empty() {
                None
            } else {
                Some(self.memory_text.clone())
            },
            skills: self
                .skills
                .iter()
                .map(|s| (s.name.clone(), s.description.clone()))
                .collect(),
            agents,
            agent_prompt: self.agent_prompt.clone(),
            style_prompt,
            style_replace_core: !self.output_style.keep_core,
        };
        prompt::build(&parts)
    }

    /// A client bound to the current model, if credentials exist.
    pub fn bound_client(&self) -> Option<Client> {
        self.client.as_ref().map(|c| c.with_model(&self.model))
    }

    /// Tool definitions sent to the model: built-ins plus connected MCP
    /// tools, filtered by `allowed_tools`.
    pub fn tool_specs(&self) -> Vec<Value> {
        let extra: Vec<Value> = self.mcp.as_ref().map(|hub| hub.tool_specs()).unwrap_or_default();
        tools::tool_specs_with(self.allowed_tools.as_deref(), &extra)
    }
}

/// Progress sink for the loop. Print modes and tests plug in their own.
pub trait Sink {
    /// A tool call is about to run.
    fn on_tool_start(&mut self, name: &str, input: &Value);
    /// A tool call finished.
    fn on_tool_end(&mut self, name: &str, outcome: &ToolOutcome);
    /// An assistant text block arrived (non-streaming path).
    fn on_text(&mut self, text: &str);
    /// A miscellaneous note (hook output, warnings).
    fn on_note(&mut self, text: &str);
    /// A streamed text delta arrived. Sinks that ignore deltas get nothing
    /// extra; streaming turns call this instead of [`Sink::on_text`].
    fn on_text_delta(&mut self, _text: &str) {}
    /// The streamed text of one assistant message ended.
    fn on_text_end(&mut self) {}
    /// A streamed extended-thinking delta arrived.
    fn on_thinking_delta(&mut self, _text: &str) {}
}

/// Sink that discards everything (used for JSON output and subagents).
#[derive(Debug, Default)]
pub struct SilentSink;

impl Sink for SilentSink {
    fn on_tool_start(&mut self, _name: &str, _input: &Value) {}
    fn on_tool_end(&mut self, _name: &str, _outcome: &ToolOutcome) {}
    fn on_text(&mut self, _text: &str) {}
    fn on_note(&mut self, _text: &str) {}
}

/// Sink that writes progress to stderr and optionally assistant text to stdout.
#[derive(Debug)]
pub struct TextSink {
    /// Print assistant text blocks to stdout.
    pub show_text: bool,
    /// Print tool progress lines to stderr.
    pub show_tools: bool,
    /// True while a streamed message is being written (so no newline got lost).
    streamed: bool,
}

impl TextSink {
    /// Interactive terminal: text on stdout, tool lines on stderr.
    pub fn interactive() -> TextSink {
        TextSink {
            show_text: true,
            show_tools: true,
            streamed: false,
        }
    }

    /// One-shot text output: only the assistant text on stdout, tool lines on stderr.
    pub fn print_mode() -> TextSink {
        TextSink {
            show_text: true,
            show_tools: true,
            streamed: false,
        }
    }
}

impl Sink for TextSink {
    fn on_tool_start(&mut self, name: &str, input: &Value) {
        if self.show_tools {
            let short = tools::short_input(name, input);
            if short.is_empty() {
                eprintln!("\u{25cf} {name}");
            } else {
                eprintln!("\u{25cf} {name}({short})");
            }
        }
    }

    fn on_tool_end(&mut self, name: &str, outcome: &ToolOutcome) {
        if !self.show_tools {
            return;
        }
        if outcome.is_error {
            let first = outcome.content.lines().next().unwrap_or("");
            eprintln!("  \u{2717} {name} failed: {}", truncate(first, 120));
        } else {
            eprintln!("  \u{2713} {name} ok ({} chars)", outcome.content.chars().count());
        }
    }

    fn on_text(&mut self, text: &str) {
        if self.show_text && !text.trim().is_empty() {
            println!("{text}");
        }
    }

    fn on_note(&mut self, text: &str) {
        eprintln!("note: {text}");
    }

    fn on_text_delta(&mut self, text: &str) {
        if !self.show_text || text.is_empty() {
            return;
        }
        use std::io::Write;
        let mut out = std::io::stdout();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
        self.streamed = true;
    }

    fn on_text_end(&mut self) {
        if self.streamed {
            println!();
            self.streamed = false;
        }
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}...")
    }
}

/// Why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The model returned no tool calls.
    Complete,
    /// The turn cap was reached first.
    MaxTurns,
    /// The caller cancelled the turn (ACP `session/cancel`).
    Cancelled,
}

fn is_cancelled(rt: &AgentRuntime) -> bool {
    rt.cancel
        .as_ref()
        .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false)
}

/// What one user turn produced.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    /// Final assistant text (the last text returned by the model).
    pub text: String,
    /// Model calls made in this turn.
    pub turns: u32,
    /// Why the turn ended.
    pub stop: StopReason,
    /// Tool calls executed in this turn.
    pub tool_calls: u64,
    /// Usage accumulated in this turn.
    pub usage: Usage,
}

fn fire_notification(rt: &AgentRuntime, session_id: &str, message: &str, sink: &mut dyn Sink) {
    if !rt.settings.hooks.contains_key("Notification") {
        return;
    }
    let payload = hooks::payload(
        "Notification",
        None,
        &[("message", json!(message)), ("session_id", json!(session_id))],
    );
    let outcome = hooks::run_event(&rt.settings, "Notification", None, &payload, &rt.cwd);
    if !outcome.output.is_empty() {
        sink.on_note(&format!("Notification hook: {}", outcome.output));
    }
}

/// Read a y/n answer from stdin when the session is interactive.
fn ask_user(tool: &str, short: &str) -> bool {
    let label = if short.is_empty() {
        tool.to_string()
    } else {
        format!("{tool}({})", truncate(short, 80))
    };
    eprint!("\nAllow {label}? [y/N] ");
    use std::io::Write;
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
    }
}

/// Interpret a hook's stdout as a JSON decision. Returns a block reason when
/// the hook asked to block.
fn hook_block_reason(output: &str) -> Option<String> {
    let trimmed = output.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        return None;
    };
    if value.get("decision").and_then(|d| d.as_str()) == Some("block") {
        let reason = value
            .get("reason")
            .and_then(|r| r.as_str())
            .unwrap_or("blocked by PreToolUse hook decision")
            .to_string();
        return Some(reason);
    }
    if let Some(specific) = value.get("hookSpecificOutput") {
        let decision = specific
            .get("permissionDecision")
            .and_then(|d| d.as_str())
            .unwrap_or("");
        if decision == "deny" {
            let reason = specific
                .get("permissionDecisionReason")
                .and_then(|r| r.as_str())
                .unwrap_or("denied by PreToolUse hook")
                .to_string();
            return Some(reason);
        }
    }
    None
}

fn pre_tool_hook(
    rt: &AgentRuntime,
    session_id: &str,
    name: &str,
    input: &Value,
    sink: &mut dyn Sink,
) -> Option<String> {
    if !rt.settings.hooks.contains_key("PreToolUse") {
        return None;
    }
    let payload = hooks::payload(
        "PreToolUse",
        Some(name),
        &[
            ("session_id", json!(session_id)),
            ("tool_input", input.clone()),
            ("cwd", json!(rt.cwd.display().to_string())),
            ("permission_mode", json!(rt.mode.as_str())),
        ],
    );
    let outcome = hooks::run_event(&rt.settings, "PreToolUse", Some(name), &payload, &rt.cwd);
    if outcome.blocked {
        return Some(format!("Blocked by PreToolUse hook: {}", outcome.reason));
    }
    if let Some(reason) = hook_block_reason(&outcome.output) {
        return Some(format!("Blocked by PreToolUse hook: {reason}"));
    }
    if !outcome.output.is_empty() {
        sink.on_note(&format!("PreToolUse hook output: {}", truncate(&outcome.output, 400)));
    }
    None
}

fn post_tool_hook(
    rt: &AgentRuntime,
    session_id: &str,
    name: &str,
    input: &Value,
    outcome: &ToolOutcome,
) -> Option<ToolOutcome> {
    if !rt.settings.hooks.contains_key("PostToolUse") {
        return None;
    }
    let response = json!({
        "content": truncate(&outcome.content, 20_000),
        "is_error": outcome.is_error,
    });
    let payload = hooks::payload(
        "PostToolUse",
        Some(name),
        &[
            ("session_id", json!(session_id)),
            ("tool_input", input.clone()),
            ("cwd", json!(rt.cwd.display().to_string())),
            ("permission_mode", json!(rt.mode.as_str())),
            ("tool_response", response),
        ],
    );
    let hook_outcome = hooks::run_event(&rt.settings, "PostToolUse", Some(name), &payload, &rt.cwd);
    if hook_outcome.blocked {
        return Some(ToolOutcome::err(format!(
            "Blocked by PostToolUse hook: {}",
            hook_outcome.reason
        )));
    }
    if let Some(reason) = hook_block_reason(&hook_outcome.output) {
        return Some(ToolOutcome::err(format!("Blocked by PostToolUse hook: {reason}")));
    }
    if !hook_outcome.output.is_empty() {
        let mut next = outcome.clone();
        next.content.push_str(&format!(
            "\n\n[PostToolUse hook output]\n{}",
            truncate(&hook_outcome.output, 4000)
        ));
        return Some(next);
    }
    None
}

fn subagent_allowed_tools(rt: &AgentRuntime, agent: Option<&AgentDef>) -> Option<Vec<String>> {
    // The subagent runs at depth `rt.spawn_depth + 1`; it may not spawn a
    // further subagent when that would reach MAX_SPAWN_DEPTH. A parent tool
    // restriction (command allowed-tools or a parent subagent) always
    // narrows the child's set.
    let depth_exceeded = rt.spawn_depth + 2 >= MAX_SPAWN_DEPTH;
    let agent_names = agent.and_then(|a| a.tool_names());
    let drop_task = |names: Vec<String>| -> Vec<String> {
        names
            .into_iter()
            .filter(|name| !depth_exceeded || name != "Task")
            .collect()
    };
    match (agent_names, &rt.allowed_tools) {
        (Some(names), Some(parent)) => Some(
            drop_task(names)
                .into_iter()
                .filter(|name| tools::allowed_by(parent, name))
                .collect(),
        ),
        (Some(names), None) => Some(drop_task(names)),
        (None, Some(parent)) => Some(drop_task(parent.clone())),
        (None, None) => {
            if depth_exceeded {
                Some(drop_task(
                    tools::TOOL_NAMES.iter().map(|name| name.to_string()).collect(),
                ))
            } else {
                None
            }
        }
    }
}

fn run_subagent(rt: &AgentRuntime, input: &Value, sink: &mut dyn Sink) -> ToolOutcome {
    let description = tools::short_input("Task", input);
    let prompt_text = match input.get("prompt").and_then(|v| v.as_str()) {
        Some(p) if !p.trim().is_empty() => p.to_string(),
        _ => return ToolOutcome::err("missing required string argument 'prompt'"),
    };
    if rt.spawn_depth + 1 >= MAX_SPAWN_DEPTH {
        return ToolOutcome::err(format!(
            "subagent nesting limit reached (depth {}); finish the work directly",
            rt.spawn_depth
        ));
    }
    let subagent_type = input.get("subagent_type").and_then(|v| v.as_str()).unwrap_or("");
    let agent = rt
        .agents
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(subagent_type.trim()));
    if !subagent_type.trim().is_empty() && agent.is_none() {
        let names: Vec<&str> = rt.agents.iter().map(|a| a.name.as_str()).collect();
        return ToolOutcome::err(format!(
            "unknown subagent_type '{subagent_type}'; available: {}",
            if names.is_empty() {
                "(none)".to_string()
            } else {
                names.join(", ")
            }
        ));
    }

    let mut sub = rt.clone();
    sub.spawn_depth = rt.spawn_depth + 1;
    sub.interactive = false;
    sub.max_turns = rt.max_turns.clamp(1, SUBAGENT_MAX_TURNS);
    sub.agent_prompt = Some(match agent {
        Some(def) => format!("{}\n\n{}", prompt::SUBAGENT_PROMPT.trim(), def.body.trim()),
        None => prompt::SUBAGENT_PROMPT.to_string(),
    });
    sub.allowed_tools = subagent_allowed_tools(rt, agent);
    if let Some(def) = agent {
        sub.subagent_name = Some(def.name.clone());
        if let Some(model) = &def.model {
            sub.model = api::resolve_model(Some(model));
        }
    }
    sink.on_note(&format!(
        "Task: starting subagent '{}' for '{}' (depth {}, model {}, max {} turns)",
        agent.map(|a| a.name.as_str()).unwrap_or("general"),
        description,
        sub.spawn_depth,
        sub.model,
        sub.max_turns
    ));

    let mut conv = Conversation::ephemeral();
    let mut state = ToolState {
        mcp: rt.mcp.clone(),
        ..ToolState::default()
    };
    let mut inner_sink = SilentSink;
    match run_turn(&sub, &mut conv, &mut state, &prompt_text, &mut inner_sink) {
        Ok(outcome) => {
            let label = agent.map(|a| a.name.as_str()).unwrap_or("general-purpose");
            let note = match outcome.stop {
                StopReason::MaxTurns => format!("\n(subagent hit its {}-turn cap)", sub.max_turns),
                StopReason::Cancelled => "\n(subagent was cancelled)".to_string(),
                StopReason::Complete => String::new(),
            };
            ToolOutcome::ok(format!(
                "Subagent '{label}' finished: {} turn(s), {} tool call(s), {} input / {} output tokens.\n\n{}{note}",
                outcome.turns,
                outcome.tool_calls,
                outcome.usage.total_input(),
                outcome.usage.output_tokens,
                outcome.text.trim()
            ))
        }
        Err(err) => ToolOutcome::err(format!("subagent failed: {err}")),
    }
}

/// Sink that appends subagent notes to a progress buffer (background tasks).
struct ProgressSink {
    buffer: Arc<std::sync::Mutex<String>>,
}

impl Sink for ProgressSink {
    fn on_tool_start(&mut self, _name: &str, _input: &Value) {}
    fn on_tool_end(&mut self, _name: &str, _outcome: &ToolOutcome) {}
    fn on_text(&mut self, _text: &str) {}
    fn on_note(&mut self, text: &str) {
        if let Ok(mut buffer) = self.buffer.lock() {
            if !buffer.is_empty() && !buffer.ends_with('\n') {
                buffer.push('\n');
            }
            buffer.push_str(&format!("note: {text}\n"));
        }
    }
}

/// Start a Task call on a background thread when `run_in_background` is true.
fn spawn_background_task(rt: &AgentRuntime, state: &ToolState, input: &Value, sink: &mut dyn Sink) -> ToolOutcome {
    let has_prompt = input
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(|p| !p.trim().is_empty())
        .unwrap_or(false);
    if !has_prompt {
        return ToolOutcome::err("missing required string argument 'prompt'");
    }
    if rt.spawn_depth + 1 >= MAX_SPAWN_DEPTH {
        return ToolOutcome::err(format!(
            "subagent nesting limit reached (depth {}); finish the work directly",
            rt.spawn_depth
        ));
    }
    let label = input
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or("background task")
        .to_string();
    let rt_clone = rt.clone();
    let input_clone = input.clone();
    let id = state.background.start(label.clone(), move |buffer| {
        let mut progress = ProgressSink { buffer };
        run_subagent(&rt_clone, &input_clone, &mut progress)
    });
    sink.on_note(&format!("Task: started background task {id} ({label})"));
    ToolOutcome::ok(format!(
        "Background task {id} started ({label}). Continue other work, then read it with TaskOutput (task_id: \"{id}\") or list tasks with TaskList."
    ))
}

fn execute_call(
    rt: &AgentRuntime,
    state: &mut ToolState,
    name: &str,
    input: &Value,
    sink: &mut dyn Sink,
) -> ToolOutcome {
    if name == "Task" {
        if input
            .get("run_in_background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return spawn_background_task(rt, state, input, sink);
        }
        return run_subagent(rt, input, sink);
    }
    tools::dispatch(name, input, state, &rt.cwd, &rt.home, &rt.skills)
}

/// Apply a custom command's frontmatter overrides for one turn: `model`
/// switches the model used for the request and `allowed-tools` narrows the
/// tool set (intersected with any existing restriction).
pub fn apply_expansion(rt: &AgentRuntime, expansion: &commands::Expansion) -> AgentRuntime {
    let mut next = rt.clone();
    if let Some(model) = &expansion.model {
        if !model.trim().is_empty() {
            next.model = api::resolve_model(Some(model));
        }
    }
    if let Some(list) = &expansion.allowed_tools {
        let names: Vec<String> = list
            .iter()
            .map(|item| match item.find('(') {
                Some(index) => item[..index].trim().to_string(),
                None => item.trim().to_string(),
            })
            .filter(|name| !name.is_empty())
            .collect();
        if !names.is_empty() {
            next.allowed_tools = Some(match &rt.allowed_tools {
                Some(existing) => existing
                    .iter()
                    .filter(|name| tools::allowed_by(&names, name))
                    .cloned()
                    .collect(),
                None => names,
            });
        }
    }
    next
}

/// Run one user turn: send the prompt, execute tool calls until the model
/// answers without asking for more, and return the final text.
pub fn run_turn(
    rt: &AgentRuntime,
    conv: &mut Conversation,
    state: &mut ToolState,
    user_text: &str,
    sink: &mut dyn Sink,
) -> Result<TurnOutcome, String> {
    if let Err(err) = conv.log_message(Msg::user_text(user_text), None) {
        sink.on_note(&format!("warning: cannot write transcript: {err}"));
    }
    let Some(client) = rt.bound_client() else {
        return Err(
            "no credentials: set ANTHROPIC_API_KEY or log in with Claude Code (~/.claude/.credentials.json)"
                .to_string(),
        );
    };
    let mut turns: u32 = 0;
    let mut tool_calls: u64 = 0;
    let mut usage_total = Usage::default();
    let mut last_text = String::new();
    let max_turns = rt.max_turns.max(1);

    loop {
        if is_cancelled(rt) {
            return Ok(TurnOutcome {
                text: last_text,
                turns,
                stop: StopReason::Cancelled,
                tool_calls,
                usage: usage_total,
            });
        }
        if turns >= max_turns {
            return Ok(TurnOutcome {
                text: last_text,
                turns,
                stop: StopReason::MaxTurns,
                tool_calls,
                usage: usage_total,
            });
        }
        let request = MessageRequest {
            model: client.model.clone(),
            max_tokens: DEFAULT_MAX_TOKENS,
            system: rt.system_prompt(),
            messages: conv.messages.clone(),
            tools: rt.tool_specs(),
            cache: true,
            stream: rt.stream,
            thinking: rt.thinking,
        };
        let response = if rt.stream {
            let mut on_delta = |delta: sse::Delta<'_>| match delta {
                sse::Delta::Text(text) => sink.on_text_delta(text),
                sse::Delta::Thinking(text) => sink.on_thinking_delta(text),
            };
            match client.send_streaming(&request, &mut on_delta) {
                Ok(response) => response,
                Err(err) => return Err(format!("{err}")),
            }
        } else {
            match client.send(&request) {
                Ok(response) => response,
                Err(err) => return Err(format!("{err}")),
            }
        };
        turns += 1;
        usage_total.add(&response.usage);
        if is_cancelled(rt) {
            return Ok(TurnOutcome {
                text: last_text,
                turns,
                stop: StopReason::Cancelled,
                tool_calls,
                usage: usage_total,
            });
        }
        let text = response.text();
        if let Err(err) = conv.log_message(Msg::assistant(response.content.clone()), Some(&response.usage)) {
            sink.on_note(&format!("warning: cannot write transcript: {err}"));
        }
        if !text.trim().is_empty() {
            if rt.stream {
                // Deltas were already surfaced as they arrived.
                sink.on_text_end();
            } else {
                sink.on_text(&text);
            }
            last_text = text.clone();
        }
        let calls: Vec<(String, String, Value)> = response
            .content
            .iter()
            .filter_map(|block| match block {
                Block::ToolUse { id, name, input, .. } => Some((id.clone(), name.clone(), input.clone())),
                _ => None,
            })
            .collect();
        if calls.is_empty() {
            return Ok(TurnOutcome {
                text: last_text,
                turns,
                stop: StopReason::Complete,
                tool_calls,
                usage: usage_total,
            });
        }

        let mut results: Vec<Option<ToolOutcome>> = vec![None; calls.len()];
        let mut runnable: Vec<usize> = Vec::new();

        // Permission check and PreToolUse hooks, in call order.
        let cancelled_now = is_cancelled(rt);
        for (index, (_, name, input)) in calls.iter().enumerate() {
            if cancelled_now {
                results[index] = Some(ToolOutcome::err("cancelled by client"));
                continue;
            }
            if let Some(allowed) = &rt.allowed_tools {
                if !tools::allowed_by(allowed, name) {
                    results[index] = Some(ToolOutcome::err(format!(
                        "Permission denied: tool '{name}' is not allowed for this turn (allowed: {}).",
                        allowed.join(", ")
                    )));
                    continue;
                }
            }
            let target = tools::permission_target(name, input, &rt.cwd, &rt.home);
            let decision = permission::evaluate(rt.mode, &rt.rules, name, &target, &rt.cwd, &rt.home);
            let allowed = match decision {
                Decision::Allow => true,
                Decision::Deny(reason) => {
                    results[index] = Some(ToolOutcome::err(format!("Permission denied: {reason}")));
                    false
                }
                Decision::Ask(reason) => {
                    if rt.interactive {
                        let short = if target.is_empty() {
                            tools::short_input(name, input)
                        } else {
                            target.clone()
                        };
                        if ask_user(name, &short) {
                            true
                        } else {
                            results[index] = Some(ToolOutcome::err(format!("Permission denied by user: {reason}")));
                            false
                        }
                    } else if rt.auto_allow_asks {
                        true
                    } else {
                        results[index] = Some(ToolOutcome::err(format!(
                            "Permission denied: {reason}. This session is non-interactive, so nothing could be asked; add an allow rule to settings.json or use --permission-mode acceptEdits|bypassPermissions."
                        )));
                        false
                    }
                }
            };
            if !allowed {
                continue;
            }
            if let Some(blocked) = pre_tool_hook(rt, &conv.session_id, name, input, sink) {
                results[index] = Some(ToolOutcome::err(blocked));
                continue;
            }
            runnable.push(index);
        }

        // Read-only calls run together; everything else stays in order.
        let mut parallel: Vec<usize> = Vec::new();
        let mut sequential: Vec<usize> = Vec::new();
        for index in &runnable {
            let name = &calls[*index].1;
            if permission::tool_kind(name) == ToolKind::ReadOnly && name != "Task" {
                parallel.push(*index);
            } else {
                sequential.push(*index);
            }
        }

        let mut parallel_done: Vec<(usize, ToolOutcome)> = Vec::new();
        if is_cancelled(rt) {
            for index in runnable {
                results[index] = Some(ToolOutcome::err("cancelled by client"));
            }
            parallel.clear();
            sequential.clear();
        }
        if parallel.len() > 1 {
            for index in &parallel {
                sink.on_tool_start(&calls[*index].1, &calls[*index].2);
            }
            let collected: Vec<(usize, ToolOutcome, Vec<PathBuf>)> = std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for &index in &parallel {
                    let (_, name, input) = calls[index].clone();
                    let mut local = ToolState {
                        read_files: state.read_files.clone(),
                        todos: Vec::new(),
                        edits: 0,
                        ..ToolState::default()
                    };
                    let cwd = rt.cwd.clone();
                    let home = rt.home.clone();
                    let skills = rt.skills.clone();
                    handles.push(scope.spawn(move || {
                        let outcome = tools::dispatch(&name, &input, &mut local, &cwd, &home, &skills);
                        let reads: Vec<PathBuf> = local.read_files.into_iter().collect();
                        (index, outcome, reads)
                    }));
                }
                handles.into_iter().filter_map(|handle| handle.join().ok()).collect()
            });
            for (index, outcome, reads) in collected {
                state.read_files.extend(reads);
                parallel_done.push((index, outcome));
            }
        } else {
            sequential.append(&mut parallel);
            sequential.sort_unstable();
        }

        for index in sequential {
            let (_, name, input) = calls[index].clone();
            if is_cancelled(rt) {
                results[index] = Some(ToolOutcome::err("cancelled by client"));
                continue;
            }
            sink.on_tool_start(&name, &input);
            let mut outcome = execute_call(rt, state, &name, &input, sink);
            if let Some(post) = post_tool_hook(rt, &conv.session_id, &name, &input, &outcome) {
                outcome = post;
            }
            sink.on_tool_end(&name, &outcome);
            results[index] = Some(outcome);
        }

        parallel_done.sort_by_key(|(index, _)| *index);
        for (index, mut outcome) in parallel_done {
            let (_, name, input) = calls[index].clone();
            if let Some(post) = post_tool_hook(rt, &conv.session_id, &name, &input, &outcome) {
                outcome = post;
            }
            sink.on_tool_end(&name, &outcome);
            results[index] = Some(outcome);
        }

        let mut blocks: Vec<Block> = Vec::with_capacity(calls.len());
        for (index, (id, _, _)) in calls.iter().enumerate() {
            let outcome = results[index]
                .clone()
                .unwrap_or_else(|| ToolOutcome::err("tool call was not executed"));
            blocks.push(Block::tool_result(
                id.clone(),
                outcome.content.clone(),
                outcome.is_error,
            ));
        }
        if let Err(err) = conv.log_message(
            Msg {
                role: Role::User,
                content: blocks,
            },
            None,
        ) {
            sink.on_note(&format!("warning: cannot write transcript: {err}"));
        }
        tool_calls += calls.len() as u64;
    }
}

/// Emit the end-of-turn notification hook.
pub fn notify_turn_done(rt: &AgentRuntime, session_id: &str, sink: &mut dyn Sink) {
    fire_notification(
        rt,
        session_id,
        "claude-code-rs finished a turn and is waiting for input",
        sink,
    );
}

/// Build the plain-text transcript used by /compact.
fn transcript_for_compact(messages: &[Msg]) -> String {
    let mut out = String::new();
    for msg in messages {
        match msg.role {
            Role::User => {
                for block in &msg.content {
                    match block {
                        Block::Text { text, .. } => {
                            out.push_str(&format!("USER: {}\n", truncate(text, 4000)));
                        }
                        Block::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            ..
                        } => {
                            out.push_str(&format!(
                                "[tool result {} {}: {}]\n",
                                tool_use_id,
                                if *is_error { "error" } else { "ok" },
                                truncate(content, 800)
                            ));
                        }
                        _ => {}
                    }
                }
            }
            Role::Assistant => {
                for block in &msg.content {
                    match block {
                        Block::Text { text, .. } => {
                            out.push_str(&format!("ASSISTANT: {}\n", truncate(text, 2000)));
                        }
                        Block::ToolUse { name, input, .. } => {
                            out.push_str(&format!(
                                "[tool call {}({})]\n",
                                name,
                                truncate(&tools::short_input(name, input), 160)
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let max_chars = 60_000usize;
    if out.chars().count() > max_chars {
        let tail: String = out
            .chars()
            .rev()
            .take(max_chars)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return format!("(... earlier transcript trimmed ...)\n{tail}");
    }
    out
}

/// Cheap summary used when the model cannot be called.
fn local_summary(messages: &[Msg]) -> String {
    let mut tool_calls = 0usize;
    let mut text = String::new();
    for msg in messages {
        for block in &msg.content {
            if let Block::ToolUse { .. } = block {
                tool_calls += 1;
            }
        }
        if msg.role == Role::User {
            let single = msg.text();
            if !single.trim().is_empty() {
                text = single;
            }
        }
    }
    format!(
        "Compacted {} earlier messages and {} tool calls without a model summary.\nMost recent user request: {}",
        messages.len(),
        tool_calls,
        truncate(text.trim(), 600)
    )
}

fn summarize_with_model(rt: &AgentRuntime, transcript: &str) -> Option<String> {
    let client = rt.bound_client()?;
    let request = MessageRequest {
        model: client.model.clone(),
        max_tokens: 2048,
        system: prompt::COMPACT_PROMPT.to_string(),
        messages: vec![Msg::user_text(format!("Transcript to compress:\n\n{transcript}"))],
        tools: Vec::new(),
        cache: true,
        stream: false,
        thinking: None,
    };
    match client.send(&request) {
        Ok(response) => {
            let text = response.text();
            if text.trim().is_empty() {
                None
            } else {
                Some(text.trim().to_string())
            }
        }
        Err(_) => None,
    }
}

/// Compress the conversation: summarise earlier messages (with the model when
/// available, otherwise locally) and keep the tail intact.
pub fn compact_conversation(rt: &AgentRuntime, conv: &mut Conversation, sink: &mut dyn Sink) -> Result<String, String> {
    let total = conv.messages.len();
    if total < 3 {
        return Err("nothing to compact yet (need at least 3 messages)".to_string());
    }
    let mut split = total.saturating_sub(2);
    while split > 0 && conv.messages[split].role == Role::Assistant {
        split -= 1;
    }
    if split == 0 {
        split = total.saturating_sub(1);
    }
    let dropped = &conv.messages[..split];
    let keep: Vec<Msg> = conv.messages[split..].to_vec();
    let transcript = transcript_for_compact(dropped);
    let summary = match summarize_with_model(rt, &transcript) {
        Some(text) => text,
        None => {
            if rt.client.is_none() {
                sink.on_note("compact: no credentials, using the local summary");
            } else {
                sink.on_note("compact: model summary failed, using the local summary");
            }
            local_summary(dropped)
        }
    };
    conv.apply_compaction(&summary, split, keep)
        .map_err(|err| format!("cannot write transcript: {err}"))?;
    Ok(summary)
}

/// Cost totals for a conversation.
pub fn conversation_totals(conv: &Conversation) -> CostTotals {
    let mut totals = CostTotals::default();
    totals.add(&conv.usage);
    totals.requests = conv.requests;
    totals
}

/// One-line cost estimate for /cost and the JSON result.
pub fn cost_line(conv: &Conversation, model: &str) -> String {
    cost::summary_line(&conversation_totals(conv), model)
}

/// Render a conversation as a Markdown transcript (used by `/export`).
///
/// The document has a small header with the session metadata, then one
/// section per message: text, tool calls (JSON), tool results and thinking
/// blocks (collapsed). Tool output is capped at 6000 characters per block so
/// the export stays readable.
pub fn export_markdown(conv: &Conversation) -> String {
    let usage = &conv.usage;
    let mut out = String::new();
    out.push_str("# claude-code-rs transcript\n\n");
    out.push_str(&format!("- Session: `{}`\n", conv.session_id));
    out.push_str(&format!("- Model: `{}`\n", conv.model()));
    if let Some(path) = &conv.transcript_path {
        out.push_str(&format!("- Transcript: `{}`\n", path.display()));
    }
    out.push_str(&format!("- Messages: {}\n", conv.messages.len()));
    out.push_str(&format!("- Requests: {}\n", conv.requests));
    out.push_str(&format!(
        "- Tokens: {} input ({} cache write, {} cache read), {} output\n",
        usage.input_tokens, usage.cache_creation_input_tokens, usage.cache_read_input_tokens, usage.output_tokens
    ));
    out.push_str("\n---\n");
    for (index, msg) in conv.messages.iter().enumerate() {
        let title = match msg.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        out.push_str(&format!("\n## {}. {title}\n\n", index + 1));
        for block in &msg.content {
            match block {
                Block::Text { text, .. } => {
                    out.push_str(text.trim_end());
                    out.push_str("\n\n");
                }
                Block::Thinking { thinking } => {
                    out.push_str("<details><summary>Thinking</summary>\n\n");
                    out.push_str(thinking.trim());
                    out.push_str("\n\n</details>\n\n");
                }
                Block::ToolUse { id, name, input, .. } => {
                    out.push_str(&format!(
                        "<details><summary>Tool call <code>{name}</code> ({id})</summary>\n\n"
                    ));
                    out.push_str("~~~json\n");
                    let pretty = serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
                    out.push_str(&pretty);
                    out.push_str("\n~~~\n\n</details>\n\n");
                }
                Block::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => {
                    out.push_str(&format!(
                        "**Tool result** `{tool_use_id}` ({})\n\n",
                        if *is_error { "error" } else { "ok" }
                    ));
                    let (body, cut) = {
                        let max = 6000usize;
                        if content.chars().count() <= max {
                            (content.clone(), false)
                        } else {
                            (content.chars().take(max).collect::<String>(), true)
                        }
                    };
                    out.push_str("~~~text\n");
                    out.push_str(body.trim_end());
                    if cut {
                        out.push_str("\n... (truncated for export)");
                    }
                    out.push_str("\n~~~\n\n");
                }
            }
        }
    }
    out
}

/// A single doctor check.
#[derive(Debug, Clone)]
pub struct DoctorCheck {
    /// Check name.
    pub name: String,
    /// True when the check passed.
    pub ok: bool,
    /// What was found.
    pub detail: String,
}

/// Environment and configuration checks for /doctor.
pub fn doctor_report(rt: &AgentRuntime, conv: &Conversation) -> Vec<DoctorCheck> {
    let mut checks: Vec<DoctorCheck> = Vec::new();
    let mut push = |name: &str, ok: bool, detail: String| {
        checks.push(DoctorCheck {
            name: name.to_string(),
            ok,
            detail,
        });
    };

    push("version", true, format!("claude-code-rs {}", env!("CARGO_PKG_VERSION")));
    push("home", rt.home.is_dir(), format!("{}", rt.home.display()));
    push(
        "config dir",
        rt.config_dir.is_dir(),
        format!("{}", rt.config_dir.display()),
    );
    match Settings::load_merged(&rt.cwd, &rt.config_dir) {
        Ok(settings) => {
            let mut detail = format!(
                "settings.json ok; {} allow rule(s), {} deny rule(s), {} hook event(s)",
                settings.permissions.allow.len(),
                settings.permissions.deny.len(),
                settings.hooks.len()
            );
            if !rt.rules.invalid.is_empty() {
                detail.push_str(&format!("; invalid rules: {}", rt.rules.invalid.join(", ")));
            }
            push("settings", rt.rules.invalid.is_empty(), detail);
        }
        Err(err) => push("settings", false, err),
    }
    push(
        "permission mode",
        true,
        format!(
            "{} ({} allow, {} deny)",
            rt.mode,
            rt.rules.allow.len(),
            rt.rules.deny.len()
        ),
    );
    push(
        "memory",
        true,
        if rt.memory_files.is_empty() {
            "no CLAUDE.md files found".to_string()
        } else {
            format!(
                "{} file(s): {}",
                rt.memory_files.len(),
                rt.memory_files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        },
    );
    push(
        "commands",
        true,
        format!(
            "{} custom command(s): {}",
            rt.commands.len(),
            if rt.commands.is_empty() {
                "none".to_string()
            } else {
                rt.commands.iter().map(|c| c.slash()).collect::<Vec<_>>().join(" ")
            }
        ),
    );
    push(
        "agents",
        true,
        format!(
            "{} subagent(s): {}",
            rt.agents.len(),
            if rt.agents.is_empty() {
                "none".to_string()
            } else {
                rt.agents.iter().map(|a| a.name.clone()).collect::<Vec<_>>().join(", ")
            }
        ),
    );
    push(
        "skills",
        true,
        format!(
            "{} skill(s): {}",
            rt.skills.len(),
            if rt.skills.is_empty() {
                "none".to_string()
            } else {
                rt.skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>().join(", ")
            }
        ),
    );
    match &rt.client {
        Some(client) => {
            let now_ms = session::unix_millis(SystemTime::now());
            let expired = client.credential().is_expired(now_ms);
            push(
                "credentials",
                !expired,
                format!(
                    "{}; endpoint {}",
                    client.credential().describe(now_ms),
                    client.endpoint()
                ),
            );
        }
        None => push(
            "credentials",
            false,
            "none found: set ANTHROPIC_API_KEY or log in with Claude Code".to_string(),
        ),
    }
    push(
        "model",
        true,
        format!("{} (alias: {})", rt.model, api::resolve_model(Some(&rt.model))),
    );
    push(
        "output style",
        true,
        format!(
            "{} ({})",
            rt.output_style.name,
            if rt.output_style.builtin { "built-in" } else { "custom" }
        ),
    );
    push(
        "thinking",
        true,
        match rt.thinking {
            Some(budget) => format!("enabled, budget {budget} tokens"),
            None => "off (--thinking N enables it where the model supports it)".to_string(),
        },
    );
    push(
        "streaming",
        true,
        if rt.stream {
            "on (SSE deltas)".to_string()
        } else {
            "off (--no-stream: one JSON response)".to_string()
        },
    );
    match &rt.mcp {
        Some(hub) => {
            let servers = hub.server_summaries();
            push(
                "mcp",
                !servers.is_empty(),
                if servers.is_empty() {
                    "no MCP servers connected".to_string()
                } else {
                    format!(
                        "{} server(s): {}",
                        servers.len(),
                        servers
                            .iter()
                            .map(|(name, count)| format!("{name} ({count} tool(s))"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
            );
            for note in hub.notes() {
                push("mcp note", true, note.clone());
            }
        }
        None => push("mcp", true, "no MCP servers configured".to_string()),
    }
    let root = config::session_root(&rt.home);
    let store = SessionStore::new(&root, &rt.cwd);
    let sessions = store.list();
    push(
        "sessions",
        true,
        format!(
            "{} session(s) in {} ({} total bytes)",
            sessions.len(),
            store.dir.display(),
            sessions.iter().map(|s| s.bytes).sum::<u64>()
        ),
    );
    push(
        "transcript",
        true,
        match &conv.transcript_path {
            Some(path) => format!("{}", path.display()),
            None => "not written yet (created on the first message)".to_string(),
        },
    );
    checks
}

/// Result of a subagent-free parse check used by tests: a request that would
/// be sent for the given conversation.
pub fn preview_request(rt: &AgentRuntime, conv: &Conversation) -> MessageRequest {
    MessageRequest {
        model: rt.model.clone(),
        max_tokens: DEFAULT_MAX_TOKENS,
        system: rt.system_prompt(),
        messages: conv.messages.clone(),
        tools: rt.tool_specs(),
        cache: true,
        stream: rt.stream,
        thinking: rt.thinking,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_decision_parsing() {
        assert!(hook_block_reason("just text").is_none());
        assert!(hook_block_reason("{}").is_none());
        assert_eq!(
            hook_block_reason(r#"{"decision":"block","reason":"no writes"}"#).as_deref(),
            Some("no writes")
        );
        assert_eq!(
            hook_block_reason(
                r#"{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"nope"}}"#
            )
            .as_deref(),
            Some("nope")
        );
        assert_eq!(
            hook_block_reason(r#"{"hookSpecificOutput":{"permissionDecision":"allow"}}"#),
            None
        );
        assert_eq!(
            hook_block_reason(r#"{"decision":"block"}"#).as_deref(),
            Some("blocked by PreToolUse hook decision")
        );
    }

    #[test]
    fn export_markdown_covers_text_tools_and_thinking() {
        let mut conv = Conversation::ephemeral();
        conv.log_message(Msg::user_text("hello"), None).unwrap();
        conv.log_message(
            Msg::assistant(vec![
                Block::Thinking {
                    thinking: "Let me look.".to_string(),
                },
                Block::text("Reading the file."),
                Block::tool_use("toolu_1", "Read", json!({"file_path":"a.txt"})),
            ]),
            None,
        )
        .unwrap();
        conv.log_message(
            Msg {
                role: Role::User,
                content: vec![Block::tool_result("toolu_1", "line one\nline two", false)],
            },
            None,
        )
        .unwrap();
        let markdown = export_markdown(&conv);
        assert!(markdown.starts_with("# claude-code-rs transcript"));
        assert!(markdown.contains("## 1. User"));
        assert!(markdown.contains("hello"));
        assert!(markdown.contains("## 2. Assistant"));
        assert!(markdown.contains("<summary>Thinking</summary>"));
        assert!(markdown.contains("Reading the file."));
        assert!(markdown.contains("~~~json"));
        assert!(markdown.contains("\"file_path\": \"a.txt\""));
        assert!(markdown.contains("**Tool result** `toolu_1` (ok)"));
        assert!(markdown.contains("line one\nline two"));
    }

    #[test]
    fn local_summary_and_transcript_text() {
        let messages = vec![
            Msg::user_text("fix the bug"),
            Msg::assistant(vec![
                Block::text("Looking."),
                Block::tool_use("t1", "Read", json!({"file_path": "src/a.rs"})),
            ]),
            Msg {
                role: Role::User,
                content: vec![Block::tool_result("t1", "file body", false)],
            },
        ];
        let text = transcript_for_compact(&messages);
        assert!(text.contains("USER: fix the bug"));
        assert!(text.contains("[tool call Read(src/a.rs)]"));
        assert!(text.contains("[tool result t1 ok"));
        let summary = local_summary(&messages);
        assert!(summary.contains("3 earlier messages"));
        assert!(summary.contains("1 tool calls"));
    }
}
