#!/usr/bin/env python3
"""Deterministic WF-1..6 replay on a trusted Cargo fixture (Linux, Python 3.10+).

Run beside exp_d_l1_contention.py: the two CLIs share its stdlib-only LSP,
process-group, memory and sandbox primitives. No installed Python dependencies.
Compare plain Cargo, the optimistic Step 0 model, and/or a real erythro daemon.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import math
import os
import re
import shutil
import tempfile
import time
from abc import ABC, abstractmethod
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

from exp_d_l1_contention import (
    Job,
    RustAnalyzer,
    Sampler,
    cargo_env,
    copy_workspace,
    distribution,
    ms,
    now,
    position,
    prepare,
    setup_command,
    write_reports,
)

BASELINE = "baseline"
SIMULATION = "simulated-erythro"
REAL = "erythro"
CORE = "erythro-replay-core"
LEAF = "erythro-replay-leaf"
SRC = LEAF + "/src/"
TRAIT = CORE + "/src/lib.rs"
BUILD = LEAF + "/build.rs"
MANIFEST = LEAF + "/Cargo.toml"
API = "../locked-api/src/lib.rs"
DERIVE = "../locked-derive/src/lib.rs"

# The supplied fixture remains part of --workspace checks and full tests.
# Install deterministic mutation sites only in the private copy. This also
# works for a single-package fixture without hardcoding a user's Rust source.
PARSER = """pub trait ReplayParser {
    fn parse(&self, x: i32) -> i32;
}
"""
IMPL = """use erythro_replay_core::ReplayParser;
pub struct SIDE;
impl ReplayParser for SIDE {
    fn parse(&self, x: i32) -> i32 { x }
}
"""
CALLS = """use erythro_replay_core::ReplayParser;
pub fn combine(x: i32) -> i32 {
    crate::left::Left.parse(x) + crate::right::Right.parse(x)
}
"""
BUG = """pub fn increment(x: i32) -> i32 { x }
#[test]
fn leaf_increments() { assert_eq!(increment(4), 5); }
"""
# Use a key in the protocol's CAPTURED_ENV_KEYS. A and B must see different
# client values even when the daemon process itself received neither.
BUILD_SCRIPT = """fn main() {
    println!("cargo:rerun-if-env-changed=ERYTHRO_BUILD_MODE");
    let value = std::env::var("ERYTHRO_BUILD_MODE").unwrap();
    println!("cargo:rustc-env=REPLAY_VALUE={value}");
}
"""
FEATURE = """/// ```
/// assert_eq!(erythro_replay_leaf::feature::branch(3), 6);
/// ```
pub fn branch(x: i32) -> i32 { if x < 0 { -x } else { x } }
"""
CODEC = """use locked_api::ReplayCodec;
#[derive(locked_api::ReplayDescribe)]
pub struct ReplayItem(pub i32);
pub fn decode(it: &ReplayItem) -> i32 { it.describe() }
"""


def install_trace(root, env):
    manifest = root / "Cargo.toml"
    source = manifest.read_text()
    members = f'"{CORE}", "{LEAF}"'
    section = re.search(r"(?m)^\s*\[workspace\][^\n]*", source)
    if section:
        start = section.end()
        table_end = re.search(r"(?m)^\s*\[[\w'\"]", source[start:])
        end = start + table_end.start() if table_end else len(source)
        header = re.search(r"(?m)^\s*members\s*=\s*\[", source[start:end])
        if header:
            at = start + header.end()
            source = source[:at] + members + ", " + source[at:]
        else:
            source = source[:start] + f"\nmembers = [{members}]" + source[start:]
    else:
        source += f'\n[workspace]\nmembers = [{members}]\nresolver = "2"\n'
    manifest.write_text(source)

    def package(folder, name, extra=""):
        path = root / folder
        (path / "src").mkdir(parents=True, exist_ok=False)
        (path / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2021"\n' + extra
        )

    package(CORE, CORE)
    package(
        LEAF,
        LEAF,
        f"""
[dependencies]
{CORE} = {{ path = "../{CORE}" }}
locked-api = {{ version = "=0.1.0", path = "../../locked-api" }}
[features]
parallel = []
""",
    )
    # Local, version-pinned external dependency and a real proc-macro crate.
    # Neither requires downloading a crates.io package or editing the fixture.
    package(
        "../locked-api",
        "locked-api",
        """
[dependencies]
locked-derive = { version = "=0.1.0", path = "../locked-derive" }
""",
    )
    package("../locked-derive", "locked-derive", "[lib]\nproc-macro = true\n")
    files = {
        API: """pub use locked_derive::ReplayDescribe;
pub trait ReplayCodec { fn describe(&self) -> i32; }
""",
        DERIVE: """extern crate proc_macro;
use proc_macro::TokenStream;
#[proc_macro_derive(ReplayDescribe)]
pub fn describe(_: TokenStream) -> TokenStream {
    "impl ReplayCodec for ReplayItem { fn describe(&self) -> i32 { self.0 } }"
        .parse().unwrap()
}
""",
        TRAIT: PARSER,
        BUILD: BUILD_SCRIPT,
        SRC + "lib.rs": """pub mod bug;
