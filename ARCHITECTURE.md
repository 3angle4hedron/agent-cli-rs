# Architecture

One Rust crate: a library (`claude_code_rs`) and one binary (`claude-code-rs`). Blocking I/O, no
async runtime, no daemon. The binary parses arguments, loads configuration, opens or creates a
session, then either runs one turn and exits (`--print`) or enters the REPL.

```text
main.rs ─► cli.rs ─► config.rs      settings.json (global + project, merged)
                    ├─ memory.rs    CLAUDE.md hierarchy + @imports
                    ├─ commands.rs  custom slash commands
                    ├─ agents.rs    subagent definitions
                    ├─ skills.rs    SKILL.md files
                    ├─ session.rs   SessionStore + Conversation (JSONL transcript)
                    └─ agent.rs     run_turn: model call ─► permission ─► hooks ─► tools ─► results
                          │                 │
                          │                 ├─ api.rs       Messages API client (reqwest blocking, rustls)
                          │                 ├─ permission.rs modes, rules, evaluate()
                          │                 ├─ hooks.rs     command hooks, JSON on stdin, exit 2 blocks
                          │                 ├─ tools.rs     Read/Write/Edit/MultiEdit/Bash/Glob/Grep/LS/Todo*/WebFetch/Skill
                          │                 └─ prompt.rs    original system prompt + session sections
                          └─ repl.rs     REPL, built-in slash commands, /compact driver, /resume

main.rs ─► cli.rs ─► `acp` subcommand ─► acp.rs   newline JSON-RPC server: sessions map ─► AgentRuntime/run_turn
```

`mock.rs` is a small scripted HTTP server (`MockServer`) used by the integration tests,
`examples/mock_server.rs` and `examples/demo.sh`; it is library code so all three share one
implementation.

## Modules

