# Changelog

All notable changes to `erythro` will be documented in this file.

## [0.1.0] - 2026-12-27

Initial public release.

### Added

- **Persistent per-user daemon (`erythro-daemon`)** over Unix domain sockets with explicit per-worktree trust (`erythro trust`), debounced file watching, content-digest no-op filtering, and revision-locked optimistic validation.
- **L1 Semantic Context (`erythro-lsp`)** via private per-worktree `rust-analyzer` workers with LRU + idle/PSS reaping, symbol/outline/references/impls/macro expansion, locked-crate API search, borrowck/`!Send` diagnostic enrichment, and workspace-scoped Effect Footprint (`erythro effects`).
- **L2 Speculative Checks (`erythro-cargo`)** with per-worktree serialized Cargo lanes, shared artifact cache with isolated check vs. Clippy verdicts, in-flight job joining, and clean process-group cancellation.
- **L3 Affected Tests (`erythro-cargo`)** with pre-build Cargo crate-graph pruning (`--mode affected`), `cargo-nextest` + Cargo fallback, optional fast linker/codegen overrides (`--linker`, `--codegen`), and honest partial-run semantics (`complete: false`, nonzero exit).
- **L4 Deep Verification (`erythro-cargo`)** with harness discovery and on-demand execution for Miri, ASan/TSan sanitizers, `cargo-mutants`, `proptest`, `loom`, and `kani`.
- **CLI, MCP Server & Agent Skill (`erythro-cli`, `skills/erythro/SKILL.md`)** with compact ~100-byte default JSON, `--full` and `--pretty` output modes, `erythro doctor`, and six stateless MCP stdio tools (`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_verify`, `rust_logs`).
- **Benchmarks & correctness harness** (`docs/benchmarks.md`, `docs/p1-benchmarks.md`, 36/36 correctness probes, 132 workspace tests).
