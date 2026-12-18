//! Interactive REPL and the built-in slash commands.
//!
//! Built-ins: `/help`, `/clear`, `/compact`, `/cost`, `/doctor`, `/resume`,
//! `/model`, `/permissions`, `/agents`, `/skills`, `/memory`, `/exit`.
//! Custom commands from the commands directories and skills are run by name.

use crate::agent::{self, AgentRuntime, Sink, StopReason, TextSink};
use crate::api;
use crate::config;
use crate::session::{self, Conversation, SessionStore};
use crate::tools::ToolState;
use std::io::Write;

/// What a slash command asks the REPL to do next.
enum SlashOutcome {
    /// The command was handled locally.
    Handled,
    /// Run this text as a user prompt.
    RunPrompt(String),
    /// Leave the REPL.
    Exit,
}

/// Expand a custom command or skill given as `/name args`. Returns `None`
/// when the name is not a custom command or a skill (built-ins are handled by
/// the REPL only).
pub fn expand_slash(rt: &AgentRuntime, body: &str) -> Option<String> {
    let body = body.trim().trim_start_matches('/');
    let (name, args) = match body.split_once(' ') {
        Some((name, args)) => (name.trim(), args.trim()),
        None => (body.trim(), ""),
    };
    if let Some(cmd) = rt.commands.iter().find(|c| c.name == name) {
        return Some(cmd.expand(args));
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
        return Some(prompt);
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
            if let Some(prompt) = expand_slash(rt, &full) {
                println!("Running /{other}.");
                SlashOutcome::RunPrompt(prompt)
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
                SlashOutcome::RunPrompt(prompt) => {
                    run_prompt(rt, conv, state, &prompt, &mut turn_sink);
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
        AgentRuntime {
            client: None,
            rules: crate::permission::Rules::from_config(&settings.permissions),
            settings,
            mode: PermissionMode::Default,
            cwd: dir.to_path_buf(),
            home: dir.to_path_buf(),
            config_dir: dir.join(".claude"),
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
    fn custom_command_and_skill_become_prompts() {
        let dir = std::env::temp_dir().join(format!("ccrs-repl-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut rt = runtime(&dir);
        rt.commands = vec![crate::commands::Command::parse(
            "fix",
            "---\ndescription: fix it\n---\nFix $ARGUMENTS now",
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
            SlashOutcome::RunPrompt(text) => assert_eq!(text, "Fix the tests now"),
            _ => panic!("expected RunPrompt"),
        }
        let out = handle_slash(&mut rt, &mut conv, &mut state, &store, "deploy prod", &mut sink);
        match out {
            SlashOutcome::RunPrompt(text) => {
                assert!(text.contains("run the deploy script"));
                assert!(text.contains("Arguments: prod"));
            }
            _ => panic!("expected RunPrompt"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
