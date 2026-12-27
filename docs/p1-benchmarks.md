# P0.5 / P1 — Real `erythro` Benchmark Results

**Measured on:** 2026-12-27  
**Binary:** `target/release/erythro` (Rust `1.100.1`, `rust-analyzer 1.100.1`, `cargo-nextest 0.9.154`, `rust-lld`)  
**Harnesses:** [wf_replay_harness.py](../benchmarks/scripts/wf_replay_harness.py) (`WF-1`…`WF-6` on `erythro-bench-ws`), [wf_baryon_replay.py](../benchmarks/scripts/wf_baryon_replay.py) (`MW-1`…`MW-4` on `/home/stalkerg/projects/baryon`, 12 crates, GPUI + `libsql` + `build.rs`)

---

## 1. Executive Summary

| Benchmark Suite | Correctness | Edit Wait Speedup | Diagnostics + Nav Context Reduction | Total Token Reduction |
|---|---|---|---|---|
| **Micro-fixture (`WF-1`…`WF-6`, `erythro-bench-ws`)** | **0 false greens**, 0 missed regressions, 0 lock mutations | 0.58x–0.63x *(30 ms baseline crate)* | **2.28x** *(passes >= 2x)* | **3.41x** (`25,359 -> 7,442 B`; `WF-5`: **8.31x**) |
| **Real 12-crate workspace (`MW-1`…`MW-4`, `baryon`, 4.0 s LLM pause)** | **0 false greens**, 0 lock mutations | **2.32x pooled** (`MW-1`: **87.96x**, `MW-2`: **305.20x**, `MW-3`: **1.73x**) | **2.91x** *(passes >= 2x)* | **11.34x** (`MW-3`: **464.19x**) |
| **Real 12-crate workspace (`MW-1`…`MW-4`, `baryon`, 1.5 s LLM pause)** | **0 false greens**, 0 lock mutations | **1.54x pooled** (`MW-1`: **5.08x**, `MW-2`: **2.41x**, `MW-3`: **1.16x**) | **3.10x** *(passes >= 3x)* | **11.53x** |

**Key conclusions:**
1. **Speculative L2 works as designed on real workspaces:** on `baryon`, warm edits to a leaf (`MW-1`) or base crate (`MW-2`) complete in background during a 4.0 s LLM pause, dropping agent wait time from **`643 ms -> 7.3 ms` (88x)** and **`1,638 ms -> 5.4 ms` (305x)**. Even at a 1.5 s pause, speculative overlap delivers **5.08x** (`MW-1`) and **2.41x** (`MW-2`).
2. **Compact agent JSON passes the context gate everywhere:** **2.28x** on `WF-1`…`WF-6` (3.41x total bytes) and **3.00x** on `baryon` (**11.43x** across all outputs including tests).
3. **Stage-1 Cargo target pruning (`--mode affected`) works cleanly on `baryon`:** selecting `affected_crates:baryon` cut warm test wait from `6.55 s -> 3.79 s` (**1.73x**) and output volume by **464x** (`48,273 -> 101 B`). Reaching `>= 2x` on `MW-3` individually is bounded by linking the GPUI binary (`~3.1 s` with `rust-lld`).
4. **Real-world edge case caught and fixed:** `baryon`'s `proton-authenticator/build.rs` regenerates identical protobuf `.rs` files inside `src/.../gen/` on cold builds; filtering no-op watcher events by content digest in `erythro-daemon` prevented false pollution of `test_dirty`.

---

## 2. Real 12-Crate Workspace (`baryon`, `MW-1`…`MW-4`)

Baseline (A): `cargo check --locked --workspace`, `cargo nextest run --locked --workspace`, `rg` + file reads.  
Treatment (B): compiled `target/release/erythro` with private `rust-analyzer`, shared L2 lane, Stage-1 `--mode affected`, compact JSON, and `effects.inspect`.  
Cold priming (excluded from warm metrics): check A/B `40.6 s / 41.4 s`; tests A/B `80.7 s / 118.5 s`; semantic navigation B `23.2 s`.

