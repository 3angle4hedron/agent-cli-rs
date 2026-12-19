//! Tool implementations: Read, Write, Edit, MultiEdit, Bash, Glob, Grep, LS,
//! TodoWrite, TodoRead, WebFetch, WebSearch, Skill, TaskList, TaskOutput and
//! MCP proxy tools. (`Task` is implemented in the agent loop because it needs
//! the model client.)
//!
//! All file paths accept `~`, absolute paths, or paths relative to the working
//! directory. Read records which files were read in this session so Edit and
//! Write refuse to touch an existing file that has not been inspected.
//!
//! MCP tools registered as `mcp__<server>__<tool>` are dispatched through
//! [`crate::mcp::McpHub`]; background subagent tasks are tracked in
//! [`crate::background::BackgroundTasks`]. Both live on [`ToolState`].

use crate::background::{BackgroundTasks, TaskStatus};
use crate::mcp::{self, McpHub};
use crate::permission::expand_spec;
use crate::skills::{find_skill, Skill};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Maximum lines Read returns without an explicit limit.
pub const READ_DEFAULT_LIMIT: usize = 2000;
/// Files larger than this are refused by Read.
pub const READ_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// Default Bash timeout in milliseconds.
pub const BASH_DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Maximum Bash timeout in milliseconds.
pub const BASH_MAX_TIMEOUT_MS: u64 = 600_000;
/// Output cap for Bash and WebFetch.
pub const OUTPUT_CHAR_LIMIT: usize = 30_000;
/// Maximum matches Glob and Grep return.
pub const MATCH_LIMIT: usize = 200;

/// A todo item tracked by the TodoWrite tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    /// What needs doing.
    pub content: String,
    /// One of pending, in_progress, completed.
    pub status: String,
    /// Present-continuous label, optional.
    pub active_form: Option<String>,
}

/// Mutable per-session tool state.
#[derive(Debug, Clone, Default)]
pub struct ToolState {
    /// Canonical paths read (or created) in this session.
    pub read_files: HashSet<PathBuf>,
    /// Latest todo list.
    pub todos: Vec<TodoItem>,
    /// Number of file edits applied.
    pub edits: usize,
    /// Connected MCP servers, when any are configured.
    pub mcp: Option<Arc<McpHub>>,
    /// Background subagent task registry.
    pub background: BackgroundTasks,
}

/// Result of running one tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    /// Text handed back to the model.
    pub content: String,
    /// True when the call failed; sent as `is_error`.
    pub is_error: bool,
}

impl ToolOutcome {
    /// Successful outcome.
    pub fn ok(content: impl Into<String>) -> ToolOutcome {
        ToolOutcome {
            content: content.into(),
            is_error: false,
        }
    }

    /// Failed outcome.
    pub fn err(content: impl Into<String>) -> ToolOutcome {
        ToolOutcome {
            content: content.into(),
            is_error: true,
        }
    }
}

/// Names of every built-in tool exposed to the model. MCP tools are added per
/// connection as `mcp__<server>__<tool>`.
pub const TOOL_NAMES: [&str; 16] = [
    "Read",
    "Write",
    "Edit",
    "MultiEdit",
    "Bash",
    "Glob",
    "Grep",
    "LS",
    "TodoWrite",
    "Task",
    "WebFetch",
    "WebSearch",
    "Skill",
    "TodoRead",
    "TaskList",
    "TaskOutput",
];

/// True when a tool name is allowed by an allow list. Built-in names compare
/// case-insensitively; an MCP name matches itself or its `mcp__server` prefix
/// (`mcp__files` allows every `mcp__files__*` tool).
pub fn allowed_by(list: &[String], name: &str) -> bool {
    list.iter().any(|item| {
        let item = item.trim();
        if item.is_empty() {
            return false;
        }
        if item.eq_ignore_ascii_case(name) {
            return true;
        }
        if item.starts_with(mcp::TOOL_PREFIX) && name.starts_with(&format!("{item}__")) {
            return true;
        }
        false
    })
}

fn schema(properties: Value, required: &[&str]) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("type".to_string(), json!("object"));
    object.insert("properties".to_string(), properties);
    object.insert("required".to_string(), json!(required));
    object.insert("additionalProperties".to_string(), json!(false));
    Value::Object(object)
}

