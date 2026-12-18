# Parity — Claude Code features vs claude-code-rs

Clean-room, independent Rust implementation. "Deferred" means not built yet, not broken.

## Done

| Feature | Where |
| --- | --- |
| Interactive REPL, one-shot `-p`, `--output-format text\|json` | `src/repl.rs`, `src/cli.rs` |
| Anthropic Messages API, **streaming SSE** (text / thinking / tool-input deltas) | `src/api.rs`, `src/sse.rs` |
| Prompt caching breakpoints (system, tools, messages) | `src/api.rs`, `src/prompt.rs` |
| Credentials: `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` / `~/.claude/.credentials.json` + **OAuth refresh**, saved back 0600 | `src/oauth.rs` |
| Model aliases `sonnet` / `opus` / `haiku` / `fable` | `src/api.rs` |
| Tools: Read, Write, Edit, MultiEdit, Bash, Glob, Grep, LS, TodoWrite, Task, WebFetch, WebSearch, Skill, TaskList, TaskOutput | `src/tools.rs`, `src/background.rs` |
| Background tasks (`run_in_background`, wait, output) | `src/background.rs` |
| Permission modes `default` / `plan` / `acceptEdits` / `bypassPermissions`, allow/deny rules, ask flow | `src/permission.rs` |
| Hooks: PreToolUse / PostToolUse / Notification | `src/hooks.rs` |
| `settings.json` (user + project), CLAUDE.md hierarchy + `@imports` | `src/config.rs`, `src/memory.rs` |
| Slash commands from `~/.claude/commands/*.md` + `.claude/commands/`, frontmatter allowed-tools/model enforced | `src/commands.rs` |
| Agents (`agents/*.md`), skills (`skills/<name>/SKILL.md`) | `src/agents.rs`, `src/skills.rs` |
| Slash commands in the REPL: `/help /clear /compact /cost /doctor /resume /model /permissions /agents /skills /memory /login /config /export /diff /status /exit` | `src/repl.rs` |
| Sessions: JSONL transcripts under `~/.claude-code-rs/projects/<cwd>/`, `--resume`, `--continue`, `/export` markdown | `src/session.rs`, `src/agent.rs` |
| Cost estimate (tokens in/out, cache read/write, price table) | `src/cost.rs` |
| **MCP client over stdio** — `.mcp.json` / settings `mcpServers`, `mcp__server__tool` names, permission rules, tool errors as tool results | `src/mcp.rs` |
| ACP server mode `claude-code-rs acp` (Hermes provider) incl. `mcpServers` pass-through | `src/acp.rs` |
| Extended thinking (`--thinking <budget>`) | `src/api.rs`, `src/agent.rs` |
| Output styles (built-in + custom, `--output-style`) | `src/output_style.rs` |
| Cross-platform check: `cargo check --target x86_64-pc-windows-gnu` passes | CI |

## Partial

| Feature | State |
| --- | --- |
| WebSearch | needs `TAVILY_API_KEY` or `BRAVE_SEARCH_API_KEY` (URL overridable with `CLAUDE_CODE_RS_WEBSEARCH_URL`); no key = clear message, no request |
| `session/cancel` in ACP | cooperative between model/tool steps (an in-flight HTTP request finishes first) |
| Team/subagent Task tool | depth-limited nested loop + background tasks; no multi-agent teams/worktrees |

## Deferred

| Feature | Why |
| --- | --- |
| MCP server mode (exposing our own tools) | only the client side exists |
| LSP diagnostics | — |
| Notebook editing | — |
| IDE bridge / VS Code extension | — |
| Plugin marketplace / installing plugins | — |
| Multiple concurrent prompts per ACP session | one prompt at a time per session |
| `session/load` (ACP), client `fs/read_text_file` / `terminal` requests | tools touch files in-process |
| Windows / macOS prebuilt release artifacts | Windows target compiles (`x86_64-pc-windows-gnu` check in CI); releases are Linux for now |
| /login browser flow | `/login` reports credential state and the login hint |