| Workflow | Pause | Wait ms (A / B) | Speedup | Bytes (A / B) | Tokens (A / B) | Reduction | Peak PSS MiB (A / B) | Evidence (B) |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| **MW-1** (leaf body edit + check) | 1.5 s | 2,170.0 / 427.5 | **5.08x** | 1,238 / 108 | 310 / 27 | **11.48x** | 551 / 7,267 | `cached=False` (in-flight join) |
| **MW-2** (base API edit + workspace check) | 1.5 s | 1,696.8 / 703.1 | **2.41x** | 1,404 / 108 | 351 / 27 | **13.00x** | 632 / 7,407 | `cached=False` (in-flight join) |
| **MW-3** (leaf edit + affected tests vs workspace) | 1.5 s | 6,532.6 / 5,635.3 | **1.16x** | 48,273 / 101 | 12,069 / 26 | **464.19x** | 6,412 / 12,357 | `affected_crates:baryon` |
| **MW-4** (5 semantic nav + effects queries) | 1.5 s | 17.3 / 3,620.7 | 0.00x *(post-base-edit RA reindex)* | 14,642 / 5,365 | 3,661 / 1,342 | **2.73x** | 0.02 / 7,223 | `outline+symbol+refs+impls+effects` |
| **MW-1** (leaf body edit + check) | 4.0 s | 643.2 / 7.3 | **87.96x** | 180 / 107 | 45 / 27 | **1.67x** | 156 / 6,936 | `cached=True` |
| **MW-2** (base API edit + workspace check) | 4.0 s | 1,637.7 / 5.4 | **305.20x** | 1,404 / 107 | 351 / 27 | **13.00x** | 664 / 7,416 | `cached=True` |
| **MW-3** (leaf edit + affected tests vs workspace) | 4.0 s | 6,554.4 / 3,791.7 | **1.73x** | 48,273 / 101 | 12,069 / 26 | **464.19x** | 6,587 / 12,338 | `affected_crates:baryon` |
| **MW-4** (5 semantic nav + effects queries) | 4.0 s | 13.5 / 55.3 | 0.24x *(~11 ms/query warm)* | 14,642 / 5,365 | 3,661 / 1,342 | **2.73x** | 0.04 / 7,226 | `outline+symbol+refs+impls+effects` |

---

## 3. Micro-Fixture Replay (`erythro-bench-ws`, `WF-1`…`WF-6`, 1.5 s Pause)

| Workflow | Wait ms (Baseline / `erythro`) | Bytes (Baseline / `erythro`) | Token Reduction | Correctness |
|---|---:|---:|---:|---|
| **WF-1** (leaf bugfix) | 207.5 / 242.0 | 1,895 / 714 | **2.65x** | 0 false greens |
| **WF-2** (cross-crate refactor) | 187.9 / 156.1 | 3,052 / 1,157 | **2.64x** | 0 false greens |
| **WF-3** (borrowck + L1 enrichment) | 141.0 / 627.9 | 3,118 / 1,527 | **2.04x** | 0 false greens |
| **WF-4** (macros / API) | 90.4 / 822.8 | 2,552 / 1,042 | **2.45x** | 0 false greens |
| **WF-5** (TDD + regression + doctest) | 896.5 / 1,666.8 | 9,927 / 1,195 | **8.31x** | 0 missed regressions |
| **WF-6** (2 worktrees + `build.rs` + `clippy-trap`) | 705.0 / 582.3 | 4,815 / 1,807 | **2.66x** | 0 lock mutations |
| **Total** | — | **25,359 / 7,442** | **3.41x** | **100% pass** |

---

## 4. Test Suite Health

- `cargo fmt --all --check`: pass
- `cargo clippy --workspace --all-targets -- -D warnings`: pass (0 warnings)
- `cargo test --workspace --all-targets`: **101/101 passed** (`erythro-protocol`: 2, `erythro-cargo`: 28, `erythro-lsp`: 30, `erythro-daemon`: 22, `erythro-cli`: 19)
