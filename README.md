<p align="center">
  <img src="assets/banner.svg" alt="erythro — Rust feedback at agent speed" width="100%">
</p>

**Your agent thinks. Cargo checks.**

`erythro` is a local Rust daemon for coding agents. It gives zero-column-counting `rust-analyzer` navigation and renames, offline locked-version API docs, background `cargo check`, affected-only test runs, and ~100-byte JSON instead of 30–48 KB of Cargo output.

## Why coding agents feel slow on Rust

- **Cargo lock fights.** `cargo check`, `cargo clippy`, `cargo test`, and file watchers all slamming into the same `target/` lock on every turn.
- **12,000 tokens just to hear "passed."** One small edit on a 12-crate workspace dumps **48 KB** of `nextest` output straight into the agent's context window.
- **Cold starts and stale greens.** Naive watchers race edits and report yesterday's pass; cold `rust-analyzer` burns **20+ seconds** just waking up.

Inspired by [Blood](https://github.com/anomalyco/blood)'s sub-second feedback and visible side effects — built straight on Cargo and `rust-analyzer`.

## What it saves

Reproducible zero-pause workflows measured with [realistic_bench.py](benchmarks/scripts/realistic_bench.py) on `erythro` (6 crates) and `BurntSushi/ripgrep` `14.1.1` (10 crates):

| Task | Raw Cargo / `rg` | `erythro` | Why |
|---|---:|---:|---|
| Find all callers of `CheckSpec::id` | `rg`: 282 lines (**95.4% noise**) · 28.2 KB | **13 exact refs** in **15 ms** · 1.3 KB | Compiler-resolved by symbol name (`--symbol CheckSpec::id`), **22× smaller** |
| Find all impls of `Flag` (`ripgrep`) | `rg`: 129 lines (11.6% noise) · 8.6 KB | **104 exact impls** in **4.8 ms** · 6.8 KB | Instant trait-graph query via pre-warmed `rust-analyzer` |
| Look up 6 locked crate APIs (no web) | `rg` over registry: 18 ms · 51.3 KB | **3.6 ms** · 8.7 KB (**6/6 resolved**) | One batched `erythro docs` call with exact `Cargo.lock` signatures & docs |
| Look up `std::collections::HashMap::entry` | `rg` over `rust-src`: 5.0 ms · 32.6 KB | **3.8 ms** · 668 B | **49× smaller** context, exact signature & doc comment |
| Cross-crate rename (`canonical_hash`) | Manual `rg` + multi-file edits | **151 ms** preview · **52 ms** apply | **9 edits / 5 files, 0 false edits** (comments/strings untouched) |
| Warm edit → check → test (**0 s pause**) | `cargo check` + `nextest`: **7.98 s** · 29.8 KB | **0.95 s** · 214 B | **8.4× faster** with zero artificial pause; runs affected crates only (`--mode affected`) |
| Warm edit → check (2 s agent turn) | `cargo check --workspace`: **251 ms** | **6.4 ms** · 107 B | Already finished in the background while the agent thought |

**Live coding-agent A/B test (`gpt-6.3-astra`, isolated worktrees):** when given `erythro` v0.5 without being told which tool to pick, the agent organically dropped **`rg` calls from 5–6 → 0**, switched 100% to by-symbol `erythro context` (`refs`, `impls`, `rename --apply`), and resolved 4 locked dependency APIs in one batched `erythro docs` call with zero web search.

*Full numbers, cold-start costs, memory (PSS), and reproducible commands: [Realistic benchmarks & A/B eval](docs/realistic-benchmarks.md) · [Baseline](docs/benchmarks.md) · [Multi-crate replay](docs/p1-benchmarks.md).*

## What it does

- **Docs (`erythro docs`)** — Query exact APIs, methods, macro-generated types, and doc comments across your workspace, `Cargo.lock` dependencies, and `std` (single or batch `erythro docs PATH1 PATH2`) — plus `erythro docs --self` so coding agents discover `erythro`'s tools and your project's Rust edition/features in one call.
- **Navigate & Rename (`rust-analyzer`)** — Query definitions, references, trait impls, macro expansion, and cross-crate semantic rename **by symbol name** (`erythro context refs --symbol Config::secret`, `impls --symbol Handler`, `rename --symbol old_fn --to new_fn`) — zero line/column counting. `rust-analyzer` pre-warms in the background after `trust` (RAM-capped; `ERYTHRO_PREWARM_SEMANTIC=0` to disable) and idle workers shut down automatically to free all RAM.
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
cargo install erythro --locked          # or: cargo binstall erythro
rustup component add rust-analyzer clippy rust-src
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

Inside any Rust workspace, grant trust once (the daemon starts automatically on demand and never builds untrusted repos; linked git worktrees inherit trust from a trusted main repo, or run `erythro trust --dir ~/projects` once for a whole folder):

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
[Realistic benchmarks](docs/realistic-benchmarks.md) · [Baseline benchmarks](docs/benchmarks.md) · [Changelog](CHANGELOG.md) · [Agent skill](skills/erythro/SKILL.md)

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

MCP Registry: `mcp-name: io.github.stalkerg/erythro`
