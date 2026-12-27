<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
    <img src="assets/banner-light.svg" alt="erythro" width="100%">
  </picture>
</h1>

**Your agent thinks. Cargo checks.**

`erythro` is a local Rust daemon for coding agents. It pre-runs `cargo check` behind your edits, prunes affected tests before compiling, navigates symbols with `rust-analyzer`, and hands your agent ~100-byte JSON over CLI or MCP.

## The Rust tax

- **Cargo lock fights.** `cargo check`, `cargo clippy`, `cargo test` — plus a background watcher — all slamming into the same `target/` lock on every turn.
- **12,000 tokens to hear "passed."** One small edit on a 12-crate workspace dumps **48 KB** of `nextest` output straight into your agent's context window.
- **Stale greens and cold starts.** Naive file watchers race edits and hand back yesterday's pass; cold `rust-analyzer` burns **20+ seconds** just waking up.

Inspired by [Blood](https://github.com/anomalyco/blood)'s sub-second feedback and visible side effects — built straight on Cargo and `rust-analyzer`.

## Real numbers

Measured on `baryon`, a 12-crate Rust app (GPUI, `libsql`, build scripts, proc macros) with a 4-second agent turn between edits:

| What changed | Cargo / `nextest` | `erythro` | Speedup | Output |
|---|---:|---:|---:|---:|
| Shared API → workspace check | 1,638 ms | **5.4 ms** | **305×** | 1,404 B → **107 B** |
| Function body → workspace check | 643 ms | **7.3 ms** | **88×** | 180 B → **107 B** |
| Function body → tests (`affected`) | 6.55 s | **3.79 s** | **1.73×** | 48,273 B → **101 B** (**464×**) |

Across the full workspace suite: **11.4× fewer tokens** and **2.32× less waiting** (even on a fast 1.5 s turn, leaf checks still finish **5.1× faster**). Warm semantic queries average **~11 ms** with **2.7× less context** than `rg` plus reading source files.

*Warm steady-state agent wait times (excluding cold priming and simulated LLM pauses). Tiny single-crate repos are already near-instant under raw Cargo; `erythro` shines on multi-crate workspaces. Full data: [Baseline](docs/benchmarks.md) · [Replay benchmarks](docs/p1-benchmarks.md).*

## Four levels. Zero false greens.

- **L1 · Semantic context (`rust-analyzer`)** — Instant definitions, references, trait impls, and locked crate APIs per worktree. Idle workers shut down automatically and give all their RAM back.
- **L2 · Speculative checks (`cargo check` & `clippy`)** — Starts checking as soon as edits settle. When the agent asks, the result is already waiting — or it attaches to the in-flight run instead of fighting locks.
- **L3 · Affected tests (`nextest` / `cargo test`)** — Prunes the Cargo crate graph *before building*, running only affected crates while iterating, then full workspace + doctests before you merge.
- **L4 · Deep verification** — Run Miri, ASan, TSan, `cargo-mutants`, or drive your existing `proptest`, `loom`, and `kani` harnesses on demand through one uniform tool.

**Built for trust, not shortcuts:**

- **Clippy is not `cargo check`.** They share build artifacts, never verdicts — [three lines of Rust](benchmarks/fixtures/erythro-bench-ws/crates/leaf-a/src/lib.rs#L24-L26) under `--features clippy-trap` make Clippy pass while `cargo check` fails.
- **Revision-locked results.** Every edit bumps the workspace revision and re-checks inputs before publishing. Mid-build edits return `superseded` instead of slipping a stale green past your agent.
- **Effect Footprint (`erythro effects`).** Traces call graphs across your workspace to flag likely I/O, FFI, and direct `unsafe` sites before code review.

## What the agent sees

`erythro check` · **107 B**

```json
{"auth":true,"cached":true,"errors":0,"level":"L2","rev":1,"scope":"workspace","status":"ok","warnings":0}
```

`erythro test --mode affected --touched parser/src/lib.rs` · **101 B**

```json
{"complete":false,"failed":0,"ms":590,"ok":false,"passed":21,"rev":1,"sel":"affected_crates:parser"}
```

Fast signal without false confidence: partial runs return `complete: false` and exit nonzero so an agent never mistakes an affected-crate run for a full workspace pass. Pass `--full` for exact spans and fixes, or `--pretty` for human terminal output.

## Install. Trust. Check.

### For developers

Linux (`x86_64`, `aarch64`) or macOS (Apple Silicon), Rust 1.95+, and a native build toolchain:

```sh
cargo install --git https://github.com/stalkerg/erythro erythro-cli --locked
rustup component add rust-analyzer clippy
erythro doctor --pretty
```

Prebuilt Linux and macOS binaries are also on [GitHub Releases](https://github.com/stalkerg/erythro/releases). Recommended test runner: `cargo install --locked cargo-nextest`.

Inside any Rust workspace, grant trust once and run your first check (the daemon starts automatically on demand and never builds untrusted repos):

```sh
erythro trust
erythro check --wait-ms 120000 --pretty
```

Before committing:

```sh
erythro check --workspace
erythro test --mode workspace --doctests
```

### For coding agents

CLI agents get compact JSON out of the box. To wire MCP and install the agent skill in one command (preview first with `--dry-run`):

```sh
erythro setup --client codex --pretty           # or: claude, opencode, t3, all
erythro setup --client claude --scope project --pretty
```

Or configure `erythro mcp` manually as a local stdio server — six stateless tools (`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_verify`, `rust_logs`), zero session boilerplate:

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

**Agent skill:** Copy [SKILL.md](skills/erythro/SKILL.md) into `.agents/skills/erythro/` (Codex / OpenCode) or `.claude/skills/erythro/` (Claude Code) so your agent uses `erythro` automatically after edits.

## Docs & license

[Getting started](docs/getting-started.md) · [Architecture](docs/architecture.md) ·
[Baseline benchmarks](docs/benchmarks.md) · [Replay benchmarks](docs/p1-benchmarks.md) ·
[Changelog](CHANGELOG.md) · [Agent skill](skills/erythro/SKILL.md)

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
