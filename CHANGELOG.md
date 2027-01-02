# Changelog

All notable changes to `erythro` will be documented in this file.

## [0.9.0] - 2027-01-02

### Added

- **Adaptive speculative L2 checks**: background speculation now remembers the last admitted explicit, locked, workspace-scoped L2 request (`check` or `clippy`, `target_kinds`, `features`, `deny_warnings`, `target_triple`) per active watcher session instead of always pre-running plain `cargo check`. Centralizes `-Dwarnings` into `Workspace::check_spec`, resets the learned template on revoke or client `env`/`cwd` changes, and validates watcher generation atomically against scheduler admission (`admit_if_generation` / `admit_and_record`).
- **Bounded semantic concurrency for `context.batch` and dependency re-export resolution**: `context.batch` now executes up to 4 read-only queries concurrently (`MAX_BATCH_CONCURRENCY = 4`) and dependency `pub use` canonicalization runs up to 4 `textDocument/definition` lookups concurrently (2 inside a batch) via an in-task scoped bounded poller (`run_bounded`) with deterministic slot ordering, synchronous cancellation before outer guards drop, and per-slot panic isolation.
- **Parallel cold toolchain & overview probes**: `resolve_toolchain` runs `rustc -vV` and `rustc --print sysroot` concurrently via `tokio::try_join!`, and `workspace.overview` runs `resolve_toolchain` and `load_metadata` concurrently after the causal filesystem scan.

### Changed

- **Switched repository license to MIT**: replaced the dual `MIT OR Apache-2.0` license files with a single standard `LICENSE` (MIT) file so GitHub and MCP directory crawlers detect the SPDX license cleanly.
- **Reduced unnecessary LSP I/O and hashing**: read-only external dependency/sysroot files are read outside `sync_lock` without hashing or registering in `open_documents`, and `sync_document` hashes each file once per sync instead of twice.

### Fixed

- **End-to-end stale-coordinate, ABA, and notification-ordering protection for concurrent semantic queries**:
  - Added session-monotonic `Document.generation` and split `SessionWatermark { open_generation, edit_generation }` so concurrent first-opens in cold batches never falsely invalidate each other while real edits and `close -> reopen` ABA are always rejected.
  - Carried `DocumentGuard` through outline, workspace-search, file+line, and `effects.inspect` paths, reconfirming cold/unopened workspace targets, all collapsed dependency re-export origins, and symlinked callees (`ws.member()`), and rejecting missing post-sync snapshots on watermark-capable backends.
  - Committed pre-reserved `didOpen`/`didChange`/`didSave`/`didClose` notifications under `Session`'s `documents` mutex (`update_and_enqueue` / `close_and_enqueue`) so no observer can see a new generation before the corresponding LSP notification is queued, and guarded best-effort L2 diagnostic enrichment with `tree.semantic.try_lock()`.

## [0.8.6] - 2027-01-01

### Added

- **External dependency symbol lookup in `rust_context` (`symbol`, `references`, `implementations`)**: when a symbol name (such as `SpotLight` or `serde_json::Value`) is not declared in the workspace, read-only navigation now falls back to `rust-analyzer`'s library index, matches Cargo `<crate>-<semver>` path prefixes, collapses `pub use` re-export chains onto their canonical declaration via `textDocument/definition`, reads external files without polluting workspace `open_documents`, and filters returned `references`, `implementations`, and `callers_count` to workspace files before applying `limit`. Workspace definitions always take precedence, and `rename` / `effects` / `expand_macro` remain strictly workspace-only.
- **Configurable daemon RAM and disk cache budgets**: added `ERYTHRO_MAX_PSS_MB` (default `16384`, 16 GiB) and `ERYTHRO_MAX_DISK_MB` (default `32768`, 32 GiB) environment variable overrides for the daemon's PSS ceiling and artifact lane LRU/TTL garbage collector.

## [0.8.5] - 2026-12-31

### Fixed

- **Wider default client socket timeout for unbounded `tests.run` and `verify.run`**: `reply_timeout` now defaults to `600 s` (10 minutes) instead of `120 s` when `tests.run` or `verify.run` has no explicit `timeout_ms` (leaving `diagnostics.get` at `120 s` and preserving explicit `timeout_ms`/`wait_ms` clamping up to `900 s`), preventing client socket timeouts during cold builds of large crates such as Bevy while the daemon finishes compiling.

### Changed

