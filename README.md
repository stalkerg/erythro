<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
    <img src="assets/banner-light.svg" alt="erythro" width="100%">
  </picture>
</h1>

**Your agent thinks. Cargo checks.**

`erythro` is a local Rust daemon for coding agents. It checks your edits in the background while the agent thinks, runs only the tests your change touched, gives instant `rust-analyzer` navigation, and returns ~100-byte JSON instead of 48 KB of Cargo output.

## Why coding agents feel slow on Rust

- **Cargo lock fights.** `cargo check`, `cargo clippy`, `cargo test`, and file watchers all slamming into the same `target/` lock on every turn.
- **12,000 tokens just to hear "passed."** One small edit on a 12-crate workspace dumps **48 KB** of `nextest` output straight into the agent's context window.
- **Cold starts and stale greens.** Naive watchers race edits and report yesterday's pass; cold `rust-analyzer` burns **20+ seconds** just waking up.

Inspired by [Blood](https://github.com/anomalyco/blood)'s sub-second feedback and visible side effects — built straight on Cargo and `rust-analyzer`.

## Benchmarks

Measured on a real 12-crate Rust app (GPUI, `libsql`, build scripts, proc macros) while an agent pauses 4 seconds between edits:

| What changed | Cargo / `nextest` | `erythro` | Speedup | Output |
|---|---:|---:|---:|---:|
| Shared API → workspace check | 1,638 ms | **5.4 ms** | **305×** | 1,404 B → **107 B** |
| Function body → workspace check | 643 ms | **7.3 ms** | **88×** | 180 B → **107 B** |
| Function body → affected tests | 6.55 s | **3.79 s** | **1.73×** | 48,273 B → **101 B** (**464×**) |

Across the full suite: **11.4× fewer tokens** and **2.3× less waiting** (even on a 1.5 s turn, checks still finish **5.1× faster**). Warm symbol lookups average **~11 ms** with **2.7× less context** than `rg` plus reading files.

*Warm workspace measurements. Full data and methodology: [Baseline](docs/benchmarks.md) · [Replay benchmarks](docs/p1-benchmarks.md).*

## What it does

- **Docs (`erythro docs`)** — Query exact APIs, signatures, methods, and doc comments across your workspace, `Cargo.lock` dependencies, and `std` by path or keyword — plus `erythro docs --self` so coding agents can discover `erythro`'s tools and your project's Rust edition/features in one call.
- **Navigate (`rust-analyzer`)** — Instant definitions, references, trait impls, macro expansion, and locked-crate API search per worktree. Idle workers shut down automatically and free all their RAM.
- **Check (`cargo check` & `clippy`)** — Starts checking the moment edits land on disk. By the time your agent asks, the result is already waiting — or it joins the in-flight build instead of fighting locks.
- **Test (`nextest` / `cargo test`)** — Inspects the Cargo graph *before compiling* and runs only the affected crates and targets (`--test`, `--bin`, `--lib`) during iteration, with full workspace + doctests when you're ready to commit.
- **Verify (`miri`, sanitizers, `cargo-mutants`, `proptest`, `loom`, `kani`)** — Deep verification on demand behind the same CLI and MCP tools.

## Why you can trust the green

- **Clippy never replaces `cargo check`.** They share build caches, never verdicts (`#[cfg(not(clippy))]` can pass Clippy and fail `cargo check`).
- **No stale results.** Every edit bumps the revision; mid-build edits never slip yesterday's pass through.
- **Effect Footprint (`erythro effects`).** Traces call graphs across your workspace to flag I/O, FFI, and `unsafe` before code review.

## What the agent sees

`erythro check` · **107 B**

```json
{"auth":true,"cached":true,"errors":0,"level":"L2","rev":1,"scope":"workspace","status":"ok","warnings":0}
```

`erythro test --mode affected --touched parser/src/lib.rs` · **101 B**

```json
{"complete":false,"failed":0,"ms":590,"ok":false,"passed":21,"rev":1,"sel":"affected_crates:parser"}
```

21 tests ran and passed — exit code is still nonzero (`complete: false`), so an agent never mistakes a fast partial run for a full workspace pass. Add `--full` for exact compiler spans and fixes, or `--pretty` for human terminal output.

## Quick start

Linux (`x86_64`, `aarch64`) or macOS (Apple Silicon), Rust 1.95+:

```sh
cargo install --git https://github.com/stalkerg/erythro erythro-cli --locked
rustup component add rust-analyzer clippy
erythro doctor --pretty
```

Prebuilt binaries are also on [GitHub Releases](https://github.com/stalkerg/erythro/releases). Recommended test runner: `cargo install --locked cargo-nextest`.

### Connect your coding agent

Wire MCP and install the agent skill in one command (preview first with `--dry-run`):

```sh
erythro setup --client codex --pretty           # or: claude, opencode, t3, all
erythro setup --client claude --scope project --pretty
```

<details>
<summary>Manual MCP configuration (Claude Code, Codex, OpenCode, T3 Code)</summary>

Seven stateless stdio tools (`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_docs`, `rust_verify`, `rust_logs`), zero session setup:

**Claude Code**

```sh
claude mcp add erythro -- erythro mcp
```

**Codex** · `~/.codex/config.toml`

```toml
[mcp_servers.erythro]
command = "erythro"
args = ["mcp"]
tool_timeout_sec = 600
```

**OpenCode** · `opencode.json`

```json
{
  "mcp": {
    "erythro": { "type": "local", "command": ["erythro", "mcp"], "enabled": true }
  }
}
```

**T3 Code** · Local stdio server named `erythro`:

```json
{ "command": "erythro", "args": ["mcp"] }
```

</details>

### Use from your terminal

Inside any Rust workspace, grant trust once (the daemon starts automatically on demand and never builds untrusted repos):

```sh
erythro trust
erythro check --wait-ms 120000 --pretty
```

Before committing:

```sh
erythro check --workspace
erythro test --mode workspace --doctests
```

## Docs & license

[Getting started](docs/getting-started.md) · [Architecture](docs/architecture.md) ·
[Baseline benchmarks](docs/benchmarks.md) · [Replay benchmarks](docs/p1-benchmarks.md) ·
[Changelog](CHANGELOG.md) · [Agent skill](skills/erythro/SKILL.md)

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
