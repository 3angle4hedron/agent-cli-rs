# claude-code-rs 0.1.0

First release: a clean-room, MIT-licensed Rust agentic coding CLI with a REPL and a headless
`--print` mode.

## What it is

One Rust binary that speaks the Anthropic Messages API, runs a tool loop with Claude Code-style
tools, enforces permission modes and allow/deny rules, runs command hooks, reads the usual
`~/.claude` configuration (settings, `CLAUDE.md`, commands, agents, skills) and keeps its own
session transcripts under `~/.claude-code-rs`.

**Clean-room:** original Rust, no Claude Code source, prompt text, strings or assets. Claude Code
is an Anthropic product; this project is independent and not affiliated with Anthropic.

## CLI

```sh
claude-code-rs                         # REPL
claude-code-rs -p "fix the tests"      # one-shot text
claude-code-rs -p "..." --output-format json
claude-code-rs --model opus --permission-mode acceptEdits
claude-code-rs --resume <id> | --continue
claude-code-rs --cwd DIR --max-turns 10 -p "..."
```

Flags: `-p/--print`, `--model`, `--permission-mode default|plan|acceptEdits|bypassPermissions`,
`--resume <id>`, `--continue`, `--cwd`, `--max-turns`, `--output-format text|json`, `--help`,
`--version`.

## Features

- Messages API over HTTPS (non-streaming), prompt caching, API key / bearer / Claude Code OAuth
  credential file, model aliases.
- Tools: Read, Write, Edit, MultiEdit, Bash, Glob, Grep, LS, TodoWrite, TodoRead, Task subagent,
  WebFetch, Skill; parallel read-only calls.
- Permissions: modes + `allow`/`deny` rules (`Bash(git:*)`, `Read(~/x)`, `WebFetch(domain:...)`),
  interactive ask, non-interactive denial with a hint.
- Hooks: `PreToolUse`, `PostToolUse`, `Notification`; JSON on stdin; exit 2 blocks.
- Config: settings merge, `CLAUDE.md` hierarchy + `@imports`, custom slash commands, agents,
  skills.
- Sessions: JSONL transcripts under `~/.claude-code-rs`, `--resume`, `--continue`, `/resume`,
  `/compact`, `/clear`; cost estimate with an explicit label.
- REPL: `/help`, `/clear`, `/compact`, `/cost`, `/doctor`, `/resume`, `/model`, `/permissions`,
  `/agents`, `/skills`, `/memory`, `/exit`.

## Install

```sh
sh install.sh            # builds with cargo, installs ~/.local/bin/claude-code-rs
```

or `cargo install --path . --locked`, or the prebuilt Linux x86_64 release asset checked against
`SHA256SUMS.txt`.

## Verified in this release

- `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  `cargo test --locked` (65 unit + 20 integration + 1 doctest), rustdoc `-D warnings`, release
  build `--locked`, `sh -n install.sh`, `sh -n examples/demo.sh`.
- `sh examples/demo.sh`: full tool loop (Read + Bash) against the local scripted mock server,
  transcript written under `~/.claude-code-rs`, REPL slash commands.
- `install.sh` installs the release binary to `~/.local/bin/claude-code-rs`.

## Not in 0.1.0

Streaming SSE, OAuth token refresh, WebSearch, MCP, LSP, notebook editing, extended thinking,
multi-agent teams, plugins, IDE bridge, Windows.
