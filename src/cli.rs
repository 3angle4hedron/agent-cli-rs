//! Command-line entry point: argument parsing, one-shot print mode and
//! REPL startup.

use crate::agent::{self, AgentRuntime, SilentSink, StopReason, TextSink, TurnOutcome};
use crate::agents;
use crate::api::{self, Client};
use crate::commands;
use crate::config::{self, Settings};
use crate::cost;
use crate::mcp::{self, McpHub};
use crate::memory;
use crate::output_style;
use crate::permission::{PermissionMode, Rules};
use crate::repl;
use crate::session::{self, Conversation, SessionStore};
use crate::skills;
use crate::tools::ToolState;
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::json;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

/// Output format for `--print`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Final answer as plain text.
    Text,
    /// One JSON result object.
    Json,
}

/// Subcommands.
#[derive(Debug, Clone, Subcommand)]
pub enum Commands {
    /// Run as an ACP (Agent Client Protocol) agent server over stdio.
    Acp {
        /// Model id or alias (sonnet, opus, haiku, fable).
        #[arg(long, value_name = "MODEL")]
        model: Option<String>,
        /// Permission mode for ACP sessions.
        #[arg(long = "permission-mode", value_name = "MODE", value_enum)]
        permission_mode: Option<PermissionMode>,
        /// Cap on model calls per session/prompt turn.
        #[arg(long = "max-turns", value_name = "N")]
        max_turns: Option<u32>,
    },
}

/// Command-line arguments.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "claude-code-rs",
    version,
    about = "Clean-room Claude Code-style agentic coding CLI (independent Rust implementation)",
    long_about = None,
    args_conflicts_with_subcommands = true,
    after_help = "EXAMPLES:\n  claude-code-rs                        start the interactive REPL\n  claude-code-rs -p 'fix the tests'     one-shot: print the answer and exit\n  claude-code-rs -p 'list files' --output-format json\n  claude-code-rs --output-style concise --thinking 8000 -p 'review this module'\n  claude-code-rs --resume <id>          continue a stored session\n  claude-code-rs --continue             continue the newest session in this directory\n  claude-code-rs acp                    run the ACP agent server over stdio (for Hermes and other ACP clients)\n\nCREDENTIALS:\n  ANTHROPIC_API_KEY, or the existing Claude Code login in ~/.claude/.credentials.json\n  (an expired login is refreshed with its refreshToken and saved back).\n  CLAUDE_CODE_RS_BASE_URL overrides the API base URL (used by tests and the demo)."
)]
pub struct Args {
    /// One-shot: print the answer and exit instead of starting the REPL.
    #[arg(short = 'p', long = "print")]
    pub print: bool,
    /// Model id or alias (sonnet, opus, haiku, fable).
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Permission mode.
    #[arg(long = "permission-mode", value_name = "MODE", value_enum)]
    pub permission_mode: Option<PermissionMode>,
    /// Resume a session by id (prefix ok) or transcript path.
    #[arg(long, value_name = "ID")]
    pub resume: Option<String>,
    /// Continue the most recent session in this directory.
    #[arg(long = "continue")]
    pub continue_session: bool,
    /// Working directory (default: current directory).
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
    /// Cap on model calls per user turn.
    #[arg(long = "max-turns", value_name = "N")]
    pub max_turns: Option<u32>,
    /// Output format for --print: text or json.
    #[arg(long = "output-format", value_name = "FORMAT", value_enum, default_value = "text")]
    pub output_format: OutputFormat,
    /// Output style: default, explanatory, concise, or a custom style name.
    #[arg(long = "output-style", value_name = "NAME")]
    pub output_style: Option<String>,
    /// Extended thinking budget in tokens (0 disables it; off for haiku models).
    #[arg(long, value_name = "TOKENS")]
    pub thinking: Option<u32>,
    /// Do not stream responses: wait for one JSON reply instead of SSE deltas.
    #[arg(long = "no-stream")]
    pub no_stream: bool,
    /// Skip connecting to MCP servers from ~/.claude.json / settings / .mcp.json.
    #[arg(long = "no-mcp")]
    pub no_mcp: bool,
    /// Prompt text. With --print (or piped stdin) this is a one-shot run; with
    /// a terminal it is sent first and the REPL continues.
    #[arg(value_name = "PROMPT")]
    pub prompt: Vec<String>,
    /// Subcommand (`acp` starts the ACP server).
    #[command(subcommand)]
    pub command: Option<Commands>,
}

/// Where the run ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    OneShot,
    Repl,
}

