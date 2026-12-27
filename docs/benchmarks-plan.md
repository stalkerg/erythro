# Benchmark and AI-Workflow Test Plan (`erythro`)

This document defines:
1. **Step 0 Program** — technical measurements on real Rust projects with strict hypothesis falsification criteria.
2. **AI-Workflow Test Suite (`WF-1`…`WF-6`)** — a reproducible way to verify at every milestone (P0 → P1 → P2) that `erythro` genuinely accelerates AI-assisted Rust development, reduces context tokens, and produces zero false greens.

---

## Part 1. Step 0: Technical Benchmarks and Falsification Criteria

### Target Repository Corpus
Benchmarks target at least 3 Rust repositories of distinct profiles:
1. **Small crate / minimal workspace** (fast iteration, baseline daemon overhead).
2. **Medium/large multi-crate workspace** (base + leaf crates, multiple integration targets, features).
3. **Project with proc-macros and `build.rs`** (realistic invalidation and `rust-analyzer` bootstrap).

All temporary build artifacts and isolated target directories are placed on a disk-backed filesystem (never tmpfs `/tmp`).

### Experiment A. Real `edit -> result` Cost and Critical Path
- **Command matrix:** `cargo check -p`, `cargo check --workspace`, `cargo check --workspace --all-targets`, corresponding `cargo clippy`, `cargo test`, `cargo nextest`, and `check -> clippy -> check` transitions across shared vs separate `ArtifactLane` layouts.
- **Edit matrix:**
  - private function body in a leaf crate;
  - public signature / struct field in a base crate (with reverse dependencies);
  - blanket `impl` / generic function;
  - proc-macro / `build.rs` / `rerun-if-changed` input / fixture;
  - `Cargo.toml` feature edit and `Cargo.lock` edit.
