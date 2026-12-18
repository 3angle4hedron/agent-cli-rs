# Security

## What the tool sends

Only to the Messages API base URL in use (`https://api.anthropic.com` by default, or
`CLAUDE_CODE_RS_BASE_URL` / `ANTHROPIC_BASE_URL` when set):

- The model id, the system prompt (which includes the working directory, platform, date, loaded
  `CLAUDE.md` text, skill names/descriptions and agent names/descriptions), the conversation
  history and the tool definitions.
- Nothing else. No telemetry, no analytics, no update check, no crash reporting. Transcripts stay
  on disk under `~/.claude-code-rs`.

`WebFetch` (only when the model calls the tool and permission allows it) makes a GET request to the
URL the model supplied; only `http://` and `https://` are accepted, so `file://` and other schemes
are refused. `Bash` runs shell commands in the working directory — that is its job and why it is
permission-gated.

## What it reads

| Path | Use |
|---|---|
| `~/.claude/settings.json`, `<cwd>/.claude/settings.json` | Settings (model, permission rules, hooks). |
| `~/.claude/CLAUDE.md`, `CLAUDE.md` / `.claude/CLAUDE.md` / `CLAUDE.local.md` on the path from `/` to the cwd | Memory, including `@import`ed files. |
| `~/.claude/commands/**/*.md`, `<cwd>/.claude/commands/**/*.md` | Custom slash commands. |
| `~/.claude/agents/**/*.md`, `<cwd>/.claude/agents/**/*.md` | Subagent definitions. |
| `~/.claude/skills/*/SKILL.md`, `<cwd>/.claude/skills/*/SKILL.md` | Skill instructions. |
| `~/.claude/.credentials.json` | OAuth access token and expiry (override dir with `CLAUDE_CONFIG_DIR`). |
| `~/.claude-code-rs/projects/**/*.jsonl` | Transcripts to resume. |

File tools (`Read`, `Write`, `Edit`, `MultiEdit`, `Glob`, `Grep`, `LS`) accept any path the model
supplies; only the permission rules and modes limit them. `Read` refuses files above 10 MB and
binary files; `Grep` skips files above 5 MB and binary files.

## What it writes

| Path | When |
|---|---|
| `~/.claude-code-rs/projects/<encoded cwd>/<session-id>.jsonl` | First logged message of a session, then append per message/compaction. Override root with `CLAUDE_CODE_RS_HOME`. |
| Files chosen by the model through `Write`, `Edit`, `MultiEdit`, or by `Bash` | Only after the permission check (and `PreToolUse` hooks) allows the call. |

It never writes under `~/.claude` and never modifies settings, memory, commands, agents or skills.

## What it runs

- `Bash` tool commands: `/bin/bash -c <command>` in the working directory with stdin closed, output
  captured, 120 s default timeout (clamped 1 s .. 600 s); the child is killed on timeout.
- Hook commands from `settings.json` (`PreToolUse`, `PostToolUse`, `Notification`): `sh -c
  <command>` with the JSON payload on stdin, `CLAUDE_PROJECT_DIR` set, 60 s default timeout, child
  killed on timeout. Hooks are arbitrary commands from a config file the user controls; the tool
  does not sandbox them.
- No other process is spawned. No shell is used for file tools.

## Credentials and secrets

- Resolved from `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, or `~/.claude/.credentials.json`
  (`claudeAiOauth.accessToken`). Secrets are never printed: `Credential`'s `Debug` impl redacts the
  value, `/doctor` prints only source and expiry, and transcripts do not record credentials.
- The OAuth token is read from the existing Claude Code login file and sent as a bearer token; the
  tool does not write that file and does not refresh the token.
- Error messages from the API include the provider's `error.message`; review before sharing logs.
- Transcripts contain prompts, tool inputs and tool results. Treat them as sensitive as the work
  itself and keep `~/.claude-code-rs` private (default file mode from your umask).

## Permissions model

- Deny rules always win, including in `bypassPermissions`.
- `plan` is read-only; `acceptEdits` auto-approves file edits but asks for shell; `default` asks for
  edits and shell; `bypassPermissions` allows everything not denied.
- Non-interactive sessions (`--print`, piped stdin) never prompt: an `Ask` becomes a denial with a
  tool result that explains how to allow it.
- `PreToolUse` hooks can block any call; an allow rule cannot override a hook block.

## Limitations

- `Task` subagents inherit the parent's permission mode and rules and cannot ask; their inner calls
  are checked against the same rules.
- A model-initiated `Bash` command under `bypassPermissions` (or an allow rule like `Bash(*)`) has
  the full rights of the user running the CLI. Only use those modes in a directory you trust.
- The mock server (`src/mock.rs`, `examples/mock_server.rs`) binds `127.0.0.1` only and is for tests
  and demos; do not expose it.

## Reporting

Open a private security advisory on the repository, or an issue without exploit details. Include
the version (`claude-code-rs --version`), the command, and the observed vs expected behaviour.