fn resolve_cwd(requested: Option<&PathBuf>) -> Result<PathBuf, String> {
    let raw = match requested {
        Some(dir) => dir.clone(),
        None => std::env::current_dir().map_err(|err| format!("cannot read current directory: {err}"))?,
    };
    let cwd = std::fs::canonicalize(&raw).map_err(|err| format!("cannot use --cwd {}: {err}", raw.display()))?;
    if !cwd.is_dir() {
        return Err(format!("{} is not a directory", cwd.display()));
    }
    Ok(cwd)
}

fn apply_output_format(args: &Args) -> OutputFormat {
    args.output_format
}

fn print_json_result(conv: &Conversation, rt: &AgentRuntime, outcome: &TurnOutcome) -> String {
    let totals = agent::conversation_totals(conv);
    let subtype = match outcome.stop {
        StopReason::Complete => "success",
        StopReason::MaxTurns => "error_max_turns",
        StopReason::Cancelled => "cancelled",
    };
    let value = json!({
        "type": "result",
        "subtype": subtype,
        "session_id": conv.session_id,
        "model": rt.model,
        "result": outcome.text,
        "num_turns": outcome.turns,
        "tool_calls": outcome.tool_calls,
        "permission_mode": rt.mode.as_str(),
        "usage": {
            "input_tokens": totals.input_tokens,
            "output_tokens": totals.output_tokens,
            "cache_creation_input_tokens": totals.cache_creation_input_tokens,
            "cache_read_input_tokens": totals.cache_read_input_tokens,
            "requests": totals.requests
        },
        "total_cost_usd_estimate": totals.usd(&rt.model),
        "cost_note": cost::COST_NOTE,
        "transcript": conv.transcript_path
    });
    serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string())
}