/// Tool definitions in the shape the Messages API expects.
pub fn tool_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "Read",
            "description": "Read a text file. Output lines are numbered. Use offset (1-based line) and limit to page through large files. Read a file before editing or overwriting it.",
            "input_schema": schema(json!({
                "file_path": {"type": "string", "description": "Path to the file (absolute, ~, or relative to the working directory)."},
                "offset": {"type": "integer", "description": "First line to read, 1-based."},
                "limit": {"type": "integer", "description": "How many lines to read (default 2000)."}
            }), &["file_path"])
        }),
        json!({
            "name": "Write",
            "description": "Create a file or replace its contents completely. Parent directories are created. An existing file must be read in this session first.",
            "input_schema": schema(json!({
                "file_path": {"type": "string"},
                "content": {"type": "string"}
            }), &["file_path", "content"])
        }),
        json!({
            "name": "Edit",
            "description": "Replace an exact string in a file. old_string must match exactly once unless replace_all is true. The file must have been read in this session.",
            "input_schema": schema(json!({
                "file_path": {"type": "string"},
                "old_string": {"type": "string"},
                "new_string": {"type": "string"},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence."}
            }), &["file_path", "old_string", "new_string"])
        }),
        json!({
            "name": "MultiEdit",
            "description": "Apply several exact string replacements to one file in order.",
            "input_schema": schema(json!({
                "file_path": {"type": "string"},
                "edits": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "old_string": {"type": "string"},
                        "new_string": {"type": "string"},
                        "replace_all": {"type": "boolean"}
                    },
                    "required": ["old_string", "new_string"]
                }}
            }), &["file_path", "edits"])
        }),
        json!({
            "name": "Bash",
            "description": "Run a shell command in the working directory and return stdout, stderr and the exit code. Supports a timeout in milliseconds (default 120000, max 600000).",
            "input_schema": schema(json!({
                "command": {"type": "string", "description": "The shell command line."},
                "timeout": {"type": "integer", "description": "Timeout in milliseconds."},
                "description": {"type": "string", "description": "Short description of what the command does."}
            }), &["command"])
        }),
        json!({
            "name": "Glob",
            "description": "Find files by glob pattern (** and * supported). Returns matching paths, at most 200.",
            "input_schema": schema(json!({
                "pattern": {"type": "string", "description": "Glob pattern, e.g. **/*.rs"},
                "path": {"type": "string", "description": "Directory to search from (default: working directory)."}
            }), &["pattern"])
        }),
        json!({
            "name": "Grep",
            "description": "Search file contents with a regular expression. Returns path:line:text rows, at most 200.",
            "input_schema": schema(json!({
                "pattern": {"type": "string", "description": "Regular expression."},
                "path": {"type": "string", "description": "File or directory to search (default: working directory)."},
                "glob": {"type": "string", "description": "Only search files matching this glob."},
                "ignore_case": {"type": "boolean"}
            }), &["pattern"])
        }),
        json!({
            "name": "LS",
            "description": "List a directory. Directories end with '/'. Defaults to the working directory.",
            "input_schema": schema(json!({
                "path": {"type": "string"}
            }), &[])
        }),
        json!({
            "name": "TodoWrite",
            "description": "Replace the session todo list. Status is pending, in_progress or completed.",
            "input_schema": schema(json!({
                "todos": {"type": "array", "items": {
                    "type": "object",
                    "properties": {
                        "content": {"type": "string"},
                        "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                        "activeForm": {"type": "string"}
                    },
                    "required": ["content", "status"]
                }}
            }), &["todos"])
        }),
        json!({
            "name": "Task",
            "description": "Start a subagent with its own fresh context and tool set. It works on the prompt and returns a summary. Use subagent_type to pick a specialised agent when one is listed. Set run_in_background to start it on a thread and return immediately; use TaskList and TaskOutput to read its result later.",
            "input_schema": schema(json!({
                "description": {"type": "string", "description": "Short 3-6 word task label."},
                "prompt": {"type": "string", "description": "Full instructions for the subagent."},
                "subagent_type": {"type": "string", "description": "Name of an agent from the Subagents list, if any."},
                "run_in_background": {"type": "boolean", "description": "Run the subagent on a background thread instead of waiting for it."}
            }), &["description", "prompt"])
        }),
        json!({
            "name": "TodoRead",
            "description": "Return the current session todo list.",
            "input_schema": schema(json!({}), &[])
        }),
        json!({
            "name": "WebFetch",
            "description": "Fetch an http/https URL and return its text (HTML is reduced to plain text, up to 30000 characters).",
            "input_schema": schema(json!({
                "url": {"type": "string"},
                "prompt": {"type": "string", "description": "What to look for (noted, not executed)."}
            }), &["url"])
        }),
        json!({
            "name": "WebSearch",
            "description": "Search the web for a query and return titles, URLs and snippets. Needs a search API key (TAVILY_API_KEY or BRAVE_SEARCH_API_KEY); without one the tool explains what is missing.",
            "input_schema": schema(json!({
                "query": {"type": "string", "description": "Search query."},
                "max_results": {"type": "integer", "description": "How many results to return (default 5, max 10)."}
            }), &["query"])
        }),
        json!({
            "name": "Skill",
            "description": "Load the full instructions of a skill listed in the Skills section.",
            "input_schema": schema(json!({
                "name": {"type": "string"}
            }), &["name"])
        }),
        json!({
            "name": "TaskList",
            "description": "List background tasks started with Task run_in_background=true: id, status, elapsed time and label.",
            "input_schema": schema(json!({}), &[])
        }),
        json!({
            "name": "TaskOutput",
            "description": "Read the output of a background task. Use block=true to wait until it finishes, with timeout_ms (default 30000, max 300000).",
            "input_schema": schema(json!({
                "task_id": {"type": "string", "description": "Task id from TaskList, e.g. task-1."},
                "block": {"type": "boolean", "description": "Wait for the task to finish before returning."},
                "timeout_ms": {"type": "integer", "description": "Maximum wait in milliseconds when block is true."}
            }), &["task_id"])
        }),
    ]
}

/// Tool definitions limited to an allowed name list (`None` means all tools),
/// with extra definitions (MCP tools) appended when allowed.
pub fn tool_specs_with(allowed: Option<&[String]>, extra: &[Value]) -> Vec<Value> {
    let mut specs = tool_specs();
    specs.extend(extra.iter().cloned());
    let Some(allowed) = allowed else {
        return specs;
    };
    specs
        .into_iter()
        .filter(|spec| {
            let name = spec.get("name").and_then(|n| n.as_str()).unwrap_or("");
            allowed_by(allowed, name)
        })
        .collect()
}

/// Tool definitions limited to an allowed name list (`None` means all tools).
pub fn tool_specs_filtered(allowed: Option<&[String]>) -> Vec<Value> {
    tool_specs_with(allowed, &[])
}

fn req_str(input: &Value, key: &str) -> Result<String, String> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

fn opt_str(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
}

fn opt_u64(input: &Value, key: &str) -> Option<u64> {
    input.get(key).and_then(|v| v.as_u64())
}

fn opt_bool(input: &Value, key: &str) -> bool {
    input.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// Resolve a path argument against `cwd` with `~` expansion.
pub fn resolve_path(raw: &str, cwd: &Path, home: &Path) -> PathBuf {
    expand_spec(raw, cwd, home)
}

fn key_of(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn truncate_chars(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_string(), false);
    }
    let cut: String = text.chars().take(max).collect();
    (cut, true)
}

/// Apply one exact-string replacement, reporting ambiguity instead of guessing.
pub fn edit_file(text: &str, old: &str, new: &str, replace_all: bool) -> Result<String, String> {
    if old.is_empty() {
        return Err("old_string must not be empty".to_string());
    }
    if old == new {
        return Err("old_string and new_string are identical; nothing to do".to_string());
    }
    let count = text.matches(old).count();
    if count == 0 {
        return Err("old_string was not found in the file".to_string());
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "old_string matches {count} places in the file; include more context to make it unique or set replace_all"
        ));
    }
    if replace_all {
        Ok(text.replace(old, new))
    } else {
        Ok(text.replacen(old, new, 1))
    }
}

fn read_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if meta.is_dir() {
        return Err(format!("{} is a directory; use LS or Glob", path.display()));
    }
    if meta.len() > READ_MAX_BYTES {
        return Err(format!(
            "{} is {} bytes, above the {} byte read limit",
            path.display(),
            meta.len(),
            READ_MAX_BYTES
        ));
    }
    let bytes = std::fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    if bytes.contains(&0) {
        return Err(format!("{} looks like a binary file", path.display()));
    }
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

fn tool_read(input: &Value, state: &mut ToolState, cwd: &Path, home: &Path) -> ToolOutcome {
    let raw = match req_str(input, "file_path") {
        Ok(raw) => raw,
        Err(err) => return ToolOutcome::err(err),
    };
    let path = resolve_path(&raw, cwd, home);
    let text = match read_text(&path) {
        Ok(text) => text,
        Err(err) => return ToolOutcome::err(err),
    };
    state.read_files.insert(key_of(&path));
    if text.is_empty() {
        return ToolOutcome::ok(format!("{} is empty.", path.display()));
    }
    let lines: Vec<&str> = text.lines().collect();
    let offset = opt_u64(input, "offset").unwrap_or(1).max(1) as usize;
    let limit = opt_u64(input, "limit")
        .map(|l| l as usize)
        .unwrap_or(READ_DEFAULT_LIMIT)
        .max(1);
    if offset > lines.len() {
        return ToolOutcome::err(format!(
            "offset {offset} is past the end of {} ({} lines)",
            path.display(),
            lines.len()
        ));
    }
    let start = offset - 1;
    let end = (start + limit).min(lines.len());
    let mut out = String::new();
    for (index, line) in lines[start..end].iter().enumerate() {
        out.push_str(&format!("{:>6}\u{2192}{}\n", start + index + 1, line));
    }
    if end < lines.len() {
        out.push_str(&format!(
            "\n(truncated: showing lines {}-{} of {}. Use offset and limit for more.)\n",
            offset,
            end,
            lines.len()
        ));
    }
    ToolOutcome::ok(out)
}

