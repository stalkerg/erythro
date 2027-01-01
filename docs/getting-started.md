# Getting started with erythro

Install one binary. Humans can use `--pretty`, shell agents can parse one JSON
object per command, and MCP clients can launch the same binary over stdio.
All three use the same per-user daemon and workspace trust decisions.

## 1. Install and check the host

Use Linux (x86-64 or ARM64) or macOS on Apple Silicon. You'll need Cargo,
Rust and a native build toolchain for the projects you check. On macOS,
install the Xcode Command Line Tools with `xcode-select --install` if needed.

**From crates.io (recommended).** With Rust 1.95 or newer:

```sh
cargo install erythro --locked          # or: cargo binstall erythro
rustup component add rust-analyzer clippy rust-src
erythro doctor --pretty
```

**Prebuilt binary.** Download the matching `.tar.gz` from
[GitHub Releases](https://github.com/stalkerg/erythro/releases):
`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` or
`aarch64-apple-darwin`. Compare its SHA-256 digest with `SHA256SUMS.txt`,
extract the archive and run these commands **inside the extracted directory**:

```sh
mkdir -p "$HOME/.local/bin"
install -m 755 ./erythro "$HOME/.local/bin/erythro"
export PATH="$HOME/.local/bin:$PATH"
erythro doctor --pretty
```

**Build from a git checkout.**

```sh
git clone https://github.com/stalkerg/erythro.git
cd erythro
cargo install --path . --locked
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
erythro doctor --pretty
```

Both options include the [agent skill](#one-command-agent-setup) in the
binary. You don't need a checkout to install it.

`erythro doctor` prints JSON with `ok`, `tools`, `socket` and `reachable`.
It checks the host outside the checkout, without evaluating project toolchain
overrides, starting a daemon, building code or granting trust. An unreachable
daemon is normal before first use. Missing **required** tools cause a nonzero
exit; other missing tools come with install commands and do not fail the check.
Nothing is installed automatically.

For the full check, lint and navigation workflow, install Clippy and
rust-analyzer for the toolchain you use. The analyzer is needed for L1
navigation, not for Cargo checks. [Nextest](https://nexte.st/docs/installation/from-source/)
is recommended for tests; erythro can fall back to Cargo. On macOS you can
use [`brew install cargo-nextest`](https://formulae.brew.sh/formula/cargo-nextest)
instead of the Cargo install command below.

```sh
rustup component add clippy rust-analyzer
cargo install --locked cargo-nextest
erythro doctor --pretty
```

If your project pins Rust, check `erythro overview` **after trust** for the
resolved toolchain. Install components for that toolchain too, for example
`rustup component add --toolchain stable rust-analyzer clippy` for stable.

## 2. Review, trust and check a workspace

The commands below work in the erythro checkout. To use another project,
change to its Cargo workspace root first and substitute its packages and paths.

```sh
erythro status --pretty
```

Check that the displayed root is the one you intend to authorize. Review the
repository first: Cargo build scripts, procedural macros, tests and hooks in
`.erythro.toml` run as your user. An agent should ask the owner before trusting
an unfamiliar workspace. Once authorized:

```sh
erythro trust
erythro overview --pretty
erythro check --wait-ms 120000 --pretty
erythro check --clippy --deny-warnings --all-targets --wait-ms 120000
```

**Match CI's warning policy.** `--deny-warnings` makes compiler and Clippy
warnings fail the check. The last command above matches
`cargo clippy --workspace --all-targets --locked -- -D warnings`.
Without `--clippy`, the flag adds `-D warnings` to the compiler flags for
this check. It is off by default. To run the same Clippy check via MCP,
call `rust_check` with `deny_warnings: true`:

```json
{"command":"clippy","deny_warnings":true,"target_kinds":"all_targets","wait_ms":120000}
```

Match CI's features and target as well. MCP `target_triple` corresponds to
`--target`. Use `target_kinds` to select `default`, `lib`, `bins`, `tests` or
`all_targets`. The shorthand `all_targets: true` conflicts with any other kind.

The first workspace request starts the daemon automatically. A trusted
worktree gets a watcher; after edits settle, it starts a locked workspace
check. A matching pull can join or reuse that check. A Clippy run is separate.
Use `erythro trust --untrust` to revoke trust for this root.

**Git worktrees and trusted project folders.** Linked `git worktree` checkouts
automatically inherit trust from a trusted main repository (verified two-way
via `.git` and `commondir`, with zero subprocesses). To authorize all projects
under a parent folder once (for example `~/projects` or `~/.t3/worktrees`), run:

```sh
erythro trust --dir ~/projects
```

You can also pass colon-separated prefixes via `ERYTHRO_TRUST_DIRS` or set
`ERYTHRO_AUTO_TRUST=1` in the daemon environment for personal dev machines.
Revoke a prefix with `erythro trust --dir ~/projects --untrust`.

- Default socket: `$XDG_RUNTIME_DIR/erythro.sock`, or
  `$HOME/.local/state/erythro/erythro.sock` without an XDG runtime directory.
  Override with `ERYTHRO_SOCKET` or `--socket PATH` on both clients and daemon.
- Resource budgets in the daemon environment: `ERYTHRO_MAX_PSS_MB` (default
  `16384`, 16 GiB RAM ceiling across the daemon + rust-analyzer tree) and
  `ERYTHRO_MAX_DISK_MB` (default `32768`, 32 GiB LRU/TTL cache cap for
  `~/.cache/erythro/lanes`).
- Trust store: `${XDG_CONFIG_HOME:-$HOME/.config}/erythro/trusted.json`.
- `erythro daemon status` pings without starting a daemon. Before upgrading,
  wait for shared jobs to finish, then use `erythro daemon stop`; the next
  workspace call starts the installed binary.

## 3. Work from a shell

A shell-only agent needs no MCP setup. After editing, pass all changed inputs,
including manifests and generated files, by repeating `--touched PATH`.
Paths below are relative to the workspace root.

```sh
erythro check --retry-superseded --touched src/cli/mod.rs
erythro test --mode affected --touched src/cli/mod.rs
erythro verify discover
```

**Navigate Rust by symbol name.** Prefer `erythro context` (MCP: `rust_context`)
over `rg` for definitions, callers and trait implementations. No column counting
is needed. In a trusted workspace, the daemon warms up rust-analyzer in the
background automatically. `erythro status` shows live `semantic_progress` during
warmup. MCP clients that send `_meta.progressToken` with a `rust_context` call
receive `notifications/progress` while waiting. To disable background warmup,
set `ERYTHRO_PREWARM_SEMANTIC=0` in the daemon's environment before it starts.

```sh
erythro context symbol --symbol VerifyKind
erythro context refs --symbol VerifyKind --limit 10
erythro context impls --symbol SemanticBackend
erythro context refs --symbol run --file src/cli/mod.rs
erythro context outline src/cli/mod.rs
erythro context search VerifyKind
erythro effects --symbol run src/cli/mod.rs
```

Start with a name like `Handler`, `Config::secret`, or an external dependency
type like `SpotLight` / `serde_json::Value` (read-only `symbol`, `references`,
and `implementations` fall back to the rust-analyzer library index and scope
returned references/implementations to workspace files; `rename` stays strictly
workspace-only). If there are several matches, add a file (positional or
`--file PATH`) and, if needed, `--line N`.
For example, `erythro context refs --symbol secret src/config.rs --line 42`
targets the occurrence on that line. The MCP equivalent is
`rust_context {"kind":"references","symbol":"secret","file":"src/config.rs","line":42}`.
Check `at` (full: `resolved`) for the source position erythro used.

For a file outline, use `rust_context {"kind":"outline","file":"src/lib.rs"}`.
In both single and batch queries, `path` is an alias for `file` on `outline`;
pass only one.

If you already know the position, `erythro context symbol FILE LINE COL`
still works; `refs`, `impls` and `expand` take the same arguments. Lines and
character columns start at 1. To inspect effects, use `erythro effects --symbol load`
or `erythro effects FILE --line N --col N`. Effects are best-effort review
hints. An empty footprint is not evidence of purity.

**Batch up to 16 read-only lookups.** For example, request a definition and
its references together:

```sh
erythro context batch symbol:VerifyKind refs:VerifyKind
```

For MCP, call `rust_context` with:

```json
{"kind":"batch","queries":[
  {"kind":"symbol","symbol":"VerifyKind"},
  {"kind":"references","symbol":"VerifyKind"}
]}
```

For file hints or limits, pass just the `queries` array to `erythro context batch`
via `--json` or `--stdin`. Check each `ok` in the ordered `results`: an ambiguous
lookup can return `candidates` alongside other successful lookups.

**Preview a semantic rename.** Start with `refs` and use `impls` on relevant
traits. For example, in a project with a function named `load`:

```sh
erythro context refs --symbol load --pretty
erythro context rename --symbol load --to load_token --pretty
# After reviewing the proposed edits:
erythro context rename --symbol load --to load_token --apply
erythro check --workspace
erythro test --mode workspace --doctests
```

You can also use `erythro context rename FILE LINE COL NEW_NAME`. The default
is a dry run (`applied: false`). `--apply` asks rust-analyzer for a fresh plan,
validates all paths and ranges, then replaces each file atomically inside the trusted
workspace. Review the diff and check the returned revision (`rev`). Check
examples and doctests too: rust-analyzer can leave names in doc comments
unchanged. For MCP,
use `rust_context` with `{"kind":"rename","symbol":"load","new_name":"load_token"}`
and add `"apply":true` only to write the edits.

**Look up local documentation.** `erythro docs` (or `erythro docs --self`)
shows erythro's commands, verdict rules and active Rust capabilities.
In a trusted workspace, look up a Rust path against the versions in
`Cargo.lock`, or search names, signatures and doc comments:

```sh
erythro docs --pretty
erythro docs --rust --pretty
erythro docs --crates --no-deps --no-std
erythro docs tokio::sync::watch::Sender --pretty
erythro docs tokio::sync::watch::Sender tokio::sync::watch::Receiver --pretty
erythro docs --search "channel" --crate tokio --limit 5
erythro docs std::sync::OnceLock --full
```

If `Cargo.lock` contains multiple versions of a crate, run `erythro docs --crates`
to find the exact version, then use `crate@version::Item`. For example, if
Tokio 1.55.0 is locked, use `erythro docs tokio@1.55.0::sync::watch::Sender`.
The same syntax works in MCP `rust_docs` with `path` or batched `paths`.

Pass up to 32 paths in one command instead of a shell loop. The batch returns
one `rev` and an ordered `items` array. Check each entry's `found`: a miss can
include suggestions alongside successful lookups. Use `--full` for unabridged
doc comments and `--max-children N` to set the child limit per item.
Search includes dependencies unless you pass `--no-deps`; add `--std` to
search the standard library.
Standard library docs need `rust-src` for the active toolchain. Check
`erythro docs --rust` for availability and an install hint.

**Interpret the result, not just the diagnostics list.** L1 is provisional.
For a final workspace check require `status: "ok"`, `level: "L2"`,
`auth: true`, `errors: 0`, `scope: "workspace"`, and no `req_rev`, `comp` or
`err`. Checks restricted to `--lib`, `--bins` or `--tests` are partial.
In compact diagnostics, `rel` shows related spans as `file:line:col | label`
or just `file:line` without a distinct label. Identical compact entries
collapse into one with `n` occurrences. Use `errors` and `warnings` for totals.
If the first nonempty replacement in `fix` differs in location or extent
from the primary span, `fix_at` gives its range. Use `--full` for all spans,
fixes and job IDs.

**Overlapping edits.** If files change during a check, `--retry-superseded`
lets the daemon retry once against the new revision within the original
`--wait-ms` budget. The CLI defaults to no retry. MCP `rust_check` enables
it by default; pass `{"retry_superseded":false}` to see the first result.

**Affected tests are a fast loop.** `--mode affected` prunes packages and
individual Cargo targets before building. For example, editing only
`tests/parse.rs` in a single crate can select just `--test parse`. If the
edits can't be narrowed to specific targets, erythro uses the affected
packages or falls back to the workspace. A pruned run is partial:
`complete: false`, `ok: false`, nonzero exit even if every selected test
passed. Inspect `sel`, `fallback`, counts and failures. Use `bin` to tell
identically named tests apart in different binaries. Do not chain this
exploratory step with `&&` as if it were a final pass. Before committing:

```sh
erythro check --workspace --wait-ms 120000
erythro test --mode workspace --doctests
```

With `--doctests` (MCP `include_doctests: true`), compact `doc_count: 0` means
the doctest stage ran but found no cases. Otherwise, `doctests: true` marks
observed cases and `doc_passed: false` means none passed.

For focused tests, try `erythro test --mode filter -p erythro --filter verify`.
For faster iteration, try `erythro test --mode affected --touched tests/parse.rs --linker auto`
(MCP `rust_test`: `"linker":"auto"`). On Linux, auto selects the first
available option: [Wild](https://github.com/wild-linker/wild) with Clang,
mold, `ld.lld`, then the default linker. On macOS it keeps the native default.
Use `erythro doctor` to check the host. Explicit linker choices are
`default|lld|mold|wild`; `--codegen llvm|cranelift` selects the code generator.
Cranelift needs nightly and its codegen component. Leave overrides unset for
final verification.

### Project test setup and runner options

If integration tests need a database, migrations or a particular Python
environment, put the shared defaults in `.erythro.toml` at the workspace root.
For example, adapt these commands to your project's scripts and omit any
settings you don't need:

```toml
[test]
setup = ["./scripts/test-db", "start-and-migrate"]
teardown = ["./scripts/test-db", "stop"]
test_threads = 1
nextest_profile = "ci"
# extra_args = ["--nocapture"]  # Nonempty project arguments make runs partial.

[test.env]
APP_ENV = "test"
PYTHON = ".venv/bin/python"
```

- Each hook is one argument array, not a shell command string. Hooks run from
  the workspace root. A failed setup prevents tests from starting. Teardown
  is attempted even after a failure, so make it safe after partial setup.
  Keep temporary fixture data outside the watched source tree.
- `[test.env]` supplies string defaults to hooks and tests. Values forwarded
  by the client take precedence. Keep secrets out of checked-in configuration.
- `test_threads` sets test concurrency, not Cargo build jobs. Set it to `1`
  for serial tests. `nextest_profile` selects an existing nextest profile;
  omit it if you don't use one. `extra_args` is an array of test runner arguments.

For a single run, `--test-threads N` overrides the configured value and
arguments after `--` are appended to `extra_args`. If you already manage the
fixture externally, `--no-hooks` skips setup and teardown but keeps the other
defaults. For example, to skip slow tests during development:

```sh
erythro test --test-threads 1 --no-hooks -- --skip slow
```

The equivalent `rust_test` arguments are
`{"test_threads":1,"no_hooks":true,"extra_args":["--skip","slow"]}`.
For final verification, remove filters and leave `[test].extra_args` empty.
Project arguments can filter a run, so erythro treats a nonempty list as
partial even in workspace mode.

## 4. Connect an MCP client

### One-command agent setup

Preview the changes, then repeat without `--dry-run` to apply them:

```sh
erythro setup --client codex --dry-run --pretty
erythro setup --client codex --pretty
```

Choose `claude`, `codex`, `opencode`, `t3` or `all`. The default scope is
`user`. For project files, run from the intended workspace or pass an exact
root, for example `erythro --root /path/to/repo setup --client claude --scope project`.
Setup installs the embedded skill in `.claude/skills/erythro/` for Claude
and `.agents/skills/erythro/` for the others, under your home or workspace.

| Client | User scope | Project scope |
| --- | --- | --- |
| Claude Code | Prints the `claude mcp add` step; leaves `~/.claude.json` alone | Merges into `.mcp.json` |
| Codex | Appends the server to `~/.codex/config.toml` if missing | Skill only; configure MCP in the user file |
| OpenCode | Merges into `$XDG_CONFIG_HOME/opencode/opencode.json` (default `~/.config/opencode/opencode.json`) | Merges into `opencode.json` |
| T3 Code | Prints the local server JSON to register manually | Same manual step |

Complete any `manual_step` actions, then [verify the connection](#verify-the-connection).
Setup uses the running executable's path; pass `--binary erythro` to use
`PATH` in a shared project config. Rerunning setup refreshes the skill and
preserves existing server entries, including custom `erythro` settings.
Setup does **not** grant workspace trust unless you add `--trust` after
reviewing the project. A dry run never writes files or grants trust.

### Manual configuration

Let the client launch `erythro mcp` as a **local stdio server**, not an HTTP
service. Do not start a separate copy in a terminal. If your GUI cannot find
`erythro`, use the absolute path printed by `command -v erythro`. Merge the
examples into existing configuration rather than overwriting other servers.

### Claude Code

From the project directory, register the server locally:

```sh
claude mcp add erythro -- erythro mcp
claude mcp get erythro
```

Alternatively, for [project scope](https://code.claude.com/docs/en/mcp)
use `.mcp.json` at the project root and approve the server when prompted:

```json
{
  "mcpServers": {
    "erythro": { "type": "stdio", "command": "erythro", "args": ["mcp"] }
  }
}
```

### Codex CLI

Add a [server table](https://developers.openai.com/codex/mcp) to
`~/.codex/config.toml`. Give the client enough time for cold builds and L4:

```toml
[mcp_servers.erythro]
command = "erythro"
args = ["mcp"]
tool_timeout_sec = 600
```

### OpenCode

Use a [local server](https://opencode.ai/docs/mcp-servers/) in `opencode.json`:

```json
{
  "mcp": {
    "erythro": {
      "type": "local",
      "command": ["erythro", "mcp"],
      "enabled": true
    }
  }
}
```

### T3 Code and generic MCP stdio clients

Register a local MCP server named `erythro` for the agent you use. Enter
`erythro` as the executable and `mcp` as a single argument. The server entry
for clients with separate command and argument fields is:

```json
{ "command": "erythro", "args": ["mcp"] }
```

### Verify the connection

Restart or reconnect the client. Expect exactly seven tools:
`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_logs`,
`rust_verify` and `rust_docs`. Ask the agent:

> Call rust_workspace with action status and the absolute workspace root.
> Show me the root and trust state. Do not change trust.

Use `rust_docs` with `{"action":"capabilities"}` for discovery. After trust,
try `{"action":"crates"}`, `{"action":"search","query":"channel","crate_name":"tokio"}`
or `{"action":"item","path":"tokio::sync::watch::Sender"}`. Batch known paths with
`{"action":"items","paths":["tokio::sync::watch::Sender","tokio::sync::watch::Receiver"]}`.

Once authorized, ask for `rust_check` with `{"command":"check"}` or
`rust_verify` with `{"action":"discover"}`. Every call can set `root` and
`full`; no open-session call is required. When the server starts outside
the project, pass an absolute `root` on each call, or configure
`["mcp", "--root", "/absolute/path/to/worktree"]` as its arguments.

`rust_check`, `rust_test` and `rust_verify` set `isError: true` for a failed or
incomplete verification verdict. Read the JSON diagnostics or results to see
what failed or remains unchecked. Don't assume the tool crashed.

## 5. Install the agent skill

Skip this step if you used `erythro setup`. The [skill](../skills/erythro/SKILL.md)
teaches routing and verdict rules even when MCP is unavailable. To install
only the skill, run the commands for your client from the extracted archive
or the erythro checkout:

```sh
# Codex CLI, OpenCode, T3 Code and Antigravity:
mkdir -p "$HOME/.agents/skills/erythro"
install -m 644 skills/erythro/SKILL.md "$HOME/.agents/skills/erythro/SKILL.md"

# Claude Code:
mkdir -p "$HOME/.claude/skills/erythro"
install -m 644 skills/erythro/SKILL.md "$HOME/.claude/skills/erythro/SKILL.md"
```

For project-only installation use `.agents/skills/erythro/SKILL.md` in the
target checkout for [Codex](https://developers.openai.com/codex/skills),
[OpenCode](https://opencode.ai/docs/skills/) or
[Antigravity](https://antigravity.google/docs/customization-discovery/), or
`.claude/skills/erythro/SKILL.md` for
[Claude Code](https://code.claude.com/docs/en/skills). OpenCode also supports
`.opencode/skills/erythro/SKILL.md`; use just one copy per client.
Start a new conversation and ask the agent to use the erythro skill.
Keep manual edits, formatting, dependency changes, running programs, Git and custom
tasks in the native editor or shell. Send checks, tests, documentation
lookups, semantic renames, navigation, logs and deep verification through erythro.

## 6. Run targeted deep verification

Start with `erythro verify discover`. It lists existing harnesses, likely
Miri candidates and packages excluded for FFI. Discovery scans source, not
expanded macros. It does not create tests or install tools.

Install just the tools you plan to run, on a supported host. The first two
lines prepare nightly and Rust sources for sanitizers; add Miri separately.

```sh
rustup toolchain install nightly
rustup component add --toolchain nightly rust-src
rustup component add --toolchain nightly miri
cargo +nightly miri setup

cargo install --locked cargo-mutants
cargo install --locked kani-verifier
cargo kani setup

# Optional L3 code generation:
rustup component add --toolchain nightly rustc-codegen-cranelift-preview
```

See the upstream setup notes for [Miri](https://github.com/rust-lang/miri),
[cargo-mutants](https://mutants.rs/installation.html),
[Kani](https://model-checking.github.io/kani/install-guide.html) and
[Cranelift](https://github.com/rust-lang/rustc_codegen_cranelift).
Proptest and Loom use harnesses and dependencies already in your project.

```sh
# Example on the pure-Rust multi-crate fixture (packages with libc/FFI are excluded from Miri):
erythro verify discover --root benchmarks/fixtures/erythro-bench-ws -p core
erythro verify miri --root benchmarks/fixtures/erythro-bench-ws -p core --target scaled --timeout-ms 180000
erythro verify sanitizer --root benchmarks/fixtures/erythro-bench-ws --sanitizer address -p core --target scaled --timeout-ms 180000
erythro verify mutants --root benchmarks/fixtures/erythro-bench-ws -p core --file crates/core/src/lib.rs --target scaled --timeout-ms 300000
```

Use `--sanitizer thread` for race checks. For harnesses, use the package,
kind and name reported by discovery. For example, in a project with a
`round_trip` property in package `codec`:

```sh
erythro verify harness --kind proptest -p codec --target round_trip --cases 256 --timeout-ms 120000
```

The equivalent `rust_verify` arguments are:

```json
{
  "action": "run", "kind": "harness", "harness_kind": "proptest",
  "packages": ["codec"], "target": "round_trip", "cases": 256, "timeout_ms": 120000
}
```

Other `kind` values are `miri`, `sanitizer` and `mutants`. Use `target` as a
test filter for Miri and sanitizers, a regex for mutants (`files` is an array),
or a harness name for `proptest`, `loom` or `kani`. Only `passed` is a passing
run. Preserve any counterexample and seed; use `--full` for unabridged findings
or `erythro logs --job-id ID` for a job's output. A missing tool gives an
`install_hint`; ask before changing someone else's environment.

## 7. Worktrees and build environments

One user daemon serves multiple worktrees. Trust applies to each canonical
root separately. An explicit `--root` is the exact workspace root, not a
directory to search upward from. For example, with two existing worktrees:

```sh
erythro --root "$HOME/src/project-main" status
erythro --root "$HOME/src/project-fix" status
```

Launch the CLI or MCP process **inside** the intended development environment:

```sh
direnv exec . erythro check
# Or, for a project using a Nix development shell:
nix develop --command erythro check
```

The client sends selected build variables such as `PATH`, `RUSTUP_TOOLCHAIN`,
`RUSTFLAGS`, `CC`, `PKG_CONFIG_PATH`, `PROTOC`, `SQLX_OFFLINE` and
`DATABASE_URL`. It does not source `.envrc` when given a different root.
Restart a long-lived MCP process after changing environments. For projects
with different environments, launch separate MCP processes from the
respective shells; they can share the daemon. Do not put secrets in checked-in
MCP configuration.

## Troubleshooting

| Symptom | What to do |
| --- | --- |
| `superseded` on a cold build | A `build.rs` that generates sources inside the tree may change inputs mid-run. Try `erythro check --retry-superseded` (already enabled for MCP checks). If it persists, inspect the generator or concurrent edits instead of looping. Never count a superseded result as a pass. |
| `lockfile_out_of_date` | The locked build needs a lockfile change. Ask for approval, update and review `Cargo.lock` deliberately, then rerun the locked check. Do not silently use `--unlocked`. |
| `degraded` LSP or missing navigation | Check `erythro doctor` and `erythro overview`. Match rust-analyzer and proc macros to the worktree toolchain, fix build-script errors, then retry navigation. Use L2 for the build verdict. |
| `timeout` on first check | The job may still be running. Use `job` with `erythro logs --job-id ID` or `erythro cancel --job-id ID` (MCP: `rust_logs` with `job_id`). To wait longer, increase `--wait-ms` for checks, `--timeout-ms` for tests and L4, and the MCP client timeout. |
| `no_targets` | No matching verification ran. Check the package, filter and `verify discover` output before drawing conclusions. |
| `daemon_unavailable` | Check `erythro doctor --pretty`, the socket path and the client's `PATH`. If no daemon is running, run `erythro daemon start` in a terminal to see startup errors. |
| Disk or memory pressure | Inspect `erythro status --pretty` for disk and proportional set size (PSS), or `erythro status` for lane details. Reduce concurrent worktrees or jobs and use a disk-backed cache. |

Artifact lanes default to `${XDG_CACHE_HOME:-$HOME/.cache}/erythro/lanes`.
Inactive lanes are collected under a 32 GiB budget and a seven-day idle
policy. Up to two semantic workers are kept; they are reaped after ten idle
minutes or under PSS pressure. To change the lane location or CPU budget,
coordinate with other users of the daemon, stop it when idle, then run this
in a dedicated terminal:

```sh
erythro daemon start --jobs 4 --lanes-dir "$HOME/build-cache/erythro/lanes"
```

Use a directory on a larger disk if needed. Leave active lanes and Cargo
fingerprints alone. These flags apply to that foreground daemon, not later
auto-starts.
