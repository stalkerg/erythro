---
name: erythro
description: Use rust_context by symbol name instead of rg for Rust navigation and renames. Use erythro MCP tools or CLI for local and locked dependency docs, checks, lint, tests and deep verification.
---

# Rust work with erythro

Choose the intended worktree with `root` (CLI: `--root PATH`) or run from it.
Check trust with `rust_workspace` action `status`. Before the first build, trust
the reviewed workspace once with action `trust` or `erythro trust`. This permits
build scripts, proc macros and project test hooks to run. Ask the owner first
if authorization is unclear. Never silently trust a repository or bypass a
trust refusal.

## Routing table

Use one of the two erythro surfaces for **every supported operation**. No
session setup or manual daemon start is needed.

CLI and MCP return compact JSON by default. Use `--full` or MCP `full: true`
for the unmodified protocol result (including exact spans, fixes and job IDs).
Use `--pretty` instead of `--full` for a human-readable CLI summary.

| Task | MCP | CLI |
|---|---|---|
| Local tools, install hints and daemon reachability | CLI only, no trust required | `erythro doctor` |
| Crates, toolchain, jobs, trust | `rust_workspace`: `overview`, `status`, `trust` | `erythro overview`, `status`, `trust [--untrust]` |
| **Use `rust_context` by symbol name instead of `rg` for Rust code navigation.** | `rust_context { kind: "references", symbol: "Config::secret" }` for callers and uses | `erythro context refs --symbol Config::secret` |
| Definitions and types, trait implementations, macro expansion | `rust_context`: `kind` = `symbol`, `implementations`, `expand_macro` with `symbol` | `erythro context {symbol,impls,expand} --symbol NAME [FILE] [--line N]` |
| File outline or symbol name lookup | `rust_context`: `outline` + `path`; `search_api` + `query`, `include_deps: true` | `erythro context outline PATH`; `erythro context search QUERY` |
| Preview a semantic rename; write only when requested | `rust_context`: `kind: "rename"`, `symbol`, `new_name`, optional `apply: true` | `erythro context rename --symbol NAME --to NEW_NAME [FILE] [--line N] [--apply]` |
| Best-effort effect footprint | `rust_context { kind: "effects", symbol: "load" }` | `erythro effects --symbol load` or `erythro effects FILE [--line N --col N]` |
| Discover erythro, verdict rules and active Rust features | `rust_docs { "action": "capabilities" }`; add `"include_self": false` for Rust only | `erythro docs` or `erythro docs --self`; `erythro docs --rust` |
| List workspace, locked and standard library crates | `rust_docs`: `action: "crates"` | `erythro docs --crates [--no-deps] [--no-std]` |
| Crate, module, type or method docs at the exact `Cargo.lock` version | `rust_docs`: `action: "item"`, `path: "tokio::sync::watch::Sender"`, optional `limit` | `erythro docs tokio::sync::watch::Sender [--max-children N]` |
| Multiple API lookups in one request | `rust_docs { "action": "items", "paths": ["secrecy::SecretString", "secrecy::ExposeSecret::expose_secret"] }` | `erythro docs PATH1 PATH2` |
| Search names, signatures and doc comments | `rust_docs`: `action: "search"`, `query`, optional `crate_name`, `include_std`, `limit` | `erythro docs --search QUERY [--crate NAME] [--std] [--limit N]` |
| Compile or lint | `rust_check`: `command: "check"` or `"clippy"` | `erythro check [--clippy]` |
| Fast tests after edits | `rust_test`: `mode: "affected"`, `touched_paths` | `erythro test --mode affected --touched src/lib.rs` |
| Filtered, crate or workspace tests | `rust_test`: `mode` = `filter`, `crate`, `workspace` | `erythro test --mode filter --filter NAME -p PKG`; `erythro test --mode workspace --doctests` |
| Discover harnesses and Miri candidates | `rust_verify`: `action: "discover"`, optional `packages` | `erythro verify discover [-p PKG]` |
| Undefined behavior or races | `rust_verify`: `action: "run"`, `kind: "miri"` or `"sanitizer"`, optional `target` test filter | `erythro verify miri -p PKG --target TEST`; `erythro verify sanitizer --sanitizer address -p PKG` (or `thread`) |
| Mutation testing | `rust_verify`: `action: "run"`, `kind: "mutants"`, `files`, optional `target` regex | `erythro verify mutants -p PKG --file PATH [--target REGEX]` |
| Existing property, concurrency or proof harness | `rust_verify`: `action: "run"`, `kind: "harness"`, `harness_kind`, `target` | `erythro verify harness --kind proptest -p PKG --target NAME [--cases N]` (or `loom`, `kani`) |
| Failure details or cancellation | `rust_logs`: `action` = `logs` or `cancel`, `job_id` | `erythro logs --job-id ID --tail 40`; `erythro cancel --job-id ID` |
| Format, edit dependencies, run programs, version control, custom tasks | Stay in bash | `cargo fmt`, `cargo add`, `cargo run`, `git`, custom `xtask` |