fn tool_write(input: &Value, state: &mut ToolState, cwd: &Path, home: &Path) -> ToolOutcome {
    let raw = match req_str(input, "file_path") {
        Ok(raw) => raw,
        Err(err) => return ToolOutcome::err(err),
    };
    let content = match req_str(input, "content") {
        Ok(content) => content,
        Err(err) => return ToolOutcome::err(err),
    };
    let path = resolve_path(&raw, cwd, home);
    if path.exists() && !state.read_files.contains(&key_of(&path)) {
        return ToolOutcome::err(format!(
            "{} already exists and has not been read in this session; Read it before overwriting",
            path.display()
        ));
    }
    if path.is_dir() {
        return ToolOutcome::err(format!("{} is a directory", path.display()));
    }
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            return ToolOutcome::err(format!("cannot create {}: {err}", parent.display()));
        }
    }
    let bytes = content.len();
    if let Err(err) = std::fs::write(&path, content.as_bytes()) {
        return ToolOutcome::err(format!("cannot write {}: {err}", path.display()));
    }
    state.read_files.insert(key_of(&path));
    ToolOutcome::ok(format!("Wrote {bytes} bytes to {}", path.display()))
}

fn read_for_edit(path: &Path, state: &ToolState) -> Result<String, String> {
    if !path.exists() {
        return Err(format!("{} does not exist; use Write to create it", path.display()));
    }
    if !state.read_files.contains(&key_of(path)) {
        return Err(format!(
            "{} has not been read in this session; Read it before editing",
            path.display()
        ));
    }
    read_text(path)
}

fn tool_edit(input: &Value, state: &mut ToolState, cwd: &Path, home: &Path) -> ToolOutcome {
    let raw = match req_str(input, "file_path") {
        Ok(raw) => raw,
        Err(err) => return ToolOutcome::err(err),
    };
    let old = match req_str(input, "old_string") {
        Ok(v) => v,
        Err(err) => return ToolOutcome::err(err),
    };
    let new = match req_str(input, "new_string") {
        Ok(v) => v,
        Err(err) => return ToolOutcome::err(err),
    };
    let replace_all = opt_bool(input, "replace_all");
    let path = resolve_path(&raw, cwd, home);
    let text = match read_for_edit(&path, state) {
        Ok(text) => text,
        Err(err) => return ToolOutcome::err(err),
    };
    let updated = match edit_file(&text, &old, &new, replace_all) {
        Ok(updated) => updated,
        Err(err) => return ToolOutcome::err(format!("{err} ({})", path.display())),
    };
    if let Err(err) = std::fs::write(&path, updated.as_bytes()) {
        return ToolOutcome::err(format!("cannot write {}: {err}", path.display()));
    }
    state.edits += 1;
    let replacements = if replace_all { text.matches(&old).count() } else { 1 };
    ToolOutcome::ok(format!(
        "Edited {} ({replacements} replacement{}).",
        path.display(),
        if replacements == 1 { "" } else { "s" }
    ))
}

fn tool_multi_edit(input: &Value, state: &mut ToolState, cwd: &Path, home: &Path) -> ToolOutcome {
    let raw = match req_str(input, "file_path") {
        Ok(raw) => raw,
        Err(err) => return ToolOutcome::err(err),
    };
    let Some(edits) = input.get("edits").and_then(|v| v.as_array()) else {
        return ToolOutcome::err("missing required array argument 'edits'".to_string());
    };
    if edits.is_empty() {
        return ToolOutcome::err("'edits' is empty".to_string());
    }
    let path = resolve_path(&raw, cwd, home);
    let mut text = match read_for_edit(&path, state) {
        Ok(text) => text,
        Err(err) => return ToolOutcome::err(err),
    };
    for (index, edit) in edits.iter().enumerate() {
        let old = match req_str(edit, "old_string") {
            Ok(v) => v,
            Err(err) => return ToolOutcome::err(format!("edit {}: {err}", index + 1)),
        };
        let new = match req_str(edit, "new_string") {
            Ok(v) => v,
            Err(err) => return ToolOutcome::err(format!("edit {}: {err}", index + 1)),
        };
        text = match edit_file(&text, &old, &new, opt_bool(edit, "replace_all")) {
            Ok(updated) => updated,
            Err(err) => return ToolOutcome::err(format!("edit {}: {err} (nothing written)", index + 1)),
        };
    }
    if let Err(err) = std::fs::write(&path, text.as_bytes()) {
        return ToolOutcome::err(format!("cannot write {}: {err}", path.display()));
    }
    state.edits += 1;
    ToolOutcome::ok(format!("Applied {} edits to {}.", edits.len(), path.display()))
}

/// Terminate a child and its whole process tree on Windows (a `cmd /C` child
/// may spawn grandchildren that keep inherited stdout/stderr pipes open).
fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn tool_bash(input: &Value, cwd: &Path) -> ToolOutcome {
    let command = match req_str(input, "command") {
        Ok(v) => v,
        Err(err) => return ToolOutcome::err(err),
    };
    let timeout_ms = opt_u64(input, "timeout")
        .unwrap_or(BASH_DEFAULT_TIMEOUT_MS)
        .clamp(1_000, BASH_MAX_TIMEOUT_MS);
    let shell = if cfg!(windows) { "cmd" } else { "/bin/bash" };
    let mut cmd = Command::new(shell);
    if cfg!(windows) {
        cmd.args(["/C", &command]);
    } else {
        cmd.args(["-c", &command]);
    }
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return ToolOutcome::err(format!("cannot start shell: {err}")),
    };
    let started = Instant::now();
    let mut child = child;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= Duration::from_millis(timeout_ms) {
                    kill_child_tree(&mut child);
                    return ToolOutcome::err(format!("command timed out after {timeout_ms} ms: {command}"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return ToolOutcome::err(format!("cannot wait for command: {err}")),
        }
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(err) => return ToolOutcome::err(format!("cannot read command output: {err}")),
    };
    let code = output.status.code().unwrap_or(-1);
    let mut text = String::new();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.is_empty() {
        text.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&stderr);
    }
    let (mut body, cut) = truncate_chars(&text, OUTPUT_CHAR_LIMIT);
    if cut {
        body.push_str(&format!("\n(output truncated at {OUTPUT_CHAR_LIMIT} characters)"));
    }
    if body.trim().is_empty() {
        body = "(no output)".to_string();
    }
    let full = format!("Exit code: {code}\n{body}");
    if code == 0 {
        ToolOutcome::ok(full)
    } else {
        ToolOutcome::err(full)
    }
}