- **Prefer deferred/lazy MCP tools over CLI fallback**: updated `skills/erythro/SKILL.md` and MCP `initialize` `instructions` so agents and subagents load and use deferred/lazy `erythro` MCP tools (`rust_*`) when an `erythro` MCP server is configured, falling back to the `erythro` CLI only when MCP is unavailable or for CLI-only `erythro doctor`.

## [0.8.4] - 2026-12-31

### Added

- **MCP server `instructions` in `initialize`**: `erythro mcp` now returns concise routing instructions in the standard MCP `initialize` payload so MCP clients and subagents automatically know to prefer `rust_check`, `rust_test`, `rust_context`, `rust_docs`, and `rust_verify` (or the `erythro` CLI when MCP tools are lazy/deferred) over raw `cargo check`/`clippy`/`test`, `rg` on Rust symbols, or reading `~/.cargo/registry`.

### Changed

- **Stronger skill discovery triggers (`skills/erythro/SKILL.md`)**: updated the skill frontmatter description and routing note to match raw `cargo check`/`clippy`/`test`, `~/.cargo/registry` dependency lookups, and direct CLI usage under lazy MCP harnesses.

## [0.8.3] - 2026-12-28

### Fixed

- **Drop stale or invalid host `TMPDIR`/`TMP`/`TEMP` in daemon child commands**: `host::isolated_command` now checks `path.is_absolute() && path.is_dir()` before forwarding `TMPDIR`, `TMP`, or `TEMP` from the daemon's host environment into Cargo, `nextest`, `rustdoc`, `rust-analyzer`, hooks, and verification tools. If the daemon was auto-started from a shell with an ephemeral temporary directory that was later deleted, subsequent workspaces no longer fail with `ENOENT` in `tempfile` or `rustdoc`, while live persistent temp directories and explicit overrides remain preserved.

## [0.8.2] - 2026-12-28

### Fixed

- **Actionable error when `rust-analyzer` is missing for the workspace toolchain**: `LspWorker::start` no longer falls back to spawning the bare `rust-analyzer` rustup proxy when `ToolchainIdentity.rust_analyzer_path` is `None` (such as a workspace pinning `rust-toolchain.toml` without `rust-analyzer`). Instead, it fails fast before spawning with the active toolchain name and exact `rustup component add --toolchain <name> rust-analyzer` install command.
- **Preserve `rust-analyzer` stderr tail on crash/disconnect**: `Session` now retains a bounded 512-byte stderr tail and flushes it before waking callers on unexpected exit, so startup or runtime `rust-analyzer disconnected` errors include the actual failure message.

## [0.8.1] - 2026-12-28

### Added

- **Client/daemon version mismatch warning on `workspace.status`**: `WorkspaceStatusParams` now carries optional `client_version`, and `WorkspaceStatusResponse` emits `version_warning` whenever an older or mismatched CLI/MCP client talks to a different daemon version (including legacy clients that do not send `client_version`).

### Changed

- **MCP `isError` distinguishes completed negative verdicts from execution errors**: `rust_check` (`status: "failed"` at the requested revision), `rust_test` (completed runs with failing tests and no `build_error`), and `rust_verify` (`status: "failed"`) now return normal JSON (`isError: false`) instead of triggering MCP host error wrappers; incomplete runs (`complete: false`), `no_matches`, `no_targets`, `build_error`, `lockfile_out_of_date`, `superseded`, `timeout`, `untrusted_workspace`, and transport/argument failures continue to set `isError: true`. CLI exit codes and compact JSON verdict fields are unchanged.
- **Clarified doctest compact fields and daemon-wide memory reporting**: updated `SKILL.md` to document the mutually exclusive doctest fields (`doc_count: 0` vs `doctests: true` vs neither) and daemon-tree `total_pss_mb`, and labeled pretty `workspace.status` memory output as `Daemon tree memory`.

## [0.8.0] - 2026-12-28

### Changed

- **Single binary-only Cargo crate (`erythro`)**: consolidated the six internal workspace crates (`erythro-protocol`, `erythro-cargo`, `erythro-lsp`, `erythro-docs`, `erythro-daemon`, and `erythro-cli`) into a single root binary package (`erythro`, no public `lib.rs` API). Releases now publish a single crate to `crates.io` with an explicit `package.include` allowlist (`src/**`, `skills/erythro/SKILL.md`, `README.md`, licenses, banner). The five legacy internal library crates remain frozen (not yanked) at `0.7.2`.
- **Compile-time internal layering**: concrete Cargo, LSP, and Docs backends live as private child modules under `src/launch/{cargo,lsp,docs}`, keeping them inaccessible from `src/daemon/` and `src/cli/` at compile time while preserving `CargoBackend`, `SemanticBackend`, and `DocsBackend` trait boundaries for unit-test isolation, backed by an automated module-import architecture test and black-box `tests/cli.rs` executable tests.
- **Dead-code & constructor cleanup**: simplified `DaemonServer::new(config, cargo, lsp, docs)`, removed `NoopDocsBackend`, removed legacy `CargoBackend::resolve_workspace_root` (superseded by filesystem-only `host::discover_cargo_workspace_root` in v0.6.0), and removed redundant `job_id` fields on internal execution results.

