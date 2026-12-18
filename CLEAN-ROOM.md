# Claude Code CLI (2026-03-31 archive) — clean-room notes

This document records, in our own words, which **behaviour** of a Claude Code-style CLI was learned
from reading the leaked reference source archive at
`Third-Party Reference Code/Claude Code CLI Source - Leaked 2026-03-31/` and from public Claude
Code documentation. It is an audit trail for the clean-room claim, not a copy of anything.

**Nothing from that archive was copied into this repository**: no TypeScript code, no prompt text,
no string literals, no comments, no schemas, no assets, no file was vendored. The reference was
read only to understand how the product behaves and what file formats it uses, which are facts and
interfaces, not expression. The implementation is Rust written from scratch, and every prompt in
`src/prompt.rs` is original text written for this project.

## What was observed in the reference (behaviour only)

| Area | Observation | Our implementation |
|---|---|---|
| CLI shape | A one-shot print flag, a model selector, a permission-mode selector, resume/continue session flags, a working-directory flag, a turn cap and a text/JSON output format. | Same flag set in `src/cli.rs` with clap; own parsing tests. |
| Model aliases | Short names (`sonnet`, `opus`, `haiku`) map to concrete current model ids; anything else is treated as an id. | `MODEL_ALIASES` in `src/api.rs` → `claude-sonnet-5-5`, `claude-opus-5-5`, `claude-haiku-5-5`. |
| Messages API | Messages contain role-tagged content blocks: text, tool_use (id, name, input), tool_result (tool_use_id, content, is_error). Tool definitions are name + description + JSON `input_schema`. System prompt and tool list are cacheable with `cache_control: {"type":"ephemeral"}` breakpoints. | `src/types.rs`, `src/api.rs::MessageRequest::body`. Our own schema descriptions and request builder. |
| Credentials | The CLI reuses an existing OAuth login file with a `claudeAiOauth.accessToken` and an expiry, alongside an environment API key. OAuth bearer tokens need an extra beta header. | `src/api.rs`: `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` / `~/.claude/.credentials.json`; bearer + `anthropic-beta: oauth-2025-04-20`. |
| Settings file | `~/.claude/settings.json` and a project-level `.claude/settings.json`; keys for `model`, `permissions` (`defaultMode`, `allow`, `deny`) and `hooks` keyed by event. | `src/config.rs` (`Settings`, merge order), `src/permission.rs`. |
| Permission modes | Modes by name: default, plan, acceptEdits, bypassPermissions. Plan is read-only. Rules are `Tool` or `Tool(spec)`; Bash uses command prefix with `:*`, file tools use paths with `~` and globs; deny beats allow; a non-interactive session cannot ask. | `src/permission.rs`: our own `Rule` parser, `matches_shell`, `matches_path`, `evaluate`. Ask in a non-interactive session becomes a denial with a hint. |
| Hooks | `PreToolUse` / `PostToolUse` / `Notification` entries: a matcher regex over tool names plus a list of command hooks with a timeout. JSON payload on stdin; exit code 2 blocks and its stderr is the reason. A JSON decision on stdout can also block. | `src/hooks.rs` + `src/agent.rs::{pre_tool_hook,post_tool_hook,fire_notification}`. Own payload field set (documented in MANUAL.md). |
| Memory | A user-level `CLAUDE.md`, then `CLAUDE.md` files from directory ancestors down to the working directory, plus `CLAUDE.local.md`; `@path` lines import other files (code fences ignored, recursion bounded). | `src/memory.rs`: `memory_files`, `expand_imports` (depth 5, cycle set). |
| Custom commands | Markdown files in a `commands/` directory; subdirectories form `:` namespaces; frontmatter for description, argument hint, allowed tools, model; body supports `$ARGUMENTS` and positional `$1`..`$9`. | `src/commands.rs` + `src/frontmatter.rs`. |
| Agents | Markdown files in an `agents/` directory with name, description, tools and model; the body is the subagent's prompt; a Task-style tool launches one in a fresh context and returns a summary. | `src/agents.rs`; `Task` in `src/agent.rs::run_subagent` with its own runtime clone, ephemeral conversation, depth limit. |
| Skills | `skills/<name>/SKILL.md` with name and description; the body is loaded on demand. | `src/skills.rs`; `Skill` tool returns the body, catalog listed in the system prompt. |
| Slash commands | `/help`, `/clear`, `/compact`, `/cost`, `/doctor`, `/resume`, `/model` and others operate on the session locally. | `src/repl.rs`. `/compact` uses our own summary prompt (or a local fallback). |
| Sessions | Per-directory session transcripts as JSON Lines, a session id that can be resumed or continued, a directory name derived from the working directory path, compaction as history replacement by a summary. | `src/session.rs`: our own record format (`meta`/`message`/`compact`), our own directory `~/.claude-code-rs/projects/<encoded cwd>/<id>.jsonl`, own id format. |
| Cost | Per-request token usage (fresh input, output, cache write, cache read) turned into an estimated cost with an explicit estimate label. | `src/cost.rs`: our table and `COST_NOTE`. |
| Tool semantics | Read returns numbered lines and records that a file was read; Write/Edit refuse an existing file that was not read first; Edit replaces an exact string and refuses ambiguity; MultiEdit applies a list of edits; Bash has a timeout and returns an exit code; Glob/Grep/LS/TodoWrite behave as search/list/checklist tools. | `src/tools.rs`: written from these behaviour notes; our own error messages and output formats. |

## What was NOT taken from the reference

- No TypeScript or any other source file, function, type or constant.
- No system prompt, tool description, error message or other string literal. `src/prompt.rs` and
  the tool schemas in `src/tools.rs` are original writing.
- No UI components, renderer code, Ink/React patterns, keybinding tables, telemetry or feature-flag
  names.
- No internal file layout, module names or command implementations from `src/commands/` or
  `src/tools/` were followed; our module boundaries come from this crate's own needs.
- No test fixtures or assets.

## Deliberate differences

- **Language and runtime**: Rust with a blocking HTTP client and plain stdin/stdout; no Bun,
  TypeScript, React/Ink or async runtime.
- **State directory**: transcripts live in `~/.claude-code-rs`, never in `~/.claude`. `~/.claude`
  is treated as read-only input for settings, memory, commands, agents, skills and credentials.
- **Non-streaming API calls**; no thinking-block handling beyond ignoring them on replay.
- **Transcript format** is our own (`meta`, `message`, `compact` records) with our own session id
  format and replay rules.
- **Subagents** are a single level of fresh-context loops (`Task`) with a depth cap and their
  `tools` restriction; no teams, messaging or coordinator.
- **Smaller surface**: a focused set of 13 tools and 12 built-in slash commands instead of dozens.

## Verification habit

Anyone reviewing this repo can check the claim mechanically: there is no TypeScript in the tree, no
strings from the reference archive, and every prompt line in `src/prompt.rs` is in this repository's
own voice. `CLEAN-ROOM.md` (this file) is the list of behaviours to compare against if in doubt.
