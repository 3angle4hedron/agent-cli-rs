# claude-code-rs manual

Clean-room, original MIT Rust. The leaked Claude Code source archive was read as reference only for
behaviour and file formats; no code, prompt text, strings or assets from it are here. Claude Code is
an Anthropic product and trademark; this project is independent.

## Running

| Invocation | Result |
|---|---|
| `claude-code-rs` | REPL in the current directory. |
| `claude-code-rs -p "PROMPT"` | One-shot; answer on stdout, progress on stderr, exit. |
| `claude-code-rs -p` with piped stdin | One-shot using stdin as the prompt. |
| `claude-code-rs "PROMPT"` (terminal) | Sends the prompt first, then enters the REPL. |
| `claude-code-rs` with piped stdin | Reads stdin lines as REPL input (slash commands work). |
| `claude-code-rs --help`, `--version` | clap help; `claude-code-rs 0.1.0`. |

### Flags

| Flag | Values | Default | Notes |
|---|---|---|---|
| `-p`, `--print` | flag | off | One-shot mode. Requires a prompt (argument or stdin). |
| `--model` | alias or id | `settings.model` else `claude-sonnet-5-5` | Aliases: `sonnet`, `opus`, `haiku`. |
| `--permission-mode` | `default`, `plan`, `acceptEdits`, `bypassPermissions` | `settings.permissions.defaultMode` else `default` | Unknown value is a usage error. |
| `--resume` | session id, unique prefix, or `.jsonl` path | – | Loads messages and appends to the same transcript. |
| `--continue` | flag | off | Newest session for this working directory; starts a new one if none. |
| `--cwd` | directory | current directory | Canonicalised; must exist. |
| `--max-turns` | integer ≥ 1 | 50 | Model calls per user turn; `0` is clamped to 1. Exit code 1 and `subtype: error_max_turns` when hit. |
| `--output-format` | `text`, `json` | `text` | Print mode only. |
| `--help`, `--version` | | | |

`--resume` and `--continue` are mutually exclusive in effect: `--resume` wins.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Turn completed (or REPL exited normally). |
| 1 | Error: no credentials, API error, bad arguments at runtime, missing prompt for `--print`, or the max-turns cap stopped a print-mode run. |

## Model client

- Endpoint: `<base>/v1/messages`, `POST`, `content-type: application/json`, `anthropic-version:
  2023-06-01`, `user-agent: claude-code-rs/<version>`.
- Auth: `x-api-key: <ANTHROPIC_API_KEY>`; else `authorization: Bearer <ANTHROPIC_AUTH_TOKEN or
  claudeAiOauth.accessToken>` plus `anthropic-beta: oauth-2025-04-20`.
- Base URL: `CLAUDE_CODE_RS_BASE_URL`, then `ANTHROPIC_BASE_URL`, then `https://api.anthropic.com`.
- Request body: `model`, `max_tokens` (8192), `system` as a one-block text array, `messages`,
  `tools` (omitted when empty). No `stream` field.
- Prompt cache: when caching is on (always for agent turns) the system block, the last tool entry
  and the last block of the last message carry `cache_control: {"type":"ephemeral"}`. Three
  breakpoints per request, recomputed every call.
- Message serialization drops `thinking` blocks and empty text blocks; an assistant message that
  becomes empty is skipped; an empty user message becomes `(empty)`.
- Retries: two retries with 400 ms / 800 ms sleeps on HTTP 429, 500, 502, 503, 529. Other statuses
  fail immediately. A 401/403 is reported as an authentication failure with a hint (OAuth tokens may
  have expired — refresh by running `claude`, or set `ANTHROPIC_API_KEY`).
- Error bodies: `{"error":{"message": ...}}` is extracted; otherwise the first 160 characters of the
  body are shown. Transport errors are reported as `network error: ...`.
- Timeouts: 30 s connect, 600 s per request.

## Credentials

Resolution order:

