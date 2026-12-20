# Contributing

## Gates

A change is ready when all of these pass on a clean checkout:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
RUSTDOCFLAGS='-D warnings' cargo doc --locked --no-deps --document-private-items
cargo build --release --locked
sh -n install.sh
sh -n examples/demo.sh
sh examples/demo.sh
```

CI runs the same list (`.github/workflows/ci.yml`) plus `cargo audit`
(`.github/workflows/audit.yml`).

## Clean-room rules (non-negotiable)

- The leaked Claude Code source archive is **reference only**. Read it to learn behaviour, flags
  and file formats. Never copy code, prompt text, strings, comments or assets from it into this
  repository, a test fixture or a doc.
- Every prompt lives in `src/prompt.rs` and is written in this project's own words.
- If you learn a new behaviour from the reference, record it in `CLEAN-ROOM.md` (the behaviour, not
  the code) in the same change.
- Do not vendor code with a non-permissive licence. The repo ships MIT; new dependencies must be
  permissive (MIT/Apache-2.0/BSD/ISC) — check with `license-guard check . --policy commercial`.

## Rust rules

- Rust only. Shell is glue around the Rust binary (install/demo scripts).
- No `unsafe` (`#![forbid(unsafe_code)]`).
- Blocking I/O; no async runtime unless there is a measured reason and it is discussed first.
- Errors are `String` messages at the CLI boundary and typed enums inside modules (`ApiError`,
  `ToolOutcome`). User-facing messages say what happened and what to do next.
- Keep functions small enough to unit test with plain data: parsing, matching, request building,
  edit semantics and transcript replay are pure or take explicit paths.

## Where things go

| Change | Files |
|---|---|
| New flag | `src/cli.rs` (+ tests there), README flags table, `docs/MANUAL.md` |
| New tool | `TOOL_NAMES`, `tool_specs`, `dispatch` in `src/tools.rs`, `permission::tool_kind`, unit test, one end-to-end case in `tests/tool_loop.rs`, README tool table, MANUAL |
| New hook field / event | `src/hooks.rs` / `src/agent.rs`, MANUAL hooks section |
| New permission rule syntax | `src/permission.rs` (+ tests), MANUAL rules section |
| Transcript record | `src/session.rs` (`Record`, `load_session`), roundtrip test |
| Model alias / price | `src/api.rs` `MODEL_ALIASES`, `src/cost.rs` `pricing_for` (+ tests), README |
| Prompt text | `src/prompt.rs` only; keep it short and declarative |

## Tests

- Unit tests live in `#[cfg(test)] mod tests` next to the code they cover.
- Integration tests (`tests/tool_loop.rs`) run the real binary with `CARGO_BIN_EXE_claude-code-rs`
  against `claude_code_rs::mock::MockServer` on an ephemeral localhost port. Each test owns a temp
  HOME and working directory (`Workspace`). Never call the real API from a test.
- When you add a behaviour that touches permissions, hooks, sessions or subagents, add an
  integration test that asserts on the recorded request body — not just on stdout.

## Commits

- One concern per commit; stage only your paths.
- Message: a one-line summary in the imperative, then a short body if needed.
- Update `CHANGELOG.md` under the unreleased/next version for user-visible changes.


## Community contribution path — built by community, for community

**Built by community, for community.** Anyone can push a change: you do not need write access to
the repo. The path is always **fork → branch → pull request**.

```sh
# 1. fork on GitHub, clone your fork
git clone git@github.com:<you>/agent-cli-rs.git && cd agent-cli-rs
git remote add upstream https://github.com/Lobotomy-Labs/agent-cli-rs.git
# 2. short-lived branch off main
git switch -c feat/my-change
# 3. commit with a DCO sign-off and a Conventional Commit subject
git commit -s -m "feat(scope): imperative summary"
# 4. push to your fork and open the PR
git push -u origin feat/my-change
gh pr create --repo Lobotomy-Labs/agent-cli-rs --base main --fill
```

- **Branches:** `feat/<slug>`, `fix/<slug>`, `docs/<slug>`, `chore/<slug>`, `refactor/<slug>`,
  `test/<slug>`, `perf/<slug>`, `ci/<slug>`, `build/<slug>`. `main` is the only long-lived branch.
- **Commits:** Conventional Commits (`<type>(<scope>): <imperative summary>`) and a DCO sign-off
  (`git commit -s`, [developercertificate.org](https://developercertificate.org/)). No CLA form.
- **Gates:** the repo's `.github/workflows/ci.yml` is the source of truth; run it locally before
  pushing — `cargo fmt --all -- --check`, `cargo clippy --locked --all-targets -- -D warnings`,
  `cargo test --locked`, `RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps`, plus `sh -n`
  on install scripts. A PR merges only with CI green.
- **Licence:** MIT OR Apache-2.0; contributions are accepted under the same dual licence.
- **Labels:** `good first issue` marks scoped starter work (file pointer + expected test);
  `build-request` feeds the community loop. See [docs/LABELS.md](docs/LABELS.md).
- **Community loop:** issues, feature requests and build requests go through
  `community-build scan` → `plan` (master brain) → `build` (branch, gates, PR) → `release`
  (next tagged version); see
  [community-build-rs](https://github.com/Lobotomy-Labs/community-build-rs) and the
  *Community loop* section of
  [HOW-IT-WORKS.md](https://github.com/Lobotomy-Labs/lobotomy-stack/blob/main/HOW-IT-WORKS.md).
- **After merge:** a release is tagged `vX.Y.Z` (matching `Cargo.toml`), the release workflow
  builds artifacts + `SHA256SUMS` and publishes the GitHub release automatically.
- **Conduct:** [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). **Security:** report privately, see
  [SECURITY.md](SECURITY.md).