pub mod left;
pub mod right;
pub mod calls;
pub mod borrow;
pub mod codec;
pub mod feature;
pub mod guard;
#[test]
fn both_parsers() { assert_eq!(calls::combine(3), 6); }
""",
        SRC + "left.rs": IMPL.replace("SIDE", "Left"),
        SRC + "right.rs": IMPL.replace("SIDE", "Right"),
        SRC + "calls.rs": CALLS,
        SRC + "bug.rs": BUG,
        SRC + "feature.rs": "",
        SRC + "codec.rs": CODEC,
        SRC + "borrow.rs": "",
        SRC + "guard.rs": "",
    }
    for path, text in files.items():
        (root / path).write_text(text)
    # Resolve the new members once, outside the measured trace. From this point
    # even speculative jobs must use --locked. All backends get this same lock.
    setup_command(root, env, "metadata", "--format-version=1")
    return (root / "Cargo.lock").read_bytes()


def encode(obj):
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False).encode()


def signature(root):
    """FS-sync barrier over the controlled input set, not a revision from LSP."""
    h = hashlib.blake2b(digest_size=16)
    for path in sorted(root.rglob("*")):
        if path.is_file():
            h.update(str(path.relative_to(root)).encode() + b"\0")
            h.update(hashlib.blake2b(path.read_bytes(), digest_size=16).digest())
    return h.digest()


@dataclass
class Reply:
    payload: bytes
    green: bool | None
    evidence: str = ""
    status: str = ""
    speculative_hit: bool = False
    failed_tests: tuple[str, ...] | None = None

    def shows_failure(self, failure):
        # A real CLI reply must name the failing test. Never infer a failure
        # from an unrelated panic tail, timeout or build log.
        if self.failed_tests is not None and failure.endswith(" ... FAILED"):
            name = failure.removesuffix(" ... FAILED")
            return any(test.rsplit("::", 1)[-1] == name for test in self.failed_tests)
        return failure.lower() in self.evidence.lower() and failure.lower().encode() in self.payload.lower()


def cargo_reply(job, compact, revision, hit):
    out, err = job.output()
    raw = out + err
    code = job.proc.returncode
    command = job.command[1]
    is_test = command == "test"
    valid = code is not None and code >= 0 and not job.timed_out and not job.cancelled
    summary = {"revision": revision, "command": command}
    if is_test:
        counts = re.findall(rb"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed", out)
        passed = sum(int(p) for p, _ in counts)
        failed = sum(int(f) for _, f in counts)
        summary.update(passed=passed, failed=failed)
        if code == 0 and not passed:
            valid = False  # a filter selecting zero tests cannot certify the change
        if code:
            failures = re.findall(rb"^test [^\n]* \.\.\. FAILED$", out, re.MULTILINE)
            if failures:
                summary["failures"] = [s.decode(errors="replace") for s in failures[:8]]
                panic = out.partition(b"panicked at ")[2]
                summary["failure_tail"] = panic[:360].decode(errors="replace")
            else:
                summary["failure_tail"] = raw.decode(errors="replace")[-900:]
    elif compact:
        diagnostics, finished = [], None
        try:
            for line in out.splitlines():
                event = json.loads(line)
                if event["reason"] == "build-finished":
                    finished = event["success"]
                if event["reason"] != "compiler-message":
                    continue
                msg = event["message"]
                diag = {
                    "level": msg["level"],
                    "code": (msg.get("code") or {}).get("code"),
                    "message": msg["message"],
                }
                diag["locations"] = [
                    f"{s['file_name']}:{s['line_start']}:{s['column_start']}"
                    for s in msg.get("spans", [])
                    if s["is_primary"] or s.get("label")
                ][:4]
                diagnostics.append(diag)
        except (KeyError, TypeError, ValueError):
            valid = False
        if code == 0 and finished is not True:
            valid = False
        if diagnostics:
            diagnostics.sort(key=lambda d: d["level"] != "error")
            summary.update(diagnostics=diagnostics[:8], omitted=max(0, len(diagnostics) - 8))
        if code and not any(d["level"] == "error" for d in diagnostics):
            summary["build_log"] = err.decode(errors="replace")[-900:]
    status = "ok" if code == 0 else "failed"
    if code and b"--locked" in err and b"lock file" in err.lower():
        status = "lockfile_out_of_date"
    if not valid:
        status = "incomplete"
    summary["status"] = status
    return Reply(
        encode(summary) if compact else raw,
        code == 0 if valid else None,
        raw.decode(errors="replace"),
        status,
        hit,
    )


class WorkflowBackend(ABC):
    """Only this interface is used by Trace; a daemon adapter can replace either runner."""

    def __init__(self, root, env, lock, timeout, tree="A"):
        self.root, self.env, self.lock, self.timeout = root, env, lock, timeout
        self.tree, self.revision = tree, 0
        self.features = ["--features", LEAF + "/parallel"] if tree == "B" else []
        self.jobs = []
        self.lock_mutated = False

    def guard_lock(self):
        path = self.root / "Cargo.lock"
        self.lock_mutated |= not path.exists() or path.read_bytes() != self.lock

    def command(self, tool, args=()):
        return ["cargo", tool, "--locked", *args, *self.features]

    def warm(self):
        for cmd in (
            self.command("check", ["--workspace"]),
            self.command("test", ["--workspace", "--no-run"]),
        ):
            with Job(self.root, self.env, cmd) as job:
                if job.wait(self.timeout).proc.returncode:
                    raise RuntimeError(f"warmup {cmd}: {job.output()[1][-1600:]!r}")
        self.guard_lock()

    def edit(self, path, body):
        (self.root / path).write_text(body)
        self.revision += 1

    @abstractmethod
    def run(self, tool, args):
        """Return the bytes visible to the agent and the independently checked verdict."""

    @abstractmethod
    def navigate(self, kind, path, needle):
        """Return the navigation payload, never an empty successful lookup."""

    def finish(self):
        self.guard_lock()

    def close(self):
        self.finish()


class BaselineCargoBackend(WorkflowBackend):
    def run(self, tool, args):
        with Job(self.root, self.env, self.command(tool, args)) as job:
            self.jobs.append(job.wait(self.timeout).stats())
            return cargo_reply(job, False, self.revision, False)

    def navigate(self, kind, path, needle):
        if kind == "outline":
            data = (self.root / path).read_bytes()
            return Reply(data, needle.encode() in data)
        dirs = [".", "../locked-api", "../locked-derive"]
        if shutil.which("rg"):
            cmd = ["rg", "--no-heading", "--color=never", "-n", "-F", "-g", "*.rs", "--", needle, *dirs]
        else:
            cmd = ["grep", "-rnF", "--include=*.rs", "--", needle, *dirs]
        with Job(self.root, self.env, cmd) as job:
            self.jobs.append(job.wait(self.timeout).stats())
            out, err = job.output()
            data = out + err
            if kind in ("symbol", "implementations", "expand_macro"):
                data += (self.root / path).read_bytes()
            if kind == "expand_macro":
                data += (self.root / DERIVE).read_bytes()
            return Reply(data, job.proc.returncode == 0 and bool(out))


def compact_navigation(kind, response, root):
    if kind == "symbol":
        text = response["contents"]
        return text.get("value", text) if isinstance(text, dict) else text
    if kind == "expand_macro":
        return response["expansion"]
    result = []
    for item in response:
        if kind == "outline":
            result.append([item["name"], item.get("detail"), item["range"]["start"]["line"] + 1])
        else:
            location = item.get("location", item)
            uri = location.get("uri", location.get("targetUri"))
            span = location.get("range", location.get("targetSelectionRange"))
            result.append(
                [item.get("name"), uri.removeprefix(root.as_uri() + "/"), span["start"]["line"] + 1]
            )
    return result


class SimulatedSpeculativeBackend(WorkflowBackend):
    """One eager L2 slot per tree. No reuse across revisions, specs or commands."""

    ra = pending = None

    def warm(self):
        super().warm()
        if self.tree == "A":
            self.ra = RustAnalyzer(self.root, self.env, self.timeout)
            self.startup = self.ra.initialize()
            self.guard_lock()

    def command(self, tool, args=()):
        cmd = super().command(tool, args)
        if tool != "test":
            cmd.insert(2, "--message-format=json")
        return cmd

    def key(self, cmd):
        return (self.root, self.revision, tuple(cmd), tuple(sorted(self.env.items())), signature(self.root))

    def discard(self, cancel=True):
        if self.pending:
            _, job = self.pending
            self.pending = None
            with job:
                if cancel:
                    job.cancel()
                self.jobs.append(dict(job.wait(self.timeout).stats(), superseded=cancel))

    def edit(self, path, body):
        self.discard()
        super().edit(path, body)
        cmd = self.command("check", ["--workspace"])
        self.pending = (self.key(cmd), Job(self.root, self.env, cmd))
        if self.ra and path.endswith(".rs"):
            self.ra.sync(self.root / path, body, save=True)

    def run(self, tool, args):
        cmd = self.command(tool, args)
        key = self.key(cmd)
        hit = bool(self.pending and self.pending[0] == key)
        if hit:
            _, job = self.pending
            self.pending = None
        else:
            # L3/clippy does not inherit a check's verdict. Share the physical
            # lane, not the result. Any remaining lane wait counts as agent wait.
            self.discard(cancel=False)
            job = Job(self.root, self.env, cmd)
        with job:
            self.jobs.append(job.wait(self.timeout).stats())
            reply = cargo_reply(job, True, self.revision, hit)
            if key != self.key(cmd):
                return Reply(encode({"status": "superseded"}), None, status="superseded")
            return reply

    def navigate(self, kind, path, needle):
        previous = signature(self.root)
        file = (self.root / path).resolve()
        text = file.read_text()
        if file.as_uri() not in self.ra.versions:
            self.ra.sync(file, text)
        # Cargo path dependencies like locked-api are local symbols to RA.
        response = self.ra.query(kind, file, text, needle)
        data = compact_navigation(kind, response, self.root) if response else None
        return Reply(encode({kind: data}), bool(data and previous == signature(self.root)))

    def finish(self):
        self.discard()
        super().finish()

    def close(self):
        try:
            self.finish()
        finally:
            if self.ra:
                self.ra.close()


@contextlib.contextmanager
def isolated_daemon(sandbox, args):
    """Share one foreground daemon across A/B, never the user's running daemon."""
    socket = sandbox / "d.sock"
    if len(os.fsencode(socket)) >= 108:
        raise ValueError("Unix socket path too long; choose a shorter --work-dir")
    prefix = [str(args.erythro_bin), "--socket", str(socket), "--json"]
    start = [
        *prefix, "daemon", "start",
        "--trust-file", str(sandbox / "trusted.json"),
        "--lanes-dir", str(sandbox / "lanes"),
        "--jobs", str(args.jobs),
    ]
    env = cargo_env(sandbox / "bootstrap", args.jobs)
    env.pop("ERYTHRO_BUILD_MODE", None)
    with Job(sandbox, env, start) as daemon:
        try:
            deadline = now() + min(args.timeout, 5)
            while not socket.is_socket():
                if daemon.done.wait(0.01):
                    raise RuntimeError(f"daemon startup failed: {b''.join(daemon.output())[-1600:]!r}")
                if now() >= deadline:
                    raise TimeoutError("daemon did not bind its socket")
            with Job(sandbox, env, [*prefix, "daemon", "status"]) as ping:
                if ping.wait(5).proc.returncode:
                    raise RuntimeError(f"daemon ping failed: {ping.output()!r}")
            yield daemon, prefix
        finally:
            # Job.__exit__ kills and reaps the private group on startup failure
            # or if graceful shutdown hangs.
            if socket.is_socket() and not daemon.done.is_set():
                with Job(sandbox, env, [*prefix, "daemon", "stop"]) as stop:
                    if stop.wait(10).proc.returncode:
                        raise RuntimeError(f"daemon shutdown failed: {stop.output()!r}")
                if not daemon.done.wait(10):
                    raise TimeoutError("daemon did not exit after shutdown")


