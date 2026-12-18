---
name: claude-code-rs
description: "Use when you need a headless coding agent loop, ACP agent server, or Claude Code-style terminal agent. Run claude-code-rs."
version: 0.2.0
author: claude-code-rs contributors
license: MIT
metadata:
  hermes:
    tags: [agent, cli, claude-code, rust, tools, permissions, sessions, acp, hermes-provider]
---

# claude-code-rs

A clean-room, MIT-licensed Rust agentic coding CLI: interactive REPL, `-p/--print` headless mode and
an ACP (Agent Client Protocol) server (`claude-code-rs acp`), Anthropic Messages API with prompt
caching, the usual file/shell/search tools, permission modes + rules, command hooks, `CLAUDE.md`
memory, custom commands/agents/skills and JSONL sessions under `~/.claude-code-rs`. The ACP mode is
also registered as the Hermes CLI provider `claude-code-rs` (alias `claude-code-rs-cli`).

## When to use

- You want a one-shot agentic coding loop from a script: `claude-code-rs -p "..." --output-format json`.
- You want an interactive terminal agent in the current repo with permissions and hooks.
- You want Claude Code-style config (`~/.claude/settings.json`, `CLAUDE.md`, `.claude/commands`,
  `.claude/agents`, `.claude/skills`) honoured by a Rust binary.
- You need a local, offline way to test a tool loop: `examples/demo.sh` and the bundled mock server.
- You want Hermes (OG Hermes or Rust Hermes) to use our own Rust Claude Code CLI as an agent
  backend: provider slug `claude-code-rs`, plugin at
  `~/.hermes/plugins/model-providers/claude-code-rs/`.

## Install and check

```sh
sh install.sh                     # ~/.local/bin/claude-code-rs
claude-code-rs --version
printf '/doctor\n/exit\n' | claude-code-rs
```

## Headless usage

```sh
claude-code-rs -p "fix the failing test" --permission-mode acceptEdits --output-format json
claude-code-rs --cwd /path/to/repo --model sonnet --max-turns 10 -p "review the error handling"
echo "summarise this diff" | claude-code-rs -p
claude-code-rs --resume <session-id> -p "continue"
claude-code-rs --continue -p "next step"
```

- Exit code 0 = done, 1 = error or the max-turns cap stopped the run (`subtype: error_max_turns`).
- JSON stdout: `type=result`, `subtype`, `session_id`, `result`, `num_turns`, `tool_calls`,
  `usage`, `total_cost_usd_estimate`, `cost_note`, `transcript`. Progress goes to stderr.
- Non-interactive runs never prompt: an `Ask` permission decision becomes a denial. Use
  `--permission-mode acceptEdits` or `bypassPermissions`, or allow rules in settings.
- Credentials: `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, or the Claude Code login at
  `~/.claude/.credentials.json`. Point at another endpoint with `CLAUDE_CODE_RS_BASE_URL`.

## ACP server (Hermes provider)

```sh
claude-code-rs acp                         # newline JSON-RPC 2.0 over stdin/stdout
claude-code-rs acp --model haiku --permission-mode acceptEdits --max-turns 8
```

- Methods: `initialize`, `session/new` (`{cwd, mcpServers}` → `{sessionId, configOptions, models}`),
  `session/prompt` (streams `session/update`: `agent_message_chunk`, `agent_thought_chunk`,
  `tool_call`, `tool_call_update`; returns `{stopReason: end_turn|max_turn_requests|cancelled}`),
  `session/cancel`, `session/set_config_option` (`configId: "model"`, `value`), `session/set_model`
  (`modelId`). Models advertised: `sonnet`, `opus`, `haiku`, `fable`.
- One prompt at a time per `sessionId`; each session keeps its own cwd, history, tool state and
  transcript. ACP `Ask` permissions auto-allow (deny rules and plan mode still deny); stdin is the
  protocol, so nothing prompts. File access uses the in-process tools (no client fs requests).
- In Hermes: pick provider `claude-code-rs` (or `claude-code-rs-cli`), model `sonnet`/`opus`/
  `haiku`/`fable`. It reads the same Claude Code login (`~/.claude/.credentials.json`) or
  `ANTHROPIC_API_KEY`. Override the binary with `CLAUDE_CODE_RS_COMMAND` and args with
  `CLAUDE_CODE_RS_ARGS`.
- After adding or changing the provider plugin, a running Hermes gateway must restart (or rescan
  plugins) before `model.options` sees it; a fresh `hermes` process picks it up immediately.
- Tests: `cargo test --locked --test acp` drives the real binary over stdio against the mock server.

## REPL

```text
claude-code-rs
> read src/main.rs and explain the entry point
> /cost
> /compact
> /resume <id>
> /model haiku
> /exit
```

Built-ins: `/help /clear /compact /cost /doctor /resume /model /permissions /agents /skills /memory
/exit`. Custom commands from `~/.claude/commands/*.md` and `.claude/commands/*.md` run by name
(`/fix the tests`); skills from `.claude/skills/<name>/SKILL.md` run as `/<name>`.

## Permissions and hooks (settings.json)

```json
{
  "model": "sonnet",
  "permissions": {
    "defaultMode": "default",
    "allow": ["Bash(git:*)", "Read(~/notes/*)"],
    "deny": ["Bash(rm:*)", "Write(/etc/**)"]
  },
  "hooks": {
    "PreToolUse": [
      {"matcher": "Bash|Write", "hooks": [{"type": "command", "command": "./.claude/guard.sh", "timeout": 10}]}
    ]
  }
}
```

- Modes: `default`, `plan` (read-only), `acceptEdits`, `bypassPermissions`.
- Rule order: deny → allow → mode. Deny wins everywhere.
- Hook stdin is JSON (`hook_event_name`, `tool_name`, `session_id`, `tool_input`, `cwd`,
  `permission_mode`; `PostToolUse` adds `tool_response`). Exit 2 blocks and stderr is the reason.

## Sessions and cost

- Transcripts: `~/.claude-code-rs/projects/<encoded cwd>/<session-id>.jsonl` (never `~/.claude`).
- Model aliases: `sonnet` → `claude-sonnet-5-5`, `opus` → `claude-opus-5-5`, `haiku` →
  `claude-haiku-5-5`, `fable` → `claude-fable-5-2`; any other id passes through.
- `/cost`, the print footer and the JSON field give tokens and an USD **estimate** from a list-price
  table; treat it as an estimate, not a bill.

## Testing a tool loop offline

```sh
sh examples/demo.sh            # builds binary + mock server, runs Read + Bash, prints JSON result
cargo test --locked            # unit + integration against the local mock server
```

To script your own: write a JSON array of Messages API responses, run
`cargo run --example mock_server -- --script script.json --port 0 --ready-file url.txt`, then set
`CLAUDE_CODE_RS_BASE_URL=$(cat url.txt)` and any `ANTHROPIC_API_KEY`.

## Rules

- Clean-room: never copy Claude Code source, prompt text, strings or assets into anything you build
  with this tool. "Claude Code" is an Anthropic product; `claude-code-rs` is independent, MIT.
- Under `bypassPermissions` or a `Bash(*)` allow rule the model can run anything as you; use those
  only in a directory you trust.
