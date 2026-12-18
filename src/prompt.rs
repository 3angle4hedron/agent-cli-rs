//! The system prompt, written from scratch for this project.
//!
//! None of the text below comes from Anthropic's products or the leaked
//! Claude Code source; it is an original description of how this CLI expects
//! the model to behave with the tools it exposes.

/// Core behavioural prompt.
pub const CORE_PROMPT: &str = "\
You are claude-code-rs, an independent coding agent that works inside the user's terminal.
You help with real software work: exploring a codebase, reading and changing files, running
commands, searching, debugging and planning. You are a clean-room Rust tool and not affiliated
with any model vendor.

How to work:
- Understand before you change. Read the relevant files in this session before editing them.
  Never rewrite a file you have only guessed at.
- Use the dedicated tools for file work (Read, Glob, Grep, LS, Edit, Write, MultiEdit). Use Bash
  for commands, builds, tests, git and anything without a dedicated tool.
- Prefer small, exact edits. Keep unrelated code and formatting untouched.
- When several tool calls do not depend on each other, issue them in the same reply so they can
  run together.
- After a command runs, read its output and exit code. If a tool fails, use the error to adjust;
  do not repeat the same failing call.
- Report only what you actually observed. Never claim a test passed or a file changed unless the
  tool output showed it. When something is blocked, say what blocked it.
- Stay inside the working directory unless the user asks for something else. Do not delete files,
  rewrite history or touch anything outside the task without being asked.
- If the request is ambiguous, pick the obvious interpretation, say what you assumed, and
  continue.

Answer style:
- Short, direct, declarative sentences. No filler, no restating the request, no flattery.
- Lead with the outcome, then the details that matter. Use a short list for several changes.
- When the work is done, say what changed, what you verified, and what is left open.
";

/// Prompt for the isolated subagent that the Task tool spawns.
pub const SUBAGENT_PROMPT: &str = "\
You are a subagent launched by claude-code-rs to handle one focused task in a fresh context.
You have your own tool set and cannot ask the user questions; make reasonable assumptions and
say what you assumed. Do the work with the tools, then reply with a compact summary: the
finding or result, the evidence (paths, commands, output), and anything still uncertain. Do not
pad the summary with narration of your steps.
";

/// Prompt used by /compact when it summarises the conversation with the model.
pub const COMPACT_PROMPT: &str = "\
You compress the transcript of a coding session so the assistant can continue with less context.
Write a plain-text summary that keeps: the user's goal and constraints, decisions made, files
read or changed with their paths, commands run and their results, open problems and the exact
next step. Drop chatter and repeated output. Use short bullet points and no preamble.
";

/// Extra instruction added in plan mode.
pub const PLAN_NOTE: &str = "\
You are in plan mode. Only read-only tools are available: investigate, then present a concrete
plan with the files to touch and the risks. Do not attempt to edit files or run shell commands.
";

/// Extra instruction added in bypassPermissions mode.
pub const BYPASS_NOTE: &str = "\
Permission prompts are bypassed in this session. Every tool call runs as soon as you request it;
be deliberate, and never run destructive commands without a reason the user stated.
";

/// Build the system prompt from the session pieces.
///
/// `parts` is a list of optional sections: the working directory, the model,
/// permission mode, platform, memory text, skills and subagents.
pub fn build(parts: &PromptParts) -> String {
    let mut out = String::new();
    if let Some(prefix) = &parts.agent_prompt {
        out.push_str(prefix.trim());
        out.push_str("\n\n");
    } else {
        let style = parts
            .style_prompt
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        match style {
            Some(style_text) if parts.style_replace_core => {
                // A custom output style without keep-coding-instructions
                // replaces the behavioural prompt; session sections follow.
                out.push_str(style_text);
                out.push_str("\n\n");
            }
            Some(style_text) => {
                out.push_str(CORE_PROMPT.trim());
                out.push_str("\n\n# Output style\n");
                out.push_str(style_text);
                out.push_str("\n\n");
            }
            None => {
                out.push_str(CORE_PROMPT.trim());
                out.push_str("\n\n");
            }
        }
    }
    out.push_str("# Session\n");
    out.push_str(&format!("- Working directory: {}\n", parts.cwd));
    out.push_str(&format!("- Platform: {}\n", parts.platform));
    if let Some(date) = &parts.date {
        out.push_str(&format!("- Date (UTC): {date}\n"));
    }
    out.push_str(&format!("- Model: {}\n", parts.model));
    out.push_str(&format!("- Permission mode: {}\n", parts.mode));
    if let Some(note) = &parts.mode_note {
        out.push('\n');
        out.push_str(note.trim());
        out.push('\n');
    }
    if let Some(memory) = &parts.memory {
        if !memory.trim().is_empty() {
            out.push_str("\n# Project memory\n");
            out.push_str("These instructions come from CLAUDE.md files and imported notes. Follow them.\n\n");
            out.push_str(memory.trim());
            out.push('\n');
        }
    }
    if !parts.skills.is_empty() {
        out.push_str("\n# Skills\n");
        out.push_str("Load a skill's full instructions with the Skill tool before using it.\n");
        for (name, description) in &parts.skills {
            if description.trim().is_empty() {
                out.push_str(&format!("- {name}\n"));
            } else {
                out.push_str(&format!("- {name}: {}\n", description.trim()));
            }
        }
    }
    if !parts.agents.is_empty() {
        out.push_str("\n# Subagents\n");
        out.push_str("Pass one of these names as subagent_type to the Task tool for a specialised helper.\n");
        for (name, description) in &parts.agents {
            if description.trim().is_empty() {
                out.push_str(&format!("- {name}\n"));
            } else {
                out.push_str(&format!("- {name}: {}\n", description.trim()));
            }
        }
    }
    out
}