class RealErythroBackend(WorkflowBackend):
    """Measure actual CLI bytes and wait, including process launch and IPC."""

    def __init__(self, root, env, lock, timeout, tree, session):
        super().__init__(root, env, lock, timeout, tree)
        self.daemon, prefix = session
        self.prefix = [*prefix, "--root", str(root)]
        self.touched = set()

    def cli(self, *args):
        if self.daemon.done.is_set():
            raise RuntimeError("isolated daemon exited during replay")
        with Job(self.root, self.env, [*self.prefix, *args]) as job:
            self.jobs.append(job.wait(self.timeout).stats())
            out, err = job.output()
            code = job.proc.returncode
            if code not in (0, 1) or job.timed_out:
                raise RuntimeError(f"erythro {args}: exit {code}, {(out + err)[-1600:]!r}")
            try:
                data = json.loads(out)
            except ValueError as exc:
                raise RuntimeError(f"invalid CLI output: {(out + err)[-1600:]!r}") from exc
            if not isinstance(data, dict):
                raise RuntimeError(f"expected a JSON object: {out[-800:]!r}")
            return code, data, out

    def warm(self):
        code, trust, out = self.cli("trust")
        if code or trust.get("trusted") is not True or Path(trust["root"]) != self.root:
            raise RuntimeError(f"could not trust sandbox {self.root}: {out!r}")
        # Build the actual L2 and L3 lanes. The initial leaf_increments test
        # is intentionally red, so prime L3 with a different known-green test.
        for tool, args in (("check", ["--workspace"]), ("test", ["both_parsers"])):
            reply = self.run(tool, args)
            if reply.green is not True:
                raise RuntimeError(f"erythro {tool} warmup: {reply.payload[-1600:]!r}")
        if self.tree == "A":
            start = now()
            reply = self.navigate("outline", TRAIT, "ReplayParser")
            self.startup = {"first_outline_ms": ms(start)}
            if not reply.green:
                raise RuntimeError(f"erythro context warmup: {reply.payload[-1600:]!r}")
        self.jobs.clear()
        self.guard_lock()

    def edit(self, path, body):
        super().edit(path, body)
        self.touched.add(path)

    def test_args(self, args):
        packages, pattern, docs = [], None, False
        tokens = iter(args)
        for arg in tokens:
            if arg == "-p":
                packages.extend(["--package", next(tokens)])
            elif arg in ("--workspace", "--doc"):
                # cargo test --workspace also runs doctests. The CLI's --doctests
                # adds these to the selected tests, not a doc-only invocation.
                docs = True
            elif arg == "--lib":
                continue  # The synthetic CORE and LEAF are library-only crates.
            elif not arg.startswith("-") and pattern is None:
                pattern = arg
            else:
                raise ValueError(f"unsupported replay test argument: {arg}")
        mode = "filter" if pattern else "crate" if packages else "workspace"
        cmd = ["test", "--mode", mode, *packages, "--timeout-ms", str(self.timeout * 1000)]
        if pattern:
            cmd.extend(["--filter", pattern])
        if docs:
            cmd.append("--doctests")
        return cmd

    def run(self, tool, args):
        if tool == "test":
            cmd = self.test_args(args)
        else:
            cmd = ["check", *args, "--wait-ms", str(self.timeout * 1000)]
            if tool == "clippy":
                cmd.append("--clippy")
        for path in sorted(self.touched):
            cmd.extend(["--touched", path])
        code, data, out = self.cli(*cmd, *self.features)
        self.touched.clear()
        if "error" in data:
            return Reply(out, None, status="rpc_error")
        rev = data.get("rev")
        if type(rev) is not int or rev < 0:
            return Reply(out, None, status="incomplete")

        failures = None
        if tool == "test":
            cases = data.get("failures", [])
            failures = tuple(case["test"] for case in cases if not case.get("timed_out"))
            if data.get("status") in ("build_error", "lockfile_out_of_date"):
                status = data["status"]
            elif "err" in data or data.get("status", "ok") != "ok":
                status = "incomplete"
            elif data["failed"] or data.get("timed_out") or cases:
                status = "failed"
            elif "--doc" in args and (
                data.get("doctests") is not True or data.get("doc_passed", True) is not True
            ):
                # Package tests alone cannot satisfy WF-5's explicit doctest.
                status = "incomplete"
            elif data["ok"] is True and data["complete"] is True and data["passed"] > 0:
                status = "ok"
            else:
                status = "incomplete"
        else:
            status = data["status"]
            # The compact form omits only a matching requested revision and
            # workspace completeness. Check scope independently of both.
            if (
                data.get("req_rev", rev) != rev
                or data["level"] != "L2"
                or data.get("comp", "workspace") != "workspace"
                or data["scope"] != "workspace"
                or (status in ("ok", "failed") and data["auth"] is not True)
                or (status == "ok" and (data.get("errors") != 0 or "err" in data))
            ):
                status = "incomplete"

        evidence = out.decode()
        if status in ("build_error", "lockfile_out_of_date") and not data.get("err"):
            status = "incomplete"
        if status == "build_error" and not data.get("job"):
            status = "incomplete"
        if status == "build_error":
            # Check the job independently of the short stderr excerpt, counting
            # every byte of the requested log in the visible agent payload.
            log_code, log, raw_log = self.cli("logs", "--job-id", data["job"], "--tail", "1")
            out += raw_log
            evidence += log.get("stderr_tail", "")
            if log_code or log.get("job_id") != data["job"] or not log.get("exit_code"):
                status = "incomplete"

        green = None
        if code == 0 and status == "ok":
            green = True
        elif code != 0 and status in ("failed", "build_error", "lockfile_out_of_date"):
            green = False
        return Reply(out, green, evidence, status, data.get("cached", False), failures)

    def navigate(self, kind, path, needle):
        if kind == "outline":
            args, field = ["outline", path], "items"
        elif kind == "search_api":
            args, field = ["search", needle, "--include-deps"], "matches"
        else:
            point = position((self.root / path).read_text(), needle)
            action, field = {
                "symbol": ("symbol", "sig"),
                "references": ("refs", "locs"),
                "implementations": ("impls", "locs"),
                "expand_macro": ("expand", "code"),
            }[kind]
            args = [action, path, str(point["line"] + 1), str(point["character"] + 1)]
        code, data, out = self.cli("context", *args)
        found = bool(data.get(field))
        if kind in ("outline", "search_api"):
            # Both forms begin with "kind name "; a match in a path or detail
            # is not evidence that the requested declaration was found.
            found = any(needle == item.partition(" ")[2].partition(" ")[0] for item in data.get(field, []))
        valid = code == 0 and type(data.get("rev")) is int and data["rev"] >= 0
        return Reply(out, valid and found, status="rpc_error" if code else "")


