# `erythro` Architecture

## 1. Vision and Positioning

`erythro` is a persistent background orchestrator daemon and semantic context layer for AI coding agents working on Rust projects.

The project is inspired by the agent-oriented properties of the **Blood** language (`anomalyco/blood`), bringing those benefits to **standard Rust** through tooling, protocol design, and static analysis — without inventing a new dialect or maintaining a custom `rustc` fork:

1. **Minimal agent wait time** — speculative background checks run while the LLM generates its next turn, paired with a fast L1 layer for semantic navigation and early provisional feedback.
2. **Correctness over speed** — a strict `CheckSpec` model and optimistic validation instead of unsound shortcuts. Zero false-green responses.
3. **Closed agent loop from P0** — compilation checks (`check`/`clippy`), test execution (`tests.run`), semantic navigation across workspace crates and exact `Cargo.lock` dependencies, compact structured output, and a built-in agent skill.
4. **Side-effect visibility (P1)** — inferred best-effort `Effect Footprint` for agent context (explicitly decoupled from automatic test caching).
5. **Measured impact on real AI workflows** — every architectural hypothesis is validated by Step 0 benchmarks and typical AI-workflow tests (see [docs/benchmarks-plan.md](./benchmarks-plan.md) and [docs/benchmarks.md](./benchmarks.md)).

### Architectural Boundary

`erythro` is an **orchestrator, scheduler, and context provider**, not a new compiler and not a competitor to `rustc`.

- We **do not build** a custom unified Salsa database wrapping both `rust-analyzer` and external `cargo`/`rustc` processes.
- We **do not embed** `ra_ap_*` inside the main daemon process in P0 — semantic analysis is isolated in a managed child process per worktree behind a `SemanticBackend` interface.
- We **do not write** a custom per-function codegen backend or linker. Instead we orchestrate standard ecosystem tools (`rust-analyzer`, `cargo`/`rustc`, `clippy`, `cargo-nextest`, `rust-lld`/`mold`, and optionally `cranelift`/`wild` if proven by benchmarks). Upstream Rust progress (*Incremental Systems Rethought*, `fine-grain-locking`, `shared-object-storage`) is integrated through toolchain and artifact-lane policies rather than a custom compiler backend.

### Crate Packaging & Internal Module Boundaries

Since `v0.8.0`, `erythro` ships as a **single binary-only Cargo package** (`erythro`, no public `lib.rs` API), replacing the six internal `0.5.x–0.7.2` crates (`erythro-{protocol,cargo,lsp,docs,daemon}` remain frozen at `0.7.2` on crates.io). Internal architectural layering is enforced by Rust module privacy and an automated import-boundary test in `src/main.rs`:

- `src/protocol/` — wire types, JSON-RPC payloads, canonical hashing, diagnostic diffing.
- `src/backends.rs` — `CargoBackend`, `SemanticBackend`, and `DocsBackend` traits plus internal execution request/result types.
- `src/host.rs` — isolated process environment construction, host tool discovery, and filesystem-only Cargo workspace discovery.
- `src/daemon/` — coordinator, trust store, watcher, speculative scheduler, and context/rename/docs routing (depends only on `backends`, `protocol`, `host`; cannot import concrete backends).
- `src/launch/` — composition root wiring private child modules `cargo`, `lsp`, and `docs` into `DaemonServer` (inaccessible from `daemon` and `cli` at compile time).
- `src/cli/` — CLI, Unix-socket client, MCP stdio server, `doctor`, `setup`, and compact/pretty projections (depends only on `protocol`, `host`, and `launch::start_daemon`).

---

## 2. Two-Layer Daemon Architecture

The daemon splits into a **thin coordinator process** (routing, scheduling, global CPU/PSS/disk budgets, worktree lifecycle) and **isolated child processes** (semantic workers and Cargo/test invocations).

