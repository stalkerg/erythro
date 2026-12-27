# Getting started with erythro

Install one binary. Humans can use `--pretty`, shell agents can parse one JSON
object per command, and MCP clients can launch the same binary over stdio.
All three use the same per-user daemon and workspace trust decisions.

## 1. Install and check the host

On Linux, use Rust 1.95 or newer and a working native build toolchain. From
a shell with Cargo on `PATH`:

```sh
git clone https://github.com/stalkerg/erythro.git
cd erythro
cargo install --path crates/erythro-cli --locked
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
erythro doctor --pretty
```

Already have a checkout? Start at `cargo install`. Keep this checkout for
the [agent skill](#5-install-the-agent-skill).

`erythro doctor` prints JSON with `ok`, `tools`, `socket` and `reachable`.
It checks the host outside the checkout, without evaluating project toolchain
overrides, starting a daemon, building code or granting trust. An unreachable
daemon is normal before first use. Missing **required** tools cause a nonzero
exit; other missing tools come with install commands and do not fail the check.
Nothing is installed automatically.

For the full check, lint and navigation workflow, install Clippy and
rust-analyzer for the toolchain you use. The analyzer is needed for L1
navigation, not for Cargo checks. [Nextest](https://nexte.st/docs/installation/from-source/)
is recommended for tests; erythro can fall back to Cargo.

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
repository first: Cargo build scripts, procedural macros and tests execute
code with your user privileges. An agent should ask the owner before trusting
an unfamiliar workspace. Once authorized:

```sh
erythro trust
erythro overview --pretty
erythro check --wait-ms 120000 --pretty
erythro check --clippy --all-targets --wait-ms 120000
```

The first workspace request starts the daemon automatically. A trusted
worktree gets a watcher; after edits settle, it starts a locked workspace
check. A matching pull can join or reuse that check. A Clippy run is separate.
Use `erythro trust --untrust` to revoke trust for this root.

- Default socket: `$XDG_RUNTIME_DIR/erythro.sock`, or
  `$HOME/.local/state/erythro/erythro.sock` without an XDG runtime directory.
  Override with `ERYTHRO_SOCKET` or `--socket PATH` on both clients and daemon.
- Trust store: `${XDG_CONFIG_HOME:-$HOME/.config}/erythro/trusted.json`.
- `erythro daemon status` pings without starting a daemon. Before upgrading,
  wait for shared jobs to finish, then use `erythro daemon stop`; the next
  workspace call starts the installed binary.

## 3. Work from a shell

A shell-only agent needs no MCP setup. After editing, pass all changed inputs,
including manifests and generated files, by repeating `--touched PATH`.
Paths below are relative to the workspace root.

```sh
erythro check --touched crates/erythro-cli/src/main.rs
erythro test --mode affected --touched crates/erythro-cli/src/main.rs
erythro context outline crates/erythro-cli/src/main.rs
erythro context search VerifyKind
erythro effects crates/erythro-cli/src/main.rs --symbol run
erythro verify discover
```

Use `erythro context symbol FILE LINE COL` with 1-based positions from an
outline; `refs`, `impls` and `expand` take the same arguments. Effects are
best-effort review hints. An empty footprint is not evidence of purity.

**Interpret the result, not just the diagnostics list.** L1 is provisional.
For a final workspace check require `status: "ok"`, `level: "L2"`,
`auth: true`, `errors: 0`, `scope: "workspace"`, and no `req_rev`, `comp` or
`err`. Use `--full` for the raw protocol response including spans and job IDs.

**Affected tests are a fast loop.** A pruned run is partial:
`complete: false`, `ok: false`, nonzero exit even if every selected test
passed. Inspect `sel`, `fallback`, counts and failures. Do not chain this
exploratory step with `&&` as if it were a final pass. Before committing:

```sh
erythro check --workspace --wait-ms 120000
erythro test --mode workspace --doctests
```

For focused tests, try `erythro test --mode filter -p erythro-cli --filter verify`.
Optional L3 overrides are `--linker default|lld|mold|wild` and
`--codegen llvm|cranelift`. Leave them unset for the normal toolchain.
Use `erythro doctor` to check linker availability. The
[Wild](https://github.com/wild-linker/wild) override also needs Clang;
Cranelift requires nightly and its codegen component. Measure before adopting
these for a project; use the native toolchain for the final run.

## 4. Connect an MCP client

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

Restart or reconnect the client. Expect exactly six tools:
`rust_workspace`, `rust_check`, `rust_test`, `rust_context`, `rust_logs`
and `rust_verify`. Ask the agent:

> Call rust_workspace with action status and the absolute workspace root.
> Show me the root and trust state. Do not change trust.

Once authorized, ask for `rust_check` with `{"command":"check"}` or
`rust_verify` with `{"action":"discover"}`. Every call can set `root` and
`full`; no open-session call is required. When the server starts outside
the project, pass an absolute `root` on each call, or configure
`["mcp", "--root", "/absolute/path/to/worktree"]` as its arguments.

## 5. Install the agent skill

The [skill](../skills/erythro/SKILL.md) teaches routing and verdict rules even
when MCP is unavailable. From the erythro checkout, run the line for your
client to install it for your user:

```sh
# Codex CLI, OpenCode and Antigravity share this location:
install -Dm644 skills/erythro/SKILL.md "$HOME/.agents/skills/erythro/SKILL.md"

# Claude Code:
install -Dm644 skills/erythro/SKILL.md "$HOME/.claude/skills/erythro/SKILL.md"
```

For project-only installation use `.agents/skills/erythro/SKILL.md` in the
target checkout for [Codex](https://developers.openai.com/codex/skills),
[OpenCode](https://opencode.ai/docs/skills/) or
[Antigravity](https://antigravity.google/docs/customization-discovery/), or
`.claude/skills/erythro/SKILL.md` for
[Claude Code](https://code.claude.com/docs/en/skills). OpenCode also supports
`.opencode/skills/erythro/SKILL.md`; use just one copy per client.
Start a new conversation and ask the agent to use the erythro skill.
Keep edits, formatting, dependency changes, running programs, Git and custom
tasks in the native editor or shell. Send checks, tests, navigation, logs
and deep verification through erythro.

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
erythro verify discover -p erythro-protocol
erythro verify miri -p erythro-protocol --target check_spec_separates --timeout-ms 180000
erythro verify sanitizer --sanitizer address -p erythro-protocol --target check_spec_separates --timeout-ms 180000
erythro verify mutants -p erythro-protocol --file crates/erythro-protocol/src/types.rs --target scope_label --timeout-ms 300000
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
| `superseded` on a cold build | A `build.rs` that generates sources inside the tree may change inputs mid-run. Let generation finish, inspect the changes and **retry the same request once**. If it repeats, investigate the generator or concurrent edits. Never count the superseded result as a pass. |
| `lockfile_out_of_date` | The locked build needs a lockfile change. Ask for approval, update and review `Cargo.lock` deliberately, then rerun the locked check. Do not silently use `--unlocked`. |
| `degraded` LSP or missing navigation | Check `erythro doctor` and `erythro overview`. Match rust-analyzer and proc macros to the worktree toolchain, fix build-script errors, then retry navigation. Use L2 for the build verdict. |
| `timeout` on first check | Inspect `erythro status` and pull again with a longer `--wait-ms`. For tests and L4 use `--timeout-ms`; configure a longer client-side MCP timeout too. |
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
