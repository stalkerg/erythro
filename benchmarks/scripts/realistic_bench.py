#!/usr/bin/env python3
"""Compare local Rust docs, navigation, rename and warm edit loops (Python 3.10+).

Use only a trusted repository: the private daemon runs build scripts, proc
macros and tests. Run on a quiet machine. Copies and targets are disposable;
Cargo's normal registry and toolchain are used. Linux also reports tree memory.

Example: realistic_bench.py --repo . --work-dir "$HOME/tmp/rust-workflows"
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
import signal
import subprocess
import sys
import threading
import time
from collections import Counter, defaultdict
from dataclasses import dataclass
from pathlib import Path
from statistics import median

TIMEOUT = 1800
LOCATION_LIMIT = 100_000  # The CLI default of 50 would inflate the noise estimate.
LIB = {"lib", "rlib", "cdylib", "dylib", "staticlib"}
PROFILES = {
    "erythro": ["CargoBackend", "SemanticBackend::rename", "WorkspaceSnapshot", "CheckSpec::id"],
    "ripgrep": ["Printer", "Searcher", "Matcher", "Sink"],
    "generic": [],
}


def arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repo", type=Path, required=True, help="trusted Cargo workspace root (never edited)")
    parser.add_argument("--erythro-bin", type=Path, help="default: target/release/erythro or erythro on PATH")
    parser.add_argument("--work-dir", type=Path, required=True, help="private directory under $HOME/tmp")
    parser.add_argument("--output-json", type=Path, help="default: WORK_DIR/realistic.json")
    parser.add_argument("--output-md", type=Path, help="default: WORK_DIR/realistic.md")
    parser.add_argument("--suite-profile", choices=["auto", *PROFILES], default="auto",
                        help="use curated targets when available, otherwise discover them")
    parser.add_argument("--repeats", type=int, default=3, help="warm samples per comparison (default: 3)")
    parser.add_argument("--overlap-secs", type=float, default=0.0,
                        help="add a separate think-time run (default: 0.0); the immediate loop always has zero pause")
    parser.add_argument("--skip-build-bench", action="store_true",
                        help="omit the edit loop (rename still runs a correctness check)")
    parser.add_argument("--legacy-coords", action="store_true",
                        help="use outline coordinates instead of --symbol for pre-0.5 binaries")
    a = parser.parse_args()
    a.repo, work = a.repo.expanduser().resolve(), a.work_dir.expanduser().resolve()
    a.work_dir = work
    a.output_json = (a.output_json or work / "realistic.json").expanduser().resolve()
    a.output_md = (a.output_md or work / "realistic.md").expanduser().resolve()
    if a.repeats < 1 or not math.isfinite(a.overlap_secs) or a.overlap_secs < 0:
        parser.error("use positive repeats and finite, non-negative overlap seconds")
    if not (a.repo / "Cargo.toml").is_file():
        parser.error("--repo must contain Cargo.toml")
    if (Path.home() / "tmp").resolve() not in work.parents or work in a.repo.parents:
        parser.error("--work-dir must be a dedicated subdirectory of $HOME/tmp, separate from --repo")
    for path in (work, a.output_json, a.output_md):
        if path.is_relative_to(a.repo) or path.is_relative_to("/tmp"):
            parser.error(f"use a disk path outside --repo and /tmp: {path}")
    if a.output_json == a.output_md:
        parser.error("use distinct output paths")
    for name in ("tmp", "config", "erythro.sock"):
        private = work / name
        if os.path.lexists(private) or any(p.is_relative_to(private) for p in (a.output_json, a.output_md)):
            parser.error(f"reserved path must be unused: {private}")
    if len(os.fsencode(work / "erythro.sock")) >= 104:
        parser.error("choose a shorter --work-dir for the Unix socket")
    release = Path(__file__).resolve().parents[2] / "target/release/erythro"
    binary = a.erythro_bin or (release if release.is_file() else shutil.which("erythro"))
    if not binary or not Path(binary).expanduser().is_file() or not os.access(Path(binary).expanduser(), os.X_OK):
        parser.error("pass a compiled executable with --erythro-bin")
    a.erythro_bin = Path(binary).expanduser().resolve()
    return a


def copy_workspace(src, dst):
    links = []

    def ignore(directory, names):
        skip = {".git", "target", ".erythro"}
        for name in set(names) - skip:
            path = Path(directory) / name
            if path.is_symlink():
                if Path(os.readlink(path)).is_absolute() or not path.resolve().is_relative_to(src):
                    raise ValueError(f"link escapes the disposable workspace: {path}")
                links.append(dst / path.relative_to(src))
        return skip

    shutil.copytree(src, dst, symlinks=True, ignore=ignore)
    for link in links:
        if not link.resolve().is_relative_to(dst):
            raise ValueError(f"relocated link escapes the disposable workspace: {link}")


def elapsed(start):
    return round((time.perf_counter() - start) * 1000, 3)


@dataclass
class Run:
    ms: float
    out: bytes
    err: bytes
    code: int

    @property
    def size(self):
        return len(self.out) + len(self.err)

    def json(self):
        data = json.loads(self.out)
        if "error" in data:
            raise RuntimeError(str(data["error"]))
        return data


def run(cmd, cwd, env, allowed=(0,), timeout=TIMEOUT):
    start = time.perf_counter()
    with subprocess.Popen(cmd, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, start_new_session=True) as p:
        try:
            out, err = p.communicate(timeout=timeout)
        except BaseException:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(p.pid, signal.SIGKILL)
            raise
    result = Run(elapsed(start), out, err, p.returncode)
    if p.returncode not in allowed:
        detail = (out + err)[-1800:].decode(errors="replace")
        if "--symbol" in cmd and "unexpected argument" in detail:
            detail += "\nUse --legacy-coords to explicitly benchmark a pre-0.5 binary."
        raise RuntimeError(f"{' '.join(map(str, cmd))} exited {p.returncode}: {detail}")
    return result


def measure(repeats, call, *args):
    """Prime once, then time processes only. Never include Python result parsing."""
    call(*args)
    times, sizes = [], []
    for _ in range(repeats):
        result = call(*args)
        group = result if isinstance(result, list) else [result]
        times.append(round(sum(r.ms for r in group), 3))
        sizes.append(sum(r.size for r in group))
    return {"median_ms": median(times), "bytes": median(sizes), "samples_ms": times}, result


def tree_memory(pid):
    """Children can be owned by any daemon thread, in other process groups."""
    pending, seen = [pid], set()
    totals = {"rss_mib": 0, "pss_mib": 0}
    while pending:
        child = pending.pop()
        if child in seen:
            continue
        seen.add(child)
        proc = Path(f"/proc/{child}")
        try:
            for children in (proc / "task").glob("*/children"):
                with contextlib.suppress(FileNotFoundError, ProcessLookupError):
                    pending.extend(map(int, children.read_text().split()))
            for line in (proc / "smaps_rollup").read_text().splitlines():
                if line.startswith(("Rss:", "Pss:")):
                    totals[line[:3].lower() + "_mib"] += int(line.split()[1])
        except (FileNotFoundError, ProcessLookupError):
            continue
        except OSError:  # procfs unavailable or restricted
            return {}
    return {k: round(v / 1024, 2) for k, v in totals.items() if v}


@contextlib.contextmanager
def sample_tree(pid):
    peak, done = {}, threading.Event()

    def sample():
        while not done.is_set():
            for key, value in tree_memory(pid).items():
                peak[key] = max(peak.get(key, 0), value)
            done.wait(0.2)

    thread = threading.Thread(target=sample, daemon=True)
    thread.start()
    try:
        yield peak
    finally:
        done.set()
        thread.join()


def stop_session(process):
    # The daemon starts RA and Cargo in process groups of their own. Only
    # signal members of the private session created with start_new_session.
    for sig in (signal.SIGTERM, signal.SIGKILL):
        process.poll()
        groups = {process.pid} if process.returncode is None else set()
        for path in Path("/proc").glob("[0-9]*"):
            with contextlib.suppress(ProcessLookupError):
                pid = int(path.name)
                if os.getsid(pid) == process.pid:
                    groups.add(os.getpgid(pid))
        if not groups:
            break
        for group in groups:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(group, sig)
        if sig == signal.SIGTERM:
            with contextlib.suppress(subprocess.TimeoutExpired):
                process.wait(timeout=2)
    process.wait(timeout=5)


def target_env(env, path):
    return dict(env, CARGO_TARGET_DIR=str(path), CARGO_BUILD_TARGET_DIR=str(path), CARGO_BUILD_BUILD_DIR=str(path))


class Bench:
    def __init__(self, args):
        self.args = args
        work = args.work_dir
        self.tmp = work / "tmp"
        self.root = self.tmp / "workspace"
        self.socket = work / "erythro.sock"
        copy_workspace(args.repo, self.root)
        self.env = target_env(os.environ, self.tmp / "target-analyzer")
        self.env.update(
            TMPDIR=str(self.tmp), TMP=str(self.tmp), TEMP=str(self.tmp), ERYTHRO_SOCKET=str(self.socket),
            XDG_CONFIG_HOME=str(work / "config"), XDG_CACHE_HOME=str(self.tmp / "cache"), CARGO_TERM_COLOR="never",
        )
        self.env.pop("RIPGREP_CONFIG_PATH", None)
        self.cli = [args.erythro_bin, "--socket", self.socket, "--root", self.root]
        self.proc = None
        lock = self.root / "Cargo.lock"
        self.generated_lock = not lock.exists()
        if self.generated_lock:
            self.cmd("cargo", "generate-lockfile")
        self.lock = lock.read_bytes()
        # Both arms start from the very same source snapshot. A separate
        # baseline copy prevents its edits from waking the speculative watcher.
        if not args.skip_build_bench:
            copy_workspace(self.root, self.tmp / "baseline")
        meta = self.cmd("cargo", "metadata", "--locked", "--format-version", "1").json()
        if Path(meta["workspace_root"]).resolve() != self.root:
            raise ValueError("--repo must be the Cargo workspace root")
        self.members = {p["id"]: p for p in meta["packages"] if p["id"] in meta["workspace_members"]}
        self.edges = {n["id"]: n["deps"] for n in meta["resolve"]["nodes"] if n["id"] in self.members}
        direct = {d["pkg"] for edges in self.edges.values() for d in edges}
        self.packages = sorted(meta["packages"], key=lambda p: (p["id"] not in self.members, p["id"] not in direct, p["id"]))
        self.targets = []
        for p in self.packages:
            if p["source"] is None:
                Path(p["manifest_path"]).resolve().relative_to(self.root)
            if p["id"] in self.members:
                for t in p["targets"]:
                    path = Path(t["src_path"]).resolve().relative_to(self.root)
                    if set(t["kind"]) & (LIB | {"bin", "proc-macro"}) and not t.get("required-features"):
                        self.targets.append((p["id"], str(path), t["kind"][0]))
        if not self.targets:
            raise ValueError("no default workspace library or binary target")
        names = {p["name"] for p in self.members.values()}
        self.profile = args.suite_profile
        if self.profile == "auto":
            self.profile = (
                "erythro"
                if ("erythro-protocol" in names or "erythro" in names)
                else "ripgrep"
                if "ripgrep" in names
                else "generic"
            )
        self.outlines = {}
        self.guard_lock()

    def guard_lock(self, root=None):
        if ((root or self.root) / "Cargo.lock").read_bytes() != self.lock:
            raise RuntimeError("Cargo.lock changed; refusing to report invalid measurements")

    def cmd(self, *cmd, **kwargs):
        return run(cmd, self.root, self.env, **kwargs)

    def e(self, *args, **kwargs):
        if self.proc is not None and (self.proc.poll() is not None or not self.socket.is_socket()):
            raise RuntimeError("private daemon exited; refusing to auto-start another")
        return self.cmd(*self.cli, *args, **kwargs)

    @contextlib.contextmanager
    def daemon(self):
        # 'daemon stop' is the CLI spelling of daemon.shutdown in v0.4/v0.5.
        help_text = self.e("daemon", "--help").out
        shutdown = "shutdown" if re.search(rb"(?m)^\s+shutdown\s", help_text) else "stop"
        start = [*self.cli, "daemon", "start", "--lanes-dir", self.tmp / "lanes",
                 "--trust-file", self.args.work_dir / "config/trusted.json"]
        with (self.tmp / "daemon.log").open("w+b") as log:
            owns_socket = False
            proc = self.proc = subprocess.Popen(start, cwd=self.root, env=self.env, stdin=subprocess.DEVNULL,
                                                stdout=log, stderr=log, start_new_session=True)
            try:
                deadline = time.monotonic() + 15
                while not self.socket.is_socket():
                    if proc.poll() is not None or time.monotonic() > deadline:
                        log.seek(0)
                        raise RuntimeError(f"daemon did not start: {log.read()[-1500:]!r}")
                    time.sleep(0.01)
                if self.e("daemon", "status", timeout=10).json()["pid"] != proc.pid:
                    raise RuntimeError("socket belongs to another daemon")
                owns_socket = True
                with sample_tree(proc.pid) as peak:
                    yield peak
            finally:
                try:
                    if owns_socket and proc.poll() is None and self.socket.is_socket():
                        self.e("daemon", shutdown, timeout=10)
                        proc.wait(timeout=15)
                finally:
                    stop_session(proc)
                    if owns_socket:
                        self.socket.unlink(missing_ok=True)

    def warm_semantics(self):
        if self.e("status").json()["trusted"]:
            raise RuntimeError("expected a fresh private trust database")
        start = time.perf_counter()
        trust = self.e("trust").json()
        if not trust["trusted"] or Path(trust["root"]) != self.root:
            raise RuntimeError("trust did not select the isolated workspace")
        trigger = "trust"
        # The prewarmer resolves the toolchain asynchronously after trust.
        # Give it a status polling interval before forcing a lazy startup.
        allow_prewarm = not self.args.legacy_coords
        while True:
            state = self.e("status").json()["semantic_state"]
            if state == "ready":
                return {"trust_to_ready_ms": elapsed(start), "trigger": trigger, **tree_memory(self.proc.pid)}
            if state == "stopped" and trigger == "trust":
                if allow_prewarm:
                    allow_prewarm = False
                    time.sleep(0.1)
                    continue
                # Older versions start RA lazily. A slow BuildData phase may
                # exceed the first request's timeout without stopping the worker.
                trigger = "context outline"
                first = self.e("context", "outline", self.targets[0][1], allowed=(0, 1))
                if first.code and b"timed out" not in first.out.lower():
                    raise RuntimeError(f"semantic startup failed: {first.out[-1000:]!r}")
            elif state != "loading" or elapsed(start) > 300_000:
                raise RuntimeError(f"rust-analyzer not ready (semantic_state={state})")
            else:
                time.sleep(0.1)

    def outline(self, path):
        if path not in self.outlines:
            self.outlines[path] = self.e("--full", "context", "outline", path).json()["items"]
        return self.outlines[path]

    def rg(self, *names, cwd=None):
        alternatives = "|".join(map(re.escape, names))
        return run(["rg", "-n", "--glob", "*.rs", "--no-heading", "--with-filename", "--color=never",
                    rf"\b(?:{alternatives})\b", "."], cwd or self.root, self.env, allowed=(0, 1))

    def target(self, symbol):
        if self.args.legacy_coords:
            return [symbol.file, str(symbol.line), str(symbol.col)]
        return ["--symbol", symbol.name]

    def context(self, action, symbol):
        return self.e("context", action, *self.target(symbol), "--limit", str(LOCATION_LIMIT))

    def check(self, *paths):
        touched = [arg for path in paths for arg in ("--touched", path)]
        result = self.e("check", *touched, "--retry-superseded", "--wait-ms", str((TIMEOUT - 10) * 1000))
        data = result.json()
        if (data.get("status") != "ok" or data.get("level") != "L2" or data.get("auth") is not True
                or data.get("scope") != "workspace" or data.get("errors") != 0
                or any(key in data for key in ("req_rev", "comp", "err"))):
            raise RuntimeError(f"check did not verify the current workspace: {data}")
        self.guard_lock()
        return result, data


# Choose queries from source/metadata, not from successful erythro lookups.
# Otherwise accuracy would be 100% by construction, especially for proc macros.
KNOWN_DOCS = [
    "serde_json::from_str", "tokio::sync::watch::Sender", "serde::Serialize", "clap::Parser",
    "anyhow::Context", "regex::Regex", "bstr::BStr", "memchr::memchr", "syn::parse_str",
    "erythro_protocol::CheckSpec", "erythro_protocol::CargoBackend", "grep_searcher::Searcher",
    "grep_matcher::Matcher",
]
MACRO_DOCS = [
    "oauth2::AccessToken::secret", "syn::ItemFn", "serde_core::de::value::U8Deserializer",
    "serde::de::value::U8Deserializer", "bitflags::example_generated::Flags",
]
PUBLIC = re.compile(r"(?m)^pub (?:async |unsafe |const )*(?:struct|enum|trait|fn|type|mod) (\w+)")


def doc_queries(b, toolchain):
    roots = {}
    for p in b.packages:
        choices = [t for t in p["targets"] if set(t["kind"]) & (LIB | {"proc-macro", "bin"})]
        if choices:
            target = min(choices, key=lambda t: "bin" in t["kind"])
            roots.setdefault(target["name"].replace("-", "_"), (p, Path(target["src_path"])))
    local, deps = [], []
    for path in KNOWN_DOCS:
        name = path.split("::")[0]
        if name in roots:
            (local if roots[name][0]["id"] in b.members else deps).append(path)
    for name, (p, src) in roots.items():
        group = local if p["id"] in b.members else deps
        if len(group) < 6 and src.is_file():
            for item in PUBLIC.findall(masked(src.read_text()))[:6]:
                path = f"{name}::{item}"
                if path not in group:
                    group.append(path)
    # Keep some local APIs in the batch even on dependency-heavy workspaces.
    batch = (deps[:3] + local + deps[3:])[:6]
    if not batch:
        batch = [next(iter(roots))]
    queries = [("single", batch[:1])]
    if len(batch) >= 4:
        queries.append(("batch", batch))
    std = Path(toolchain["sysroot"]) / "lib/rustlib/src/rust/library/std/src/lib.rs"
    if std.is_file():
        roots["std"] = (None, std)
        queries.append(("standard library", ["std::collections::HashMap::entry"]))

    macro = next((q for q in MACRO_DOCS if q.split("::")[0] in roots), None)
    for name, (p, src) in roots.items():
        if macro or not p or p["id"] not in b.members:
            continue
        text = src.read_text()
        flags = re.search(r"(?s)\bbitflags!\s*\{[^{}]*?\bpub struct (\w+)", text)
        if flags:
            macro = f"{name}::{flags[1]}::bits"
        for rule in re.findall(r"macro_rules!\s*(\w+)\s*\{[^$]*\$[\s\S]{0,500}?pub (?:struct|enum|fn) \$", text):
            invocation = re.search(rf"\b{rule}!\s*[({{]\s*(\w+)", text)
            if invocation:
                macro = f"{name}::{invocation[1]}"
        # The local bench fixture's proc macro generates a method, not a
        # source declaration. A miss here is an actual measurement.
        label = re.search(r"#\[derive\(Label\)\]\s*pub struct (\w+)", text)
        if label and "macros" in roots:
            macro = f"{name}::{label[1]}::label"
    if macro:
        queries.append(("macro", [macro]))
    return roots, queries


def docs(b, toolchain):
    roots, queries = doc_queries(b, toolchain)
    rows = []

    def search(groups):
        return [b.rg(*names, cwd=directory) for directory, names in groups.items()]

    for kind, paths in queries:
        # Bundle names sharing a source tree instead of charging rg for
        # another process and traversal for each item in the same crate.
        groups = defaultdict(list)
        for q in paths:
            groups[roots[q.split("::")[0]][1].parent].append(q.split("::")[-1])
        rg, scans = measure(b.args.repeats, search, groups)
        rg["searches"] = len(scans)
        texts = {d: [line.split(":", 2)[2] for line in scan.out.decode(errors="replace").splitlines()]
                 for d, scan in zip(groups, scans, strict=True)}
        api, result = measure(b.args.repeats, b.e, "docs", *paths)
        reply = result.json()
        cards = reply["items"] if len(paths) > 1 else [reply]
        items = []
        for path, card in zip(paths, cards, strict=True):
            package, src = roots[path.split("::")[0]]
            leaf = re.compile(rf"\b{re.escape(path.split('::')[-1])}\b")
            matches = sum(bool(leaf.search(line)) for line in texts[src.parent])
            expected = f"{package['name']}@{package['version']}" if package else card.get("crate")
            if card["found"] and (card.get("crate") != expected or card.get("query", card["path"]) != path):
                raise RuntimeError(f"wrong documentation result for {path} ({expected}): {card}")
            items.append({"path": path, "locked_crate": expected, "rg_lines": matches,
                          "found": card["found"], "note": card.get("note")})
        rg["hits"] = sum(i["rg_lines"] > 0 for i in items)
        api["found"] = sum(i["found"] for i in items)
        rows.append({"scenario": kind, "items": items, "rg": rg, "erythro": api})
    return rows


# Preserve line/column offsets, marking obvious comments and string literals.
# This is a lexical aid only; rust-analyzer, not this regex, resolves names.
NONCODE = re.compile(
    r'(?P<comment>//[^\n]*|/\*.*?\*/)|(?:[bc]?r(?P<hash>[#]{0,255})".*?"(?P=hash))'
    r'''|"(?:[^"\\]|\\.)*"|'(?:\\.|[^'\\\n])' ''', re.DOTALL | re.VERBOSE
)
DECL = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|const)\s+)*(trait|struct|enum|fn)\s+(\w+)")
IDENT = re.compile(r"\b[A-Za-z_]\w*\b")


def masked(text):
    def mark(match):
        return re.sub(r"[^\n]", "\x01" if match["comment"] else "\x02", match[0])

    return NONCODE.sub(mark, text)


@dataclass(frozen=True)
class Symbol:
    name: str
    kind: str
    file: str
    line: int
    col: int

    @property
    def leaf(self):
        return self.name.split("::")[-1]

    @property
    def position(self):
        return (self.file, self.line, self.col)


def source_files(b):
    return sorted(os.fsdecode(p) for p in b.cmd("rg", "--files", "--null", "--glob", "*.rs").out.split(b"\0") if p)


class Sources:
    """Shortlist from real Rust text, then confirm declarations using outline."""

    def __init__(self, b):
        self.b = b
        self.counts = Counter()
        self.decls = defaultdict(list)
        self.code = {}
        self.owners = {}
        self.callers = defaultdict(set)
        dirs = sorted(((Path(p).parent, key) for key, p, _ in b.targets), key=lambda x: -len(x[0].parts))
        for path in source_files(b):
            text = (b.root / path).read_bytes().decode()
            self.code[path] = masked(text).split("\n")
            for line in text.split("\n"):
                self.counts.update(set(IDENT.findall(line)))
            owner = next((key for d, key in dirs if Path(path).is_relative_to(d)), None)
            if owner is None:
                continue
            self.owners[path] = b.members[owner]["name"]
            for number, line in enumerate(self.code[path], 1):
                if match := DECL.match(line):
                    self.decls[match[2]].append((path, number, match[1]))
                for called in re.findall(r"\b(\w+)\s*(?:::\s*<[^;()]+>)?\s*\(", line):
                    self.callers[called].add(path)

    def candidates(self, name):
        for path, line, _ in self.decls.get(name, []):
            for item in self.b.outline(path):
                if item["name"] != name or item["line"] != line:
                    continue
                parent = (item.get("container") or "").removeprefix("impl ")
                if parent and not parent.isidentifier():
                    continue
                full = f"{parent}::{name}" if parent and item["kind"] in {"method", "function"} else name
                yield Symbol(full, item["kind"], path, line, item["col"])

    def nav_symbols(self):
        for name in PROFILES[self.b.profile]:
            for sym in self.candidates(name.split("::")[-1]):
                if sym.name == name:
                    yield sym
                    break

        # Include different kinds rather than filling the table with traits.
        names = [name for name in self.decls if self.counts[name] > 1 and name != "main"]
        names.sort(key=lambda name: (-self.counts[name], name))
        leaders = {}
        for name in names:
            kind = self.decls[name][0][2]
            if self.counts[name] > 5 or kind == "trait":
                leaders.setdefault(kind, name)

        for name in dict.fromkeys([*leaders.values(), *names[:40]]):
            sym = next(self.candidates(name), None)
            if sym:
                yield sym

    def rename_symbols(self):
        def score(name):
            paths = self.callers[name]
            packages = {self.owners[p] for p in paths}
            return (name not in {"worktree_id_for_path", "canonical_hash"}, len(packages) < 2,
                    len(paths) < 2, self.counts[name] < 4, -len(packages), -len(paths), name)

        names = [name for name, decls in self.decls.items() if len(decls) == 1 and decls[0][2] == "fn"
                 and self.counts[name] >= 3 and name != "main" and name + "_bench_renamed" not in self.counts]
        for name in sorted(names, key=score)[:25]:
            for sym in self.candidates(name):
                if sym.kind == "function" and sym.name == name:
                    yield sym

    def classify(self, search, sym, refs):
        """Count unmatched lines separately from the requested location-count metric."""
        semantic = {(p, n) for p, n, _ in refs}
        pattern = re.compile(rf"\b{sym.leaf}\b")
        counts = Counter()
        for line in search.out.decode(errors="replace").splitlines():
            file, number, text = line.split(":", 2)
            file, number = str(Path(file)), int(number)
            if (file, number) in semantic:
                continue
            if (file, number) == sym.position[:2]:
                counts["declaration"] += 1
                continue
            code = self.code[file][number - 1]
            markers = {code[m.start()] for m in pattern.finditer(text)}
            if markers == {"\x01"}:
                counts["comment"] += 1
            elif markers and markers <= {"\x01", "\x02"}:
                counts["string"] += 1
            else:
                counts["other_code"] += 1
        return dict(counts)


def location(text):
    path, line, col = text.split(" | ", 1)[0].rsplit(":", 2)
    return str(Path(path)), int(line), int(col)


def locations(result, sym):
    data = result.json()
    if "at" in data and location(data["at"]) != sym.position:
        raise RuntimeError(f"{sym.name} resolved to {data['at']}, expected {sym.position}")
    if len(data["locs"]) >= LOCATION_LIMIT:
        raise RuntimeError(f"possibly truncated locations for {sym.name}")
    return {location(loc) for loc in data["locs"]}


def semantic_nav(b, src):
    rows, seen, skipped = [], set(), {}
    for sym in src.nav_symbols():
        if sym.leaf in seen:
            continue
        seen.add(sym.leaf)
        try:
            api, result = measure(b.args.repeats, b.context, "refs", sym)
        except RuntimeError as exc:
            if "ambiguous symbol" not in str(exc) and "not found in workspace" not in str(exc):
                raise
            skipped[sym.name] = "ambiguous" if "ambiguous symbol" in str(exc) else "not found"
            continue
        refs = locations(result, sym)
        if not refs:
            skipped[sym.name] = "no references"
            continue
        rg, search = measure(b.args.repeats, b.rg, sym.leaf)
        lines = len(search.out.splitlines())
        row = {
            "symbol": sym.name, "kind": sym.kind, "definition": sym.position, "rg": rg, "erythro": api,
            "rg_lines": lines, "semantic_matches": len(refs), "unmatched_lines": src.classify(search, sym, refs),
            "rg_noise_pct": round(100 * max(0, lines - len(refs)) / lines, 2),
            "byte_reduction_ratio": round(rg["bytes"] / api["bytes"], 3),
        }
        if sym.kind == "trait":
            impls, result = measure(b.args.repeats, b.context, "impls", sym)
            row["impls"] = {**impls, "matches": len(locations(result, sym))}
        rows.append(row)
        if len(rows) == (len(PROFILES[b.profile]) or 5):
            break
    return {"rows": rows, "skipped": skipped}


def choose_rename(b, src):
    choices = []
    for sym in src.rename_symbols():
        try:
            refs = locations(b.context("refs", sym), sym)
        except RuntimeError as exc:
            if "ambiguous symbol" in str(exc) or "not found in workspace" in str(exc):
                continue
            raise
        # Require actual invocations, not just imports. Avoid aliases or macro
        # expansions where a simple identifier replacement is not the edit.
        calls = 0
        for path, line, col in refs:
            if path not in src.code:
                break
            tail = src.code[path][line - 1][col - 1:]
            if not re.match(rf"{sym.leaf}\b", tail):
                break
            calls += bool(re.match(rf"{sym.leaf}\s*(?:::\s*<[^;()]+>)?\s*\(", tail))
        else:
            if calls >= 2:
                files = {p for p, _, _ in refs} | {sym.file}
                packages = {src.owners.get(p) for p in files} - {None}
                rank = (len(packages) >= 2, len(files) >= 2, len(refs) >= 3)
                if all(rank):
                    return sym, refs, False
                choices.append((rank, sym, refs))
    if choices:
        _, sym, refs = max(choices, key=lambda x: x[0])
        return sym, refs, False

    # Tiny binaries may not have even two calls to one function. Use an
    # existing dependency edge if possible, without changing any manifests.
    name = "erythro_bench_increment"
    while name in src.counts:
        name += "_"
    libs = {key: path for key, path, kind in b.targets if kind in LIB}
    file = caller = b.targets[0][1]
    prefix = visibility = ""
    for key, target, _ in b.targets:
        edge = next((d for d in b.edges[key] if d["pkg"] in libs and
                     any(k["kind"] is None and k["target"] is None for k in d["dep_kinds"])), None)
        if edge:
            file, caller = libs[edge["pkg"]], target
            prefix, visibility = edge["name"] + "::", "pub "
            break
    with (b.root / file).open("a") as out:
        out.write(f"\n/// Increment the input.\n{visibility}const fn {name}(n: usize) -> usize {{ n + 1 }}\n")
    with (b.root / caller).open("a") as out:
        for n in range(3):
            out.write(f"\nconst _: usize = {prefix}{name}({n});\n")
    b.check(*sorted({file, caller}))
    b.outlines.clear()
    item = next(i for i in b.outline(file) if i["name"] == name)
    sym = Symbol(name, "function", file, item["line"], item["col"])
    refs = locations(b.context("refs", sym), sym)
    if len(refs) != 3:
        raise RuntimeError(f"missing reference to the injected helper: {refs}")
    return sym, refs, True


def semantic_rename(b, src):
    def snapshot():
        return {p: (b.root / p).read_bytes() for p in src.code}

    original = snapshot()
    try:
        sym, refs, injected = choose_rename(b, src)
        old, new = sym.leaf, sym.leaf + "_bench_renamed"
        if injected:
            src = Sources(b)
        rg, search = measure(b.args.repeats, b.rg, old)
        unmatched = src.classify(search, sym, refs)
        # Keep the candidate scan honest. Add negative controls only AFTER
        # measuring rg; none is part of the reference set or rg line count.
        with (b.root / sym.file).open("a") as out:
            out.write(f'\nconst _: () = {{\n    // {old}\n    let _ = "{old}";\n'
                      f'    struct Other {{ {old}: usize }}\n    let _ = Other {{ {old}: 0 }}.{old};\n}};\n')
        b.outlines.pop(sym.file, None)
        b.outline(sym.file)  # synchronize the control block before timing
        before = snapshot()
        sites = refs | {sym.position}
        files = sorted({path for path, _, _ in sites})
        expected = before.copy()
        for file in files:
            lines = before[file].decode().split("\n")
            for path, line, col in sorted(sites, reverse=True):
                if file == path:
                    text = lines[line - 1]
                    start, end = col - 1, col - 1 + len(old)
                    if text[start:end] != old:
                        raise RuntimeError(f"invalid semantic range in {file}:{line}:{col}")
                    lines[line - 1] = text[:start] + new + text[end:]
            expected[file] = "\n".join(lines).encode()

        args = ["--full", "context", "rename", *b.target(sym)]
        args.extend([new] if b.args.legacy_coords else ["--to", new])
        timings = {}
        for apply in (False, True):
            result = b.e(*args, *(["--apply"] if apply else []))
            plan = result.json()
            timings["apply_ms" if apply else "preview_ms"] = result.ms
            edits = plan["edits"]
            positions = {(e["file"], e["line_start"], e["col_start"]) for e in edits}
            if (plan["applied"] is not apply or plan["new_name"] != new or plan["files_changed"] != len(files)
                    or positions != sites or len(edits) != len(sites)
                    or any(e["line_end"] != e["line_start"] or e["col_end"] != e["col_start"] + len(old)
                           or e["new_text"] != new for e in edits)):
                raise RuntimeError(f"rename plan disagrees with declaration + references: {plan}")
            if snapshot() != (expected if apply else before):
                raise RuntimeError("unexpected source writes during rename preview or apply")
        check, data = b.check(*files)
        if data["rev"] < plan["revision_id"]:
            raise RuntimeError("check predates the rename")
        packages = sorted({src.owners[p] for p in files if p in src.owners})
        return {
            "symbol": sym.name, "new_name": new, "injected_helper": injected, "rg": rg,
            "rg_lines": len(search.out.splitlines()), "unmatched_lines": unmatched,
            "files_changed": len(files), "files": files, "packages": packages, "cross_crate": len(packages) > 1,
            "edits_applied": len(sites), "false_edits": 0, "controls": ["comment", "string", "unrelated field"],
            "check_ms": check.ms, "errors": data["errors"], **timings,
        }
    finally:
        for file, content in original.items():
            path = b.root / file
            if path.read_bytes() != content:
                path.write_bytes(content)
        b.outlines.clear()


def edit_site(b, src):
    consumers = Counter(d["pkg"] for deps in b.edges.values() for d in deps)
    tested = {key for key, p in b.members.items() if any("test" in t["kind"] for t in p["targets"])}
    for key, file, _ in b.targets:
        if "#[test]" in (b.root / file).read_text():
            tested.add(key)
    roots = {p for _, p, _ in b.targets}
    names = {p["name"]: key for key, p in b.members.items()}

    def score(path):
        key = names[src.owners[path]]
        return (consumers[key] != 0, key not in tested, path not in roots, path)

    # The body must belong to a real outline function, never a doc example,
    # trait declaration, macro template or nested #[cfg(test)] module.
    function = re.compile(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))? )?(?:async |unsafe |const )*fn (\w+)\b[^;{}]*?\)\s*[^;{}]*\{")
    for path in sorted(src.owners, key=score):
        code = "\n".join(src.code[path])
        for match in function.finditer(code):
            line = code.count("\n", 0, match.start()) + 1
            if any(i["line"] == line and i["name"] == match[1] and i["kind"] in {"function", "method"}
                   and (not i.get("container") or i["container"].startswith("impl ")) for i in b.outline(path)):
                return path, match[1], match.end()
    raise RuntimeError("no editable function body found; use --skip-build-bench for this workspace")


def test(b, file=None):
    args = ["--mode", "affected", "--touched", file] if file else ["--mode", "workspace"]
    result = b.e("test", *args, "--timeout-ms", str((TIMEOUT - 10) * 1000), allowed=(0, 1))
    data = result.json()
    # A pruned selection deliberately exits 1 and is NOT a full green build.
    full = data.get("complete") is True and data.get("ok") is True and result.code == 0
    partial = (file and data.get("complete") is False and data.get("ok") is False and result.code == 1
               and data.get("sel", "").startswith("affected_") and data.get("passed", 0) > 0)
    if not (full or partial) or data.get("failed") != 0 or any(data.get(k) for k in ("err", "timed_out", "failures")):
        raise RuntimeError(f"test failed or missing valid selection: {data}")
    b.guard_lock()
    return result, data


def edit_check_test(b, src):
    base = b.tmp / "baseline"
    env = target_env(b.env, b.tmp / "target-baseline")
    check_cmd = ["cargo", "check", "--workspace", "--locked"]
    runner = ["cargo", "nextest", "run"] if shutil.which("cargo-nextest") else ["cargo", "test"]
    test_cmd = [*runner, "--workspace", "--locked"]

    def cargo(cmd):
        result = run(cmd, base, env)
        b.guard_lock(base)
        return result

    file, name, offset = edit_site(b, src)
    print(f"Warming both build targets for {file}::{name} ...", file=sys.stderr)
    cargo(check_cmd)
    cargo(test_cmd)
    b.check(file)
    test(b)  # Clear dirty paths left by the rename before testing a leaf.
    _, warm = test(b, file)
    revision = warm["rev"]
    pristine = (b.root / file).read_bytes()
    if pristine != (base / file).read_bytes():
        raise RuntimeError("baseline and erythro edit inputs differ")
    text = pristine.decode()
    runs = []
    modes = [("cargo", 0), ("erythro", 0)]
    if b.args.overlap_secs:
        modes.append(("erythro", b.args.overlap_secs))
    for mode, overlap in modes:
        samples = []
        target = (base if mode == "cargo" else b.root) / file
        try:
            for i in range(b.args.repeats):
                # Different bytes on each pull, identical changes in both arms.
                n = i + (b.args.repeats if overlap else 0)
                edit = (text[:offset] + f"\n    let _ = {n}usize;" + text[offset:]).encode()
                start = time.perf_counter()
                target.write_bytes(edit)
                verdict = {}
                if mode == "cargo":
                    check, tests = cargo(check_cmd), cargo(test_cmd)
                else:
                    if overlap:
                        time.sleep(overlap)
                    check, status = b.check(file)
                    tests, result = test(b, file)
                    if status["rev"] <= revision or result["rev"] != status["rev"]:
                        raise RuntimeError(f"stale or inconsistent edit: {revision} -> {status} -> {result}")
                    revision = status["rev"]
                    verdict = {"errors": status["errors"], "cached": status["cached"], "sel": "workspace", **result}
                samples.append({"wall_ms": elapsed(start), "check_ms": check.ms, "check_bytes": check.size,
                                "test_ms": tests.ms, "test_bytes": tests.size, **verdict})
        finally:
            target.write_bytes(pristine)
        keys = ("wall_ms", "check_ms", "check_bytes", "test_ms", "test_bytes")
        runs.append({"mode": mode, "overlap_secs": overlap, "samples": samples,
                     "median": {k: median(s[k] for s in samples) for k in keys}})
    return {"file": file, "function": name, "package": src.owners[file], "baseline_test": " ".join(test_cmd),
            "runs": runs}


def duration(ms):
    return f"{ms:.2f} ms" if ms < 1000 else f"{ms / 1000:.2f} s"


def size(n):
    return f"{n:.0f} B" if n < 1000 else f"{n / 1000:.1f} KB"


def metric(data):
    return f"{duration(data['median_ms'])} / {size(data['bytes'])}"


def memory(data, key):
    return f"{data[key]:.1f} MiB" if key in data else "unavailable"


def markdown(report):
    cold, peak = report["cold"], report["daemon_peak"]
    rows = [
        f"# Rust developer workflows: {report['repo']}", "",
        (f"{report['versions']['erythro']} · {report['profile']} profile · {report['targeting']} · "
        f"Warm samples per comparison: {report['repeats']}. Warm timings are medians; startup and rename run once. "
        "Sizes include stdout and stderr."),
        "",
        (f"**Cold rust-analyzer:** {duration(cold['trust_to_ready_ms'])} from trust to ready "
        f"({cold['trigger']}); PSS at ready: {memory(cold, 'pss_mib')}. "
        f"**Peak private daemon tree** (sampled): {memory(peak, 'pss_mib')} PSS, {memory(peak, 'rss_mib')} RSS."),
        "",
        "## Local API documentation", "",
        "| Query | rg time / output | Text hits | erythro time / output | Docs found |",
        "|---|---:|---:|---:|---:|",
    ]
    for row in report["docs"]:
        paths = ", ".join(f"`{i['path']}`" for i in row["items"])
        n = len(row["items"])
        rows.append(f"| {row['scenario']}: {paths} | {metric(row['rg'])} | {row['rg']['hits']}/{n} | "
                    f"{metric(row['erythro'])} | {row['erythro']['found']}/{n} |")
    rows += [
        "", ("One rg search per resolved source directory, grouping leaf names; one docs request per row. "
        "A text hit is not a resolved API. Misses are included."),
    ]
    missing = {"macro", "standard library", "batch"} - {r["scenario"] for r in report["docs"]}
    if missing:
        rows.append("No suitable local target: " + ", ".join(sorted(missing)) + ".")
    rows += [
        "", "## Semantic navigation", "",
        ("| Symbol | rg lines | Refs | rg noise | Comments / strings | rg time / output | Refs time / output | "
        "rg / refs bytes | Implementations |"),
        "|---|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    nav = report["semantic_nav"]
    for row in nav["rows"]:
        unmatched, impls = row["unmatched_lines"], row.get("impls")
        impl = f"{impls['matches']} · {metric(impls)}" if impls else "—"
        rows.append(f"| `{row['symbol']}` | {row['rg_lines']} | {row['semantic_matches']} | "
                    f"{row['rg_noise_pct']:.1f}% | {unmatched.get('comment', 0)} / {unmatched.get('string', 0)} | "
                    f"{metric(row['rg'])} | {metric(row['erythro'])} | {row['byte_reduction_ratio']:.2f}× | {impl} |")
    rows += [
        "", ("Noise estimate = max(0, rg lines − reference locations) / rg lines. Refs exclude the declaration; "
        "multiple references can share a line. Comment/string counts are lexical estimates of unmatched lines."),
    ]
    if len(nav["rows"]) < 3:
        rows.append("Fewer than three suitable symbols were available.")
    if nav["skipped"]:
        rows.append("Skipped: " + ", ".join(f"`{s}` ({reason})" for s, reason in nav["skipped"].items()) + ".")
    rename = report["semantic_rename"]
    note = "injected helper" if rename["injected_helper"] else "workspace function"
    noise = rename["unmatched_lines"]
    rows += [
        "", "## Semantic rename", "",
        f"`{rename['symbol']}` → `{rename['new_name']}` ({note}; packages: {', '.join(rename['packages'])}).", "",
        "| rg candidates | Preview | Apply | Edits | Files | False edits | Workspace check |",
        "|---|---:|---:|---:|---:|---:|---:|",
        (f"| {rename['rg_lines']} lines · {metric(rename['rg'])} | {duration(rename['preview_ms'])} | "
        f"{duration(rename['apply_ms'])} | {rename['edits_applied']} | {rename['files_changed']} | "
        f"{rename['false_edits']} | {duration(rename['check_ms'])} · {rename['errors']} errors |"),
        "", (f"Skipped {noise.get('comment', 0)} comment and {noise.get('string', 0)} string lines. "
        "Verified the exact source diff against the declaration and references. Extra comment, string and unrelated "
        "field controls were added after the scan and stayed intact. The check does not run doctests."),
        "", "## Warm edit → check → test", "",
    ]
    build = report["edit_check_test"]
    if build is None:
        rows.append("Skipped with `--skip-build-bench`.")
    else:
        rows += [
            (f"Edited `{build['function']}` in `{build['file']}`. Compared `cargo check --workspace --locked` + "
            f"`{build['baseline_test']}` with erythro workspace check + affected tests."), "",
            "| Workflow | Think time | Check / output | Test / output | Total incl. think time | Selection |",
            "|---|---:|---:|---:|---:|---|",
        ]
        for run_data in build["runs"]:
            stats = run_data["median"]
            selection = "workspace"
            if run_data["mode"] == "erythro":
                selection = "; ".join(sorted({
                    f"{s['sel']} ({s['passed']} passed, {s['failed']} failed, complete={str(s['complete']).lower()})"
                    for s in run_data["samples"]
                }))
            rows.append(f"| {run_data['mode']} | {run_data['overlap_secs']:g} s | "
                        f"{duration(stats['check_ms'])} / {size(stats['check_bytes'])} | "
                        f"{duration(stats['test_ms'])} / {size(stats['test_bytes'])} | "
                        f"{duration(stats['wall_ms'])} | {selection} |")
        rows += ["", "The immediate rows contain no sleep. A partial selection is not a full test pass."]
    lock_note = "generated once in the copy" if report["generated_lock"] else "from the input workspace"
    rows += ["", f"**Cargo.lock** ({lock_note}): unchanged throughout the measured runs.", ""]
    return "\n".join(rows)


def benchmark(b):
    versions = {
        "erythro": b.e("--version").out.decode().strip(),
        "cargo": b.cmd("cargo", "--version").out.decode().strip(),
        "rg": b.cmd("rg", "--version").out.decode().splitlines()[0],
    }
    report = {
        "repo": b.args.repo.name, "profile": b.profile, "versions": versions,
        "targeting": "legacy coordinates" if b.args.legacy_coords else "--symbol",
        "repeats": b.args.repeats, "generated_lock": b.generated_lock,
        "lock_sha256": hashlib.sha256(b.lock).hexdigest(), "edit_check_test": None,
    }
    print("Starting the private daemon and rust-analyzer ...", file=sys.stderr)
    with b.daemon() as peak:
        report["cold"] = b.warm_semantics()
        tc = b.e("overview").json()["toolchain_identity"]
        versions["rustc"] = tc["rustc_version"]
        report["docs"] = docs(b, tc)
        src = Sources(b)
        report["semantic_nav"] = semantic_nav(b, src)
        b.guard_lock()
        report["semantic_rename"] = semantic_rename(b, src)
        if not b.args.skip_build_bench:
            report["edit_check_test"] = edit_check_test(b, src)
    report["daemon_peak"] = peak
    b.guard_lock()
    report["lockfile_mutations"] = 0
    return report


def main():
    # Unwind context managers on termination as well as Ctrl-C.
    def terminate(signum, frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, terminate)
    args = arguments()
    args.work_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    with contextlib.ExitStack() as cleanup:
        for name in ("config", "tmp"):
            directory = args.work_dir / name
            directory.mkdir(mode=0o700)
            cleanup.callback(shutil.rmtree, directory)
        report = benchmark(Bench(args))
    for path, text in [(args.output_json, json.dumps(report, indent=2) + "\n"), (args.output_md, markdown(report))]:
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.exists() and path.stat().st_nlink != 1:
            raise ValueError(f"refusing to overwrite a shared file: {path}")
        path.write_text(text, encoding="utf-8")
        print(path)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        sys.exit(f"Benchmark failed: {error}")