- **States:** cold build, warm no-op, warm incremental after a real edit.
- **Critical-path breakdown:** discovery, non-link compile (frontend/codegen), link time (sum and interval union via linker wrapper or nightly `-Zsection-timings`), test process execution, time to first error, and time to final verdict.
  - **Important:** run primary Cargo lock measurements **without `--timings`** (it alters Cargo's locking behavior).
- **L3 toolchain comparison:** LLVM + `rust-lld` (Rust 1.90+ Linux x86_64 default), GNU `ld` (`bfd`), plus `mold`, `wild`, and nightly `rustc_codegen_cranelift` where installed (including compatibility checks against `stable` projects, `#[should_panic]`, and SIMD).

### Experiment B. Per-Test LLVM Coverage Cost and Break-Even (L3)
- Compare an isolated per-test `nextest`/libtest collector using `LLVM_PROFILE_FILE` (deleting `.profraw` immediately after merging) against `cargo-affected` (`max-sixty/cargo-affected`) when installed.
- Measure: cold map build time, incremental update cost after an edit, post-processing CPU/wall time (`llvm-profdata`/`llvm-cov`), total and peak `.profraw` bytes, final SQLite index size, and map staleness frequency.
- Measure pure unit-test execution share relative to L3 compilation and linking.
- Compute break-even iterations:
  ```text
  N_break_even = map_build_cost / avg_net_iteration_savings
  ```
  (including incremental map update cost).

### Experiment C. Correctness of L2 and Test Selection (Mutations and Regressions)
Green commits alone do not prove correctness. Run historical changes and controlled mutations with known failing checks/tests and compare against a full uncached baseline:
- missed genuinely failing tests (false negatives);
- false greens on revision races, `cfg(test)`, `cfg(clippy)`, `dev-dependencies` feature unification, feature/toolchain changes, `build.rs` failures, and shared vs isolated worktree target dirs;
- behavior differences between LLVM vs Cranelift and `cargo test` vs `nextest` (including `OnceLock` and doctests);
- selected binary/test ratio and fallback-to-full frequency.

### Experiment D. Layer L1 A/B and Multi-Worktree Contention
- **L1 A/B:** private `rust-analyzer` LSP vs a separate embedded `ra_ap_*` worker at matching RA version and config (cold start, `BuildData` ready time, warm edit latency, navigation queries, tree PSS, and worker build cost).
- **Contention:** 20 rapid sequential edits, mid-build edit cancellation via process group (`killpg`), concurrent L2 + L3, two parallel git worktrees (including distinct toolchains), coexistence with IDE and manual `cargo`.
- **Metrics:** p50/p95 `diagnostics.get` latency, lock wait, full process-tree PSS, peak/steady disk usage, and CPU wasted on cancelled revisions.

### Hypothesis Falsification Criteria (Go / No-Go)

| Hypothesis | Rejection / Adjustment Criterion |
|---|---|
| **L2 correctness (P0 entry gate)** | **Zero** false-green results across the Experiment C matrix. Any reproducible false green blocks optimization work. |
| **L3 0.5–5 s budget** | If warm build + discovery alone exceeds 5 s, per-test filtering cannot hit the budget on its own — prioritize Stage-1 Cargo target pruning. |
| **Per-test coverage in P1** | If `N_break_even` exceeds a typical edit session (or disk/update cost hurts the local loop), move collection to background/CI or drop from P1. |
| **Cranelift in L3** | Do not enable by default if end-to-end speedup is marginal or test results diverge from the native toolchain. |
| **Pure unit-test result cache** | Exclude from P1 if pure unit-test execution is <5–10% of L3 time or any false cache hit is reproducible. |
| **Embedded `ra_ap_*` worker** | Keep private LSP unless an embedded worker delivers critical gains justifying `0.0.x` upgrade churn. |

---

## Part 2. Typical AI-Workflow Benchmarks

To verify real-world value for coding agents (not just single-command micro-speedups), we use **two evaluation modes** over the same 6 workflows.

### Two Evaluation Modes

#### Mode 1: Deterministic Replay Harness (Fast, Reproducible, CI-Friendly)
Scripted replay of realistic AI-agent tool chains **with simulated LLM think-time pauses** between steps (e.g. `1.5 s`, `4.0 s`, `8.0 s` between a file edit and `diagnostics.get` / `tests.run`).

Modeling LLM think time is essential: speculative background execution delivers its primary latency win when the daemon finishes work while the model generates its next turn.

**Comparison:** `Baseline` (raw `cargo check` / `clippy` / `test` + `rg` + file reads) vs `erythro` (daemon + MCP/CLI).

**Replay Harness Metrics:**
- `agent_wait_ms` (p50, p95, total per workflow) — time the agent is actually blocked waiting for tools;
- `total_wall_ms` — end-to-end workflow time from first edit to final green verdict;
- `payload_bytes` and `estimated_tokens` — output volume entering the agent context;
- `false_green_count` — must be strictly `0`;
- `missed_regression_count` — missed intentional regressions;
- `peak_pss_mb`, `disk_delta_mb`, `cancelled_cpu_ratio`.

#### Mode 2: Live Agent A/B Eval (Milestone Validation at P0 / P1 / P2)
Run a fixed corpus of 6–10 self-contained Rust tasks using the same coding agent, model, and prompt under two setups:
- **Control:** standard agent tools (`bash` with `cargo`, `rg`, file read/edit).
- **Treatment:** same file tools + `erythro` MCP/CLI + agent skill.

**Live A/B Metrics:**
- task completion rate (`pass@1`, all authoritative tests green);
- total wall-clock time to solution;
- LLM turn count (`turns`) and tool call count (`tool_calls`);
- total input/output token consumption;
- **bash `cargo` fallback rate (`fallback_rate`)** — measures real agent adoption and skill clarity.

---

### Six Reference Workflows (`WF-1` … `WF-6`)

| ID | Typical AI Workflow | Agent Action Sequence | What It Tests in `erythro` |
|---|---|---|---|
| **WF-1** | **Local bugfix in a leaf crate** | Read function → edit body → check compilation → run 1–3 targeted tests → fix → pass. | Speculative L2 hiding latency behind LLM pauses, `fs-sync barrier` (no race after `edit_file`), compact `tests.run --filter`. |
| **WF-2** | **Cross-crate signature/trait refactor** | Find references & impls → edit 4–8 files sequentially → check workspace → fix cascading errors → run affected crate tests. | `context.references` / `implementations` vs `rg`, coalesce debounce without build storms, `diff_from_revision` + `limit`, consumer checking (`L2-workspace`), Stage-1 L3 pruning (P1). |
| **WF-3** | **Borrow-checker & async `!Send` debugging** | Introduce `E0382`/`E0502`/`E0597` or `!Send` across `.await` → inspect diagnostics and type/method definitions → fix in minimal turns. | Token savings from `rustc --message-format=json`; in P1, fewer turns via L1 enrichment (struct fields, conflicting method signatures, `.await` points). |
| **WF-4** | **Feature using external deps & proc-macros** | Discover exact methods/traits from `Cargo.lock` deps (`tokio`/`axum`/`serde`/`sqlx`) → debug `#[derive]` / macro error → verify build. | `context.search_api` (exact `Cargo.lock` deps), `context.trait_impls`, `context.expand_macro` — cutting API hallucination cycles. |
| **WF-5** | **Iterative TDD & regression guard** | Write failing test → implement feature (green) → introduce controlled regression in sibling code/impl → verify detection + doctests. | Zero false greens and zero missed regressions across `L3-fast` vs `L3-full`, `--doc` handling, and P2 `cargo-mutants` test quality checks. |
| **WF-6** | **Hostile env & parallel worktrees** | Two agents concurrently edit two worktrees (different features/toolchains, `direnv`/`env`, intentional `build.rs` failure, `#[cfg(clippy)]` / `dev-dependencies` traps). | Worktree isolation, client `env` propagation, `build.logs`, `--locked` (`Cargo.lock` untouched), no unsound `check`/`clippy` dedup, global CPU/PSS/disk budgets. |

---

### Target Success Thresholds

An `erythro` milestone is considered a genuine win for AI-assisted Rust development when all conditions hold across `WF-1`…`WF-6`:

1. **Correctness (hard gate):** `false_green_count == 0`, Live A/B `pass@1` at least matches Control, and `Cargo.lock` is never mutated by background checks.
2. **Agent tool wait (`agent_wait_ms`):** **>= 2x speedup** on warm iterative edits (`WF-1`, `WF-2`, `WF-5`) on realistic medium/large workspaces in the Replay Harness with LLM think-time pauses.
3. **Context efficiency:** **>= 2–3x reduction** in diagnostic and navigation payload volume (bytes/tokens) vs raw `cargo` + `rg`.
4. **Live A/B impact (P0/P1 milestones):** lower end-to-end task time and/or fewer LLM turns, with bash `cargo` fallback rate **< 15%** on covered operations.
5. **Resource discipline:** total process-tree PSS and disk footprint stay within configured quotas across 2+ concurrent worktrees.
