---
name: erythro
description: Always use erythro MCP (load its deferred/lazy rust_* tools first when configured) or erythro CLI in Rust projects once Cargo.toml exists, instead of raw cargo check/clippy/test, rg for Rust symbols, or reading ~/.cargo/registry.
---

# Rust work with erythro

Run in the worktree or set `root` (CLI: `--root PATH`). Check `rust_workspace` action `status` first.
`status` shows live `semantic_progress` while rust-analyzer warms up, `total_pss_mb` across the whole shared
daemon process tree, and `version_warning` if the MCP/CLI binary differs from the running daemon.
Linked git worktrees inherit trust from a trusted main checkout (or a trusted `--dir` parent).
If `trusted: false`: when the user already asked you to edit, check, lint, test, or navigate this
workspace, call `rust_workspace { action: "trust" }` (`erythro trust`) and proceed — do not fall back
to bash `cargo`/`rg`. Ask before trusting only if the user requested read-only inspection of an unfamiliar repo.

## Routing table

Prefer erythro MCP tools whenever an `erythro` MCP server is available — including as a deferred/lazy
namespace (discover/load its `rust_*` tools first and call them instead of shelling out). Use the
`erythro` CLI only when MCP tools are unavailable or for CLI-only `erythro doctor` (both share the same
warm daemon, which starts automatically).
Both default to compact JSON; use `full: true` / `--full` for raw results or CLI `--pretty` for humans.

| Task | MCP | CLI |
|---|---|---|
| Host tools, install hints, daemon | CLI only, no trust needed | `erythro doctor` |
| Crates, toolchain, jobs, trust | `rust_workspace` action: `overview`, `status`, `trust` | `erythro overview`, `erythro status`, `erythro trust [--dir PATH] [--untrust]` |
| Callers and uses (not `rg`) | `rust_context { kind: "references", symbol: "Config::secret" }` | `erythro context refs --symbol Config::secret` |
| Definitions, types, impls, macros | `rust_context` kind: `symbol`, `implementations`, `expand_macro` with `symbol` | `erythro context {symbol,impls,expand} --symbol NAME` |
| Outline or find a name | `rust_context`: `outline` + `file` (alias `path`); `search_api` + `query` | `erythro context outline PATH`; `erythro context search QUERY` |
| Up to 16 read-only lookups; check each `ok` | `rust_context { kind: "batch", queries: [...] }` | `erythro context batch symbol:Config refs:Config::secret` |
| Preview rename | `rust_context { kind: "rename", symbol: "old", new_name: "new" }` | `erythro context rename --symbol old --to new` |
| Effects | `rust_context { kind: "effects", symbol: "load" }` | `erythro effects --symbol load` |
| Capabilities or crates | `rust_docs` action: `capabilities`, `crates` | `erythro docs --self`, `--rust`, `--crates` |
| Locked docs by version or batch | `rust_docs`: `item` + `path`; `items` + `paths` | `erythro docs crate@version::Item`; `erythro docs PATH1 PATH2` |
| Names, signatures, comments | `rust_docs`: `search` + `query`, optional `crate_name` | `erythro docs --search QUERY [--crate NAME] [--std]` |
| Compile or lint | `rust_check` command: `check` or `clippy` | `erythro check [--clippy]` |
| CI lint (-D warnings) | `rust_check { command: "clippy", deny_warnings: true }` | `erythro check --clippy --deny-warnings` |
| Fast tests | `rust_test`: `mode: "affected"`, `touched_paths` | `erythro test --mode affected --touched src/lib.rs` |
| Focused tests | `rust_test` mode: `filter` or `crate`, `packages` | `erythro test --mode filter --filter NAME -p PKG` |
| L4 verification | `rust_verify` action: `discover`, then `run` with `kind` | `erythro verify discover`; `erythro verify miri -p PKG --target TEST` |
| Logs or cancellation | `rust_logs` action: `logs` or `cancel`, `job_id` | `erythro logs --job-id ID --tail 40`; `erythro cancel --job-id ID` |

## Navigate and edit