fn skip_dir(name: &str) -> bool {
    matches!(name, ".git" | "node_modules" | "target" | ".hg" | ".svn")
}

/// Split a pattern into the directory to walk and the pattern relative to it.
fn split_glob_pattern(pattern: &str, base: &Path, home: &Path) -> (PathBuf, String) {
    let expanded: String = if let Some(rest) = pattern.strip_prefix("~/") {
        home.join(rest).to_string_lossy().to_string()
    } else if pattern.starts_with('~') {
        home.to_string_lossy().to_string()
    } else if pattern.starts_with('/') {
        pattern.to_string()
    } else {
        return (base.to_path_buf(), pattern.to_string());
    };
    // Find the first glob character and walk back to the previous separator.
    match expanded.find(['*', '?', '[', '{']) {
        None => {
            let path = Path::new(&expanded);
            let parent = path.parent().unwrap_or(Path::new("/")).to_path_buf();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "*".to_string());
            (parent, name)
        }
        Some(index) => {
            let prefix = &expanded[..index];
            let cut = prefix.rfind('/').map(|i| i + 1).unwrap_or(0);
            let dir = if cut == 0 {
                "/".to_string()
            } else {
                prefix[..cut - 1].to_string()
            };
            let rest = expanded[cut..].to_string();
            (PathBuf::from(dir), rest)
        }
    }
}

fn tool_glob(input: &Value, cwd: &Path, home: &Path) -> ToolOutcome {
    let pattern = match req_str(input, "pattern") {
        Ok(v) => v,
        Err(err) => return ToolOutcome::err(err),
    };
    let base = match opt_str(input, "path") {
        Some(p) => resolve_path(&p, cwd, home),
        None => cwd.to_path_buf(),
    };
    let (search_dir, rel_pattern) = split_glob_pattern(&pattern, &base, home);
    if !search_dir.is_dir() {
        return ToolOutcome::err(format!("{} is not a directory", search_dir.display()));
    }
    let glob = match globset::GlobBuilder::new(&rel_pattern).literal_separator(true).build() {
        Ok(glob) => glob.compile_matcher(),
        Err(err) => return ToolOutcome::err(format!("invalid glob pattern '{pattern}': {err}")),
    };
    let mut found: Vec<String> = Vec::new();
    let walker = walkdir::WalkDir::new(&search_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !(entry.file_type().is_dir() && skip_dir(&name))
        });
    for entry in walker.flatten() {
        if !entry.file_type().is_file() && !entry.file_type().is_symlink() {
            continue;
        }
        let rel = match entry.path().strip_prefix(&search_dir) {
            Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        if glob.is_match(&rel) {
            found.push(entry.path().to_string_lossy().to_string());
            if found.len() > MATCH_LIMIT * 2 {
                break;
            }
        }
    }
    found.sort();
    if found.is_empty() {
        return ToolOutcome::ok(format!("No files matched '{pattern}' under {}.", search_dir.display()));
    }
    let mut note = String::new();
    if found.len() > MATCH_LIMIT {
        found.truncate(MATCH_LIMIT);
        note = format!("\n(truncated at {MATCH_LIMIT} results)");
    }
    ToolOutcome::ok(format!("{}{note}", found.join("\n")))
}

fn tool_grep(input: &Value, cwd: &Path, home: &Path) -> ToolOutcome {
    let pattern = match req_str(input, "pattern") {
        Ok(v) => v,
        Err(err) => return ToolOutcome::err(err),
    };
    let raw_pattern = if opt_bool(input, "ignore_case") {
        format!("(?i){pattern}")
    } else {
        pattern.clone()
    };
    let re = match Regex::new(&raw_pattern) {
        Ok(re) => re,
        Err(err) => return ToolOutcome::err(format!("invalid regular expression '{pattern}': {err}")),
    };
    let target = match opt_str(input, "path") {
        Some(p) => resolve_path(&p, cwd, home),
        None => cwd.to_path_buf(),
    };
    let glob_filter = match opt_str(input, "glob") {
        Some(glob) => match globset::Glob::new(&glob) {
            Ok(glob) => Some(glob.compile_matcher()),
            Err(err) => return ToolOutcome::err(format!("invalid glob '{glob}': {err}")),
        },
        None => None,
    };
    if !target.exists() {
        return ToolOutcome::err(format!("{} does not exist", target.display()));
    }
    let mut files: Vec<PathBuf> = Vec::new();
    if target.is_file() {
        files.push(target.clone());
    } else {
        let walker = walkdir::WalkDir::new(&target)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                !(entry.file_type().is_dir() && skip_dir(&name))
            });
        for entry in walker.flatten() {
            if entry.file_type().is_file() {
                files.push(entry.path().to_path_buf());
            }
        }
        files.sort();
    }
    let mut matches: Vec<String> = Vec::new();
    for file in files {
        if let Some(filter) = &glob_filter {
            let rel = file
                .strip_prefix(&target)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if !filter.is_match(rel.as_str()) && !filter.is_match(name.as_str()) {
                continue;
            }
        }
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if meta.len() > 5 * 1024 * 1024 {
            continue;
        }
        let Ok(mut handle) = std::fs::File::open(&file) else {
            continue;
        };
        let mut head = [0u8; 4096];
        let read = handle.read(&mut head).unwrap_or(0);
        if head[..read].contains(&0) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let display = if target.is_file() {
                    file.to_string_lossy().to_string()
                } else {
                    file.strip_prefix(&target)
                        .unwrap_or(&file)
                        .to_string_lossy()
                        .replace('\\', "/")
                };
                matches.push(format!("{display}:{}:{}", index + 1, line.trim_end()));
                if matches.len() >= MATCH_LIMIT {
                    break;
                }
            }
        }
        if matches.len() >= MATCH_LIMIT {
            break;
        }
    }
    if matches.is_empty() {
        return ToolOutcome::ok(format!("No matches found for '{pattern}'."));
    }
    let mut note = String::new();
    if matches.len() >= MATCH_LIMIT {
        note = format!("\n(stopped at {MATCH_LIMIT} matches; narrow the pattern or path)");
    }
    ToolOutcome::ok(format!("{}{note}", matches.join("\n")))
}

