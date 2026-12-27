# Step 0 — Benchmark Results and Go / No-Go Verdicts (`erythro`)

**Measured on:** 2026-12-27  
**Machine:** Linux x86_64, 24 CPU cores, 61 GiB RAM, disk-backed `/home` (btrfs, not tmpfs)  
**Toolchain:** `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1`, `rust-analyzer 1.100.1`, LLVM `23.1.5` (`rust-lld` default), `cargo-nextest 0.9.154`  
**Harnesses:** [exp_a_cargo.py](../benchmarks/scripts/exp_a_cargo.py), [exp_b_coverage.py](../benchmarks/scripts/exp_b_coverage.py), [exp_c_correctness.py](../benchmarks/scripts/exp_c_correctness.py), [exp_d_l1_contention.py](../benchmarks/scripts/exp_d_l1_contention.py), [wf_replay_harness.py](../benchmarks/scripts/wf_replay_harness.py)

---

## 1. Executive Verdict and Go / No-Go Matrix

**P0 entry gate passed (`36/36` correctness probes in Experiment C, `0` false greens across all `WF-1`…`WF-6` runs).**

Measurements across a real 12-crate workspace (`baryon`: GPUI + `libsql` + `build.rs` + proc-macro), a 2-crate project (`vangers-srv`), and our self-contained 5-crate fixture (`erythro-bench-ws`) validated the P0 core and **decisively rejected** the most expensive P1 assumption (local synchronous per-test LLVM coverage):

| Hypothesis / Component | Verdict | Empirical Basis from Step 0 |
|---|---|---|
| **P0 entry gate (L2/L3 correctness)** | **GO** | `36/36` Experiment C probes matched; reproduced all traps (`cfg(clippy)`, `dev-dependencies` unification, `build.rs` with 0 compiler messages, `--locked`, and shared `target/` false green across worktrees). |
| **1 shared L2 lane (`check` + `clippy` sequentially) per `(worktree, toolchain)`** | **GO** | On `baryon`, saves **40 s** cold start and **2.15 GiB** disk vs separate lanes for only **20–49 ms** warm overhead; concurrent `check` + `clippy` on one lane hit `3/3` lock waits. |
| **Speculative background L2** | **GO** | On `baryon`, warm L2 edits take **0.67–1.94 s** (leaf/base crate) and **3.46–3.91 s** (feature) — cleanly hidden behind typical `1.5–4.0 s` LLM think-time pauses. |
| **Private child `rust-analyzer` LSP per worktree (`SemanticBackend`)** | **GO** | On `baryon`, `rust-analyzer` consumes **5.90 GiB PSS** (`BuildData` = **20.36 s**), and killing the idle process returns **100% RSS (`6.03 -> 0 GiB`)**; warm L1 delivers **28–36 ms** edits and **0.7–9.3 ms** navigation. |
| **L3 baseline: `rust-lld` + `cargo-nextest` + Stage-1 Cargo target pruning** | **GO** | On `baryon`, `rust-lld` links **4–7x faster** than GNU `ld` (`1.86 s` vs `13.37 s`); `nextest` executes tests **2.2x faster** (`3.53 s` vs `7.78 s`, avoiding a flaky timeout hit by `cargo test`). Warm `no_run` on a base API edit is `6.42 s > 5 s` ⇒ pruning Cargo targets before build is mandatory. |
| **Local synchronous per-test LLVM coverage in P1** | **NO-GO** | Negative net savings on **all 3 repos** (`-0.21 s`, `-1.35 s`, `-6.22 s`), **`N_break_even = inf`**. On `baryon`, adds **+12.6 GiB** disk (24.2 GiB total) and **195 s** for just 60/427 tests (~15 min projected full map). Dropped from the P1 local hot path. |
| **Automatic pure unit-test result caching in P1** | **NO-GO (defer to P2)** | Unit-test share is `<5%` (`1.75%`) on `erythro-bench-ws`; `22–24%` on `vangers-srv` and `baryon`, where `nextest` already keeps total execution at `3.5 s` and purity is unverified. |
| **Compact agent output (`WF-1`…`WF-6`)** | **GO** | **2.56x–2.63x** overall token reduction (up to **6.21x** on `WF-5`) with `0` false greens. |
| **`agent_wait_ms >= 2x` gate on micro-fixture (`erythro-bench-ws`)** | **NO-GO on micro-crates** | On 30 ms crates, wait ratio is `1.09x–1.13x` (dominated by un-speculated `550 ms` doctest and LSP overhead). Use `erythro-bench-ws` for correctness & token gates, and a real medium workspace (`baryon`) for the `>= 2x` wait speedup gate. |