/// Run the CLI with parsed arguments.
pub fn run_with(args: Args) -> Result<i32, String> {
    if let Some(Commands::Acp {
        model,
        permission_mode,
        max_turns,
    }) = args.command.clone()
    {
        return crate::acp::serve(crate::acp::AcpOptions {
            model,
            permission_mode,
            max_turns,
        });
    }
    let cwd = resolve_cwd(args.cwd.as_ref())?;
    let home = config::home_dir()?;
    let config_dir = config::claude_config_dir(&home);
    let session_root = config::session_root(&home);

    let settings = Settings::load_merged(&cwd, &config_dir)?;
    let rules = Rules::from_config(&settings.permissions);
    let mode = match args.permission_mode {
        Some(mode) => mode,
        None => match &settings.permissions.default_mode {
            Some(text) => {
                PermissionMode::parse(text).map_err(|err| format!("settings.json permissions.defaultMode: {err}"))?
            }
            None => PermissionMode::Default,
        },
    };
    let model = api::resolve_model(args.model.as_deref().or(settings.model.as_deref()));
    let style_name = args.output_style.as_deref().or(settings.output_style.as_deref());
    let output_style = output_style::resolve(style_name, &cwd, &config_dir)?;
    let (thinking, thinking_note) = agent::resolve_thinking(&model, args.thinking.or(settings.thinking_budget));
    if let Some(note) = &thinking_note {
        eprintln!("note: {note}");
    }
    let memory = memory::collect_memory(&cwd, &config_dir);
    let commands = commands::load_commands(&cwd, &config_dir);
    let agents = agents::load_agents(&cwd, &config_dir);
    let skills = skills::load_skills(&cwd, &config_dir);
    let store = SessionStore::new(&session_root, &cwd);

    let mcp_hub: Option<Arc<McpHub>> = if args.no_mcp {
        None
    } else {
        let (configs, notes) = mcp::load_configs(&cwd, &config_dir, &home);
        if configs.is_empty() && notes.is_empty() {
            Some(Arc::new(McpHub::connect_with(Vec::new(), Vec::new())))
        } else {
            let hub = Arc::new(McpHub::connect_with(configs, notes));
            for note in hub.notes() {
                if note.contains("skipped") || note.contains("cannot") {
                    eprintln!("mcp: {note}");
                }
            }
            Some(hub)
        }
    };

    let mut resumed_note: Option<String> = None;
    let mut conv = if let Some(id) = &args.resume {
        let info = store.find(id)?;
        let loaded = session::load_session(&info.path)?;
        resumed_note = Some(format!(
            "Resumed session {} ({} messages) from {}",
            loaded.session_id,
            loaded.messages.len(),
            info.path.display()
        ));
        Conversation::from_loaded(store.clone(), loaded, &model)?
    } else if args.continue_session {
        match store.latest() {
            Some(info) => {
                let loaded = session::load_session(&info.path)?;
                resumed_note = Some(format!(
                    "Continued session {} ({} messages)",
                    loaded.session_id,
                    loaded.messages.len()
                ));
                Conversation::from_loaded(store.clone(), loaded, &model)?
            }
            None => {
                resumed_note = Some("No earlier session in this directory; starting a new one.".to_string());
                Conversation::new(store.clone(), &cwd, &model)
            }
        }
    } else {
        Conversation::new(store.clone(), &cwd, &model)
    };

    let client_result = Client::from_env(&model);
    let client_error = client_result.as_ref().err().map(|e| e.to_string());
    let client = client_result.ok();

    let stdin_is_tty = std::io::stdin().is_terminal();
    let mut prompt_text = args.prompt.join(" ");
    if args.print && prompt_text.trim().is_empty() && !stdin_is_tty {
        let mut piped = String::new();
        use std::io::Read;
        std::io::stdin()
            .read_to_string(&mut piped)
            .map_err(|err| format!("cannot read stdin: {err}"))?;
        prompt_text = piped.trim().to_string();
    }
    let has_prompt = !prompt_text.trim().is_empty();
    if args.print && !has_prompt {
        return Err("--print needs a prompt: pass it as an argument or pipe it on stdin".to_string());
    }
    let run_mode = if args.print || (has_prompt && !stdin_is_tty) {
        Mode::OneShot
    } else {
        Mode::Repl
    };

    let max_turns = args.max_turns.unwrap_or(agent::DEFAULT_MAX_TURNS).max(1);
    let mut rt = AgentRuntime {
        client,
        settings,
        rules,
        mode,
        cwd: cwd.clone(),
        home: home.clone(),
        config_dir: config_dir.clone(),
        model: model.clone(),
        max_turns,
        interactive: run_mode == Mode::Repl && stdin_is_tty,
        skills,
        agents,
        commands,
        memory_text: memory.text.clone(),
        memory_files: memory.files.clone(),
        spawn_depth: 0,
        agent_prompt: None,
        allowed_tools: None,
        subagent_name: None,
        auto_allow_asks: false,
        cancel: None,
        output_style,
        thinking,
        stream: !args.no_stream,
        mcp: mcp_hub,
    };
    let mut state = ToolState {
        mcp: rt.mcp.clone(),
        ..ToolState::default()
    };

    if let Some(note) = &resumed_note {
        eprintln!("{note}");
    }

    // `/name args` in a one-shot run (or as the first prompt) expands a custom
    // command or a skill; the command's frontmatter overrides apply to it.
    let expansion = if prompt_text.trim_start().starts_with('/') {
        repl::expand_slash(&rt, &prompt_text)
    } else {
        None
    };
    let prompt_text = match &expansion {
        Some(expanded) => expanded.prompt.clone(),
        None => prompt_text.clone(),
    };

    match run_mode {
        Mode::OneShot => {
            if let Some(err) = &client_error {
                return Err(err.clone());
            }
            let run_rt = match &expansion {
                Some(expanded) => {
                    let effective = agent::apply_expansion(&rt, expanded);
                    if effective.model != rt.model {
                        eprintln!(
                            "[{}: model {}]",
                            expanded.source.as_deref().unwrap_or("command"),
                            effective.model
                        );
                    }
                    effective
                }
                None => rt.clone(),
            };
            let format = apply_output_format(&args);
            let outcome = match format {
                OutputFormat::Text => {
                    let mut sink = TextSink::print_mode();
                    agent::run_turn(&run_rt, &mut conv, &mut state, &prompt_text, &mut sink)
                }
                OutputFormat::Json => {
                    let mut sink = SilentSink;
                    agent::run_turn(&run_rt, &mut conv, &mut state, &prompt_text, &mut sink)
                }
            }
            .map_err(|err| err.to_string())?;
            match format {
                OutputFormat::Json => println!("{}", print_json_result(&conv, &run_rt, &outcome)),
                OutputFormat::Text => {
                    if outcome.text.trim().is_empty() && outcome.stop == StopReason::MaxTurns {
                        println!("(stopped at the {max_turns}-turn cap)");
                    }
                }
            }
            if let Some(path) = &conv.transcript_path {
                eprintln!("[transcript: {}]", path.display());
            }
            eprintln!("[{}]", agent::cost_line(&conv, &run_rt.model));
            Ok(match outcome.stop {
                StopReason::Complete => 0,
                StopReason::MaxTurns | StopReason::Cancelled => 1,
            })
        }
        Mode::Repl => {
            if let Some(err) = &client_error {
                eprintln!("note: {err}");
                eprintln!("note: the REPL still works for /help, /doctor, /cost and the other local commands.");
            }
            if let Some(expanded) = &expansion {
                repl::run_initial_expansion(&mut rt, &mut conv, &mut state, expanded)?;
                repl::run_repl(&mut rt, &mut conv, &mut state, None)?;
            } else {
                let initial = if has_prompt { Some(prompt_text.as_str()) } else { None };
                repl::run_repl(&mut rt, &mut conv, &mut state, initial)?;
            }
            Ok(0)
        }
    }
}