```mermaid
flowchart TD
    A[AI Agent / MCP / CLI] -->|stateless pull, query, test| B[erythro daemon coordinator]

    subgraph SemanticLayer["Layer 1: SemanticBackend (isolated child process per worktree)"]
        RA[Private rust-analyzer LSP\nvia worktree rustup toolchain]
        NAV[overview, outline, search_api,\nreferences, implementations, expand_macro]
        L1D[Local L1 diagnostics\nprovisional]
        HIR[P1 optional: separate\nHIR worker for Effect Footprint]
        RA --> NAV
        RA --> L1D
    end

    subgraph OrchestrationLayer["Layer 2: Task and Artifact Orchestrator"]
        FS[fs-sync barrier +\ncoalesce debounce + watcher]
        SCH[Scheduler: JobKey / CheckSpec\nArtifactLane / global CPU budget]
        BD[ProjectLoad -> BuildData\nbuild.rs / proc-macros]
        L2[L2: cargo check / clippy --locked\noptimistic validation]
        L3[L3: nextest / cargo test\nP0: basic run, P1: 2-stage selection]
        L4[L4 P2: miri / sanitizers /\ncargo-mutants / harnesses]
        FS --> SCH
        SCH --> BD
        SCH --> L2
        SCH --> L3
        SCH --> L4
    end

    B --> SemanticLayer
    B --> OrchestrationLayer
    BD -->|SemanticReady / Degraded| RA
    L2 -->|authoritative diagnostics @ rev| B
    L3 -->|structured test results @ rev| B
    NAV -->|compact context| B
```

### Layer 1: `SemanticBackend` (Isolated Process per Worktree)

- **In P0:** a private child `rust-analyzer` process (LSP over stdio), launched using the worktree's own toolchain (`rustup` / `rust-toolchain.toml`).
  - Do not use `lspmux` (unsaved editor buffers and on-disk files visible to an agent can diverge).
  - Do not treat `textDocument/diagnostic`'s constant `result_id = "rust-analyzer"` as a revision token; LSP in P0 promises **per-file provisional diagnostics** and **on-demand navigation queries**, not full workspace diagnostics after every edit.
  - Idle timeout kills the child process outright so the OS immediately reclaims 100% of RSS (eliminating multi-gigabyte `RootDatabase` heap fragmentation), and a crash/OOM in one worktree never affects other agents.
- **Bootstrap contention with Cargo:** even with `checkOnSave = false`, `rust-analyzer` invokes Cargo for metadata, `build.rs`, and proc-macro dylibs (`--compile-time-deps` / `RUSTC_WRAPPER`). The task graph therefore includes an explicit `ProjectLoad -> BuildData -> SemanticReady | Degraded` stage governed by the shared resource/lock scheduler. On `proc-macro-srv` ABI mismatch, the worktree enters explicit `degraded` state instead of emitting cascading false errors.
- **In P1 (if direct HIR access is needed for `Effect Footprint`):** a separate managed `ra_ap_*` worker process (using current `ra_ap_ide_db` on standard `salsa`, never deprecated `ra_ap_salsa`), never inside the main daemon and **never two semantic databases simultaneously** for one worktree.

### Layer 2: Task Scheduler, `CheckSpec`, and `ArtifactLane`

Result identity and physical artifact placement are strictly separated:

```text
CheckSpec = {
  command,                // check | clippy | test | doctest
  cwd, manifest_path,
  packages, target_kinds, // --lib / --bins / --tests / --all-targets
  target_triple,          // explicit --target <triple> != omitted (changes host RUSTFLAGS)
  profile, features, default_features,
  toolchain_identity,     // resolved rustc/cargo/clippy paths, commit hash, host, sysroot (not "stable")
  compiler_flags,         // RUSTFLAGS / extra args after -- / clippy config
  wrappers, config_digest,
  environment_digest,     // snapshot of relevant client session env
  lockfile_mode           // --locked by default in background
}

JobKey       = (worktree_id, source_generation, check_spec_hash)
ArtifactLane = (worktree_id, toolchain_identity, purpose)
```