### Explicitly Not Measured on This Machine
- Not installed and not benchmarked: `mold`, `wild`, `nightly` + `rustc_codegen_cranelift`, `cargo-affected`.
- Embedded `ra_ap_*` worker was not built or benchmarked (P0 uses private `rust-analyzer` LSP).
- The 31-crate `photocraft` workspace passed `cargo metadata` readiness checks but was not run through the full Experiment A cold-build matrix (3 distinct repo scales were already captured via `erythro-bench-ws`, `vangers-srv`, and `baryon`).

---

## 2. Experiment C — Correctness and Cargo Traps

Result: **`36/36` probes matched** across [small-crate](../benchmarks/fixtures/small-crate/Cargo.toml) (9 tests) and [erythro-bench-ws](../benchmarks/fixtures/erythro-bench-ws/Cargo.toml) (5 crates, 16 tests, 18 with `extra`).

Empirically reproduced findings:
1. **`clippy` is not a superset of `check`:** with `feature = "clippy-trap"` (`#[cfg(not(clippy))]`), `cargo clippy` exited `0` while `cargo check` exited `101`.
2. **`dev-dependencies` feature unification (resolver v2):** with `feature = "dev-trap"`, `cargo check --all-targets` exited `0` while `cargo check --lib` exited `101` (`E0425`).
3. **`cfg(test)` + features divergence:** `--lib --features extra` (`0`) and `--tests` (`0`) passed, while `--tests --features extra` failed (`101`).
4. **`build.rs` failure (`ERYTHRO_BUILD_MODE=fail`):** Cargo JSON emitted `build_finished: [False]` with **`compiler_messages: 0`** — confirming this would become a false green without explicit `build_error` handling.
5. **Shared `target/` across two worktrees produced a reproducible false green** (`unsafe shared-target false green: True`), while isolated `target/` directories caught the regression (`quotes_trimmed_reading`, exit `101`).
6. **`--locked` protects `Cargo.lock`:** manifest divergence failed (`101`) with `lockfile_unchanged: True`.
7. **`OnceLock` and doctests:** in single-process `libtest`, the second test observed the first test's initialization (`{'alpha': 'alpha', 'beta': 'alpha'}`), while per-process invocations saw isolated initializers (`alpha` / `beta`). A public API break in `core` broke `leaf_a`/`leaf_b` (`E0616`) and doctest `Reading`, while `cargo check -p core` passed (`0`).
8. **Coverage staleness counterexample (`dyn Parser`):** swapping a factory from `ParserA` to `ParserB` passed without editing any test; a subsequent bug in `ParserB` broke 6 tests.

---

## 3. Experiment A — Cargo L2/L3 and Linker Matrix

Settings: `--jobs 12`, `--repeats 3`, `--cold-repeats 1`, without `--timings` (preserving real lock behavior); `Link ∪` measures the union of linker intervals via [linker_timer_wrapper.sh](../benchmarks/scripts/linker_timer_wrapper.sh).

### L2 Summary (p50, ms)

| Scenario | `erythro-bench-ws` (5 crates) | `vangers-srv` (2 crates) | `baryon` (12 crates, GPUI + libsql) |
|---|---:|---:|---:|
| `check --workspace` cold (disk Δ) | 164.5 ms (12.4 MiB) | 4,475 ms (150 MiB) | **46,287 ms (2,149 MiB)** |
| `check --workspace` warm no-op | 12.6 ms | 36.4 ms | **594 ms** |
| `check -p <leaf>` / `--workspace` private edit | 30.5 / 31.3 ms | 324 / 246 ms | **671 / 705 ms** |
| `check --workspace` base crate API edit | 54.3 ms | — | **1,733 ms** |
| `check --workspace` `build.rs` edit | 116.6 ms | — | **1,546 ms** |
| `check --workspace` feature edit | 32.6 ms | — | **3,464 ms** (+89 MiB) |
| `clippy --workspace` private / API edit | 50.0 / 75.1 ms | 527 / — ms | **699 / 1,944 ms** |
| `clippy --all-targets` private / API / feature | 76.3 / 99.0 / 76.7 ms | 499 / — / — ms | **699 / 2,038 / 3,911 ms** |

### `check <-> clippy` Switching on `baryon` (Shared vs Separate Lanes)

| Lane Policy | Cold `check` | Initial `clippy` (+disk) | Warm `check` / `clippy` / `check_again` | Concurrent `check + clippy` (pair / lock waits) |
|---|---:|---:|---:|---:|
| **Shared** (1 `target/`) | 42.4 s (2.15 GiB) | **3.88 s (+119 MiB)** | 677 / 728 / 606 ms | 1,274 ms (**3/3 waits**) |
| **Separate** (2 `target/`) | 44.1 s (2.15 GiB) | 43.4 s (**+2.15 GiB**) | 656 / 679 / 573 ms | 863 ms (3/3 waits on `$CARGO_HOME`) |
| **Shared `build-dir`** | 42.3 s (2.15 GiB) | **3.70 s (+119 MiB)** | 665 / 705 / 602 ms | 1,279 ms (3/3 waits) |

