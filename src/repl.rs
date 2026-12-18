//! Interactive REPL and the built-in slash commands.
//!
//! Built-ins: `/help`, `/clear`, `/compact`, `/cost`, `/doctor`, `/resume`,
//! `/model`, `/permissions`, `/agents`, `/skills`, `/memory`, `/login`,
//! `/config`, `/export`, `/diff`, `/status`, `/exit`. Custom commands from
//! the commands directories and skills are run by name; a custom command's
//! `model` and `allowed-tools` frontmatter apply to the turn it starts.

use crate::agent::{self, AgentRuntime, Sink, StopReason, TextSink};
use crate::api;
use crate::commands;
use crate::config;
use crate::session::{self, Conversation, SessionStore};
use crate::tools::ToolState;
use std::io::Write;
use std::path::{Path, PathBuf};

/// What a slash command asks the REPL to do next.
enum SlashOutcome {
    /// The command was handled locally.
    Handled,
    /// Run this expanded prompt as a user turn.
    RunPrompt(commands::Expansion),
    /// Leave the REPL.
    Exit,
}

/// Expand a custom command or skill given as `/name args`. Returns `None`
/// when the name is not a custom command or a skill (built-ins are handled by
/// the REPL only). A custom command carries its `model` and `allowed-tools`
/// frontmatter in the returned expansion.
pub fn expand_slash(rt: &AgentRuntime, body: &str) -> Option<commands::Expansion> {
    let body = body.trim().trim_start_matches('/');
    let (name, args) = match body.split_once(' ') {
        Some((name, args)) => (name.trim(), args.trim()),
        None => (body.trim(), ""),
    };
    if let Some(cmd) = rt.commands.iter().find(|c| c.name == name) {
        return Some(cmd.expansion(args));
    }
    if let Some(skill) = crate::skills::find_skill(&rt.skills, name) {
        let prompt = if args.is_empty() {
            format!(
                "Skill '{}' selected. Follow these instructions:\n\n{}",
                skill.name,
                skill.body.trim()
            )
        } else {
            format!(
                "Skill '{}' selected. Follow these instructions:\n\n{}\n\nArguments: {args}",
                skill.name,
                skill.body.trim()
            )
        };
        return Some(commands::Expansion {
            prompt,
            model: None,
            allowed_tools: None,
            source: Some(format!("/{}", skill.name)),
        });
    }
    None
}

fn print_help(rt: &AgentRuntime) {
    println!("Built-in commands:");
    println!("  /help          this list");
    println!("  /clear         forget the conversation and start a new session");
    println!("  /compact       summarise earlier messages to free context");
    println!("  /cost          token counts and the cost estimate");
    println!("  /doctor        environment and configuration checks");
    println!("  /status        session status at a glance");
    println!("  /config        effective settings (model, mode, style, MCP, ...)");
    println!("  /login         credential state and how to sign in");
    println!("  /export [path] write the transcript as Markdown (default: exports/<session>.md)");
    println!("  /diff          uncommitted git changes in the working directory");
    println!("  /resume [id]   list sessions, or resume one by id prefix");
    println!("  /model [name]  show or change the model (aliases: sonnet, opus, haiku, fable)");
    println!("  /permissions   show the mode and allow/deny rules");
    println!("  /agents        list subagents");
    println!("  /skills        list skills");
    println!("  /memory        list the CLAUDE.md files in use");
    println!("  /exit          leave");
    if !rt.commands.is_empty() {
        println!("\nCustom commands:");
        for cmd in &rt.commands {
            if cmd.description.is_empty() {
                println!("  {}", cmd.slash());
            } else {
                println!("  {} - {}", cmd.slash(), cmd.description);
            }
        }
    }
    if !rt.skills.is_empty() {
        println!("\nSkills:");
        for skill in &rt.skills {
            if skill.description.is_empty() {
                println!("  /{}", skill.name);
            } else {
                println!("  /{} - {}", skill.name, skill.description);
            }
        }
    }
    println!("\nAnything else you type is sent to the model.");
}