/// Parse arguments from the environment and run.
pub fn run() -> i32 {
    let args = Args::parse();
    match run_with(args) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_one_shot_flags() {
        let args = Args::try_parse_from([
            "claude-code-rs",
            "-p",
            "fix",
            "the",
            "build",
            "--model",
            "opus",
            "--permission-mode",
            "acceptEdits",
            "--max-turns",
            "7",
            "--output-format",
            "json",
            "--cwd",
            "/tmp",
        ])
        .unwrap();
        assert!(args.print);
        assert_eq!(args.prompt, vec!["fix", "the", "build"]);
        assert_eq!(args.model.as_deref(), Some("opus"));
        assert_eq!(args.permission_mode, Some(PermissionMode::AcceptEdits));
        assert_eq!(args.max_turns, Some(7));
        assert_eq!(args.output_format, OutputFormat::Json);
        assert_eq!(args.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
        assert!(!args.continue_session);
    }

    #[test]
    fn parses_resume_continue_and_modes() {
        let args = Args::try_parse_from([
            "claude-code-rs",
            "--resume",
            "abc123",
            "--continue",
            "--permission-mode",
            "bypassPermissions",
        ])
        .unwrap();
        assert_eq!(args.resume.as_deref(), Some("abc123"));
        assert!(args.continue_session);
        assert_eq!(args.permission_mode, Some(PermissionMode::BypassPermissions));
        assert_eq!(args.output_format, OutputFormat::Text);
        for name in ["default", "plan", "acceptEdits", "bypassPermissions"] {
            let parsed = Args::try_parse_from(["claude-code-rs", "--permission-mode", name]).unwrap();
            assert_eq!(parsed.permission_mode.unwrap().as_str(), name);
        }
    }

    #[test]
    fn rejects_unknown_mode_and_format() {
        assert!(Args::try_parse_from(["claude-code-rs", "--permission-mode", "yolo"]).is_err());
        assert!(Args::try_parse_from(["claude-code-rs", "--output-format", "xml"]).is_err());
        assert!(Args::try_parse_from(["claude-code-rs", "--bogus"]).is_err());
    }

    #[test]
    fn help_and_version_are_available() {
        let err = Args::try_parse_from(["claude-code-rs", "--help"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelp);
        let text = err.to_string();
        for flag in [
            "--print",
            "--model",
            "--permission-mode",
            "--resume",
            "--continue",
            "--cwd",
            "--max-turns",
            "--output-format",
        ] {
            assert!(text.contains(flag), "help misses {flag}");
        }
        let err = Args::try_parse_from(["claude-code-rs", "--version"]).unwrap_err();
        assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
        assert!(text.contains("acp"), "help misses the acp subcommand");
    }

    #[test]
    fn parses_acp_subcommand() {
        let args = Args::try_parse_from(["claude-code-rs", "acp"]).unwrap();
        assert!(args.prompt.is_empty());
        match args.command {
            Some(Commands::Acp {
                model,
                permission_mode,
                max_turns,
            }) => {
                assert!(model.is_none());
                assert!(permission_mode.is_none());
                assert!(max_turns.is_none());
            }
            None => panic!("acp subcommand missing"),
        }
        let args = Args::try_parse_from([
            "claude-code-rs",
            "acp",
            "--model",
            "haiku",
            "--permission-mode",
            "acceptEdits",
            "--max-turns",
            "3",
        ])
        .unwrap();
        match args.command.unwrap() {
            Commands::Acp {
                model,
                permission_mode,
                max_turns,
            } => {
                assert_eq!(model.as_deref(), Some("haiku"));
                assert_eq!(permission_mode, Some(PermissionMode::AcceptEdits));
                assert_eq!(max_turns, Some(3));
            }
        }
        assert!(Args::try_parse_from(["claude-code-rs", "-p", "acp-not-subcommand"])
            .unwrap()
            .command
            .is_none());
    }
}