fn tool_ls(input: &Value, cwd: &Path, home: &Path) -> ToolOutcome {
    let target = match opt_str(input, "path") {
        Some(p) => resolve_path(&p, cwd, home),
        None => cwd.to_path_buf(),
    };
    let entries = match std::fs::read_dir(&target) {
        Ok(entries) => entries,
        Err(err) => return ToolOutcome::err(format!("cannot list {}: {err}", target.display())),
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            names.push(format!("{name}/"));
        } else {
            names.push(name);
        }
    }
    names.sort();
    if names.is_empty() {
        return ToolOutcome::ok(format!("{} is empty.", target.display()));
    }
    ToolOutcome::ok(format!("{}\n", names.join("\n")))
}

/// Render the todo list as a checklist.
pub fn render_todos(todos: &[TodoItem]) -> String {
    todos
        .iter()
        .map(|todo| {
            let mark = match todo.status.as_str() {
                "completed" => "x",
                "in_progress" => "~",
                _ => " ",
            };
            format!("[{mark}] {} ({})", todo.content, todo.status)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_todo_write(input: &Value, state: &mut ToolState) -> ToolOutcome {
    let Some(items) = input.get("todos").and_then(|v| v.as_array()) else {
        return ToolOutcome::err("missing required array argument 'todos'".to_string());
    };
    let mut todos: Vec<TodoItem> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let content = match req_str(item, "content") {
            Ok(v) => v,
            Err(err) => return ToolOutcome::err(format!("todo {}: {err}", index + 1)),
        };
        let status = match req_str(item, "status") {
            Ok(v) => v,
            Err(err) => return ToolOutcome::err(format!("todo {}: {err}", index + 1)),
        };
        if !matches!(status.as_str(), "pending" | "in_progress" | "completed") {
            return ToolOutcome::err(format!(
                "todo {}: status '{status}' must be pending, in_progress or completed",
                index + 1
            ));
        }
        todos.push(TodoItem {
            content,
            status,
            active_form: opt_str(item, "activeForm").or_else(|| opt_str(item, "active_form")),
        });
    }
    let completed = todos.iter().filter(|t| t.status == "completed").count();
    let active = todos.iter().filter(|t| t.status == "in_progress").count();
    let pending = todos.len() - completed - active;
    let body = render_todos(&todos);
    state.todos = todos;
    ToolOutcome::ok(format!(
        "Todos updated: {completed} completed, {active} in progress, {pending} pending.\n{body}"
    ))
}

fn tool_todo_read(state: &ToolState) -> ToolOutcome {
    if state.todos.is_empty() {
        return ToolOutcome::ok("No todos.".to_string());
    }
    ToolOutcome::ok(render_todos(&state.todos))
}

fn html_to_text(html: &str) -> String {
    let scripts = Regex::new(r"(?is)<(script|style)[^>]*>.*?</(script|style)>").expect("static regex");
    let tags = Regex::new(r"(?s)<[^>]+>").expect("static regex");
    let spaces = Regex::new(r"[ \t]+").expect("static regex");
    let blank = Regex::new(r"\n\s*\n+").expect("static regex");
    let cleaned = scripts.replace_all(html, " ");
    let cleaned = tags.replace_all(&cleaned, " ");
    let mut text = cleaned
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    text = spaces.replace_all(&text, " ").to_string();
    text = blank.replace_all(&text, "\n\n").to_string();
    text.lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_web_fetch(input: &Value) -> ToolOutcome {
    let url = match req_str(input, "url") {
        Ok(v) => v,
        Err(err) => return ToolOutcome::err(err),
    };
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return ToolOutcome::err("WebFetch only accepts http:// and https:// URLs".to_string());
    }
    let client = match reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(45))
        .user_agent(format!("claude-code-rs/{}", env!("CARGO_PKG_VERSION")))
        .build()
    {
        Ok(client) => client,
        Err(err) => return ToolOutcome::err(format!("cannot build HTTP client: {err}")),
    };
    let response = match client.get(&url).send() {
        Ok(response) => response,
        Err(err) => return ToolOutcome::err(format!("fetch failed: {err}")),
    };
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = match response.text() {
        Ok(body) => body,
        Err(err) => return ToolOutcome::err(format!("cannot read body: {err}")),
    };
    if !status.is_success() {
        return ToolOutcome::err(format!("fetch {} returned HTTP {}", url, status.as_u16()));
    }
    let text = if content_type.to_ascii_lowercase().contains("html") {
        html_to_text(&body)
    } else {
        body
    };
    let (trimmed, cut) = truncate_chars(&text, OUTPUT_CHAR_LIMIT);
    let mut out = format!("Fetched {url} (HTTP {})\n\n{trimmed}", status.as_u16());
    if cut {
        out.push_str(&format!("\n(truncated at {OUTPUT_CHAR_LIMIT} characters)"));
    }
    if let Some(prompt) = opt_str(input, "prompt") {
        out.push_str(&format!("\n(note: the request asked to look for: {prompt})"));
    }
    ToolOutcome::ok(out)
}

fn web_client(connect_secs: u64, total_secs: u64) -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(connect_secs))
        .timeout(Duration::from_secs(total_secs))
        .user_agent(format!("claude-code-rs/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| format!("cannot build HTTP client: {err}"))
}

fn trim_snippet(text: &str, max: usize) -> String {
    let cleaned: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max {
        cleaned
    } else {
        let cut: String = cleaned.chars().take(max).collect();
        format!("{cut}...")
    }
}

/// Search through the Tavily API (`TAVILY_API_KEY`).
pub fn tavily_search(url: &str, key: &str, query: &str, max_results: usize) -> ToolOutcome {
    let client = match web_client(15, 45) {
        Ok(client) => client,
        Err(err) => return ToolOutcome::err(err),
    };
    let body = json!({
        "api_key": key,
        "query": query,
        "max_results": max_results,
        "search_depth": "basic",
        "include_answer": true,
    });
    let response = match client
        .post(url)
        .header("content-type", "application/json")
        .json(&body)
        .send()
    {
        Ok(response) => response,
        Err(err) => return ToolOutcome::err(format!("search request failed: {err}")),
    };
    let status = response.status();
    let text = match response.text() {
        Ok(text) => text,
        Err(err) => return ToolOutcome::err(format!("cannot read search response: {err}")),
    };
    if !status.is_success() {
        return ToolOutcome::err(format!(
            "search failed with HTTP {}: {}",
            status.as_u16(),
            trim_snippet(&text, 200)
        ));
    }
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => return ToolOutcome::err(format!("cannot decode search response: {err}")),
    };
    let mut out = format!("Search results for \"{query}\" (Tavily):\n");
    if let Some(answer) = value
        .get("answer")
        .and_then(|v| v.as_str())
        .filter(|a| !a.trim().is_empty())
    {
        out.push_str(&format!("\nAnswer: {}\n", trim_snippet(answer, 600)));
    }
    let results = value
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if results.is_empty() {
        out.push_str("\nNo results.\n");
        return ToolOutcome::ok(out);
    }
    out.push('\n');
    for (index, item) in results.iter().enumerate() {
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("(untitled)");
        let link = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let snippet = item.get("content").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!(
            "{}. {title}\n   {link}\n   {}\n",
            index + 1,
            trim_snippet(snippet, 400)
        ));
    }
    ToolOutcome::ok(out)
}

