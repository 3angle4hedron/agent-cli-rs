# claude-code-rs 0.2.0

Adds an ACP (Agent Client Protocol) server mode so Hermes and other ACP clients can run on this
clean-room Rust CLI, plus the `fable` model alias.

**Clean-room:** original Rust, no Claude Code source, prompt text, strings or assets. Claude Code
is an Anthropic product; this project is independent and not affiliated with Anthropic.

## New in 0.2.0

```sh
claude-code-rs acp                       # ACP server over stdio (newline JSON-RPC 2.0)
claude-code-rs acp --model haiku --permission-mode acceptEdits --max-turns 8
```

- `initialize` -> protocol version 1, agent capabilities, agent info.
- `session/new` -> `{sessionId, configOptions, models}` advertising `sonnet`, `opus`, `haiku`, `fable`.
- `session/prompt` -> streams `session/update` notifications (`agent_message_chunk`,
  `agent_thought_chunk`, `tool_call`, `tool_call_update`) and returns `{stopReason}` (`end_turn`,
  `max_turn_requests`, `cancelled`). Drives the normal agent loop: same tools, permissions, hooks,
  memory/commands/agents/skills and JSONL transcripts.
- `session/cancel` -> cancel flag; the turn stops at the next model/tool step.
- `session/set_config_option` / `session/set_model` -> per-session model change.
- Per-`sessionId` conversation, cwd, tool state and transcript. `Ask` permission decisions
  auto-allow in ACP sessions; deny rules and plan mode still deny.
- `fable` alias -> `claude-fable-5-2`.
- Hermes provider plugin at `~/.hermes/plugins/model-providers/claude-code-rs/` (slug
  `claude-code-rs`, alias `claude-code-rs-cli`, `auth_type: external_process`, `acp://claude-code-rs`,
  `/home/hunter/.local/bin/claude-code-rs acp`, env `CLAUDE_CODE_RS_COMMAND` /
  `CLAUDE_CODE_RS_ARGS`) - uses the existing Claude Code login.
- Tests: `tests/acp.rs` spawns the binary and speaks the protocol against the local mock server
  (initialize, session/new, model selection, tool loop, deny rule, cancel, session isolation).

## Existing CLI (from 0.1.0)

```sh
claude-code-rs                         # REPL
claude-code-rs -p "fix the tests"      # one-shot text
claude-code-rs -p "..." --output-format json
claude-code-rs --model opus --permission-mode acceptEdits
claude-code-rs --resume <id> | --continue
claude-code-rs --cwd DIR --max-turns 10 -p "..."
```

Tools Read, Write, Edit, MultiEdit, Bash, Glob, Grep, LS, TodoWrite/TodoRead, Task subagent,
WebFetch, Skill; permission modes and allow/deny rules; `PreToolUse`/`PostToolUse`/`Notification`
hooks; `~/.claude` settings, `CLAUDE.md` hierarchy, custom commands, agents, skills; JSONL
transcripts under `~/.claude-code-rs`; labelled cost estimate; bundled mock server and demo.

## Install

```sh
sh install.sh            # builds with cargo, installs ~/.local/bin/claude-code-rs
```

or `cargo install --path . --locked`, or the prebuilt Linux x86_64 release asset checked against
`SHA256SUMS.txt`.

## Verified in this release

- `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  `cargo test --locked`, rustdoc `-D warnings`, release build `--locked`, `sh -n install.sh`,
  `sh -n examples/demo.sh`.
- ACP integration tests over stdio against the mock Messages API.
- Live ACP handshake through Hermes' own `ACPClient` (list_models + session/prompt with a tool
  call).

## Not in 0.2.0

Streaming SSE, OAuth token refresh, WebSearch, MCP/LSP, notebook editing, extended thinking,
multi-agent teams, plugins, IDE bridge, Windows.
