---
name: erythro
description: Use erythro MCP tools or the erythro CLI to check, lint, test, and navigate Rust workspaces and their locked dependencies after native edits.
---

# Rust work with erythro

Choose the intended worktree with `root` (CLI: `--root PATH`) or run from it.
Check trust with `rust_workspace` action `status`. Before the first build, trust
the reviewed workspace once with action `trust` or `erythro trust`. This permits
build scripts and proc macros to run. Ask the owner first if authorization is
unclear. Never silently trust a repository or bypass a trust refusal.

## Routing table

Use one of the two erythro surfaces for **every supported operation**. No
session setup or manual daemon start is needed.

| Task | MCP | CLI |
|---|---|---|
| Crates, toolchain, jobs, trust | `rust_workspace`: `overview`, `status`, `trust` | `erythro overview`, `status`, `trust [--untrust]` |
| Compile or lint | `rust_check`: `command: "check"` or `"clippy"` | `erythro check [--clippy]` |
| Filtered, crate or workspace tests | `rust_test`: `mode` = `filter`, `crate`, `workspace` | `erythro test --mode filter --filter NAME -p PKG`; `erythro test --mode workspace --doctests` |
| File outline or locked API lookup | `rust_context`: `outline` + `path`; `search_api` + `query`, `include_deps: true` | `erythro context outline PATH`; `erythro context search QUERY` |
| Symbol, references, implementations, expansion | `rust_context`: `symbol`, `references`, `implementations`, `expand_macro` + `file`, `line`, `col` (1-based) | `erythro context {symbol,refs,impls,expand} FILE LINE COL` |
| Failure details or cancellation | `rust_logs`: `action` = `logs` or `cancel`, `job_id` | `erythro logs --job-id ID --tail 40`; `erythro cancel --job-id ID` |
| Format, edit dependencies, run programs, version control, custom tasks | Stay in bash | `cargo fmt`, `cargo add`, `cargo run`, `git`, custom `xtask` |

## Edit and verify

- Edit normally. On the next check or test, pass **all** edited paths in
  `touched_paths` (repeat `--touched PATH`), including manifests and build inputs.
- For noisy refactors, pass the previous `current_revision` as
  `diff_from_revision` with `limit` (CLI: `--diff-from REV --limit 10`).
  A short or empty diff does not certify the build.
- Require `status: "ok"`, `authoritative: true` and matching requested/current
  revisions for final L2 verification. L1 (`authoritative: false`) is provisional;
  pull L2 again after a timeout or superseded revision. Check the requested
  scope: a package check misses downstream consumers; clippy and check differ.
- Inspect `complete`, failures and timeouts for tests. Request doctests explicitly
  with `include_doctests: true`. For build errors, read the job log. Report a
  stale lockfile rather than changing it without authorization.
- Fall back to bash Cargo **only** for `daemon_unavailable` or an unsupported
  command. Preserve the requested scope, features and lock policy. Never rerun
  a failed check or test in bash just to get a different verdict.
