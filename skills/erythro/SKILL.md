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

CLI and MCP return compact JSON by default. Use `--full` or MCP `full: true`
for the unmodified protocol result (including exact spans, fixes and job IDs).
Use `--pretty` instead of `--full` for a human-readable CLI summary.

| Task | MCP | CLI |
|---|---|---|
| Crates, toolchain, jobs, trust | `rust_workspace`: `overview`, `status`, `trust` | `erythro overview`, `status`, `trust [--untrust]` |
| Compile or lint | `rust_check`: `command: "check"` or `"clippy"` | `erythro check [--clippy]` |
| Fast tests after edits | `rust_test`: `mode: "affected"`, `touched_paths` | `erythro test --mode affected --touched src/lib.rs` |
| Filtered, crate or workspace tests | `rust_test`: `mode` = `filter`, `crate`, `workspace` | `erythro test --mode filter --filter NAME -p PKG`; `erythro test --mode workspace --doctests` |
| File outline or locked API lookup | `rust_context`: `outline` + `path`; `search_api` + `query`, `include_deps: true` | `erythro context outline PATH`; `erythro context search QUERY` |
| Symbol, references, implementations, expansion | `rust_context`: `symbol`, `references`, `implementations`, `expand_macro` + `file`, `line`, `col` (1-based) | `erythro context {symbol,refs,impls,expand} FILE LINE COL` |
| Best-effort effect footprint | `rust_context(kind="effects", file="src/lib.rs", symbol="load")`; optional 1-based `line`, `col` | `erythro effects FILE [--line N --col N] [--symbol NAME]` |
| Failure details or cancellation | `rust_logs`: `action` = `logs` or `cancel`, `job_id` | `erythro logs --job-id ID --tail 40`; `erythro cancel --job-id ID` |
| Format, edit dependencies, run programs, version control, custom tasks | Stay in bash | `cargo fmt`, `cargo add`, `cargo run`, `git`, custom `xtask` |

## Edit and verify

- Edit normally. On the next check or test, pass **all** edited paths in
  `touched_paths` (repeat `--touched PATH`), including manifests and build inputs.
- For noisy refactors, pass the previous `rev` (full: `current_revision`) as
  `diff_from_revision` with `limit` (CLI: `--diff-from REV --limit 10`).
  A short or empty diff does not certify the build.
- For a final workspace check require `status: "ok"`, `level: "L2"`, `auth: true`,
  `errors: 0`, `scope: "workspace"` and no `err`, `req_rev` or `comp`. A `req_rev`
  differs from `rev`; `comp: "pkg"` or `"file"` means partial coverage. A package
  check misses downstream consumers; clippy and check differ. L1 is provisional.
  Pull L2 again after a timeout or superseded revision.
- Use `affected` for a fast loop: Stage 1 prunes Cargo targets **before** building.
  Inspect `sel` and `fallback`. A pruned run reports `complete: false`, `ok: false`
  and a nonzero CLI exit even if all selected tests passed. **Before committing**, run
  `erythro test --mode workspace --doctests` (MCP: `mode: "workspace"`,
  `include_doctests: true`). Check `ok`, `complete`, counts, failures and timeouts.
  `doctests: true` marks observed results; `doc_passed: false` means none passed.
- For a build error, use `job` with `erythro logs --job-id ID`. Report a stale
  lockfile rather than changing it without authorization.
- Use effects, direct `unsafe` sites, sources and incompleteness `flags` for
  navigation and review only. An empty footprint is not proof of purity or
  a reason to skip tests or reuse cached results.
- Fall back to bash Cargo **only** for `daemon_unavailable` or an unsupported
  command. Preserve the requested scope, features and lock policy. Never rerun
  a failed check or test in bash just to get a different verdict.
