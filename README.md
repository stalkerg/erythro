<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/banner-dark.svg">
    <img src="assets/banner-light.svg" alt="erythro" width="100%">
  </picture>
</h1>

**Your agent thinks. Cargo checks.**<br>
`erythro` is a local daemon that checks Rust edits in the background and returns compact JSON over the CLI or MCP.

## The Rust tax

- **Fight the lock.** `cargo check`, `cargo clippy`, `cargo test`. Add a watcher.
  On `baryon`, running check and Clippy together hit lock waits **3 times out of 3**.
- **Burn ~12,000 tokens on "passed."** One leaf edit on `baryon` bought the
  agent **48,273 bytes** of workspace `nextest` output.
- **Race the watcher.** Ask too soon and the last green might belong to the
  previous edit. Starting fresh hurts too: on `baryon`, cold `rust-analyzer`
  spent **20.4 s** just loading build data.

We took two ideas from [Blood](https://github.com/anomalyco/blood): aim for
sub-second feedback and make side effects visible. We kept **standard Rust**.
No new dialect. No `rustc` fork.

## Real numbers, not vibes

`baryon`: **12 crates**, GPUI, `libsql`, build scripts and a proc macro.
The replay simulates a **4.0 s LLM pause** before each check. No pause before
tests. These are **agent wait times**, not compiler speedups.

| Edit → request | Baseline → `erythro` wait | Speedup | Estimated tokens |
|---|---:|---:|---:|
| Base crate API → `check --workspace` | 1,638 ms → **5.4 ms** | **305×** | 351 → 27 (**13×**) |
| Leaf function body → `check --workspace` | 643 ms → **7.3 ms** | **88×** | 45 → 27 |
| Leaf → `nextest` (workspace → affected) | 6.55 s → **3.79 s** | **1.73×** | 12,069 → 26 (**464×**) |

The test row changes scope: `--mode affected` ran just the affected crate.
Output fell from **48,273 B to 101 B**. A partial run never earns a workspace pass.

- **Shorter turn?** At a **1.5 s** pause the leaf check still delivered a
  **5.08×** speedup. Pooled over both checks and the test run: **2.32×**
  at 4.0 s, **1.54×** at 1.5 s.
- **All `baryon` workflows** (MW-1…MW-4, both profiles): **11.4×** fewer
  estimated tokens overall, **3.0×** less output for diagnostics and navigation.
- **Tiny crates** (WF-1…WF-6): **3.41×** fewer estimated tokens overall,
  **2.28×** less output for diagnostics and navigation. On the 30 ms
  micro-fixture, agents waited **longer** with `erythro`.

**36/36 correctness probes matched.** Both replay suites recorded
**0 false greens** and **0 lockfile mutations**. WF-1…WF-6 had **0 missed regressions**.
Workspace tests passed: **101/101** at P1, **132/132** at [P2](https://github.com/stalkerg/erythro/commit/6875c2dfd419f873ca63b139e9fedac3ff82d4f8).

*Warm steady state. Wait excludes cold priming and simulated LLM pauses. Tokens ≈ bytes ÷ 4. [Baseline](docs/benchmarks.md) · [P1 replay](docs/p1-benchmarks.md)*

## What erythro does — and what it refuses to fake

- **L1 · Navigate.** A private `rust-analyzer` per worktree finds references,
  implementations and APIs pinned in `Cargo.lock`. Diagnostics are provisional.
  The daemon kills idle workers. On `baryon`, worker RSS fell from 6,032 MiB to **zero**.
- **L2 · Check.** Once edits settle in a trusted worktree, the daemon starts
  `cargo check --locked --workspace`. A matching request joins the run or picks
  up the result. Check and Clippy take turns on one lane per worktree and toolchain.
- **L3 · Test.** `--mode affected` prunes Cargo targets **before the build**
  (Stage 1), then runs `nextest` or falls back to Cargo. Use workspace mode
  with `--doctests` for the final verdict.
- **L4 · Dig deeper.** Run Miri, ASan, TSan or `cargo-mutants` on demand, or
  drive existing `proptest`, `loom` and `kani` harnesses. A missing tool returns
  `tool_unavailable` with an install hint. No matching targets? Also not a pass.

**Clippy passed. `cargo check` exited 101.** [Three lines of Rust](benchmarks/fixtures/erythro-bench-ws/crates/leaf-a/src/lib.rs#L24-L26)
reproduce it with `#[cfg(not(clippy))]` under `--features clippy-trap`. Check and Clippy share artifacts,
never verdicts. Reuse requires the same revision and an identical check spec.

**Cargo doesn't read a snapshot.** The daemon uses optimistic validation:
check touched files on request, then recheck inputs before publishing.
Edited mid-build? If you get `superseded`, let the edits settle and ask again.

**An empty Effect Footprint doesn't prove purity.** `erythro effects` follows
workspace code, flags likely I/O and direct `unsafe` sites, and reports gaps.
It's context for review, never a reason to skip tests or reuse a cached pass.

### What the agent sees

Compact CLI examples. Byte counts include the trailing newline.

`erythro check` · **107 B**

```json
{"auth":true,"cached":true,"errors":0,"level":"L2","rev":1,"scope":"workspace","status":"ok","warnings":0}
```

`erythro test --mode affected --touched parser/src/lib.rs` · **101 B**

```json
{"complete":false,"failed":0,"ms":590,"ok":false,"passed":21,"rev":1,"sel":"affected_crates:parser"}
```

**21 passed, zero failed, exit nonzero.** The rest of the workspace didn't run.
Use `--full` for exact spans, fixes and job IDs, or `--pretty` for human output.

## Install. Trust. Check.

### For developers

Linux, Rust 1.95+ and a native build toolchain:

```sh
cargo install --git https://github.com/stalkerg/erythro erythro-cli --locked
rustup component add rust-analyzer clippy
erythro doctor --pretty
```

For the test runner used above: `cargo install --locked cargo-nextest`.

In your workspace root, confirm the path with `erythro status --pretty`.
The daemon starts on demand but won't build until you grant trust.
**Review the code first.** `build.rs`, proc macros and tests can run code as you.

```sh
erythro trust
erythro check --wait-ms 120000 --pretty
```

After editing, repeat `--touched PATH` for every changed input. Before committing:

```sh
erythro check --workspace
erythro test --mode workspace --doctests
```

### For coding agents

Shell agents already get JSON. For MCP, let your client launch `erythro mcp`
over stdio. Six stateless tools, no workspace session to open:
`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_verify`, `rust_logs`.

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

**T3 Code** · Register a local stdio server named `erythro`:

```json
{ "command": "erythro", "args": ["mcp"] }
```

**Agent skill.** Copy [SKILL.md](skills/erythro/SKILL.md) into your project's
`.agents/skills/erythro/` for Codex or OpenCode, or `.claude/skills/erythro/` for
Claude Code. It teaches the agent when to use Cargo directly, how to pass
edits and why a partial run isn't green.

## Docs & license

[Getting started](docs/getting-started.md) · [Architecture](docs/architecture.md) ·
[Baseline benchmarks](docs/benchmarks.md) · [P1 replay](docs/p1-benchmarks.md) ·
[Agent skill](skills/erythro/SKILL.md)

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