Core L2 correctness rules:

1. **No unsound `check` deduplication via `clippy`.** `cargo clippy --all-targets` is **not** a superset of `cargo check` (`clippy-driver` injects `--cfg clippy`, and `--all-targets` alters feature unification via `dev-dependencies` under Cargo resolver v2). In P0, only **identical** `CheckSpec`s are deduplicated. Clippy can be a user-chosen check policy, but the daemon never substitutes one `CheckSpec` result for another.
2. **Optimistic validation instead of fake snapshot isolation.** External `cargo` does not read an atomic filesystem snapshot: concurrent edits can produce a mixed-revision build. The daemon therefore:
   - records input generations when a job starts;
   - marks the running job `superseded` on any overlapping edit;
   - re-validates inputs before publishing results and **never** stamps an old/mixed result with a newer `revision_id`.
3. **Modern Cargo isolation without disk blowup.** Handles `.cargo-build-lock`, `.cargo-artifact-lock`, `CARGO_TARGET_DIR`, and `CARGO_BUILD_BUILD_DIR` (`build.build-dir`). Because Cargo separates `clippy` and `check` artifacts via the `RUSTC_WORKSPACE_WRAPPER` hash:
   - default policy is **one persistent L2 lane per `(worktree, toolchain)`** running `check` and `clippy` sequentially inside the lane without touching the user's `target/`;
   - a separate L3 lane is created only when backend/flags differ;
   - background L2 always runs with `--locked` (preventing silent `Cargo.lock` mutation and watcher loops), returning explicit `lockfile_out_of_date` when updating the lockfile is required;
   - shared `$CARGO_HOME` package/index locks remain accounted for by the scheduler.
4. **Anti-starvation cancellation:** at most **one active and one latest pending** job per lane; cancellation kills the entire Cargo/`rustc` process group (`killpg`) and waits for resource release; explicit `diagnostics.get` takes priority over speculative background runs. Build-script failures, cancellations, or truncated JSON streams never become empty green diagnostics.

---

## 3. Four-Tier Verification Pipeline

| Tier | Mechanism | Role and Authority | Warm Engineering Budget *(calibrated in Step 0)* | Priority |
|---|---|---|---|---|
| **L1** | Private `rust-analyzer` LSP | Navigation (`overview`, `outline`, `search_api`, `references`, `implementations`, `expand_macro`) + fast local diagnostics (`provisional: true`) | File syntax/body/signature: ~3–40 ms; navigation: ~1–10 ms (`search_api` ~300 ms on 12-crate workspace) | P0 |
| **L2** | Background `cargo check` / `clippy --message-format=json --locked` | Authoritative borrow checker, types, macros, clippy lints (`authoritative: true`) | `L2-fast` (leaf): 0.03–0.7 s; `L2-workspace` (base crate + consumers): 0.05–2.0 s (feature edits ~3.5–4 s on 12-crate workspace) | P0 |
| **L3** | `cargo-nextest` + optional `cargo test --doc` (P1: 2-stage selection) | P0: structured filtered/crate/workspace runs; P1: `L3-fast` (Cargo target pruning + `nextest -E`) + authoritative `L3-full` | Warm `nextest` ~0.15–6.8 s (leaf) / ~10.5 s (base crate without target pruning on 12-crate workspace) | P0 (base) / P1 (selection) |
| **L4** | Zero-harness (`miri`, `ASan`/`TSan`, `cargo-mutants`) + harness-based (`proptest`, `loom`, `kani`) | Deep verification of `unsafe`/UB, agent test quality, invariants, and concurrency | Seconds–minutes, targeted on demand | P2 |