- **Use `rust_context` by symbol name instead of `rg` for Rust code navigation.** Reserve `rg` for raw text.
  Read-only `symbol`, `references` and `implementations` also resolve imported dependency types (e.g.
  `SpotLight` or `serde_json::Value`) and filter returned locations to workspace files; `rename` stays workspace-only.
  Disambiguate with `file` and optional `line` (`--file PATH --line N`); check `at` (full: `resolved`).
  Exact positions use 1-based `file`, `line`, `col`. For `truncated: true`, raise `limit` (`--limit`) before counting uses.
- Review rename edits; write only when requested (`apply: true` / `--apply`). Check examples and doctests,
  update conversions and callers separately for type changes, then run L2.
- Effects, direct `unsafe`, sources and `flags` are hints only. Never infer purity, skip tests or reuse caches from them.
- Batch up to 32 known paths. Check each `found` and suggestions. For multiple versions in `Cargo.lock`,
  pick one from `erythro docs --crates`. Search includes dependencies unless `include_deps: false` / `--no-deps`.
  For std docs check `rust_src` and report install hints. Use `full` for unabridged docs.

## Verify and interpret results

- Completed compile/test/verify failures return normal JSON (`isError: false`); incomplete runs, `build_error`,
  `untrusted_workspace`, timeouts and tool failures set `isError: true`. Always inspect the JSON verdict.
- Pass **all** edited paths (including manifests and build inputs) to the next check or test in `touched_paths` (repeat `--touched PATH`).
- For noisy edits use the previous `rev` as `diff_from_revision` with `limit` (`--diff-from REV --limit 10`).
  Empty diffs and truncated lists do not certify a build. `fix_at` gives the edit range when it differs from the primary span.
  `rel` lists related locations and labels; `n` counts occurrences of a repeated compact diagnostic.
- Final workspace check: require `status: "ok"`, `level: "L2"`, `auth: true`, `errors: 0`, `scope: "workspace"`
  and no `err`, `req_rev` or `comp`. L1 is provisional. Packages and `--lib`/`--bins`/`--tests` are partial.
  Check and Clippy differ. Match CI features, `target_kinds`, `target_triple` (`--target`) and warning policy.
- Never accept stale results. `rust_check` retries `superseded` once within budget unless `retry_superseded: false`;
  CLI opts in with `--retry-superseded`. Inspect generators and concurrent writers if it persists.
- On timeout or build error pass `job` as `job_id` to `rust_logs`. `cancel` without an ID targets the whole worktree.
  Report stale lockfiles; never update or bypass the lock without approval.
- Inspect `.erythro.toml` `[test]` hooks, env and runner defaults. Serialize with `--test-threads 1`
  (`test_threads`); pass runner args after `--` (`extra_args`). Use `--no-hooks` (`no_hooks`) only with separate setup and cleanup.
- `affected` prunes packages and targets before building. Check `sel` and `fallback`. Pruned runs return
  `complete: false`, `ok: false` and nonzero exit even if selected tests pass. `no_matches: true` is never a pass.
  For faster iteration try `--linker auto` (`linker: "auto"`).
- **Before committing**, run `erythro test --mode workspace --doctests` (`rust_test`: `mode: "workspace"`,
  `include_doctests: true`) without filters, `extra_args` or linker/codegen overrides. Require `ok` and `complete`.
  Check counts, failures (`bin` + `test`) and timeouts. Doctest fields are mutually exclusive:
  `doc_count: 0` (stage ran, 0 doctests), `doctests: true` (doctests observed; `doc_passed: false` only if none
  passed), or neither field (normal for bin-only packages; on workspaces with libraries, check `status` for `version_warning`).
- Scope L4 by package, target and timeout. See `erythro docs --self` and `erythro verify --help` for Miri,
  sanitizers, mutants and harnesses (proptest, loom, kani). Only `passed` verifies the target, never `no_targets`.
  Preserve findings, seeds and counterexamples. Report install hints; ask before installing tools.
- Use your editor or bash for edits, formatting, dependency changes, programs, Git and custom tasks.
  Fall back to bash Cargo **only** for `daemon_unavailable` or an unsupported command. Preserve scope, features
  and lock policy. Never rerun failures in bash for a different verdict.