### Fixed

- **Supplemental `--doctests` on binary-only packages**: `erythro test --doctests` now inspects Cargo metadata for doctestable library targets (`lib`, `rlib`, `dylib`, `proc-macro`) among the selected packages before running the supplemental `cargo test --doc` stage, avoiding Cargo's exit-101 `no library targets found` failure on binary-only and `cdylib`-only packages while preserving the distinction between `doc_count: None` (not applicable) and `doc_count: Some(0)` (stage ran with 0 doctests).

## [0.7.2] - 2026-12-28

### Added

- **Related-span labels in compact `rust_check` diagnostics**: `rel` entries now preserve meaningful `related_spans[].label` text (`file:line:col | label`, capped at 160 chars) so async/`!Send`/borrow/trait-bound errors are actionable without a second `full: true` call.
- **Explicit `doc_count: 0` on empty doctest runs**: `TestSummary.doc_count` records completed doctest observations from `cargo test --doc`; compact `rust_test` emits `"doc_count": 0` when `include_doctests: true` executed and observed zero doctests (while keeping green doctest payloads within the 120-byte budget).
- **Multiplicity `"n"` on collapsed compact diagnostics**: when multiple distinct diagnostics project to the same compact entry, `diags` reports `"n": <count>` so `summary.errors` matches visible items transparently.

### Fixed

- **Manifestless monorepo root guard**: directories without `Cargo.toml` (such as polyglot monorepo roots under a trusted `--dir` prefix) no longer start recursive watchers, semantic prewarm, or speculative checks; instead `erythro` returns an actionable error listing discovered child Cargo project roots (`services/...`, `libs/...`). Non-Cargo `docs.capabilities`, `trust --dir`, and `--untrust` remain unaffected.
- **Duplicate `--all-targets` L2 diagnostics**: `erythro-cargo` deduplicates exact structural duplicate compiler messages in first-seen order before caching and limiting.
- **Unified `file` parameter for `rust_context` `outline`**: `outline` (single and `batch`) now accepts `file` in addition to `path` (keeping `path` on the daemon wire for compatibility and rejecting duplicates).

### Changed

- **MCP verdict guidance & internal DRY/KISS cleanup**: clarified `isError: true` verification semantics in `rust_check`/`rust_test`/`rust_verify` descriptions and `SKILL.md`, replaced hand-rolled TOML parsers with workspace `toml_edit`, unified isolated process & host tool discovery in `erythro-protocol::host`, and split large CLI/daemon modules.

## [0.7.1] - 2026-12-28

### Added

- **Worktree-aware trust inheritance (`erythro-daemon`)**: linked `git worktree` checkouts (including monorepo subdirectories) automatically inherit trust and revocation from their main repository via filesystem-only two-way `.git`/`commondir` verification (anti-spoofing, zero subprocesses).
- **Parent-directory prefix trust & daemon env policy (`erythro trust --dir PATH`)**: authorize all workspaces under a parent folder once with `erythro trust --dir ~/projects` (revoke with `--untrust`), or configure daemon-level `ERYTHRO_TRUST_DIRS` / `ERYTHRO_AUTO_TRUST=1`. Kept CLI/daemon-only (never widened via MCP).

### Changed

- **Frictionless agent trust guidance (`SKILL.md`, `README.md`, `docs/getting-started.md`)**: updated the embedded skill so coding agents authorized to edit/check/test a workspace grant trust and use `erythro` instead of interrupting on every fresh worktree or silently falling back to `cargo`/`rg`.

## [0.7.0] - 2026-12-28

### Added

