# claude-code-rs Rattle permission policy core

The pure decision logic of `src/permission.rs`, ported to Rattle's Rust dialect. No I/O,
no clock, no environment: only permission decisions.

## What is ported

| Decision | Rattle function | Source |
| --- | --- | --- |
| Mode parsing (`default`, `plan`, `acceptEdits`, `bypassPermissions`) | `mode_parse` | `PermissionMode::parse` |
| Rule parsing (`Tool` / `Tool(spec)`) | `parse_rule`, `rule_label` | `Rule::parse`, `Rule::label` |
| Tool classification (`readonly`, `edit`, `execute`) | `tool_kind` | `tool_kind` |
| Shell rule (`prefix:*`, exact command) | `matches_shell` | `matches_shell` |
| Host rule (`domain:host`, subdomains) | `matches_host` | `matches_host` |
| Path rule (`~`, relative, `.`/`..`, globs, `dir/**`) | `expand_spec`, `matches_path` | `expand_spec`, `matches_path` |
| Tool-call decision (deny > allow > mode default) | `evaluate` | `evaluate` |

## Layout

- `core/src/agent_policy.rt` — the pure functions in Rattle's Rust dialect.
- `core/src/main.rt` — CLI (`mode`, `rule`, `kind`, `shell`, `host`, `path`, `evaluate`, `selftest`).
- `twin/` — Rust differential oracle: a thin CLI over the real `claude_code_rs::permission`
  module (path dependency on the parent crate), so the twin is the crate's own behaviour.
- `vectors/policy-v1.tsv` — golden rows `args<TAB>exit<TAB>stdout`.
- `build.sh` — builds the static x86-64 core with `rattle build --unproved`.
  `RATTLE_HOME` defaults to `~/.local/share/rattle-toolchain/rattle-main/rattle`.
- `check.sh` — builds both, runs the selftest, golden vectors and the differential sweep.

## CLI

```
claude-code-policy mode TEXT
claude-code-policy rule TEXT
claude-code-policy kind TOOL
claude-code-policy shell SPEC COMMAND
claude-code-policy host SPEC HOST
claude-code-policy path SPEC TARGET CWD HOME
claude-code-policy evaluate MODE TOOL TARGET CWD HOME ALLOW DENY
claude-code-policy selftest
```

`ALLOW` and `DENY` are rule lists separated by `;;`; `-` means no rules.
`evaluate` prints `ALLOW`, `DENY <message>`, `ASK <message>` or `ERR <message>`.

## Domain

ASCII-only: Rattle folds with ASCII lowercase/whitespace while the Rust side uses Unicode
`to_lowercase`/`is_whitespace`. Paths are Unix paths. Glob patterns cover `*`, `?`, `**`
(whole-component), `[abc]` / `[a-z]` / `[!a]` classes and `{a,b}` alternations (nested
allowed); globset escapes are not ported. Unmatched `[` or `{` is an invalid pattern, as in
globset, and matches nothing.

The build is `--unproved`: no theorem covers it. Run `./check.sh` for the differential
evidence.