**L1 vs L2 conflict policy:**
- `diagnostics.get` defaults to **authoritative `L2`** (`min_level = "L2"`) with a bounded `wait_ms`.
- Returning `L1` only (explicit `min_level = "L1"` or L2 timeout) must set `authoritative: false` (and `provisional: true` on type/trait diagnostics) so agents do not break valid code chasing `rust-analyzer` false positives.
- `diagnostics.get` never blocks on LSP if an authoritative L2 result for the current revision is already ready.
- `cargo check -p core` does **not** check downstream consumers of `core`: every response explicitly reports `scope` and `completeness` (`partial_package` vs `workspace`).

---

## 4. Translating Blood's Agent Properties to Rust

### 4.1. Semantic Context and Dependency Index (P0 — High ROI)

Agents get compact, token-efficient access to workspace APIs **and exact dependency versions resolved in `Cargo.lock`**:
- `workspace.overview` — crate graph, targets, features, resolved toolchain identity.
- `context.outline` — compact module/crate skeleton (signatures and doc comments).
- `context.search_api` — symbol search across workspace and dependencies.
- `context.references` and `context.implementations` — concrete `file:line` call sites and trait impls (not just counts).
- `context.expand_macro` — proc-macro and `#[derive]` expansion at position.

### 4.2. Inferred `Effect Footprint` (P1 — Navigation Context Only, NOT Test Caching)

The daemon computes a best-effort side-effect summary for agent context and review, **strictly decoupled from test result caching**:
- **Analysis boundary:** body traversal stays **strictly within workspace crates**; `std` and external crates are annotated via a configurable boundary rule table (never descending into external dependency bodies in HIR, which would blow RAM and L1 budgets).
- **Two orthogonal tag classes:**
  - *external/environment effects:* `fs`, `net`, `env`, `clock`, `process`, `ffi`, `global_state`, `rand`, `spawn`, `stdio`;
  - *local audit markers:* `direct_unsafe` (explicit `unsafe` blocks inside workspace/untrusted crates only, avoiding transitive explosion through `std`). No `panic` effect tag — `clippy` owns panic lints.
- **Explicit incompleteness flags:** `exact_within_workspace`, `generic_param`, `dynamic_dispatch`, `unlisted_dep`, `drop_not_tracked`.

### 4.3. Smart L3: Two-Stage Test Selection (P1) and Honest Caching Status

Test selection and result caching are separate mechanisms with different correctness requirements:

1. **Two-stage selection (`L3-fast`, optimistic heuristic mode):**
   - *Stage 1 (before build):* select affected Cargo packages/targets (`-p`, `--lib`, `--test`, `--bin`) while respecting feature unification — this is the stage that actually cuts compilation and linking time (which Step 0 showed is 60–82% of warm `no_run`).
   - *Stage 2 (after build):* filter individual tests inside built binaries via `nextest -E`.
   - *Per-test LLVM coverage status (from [Step 0](./benchmarks.md)):* local synchronous per-test coverage collection/updating is **NO-GO** for the P1 hot path (negative net savings across all 3 repos, `N_break_even = inf`, +12.6 GiB disk and ~15 min full map build on `baryon`; additionally `rustc_codegen_cranelift` fatally errors on `-C instrument-coverage`). P1 selection therefore relies on **L1 static graph + Stage-1 Cargo target pruning + `nextest -E`**, while coverage maps are deferred to P2 strictly as an optional external/CI artifact.
   - `tests.run` always returns `selection_reason`, `backend`, `fallback_reason`, and `complete`; `skipped_unaffected` is never presented as a verified pass.
2. **Authoritative `L3-full`:** standard workspace test run on the native toolchain without impact skips or result caching, plus explicit `cargo test --doc` (since `nextest` does not run doctests).
3. **Test result caching (deferred to P2 / opt-in R&D):**
   - Never driven by HIR `Effect Footprint` (cannot cover `include_bytes!`, `build.rs`/`OUT_DIR`, `Cargo.lock`, `OnceLock`, `HashMap`, fixtures, or `libtest` vs `nextest` runner differences).
   - Considered in P2 only via explicit opt-in binary-digest keys or OS-level sandboxing/syscall auditing on per-test `nextest` processes (Landlock/seccomp/namespaces).
