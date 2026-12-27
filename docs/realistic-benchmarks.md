# Realistic Benchmarks & Live Coding-Agent A/B Evaluation

**Measured on:** 2026-12-28  
**Binary:** `target/release/erythro` (v0.5 codebase, Rust `1.101.0`, `rust-analyzer 1.101.0`, `cargo-nextest 0.9.154`)  
**Harness:** [realistic_bench.py](../benchmarks/scripts/realistic_bench.py)

Unlike synthetic replay benchmarks that assume a fixed multi-second pause before every check, this suite measures:

1. **Zero-pause deterministic workflows** on publicly reproducible Rust workspaces (`erythro` itself and `BurntSushi/ripgrep 14.1.1`) — local API documentation, semantic navigation noise vs `rg`, cross-crate rename, and warm edit → check → test loops (with both `0 s` pause and `2 s` turn overlap).
2. **Live coding-agent A/B runs** (`gpt-6.3-astra`, identical prompts, fresh isolated git worktrees) comparing standard tools (`cargo` + `rg`) against `erythro` v0.5 without instructing the agent which subcommands to pick.

---

## 1. Reproducible Benchmarks — `erythro` (6 crates)

Command:

```sh
python3 benchmarks/scripts/realistic_bench.py \
  --repo . \
  --erythro-bin target/release/erythro \
  --work-dir "$HOME/tmp/erythro-bench/erythro" \
  --suite-profile erythro --repeats 3 --overlap-secs 2.0 \
  --output-json "$HOME/tmp/erythro-bench/erythro.json" \
  --output-md "$HOME/tmp/erythro-bench/erythro.md"
```

- **Cold `rust-analyzer` warm-up (`trust` → `ready`):** **5.58 s** (PSS at ready: `1,075 MiB`; peak sampled private daemon tree during build/test: `3,372 MiB` PSS).
- **`Cargo.lock` mutations:** `0`.

### Local API Documentation (`erythro docs` vs `rg` over Cargo registry / `rust-src`)

| Query | `rg` time / output | `erythro docs` time / output | Size reduction | Resolved |
|---|---:|---:|---:|---:|
| Single: `serde_json::from_str` | 4.99 ms / 5.8 KB | **3.68 ms / 1.2 KB** | **4.8×** | 1/1 |
| Batch (6 locked APIs in 1 call) | 18.32 ms / 51.3 KB | **3.56 ms / 8.7 KB** | **5.9×** (5.1× faster) | 6/6 |
| Stdlib: `std::collections::HashMap::entry` | 4.95 ms / 32.6 KB | **3.83 ms / 668 B** | **49×** | 1/1 |
| Macro-defined: `syn::ItemFn` | 4.42 ms / 2.0 KB | **2.92 ms / 510 B** | **3.9×** | 1/1 |

### Semantic Navigation (`erythro context --symbol` vs `rg`)

| Symbol | `rg` lines | True refs | `rg` noise | `rg` time / output | `erythro` time / output | Size reduction | Trait impls |
|---|---:|---:|---:|---:|---:|---:|---|
| `CheckSpec::id` | 282 | **13** | **95.4%** | 3.49 ms / 28.2 KB | **14.87 ms / 1.3 KB** | **21.9×** | — |
| `SemanticBackend::rename` | 120 | **6** | **95.0%** | 3.43 ms / 13.7 KB | **10.33 ms / 629 B** | **21.7×** | — |
| `CargoBackend` | 14 | **12** | 14.3% | 4.54 ms / 1.3 KB | 5.98 ms / 1.1 KB | 1.1× | **2** in **3.69 ms** (232 B) |
| `WorkspaceSnapshot` | 14 | **14** | 0.0% | 3.64 ms / 1.2 KB | 7.19 ms / 1.3 KB | 0.9× | — |

On unique type names (`WorkspaceSnapshot`), `rg` and `rust-analyzer` return nearly identical output; on common method names (`CheckSpec::id`, `SemanticBackend::rename`), `rg` is **95% noise** while `erythro context refs --symbol` returns only compiler-resolved call sites in ~10–15 ms.

### Cross-Crate Semantic Rename

Renaming `canonical_hash` → `canonical_hash_bench_renamed` across 4 crates (`--symbol`, no line/col coordinates):

| `rg` candidates | Preview | Atomic `--apply` | Edits / files | False edits | Post-rename check |
|---|---:|---:|---:|---:|---|
| 9 lines (4.58 ms) | **150.7 ms** | **52.2 ms** | **9 edits / 5 files** | **0** *(control comments, strings & unrelated fields intact)* | **0 errors** |

### Warm Edit → Check → Test (Zero Artificial Pause vs 2 s Overlap)

Edited `choices` in `crates/erythro-cli/src/main.rs` (`cargo check --workspace --locked` + `cargo nextest run --workspace --locked` vs `erythro check` + `erythro test --mode affected`):

| Workflow | Artificial pause | Check time / output | Test time / output | Total time | Selection |
|---|---:|---:|---:|---:|---|
| Raw Cargo + nextest | 0 s | 251.0 ms / 195 B | 7.73 s / 29.8 KB | **7.98 s** | workspace |
| `erythro` (immediate) | **0 s** | 206.8 ms / 108 B | **746 ms / 106 B** | **0.95 s** (**8.4× faster**) | `affected_crates:erythro-cli` (`63 passed`, `complete=false`) |
| `erythro` (2 s turn overlap) | 2 s | **6.36 ms / 107 B** | **754 ms / 106 B** | **0.76 s wait** | `affected_crates:erythro-cli` (`63 passed`, `complete=false`) |