class Trace:
    """Identical actions, pauses and failure oracles for each backend."""

    def __init__(self, backend, pause):
        self.backend, self.pause = backend, pause
        self.events = []
        self.first_edit = self.end = None

    def edit(self, path, text):
        start = now()
        if self.first_edit is None:
            self.first_edit = start
        self.backend.edit(path, text)
        self.record(start, "edit", path, Reply(b"", True))

    def think(self):
        time.sleep(self.pause)

    def record(self, start, kind, label, reply, failure=None, regression=False):
        self.backend.guard_lock()
        self.end = now()
        green = reply.green
        expected = green is True if failure is None else green is False and reply.shows_failure(failure)
        self.events.append(
            dict(
                tree=self.backend.tree,
                revision=self.backend.revision,
                kind=kind,
                label=label,
                agent_wait_ms=ms(start, self.end),
                payload_bytes=len(reply.payload),
                expected_error=failure,
                green=green,
                as_expected=expected,
                status=reply.status,
                speculative_hit=reply.speculative_hit,
                false_green=bool(failure and green),
                missed_regression=regression and not expected,
                **({} if expected else {"unexpected_tail": reply.payload[-800:].decode(errors="replace")}),
            )
        )

    def nav(self, kind, path, needle):
        start = now()
        self.record(start, "navigation", kind, self.backend.navigate(kind, path, needle))

    def check(self, failure=None, tool="check"):
        start = now()
        self.record(start, "diagnostics", tool, self.backend.run(tool, ["--workspace"]), failure)

    def test(self, *args, failure=None, regression=False):
        start = now()
        self.record(start, "tests", " ".join(args), self.backend.run("test", args), failure, regression)