4. **L3 build accelerators:** baseline is native LLVM + `rust-lld` (default on Linux x86_64 since Rust 1.90, 4–7× faster linking than GNU `ld` in Step 0). `mold`, `wild` (incremental linking not yet implemented upstream), and `cranelift` (nightly, unwinding/SIMD/intrinsics caveats) remain optional accelerators subject to measurement.

### 4.4. Borrow-Checker and Async Error Enrichment (P1)

Borrow/move spans and `suggested_replacement` come directly from `rustc --message-format=json` (L2). L1 adds the surrounding context `rustc` omits from a single screen:
- definitions and fields of involved `struct`/`enum` types (exposing split-borrow opportunities and `!Copy`/`!Clone`/`!Send` causes);
- conflicting method signatures (`&self` vs `&mut self`);
- specific `.await` points for `!Send` / `tokio::spawn` async errors;
- `callers_count` / blast radius when a fix requires changing a function signature.

### 4.5. Deep Verification L4 (P2)

Split into two distinct contracts:
- **Zero-harness (over existing `#[test]` and changed functions):**
  - `verify.miri` — automatic selection of non-FFI tests (under nightly);
  - `verify.sanitizer` (`ASan`/`TSan`) — memory/data-race checks where `miri` fails on FFI;
  - `verify.mutants` (`cargo-mutants` scoped to edited functions) — verifies agent-authored tests actually catch regressions.
- **Harness-based (discover & run existing harnesses):** `verify.harness` for `proptest`, `loom` (`#[cfg(loom)]`), and `kani` (`#[kani::proof]`), returning minimized counterexamples/seeds.

---

## 5. Agent Interaction Model

Real coding agents (Claude Code, Codex, OpenCode, Antigravity, T3 Code) edit files with their own native tools (`edit_file`, `apply_patch`, shell) and operate turn-by-turn rather than via live push streams.

1. **No `edit.batch_begin`/`edit.batch_commit` and no mandatory stateful `workspace.open`.**
   - Every request accepts an optional `root`/`path` (or resolves via MCP `roots` / `cwd`) with lazy auto-open, remaining resilient across agent context compaction.
2. **Causal consistency via `fs-sync barrier`.**
   - Every pull call (`diagnostics.get`, `tests.run`, `context.*`) synchronously drains the watcher queue and verifies stat/mtime/size/hash of dirty files (plus any caller-provided `touched_paths`), eliminating the watcher race where an agent edits a file and immediately reads a stale green cache.
   - Short coalesce debounce (200–400 ms, checking `.git/index.lock` absence) absorbs burst writes (`git checkout`, `cargo fmt`); an explicit pull cancels debounce immediately.
3. **Speculative background + synchronous pull.**
   - As soon as edits settle, the daemon starts speculative L2 in the background while the LLM generates its next turn. On the next tool call, `diagnostics.get` collects the already-completed (or in-progress) result.
4. **Two surfaces over one core:**
   - **Compact MCP facade:** 4–5 self-explanatory stateless tools (`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_logs`) instead of exposing 12+ raw RPC endpoints.
   - **Auto-starting CLI (`erythro check`, `erythro test`, `erythro context ...`):** transparently starts the daemon and prints compact agent-friendly output for shell-based agents.
   - **Agent skill with routing table:** explicitly maps what goes through `erythro` (`check`, `clippy`, `test`, symbol/impl/dependency navigation), what stays in bash (`cargo fmt`, `cargo add`, `cargo run`, `git`, `xtask`), and fallback rules on `daemon_unavailable`.

---

## 6. Multi-Worktree, Environment, Trust, and Resource Budgets

