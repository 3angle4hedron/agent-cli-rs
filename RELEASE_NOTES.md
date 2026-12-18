# claude-code-rs 0.3.0

Phase 2 of the clean-room Rust Claude Code-style CLI: streaming, OAuth refresh, an MCP client,
more tools, output styles and extended thinking.

**Clean-room:** original Rust, no Claude Code source, prompt text, strings or assets. Claude Code
is an Anthropic product; this project is independent and not affiliated with Anthropic.

## New in 0.3.0

- Streaming SSE from the Messages API: text, thinking and tool-input deltas arrive as they are
  produced (REPL and ACP `agent_message_chunk`); usage comes from `message_start` / `message_delta`.
- OAuth refresh for `~/.claude/.credentials.json` (refresh token, written back 0600).
- MCP client over stdio: `mcpServers` from `.mcp.json` / `settings.json`, tools exposed as
  `mcp__<server>__<tool>`, permission rules honoured, ACP passes `mcpServers` through.
- WebFetch, WebSearch (Tavily / Brave), background tasks, Skill tool.
- `--thinking <budget>` (extended thinking) and `--output-style <name>` (default, explanatory,
  concise, custom from settings).
- `/login`, `/config`, `/export`, `/diff`, `/status`; custom-command `allowed-tools` / `model`
  frontmatter enforced.
- Windows target compiles (CI check x86_64-pc-windows-gnu); see PARITY.md for what is deferred.

## Upgrade

```sh
git pull && ./install.sh
claude-code-rs --version   # 0.3.0
```