**Takeaway:** one persistent L2 lane per `(worktree, toolchain)` with sequential execution inside the lane saves 40 s cold start and 2 GiB disk per worktree at <50 ms warm overhead.

### L3 Summary on `baryon` (p50, ms; L3 disk = **11.90 GiB**, feature edit = **+5.78 GiB**)

| L3 Mode (`baryon`) | Total p50 | Non-link build | Link ∪ (Σ) | Discovery | Test Exec | Peak PSS |
|---|---:|---:|---:|---:|---:|---:|
| `no_run` (`rust-lld`) cold | 90,433 ms | 71,277 ms | 19,156 ms | — | — | 7.45 GiB |
| `no_run` (`rust-lld`) private | **3,052 ms** | 1,204 ms | **1,840 ms** (3,395) | — | — | 6.53 GiB |
| `no_run` (`rust-lld`) api | **6,416 ms** | 1,733 ms | **4,663 ms** (9,507) | — | — | 7.26 GiB |
| `no_run` (`rust-lld`) generic | **9,183 ms** | 1,641 ms | **7,542 ms** (13,576) | — | — | 8.03 GiB |
| `cargo test` (`rust-lld`) private | 10,699 ms | 1,052 ms | 1,865 ms | — | **7,782 ms** | 6.66 GiB |
| `cargo nextest` (`rust-lld`) private | **6,809 ms** | 1,351 ms | 1,807 ms | 73 ms | **3,526 ms** | 6.43 GiB |
| `cargo nextest` (`rust-lld`) api | **10,476 ms** | 2,034 ms | 4,902 ms | 78 ms | **3,461 ms** | 7.37 GiB |
| `cargo test` (GNU `ld`/`bfd`) private | 22,566 ms | 1,019 ms | **13,370 ms** (22,799) | — | 8,170 ms | 6.57 GiB |
| `cargo test` (GNU `ld`/`bfd`) api | 25,633 ms | 872 ms | **17,125 ms** (58,983) | — | 7,687 ms | 9.51 GiB |

Additional findings on `baryon`:
- **Linking dominates warm L3 builds even with `rust-lld`:** **60–82%** of `no_run` wall time (`1.84–7.54 s` critical path).
- **`cargo test` hit a real flaky async UI timeout** (`1/3` `build_rs` runs in `authenticator-ui`), whereas `nextest` passed `3/3` and ran 2.2x faster.
- **`cargo test --doc`** failed on 3 pre-existing broken doctests in `proton-pass-derive` (`1.38 s`), reinforcing that doctests must be an explicit separate step.

---

## 4. Experiment B — Per-Test LLVM Coverage Break-Even

Measured with [exp_b_coverage.py](../benchmarks/scripts/exp_b_coverage.py) (after adding `sysroot/lib` to `LD_LIBRARY_PATH` so proc-macro crate test binaries load `libstd-*.so`):

| Metric | `erythro-bench-ws` (12/12) | `vangers-srv` (118/118) | `baryon` (60/427 sample) |
|---|---:|---:|---:|
| Baseline / LLVM artifacts | 80 / 82 MiB | 398 / 436 MiB | **11.6 / 12.6 GiB (24.2 GiB total)** |
| Cold coverage map build | 0.53 s | 38.89 s | **195.26 s** (~15 min for 427 tests) |
| Summed `profraw` / peak / SQLite | 14 KB / 3 KB / 32 KB | 82.5 MB / 1.1 MB / 201 KB | **210.8 MB / 5.0 MB / 229 KB** |
| Warm edit: full L3 (test share) | 0.16 s (3.9%) | 0.66 s (23.6%) | **11.18 s** (25.6%; build `8.32 s`) |
| Warm edit: selected + sync update | 0.37 s (1/12) | 2.01 s (3/118) | **17.40 s** (1/60; update `9.08 s`) |
| Net savings per edit | **-0.21 s** | **-1.35 s** | **-6.22 s** |
| **`N_break_even` & verdict** | **`inf` — NO-GO** | **`inf` — NO-GO** | **`inf` — NO-GO** *(INCONCLUSIVE due to `--max-tests`, clearly negative economics)* |

**Takeaway:** immediate `.profraw` deletion keeps peak profile storage tiny (`<= 5 MB`) and SQLite index small (`<= 230 KB`), but maintaining a second instrumented LLVM lane (+100% disk and 6–9 s rebuild per edit) destroys local break-even.

---

## 5. Experiment D — Private `rust-analyzer` LSP, PSS, and Worktree Contention