/// Search through the Brave Search API (`BRAVE_SEARCH_API_KEY`).
pub fn brave_search(url: &str, key: &str, query: &str, max_results: usize) -> ToolOutcome {
    let client = match web_client(15, 45) {
        Ok(client) => client,
        Err(err) => return ToolOutcome::err(err),
    };
    let response = match client
        .get(url)
        .query(&[("q", query), ("count", &max_results.to_string())])
        .header("accept", "application/json")
        .header("x-subscription-token", key)
        .send()
    {
        Ok(response) => response,
        Err(err) => return ToolOutcome::err(format!("search request failed: {err}")),
    };
    let status = response.status();
    let text = match response.text() {
        Ok(text) => text,
        Err(err) => return ToolOutcome::err(format!("cannot read search response: {err}")),
    };
    if !status.is_success() {
        return ToolOutcome::err(format!(
            "search failed with HTTP {}: {}",
            status.as_u16(),
            trim_snippet(&text, 200)
        ));
    }
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => return ToolOutcome::err(format!("cannot decode search response: {err}")),
    };
    let results = value
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = format!("Search results for \"{query}\" (Brave):\n\n");
    if results.is_empty() {
        out.push_str("No results.\n");
        return ToolOutcome::ok(out);
    }
    for (index, item) in results.iter().enumerate() {
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("(untitled)");
        let link = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let snippet = item.get("description").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!(
            "{}. {title}\n   {link}\n   {}\n",
            index + 1,
            trim_snippet(snippet, 400)
        ));
    }
    ToolOutcome::ok(out)
}

fn tool_web_search(input: &Value) -> ToolOutcome {
    let query = match req_str(input, "query") {
        Ok(value) => value,
        Err(err) => return ToolOutcome::err(err),
    };
    let query = query.trim().to_string();
    if query.is_empty() {
        return ToolOutcome::err("query must not be empty".to_string());
    }
    let max_results = opt_u64(input, "max_results").unwrap_or(5).clamp(1, 10) as usize;
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let base_override = env("CLAUDE_CODE_RS_WEBSEARCH_URL");
    if let Some(key) = env("TAVILY_API_KEY") {
        let url = base_override.unwrap_or_else(|| "https://api.tavily.com/search".to_string());
        return tavily_search(&url, key.trim(), &query, max_results);
    }
    if let Some(key) = env("BRAVE_SEARCH_API_KEY") {
        let url = base_override.unwrap_or_else(|| "https://api.search.brave.com/res/v1/web/search".to_string());
        return brave_search(&url, key.trim(), &query, max_results);
    }
    ToolOutcome::err(
        "WebSearch is not configured: set TAVILY_API_KEY or BRAVE_SEARCH_API_KEY in the environment and ask again. No request was sent.",
    )
}

fn tool_task_list(state: &ToolState) -> ToolOutcome {
    let tasks = state.background.list();
    if tasks.is_empty() {
        return ToolOutcome::ok("No background tasks.".to_string());
    }
    let lines: Vec<String> = tasks
        .iter()
        .map(|task| {
            format!(
                "{}  {}  {:.1}s  {}",
                task.id,
                task.status.as_str(),
                task.elapsed_ms as f64 / 1000.0,
                task.label
            )
        })
        .collect();
    ToolOutcome::ok(lines.join("\n"))
}

fn tool_task_output(input: &Value, state: &ToolState) -> ToolOutcome {
    let id = match req_str(input, "task_id") {
        Ok(value) => value.trim().to_string(),
        Err(err) => return ToolOutcome::err(err),
    };
    let block = opt_bool(input, "block");
    let timeout_ms = opt_u64(input, "timeout_ms").unwrap_or(30_000).clamp(0, 300_000);
    let snapshot = if block {
        state.background.wait(&id, timeout_ms)
    } else {
        state.background.get(&id)
    };
    let Some(snapshot) = snapshot else {
        return ToolOutcome::err(format!("no background task '{id}'; use TaskList to see the tasks"));
    };
    let body = if !snapshot.output.trim().is_empty() {
        snapshot.output.clone()
    } else if !snapshot.progress.trim().is_empty() {
        format!("(still running; progress so far)\n{}", snapshot.progress.trim())
    } else if snapshot.status == TaskStatus::Running {
        "(still running; no output yet)".to_string()
    } else {
        "(no output)".to_string()
    };
    ToolOutcome::ok(format!(
        "Task {} ({}) {} in {:.1}s\n\n{body}",
        snapshot.id,
        snapshot.label,
        snapshot.status.as_str(),
        snapshot.elapsed_ms as f64 / 1000.0
    ))
}

fn tool_skill(input: &Value, skills: &[Skill]) -> ToolOutcome {
    let name = match req_str(input, "name") {
        Ok(v) => v,
        Err(err) => return ToolOutcome::err(err),
    };
    match find_skill(skills, &name) {
        Some(skill) => ToolOutcome::ok(format!(
            "Skill '{}' (from {}) instructions:\n\n{}",
            skill.name,
            skill.path.display(),
            skill.body.trim()
        )),
        None => {
            let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
            if names.is_empty() {
                ToolOutcome::err(format!("no skill named '{name}' (no skills are loaded)"))
            } else {
                ToolOutcome::err(format!("no skill named '{name}'; available: {}", names.join(", ")))
            }
        }
    }
}

/// Run one tool by name.
///
/// `Task` is dispatched by the agent loop, so calling it here is an error.
pub fn dispatch(
    name: &str,
    input: &Value,
    state: &mut ToolState,
    cwd: &Path,
    home: &Path,
    skills: &[Skill],
) -> ToolOutcome {
    if mcp::is_mcp_tool_name(name) {
        return match &state.mcp {
            Some(hub) => hub.call_tool(name, input),
            None => ToolOutcome::err(format!("MCP tool '{name}' was called but no MCP server is connected")),
        };
    }
    match name {
        "Read" => tool_read(input, state, cwd, home),
        "Write" => tool_write(input, state, cwd, home),
        "Edit" => tool_edit(input, state, cwd, home),
        "MultiEdit" => tool_multi_edit(input, state, cwd, home),
        "Bash" => tool_bash(input, cwd),
        "Glob" => tool_glob(input, cwd, home),
        "Grep" => tool_grep(input, cwd, home),
        "LS" => tool_ls(input, cwd, home),
        "TodoWrite" => tool_todo_write(input, state),
        "TodoRead" => tool_todo_read(state),
        "WebFetch" => tool_web_fetch(input),
        "WebSearch" => tool_web_search(input),
        "Skill" => tool_skill(input, skills),
        "TaskList" => tool_task_list(state),
        "TaskOutput" => tool_task_output(input, state),
        "Task" => ToolOutcome::err("Task is executed by the agent loop, not the tool dispatcher".to_string()),
        other => ToolOutcome::err(format!("unknown tool '{other}'")),
    }
}