---

## 2. Reproducible Benchmarks — `BurntSushi/ripgrep` `14.1.1` (10 crates)

Public OSS workspace cloned at tag `14.1.1` (`--suite-profile ripgrep --skip-build-bench`):

- **Cold `rust-analyzer` warm-up (`trust` → `ready`):** **3.56 s** (PSS at ready: `1,035 MiB`).

| Benchmark | `rg` | `erythro` | Result |
|---|---:|---:|---|
| Batch docs (6 crates/APIs in 1 call) | 22.35 ms / 29.8 KB | **3.61 ms / 19.0 KB** | **6.2× faster**, 6/6 resolved APIs |
| Stdlib docs (`HashMap::entry`) | 5.04 ms / 32.6 KB | **3.33 ms / 668 B** | **49× smaller** |
| Macro docs (`syn::ItemFn`) | 3.58 ms / 2.0 KB | **3.14 ms / 410 B** | **4.9× smaller** |
| `Matcher` refs + trait impls | 77 lines (24.7% noise) / 6.5 KB | **58 refs in 6.55 ms** (4.8 KB) + **6 impls in 5.07 ms** (502 B) | Exact trait graph |
| `Flag` refs + trait impls | 129 lines (11.6% noise) / 8.6 KB | **114 refs in 7.76 ms** (7.5 KB) + **104 impls in 4.76 ms** (6.8 KB) | **104 impls in 4.8 ms** |
| Ambiguous names (`Searcher`, `Sink`, `Error`, `args`) | Dumps all matches | Safely reports ambiguity with candidates | Never guesses wrong symbol |
| Cross-crate rename (preview + apply) | 4 lines | **43.5 ms** preview + **28.9 ms** apply (**4 edits / 2 files, 0 false edits**) | Clean workspace check (258 ms) |

---

## 3. Live Coding-Agent A/B Evaluation (Control vs `erythro` v0.5)

Two realistic multi-step engineering tasks executed by the same model (`gpt-6.3-astra`, `reasoningEffort: medium`) in fresh isolated git worktrees of `erythro`:

- **Task A (Cross-crate audit + rename + new helper):** find all `SemanticBackend` impls and `DaemonConfig::max_pss_mb` + `worktree_id_for_path` usages, rename `worktree_id_for_path` → `worktree_key_for_path` across all crates, add `is_valid_worktree_key` with tests, pass Clippy and full workspace tests.
- **Task B (Locked dep API verification without web search + semantic audit + helper):** verify exact locked signatures/behavior for 4 dependency APIs (`blake3::Hasher::update`, `blake3::Hasher::finalize`, `notify::Config::with_follow_symlinks`, `tokio::sync::watch::Sender::send_modify`), find all `CheckSpec::id` refs and `DocsBackend` impls, implement `check_spec_fingerprint` with tests, pass Clippy and full workspace tests.

In Treatment runs, `erythro` was available normally with **no instruction forcing `rust_context`**.

| Task & Run | `rg` calls | `erythro context` calls | `erythro docs` calls | Rename method | Wall time *(cold worktree)* | Correctness |
|---|---:|---:|---:|---|---:|---|
| **Task A — Control** (`cargo` + `rg`) | 5 | 0 | 0 | Manual `sed`/`apply_patch` | 151.7 s | 230/230 pass, 0 warnings |
| **Task A — Treatment** (`erythro` v0.5) | **0** | **4** (`impls`, `refs`, `rename`) | 0 | **`erythro context rename --symbol --apply`** | **142.8 s** | 230/230 pass, 0 warnings |
| **Task B — Control** (`cargo` + `rg`) | 6 | 0 | 0 | — | **117.7 s** | 229/229 pass, 0 warnings |
| **Task B — Treatment** (`erythro` v0.5) | **0** | **5** (`refs`, `impls`) | **1 batch (4/4 APIs)** | — | 149.7 s | 229/229 pass, 0 warnings |

### Honest takeaways from the live A/B eval

1. **By-symbol navigation fixed tool adoption completely:** once `rust_context` / `erythro context` stopped requiring 1-based column counting and `rust-analyzer` pre-warmed automatically, organic semantic navigation jumped from **0% → 100%** (**0 `rg` calls** in both Treatment runs; the agent naturally chose `--symbol` for `impls`, `refs`, struct fields like `DaemonConfig::max_pss_mb`, and cross-crate `rename --apply`).
2. **Cold worktree cost is real:** on a brand-new, never-compiled git worktree doing a single final full-workspace build, `erythro` pays one-time `trust` + cold `rust-analyzer` + separate artifact-lane compile overhead (explaining why Task B Treatment took 149.7 s vs 117.7 s cold). `erythro`'s speed wins compound on **warm workspaces across multi-turn sessions**, as shown in Sections 1–2 (**8.4×** faster warm edit-check-test with zero pause, **21×–49×** smaller context on ambiguous refs and stdlib docs).
3. **One real cold-start bug caught and fixed from Task A Treatment:** the first `erythro context` call immediately after `erythro trust` hit the 10 s LSP request timeout while cold `rust-analyzer` finished indexing at ~11 s. Fixed in `v0.5.0` by giving cold `wait_ready()` a 6× readiness budget (60 s default) while keeping warm requests bounded at 10 s.
