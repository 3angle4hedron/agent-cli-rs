# Changelog

## 0.3.0

- Streaming SSE responses from the Messages API (text, thinking and tool-input deltas) with a
  non-stream fallback; usage is merged from `message_start`/`message_delta`.
- OAuth refresh: an expired `~/.claude/.credentials.json` login is refreshed with its refresh
  token and written back 0600; refresh failure explains itself.
- MCP client over stdio: `.mcp.json` / `settings.json` `mcpServers`, `tools/list` → `mcp__<server>__<tool>`
  in the agent loop, `tools/call`, permission rules on MCP names, tool errors as tool results;
  ACP `session/new` passes `mcpServers` through.
- Tools: WebFetch (local HTTP), WebSearch (Tavily / Brave; `CLAUDE_CODE_RS_WEBSEARCH_URL` override),
  background tasks (`run_in_background`, TaskList/TaskOutput/wait), Skill.
- Extended thinking (`--thinking <budget>`), output styles (`--output-style`, built-in + custom).
- Slash commands `/login /config /export /diff /status` added; custom-command frontmatter
  `allowed-tools` / `model` enforced.
- Windows target compiles (`cargo check --target x86_64-pc-windows-gnu` in CI).
- `PARITY.md` — table of what is done / partial / deferred vs Claude Code.
- Tests: streaming SSE (mock stream), OAuth refresh (mock token endpoint), MCP client (mock stdio
  server `examples/mock_mcp`), WebFetch, WebSearch, frontmatter enforcement, output styles.

## 0.2.0

- ACP server mode: `claude-code-rs acp` speaks Agent Client Protocol over stdio (newline-delimited
  JSON-RPC 2.0) — `initialize`, `session/new` (advertises `sonnet`, `opus`, `haiku`, `fable` as a
  `model` config option), `session/prompt` (streams `session/update`: `agent_message_chunk`,
  `agent_thought_chunk`, `tool_call`, `tool_call_update`; returns `stopReason`), `session/cancel`
  (cancellation flag checked between model/tool steps), `session/set_config_option` and
  `session/set_model`. Per-`sessionId` cwd, settings, history, tool state and transcript; drives the
  same agent loop, tools, permissions and hooks as the CLI. `Ask` decisions auto-allow in ACP
  sessions (deny rules and plan mode still apply).
- `fable` model alias → `claude-fable-5-2` alongside `sonnet`/`opus`/`haiku`.
- ACP integration tests (`tests/acp.rs`): real binary over stdio against the scripted mock —
  initialize, session/new, model selection, tool loop, deny rule, cancellation, per-session history.
- Hermes provider plugin (`~/.hermes/plugins/model-providers/claude-code-rs/`, slug
  `claude-code-rs`, alias `claude-code-rs-cli`) and docs/skill updated for the ACP mode.

## 0.1.0

First release.

- CLI: interactive REPL and `-p/--print` one-shot mode; `--model`, `--permission-mode
  default|plan|acceptEdits|bypassPermissions`, `--resume <id>`, `--continue`, `--cwd`, `--max-turns`,
  `--output-format text|json`, `--help`, `--version`; positional prompt or piped stdin.
- Anthropic Messages API client over HTTPS (reqwest blocking + rustls, non-streaming): system
  prompt + tool schema, prompt-cache breakpoints (system, last tool, last block), retries on
  429/5xx, typed errors with auth hints. Credentials from `ANTHROPIC_API_KEY`,
  `ANTHROPIC_AUTH_TOKEN` or `~/.claude/.credentials.json` (`claudeAiOauth.accessToken`, OAuth beta
  header). Model aliases `sonnet`/`opus`/`haiku` → `claude-sonnet-5-5` / `claude-opus-5-5` /
  `claude-haiku-5-5`.
- Tools: Read (line numbers, offset/limit), Write, Edit (exact replace, ambiguity refused),
  MultiEdit, Bash (timeout, cwd, exit code), Glob, Grep, LS, TodoWrite, TodoRead, Task (subagent
  with its own context, model/tools from agent definitions, depth cap), WebFetch, Skill. Parallel
  execution of independent read-only calls.
- Permissions: modes, `allow`/`deny` rules (`Bash(git:*)`, `Read(~/x)`, `WebFetch(domain:...)`),
  deny precedence, interactive y/N ask, non-interactive denial with a hint.
- Hooks: `PreToolUse`, `PostToolUse`, `Notification` command hooks with matcher regex, JSON on
  stdin, timeout, exit code 2 blocks, JSON `decision: block` / `permissionDecision: deny`.
- Config: global + project `settings.json` merge; `CLAUDE.md` hierarchy with `@imports` (depth 5,
  cycle-safe); custom commands from `~/.claude/commands` and `.claude/commands`; agents; skills.
- REPL: `/help`, `/clear`, `/compact`, `/cost`, `/doctor`, `/resume`, `/model`, `/permissions`,
  `/agents`, `/skills`, `/memory`, `/exit`; custom commands and skills by name.
- Sessions: JSONL transcripts in `~/.claude-code-rs/projects/<encoded cwd>/<session-id>.jsonl`
  (`meta` / `message` / `compact` records), `--resume`, `--continue`, `/resume`; cost estimate with
  a built-in price table and an explicit estimate label.
- Tests: 65 unit + 20 integration + 1 doctest; integration drives the real binary against a local
  scripted `MockServer` for the full tool loop, permissions, hooks, resume, subagents and errors.
- Docs: README, ARCHITECTURE, docs/MANUAL, CLEAN-ROOM, CONTRIBUTING, SECURITY, CHANGELOG,
  RELEASE_NOTES, LICENSE (MIT).
- CI, audit and release workflows; `install.sh` with checksum-verified prebuilt fallback;
  `examples/demo.sh` and `examples/mock_server.rs`; Hermes skill `engineering/claude-code-rs`.