/// Short label for progress output: the most telling argument of a call.
pub fn short_input(name: &str, input: &Value) -> String {
    let raw = match name {
        "Bash" => input
            .get("command")
            .and_then(|v| v.as_str())
            .or_else(|| input.get("description").and_then(|v| v.as_str())),
        "Read" | "Write" | "Edit" | "MultiEdit" => input.get("file_path").and_then(|v| v.as_str()),
        "Glob" => input.get("pattern").and_then(|v| v.as_str()),
        "Grep" => input.get("pattern").and_then(|v| v.as_str()),
        "LS" => input.get("path").and_then(|v| v.as_str()),
        "Task" => input.get("description").and_then(|v| v.as_str()),
        "WebFetch" => input.get("url").and_then(|v| v.as_str()),
        "WebSearch" => input.get("query").and_then(|v| v.as_str()),
        "TaskOutput" => input.get("task_id").and_then(|v| v.as_str()),
        "Skill" => input.get("name").and_then(|v| v.as_str()),
        _ => None,
    };
    match raw {
        Some(text) => {
            let flat: String = text.replace('\n', " ");
            let (cut, truncated) = truncate_chars(&flat, 60);
            if truncated {
                format!("{cut}...")
            } else {
                cut
            }
        }
        None => String::new(),
    }
}

