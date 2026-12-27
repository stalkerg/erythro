<img src="assets/icon.svg" width="64" height="64" alt="">

# erythro

**An agent-native Rust verification and semantic context daemon.** Inspired by
[Blood](https://github.com/anomalyco/blood), erythro works with standard Rust.
It starts a locked Cargo check as edits settle, while your agent is thinking.
The next CLI or MCP request can reuse that work if the inputs still match.

- **Navigate** symbols, references, implementations and locked dependency APIs
  through a private rust-analyzer per worktree. Inspect likely effects and
  direct `unsafe` sites for review.
- **Check and test** with revision-aware Cargo diagnostics, Clippy, affected
  packages, nextest or Cargo, and explicit doctests.
- **Verify deeper** on demand with Miri, sanitizers, mutation testing and
  existing proptest, Loom or Kani harnesses.

## Measured on a real workspace

In the [P1 replay](docs/p1-benchmarks.md) on **baryon** (12 crates), with a
4-second simulated LLM pause, warm L2 **wait time** fell from 643 to 7.3 ms
for a leaf edit (**88×**) and from 1,638 to 5.4 ms for a base API edit
(**305×**). The pooled edit-and-test speedup was **2.32×**. Compact output
used about **3× fewer tokens** for diagnostics and navigation, **11× fewer**
including tests. The replay recorded **0 false greens**.

These numbers measure time waiting after the pause, not compiler throughput.
Cold builds and tiny workspaces can be slower.

## Install and try it

From this checkout on Linux with Rust 1.95+:

```sh
cargo install --path crates/erythro-cli --locked
erythro doctor --pretty
```

Review the workspace before granting trust: build scripts and proc macros
can execute code. This example uses erythro itself.

```sh
erythro trust
erythro check --wait-ms 120000
erythro test --mode affected --touched crates/erythro-cli/src/main.rs
erythro effects crates/erythro-cli/src/main.rs --symbol run
erythro verify discover
```

A pruned test run is **partial** and exits nonzero even if all selected tests
pass. Run `erythro test --mode workspace --doctests` for final verification.

The daemon starts on demand. Agents can use the same compact JSON from a
shell or connect six stateless tools via `erythro mcp`.

[Getting started and MCP setup](docs/getting-started.md) ·
[Agent skill](skills/erythro/SKILL.md) ·
[Architecture](docs/architecture.md) ·
[Baseline benchmarks](docs/benchmarks.md) ·
[P1 benchmarks](docs/p1-benchmarks.md)