fn print_sessions(rt: &AgentRuntime, store: &SessionStore) {
    let sessions = store.list();
    if sessions.is_empty() {
        println!("No sessions stored for this directory yet ({}).", store.dir.display());
        return;
    }
    println!("Sessions in {}:", store.dir.display());
    for info in sessions.iter().take(20) {
        let (y, m, d, hh, mm, _) = session::utc_fields(info.modified);
        println!(
            "  {}  {y:04}-{m:02}-{d:02} {hh:02}:{mm:02} UTC  {} bytes",
            info.id, info.bytes
        );
    }
    println!("Resume with /resume <id or prefix>.");
    let _ = rt;
}

fn format_utc_ms(ms: u64) -> String {
    let (y, m, d, hh, mm, _) = session::utc_fields(ms / 1000);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02} UTC")
}

/// Credential state for `/login` (never prints a secret).
pub fn credentials_summary(rt: &AgentRuntime) -> Vec<String> {
    let now_ms = session::unix_millis(std::time::SystemTime::now());
    let path = rt.config_dir.join(".credentials.json");
    let mut lines: Vec<String> = Vec::new();
    match &rt.client {
        Some(client) => {
            let cred = client.credential();
            lines.push(format!("Credentials: {}", cred.describe(now_ms)));
            if let Some(expiry) = cred.expires_at_ms {
                lines.push(format!("Expires: {}", format_utc_ms(expiry)));
            }
            lines.push(format!("Endpoint: {}", client.endpoint()));
        }
        None => lines.push("Credentials: none found".to_string()),
    }
    lines.push(format!(
        "Credential file: {} ({})",
        path.display(),
        if path.is_file() { "present" } else { "missing" }
    ));
    lines.push(format!(
        "Refresh token: {}",
        if crate::oauth::has_refresh_token(&path) {
            "present (an expired access token is refreshed automatically)"
        } else {
            "absent"
        }
    ));
    lines.push(
        "To sign in: run `claude` (the Claude Code CLI) to create or renew ~/.claude/.credentials.json, or set ANTHROPIC_API_KEY / ANTHROPIC_AUTH_TOKEN.".to_string(),
    );
    lines
}