- **Batch semantic navigation (`context.batch` / `rust_context { kind: "batch" }` / `erythro context batch`)**: run up to 16 read-only `rust-analyzer` queries (`outline`, `search_api`, `symbol`, `references`, `implementations`, `expand_macro`, `effects`) in a single daemon call sharing one fs-sync barrier and `revision_id`, with per-item error and ambiguity-candidate isolation plus compact and pretty projections. CLI accepts shorthand specs (`symbol:Foo refs:Foo impls:Bar`), `--json`, or `--stdin`.
- **Transparent cold-start `rust-analyzer` progress (`SemanticProgress`)**: track live `$/progress` stages, messages, percentages, active tasks, health, and elapsed time in `erythro-lsp`, surface `semantic_progress` on `workspace.status` and `workspace.overview` while loading or degraded (omitted when warm and healthy), include live stage context in readiness timeout/disconnect errors, and emit standard MCP `notifications/progress` frames when a client supplies `_meta.progressToken` on `rust_context`.
- **Official MCP Registry metadata & workflow**: added validated [server.json](server.json) (`io.github.stalkerg/erythro`, `registryType: "cargo"`), crates.io README ownership marker (`mcp-name: io.github.stalkerg/erythro`), CI version-sync verification, and GitHub Actions OIDC publish workflow (`.github/workflows/publish-mcp.yml`).

## [0.6.1] - 2026-12-28

### Fixed

- **Offline `cargo metadata` target filtering (`erythro-docs`)**: pass `--filter-platform <host>` alongside `--locked --offline` so `erythro docs` does not fail trying to fetch foreign-OS crates (such as Windows-only `anstyle-wincon` on Linux/macOS) that normal host builds never download.

## [0.6.0] - 2026-12-28

### Added

- **CI-equivalent Clippy & check verification (`--deny-warnings` & MCP target parity)**: added `--deny-warnings` to `erythro check` and `deny_warnings`, `target_kinds`, and `target_triple` to MCP `rust_check`, backed by a distinct `CheckSpecId` cache key and honest `scope_label` / `completeness` (`workspace:lib`, `workspace:bins`, `workspace:tests`).
- **Multi-version `erythro docs` disambiguation (`crate@version::Item`)**: explicit dependency aliases now resolve before real crate names, `crate@version::Item` queries work across single and batch lookups, and ambiguous multi-version matches surface available versions in `notes`.
- **Actionable compact error & timeout output**: compact JSON now preserves `job` on `timeout` (enabling immediate cancellation/logs), `fix_at` when a suggested fix span differs from the primary diagnostic span, and `bin` (`binary_id`) on failing tests without increasing green payload size.
- **Honest `Effect Footprint` completeness flags**: added `MacroNotExpanded`, `UnresolvedCall`, and `BudgetExhausted` so unexpanded macros, unresolved calls, or budget caps never emit `ExactWithinWorkspace`.

### Fixed

- **Strict workspace trust & environment isolation**: explicit `--root` inside a parent Cargo workspace is rejected before granting trust (filesystem-only check, never spawning Cargo), `trusted.json` updates use inter-process `File::lock()`, `speculate`/`prewarm` re-verify external trust revocations, and Cargo/hooks/L4 child processes use `env_clear()` with a clean host baseline (preserving documented `host < [test.env] < client_env < lane/tool` precedence).
- **Soundness of snapshots, L3 filtering & L4 verdicts**: `fs_sync` hashes deletion tombstones for missing `touched_paths` (e.g. deleted `include_str!` files), `.erythro.toml` `[test].extra_args` marks runs as `effective_filtered` / incomplete so dirty hints are never retired prematurely, L4 matches module-qualified harness paths, Loom ignores passing `... ok` test lines, and L4 findings/seeds are preserved even when harnesses write regression files (e.g. Proptest).
- **Uniform LSP safety & macOS robustness**: unified UTF-8/UTF-16/UTF-32 position conversion across all LSP navigation/diagnostics/rename/effects methods, applied workspace path validation to all `context.*` RPCs, protected active in-flight LSP workers from normal LRU eviction, and clamped macOS `path_mutation_time` to `SystemTime::now()` against future-mtime clock skew.
- **Offline & bounded `erythro-docs`**: `cargo metadata` now runs with `--locked --offline`, synchronous filesystem walks/parsing run on `spawn_blocking`, explicit `pub use` re-exports beat earlier glob re-exports, and in-memory/disk caches enforce bounded LRU + global parse concurrency limits.

### Changed

- **Leaner `SKILL.md`**: trimmed the embedded agent skill to 74 lines (~6.5 KB) while keeping all routing, `--deny-warnings`, `@version`, `truncated`, and `no_matches` rules intact.

## [0.5.2] - 2026-12-28

### Changed

- **Published to `crates.io` as `erythro`**: renamed the CLI crate package from `erythro-cli` to `erythro` so users can install via `cargo install erythro --locked` or `cargo binstall erythro` (added `[package.metadata.binstall]` pointing to prebuilt GitHub Release tarballs), added explicit versions for internal workspace dependencies, and packaged `SKILL.md` cleanly inside the crate.

