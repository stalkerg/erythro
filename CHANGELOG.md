# Changelog

All notable changes to `erythro` will be documented in this file.

## [0.4.0] - 2026-12-27

### Added

- **Declarative `macro_rules!` documentation expansion (`erythro-docs`)**: bounded expansion of parameterized and recursive `macro_rules!` definitions (such as `oauth2`'s `new_secret_type!`/`new_url_type!` and `bitflags!`) plus evaluation of `concat!` and `stringify!` inside `#[doc = ...]` attributes, enabling direct lookups like `erythro docs oauth2::AccessToken` and `erythro docs oauth2::AccessToken::secret`.
- **Batch documentation queries (`erythro docs PATH1 PATH2 ...` / MCP `rust_docs { action: "items", paths: [...] }`)**: inspect up to 32 Rust paths in one call sharing a single resolved dependency graph.
- **Project test hooks & runner options (`.erythro.toml`, `--test-threads`, `--no-hooks`, `-- <extra_args>`)**: trusted workspaces can define `[test]` (`env`, `test_threads`, `nextest_profile`, `extra_args`, `setup`, `teardown` with guaranteed cleanup even on failure or cancellation) in `.erythro.toml`.
- **Semantic rename (`erythro context rename FILE LINE COL NEW_NAME [--apply]` / MCP `rust_context { kind: "rename" }`)**: compiler-accurate rename previews via `rust-analyzer` (`prepareRename` + `rename`) strictly bounded to the worktree, with opt-in atomic `--apply` and revision/docs refresh.

### Fixed

- **Unresolved re-export suggestions (`erythro-docs`)**: failed lookups no longer echo the exact failed path back as suggestion #1 and instead report when an item is an unexpanded re-export; bumped disk cache version to rebuild stale crate caches automatically.

## [0.3.2] - 2026-12-27

### Fixed

- **Accurate toolchain resolution across ancestor overrides and in-place updates**: `RealCargoBackend::resolve_toolchain` now tracks `rust-toolchain.toml` and `rust-toolchain` files in all ancestor directories (matching `rustup`'s directory walk), `$RUSTUP_HOME/settings.toml` (`rustup default` / `rustup override`), `RUSTC` env overrides, and `(dev, ino, len, mtime)` stamps of the resolved `rustc`/`cargo` binaries so `erythro overview` and build lanes immediately reflect toolchain switches instead of serving a stale cached version.
- **macOS FSEvents test determinism**: hardened `verification_uses_an_uncached_lane_and_keeps_logs_and_affected_hints` against macOS FSEvents historical creation replays.

## [0.3.1] - 2026-12-27

### Fixed

- **CLI / MCP single-daemon socket resolution on Linux**: when `XDG_RUNTIME_DIR` is stripped by an MCP launcher or GUI environment, `default_socket_path()` now probes `/run/user/<uid>` (verified user-owned `0700`) so CLI and MCP always share one daemon instead of spawning two separate sockets.
- **Live `trusted.json` reload**: `TrustStore` now detects on-disk updates to `trusted.json` (grant and revocation) and merges changes cleanly on write instead of serving a stale in-memory allowlist.
- **README hero banner & docs**: replaced transparent light/dark `<picture>` SVGs with a single self-contained dark hero card (`assets/banner.svg`) to prevent white-on-white rendering when OS dark mode mismatches GitHub light mode, and simplified benchmark tables.
- **CI/Release Actions**: upgraded to Node 24-native `actions/checkout@v7`, `actions/upload-artifact@v7`, and `actions/download-artifact@v8`.

## [0.3.0] - 2026-12-27

### Added

- **Incremental documentation & capability engine (`erythro-docs`)**:
  - **Self & Rust capability discovery (`erythro docs --self` / `--rust`, MCP `rust_docs { action: "capabilities" }`)**: lets any coding agent discover `erythro`'s commands, verdict rules, available host tools, active `rustc` version, edition, MSRV, language features, `rust-src` status, workspace crates, and locked direct dependencies in a single call. Works even on untrusted workspaces without running Cargo.
  - **Path-based API & doc lookup (`erythro docs <PATH>`)**: inspects crates, modules, structs, enums, traits, functions, methods, and `pub use` re-exports from the workspace (incremental in-memory AST index updated on file edits), `Cargo.lock` dependencies (lazy disk-cached index), and sysroot `std`/`core`/`alloc` (via `rust-src`).
  - **Full-text doc & signature search (`erythro docs --search <QUERY>`)**: ranked search across item names, signatures, and `///`/`//!` doc comments.
  - **7th MCP tool (`rust_docs`)** with compact JSON default and `--pretty` / `--full` CLI output modes.
- **macOS XNU process-group reliability**: handled Darwin `EPERM` on `kill(-pgid, ...)` during worker shutdown in `erythro-lsp` and canonicalized macOS `TMPDIR` symlinks in daemon tests.

## [0.2.0] - 2026-12-27

### Added

- **macOS (Apple Silicon) support** (`aarch64-apple-darwin`): portable Unix RSS sampling (`ps` fallback alongside Linux `/proc` PSS), macOS-aware `erythro doctor`, captured `DYLD_LIBRARY_PATH`/`SDKROOT`/`DEVELOPER_DIR` environment keys, macOS CI matrix, and Apple Silicon release tarballs.
- **Target-level L3 pruning (`--mode affected` v2)**: narrows single-crate edits to exact Cargo targets (`--test <name>`, `--bin <name>`, or `--lib` / `--lib --tests`) with conservative fallbacks for shared helpers, bin-owned modules, and manifests.
- **Automatic fast linker selection (`--linker auto`)**: picks `wild` (with `clang`), `mold`, or `ld.lld` on Linux (falling back silently to the default linker) and native `ld64` on macOS, isolated per artifact lane.
- **Bounded `Superseded` retry (`--retry-superseded` / MCP `retry_superseded`)**: recovers once from transient edit bursts within the remaining `wait_ms` deadline before returning `superseded` (enabled by default in MCP `rust_check`).
- **One-command agent setup (`erythro setup`)**: idempotently merges MCP config and installs the embedded `SKILL.md` for Claude Code, Codex, OpenCode, and T3 Code, with `--dry-run` preview and explicit `--trust`.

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