1. `ANTHROPIC_API_KEY` → `x-api-key`.
2. `ANTHROPIC_AUTH_TOKEN` → bearer + OAuth beta header.
3. `<config dir>/.credentials.json` → `claudeAiOauth.accessToken` (or `accessToken` /
   `access_token`), bearer + OAuth beta header; `expiresAt` (ms epoch) is reported by
   `/doctor` and marks an expired token, which is still sent so the API's 401 explains the problem.

`<config dir>` is `CLAUDE_CONFIG_DIR` or `~/.claude`. Secrets are never printed; `Credential`'s
`Debug` output is redacted.

## Tools

| Tool | Arguments | Behaviour |
|---|---|---|
| `Read` | `file_path`, `offset`, `limit` | Refuses directories, files over 10 MB and binary files (NUL byte). Output `{:>6}→line`. Offset is 1-based; past the end is an error. Truncation note shows the range and total. Records the file as read. Empty file → "is empty". |
| `Write` | `file_path`, `content` | Existing file must be in the session's read set; directories are refused; parents are created. Reports bytes written. Adds the file to the read set. |
| `Edit` | `file_path`, `old_string`, `new_string`, `replace_all` | Requires the file to be read in this session. Errors: empty `old_string`, identical strings, not found, multiple matches without `replace_all`. |
| `MultiEdit` | `file_path`, `edits` (`old_string`, `new_string`, `replace_all`) | All edits applied in order to the in-memory text, then one write. Any failure writes nothing. |
| `Bash` | `command`, `timeout` (ms), `description` | `/bin/bash -c` in the working directory (or `cmd /C` on Windows). Default 120 000 ms, clamped to 1 000..600 000. Exit code, stdout and stderr combined; 30 000-character cap; empty output → `(no output)`. Non-zero exit sets `is_error`. Timeout kills the child and reports how long it waited. |
| `Glob` | `pattern`, `path` | Skips `.git`, `node_modules`, `target`, `.hg`, `.svn`. Relative patterns walk `path` or the cwd; absolute/`~` patterns walk from their static prefix. `*` does not cross `/`, `**` does. At most 200 results, sorted. |
| `Grep` | `pattern`, `path`, `glob`, `ignore_case` | Rust `regex`; `ignore_case` prefixes `(?i)`. Skips binary files and files over 5 MB, same ignored directories. `glob` matches the relative path or the filename. `path:line:text`; file paths are relative to `path`. At most 200 rows. |
| `LS` | `path` | Sorted entries; directories end with `/`. |
| `TodoWrite` | `todos` (`content`, `status`, `activeForm`) | Status must be `pending`, `in_progress` or `completed`. Returns a `[ ]` / `[~]` / `[x]` checklist and counts. |
| `TodoRead` | – | Renders the current list or "No todos." |
| `Task` | `description`, `prompt`, `subagent_type` | Subagent (see below). |
| `WebFetch` | `url`, `prompt` | http/https only; 15 s connect, 45 s total; HTML reduced to text (scripts/styles removed, tags to spaces, basic entities decoded, blank lines collapsed); 30 000-character cap. |
| `Skill` | `name` | Returns `Skill '<name>' ... instructions:` + body; unknown name lists what is available. |

Paths accept `~`, `~/x`, absolute, or relative to the working directory; `..` segments are
normalised.

### Parallel execution

Within one assistant message, read-only calls (Read, Glob, Grep, LS, TodoWrite, TodoRead, WebFetch,
Skill) that passed permission and `PreToolUse` run together on scoped threads. Edits, Bash, MultiEdit
and Task run sequentially in call order. `PostToolUse` hooks and progress lines are emitted in call
order afterwards. Parallel threads each use a private copy of the read set which is merged back.

### Subagents (`Task`)

- `subagent_type` selects an agent from the loaded agent definitions (case-insensitive). Unknown
  name → error listing the available agents.