- **One thin user-level daemon** (`$XDG_RUNTIME_DIR/erythro.sock`) serving multiple workspaces/worktrees.
- **Client environment propagation (`env`):** CLI/MCP clients pass a snapshot of build-relevant session env (`nix develop`, `direnv`, `DATABASE_URL`, `SQLX_OFFLINE`, `PKG_CONFIG_PATH`, `OPENSSL_DIR`, `PROTOC`, `LIBCLANG_PATH`, `CC`/`CXX`, `RUSTFLAGS`, `CARGO_NET_OFFLINE`, `RUSTUP_TOOLCHAIN`), hashed into `CheckSpec.environment_digest`.
- **Explicit workspace trust:** the daemon does not auto-run `build.rs` or proc-macros in the background until a workspace root is explicitly trusted.
- **Global resource budgets (anchored by Step 0):**
  - global CPU core budget (shared jobserver or dynamic `CARGO_BUILD_JOBS`), not just a job count cap;
  - total process-tree **PSS** tracking and limits across `rust-analyzer`, `proc-macro-srv`, `cargo`, and `rustc`, with an active semantic-worker cap and idle process termination (Step 0 measured ~6 GiB PSS per active `rust-analyzer` on `baryon`, ~13.2 GiB PSS and ~29.4 GiB disk under 2 concurrent worktrees);
  - artifact lanes live on disk (never tmpfs `/tmp`), minimizing `target/` count and garbage-collecting inactive lane directories whole under a lease mechanism (never mutating internal Cargo fingerprints);
  - `sccache` is not relied on for L2 (incompatible with `CARGO_INCREMENTAL=1` and metadata-only checks).
- **Full `build.rs` and proc-macro invalidation:** consumes Cargo JSON messages (`compiler-artifact`, `build-script-executed`, `compiler-message`, `build-finished`) and tracks `rerun-if-changed` (including paths outside the workspace), `rerun-if-env-changed`, path dependencies, `.proto`/SQL/C headers, `include!`/`include_bytes!`, and toolchain changes.

---

## 7. Protocol Contract Draft

Internal daemon JSON-RPC protocol (wrapped by a compact 4–5 tool MCP facade and CLI):

- `workspace.overview { root? } -> { worktree_id, revision_id, toolchain_identity, semantic_state: "loading"|"ready"|"degraded", crates, targets, features }`
- `workspace.status { root? } -> { revision_id, semantic_state, active_jobs, lane_states, total_pss_mb, disk_mb }`
- `diagnostics.get { root?, touched_paths?, command?: "check"|"clippy", scope?, features?, all_targets?, target_triple?, min_level?: "L2"|"L1", wait_ms?, severity?, limit?, diff_from_revision?, force_refresh? } -> { check_spec_id, requested_revision, current_revision, scope, completeness, source, authoritative, status: "ok"|"superseded"|"build_error"|"lockfile_out_of_date"|"timeout", summary, diagnostics: [{ file, span, code, severity, message, provisional?, suggested_fixes?, related_spans?, semantic_context? }], build_error? }`
- `build.logs { root?, job_id?, tail_lines? } -> { job_id, exit_code, stderr_tail, stdout_tail }`
- `tests.run { root?, touched_paths?, mode?: "filter"|"crate"|"workspace"|"affected", filter?, packages?, include_doctests?, features?, timeout_ms? } -> { revision_id, check_spec_id, backend, complete, selection_reason?, fallback_reason?, summary, tests: [{ binary_id, name, status: "passed"|"failed"|"timed_out"|"skipped_unaffected", duration_ms, failure_tail? }] }`
- `context.outline { root?, path_or_crate } -> { revision_id, items }`
- `context.search_api { root?, query, include_deps?, limit? } -> { revision_id, matches }`
- `context.symbol { root?, symbol_or_pos } -> { revision_id, signature, docs, definition_span, callers_count }`
- `context.references { root?, symbol_or_pos, limit? } -> { revision_id, locations }`
- `context.implementations { root?, symbol_or_pos, limit? } -> { revision_id, impls }`
- `context.expand_macro { root?, file, pos } -> { revision_id, expanded }`
- `job.cancel { root?, job_id? } -> { cancelled }`
- *(P1)* `effects.inspect { root?, target } -> { revision_id, completeness_flags, effects, direct_unsafe, sources }`
- *(P2)* `verify.run { root?, kind: "miri"|"sanitizer"|"mutants"|"harness", target, options? } -> { revision_id, status, counterexample? }`