def wf1(t):
    path = SRC + "bug.rs"
    t.nav("outline", path, "increment")
    for value in (2, 1):
        t.edit(path, BUG.replace("{ x }", f"{{ x + {value} }}"))
        t.think()
        t.check()
        t.test(
            "-p",
            LEAF,
            "--lib",
            "leaf_increments",
            failure="leaf_increments ... FAILED" if value == 2 else None,
        )


def wf2(t):
    t.nav("references", TRAIT, "ReplayParser")
    t.nav("implementations", TRAIT, "ReplayParser")
    t.edit(TRAIT, PARSER.replace("x: i32", "x: i32, bias: i32"))
    for side in ("Left", "Right"):
        t.edit(
            SRC + side.lower() + ".rs",
            IMPL.replace("SIDE", side)
            .replace("x: i32", "x: i32, bias: i32")
            .replace("{ x }", "{ x + bias }"),
        )
    t.edit(SRC + "calls.rs", CALLS.replace(".parse(x)", ".parse(x, 0)", 1))
    t.think()
    t.check("E0061")  # missed a downstream caller
    t.edit(SRC + "calls.rs", CALLS.replace(".parse(x)", ".parse(x, 0)"))
    t.think()
    t.check()
    t.test("-p", CORE, "-p", LEAF, "--lib")