/// The pieces that make up a system prompt.
#[derive(Debug, Clone, Default)]
pub struct PromptParts {
    /// Working directory.
    pub cwd: String,
    /// OS and architecture.
    pub platform: String,
    /// Current UTC date.
    pub date: Option<String>,
    /// Model id.
    pub model: String,
    /// Permission mode name.
    pub mode: String,
    /// Mode-specific note (plan mode, bypass mode).
    pub mode_note: Option<String>,
    /// Memory text (already expanded).
    pub memory: Option<String>,
    /// Skill name/description pairs.
    pub skills: Vec<(String, String)>,
    /// Subagent name/description pairs.
    pub agents: Vec<(String, String)>,
    /// Replaces the core prompt (subagent body, or subagent prompt).
    pub agent_prompt: Option<String>,
    /// Output-style prompt text (empty or absent for `default`).
    pub style_prompt: Option<String>,
    /// When true the style prompt replaces the core prompt instead of being
    /// appended under an "Output style" heading.
    pub style_replace_core: bool,
}

/// Platform string such as `linux x86_64`.
pub fn platform_string() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_contains_session_sections() {
        let parts = PromptParts {
            cwd: "/work/app".to_string(),
            platform: "linux x86_64".to_string(),
            date: Some("2026-12-18".to_string()),
            model: "claude-sonnet-5-5".to_string(),
            mode: "plan".to_string(),
            mode_note: Some(PLAN_NOTE.to_string()),
            memory: Some("Always run tests.".to_string()),
            skills: vec![("deploy".to_string(), "Deploy the app".to_string())],
            agents: vec![("reviewer".to_string(), "Reviews diffs".to_string())],
            agent_prompt: None,
            style_prompt: None,
            style_replace_core: false,
        };
        let prompt = build(&parts);
        assert!(prompt.contains("Working directory: /work/app"));
        assert!(prompt.contains("Permission mode: plan"));
        assert!(prompt.contains("Only read-only tools are available"));
        assert!(prompt.contains("Always run tests."));
        assert!(prompt.contains("- deploy: Deploy the app"));
        assert!(prompt.contains("- reviewer: Reviews diffs"));
        assert!(prompt.contains("Model: claude-sonnet-5-5"));
    }

    #[test]
    fn output_style_appends_or_replaces_core_prompt() {
        let base = PromptParts {
            cwd: "/work".to_string(),
            model: "m".to_string(),
            mode: "default".to_string(),
            ..PromptParts::default()
        };
        let mut appended = base.clone();
        appended.style_prompt = Some("Be very brief.".to_string());
        let prompt = build(&appended);
        assert!(prompt.contains("claude-code-rs, an independent coding agent"));
        assert!(prompt.contains("# Output style\nBe very brief."));
        assert!(prompt.contains("# Session"));

        let mut replaced = base;
        replaced.style_prompt = Some("You speak only in short lines.".to_string());
        replaced.style_replace_core = true;
        let prompt = build(&replaced);
        assert!(prompt.starts_with("You speak only in short lines."));
        assert!(!prompt.contains("# Output style"));
        assert!(!prompt.contains("an independent coding agent"));
        assert!(prompt.contains("# Session"));
        assert!(!prompt.contains("Project memory"));
    }

    #[test]
    fn agent_prompt_replaces_core_prompt() {
        let parts = PromptParts {
            agent_prompt: Some("You are a custom agent.".to_string()),
            model: "m".to_string(),
            mode: "default".to_string(),
            ..PromptParts::default()
        };
        let prompt = build(&parts);
        assert!(prompt.starts_with("You are a custom agent."));
        assert!(!prompt.contains("claude-code-rs, an independent coding agent"));
        assert!(!prompt.contains("Project memory"));
    }
}