| File | Role |
|---|---|
| `src/types.rs` | `Role`, `Block` (Text, ToolUse, ToolResult, Thinking, optional `cache_control`), `Msg`, `Usage`, `MessagesResponse`. Serde shapes match the Messages API for the blocks we send and read. |
| `src/api.rs` | Credential resolution (`ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `~/.claude/.credentials.json`), base URL override, model alias table, `MessageRequest::body()` (system block, tool list, message list with cache breakpoints), `Client::send` with retry on 429/5xx and typed `ApiError`. Non-streaming. |
| `src/config.rs` | `Settings` (model, `permissions`, `hooks`, unknown keys kept in `extra`), `load_file`, `merge`, `load_merged`; `home_dir`, `claude_config_dir`, `session_root`. |
| `src/permission.rs` | `PermissionMode` (clap `ValueEnum` + `FromStr`), `ToolKind`, `Rule::parse` / `matches`, shell prefix matching, path expansion and glob matching, `Rules`, `evaluate` (deny → allow → mode). |
| `src/hooks.rs` | `payload`, `run_event`: matcher regex, `sh -c` with stdin JSON, poll-based timeout, exit-code handling (2 blocks), aggregated `HookOutcome`. |
| `src/frontmatter.rs` | Flat frontmatter parser shared by commands, agents and skills; `split_list`. |
| `src/memory.rs` | `memory_files` (global then ancestors top-down, three names per directory), `expand_imports` (line-based fence tracking, regex token scan, depth 5, cycle set), `collect_memory`. |
| `src/commands.rs` | Load `**/*.md` from the two command directories, namespace names with `:`, `Command::expand` for `$ARGUMENTS` / `$1`..`$9`. |
| `src/agents.rs` | Load agent markdown, frontmatter fields, `tool_names()` stripping rule specs. |
| `src/skills.rs` | Load `SKILL.md` up to depth 3, name/description from frontmatter, `find_skill`. |
| `src/session.rs` | UTC calendar helpers, `new_session_id`, `encode_cwd`, `SessionStore` (`list`, `latest`, `find`), `Record` (`meta`/`message`/`compact`), `Transcript`, `load_session` replay, `Conversation` (in-memory history + lazy transcript, `log_message`, `apply_compaction`, `reset`). |
| `src/tools.rs` | `tool_specs` / `tool_specs_filtered`, `ToolState` (read files, todos, edit count), `edit_file`, all tool implementations, `dispatch`, `short_input`, `permission_target`. |
| `src/agent.rs` | `AgentRuntime`, `Sink` (`SilentSink`, `TextSink`), `run_turn`, hook integration, parallel execution via `std::thread::scope`, `run_subagent` (Task), `compact_conversation`, `conversation_totals`, `cost_line`, `doctor_report`. |
| `src/repl.rs` | `run_repl`, `expand_slash`, all built-in slash commands. |
| `src/cli.rs` | `Args` (clap, including the `acp` subcommand), `run_with`, one-shot vs REPL decision, `print_json_result`, exit codes. |
| `src/acp.rs` | ACP server over stdio: newline-delimited JSON-RPC dispatch, `initialize`, per-session state (`session/new`, model config, conversation, tool state), `session/prompt` worker threads with `AcpSink` updates, `session/cancel` cancellation flag, `session/set_config_option` / `session/set_model`. |
| `src/mock.rs` | `MockServer` on 127.0.0.1, request recording (method, path, headers, JSON body), response scripts with optional `__status`, `text_response`, `tool_use_response`, `error_response`. |
| `src/cost.rs` | Price table, `cost_usd`, `CostTotals`, `summary_line` with the estimate note. |
| `src/prompt.rs` | Original prompts (`CORE_PROMPT`, `SUBAGENT_PROMPT`, `COMPACT_PROMPT`, `PLAN_NOTE`, `BYPASS_NOTE`) and `build(PromptParts)`. |

## One turn

1. `run_turn` appends the user message to the conversation (and to the transcript, lazily creating
   the JSONL file on the first message).
2. Loop, up to `max_turns`:
   1. Build `MessageRequest`: current model, our system prompt (`AgentRuntime::system_prompt`), the
      conversation, the tool specs (filtered by an agent's `tools` list when present), `cache: true`.
   2. `Client::send` → `MessagesResponse`. Usage is added to the conversation totals, the assistant
      message is logged with its usage, and text blocks are reported to the sink.
   3. Collect `tool_use` blocks. None → return `StopReason::Complete` with the last text.
   4. For each call, in order: `permission_target` → `permission::evaluate`. `Deny` becomes an error
      tool result. `Ask` prompts on a terminal, otherwise becomes an error tool result with a hint.
      `Allow` runs `PreToolUse` hooks; a block becomes an error tool result.
   5. Runnable calls are split: read-only tools other than `Task` run in parallel with
      `std::thread::scope` (each thread gets its own `ToolState` with a copy of `read_files`; the
      read set is merged back); edits, Bash, TodoWrite and Task run sequentially in call order.
      `PostToolUse` hooks run after each call in order and can block or add output.
   6. All results become one user message of `tool_result` blocks; continue the loop.
3. Transcript logging failures are reported as notes but never abort the turn.

## Subagents

`Task` clones the runtime: `spawn_depth + 1`, `interactive = false`, `max_turns` =
`min(parent, 25)`, model and system prompt from the agent definition when `subagent_type`
matches, tools restricted to the agent's `tools` list (or all tools minus `Task` once the depth
limit is reached). The subagent runs in a fresh `Conversation::ephemeral()` (no transcript) and
returns its final text plus token counts as the tool result. Depth 2 cannot spawn again.

## Design decisions

- **Non-streaming.** One request per model call, simpler retry and error handling. `stream` is
  never sent. Streaming is listed as deferred.
- **Our own state directory.** Transcripts and anything else this tool writes live under
  `~/.claude-code-rs`, never under `~/.claude`. `~/.claude` is read-only input (settings, memory,
  commands, agents, skills, credentials).
- **Lazy transcripts.** A session file is created on the first logged message, so `--help`, the
  REPL's local commands and a failed credential check leave nothing on disk.
- **Rebuilt cache markers.** Breakpoints are applied while serializing each request (system, last
  tool, last block of the last message) and never stored in the transcript, so they cannot leak
  into later requests or grow beyond the API limit.
- **Read-before-write.** `ToolState.read_files` enforces that an existing file is read in the
  session before `Write`/`Edit`/`MultiEdit` touches it. Files created by `Write` count as read.
- **Compaction replays exactly.** A `compact` record clears the history on load; the kept tail is
  re-logged after it, so `--resume` reproduces the compacted conversation.
- **Blocking HTTP with rustls.** `reqwest` with `default-features = false` and `rustls-tls`; no
  OpenSSL system dependency. Retries only on 429/500/502/503/529 (twice, short backoff).
- **No shell for file tools.** Read/Write/Edit/Glob/Grep/LS are pure Rust; Bash is the only tool
  that runs a shell and it is always permission-checked.

## Extending

- **New tool**: add a spec in `tool_specs()`, a handler in `dispatch()`, classify it in
  `permission::tool_kind`, add it to `TOOL_NAMES`, then unit-test the handler and an end-to-end
  case in `tests/tool_loop.rs`.
- **New hook event**: add the payload fields in `agent.rs` (or wherever the event fires); the
  matcher/runner in `hooks.rs` is event-agnostic.
- **New model family**: add the alias to `MODEL_ALIASES` in `api.rs` and the price to
  `cost::pricing_for`.
- **New transcript record**: add a `Record` variant; give it replay semantics in `load_session`.