---

## 8. Roadmap and Acceptance Gates

### Step 0 — Benchmarks, Experiments, and AI-Workflow Baseline *(completed)*
Benchmark specification is in [docs/benchmarks-plan.md](./benchmarks-plan.md); empirical results and Go/No-Go decisions are recorded in [docs/benchmarks.md](./benchmarks.md). P0 entry gate passed (`36/36` correctness probes, `0` false greens).

### P0 — Closed MVP ("Fast, Trustworthy Agent Loop")
- Thin user-level daemon coordinator: auto-start, per-worktree isolation, client `env` propagation, trust model, global CPU budget, strict PSS/disk quotas (anchored by Step 0: ~6 GiB PSS per active `rust-analyzer` on a 12-crate workspace, ~12 GiB disk per L3 lane).
- `SemanticBackend` over private child `rust-analyzer` LSP: `workspace.overview`, `context.outline`, `context.search_api`, `context.symbol`, `context.references`, `context.implementations`, `context.expand_macro`, local provisional L1 diagnostics, explicit `ProjectLoad -> BuildData -> Ready | Degraded` phase, idle process kill (100% RSS reclamation).
- Speculative L2 orchestrator (`cargo check`/`clippy --message-format=json --locked`): 1 shared L2 lane per `(worktree, toolchain)` with sequential execution inside the lane, `fs-sync barrier`, optimistic validation, `CheckSpec`/`ArtifactLane`, process-group cancellation, diagnostic diffing, `build.logs` (never blocking `diagnostics.get` on LSP when L2 is ready).
- Basic `tests.run` over `cargo-nextest` (with `cargo test` fallback) and optional `cargo test --doc` (filters, timeouts, compact failure output).
- Compact 4–5 tool MCP facade + auto-starting CLI + routing agent skill.
- Automated **Deterministic Replay Harness** (`WF-1`…`WF-6`): `erythro-bench-ws` as the correctness & token-efficiency CI gate + a real medium workspace profile (e.g. `baryon`) as the `agent_wait_ms >= 2x` speedup gate.

### P1 — "Smart L3 and Blood-Inspired Context"
- Two-stage test selection: Stage-1 Cargo target pruning (`-p`/`--lib`/`--test`) via L1 static graph + Stage-2 `nextest -E` *(local synchronous per-test LLVM coverage removed from P1 per Step 0)*.
- Optional evaluation of `mold`/`wild`/`cranelift` as pluggable L3 accelerators once installed in the test environment.
- Inferred `Effect Footprint` strictly within workspace crate bodies + external boundary rules (via a separate HIR worker if needed).
- L1 enrichment of borrow-checker and async (`!Send`) diagnostics.
- Live Agent A/B evaluation (Control `bash+cargo` vs Treatment `erythro`).

### P2 — "Deep Verification L4 and R&D"
- L4: `verify.miri`, `verify.sanitizer`, `verify.mutants` (`cargo-mutants`), and `verify.harness` (`proptest`, `loom`, `kani`).
- External/CI per-test coverage collector and experimental hermetic test caching (opt-in binary-digest or OS sandbox over per-test `nextest` processes).
- `ArtifactLane` policy updates for upstream Rust (*Incremental Systems Rethought*, `fine-grain-locking`, `shared-object-storage`) and tracking `rustd` maturity.