- Runtime clone: `spawn_depth + 1`, non-interactive, `max_turns = clamp(parent, 1, 25)`, model from
  the agent (alias resolved) else the parent's, system prompt = subagent preamble + agent body (or
  the subagent preamble alone).
- Tools: the agent's `tools` list when present (rule specs like `Bash(git:*)` reduce to the tool
  name), otherwise all tools. `Task` is removed from the child's list at the depth limit; depth 2 is
  refused.
- The subagent runs in a fresh in-memory conversation (no transcript file) with its own `ToolState`.
- Result text: `Subagent '<label>' finished: N turn(s), M tool call(s), X input / Y output tokens.`
  followed by the final text; a hit turn cap is noted.

## Permissions

Evaluation for each call, in order:

1. Any matching **deny** rule → `Permission denied: denied by permission rule <rule>`.
2. Any matching **allow** rule → allow.
3. Mode default:

| Mode | Read-only tools | Write/Edit/MultiEdit | Bash and other tools |
|---|---|---|---|
| `default` | allow | ask | ask |
| `plan` | allow | deny ("plan mode is read-only") | deny |
| `acceptEdits` | allow | allow | ask |
| `bypassPermissions` | allow | allow | allow |

"Other tools" means any tool not listed above; `Task` is read-only and its inner calls are checked
again inside the subagent.

- **Rule syntax**: `Tool`, `Tool(spec)`. Bash: spec ending in `:*` is a prefix match on the command
  (`git` matches `git`, `git status`, `git:...`, not `gitk`); any other spec is an exact command.
  File tools: `~` expansion, relative to cwd, glob support; a spec without glob characters matches
  the path and everything under it. WebFetch: `domain:host` or plain host, matching subdomains.
- **Ask**: only when the session is interactive (REPL with a terminal). The prompt is
  `Allow Tool(target)? [y/N]` on stderr; `y`/`yes` allows. Without a terminal the call is denied with
  a tool result explaining that a rule or `--permission-mode acceptEdits|bypassPermissions` is needed.
- Unparseable rules are skipped and listed by `/doctor`.

## Hooks

Events: `PreToolUse`, `PostToolUse`, `Notification`. Settings shape:

```json
{"hooks": {"PreToolUse": [{"matcher": "Bash|Write", "hooks": [{"type": "command", "command": "...", "timeout": 10}]}]}}
```

- `type` empty or `command` runs `sh -c <command>` (Windows `cmd /C`) in the working directory.
- `matcher`: regex over the tool name. Empty/absent/`*` matches every tool. Non-tool events run only
  hooks without a matcher (or with an empty one).
- `timeout`: seconds, default 60. On timeout the process is killed and a warning is recorded.
- stdin: one JSON object.
  - `PreToolUse`: `hook_event_name`, `tool_name`, `session_id`, `tool_input`, `cwd`,
    `permission_mode`.
  - `PostToolUse`: the same plus `tool_response: {content, is_error}` (content truncated to 20 000
    chars).
  - `Notification`: `hook_event_name`, `message`, `session_id`.
- Environment: `CLAUDE_PROJECT_DIR` = working directory, `CLAUDE_CODE_RS_HOOK_EVENT`.
- Exit codes: `0` allow (stdout becomes a note; for `PostToolUse` stdout is appended to the tool
  result as `[PostToolUse hook output]`); `2` block — stderr (or "blocked by hook (exit 2)") is the
  reason shown to the model; anything else is a non-blocking warning note.
- stdout JSON: `{"decision":"block","reason":"..."}` or
  `{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"..."}}` blocks.
- A blocked `PreToolUse` call never executes; a blocked `PostToolUse` replaces the result with
  `Blocked by PostToolUse hook: ...` (error). Notification hooks fire after a REPL turn completes.

## Configuration files

### `settings.json`

Global `<config dir>/settings.json` and project `<cwd>/.claude/settings.json`, merged:

- `model`: project wins over global.
- `permissions.defaultMode`: project wins over global.
- `permissions.allow`, `permissions.deny`, `permissions.additionalDirectories`: concatenated, global
  first. `additionalDirectories` is read but rules are matched as written.
- `hooks`: matcher lists for the same event are joined (global first).
- Unknown top-level keys are kept in `Settings.extra` (ignored). They are reported in
  `/doctor` only indirectly through the counts.
- Missing file = empty settings. Invalid JSON = error naming the file (print mode exits 1).

Default `model` is applied via alias resolution; default mode strings are validated (unknown value
is an error).

### `CLAUDE.md`

1. `<config dir>/CLAUDE.md` (user memory).
2. For every directory from `/` down to the working directory: `CLAUDE.md`, `.claude/CLAUDE.md`,
   `CLAUDE.local.md` when present.
3. Duplicates (same canonical path) are loaded once.

Each file is expanded for `@imports`: `@path` or `@~/path` tokens (preceded by start of line or
whitespace) referencing an existing file are replaced by
`<!-- imported from <path> -->` plus the file's text, itself expanded. Fenced code blocks are left
alone; depth is limited to 5; a cycle is not expanded twice; unresolved tokens stay as written. The
text is inserted into the system prompt under "Project memory".

### Commands

`<config dir>/commands/**/*.md` and `<cwd>/.claude/commands/**/*.md`. Name = relative path without
`.md`, `/` → `:`. Frontmatter: `description`, `argument-hint`, `allowed-tools` (comma or whitespace
list), `model`, `disable-model-invocation` (recorded; the command still expands to its body).
Expansion: `$ARGUMENTS` = full argument string; `$1`..`$9` = whitespace-separated words (missing →
empty). Project command overrides a global one of the same name. `allowed-tools` and `model` are
parsed and shown but not enforced in 0.1.0.

### Agents

`<config dir>/agents/**/*.md` and `<cwd>/.claude/agents/**/*.md`. Frontmatter `name` (default file
stem), `description`, `tools`, `model`. Body = system prompt. Project overrides global by name.

### Skills

`<config dir>/skills/<name>/SKILL.md` and `<cwd>/.claude/skills/<name>/SKILL.md` (search depth 3,
any `SKILL.md` case). Name from frontmatter or directory. Description from frontmatter. Project
overrides global. Listed in the system prompt; body loaded by the `Skill` tool.

## REPL and slash commands

Prompt `> ` on stderr, input lines on stdin. Empty line ignored. `/exit` or EOF ends the loop. A
turn prints assistant text to stdout, `● Tool(short)` / `✓ Tool ok (N chars)` / `✗ Tool failed:
...` to stderr, then a per-turn summary line with the session cost estimate.

| Command | Effect |
|---|---|
| `/help`, `/?` | Built-in list, custom commands, skills. |
| `/clear` | Clears messages, usage and read/todo state; new session id and transcript. |
| `/compact` | Compacts earlier messages (model summary via the compact prompt when a client exists, else local summary) keeping the last two; logs `compact` + kept messages. |
| `/cost` | Cumulative tokens, requests and the USD estimate with its note. |
| `/doctor` | Checks: version, home, config dir, settings (invalid rules), permission mode, memory files, commands, agents, skills, credentials/endpoint (no secret), model, sessions dir, transcript path. `[ok]` / `[!!]`. |
| `/resume [id]` | No argument: list up to 20 sessions (id, UTC time, bytes). With id/prefix: load it into the current conversation. |
| `/model [alias\|id]` | No argument: show current model and the alias table. With argument: switch (alias resolved) and remember it for the transcript. |
| `/permissions` | Mode, allow rules, deny rules, settings paths. |
| `/agents` | Agent names and descriptions. |
| `/skills` | Skill names and descriptions. |
| `/memory` | Memory file paths and loaded character count. |
| `/exit`, `/quit` | Leave the REPL. |