| Metric | `erythro-bench-ws` (5 crates) | `baryon` (12 crates, GPUI + libsql) |
|---|---:|---:|
| `initialize` / `ProjectLoad` | 29.2 / 166.2 ms | 9.4 / 445.4 ms |
| **`BuildData` / `SemanticReady`** | 126.6 / 1,828 ms | **20,358 / 27,542 ms** |
| **RA tree peak PSS / Idle RSS -> post-kill** | 681 MiB / 718 -> **0 MiB** | **5,897 MiB / 6,032 -> 0 MiB** |
| Warm L1: `syntax` / `body` / `public_signature` (p50) | 3.6 / 3.3 / 2.9 ms | **35.9 / 28.3 / 29.9 ms** |
| Warm L1: `outline` / `symbol` / `references` / `implementations` | 0.28 / 0.25 / 0.23 / 0.17 ms | **0.98 / 0.69 / 1.84 / 1.11 ms** |
| Warm L1: `expand_macro` / `search_api` | 9.05 / 0.61 ms | **9.33 / 294.3 ms** (p95 746 ms) |
| 20 rapid edits / `killpg` cancel | 19/20 coalesced, 16 ms CPU wasted | **19/20 coalesced, 555 ms CPU wasted (0.3%)** |
| L2+L3 contention: 1 worktree (L2 p50/p95, lock p95, PSS, disk) | 51.5 / 58.5 ms, 47 ms, 387 MiB, 82 MiB | **1.46 / 7.25 s, lock 5.25 s, 7.87 GiB, 13.6 GiB** |
| L2+L3 contention: 2 worktrees (L2 p50/p95, lock p95, PSS, disk) | 53.8 / 201 ms, 50 ms, 661 MiB, 165 MiB | **1.83 / 10.66 s, lock 8.61 s, 13.22 GiB, 29.4 GiB** |

**Takeaways:**
- `BuildData` takes **20.4 s** on `baryon` — must be an explicit scheduled graph vertex.
- 6 GiB PSS per active `rust-analyzer` and 13.2 GiB PSS / 29.4 GiB disk across 2 concurrent worktrees prove that process isolation, idle termination, and strict resource quotas are P0 requirements.
- Semantic navigation (`outline`, `symbol`, `references`, `implementations`, `expand_macro`) stays within **1–10 ms** even on a 12-crate workspace.

---

## 6. AI-Workflow Replay Harness (`WF-1`…`WF-6`)

Run via [wf_replay_harness.py](../benchmarks/scripts/wf_replay_harness.py) on `erythro-bench-ws` across LLM think-time pauses `1.5 s`, `4.0 s`, `8.0 s` (36 runs: 6 workflows × 2 modes × 3 pauses):

- **Correctness:** `0` false greens, `0` missed regressions, `0` unexpected outcomes, `0` `Cargo.lock` mutations.
- **Context reduction (bytes / estimated tokens ≈ `bytes/4`):** **2.56x–2.63x** overall (passes `>= 2x` gate):

| Workflow (4.0 s pause) | Baseline wait / tokens | Simulated `erythro` wait / tokens | Token Reduction | Wait Speedup |
|---|---:|---:|---:|---:|
| **WF-1** (leaf bugfix) | 211 ms / 478 | 160 ms / 174 | **2.75x** | 1.32x |
| **WF-2** (cross-crate refactor) | 194 ms / 768 | 118 ms / 226 | **3.40x** | 1.65x |
| **WF-3** (borrowck / async) | 150 ms / 782 | 213 ms / 225 | **3.48x** | 0.70x *(LSP sync > 40 ms `cargo`)* |
| **WF-4** (macros / API) | 97 ms / 640 | 37 ms / 214 | **2.99x** | **2.61x** |
| **WF-5** (TDD + regression + doctest) | 905 ms / 2,499 | 928 ms / 403 | **6.21x** | 0.98x *(550 ms un-speculated `doctest`)* |
| **WF-6** (2 worktrees + `build.rs` + `clippy-trap`) | 714 ms / 1,207 | 535 ms / 558 | **2.16x** | 1.34x |

**P0 Engineering Takeaways:**
1. On 30–50 ms micro-crates, `erythro` excels on **token economy (2.6x–6.2x)**, not wait time; the `>= 2x` `agent_wait_ms` gate must be evaluated on a real medium workspace (`baryon`, where warm L2 is `0.7–3.9 s`).
2. `WF-3` proved `diagnostics.get` must not block on synchronous LSP round-trips when authoritative L2 is already ready.
3. `WF-5` proved `doctests` (`455 ms` on fixture, `1.38 s` on `baryon`) must be opt-in or scoped rather than unconditionally blocking every fast loop.
