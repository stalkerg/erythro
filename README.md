<p align="center">
  <img src="assets/banner.svg" alt="erythro — Rust feedback at agent speed" width="100%">
</p>

**Your agent thinks. Cargo checks.**

`erythro` is a local Rust daemon for coding agents. It checks your edits in the background while the agent thinks, runs only the tests your change touched, gives instant `rust-analyzer` navigation, and returns ~100-byte JSON instead of 48 KB of Cargo output.

## Why coding agents feel slow on Rust

- **Cargo lock fights.** `cargo check`, `cargo clippy`, `cargo test`, and file watchers all slamming into the same `target/` lock on every turn.
- **12,000 tokens just to hear "passed."** One small edit on a 12-crate workspace dumps **48 KB** of `nextest` output straight into the agent's context window.
- **Cold starts and stale greens.** Naive watchers race edits and report yesterday's pass; cold `rust-analyzer` burns **20+ seconds** just waking up.

Inspired by [Blood](https://github.com/anomalyco/blood)'s sub-second feedback and visible side effects — built straight on Cargo and `rust-analyzer`.

## What it saves

Measured on a 12-crate Rust workspace (GPUI, `libsql`, build scripts, proc macros) during a coding-agent loop (edit → ~4 s agent turn → check/test):

| Step | Raw Cargo / `rg` | `erythro` | Why |
|---|---:|---:|---|
| `cargo check --workspace` (shared crate changed) | **1.6 s** · 1.4 KB | **5 ms** · 107 B | Already finished in the background during the agent's turn |
| `cargo check --workspace` (single function changed) | **640 ms** · 180 B | **7 ms** · 107 B | Warm background cache, zero Cargo lock wait |
| `cargo nextest run` (single crate changed) | **6.6 s** · 48 KB (~12k tokens) | **3.8 s** · 101 B (~26 tokens) | Runs only affected crates; cuts 48 KB of test logs to 101 B |
| Find symbols, refs & impls (5 lookups) | `rg` + reading files · 14.6 KB | **~11 ms/query** · 5.4 KB | Warm `rust-analyzer` returns exact locations, not full files |

**Total across the loop:** **11× fewer tokens** and **2.3× less waiting** (even on a fast 1.5 s turn, checks still finish **5× faster**).

*Full numbers and reproducible harness: [Baseline](docs/benchmarks.md) · [Replay benchmarks](docs/p1-benchmarks.md).*

## What it does

- **Docs (`erythro docs`)** — Query exact APIs, methods, macro-generated types, and doc comments across your workspace, `Cargo.lock` dependencies, and `std` (single or batch `erythro docs PATH1 PATH2`) — plus `erythro docs --self` so coding agents discover `erythro`'s tools and your project's Rust edition/features in one call.
- **Navigate & Rename (`rust-analyzer`)** — Instant definitions, references, trait impls, macro expansion, and worktree-scoped semantic rename (`erythro context rename`) per worktree. Idle workers shut down automatically and free all their RAM.
- **Check (`cargo check` & `clippy`)** — Starts checking the moment edits land on disk. By the time your agent asks, the result is already waiting — or it joins the in-flight build instead of fighting locks.
- **Test (`nextest` / `cargo test`)** — Inspects the Cargo graph *before compiling* and runs only affected crates and targets (`--test`, `--bin`, `--lib`), with optional `.erythro.toml` setup/teardown hooks, custom env, and `--test-threads` for integration suites.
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