Anything else with a leading `/` is looked up as a custom command, then as a skill (prompt = skill
body, plus `Arguments: ...` when given); otherwise "unknown command". Custom commands and skills
also expand in `-p` mode when the prompt starts with `/`.

### Compaction

- Fewer than 3 messages → "nothing to compact yet".
- Split point: `len - 2`, moved back while the message at the split is an assistant message; the
  prefix is summarised, the tail is kept.
- Summary via the model: `COMPACT_PROMPT` as system, one user message with the plain-text transcript
  (user text, assistant text, tool call names, tool result previews; capped at the last 60 000
  chars), `max_tokens` 2048, no tools. Failure or missing credentials → local summary (message and
  tool-call counts plus the last user request).
- Transcript: `compact` record then the kept messages re-logged; replay clears the history and
  inserts `Summary of the earlier conversation (compacted locally): ...`.

## Sessions and transcripts

- Directory: `$CLAUDE_CODE_RS_HOME` or `~/.claude-code-rs`, then `projects/<encoded cwd>`. Encoding:
  ASCII alphanumeric and `_` kept, everything else → `-` (`/home/u/app` → `-home-u-app`).
- File: `<session-id>.jsonl`. Id: `YYYYMMDD-HHMMSS-<6 hex>` (UTC). Created on the first logged
  message; a `meta` record is written first.
- Records (one JSON object per line):
  - `{"type":"meta","session_id","cwd","model","version":1,"ts":<unix secs>}`
  - `{"type":"message","role":"user|assistant","content":[blocks],"usage":{...}?,"ts":...}`
  - `{"type":"compact","summary","dropped":N,"ts":...}`
- Assistant messages store the API `usage`; replay sums it.
- `--resume`/`/resume`: exact id, unique prefix in the same directory, or a path to a `.jsonl` file
  (anywhere). Ambiguous prefix lists up to five matches.
- `--continue` picks the newest file by modification time.
- Unparseable lines are skipped and counted (`LoadedSession.skipped_lines`).
- Nothing deletes or rewrites a transcript; `/clear` starts a new file.

## Cost estimate

- Price table (USD per million tokens): any model id containing `opus` → 15 in / 75 out; `sonnet` →
  3 / 15; `haiku` → 0.8 / 4. Anything else → unknown (cost 0, label says unknown).
- Cache read = 0.1 × input price; cache write = 1.25 × input price.
- Cost = (input×in + cache_write×in×1.25 + cache_read×in×0.1 + output×out) / 1 000 000.
- Every report includes `COST_NOTE`: "estimate: list prices per million tokens, cache read 0.1x,
  cache write 1.25x; not a bill".
- `/cost` and print-mode footer count all requests in the session; the JSON result uses the session
  totals too.

## JSON output shape

```json
{
  "type": "result",
  "subtype": "success | error_max_turns",
  "session_id": "...",
  "model": "claude-sonnet-5-5",
  "result": "final text",
  "num_turns": 2,
  "tool_calls": 2,
  "permission_mode": "default",
  "usage": {"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0, "requests": 0},
  "total_cost_usd_estimate": 0.0,
  "cost_note": "estimate: ...",
  "transcript": "/path/to/transcript.jsonl"
}
```

## `/doctor` reference

`/doctor` performs no network request. Credentials are reported by source and expiry only.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `no credentials found` | Set `ANTHROPIC_API_KEY`, or log in with Claude Code so `~/.claude/.credentials.json` exists. |
| `authentication failed (401)` | Wrong key, or an expired OAuth token; run `claude` to refresh, or set a key. |
| `Permission denied: ... This session is non-interactive` | Add an allow rule to settings or run with `--permission-mode acceptEdits` / `bypassPermissions`. |
| `unknown permission mode 'x'` | Check `permissions.defaultMode` in settings and the `--permission-mode` value. |
| Tool result says a file "has not been read in this session" | Call `Read` on that path first (or `Write` a new file). |
| `cannot use --cwd ...` | The directory must exist and be readable. |