## [0.5.1] - 2026-12-28

### Fixed

- **Stale LSP overlays on cross-file rename (`erythro-lsp`, `erythro-daemon`)**: implemented `SemanticBackend::refresh_open_documents` using `canonical_hash` to re-sync modified open documents and close deleted ones on unattributed disk edits and unconditionally before `context.rename`, plus verify `old_name` matches the requested `--symbol` before applying.
- **Ambiguous rename & silent truncation guards (`erythro-daemon`, `erythro-cli`)**: raised workspace symbol resolution search cap (256 / 64 container fallback) and refused `rename` when results are truncated; added explicit `truncated: true` to `context.references` and `context.implementations` responses when more locations exist than `limit`.
- **No false green on empty `--filter` runs (`erythro-cargo`, `erythro-daemon`, `erythro-cli`)**: explicit filtered test runs that match zero tests now return `no_matches: true` and `complete: false` (nonzero CLI exit, MCP `isError: true`, never retiring dirty hints) on both `cargo-nextest` and `cargo test`.
- **Strict L2 build confirmation (`erythro-cargo`)**: `DiagnosticStatus::Ok` now requires explicit `build-finished { success: true }` alongside exit 0 and zero compiler errors instead of treating empty or truncated JSON output as green.
- **Deleted `.rs` files in L1 diagnostics (`erythro-lsp`)**: `file_diagnostics` now closes and skips deleted files cleanly instead of failing the whole batch with `NotFound`.
- **Bounded client transport & daemon version checks (`erythro-cli`, `erythro-daemon`)**: added connect/write/read deadlines and a 16 MiB response frame limit in the CLI/MCP client, closed daemon connections cleanly on write timeouts, added `version`/`protocol` to `daemon.ping` with version-mismatch warnings in `erythro doctor`, and added `erythro daemon shutdown` alias.
- **Semantic Codex TOML config merging (`erythro-cli`)**: replaced line-by-line scanning in `erythro setup` with `toml_edit` so multiline strings and dotted keys (`mcp_servers.erythro.*`) are handled safely and validated before writing.
- **CI reliability & docs**: moved hosted `macos-latest` CI checks in `.github/workflows/ci.yml` to nightly/manual runs so `main` pushes are not blocked by GitHub hosted arm64 runner capacity outages, and added `rust-src` to `README.md` Quick Start.

## [0.5.0] - 2026-12-28

### Added

- **By-symbol semantic navigation & rename (zero column counting)**: `context.symbol`, `context.references`, `context.implementations`, `context.expand_macro`, `context.rename`, and `effects.inspect` now accept `symbol` (e.g. `Handler`, `Config::jwt_secret`, with optional `file` and `line`) via CLI (`--symbol`, `--to`) and MCP (`rust_context`), including a `Container::field`/method outline fallback for struct fields omitted by `workspace/symbol`, resolved location reporting (`at`), and safe candidate disambiguation without guessing on ambiguous symbols.
- **Automatic background `rust-analyzer` pre-warming**: trusting or opening a trusted workspace starts `rust-analyzer` asynchronously in the background when memory headroom is below 75% of `max_pss_mb` (disable with `ERYTHRO_PREWARM_SEMANTIC=0`), so semantic queries answer in ~5–15 ms instead of waiting for a cold start.
- **Realistic multi-repo benchmark suite (`benchmarks/scripts/realistic_bench.py`) & live A/B eval (`docs/realistic-benchmarks.md`)**: measures zero-pause edit→check→affected test cycles, `erythro docs` vs Cargo registry `rg`, `rg` noise rates vs `rust-analyzer` precision, and cross-crate semantic rename on `erythro` and `BurntSushi/ripgrep 14.1.1`, plus live coding-agent A/B evaluation.

### Changed

- **Action-oriented `rust_context` MCP tool description & `SKILL.md`**: updated tool metadata, self-discovery capabilities (`erythro docs --self`), and skill routing so coding agents prefer compiler-resolved `rust_context` by symbol over `rg`/`grep`.

### Fixed

- **Cold `rust-analyzer` readiness timeout (`erythro-lsp`)**: `wait_ready()` now uses a 6× readiness budget (60 s default) instead of the 10 s warm request timeout, preventing first-call timeouts when querying immediately after `erythro trust` on medium/large workspaces.
- **macOS FSEvents reliability (`erythro-daemon`)**: filtered pre-watch FSEvents replays, delayed post-scan mutations, duplicate debounce wakeups, and directory-level rename hints on macOS, plus added `rust-src` to CI and release workflows.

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