/// The permission "target" string for a tool call, used by rules.
pub fn permission_target(name: &str, input: &Value, cwd: &Path, home: &Path) -> String {
    match name {
        "Bash" => input.get("command").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        "Read" | "Write" | "Edit" | "MultiEdit" => {
            let raw = input.get("file_path").and_then(|v| v.as_str()).unwrap_or("");
            if raw.is_empty() {
                String::new()
            } else {
                resolve_path(raw, cwd, home).to_string_lossy().to_string()
            }
        }
        "Glob" => input.get("pattern").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        "Grep" => input.get("pattern").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        "LS" => opt_str(input, "path")
            .map(|p| resolve_path(&p, cwd, home).to_string_lossy().to_string())
            .unwrap_or_default(),
        "WebFetch" => input
            .get("url")
            .and_then(|v| v.as_str())
            .map(host_of)
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.split('@')
        .next_back()
        .unwrap_or(host)
        .split(':')
        .next()
        .unwrap_or(host)
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ccrs-tools-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn specs_are_valid_and_filterable() {
        let specs = tool_specs();
        assert_eq!(specs.len(), TOOL_NAMES.len());
        for spec in &specs {
            assert!(spec["name"].is_string());
            assert_eq!(spec["input_schema"]["type"], "object");
            assert!(spec["description"].as_str().unwrap().len() > 20);
        }
        let only_read = tool_specs_filtered(Some(&["Read".to_string(), "Grep".to_string()]));
        let names: Vec<&str> = only_read.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["Read", "Grep"]);
        assert_eq!(tool_specs_filtered(None).len(), TOOL_NAMES.len());
    }

    #[test]
    fn read_numbers_lines_and_limits() {
        let dir = tmp("read");
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();
        let mut state = ToolState::default();
        let out = dispatch("Read", &json!({"file_path": "a.txt"}), &mut state, &dir, &dir, &[]);
        assert!(!out.is_error);
        assert!(out.content.contains("     1\u{2192}alpha"));
        assert!(out.content.contains("     4\u{2192}delta"));
        assert!(state.read_files.len() == 1);

        let paged = dispatch(
            "Read",
            &json!({"file_path": "a.txt", "offset": 2, "limit": 2}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(paged.content.contains("     2\u{2192}beta"));
        assert!(paged.content.contains("     3\u{2192}gamma"));
        assert!(!paged.content.contains("delta"));
        assert!(paged.content.contains("truncated"));

        let past = dispatch(
            "Read",
            &json!({"file_path": "a.txt", "offset": 9}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(past.is_error);

        let missing = dispatch("Read", &json!({"file_path": "nope.txt"}), &mut state, &dir, &dir, &[]);
        assert!(missing.is_error);
        assert!(missing.content.contains("cannot read"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_requires_read_before_overwrite() {
        let dir = tmp("write");
        let mut state = ToolState::default();
        let created = dispatch(
            "Write",
            &json!({"file_path": "sub/new.txt", "content": "hello\n"}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(!created.is_error, "{}", created.content);
        assert_eq!(std::fs::read_to_string(dir.join("sub/new.txt")).unwrap(), "hello\n");

        let refused = dispatch(
            "Write",
            &json!({"file_path": "sub/new.txt", "content": "other"}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(!refused.is_error, "created files count as read");
        // A fresh session has not read the file yet.
        let mut fresh = ToolState::default();
        let blocked = dispatch(
            "Write",
            &json!({"file_path": "sub/new.txt", "content": "other"}),
            &mut fresh,
            &dir,
            &dir,
            &[],
        );
        assert!(blocked.is_error);
        assert!(blocked.content.contains("has not been read"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_semantics() {
        assert_eq!(edit_file("a b c", "a", "z", false).unwrap(), "z b c");
        assert_eq!(edit_file("a b a", "a", "c", true).unwrap(), "c b c");
        let ambiguous = edit_file("x x", "x", "y", false).unwrap_err();
        assert!(ambiguous.contains("matches 2 places"));
        assert!(edit_file("abc", "zzz", "y", false).unwrap_err().contains("not found"));
        assert!(edit_file("abc", "a", "a", false).unwrap_err().contains("identical"));
        assert!(edit_file("abc", "", "y", false)
            .unwrap_err()
            .contains("must not be empty"));
    }

    #[test]
    fn edit_and_multiedit_tools() {
        let dir = tmp("edit");
        std::fs::write(dir.join("f.rs"), "let a = 1;\nlet b = 2;\n").unwrap();
        let mut state = ToolState::default();
        let not_read = dispatch(
            "Edit",
            &json!({"file_path": "f.rs", "old_string": "1", "new_string": "10"}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(not_read.is_error);
        assert!(not_read.content.contains("has not been read"));

        dispatch("Read", &json!({"file_path": "f.rs"}), &mut state, &dir, &dir, &[]);
        let edited = dispatch(
            "Edit",
            &json!({"file_path": "f.rs", "old_string": "let a = 1;", "new_string": "let a = 10;"}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(!edited.is_error, "{}", edited.content);
        let body = std::fs::read_to_string(dir.join("f.rs")).unwrap();
        assert!(body.contains("let a = 10;"));

        let multi = dispatch(
            "MultiEdit",
            &json!({"file_path": "f.rs", "edits": [
                {"old_string": "let a = 10;", "new_string": "let a = 100;"},
                {"old_string": "let b = 2;", "new_string": "let b = 20;"}
            ]}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(!multi.is_error, "{}", multi.content);
        let body = std::fs::read_to_string(dir.join("f.rs")).unwrap();
        assert_eq!(body, "let a = 100;\nlet b = 20;\n");
        assert_eq!(state.edits, 2);

        // A failing second edit leaves the file untouched.
        let bad = dispatch(
            "MultiEdit",
            &json!({"file_path": "f.rs", "edits": [
                {"old_string": "let a = 100;", "new_string": "let a = 1;"},
                {"old_string": "missing", "new_string": "x"}
            ]}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(bad.is_error);
        assert!(std::fs::read_to_string(dir.join("f.rs"))
            .unwrap()
            .contains("let a = 100;"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bash_reports_exit_code_and_output() {
        let dir = tmp("bash");
        let mut state = ToolState::default();
        // The Bash tool runs `cmd /C` on Windows and `/bin/bash -c` elsewhere.
        let (ok_cmd, fail_cmd, silent_cmd) = if cfg!(windows) {
            ("echo hello && cd", "echo bad 1>&2 & exit /b 3", "rem")
        } else {
            ("echo hello && pwd", "echo bad >&2; exit 3", "true")
        };
        let ok = dispatch(
            "Bash",
            &json!({"command": ok_cmd}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.starts_with("Exit code: 0"));
        assert!(ok.content.contains("hello"));
        assert!(ok
            .content
            .contains(&dir.file_name().unwrap().to_string_lossy().to_string()));

        let fail = dispatch(
            "Bash",
            &json!({"command": fail_cmd}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(fail.is_error);
        assert!(fail.content.contains("Exit code: 3"));
        assert!(fail.content.contains("bad"));

        let silent = dispatch("Bash", &json!({"command": silent_cmd}), &mut state, &dir, &dir, &[]);
        assert!(silent.content.contains("(no output)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn glob_grep_ls() {
        let dir = tmp("search");
        std::fs::create_dir_all(dir.join("src/inner")).unwrap();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn alpha() {}\nlet n = 1;\n").unwrap();
        std::fs::write(dir.join("src/inner/b.rs"), "fn beta() {}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "alpha notes\n").unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let mut state = ToolState::default();

        let globbed = dispatch("Glob", &json!({"pattern": "**/*.rs"}), &mut state, &dir, &dir, &[]);
        assert!(!globbed.is_error, "{}", globbed.content);
        assert_eq!(globbed.content.lines().count(), 2);
        assert!(globbed.content.contains("a.rs"));
        assert!(globbed.content.contains("b.rs"));

        let scoped = dispatch(
            "Glob",
            &json!({"pattern": "*.rs", "path": "src"}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(scoped.content.contains("a.rs"));
        assert!(!scoped.content.contains("b.rs"));

        let none = dispatch("Glob", &json!({"pattern": "*.py"}), &mut state, &dir, &dir, &[]);
        assert!(none.content.contains("No files matched"));

        let grepped = dispatch("Grep", &json!({"pattern": "alpha"}), &mut state, &dir, &dir, &[]);
        assert!(!grepped.is_error, "{}", grepped.content);
        assert!(grepped.content.contains("src/a.rs:1:fn alpha() {}"));
        assert!(grepped.content.contains("notes.txt:1:alpha notes"));
        assert!(!grepped.content.contains(".git"));

        let by_glob = dispatch(
            "Grep",
            &json!({"pattern": "alpha", "glob": "*.rs"}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(by_glob.content.contains("src/a.rs"));
        assert!(!by_glob.content.contains("notes.txt"));

        let bad_re = dispatch("Grep", &json!({"pattern": "(["}), &mut state, &dir, &dir, &[]);
        assert!(bad_re.is_error);

        let listed = dispatch("LS", &json!({}), &mut state, &dir, &dir, &[]);
        assert!(listed.content.contains("src/"));
        assert!(listed.content.contains("notes.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn todowrite_tracks_state() {
        let dir = tmp("todo");
        let mut state = ToolState::default();
        let out = dispatch(
            "TodoWrite",
            &json!({"todos": [
                {"content": "read code", "status": "completed"},
                {"content": "write fix", "status": "in_progress", "activeForm": "Writing the fix"},
                {"content": "test", "status": "pending"}
            ]}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("[x] read code (completed)"));
        assert!(out.content.contains("[~] write fix (in_progress)"));
        assert!(out.content.contains("[ ] test (pending)"));
        assert_eq!(state.todos.len(), 3);
        assert_eq!(state.todos[1].active_form.as_deref(), Some("Writing the fix"));

        let read = dispatch("TodoRead", &json!({}), &mut state, &dir, &dir, &[]);
        assert!(read.content.contains("write fix"));
        let bad = dispatch(
            "TodoWrite",
            &json!({"todos": [{"content": "x", "status": "done"}]}),
            &mut state,
            &dir,
            &dir,
            &[],
        );
        assert!(bad.is_error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn html_reduction_and_skill_tool() {
        let html = "<html><head><style>p{color:red}</style><script>alert('x')</script></head><body><h1>Title</h1><p>Hello &amp; welcome</p></body></html>";
        let text = html_to_text(html);
        assert!(text.contains("Title"));
        assert!(text.contains("Hello & welcome"));
        assert!(!text.contains("alert"));
        assert!(!text.contains("<p>"));

        let skills = vec![Skill {
            name: "deploy".to_string(),
            description: "deploy app".to_string(),
            body: "step 1\nstep 2".to_string(),
            path: PathBuf::from("/x/SKILL.md"),
        }];
        let dir = tmp("skill");
        let mut state = ToolState::default();
        let found = dispatch("Skill", &json!({"name": "deploy"}), &mut state, &dir, &dir, &skills);
        assert!(found.content.contains("step 1"));
        let missing = dispatch("Skill", &json!({"name": "nope"}), &mut state, &dir, &dir, &skills);
        assert!(missing.is_error);
        assert!(missing.content.contains("available: deploy"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn permission_targets_and_short_input() {
        let cwd = Path::new("/work");
        let home = Path::new("/home/u");
        assert_eq!(
            permission_target("Bash", &json!({"command": "git status"}), cwd, home),
            "git status"
        );
        assert_eq!(
            permission_target("Read", &json!({"file_path": "~/a.txt"}), cwd, home).replace('\\', "/"),
            "/home/u/a.txt"
        );
        assert_eq!(
            permission_target("Read", &json!({"file_path": "a.txt"}), cwd, home).replace('\\', "/"),
            "/work/a.txt"
        );
        assert_eq!(
            permission_target("WebFetch", &json!({"url": "https://docs.example.com:443/x"}), cwd, home),
            "docs.example.com"
        );
        assert_eq!(short_input("Read", &json!({"file_path": "src/main.rs"})), "src/main.rs");
        assert_eq!(short_input("Bash", &json!({"command": "a".repeat(80)})).len(), 63);
    }
}