def wf3(t):
    path = SRC + "borrow.rs"
    moved = """pub struct ReplayPacket(pub String);
pub fn send(p: ReplayPacket) -> usize {
    let moved = p;
    p.0.len() + moved.0.len()
}
"""
    future = """fn require_send<T: Send>(_: T) {}
pub fn schedule() {
    require_send(async {
        let ptr = std::rc::Rc::new(1);
        std::future::ready(()).await;
        drop(ptr);
    });
}
"""
    fixed = moved.replace("moved = p", "moved = &p")
    t.edit(path, moved)
    t.think()
    t.check("E0382")
    t.nav("symbol", path, "ReplayPacket")
    t.edit(path, fixed + future)
    t.think()
    t.check("cannot be sent between threads safely")
    t.nav("symbol", path, "require_send")
    t.edit(path, fixed + future.replace("std::rc::Rc", "std::sync::Arc"))
    t.think()
    t.check()


def wf4(t):
    path = SRC + "codec.rs"
    t.nav("search_api", path, "ReplayCodec")
    t.nav("symbol", path, "ReplayCodec")
    t.edit(path, CODEC.replace("pub i32", "pub bool"))
    t.think()
    t.check("E0308")
    t.nav("expand_macro", path, "ReplayDescribe")
    t.edit(path, CODEC)
    t.think()
    t.nav("implementations", path, "ReplayCodec")
    t.check()


def wf5(t):
    path = SRC + "feature.rs"
    red = (
        FEATURE
        + """#[test]
fn tdd_positive() { assert_eq!(branch(4), 8); }
#[test]
fn guard_negative() { assert_eq!(branch(-1), 1); }
"""
    )
    green = red.replace("else { x }", "else { x * 2 }")
    t.edit(path, red)
    t.think()
    t.test("-p", LEAF, "--lib", "tdd_positive", failure="tdd_positive ... FAILED")
    t.edit(path, green)
    t.think()
    t.test("-p", LEAF, "--lib", "feature::")
    t.edit(path, green.replace("{ -x }", "{ x }"))
    t.think()
    guard = "guard_negative ... FAILED"
    t.test("-p", LEAF, "--lib", "feature::", failure=guard, regression=True)
    t.test("--workspace", failure=guard, regression=True)
    t.edit(path, green)
    t.think()
    t.test("--workspace")
    t.test("-p", LEAF, "--doc")


def wf6_a(t):
    guard = SRC + "guard.rs"
    t.edit(
        BUILD,
        BUILD_SCRIPT.replace("fn main() {", 'fn main() {\n    panic!("erythro injected build failure");'),
    )
    t.think()
    t.check("erythro injected build failure")
    t.edit(BUILD, BUILD_SCRIPT)
    check_env = """const _: () = assert!(env!("REPLAY_VALUE").as_bytes()[0] == b'A');
#[cfg(feature = "parallel")]
compile_error!("wrong feature on A");
"""
    t.edit(guard, check_env + '#[cfg(not(clippy))]\ncompile_error!("check-only trap");\n')
    t.think()
    t.check(tool="clippy")
    t.check("check-only trap")
    t.edit(guard, check_env)
    t.think()
    t.check()


def wf6_b(t):
    guard = SRC + "guard.rs"
    check_env = """const _: () = assert!(env!("REPLAY_VALUE").as_bytes()[0] == b'B');
#[cfg(not(feature = "parallel"))]
compile_error!("missing feature on B");
"""
    t.edit(guard, check_env + '#[cfg(clippy)]\ncompile_error!("clippy-only trap");\n')
    t.think()
    t.check()
    t.check("clippy-only trap", tool="clippy")
    t.edit(guard, check_env)
    t.think()
    t.check(tool="clippy")
    # A manifest-only version change forces resolution without corrupting the
    # lockfile by hand. Catch both a stale cached success and an unlocked rewrite.
    manifest = (t.backend.root / MANIFEST).read_text()
    t.edit(MANIFEST, manifest.replace('version = "0.1.0"', 'version = "0.1.1"', 1))
    t.think()
    t.check("--locked")
    t.edit(MANIFEST, manifest)
    t.think()
    t.check()