## Edit and verify

- **Use `rust_context` by symbol name instead of `rg` for Rust code navigation.**
  Reserve `rg` for raw text, comments, strings or non-Rust files.
  - Find callers and field uses: `rust_context { kind: "references", symbol: "Config::secret" }`
  - Find trait implementations: `rust_context { kind: "implementations", symbol: "Handler" }`
  - Preview a rename: `rust_context { kind: "rename", symbol: "old_fn", new_name: "new_fn" }`

  If a name is ambiguous, add `file` and optionally `line` (CLI: `--file PATH --line N`).
  No column counting needed. Check the resolved target in `at` (full: `resolved`).
  If you already have an exact position, use 1-based `file`, `line`, `col`
  (CLI: `FILE LINE COL`, followed by `NEW_NAME` for rename).
- Review rename edits before opting into `apply: true` or `--apply`. Check
  doctests and examples for leftover names. For type migrations such as
  `String -> SecretString`, update conversions and callers separately, then run L2.
- **Batch known paths instead of looping.** Use `rust_docs` action `items` with
  up to 32 `paths` or `erythro docs PATH1 PATH2`. Check each item's `found`
  and suggestions.
  Use `item` for a single API and `search` to discover paths.
  Search includes dependencies by default; use `include_deps: false`
  (CLI: `--no-deps`) for workspace-only searches. For standard library docs
  such as `std::sync::OnceLock`, check `rust_src` and report any install hint.
  Use `full: true` for unabridged item docs.
- Edit normally. On the next check or test, pass **all** edited paths in
  `touched_paths` (repeat `--touched PATH`), including manifests and build inputs.
- For noisy refactors, pass the previous `rev` (full: `current_revision`) as
  `diff_from_revision` with `limit` (CLI: `--diff-from REV --limit 10`).
  A short or empty diff does not certify the build.
- For a final workspace check require `status: "ok"`, `level: "L2"`, `auth: true`,
  `errors: 0`, `scope: "workspace"` and no `err`, `req_rev` or `comp`. A `req_rev`
  differs from `rev`; `comp: "pkg"` or `"file"` means partial coverage. A package
  check misses downstream consumers; clippy and check differ. L1 is provisional.
- `rust_check` retries a `superseded` revision once within the wait budget
  (disable with `retry_superseded: false`). CLI: opt in with
  `erythro check --retry-superseded`. If edits keep interrupting checks,
  inspect generators and concurrent writers. Never accept a stale result.
- For integration tests, inspect `.erythro.toml` `[test]` for setup/teardown
  hooks, environment and runner defaults. Use `--test-threads 1` to serialize
  tests and `-- <extra_args>` for runner arguments. Use `--no-hooks` only
  when setup and cleanup are handled separately. MCP `rust_test` equivalents:
  `test_threads`, `extra_args` (string array) and `no_hooks`.
- `--mode affected` prunes packages and, when possible, individual Cargo
  targets **before** building (e.g. a single edited integration test).
  Inspect `sel` and `fallback`. A pruned run reports `complete: false`, `ok: false`
  and a nonzero CLI exit even if all selected tests passed. **Before committing**, run
  `erythro test --mode workspace --doctests` (MCP: `mode: "workspace"`,
  `include_doctests: true`). Check `ok`, `complete`, counts, failures and timeouts.
  `doctests: true` marks observed results; `doc_passed: false` means none passed.
  `--linker auto` (MCP: `linker: "auto"`) opts into a detected Linux linker
  or the native default. Omit linker and codegen overrides for the final run.
- Use L4 on demand. Discover first, then scope runs with `packages`, `target`
  and `timeout_ms` (CLI: `-p`, `--target`, `--timeout-ms`). Only `passed`
  verifies the selected target; `no_targets` is not a pass. Preserve findings,
  seeds and counterexamples; request `full` if abbreviated. Report missing
  tools with the install hint; do not install them without authorization.
- For a build error, use `job` with `erythro logs --job-id ID`. Report a stale
  lockfile rather than changing it without authorization.
- Use effects, direct `unsafe` sites, sources and incompleteness `flags` for
  navigation and review only. An empty footprint is not proof of purity or
  a reason to skip tests or reuse cached results.
- Fall back to bash Cargo **only** for `daemon_unavailable` or an unsupported
  command. Preserve the requested scope, features and lock policy. Never rerun
  a failed check, test or verification in bash just to get a different verdict.