/// Effective settings for `/config`.
pub fn config_summary(rt: &AgentRuntime) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "Model: {} (alias: {})",
        rt.model,
        api::resolve_model(Some(&rt.model))
    ));
    lines.push(format!("Permission mode: {}", rt.mode));
    lines.push(format!(
        "Output style: {} ({}{})",
        rt.output_style.name,
        if rt.output_style.builtin { "built-in" } else { "custom" },
        if rt.output_style.keep_core {
            ""
        } else {
            ", replaces core prompt"
        }
    ));
    if !rt.output_style.description.trim().is_empty() {
        lines.push(format!("  {}", rt.output_style.description));
    }
    lines.push(format!(
        "Thinking: {}",
        match rt.thinking {
            Some(budget) => format!("enabled, budget {budget} tokens"),
            None => "off".to_string(),
        }
    ));
    lines.push(format!("Streaming: {}", if rt.stream { "on (SSE)" } else { "off" }));
    lines.push(format!("Max turns per request: {}", rt.max_turns));
    lines.push(format!("Interactive: {}", rt.interactive));
    lines.push(format!("Working directory: {}", rt.cwd.display()));
    lines.push(format!("Home: {}", rt.home.display()));
    lines.push(format!("Claude config dir: {}", rt.config_dir.display()));
    lines.push(format!(
        "Settings file: {}",
        rt.config_dir.join("settings.json").display()
    ));
    lines.push(format!(
        "Project settings: {}",
        rt.cwd.join(".claude").join("settings.json").display()
    ));
    lines.push(format!(
        "Permission rules: {} allow, {} deny",
        rt.rules.allow.len(),
        rt.rules.deny.len()
    ));
    if !rt.rules.allow.is_empty() {
        lines.push(format!(
            "  allow: {}",
            rt.rules.allow.iter().map(|r| r.label()).collect::<Vec<_>>().join(" ")
        ));
    }
    if !rt.rules.deny.is_empty() {
        lines.push(format!(
            "  deny: {}",
            rt.rules.deny.iter().map(|r| r.label()).collect::<Vec<_>>().join(" ")
        ));
    }
    if !rt.rules.invalid.is_empty() {
        lines.push(format!("  invalid rules: {}", rt.rules.invalid.join(", ")));
    }
    if rt.settings.hooks.is_empty() {
        lines.push("Hooks: none".to_string());
    } else {
        let mut events: Vec<String> = rt.settings.hooks.keys().cloned().collect();
        events.sort();
        lines.push(format!("Hooks: {}", events.join(", ")));
    }
    lines.push(format!(
        "Memory: {} file(s), {} chars",
        rt.memory_files.len(),
        rt.memory_text.chars().count()
    ));
    lines.push(format!(
        "Commands: {}",
        if rt.commands.is_empty() {
            "none".to_string()
        } else {
            rt.commands.iter().map(|c| c.slash()).collect::<Vec<_>>().join(" ")
        }
    ));
    lines.push(format!(
        "Agents: {}",
        if rt.agents.is_empty() {
            "none".to_string()
        } else {
            rt.agents.iter().map(|a| a.name.clone()).collect::<Vec<_>>().join(", ")
        }
    ));
    lines.push(format!(
        "Skills: {}",
        if rt.skills.is_empty() {
            "none".to_string()
        } else {
            rt.skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>().join(", ")
        }
    ));
    match &rt.mcp {
        Some(hub) => {
            let servers = hub.server_summaries();
            if servers.is_empty() {
                lines.push("MCP: no servers connected".to_string());
            } else {
                lines.push(format!(
                    "MCP: {}",
                    servers
                        .iter()
                        .map(|(name, count)| format!("{name} ({count} tool(s))"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            for note in hub.notes() {
                lines.push(format!("  {note}"));
            }
        }
        None => lines.push("MCP: not loaded".to_string()),
    }
    match &rt.client {
        Some(client) => {
            lines.push(format!("Credential: {}", client.credential().source));
            lines.push(format!("Endpoint: {}", client.endpoint()));
        }
        None => lines.push("Credential: none".to_string()),
    }
    lines
}

/// One-glance status for `/status`.
pub fn status_summary(rt: &AgentRuntime, conv: &Conversation, state: &ToolState) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("Session: {}", conv.session_id));
    lines.push(format!("Model: {} (style: {})", rt.model, rt.output_style.name));
    lines.push(format!("Directory: {}", rt.cwd.display()));
    lines.push(format!("Permission mode: {}", rt.mode));
    lines.push(format!("Messages: {}", conv.messages.len()));
    lines.push(format!("Requests: {}", conv.requests));
    lines.push(format!("Cost: {}", agent::cost_line(conv, &rt.model)));
    lines.push(format!(
        "Transcript: {}",
        match &conv.transcript_path {
            Some(path) => path.display().to_string(),
            None => "not written yet".to_string(),
        }
    ));
    lines.push(format!(
        "Background tasks: {}",
        if state.background.is_empty() {
            "none".to_string()
        } else {
            state
                .background
                .list()
                .iter()
                .map(|t| format!("{} ({})", t.id, t.status.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    match &rt.mcp {
        Some(hub) if !hub.is_empty() => lines.push(format!(
            "MCP servers: {}",
            hub.server_summaries()
                .iter()
                .map(|(name, count)| format!("{name} ({count} tools)"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        _ => lines.push("MCP servers: none".to_string()),
    }
    lines.push(format!(
        "Thinking: {}",
        match rt.thinking {
            Some(budget) => format!("budget {budget}"),
            None => "off".to_string(),
        }
    ));
    lines
}

/// Where `/export [path]` writes. With no argument or a directory, the file
/// is `<root>/exports/<session-id>.md` (or that name inside the directory).
pub fn export_path(rt: &AgentRuntime, conv: &Conversation, arg: &str) -> PathBuf {
    let file_name = format!("{}.md", conv.session_id);
    let default_path = config::session_root(&rt.home).join("exports").join(&file_name);
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return default_path;
    }
    let expanded = crate::tools::resolve_path(trimmed, &rt.cwd, &rt.home);
    if expanded.is_dir() {
        expanded.join(file_name)
    } else {
        expanded
    }
}

/// Write the transcript as Markdown; returns the message shown to the user.
pub fn export_transcript(rt: &AgentRuntime, conv: &Conversation, arg: &str) -> Result<String, String> {
    let path = export_path(rt, conv, arg);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("cannot create {}: {err}", parent.display()))?;
    }
    let markdown = agent::export_markdown(conv);
    std::fs::write(&path, markdown.as_bytes()).map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    Ok(format!(
        "Exported {} message(s) to {} ({} bytes)",
        conv.messages.len(),
        path.display(),
        markdown.len()
    ))
}

/// Uncommitted changes in a git working directory, as text for `/diff`.
pub fn git_diff_text(cwd: &Path) -> String {
    let run = |args: &[&str]| -> Result<std::process::Output, String> {
        std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|err| format!("cannot run git: {err}"))
    };
    match run(&["rev-parse", "--is-inside-work-tree"]) {
        Ok(output) if output.status.success() => {
            if String::from_utf8_lossy(&output.stdout).trim() != "true" {
                return "Not a git working tree.".to_string();
            }
        }
        Ok(_) => return "Not a git repository.".to_string(),
        Err(err) => return err,
    }
    let capture = |args: &[&str]| -> Option<String> {
        run(args)
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).to_string())
    };
    let status = capture(&["--no-pager", "status", "--short"]).unwrap_or_default();
    let stat = capture(&["--no-pager", "diff", "HEAD", "--stat"]).unwrap_or_default();
    let diff = capture(&["--no-pager", "diff", "HEAD"]).unwrap_or_default();
    let mut out = String::new();
    out.push_str("git status:\n");
    if status.trim().is_empty() {
        out.push_str("(clean)\n");
    } else {
        out.push_str(&status);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    if !stat.trim().is_empty() {
        out.push_str("\ngit diff --stat (against HEAD):\n");
        out.push_str(&stat);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    if diff.trim().is_empty() {
        out.push_str("\nNo tracked changes against HEAD.\n");
    } else {
        out.push_str("\ngit diff (against HEAD):\n");
        let limit = 30_000usize;
        if diff.chars().count() > limit {
            let cut: String = diff.chars().take(limit).collect();
            out.push_str(&cut);
            out.push_str(&format!("\n(diff truncated at {limit} characters)"));
        } else {
            out.push_str(&diff);
        }
    }
    out
}

fn handle_model(rt: &mut AgentRuntime, conv: &mut Conversation, args: &str) {
    if args.trim().is_empty() {
        println!("Current model: {}", rt.model);
        println!("Aliases:");
        for (alias, id) in api::MODEL_ALIASES {
            println!("  {alias:<7} -> {id}");
        }
        println!("Use /model <alias|id> to switch.");
        return;
    }
    let resolved = api::resolve_model(Some(args.trim()));
    rt.model = resolved.clone();
    conv.set_model(&resolved);
    println!("Model set to {resolved}.");
}

fn handle_resume(rt: &AgentRuntime, conv: &mut Conversation, state: &mut ToolState, store: &SessionStore, args: &str) {
    if args.trim().is_empty() {
        print_sessions(rt, store);
        return;
    }
    match store.find(args.trim()) {
        Ok(info) => match session::load_session(&info.path) {
            Ok(loaded) => match Conversation::from_loaded(store.clone(), loaded, &rt.model) {
                Ok(next) => {
                    println!(
                        "Resumed session {} ({} message(s)).",
                        next.session_id,
                        next.messages.len()
                    );
                    *conv = next;
                    state.read_files.clear();
                    state.todos.clear();
                }
                Err(err) => eprintln!("resume failed: {err}"),
            },
            Err(err) => eprintln!("resume failed: {err}"),
        },
        Err(err) => eprintln!("resume failed: {err}"),
    }
}

fn handle_slash(
    rt: &mut AgentRuntime,
    conv: &mut Conversation,
    state: &mut ToolState,
    store: &SessionStore,
    body: &str,
    sink: &mut dyn Sink,
) -> SlashOutcome {
    let (name, args) = match body.split_once(' ') {
        Some((name, args)) => (name.trim(), args.trim()),
        None => (body.trim(), ""),
    };
    match name {
        "help" | "?" => {
            print_help(rt);
            SlashOutcome::Handled
        }
        "clear" => {
            conv.reset();
            state.read_files.clear();
            state.todos.clear();
            println!("Conversation cleared. New session {}.", conv.session_id);
            SlashOutcome::Handled
        }
        "compact" => {
            match agent::compact_conversation(rt, conv, sink) {
                Ok(summary) => {
                    println!("Compacted. Summary now held as the first message:\n\n{summary}");
                }
                Err(err) => eprintln!("compact: {err}"),
            }
            SlashOutcome::Handled
        }
        "cost" => {
            println!("{}", agent::cost_line(conv, &rt.model));
            SlashOutcome::Handled
        }
        "doctor" => {
            for check in agent::doctor_report(rt, conv) {
                println!(
                    "[{}] {}: {}",
                    if check.ok { "ok" } else { "!!" },
                    check.name,
                    check.detail
                );
            }
            SlashOutcome::Handled
        }
        "login" => {
            for line in credentials_summary(rt) {
                println!("{line}");
            }
            SlashOutcome::Handled
        }
        "config" => {
            for line in config_summary(rt) {
                println!("{line}");
            }
            SlashOutcome::Handled
        }
        "status" => {
            for line in status_summary(rt, conv, state) {
                println!("{line}");
            }
            SlashOutcome::Handled
        }
        "export" => {
            match export_transcript(rt, conv, args) {
                Ok(message) => println!("{message}"),
                Err(err) => eprintln!("export: {err}"),
            }
            SlashOutcome::Handled
        }
        "diff" => {
            print!("{}", git_diff_text(&rt.cwd));
            SlashOutcome::Handled
        }
        "resume" => {
            handle_resume(rt, conv, state, store, args);
            SlashOutcome::Handled
        }
        "model" => {
            handle_model(rt, conv, args);
            SlashOutcome::Handled
        }
        "permissions" => {
            println!("Mode: {}", rt.mode);
            let allow: Vec<String> = rt.rules.allow.iter().map(|r| r.label()).collect();
            let deny: Vec<String> = rt.rules.deny.iter().map(|r| r.label()).collect();
            println!(
                "Allow rules: {}",
                if allow.is_empty() {
                    "(none)".to_string()
                } else {
                    allow.join(" ")
                }
            );
            println!(
                "Deny rules: {}",
                if deny.is_empty() {
                    "(none)".to_string()
                } else {
                    deny.join(" ")
                }
            );
            println!("Settings file: {}", rt.config_dir.join("settings.json").display());
            println!("Project settings: {}", rt.cwd.join(".claude/settings.json").display());
            SlashOutcome::Handled
        }
        "agents" => {
            if rt.agents.is_empty() {
                println!(
                    "No subagents defined ({} or {}/agents).",
                    rt.config_dir.join("agents").display(),
                    rt.cwd.join(".claude").display()
                );
            }
            for agent in &rt.agents {
                println!("  {} - {}", agent.name, agent.description);
            }
            SlashOutcome::Handled
        }
        "skills" => {
            if rt.skills.is_empty() {
                println!("No skills found.");
            }
            for skill in &rt.skills {
                println!("  {} - {}", skill.name, skill.description);
            }
            SlashOutcome::Handled
        }
        "memory" => {
            if rt.memory_files.is_empty() {
                println!("No CLAUDE.md files found.");
            } else {
                for path in &rt.memory_files {
                    println!("  {}", path.display());
                }
                println!("{} characters loaded.", rt.memory_text.chars().count());
            }
            SlashOutcome::Handled
        }
        "exit" | "quit" => SlashOutcome::Exit,
        other => {
            let full = if args.is_empty() {
                other.to_string()
            } else {
                format!("{other} {args}")
            };
            if let Some(expansion) = expand_slash(rt, &full) {
                println!("Running /{other}.");
                SlashOutcome::RunPrompt(expansion)
            } else {
                eprintln!("unknown command /{other}; try /help");
                SlashOutcome::Handled
            }
        }
    }
}

fn run_prompt(rt: &AgentRuntime, conv: &mut Conversation, state: &mut ToolState, prompt: &str, sink: &mut dyn Sink) {
    match agent::run_turn(rt, conv, state, prompt, sink) {
        Ok(outcome) => {
            if outcome.stop == StopReason::MaxTurns {
                eprintln!(
                    "[stopped at the {}-turn cap for this request; /model or a new message continues]",
                    rt.max_turns
                );
            }
            eprintln!(
                "[{} model call(s), {} tool call(s) · {}]",
                outcome.turns,
                outcome.tool_calls,
                agent::cost_line(conv, &rt.model)
            );
        }
        Err(err) => eprintln!("error: {err}"),
    }
}

/// Run an expanded custom command or skill: apply its frontmatter overrides
/// (`model`, `allowed-tools`) to a copy of the runtime for this turn only.
fn run_expansion(
    rt: &AgentRuntime,
    conv: &mut Conversation,
    state: &mut ToolState,
    expansion: &commands::Expansion,
    sink: &mut dyn Sink,
) {
    let effective = agent::apply_expansion(rt, expansion);
    let label = expansion.source.clone().unwrap_or_else(|| "command".to_string());
    if effective.model != rt.model {
        eprintln!("[{label}: model {}]", effective.model);
    }
    if effective.allowed_tools != rt.allowed_tools {
        if let Some(list) = &effective.allowed_tools {
            eprintln!("[{label}: allowed tools: {}]", list.join(", "));
        }
    }
    run_prompt(&effective, conv, state, &expansion.prompt, sink);
}

/// Run one expanded custom command as the first turn, then the caller starts
/// the normal REPL loop (used when the CLI starts with `"/command args"`).
pub fn run_initial_expansion(
    rt: &mut AgentRuntime,
    conv: &mut Conversation,
    state: &mut ToolState,
    expansion: &commands::Expansion,
) -> Result<(), String> {
    let mut sink = TextSink::interactive();
    println!("> {}", expansion.prompt.trim());
    run_expansion(rt, conv, state, expansion, &mut sink);
    agent::notify_turn_done(rt, &conv.session_id, &mut sink);
    Ok(())
}

/// Run the interactive loop until /exit or end of input.
pub fn run_repl(
    rt: &mut AgentRuntime,
    conv: &mut Conversation,
    state: &mut ToolState,
    initial_prompt: Option<&str>,
) -> Result<(), String> {
    let store = SessionStore::new(&config::session_root(&rt.home), &rt.cwd);
    let mut sink = TextSink::interactive();
    if let Some(prompt) = initial_prompt {
        let text = prompt.trim();
        if !text.is_empty() {
            println!("> {text}");
            run_prompt(rt, conv, state, text, &mut sink);
            agent::notify_turn_done(rt, &conv.session_id, &mut sink);
        }
    }
    loop {
        eprint!("\n> ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        let read = std::io::stdin()
            .read_line(&mut line)
            .map_err(|err| format!("cannot read stdin: {err}"))?;
        if read == 0 {
            eprintln!();
            break;
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let mut turn_sink = TextSink::interactive();
        if let Some(body) = text.strip_prefix('/') {
            match handle_slash(rt, conv, state, &store, body, &mut turn_sink) {
                SlashOutcome::Handled => {}
                SlashOutcome::RunPrompt(expansion) => {
                    run_expansion(rt, conv, state, &expansion, &mut turn_sink);
                    agent::notify_turn_done(rt, &conv.session_id, &mut turn_sink);
                }
                SlashOutcome::Exit => break,
            }
        } else {
            run_prompt(rt, conv, state, text, &mut turn_sink);
            agent::notify_turn_done(rt, &conv.session_id, &mut turn_sink);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::PermissionMode;
    use crate::session::Conversation;
    use crate::tools::ToolState;

    fn runtime(dir: &std::path::Path) -> AgentRuntime {
        let settings = crate::config::Settings::default();
        let config_dir = dir.join(".claude");
        AgentRuntime {
            client: None,
            rules: crate::permission::Rules::from_config(&settings.permissions),
            settings,
            mode: PermissionMode::Default,
            cwd: dir.to_path_buf(),
            home: dir.to_path_buf(),
            config_dir: config_dir.clone(),
            model: api::DEFAULT_MODEL.to_string(),
            max_turns: 3,
            interactive: true,
            skills: Vec::new(),
            agents: Vec::new(),
            commands: Vec::new(),
            memory_text: String::new(),
            memory_files: Vec::new(),
            spawn_depth: 0,
            agent_prompt: None,
            allowed_tools: None,
            subagent_name: None,
            auto_allow_asks: false,
            cancel: None,
            output_style: crate::output_style::resolve(None, dir, &config_dir).unwrap(),
            thinking: None,
            stream: true,
            mcp: None,
        }
    }

    #[test]
    fn slash_commands_operate_on_state() {
        let dir = std::env::temp_dir().join(format!("ccrs-repl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = runtime(&dir);
        let store = SessionStore::new(&dir.join("state"), &dir);
        let mut conv = Conversation::new(store.clone(), &dir, &rt.model);
        conv.log_message(crate::types::Msg::user_text("hello"), None).unwrap();
        let mut state = ToolState::default();
        let mut sink = agent::SilentSink;

        let out = handle_slash(&mut rt, &mut conv, &mut state, &store, "model opus", &mut sink);
        assert!(matches!(out, SlashOutcome::Handled));
        assert_eq!(rt.model, "claude-opus-5-5");
        assert_eq!(conv.model(), "claude-opus-5-5");

        let out = handle_slash(&mut rt, &mut conv, &mut state, &store, "clear", &mut sink);
        assert!(matches!(out, SlashOutcome::Handled));
        assert!(conv.messages.is_empty());
        assert_ne!(conv.session_id.len(), 0);

        let out = handle_slash(&mut rt, &mut conv, &mut state, &store, "exit", &mut sink);
        assert!(matches!(out, SlashOutcome::Exit));
        let out = handle_slash(&mut rt, &mut conv, &mut state, &store, "nope", &mut sink);
        assert!(matches!(out, SlashOutcome::Handled));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_command_and_skill_become_prompts_with_overrides() {
        let dir = std::env::temp_dir().join(format!("ccrs-repl-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = runtime(&dir);
        rt.commands = vec![crate::commands::Command::parse(
            "fix",
            "---\ndescription: fix it\nmodel: haiku\nallowed-tools: Read, Edit(Bash(git:*))\n---\nFix $ARGUMENTS now",
            std::path::PathBuf::from("/x/fix.md"),
        )];
        rt.skills = vec![crate::skills::Skill {
            name: "deploy".to_string(),
            description: "deploy app".to_string(),
            body: "run the deploy script".to_string(),
            path: std::path::PathBuf::from("/x/SKILL.md"),
        }];
        let store = SessionStore::new(&dir.join("state"), &dir);
        let mut conv = Conversation::new(store.clone(), &dir, &rt.model);
        let mut state = ToolState::default();
        let mut sink = agent::SilentSink;
        let out = handle_slash(&mut rt, &mut conv, &mut state, &store, "fix the tests", &mut sink);
        match out {
            SlashOutcome::RunPrompt(expansion) => {
                assert_eq!(expansion.prompt, "Fix the tests now");
                assert_eq!(expansion.model.as_deref(), Some("haiku"));
                assert_eq!(
                    expansion.allowed_tools,
                    Some(vec!["Read".to_string(), "Edit".to_string()])
                );
                let effective = agent::apply_expansion(&rt, &expansion);
                assert_eq!(effective.model, "claude-haiku-5-5");
                assert_eq!(
                    effective.allowed_tools,
                    Some(vec!["Read".to_string(), "Edit".to_string()])
                );
                assert_eq!(rt.model, "claude-sonnet-5-5", "the shared runtime is not mutated");
            }
            _ => panic!("expected RunPrompt"),
        }
        let out = handle_slash(&mut rt, &mut conv, &mut state, &store, "deploy prod", &mut sink);
        match out {
            SlashOutcome::RunPrompt(expansion) => {
                assert!(expansion.prompt.contains("run the deploy script"));
                assert!(expansion.prompt.contains("Arguments: prod"));
                assert_eq!(expansion.model, None);
                assert_eq!(expansion.allowed_tools, None);
            }
            _ => panic!("expected RunPrompt"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_slash_commands_report_state_and_export() {
        let dir = std::env::temp_dir().join(format!("ccrs-repl-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = runtime(&dir);
        let store = SessionStore::new(&dir.join("state"), &dir);
        let mut conv = Conversation::new(store.clone(), &dir, &rt.model);
        conv.log_message(crate::types::Msg::user_text("hello there"), None)
            .unwrap();
        let mut state = ToolState::default();
        let mut sink = agent::SilentSink;

        for command in ["login", "config", "status"] {
            let out = handle_slash(&mut rt, &mut conv, &mut state, &store, command, &mut sink);
            assert!(matches!(out, SlashOutcome::Handled));
        }
        let login = credentials_summary(&rt).join("\n");
        assert!(login.contains("Credentials: none found"));
        assert!(login.contains("Credential file:"));
        assert!(login.contains("run `claude`"));
        let config = config_summary(&rt).join("\n");
        assert!(config.contains("Model: claude-sonnet-5-5"));
        assert!(config.contains("Permission mode: default"));
        assert!(config.contains("Output style: default"));
        assert!(config.contains("Thinking: off"));
        assert!(config.contains("MCP:"));
        let status = status_summary(&rt, &conv, &state).join("\n");
        assert!(status.contains("Session: "));
        assert!(status.contains("Messages: 1"));
        assert!(status.contains("Background tasks: none"));

        let target = dir.join("out.md");
        let message = export_transcript(&rt, &conv, target.to_str().unwrap()).unwrap();
        assert!(message.contains("Exported 1 message(s)"));
        let exported = std::fs::read_to_string(&target).unwrap();
        assert!(exported.contains("# claude-code-rs transcript"));
        assert!(exported.contains("hello there"));

        // Default export path lives under the tool's own state directory.
        let default_path = export_path(&rt, &conv, "");
        assert!(default_path
            .to_string_lossy()
            .ends_with(&format!("{}.md", conv.session_id)));
        assert!(default_path.to_string_lossy().contains("exports"));
        let message = export_transcript(&rt, &conv, "").unwrap();
        assert!(message.contains("Exported"));
        assert!(default_path.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_text_reports_git_changes() {
        let dir = std::env::temp_dir().join(format!("ccrs-repl-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Outside a repository: a clear message, not an error.
        let plain = git_diff_text(&dir);
        assert!(
            plain.contains("Not a git repository") || plain.contains("cannot run git"),
            "{plain}"
        );

        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            std::fs::write(dir.join("a.txt"), "one\n").unwrap();
            let run_git = |args: &[&str]| {
                std::process::Command::new("git")
                    .args(["-c", "user.name=T", "-c", "user.email=t@local"])
                    .args(args)
                    .current_dir(&dir)
                    .output()
                    .unwrap()
            };
            run_git(&["add", "a.txt"]);
            run_git(&["commit", "-q", "-m", "first"]);
            std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
            let text = git_diff_text(&dir);
            assert!(text.contains("git status:"), "{text}");
            assert!(text.contains("M a.txt"), "{text}");
            assert!(text.contains("+two"), "{text}");
            assert!(!text.contains("No tracked changes against HEAD"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