def scenario(name, workflows, pause, mode, sandbox):
    traces = [Trace(backend, pause) for backend, _ in workflows]
    with Sampler(sandbox) as sampler:
        start = now()
        if len(traces) == 1:
            workflows[0][1](traces[0])
        else:
            with ThreadPoolExecutor(max_workers=2) as pool:
                futures = [pool.submit(fn, t) for t, (_, fn) in zip(traces, workflows)]
                for future in futures:
                    future.result()
        jobs = []
        for trace in traces:
            trace.backend.finish()
            jobs.extend(trace.backend.jobs)
            trace.backend.jobs = []
    events = [event for trace in traces for event in trace.events]
    wait = [e["agent_wait_ms"] for e in events]
    payload = sum(e["payload_bytes"] for e in events)
    context = sum(e["payload_bytes"] for e in events if e["kind"] in ("navigation", "diagnostics"))
    total_cpu = sum(j["cpu_ms"] for j in jobs)
    cancelled = sum(j["cpu_ms"] for j in jobs if j["cancelled"])
    end = max(t.end for t in traces)
    return dict(
        workflow=name,
        pause_s=pause,
        mode=mode,
        agent_wait_ms=round(sum(wait), 3),
        wait=distribution(wait),
        total_wall_ms=ms(min(t.first_edit for t in traces), end),
        trace_wall_ms=ms(start, end),
        payload_bytes=payload,
        estimated_tokens=payload / 4,
        diagnostics_navigation_bytes=context,
        events=events,
        jobs=jobs,
        false_green_count=sum(e["false_green"] for e in events),
        missed_regression_count=sum(e["missed_regression"] for e in events),
        unexpected_count=sum(not e["as_expected"] for e in events),
        lock_mutated=any(t.backend.lock_mutated for t in traces),
        # CLI wait4 does not include the already-running daemon's build children.
        cancelled_cpu_ms=round(cancelled, 3) if mode != REAL else None,
        cancelled_cpu_ratio=cancelled / total_cpu if total_cpu and mode != REAL else None,
        **sampler.report(),
    )


def replay(sandbox, fixture, args, mode, pause):
    setup = now()
    template = copy_workspace(fixture, sandbox / "template")
    lock = install_trace(template, cargo_env(sandbox / "setup-lane", args.jobs))
    cls = {BASELINE: BaselineCargoBackend, SIMULATION: SimulatedSpeculativeBackend, REAL: RealErythroBackend}[mode]
    with contextlib.ExitStack() as stack:
        extra = {}
        if mode == REAL:
            extra["session"] = stack.enter_context(isolated_daemon(sandbox, args))

        def backend(tree):
            root = copy_workspace(template, sandbox / tree)
            env = cargo_env(sandbox / ("lane-" + tree), args.jobs)
            env["ERYTHRO_BUILD_MODE"] = tree
            runner = cls(root, env, lock, args.timeout, tree, **extra)
            stack.callback(runner.close)
            runner.warm()
            return runner

        a = backend("A")
        details = {
            "mode": mode,
            "pause_s": pause,
            "setup_ms": ms(setup),
            "lock_sha256": hashlib.sha256(lock).hexdigest(),
            "lsp": getattr(a, "startup", None),
        }
        rows = []
        for n, fn in enumerate((wf1, wf2, wf3, wf4, wf5), 1):
            rows.append(scenario(f"WF-{n}", [(a, fn)], pause, mode, sandbox))
        b = backend("B")
        rows.append(scenario("WF-6", [(a, wf6_a), (b, wf6_b)], pause, mode, sandbox))
    return details, rows


def evaluate(rows, comparable, treatment=SIMULATION):
    def total(field, mode=None, names=None):
        return sum(
            r[field]
            for r in rows
            if (not mode or r["mode"] == mode) and (not names or r["workflow"] in names)
        )

    def ratio(field, names=None):
        denominator = total(field, treatment, names)
        return total(field, BASELINE, names) / denominator if comparable and denominator else None

    false, missed = total("false_green_count"), total("missed_regression_count")
    unexpected, mutated = total("unexpected_count"), total("lock_mutated")
    gates = {
        "false_green_count": false,
        "missed_regression_count": missed,
        "unexpected_count": unexpected,
        "lock_mutated_count": mutated,
        "correctness_ok": not (false or missed or unexpected or mutated),
    }
    warm = ("WF-1", "WF-2", "WF-5")
    speed = {name: ratio("agent_wait_ms", [name]) for name in warm}
    tokens = ratio("diagnostics_navigation_bytes")
    gates.update(
        warm_speedup=ratio("agent_wait_ms", warm),
        speedup_by_workflow=speed,
        overall_token_reduction=ratio("payload_bytes"),
        context_reduction=tokens,
        wait_2x=all(value and value >= 2 for value in speed.values()) if comparable else None,
        context_2x=tokens >= 2 if tokens else None,
        context_3x=tokens >= 3 if tokens else None,
    )
    gates["verdict"] = (
        "NO-GO"
        if not gates["correctness_ok"]
        else "NOT_EVALUATED"
        if not comparable
        else "GO"
        if gates["wait_2x"] and gates["context_2x"]
        else "NO-GO"
    )
    return gates


def markdown(result):
    gates = result["gates"]
    lines = [
        "# Deterministic replay — " + result["mode"],
        "",
        (
            f"**{gates['verdict']}** · false greens {gates['false_green_count']} · "
            f"missed regressions {gates['missed_regression_count']} · "
            f"unexpected outcomes {gates['unexpected_count']} · "
            f"lock mutations {gates['lock_mutated_count']}."
        ),
        "",
        (
            "Warm repeats exclude priming. Wait = sum of blocking calls including edits; "
            "WF-6 sums two agents. Wall = first edit to last verdict, including think time. "
            "Tokens ≈ bytes/4. The simulated runner is an upper-bound model. "
            "Real daemon cancellation CPU is not available via CLI wait4."
        ),
        "",
        "| Pause s | Runner vs baseline | Wait ratio (WF-1/2/5 combined) | Each ≥2× | Context ratio | ≥2× | ≥3× | Verdict |",
        "|---:|---|---:|---|---:|---|---|---|",
    ]

    def ratio(value):
        return f"{value:.2f}×" if value is not None else "—"

    for treatment, by_pause in result["comparisons"].items():
        for pause, g in by_pause.items():
            lines.append(
                f"| {pause} | {treatment} | {ratio(g['warm_speedup'])} | {g['wait_2x']} | "
                f"{ratio(g['context_reduction'])} | {g['context_2x']} | {g['context_3x']} | {g['verdict']} |"
            )
    lines.extend(
        [
            "",
            (
                "| WF | Pause s | Runner | Wait ms | p50 | p95 | Wall ms | Bytes | Tokens | "
                "PSS MiB | Disk Δ MiB | Cancel CPU % | Unexpected |"
            ),
            "|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
    )
    for r in result["runs"]:
        cancelled = r["cancelled_cpu_ratio"]
        cancel_percent = "—" if cancelled is None else f"{100 * cancelled:.1f}"
        lines.append(
            f"| {r['workflow']} | {r['pause_s']} | {r['mode']} | {r['agent_wait_ms']} | "
            f"{r['wait']['p50_ms']} | {r['wait']['p95_ms']} | {r['total_wall_ms']} | "
            f"{r['payload_bytes']} | {r['estimated_tokens']:.1f} | {r['peak_pss_mb']} | "
            f"{r['disk_delta_mb']} | {cancel_percent} | "
            f"{r['unexpected_count']} |"
        )
    lines.extend(
        [
            "",
            (
                "Context gate: diagnostics + navigation only. Synthetic trace members, "
                "pinned local API/proc-macro and the supplied fixture are checked together. "
                "Live pass@1, fallback rate and resource quotas are not assessed."
            ),
        ]
    )
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("fixture", "work-dir", "output-json", "output-md"):
        parser.add_argument("--" + key, type=Path, required=True)
    parser.add_argument("--pauses", default="1.5,4.0,8.0", help="comma-separated LLM pauses in seconds")
    parser.add_argument(
        "--mode", default="both", choices=(BASELINE, SIMULATION, "both", REAL, "all"),
        help="both: baseline + simulation (default); all: also benchmark the real daemon",
    )
    parser.add_argument("--erythro-bin", metavar="PATH", help="compiled erythro binary (default: erythro on PATH)")
    cpus = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else (os.cpu_count() or 2)
    parser.add_argument("--jobs", type=int, default=max(1, cpus // 2))
    parser.add_argument("--timeout", type=int, default=600, help="seconds per command")
    args = parser.parse_args()
    try:
        pauses = [float(s) for s in args.pauses.split(",")]
    except ValueError:
        parser.error("expected comma-separated numeric pauses")
    if not all(math.isfinite(p) and p >= 0 for p in pauses) or min(args.jobs, args.timeout) < 1:
        parser.error("invalid pause, jobs or timeout")
    modes = {"both": (BASELINE, SIMULATION), "all": (BASELINE, SIMULATION, REAL)}.get(args.mode, (args.mode,))
    if REAL in modes:
        binary = args.erythro_bin or shutil.which("erythro")
        if not binary or not Path(binary).is_file() or not os.access(binary, os.X_OK):
            parser.error("pass --erythro-bin PATH to an executable erythro binary")
        args.erythro_bin = Path(binary).resolve()
    fixture = prepare(args.fixture, args)
    rows, setup = [], []
    comparable = len(modes) > 1
    comparisons = {mode: {} for mode in modes[1:] or modes}
    for pause in pauses:
        current = []
        for mode in modes:
            with tempfile.TemporaryDirectory(dir=args.work_dir, prefix="wf-") as temp:
                details, runs = replay(Path(temp), fixture, args, mode, pause)
                if setup and details["lock_sha256"] != setup[0]["lock_sha256"]:
                    raise RuntimeError("Cargo.lock differs between runs; refusing invalid comparison")
                setup.append(details)
                current.extend(runs)
        for treatment, summary in comparisons.items():
            pair = [r for r in current if r["mode"] in (BASELINE, treatment)]
            summary[str(pause)] = evaluate(pair, comparable, treatment)
        rows.extend(current)
    result = {
        "fixture": str(fixture),
        "mode": args.mode,
        "pauses_s": pauses,
        "jobs_per_cargo": args.jobs,
        "setup": setup,
        # Keep the Step 0 fields; in all mode the primary ratios are real vs
        # baseline, but any incorrect outcome still fails overall correctness.
        "gates": evaluate(rows, comparable, modes[-1]),
        "by_pause": comparisons[modes[-1]],
        "comparisons": comparisons,
        "runs": rows,
        "live_ab": "not_measured",
        "model": "erythro CLI + isolated daemon" if args.mode == REAL else "eager L2 + compact JSON + private LSP",
        "erythro_bin": str(args.erythro_bin) if REAL in modes else None,
    }
    write_reports(args, result, markdown(result))


if __name__ == "__main__":
    main()
