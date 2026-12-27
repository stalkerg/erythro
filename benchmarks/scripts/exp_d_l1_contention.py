#!/usr/bin/env python3
"""Experiment D: private rust-analyzer, invalidations and Cargo contention.

Linux, Python 3.10+, standard library only. Run only on trusted Cargo workspaces:
the private copies still execute their build scripts, macros and tests. No git
worktree registration, source edits or build artifacts in the input checkout.
"""

from __future__ import annotations

import argparse
import contextlib
import ctypes
import json
import math
import os
import queue
import shutil
import signal
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

now = time.monotonic
MIB = 1024 * 1024
CHECK = ["cargo", "check", "--message-format=json", "--locked", "--workspace"]


def ms(start, end=None):
    return round(((now() if end is None else end) - start) * 1000, 3)


def distribution(values):
    """Nearest-rank quantiles; never turn a missing observation into a zero."""
    data = sorted(values)
    return {
        "n": len(data),
        **{f"p{p}_ms": data[math.ceil(len(data) * p / 100) - 1] if data else None for p in (50, 95)},
    }


def prepare(source, args):
    source = source.resolve(strict=True)
    if not (source / "Cargo.toml").is_file():
        raise ValueError(f"not a Cargo root: {source}")
    for path in (args.work_dir, args.output_json, args.output_md):
        if path.resolve().is_relative_to(source) or path.resolve().is_relative_to("/tmp"):
            raise ValueError(f"choose disk paths outside the input and /tmp: {path}")
    if args.output_json.resolve() == args.output_md.resolve():
        raise ValueError("JSON and Markdown need distinct paths")
    args.work_dir = args.work_dir.resolve()
    args.work_dir.mkdir(parents=True, exist_ok=True)
    tmp = Path(os.environ.get("TMPDIR", args.work_dir / "tmp")).resolve()
    if tmp.is_relative_to("/tmp") or tmp.is_relative_to(source):
        tmp = args.work_dir / "tmp"
    tmp.mkdir(parents=True, exist_ok=True)
    os.environ.update(TMPDIR=str(tmp), TMP=str(tmp), TEMP=str(tmp))
    # Linux PR_SET_CHILD_SUBREAPER. When killpg kills Cargo and rustc together,
    # reap the orphaned children too; their CPU usage would otherwise go to init.
    if ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")
    return source


def write_reports(args, result, lines):
    for path, data in (
        (args.output_json, json.dumps(result, indent=2, ensure_ascii=False)),
        (args.output_md, "\n".join(lines)),
    ):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data + "\n", encoding="utf-8")


def copy_workspace(src, dest):
    # Do not follow a symlink into somebody else's target/ or source tree.
    def ignore(directory, names):
        skipped = {".git", "target"}
        for name in set(names) - skipped:
            path = Path(directory) / name
            if path.is_symlink() and (
                Path(os.readlink(path)).is_absolute() or not path.resolve().is_relative_to(src)
            ):
                raise ValueError(f"external or absolute symlink in input: {path}")
        return skipped

    shutil.copytree(src, dest, ignore=ignore, symlinks=True)
    return dest


def cargo_env(lane, jobs):
    target = str(lane.resolve())
    return dict(
        os.environ,
        CARGO_TARGET_DIR=target,
        CARGO_BUILD_TARGET_DIR=target,
        CARGO_BUILD_BUILD_DIR=target,
        CARGO_BUILD_JOBS=str(jobs),
        CARGO_TERM_COLOR="never",
        CARGO_TERM_PROGRESS_WHEN="never",
    )


def setup_command(root, env, *args):
    cmd = ["cargo", *args]
    result = subprocess.run(cmd, cwd=root, env=env, capture_output=True, check=False, timeout=600)
    if result.returncode:
        raise RuntimeError(f"{cmd}: {result.stderr.decode(errors='replace')[-2000:]}")
    return result.stdout


def descendants(pid):
    """Linux children are per *thread* (RA and Cargo spawn from worker threads)."""
    pending, seen = [pid], set()
    while pending:
        parent = pending.pop()
        try:
            for path in Path(f"/proc/{parent}/task").glob("*/children"):
                try:
                    children = path.read_text().split()
                except (FileNotFoundError, ProcessLookupError):
                    continue
                for child in map(int, children):
                    if child not in seen:
                        seen.add(child)
                        pending.append(child)
        except (FileNotFoundError, ProcessLookupError):
            continue
    return seen


def memory_snapshot():
    rows = []
    for pid in descendants(os.getpid()):
        proc = Path(f"/proc/{pid}")
        try:
            name = (proc / "comm").read_text().strip()
            # Linux comm is limited to 15 bytes. Keep proc-macro-srv identifiable.
            if name == "rust-analyzer-p":
                name = Path(os.readlink(proc / "exe")).name
            try:
                fields = {}
                with (proc / "smaps_rollup").open() as stream:
                    for line in stream:
                        if line.startswith(("Pss:", "Rss:")):
                            fields[line.split(":")[0]] = int(line.split()[1])
                rows.append(
                    {
                        "pid": pid,
                        "name": name,
                        "pss_kb": fields["Pss"],
                        "rss_kb": fields["Rss"],
                        "source": "smaps_rollup",
                    }
                )
            except (OSError, KeyError):
                for line in (proc / "status").read_text().splitlines():
                    if line.startswith("VmRSS:"):
                        rss = int(line.split()[1])
                        rows.append(
                            {"pid": pid, "name": name, "pss_kb": rss, "rss_kb": rss, "source": "VmRSS"}
                        )
                        break
        except (FileNotFoundError, ProcessLookupError):
            continue
    return {
        "pss_mb": round(sum(r["pss_kb"] for r in rows) / 1024, 3),
        "rss_mb": round(sum(r["rss_kb"] for r in rows) / 1024, 3),
        "processes": rows,
    }


def disk_bytes(path):
    """Allocated space; count Cargo hardlinked artifacts just once."""
    seen, total = set(), 0
    for directory, _, files in os.walk(path):
        for name in files:
            try:
                st = os.lstat(os.path.join(directory, name))
            except (FileNotFoundError, NotADirectoryError):
                continue
            key = (st.st_dev, st.st_ino)
            if key not in seen:
                total += st.st_blocks * 512
                seen.add(key)
    return total


class Sampler:
    """Combined, simultaneous samples, not a sum of independent process peaks."""

    def __init__(self, path, interval=0.02):
        self.path, self.interval = path, interval
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self._sample, daemon=True)
        self.peak = {"pss_mb": 0, "processes": []}
        self.names, self.fallback = set(), set()
        self.samples, self.error = 0, None

    def __enter__(self):
        self.initial_disk = self.peak_disk = disk_bytes(self.path)
        self.thread.start()
        return self

    def _sample(self):
        try:
            next_disk = now() + 1
            while not self.stop.is_set():
                snapshot = memory_snapshot()
                self.samples += 1
                for row in snapshot["processes"]:
                    self.names.add(row["name"])
                    if row["source"] != "smaps_rollup":
                        self.fallback.add(row["name"])
                if snapshot["pss_mb"] > self.peak["pss_mb"]:
                    self.peak = snapshot
                if now() >= next_disk:
                    self.peak_disk = max(self.peak_disk, disk_bytes(self.path))
                    next_disk = now() + 1
                self.stop.wait(self.interval)
        except Exception as exc:  # noqa: BLE001 - transfer sampler errors to the caller
            self.error = exc

    def __exit__(self, *exc):
        self.stop.set()
        self.thread.join()
        self.final_disk = disk_bytes(self.path)
        if self.error and not exc[0]:
            raise self.error

    def report(self):
        return {
            "peak_pss_mb": self.peak["pss_mb"],
            "peak_sample": self.peak,
            "processes_seen": sorted(self.names),
            "rss_fallback": sorted(self.fallback),
            "samples": self.samples,
            "sample_interval_ms": self.interval * 1000,
            "disk_delta_mb": round((self.final_disk - self.initial_disk) / MIB, 3),
            "disk_steady_mb": round(self.final_disk / MIB, 3),
            "disk_peak_mb": round(max(self.final_disk, self.peak_disk) / MIB, 3),
        }


def kill_group(pid):
    with contextlib.suppress(ProcessLookupError):
        os.killpg(pid, signal.SIGKILL)


class Job:
    """One private session. A single waiter owns wait4, including on cancellation."""

    def __init__(self, root, env, command):
        self.command = list(command)
        self.done = threading.Event()
        self.cancelled = self.timed_out = False
        self.cpu_ms = 0.0
        with contextlib.ExitStack() as files:
            self.out = files.enter_context(tempfile.TemporaryFile())
            self.err = files.enter_context(tempfile.TemporaryFile())
            self.start = now()
            self.proc = subprocess.Popen(
                command,
                cwd=root,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=self.out,
                stderr=self.err,
                start_new_session=True,
            )
            self.files = files.pop_all()
        threading.Thread(target=self._reap, daemon=True).start()

    def _reap(self):
        while True:
            try:
                pid, status, usage = os.wait4(-self.proc.pid, 0)
            except ChildProcessError:
                break
            self.cpu_ms += (usage.ru_utime + usage.ru_stime) * 1000
            if pid == self.proc.pid:
                self.proc.returncode = os.waitstatus_to_exitcode(status)
        self.end = now()
        self.done.set()

    def wait(self, timeout=1800):
        if not self.done.wait(max(0, timeout - (now() - self.start))):
            self.timed_out = True
            self.cancel()
        return self

    def cancel(self):
        if not self.done.is_set():
            kill_group(self.proc.pid)
            if not self.done.wait(15):
                raise TimeoutError(f"unreaped process group {self.proc.pid}")
            self.cancelled = self.proc.returncode == -signal.SIGKILL
        return self

    def output(self):
        self.wait()
        self.out.seek(0)
        self.err.seek(0)
        return self.out.read(), self.err.read()

    def stats(self):
        self.wait()
        return {
            "command": self.command,
            "exit_code": self.proc.returncode,
            "wall_ms": ms(self.start, self.end),
            "cpu_ms": round(self.cpu_ms, 3),
            "cancelled": self.cancelled,
            "timed_out": self.timed_out,
        }

    def close(self):
        self.cancel()
        self.files.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()


def position(text, needle):
    before = text[: text.index(needle)]
    return {
        "line": before.count("\n"),
        "character": len(before.rsplit("\n", 1)[-1].encode("utf-16-le")) // 2,
    }


def read_frame(stream):
    headers = {}
    while True:
        line = stream.readline(8193)
        if not line:
            raise EOFError("rust-analyzer closed stdio")
        if line in (b"\r\n", b"\n"):
            break
        if len(line) > 8192 or b":" not in line:
            raise ValueError("bad LSP header")
        name, value = line.split(b":", 1)
        headers[name.strip().lower()] = value.strip()
    length = int(headers[b"content-length"])
    if not 0 < length <= 256 * MIB:
        raise ValueError(f"invalid LSP frame length: {length}")
    body = stream.read(length)
    if len(body) != length:
        raise EOFError("short LSP frame")
    return json.loads(body)


class RustAnalyzer:
    """Single-caller LSP client. Drain stdout even while the caller runs Cargo."""

    def __init__(self, root, env, timeout=600):
        self.root, self.timeout = root, timeout
        self.folders = [{"uri": root.as_uri(), "name": root.name}]
        self.options = {
            "checkOnSave": False,
            "cargo": {"buildScripts": {"enable": True}, "extraArgs": ["--locked"]},
            "procMacro": {"enable": True},
            "cachePriming": {"enable": True},
        }
        self.messages = queue.Queue()
        self.write_lock = threading.Lock()
        self.versions, self.published, self.active = {}, {}, {}
        self.progress, self.status, self.next_id = [], {}, 0
        with contextlib.ExitStack() as files:
            self.stderr = files.enter_context(tempfile.TemporaryFile())
            self.start = now()
            self.proc = subprocess.Popen(
                ["rust-analyzer"],
                cwd=root,
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=self.stderr,
                start_new_session=True,
            )
            self.files = files.pop_all()
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()

    def close(self):
        if self.stderr.closed:
            return
        # Idle eviction is a process-group kill, not a request to trim RA caches.
        kill_group(self.proc.pid)
        self.proc.wait(timeout=15)
        with contextlib.suppress(ChildProcessError):
            while True:
                os.waitpid(-self.proc.pid, 0)
        self.reader.join(timeout=5)
        self.proc.stdin.close()
        self.proc.stdout.close()
        self.files.close()

    def _read(self):
        try:
            while True:
                msg = read_frame(self.proc.stdout)
                if not isinstance(msg, dict):
                    raise TypeError("LSP frame is not an object")
                if "id" in msg and "method" in msg:
                    # Do not block RA on a client request during an LLM pause.
                    self._respond(msg)
                else:
                    self.messages.put((now(), msg))
        except (OSError, TypeError, ValueError, KeyError, EOFError) as exc:
            self.messages.put((now(), exc))

    def _send(self, **msg):
        body = json.dumps({"jsonrpc": "2.0", **msg}, ensure_ascii=False).encode()
        with self.write_lock:
            self.proc.stdin.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
            self.proc.stdin.flush()

    def _config(self, item):
        value = self.options
        for key in item.get("section", "").split("."):
            if key not in ("", "rust-analyzer"):
                value = value.get(key) if isinstance(value, dict) else None
        return value

    def _respond(self, msg):
        method, params = msg["method"], msg.get("params") or {}
        if method == "workspace/configuration":
            reply = [self._config(item) for item in params["items"]]
        elif method == "workspace/workspaceFolders":
            reply = self.folders
        elif method in (
            "window/workDoneProgress/create",
            "client/registerCapability",
            "client/unregisterCapability",
            "window/showMessageRequest",
            "workspace/diagnostic/refresh",
            "workspace/semanticTokens/refresh",
            "workspace/inlayHint/refresh",
            "workspace/codeLens/refresh",
        ):
            reply = None
        else:
            self._send(id=msg["id"], error={"code": -32601, "message": method})
            return
        self._send(id=msg["id"], result=reply)

    def _receive(self, deadline):
        try:
            if now() >= deadline:
                raise queue.Empty
            at, msg = self.messages.get(timeout=max(0, deadline - now()))
        except queue.Empty:
            raise TimeoutError(
                f"LSP timeout; status={self.status}, active={list(self.active)}, "
                f"progress={self.progress[-5:]}"
            ) from None
        if isinstance(msg, BaseException):
            self.stderr.seek(max(0, os.fstat(self.stderr.fileno()).st_size - 2048))
            tail = self.stderr.read().decode(errors="replace")
            raise RuntimeError(f"LSP reader stopped: {msg}; stderr: {tail}") from msg  # noqa: TRY004
        if "method" not in msg:
            return msg
        method, params = msg["method"], msg.get("params") or {}
        if method == "$/progress":
            token, value = params["token"], params["value"]
            if value.get("kind") == "begin":
                row = {"token": token, "title": value.get("title"), "begin_ms": ms(self.start, at)}
                self.progress.append(row)
                self.active[token] = row
            elif value.get("kind") == "end" and token in self.active:
                self.active.pop(token)["end_ms"] = ms(self.start, at)
        elif method == "experimental/serverStatus":
            self.status = params
        elif method == "textDocument/publishDiagnostics":
            self.published[params["uri"]] = params

    def call(self, method, params, deadline=None):
        deadline = deadline or now() + self.timeout
        while True:
            self.next_id += 1
            self._send(id=self.next_id, method=method, params=params)
            while True:
                response = self._receive(deadline)
                if response and response.get("id") == self.next_id:
                    break
            if "error" not in response:
                return response["result"]
            if response["error"]["code"] not in (-32800, -32801, -32802):
                raise RuntimeError(f"{method}: {response['error']}")
            time.sleep(0.01)  # RA invalidated a Salsa snapshot during this request.

    def initialize(self):
        deadline = self.start + self.timeout
        capabilities = {
            "window": {"workDoneProgress": True},
            "workspace": {
                "workspaceFolders": True,
                "configuration": True,
                "diagnostics": {"refreshSupport": True},
            },
            "textDocument": {
                "documentSymbol": {"hierarchicalDocumentSymbolSupport": True},
                "diagnostic": {},
                "publishDiagnostics": {"versionSupport": True},
            },
            "experimental": {"serverStatusNotification": True},
        }
        server = self.call(
            "initialize",
            {
                "processId": os.getpid(),
                "rootUri": self.root.as_uri(),
                "workspaceFolders": self.folders,
                "capabilities": capabilities,
                "initializationOptions": self.options,
            },
            deadline,
        )
        self.pull = bool(server["capabilities"].get("diagnosticProvider"))
        initialized_ms = ms(self.start)
        self._send(method="initialized", params={})
        # A progress token ending alone is NOT a barrier. Metadata, BuildData,
        # proc-macro loading and priming are separate workDone phases.
        while not (
            any(p["title"] in ("Indexing", "Roots Scanned") for p in self.progress)
            and not self.active
            and self.status.get("quiescent")
        ):
            self._receive(deadline)
        return {
            "server": server.get("serverInfo"),
            "checkOnSave": False,
            "initialize_ms": initialized_ms,
            "quiescent_ms": ms(self.start),
            "status": self.status,
            "progress": list(self.progress),
            "diagnostics": "pull" if self.pull else "push",
        }

    def sync(self, path, text, save=False):
        uri = path.as_uri()
        version = self.versions.get(uri, 0) + 1
        self.versions[uri] = version
        self.published.pop(uri, None)
        doc = {"uri": uri, "version": version}
        if version == 1:
            self._send(
                method="textDocument/didOpen",
                params={"textDocument": dict(doc, languageId="rust", text=text)},
            )
        else:
            self._send(
                method="textDocument/didChange",
                params={"textDocument": doc, "contentChanges": [{"text": text}]},
            )
        if save:
            self._send(method="textDocument/didSave", params={"textDocument": {"uri": uri}})

    def diagnostics(self, path, first_line, expect_error):
        uri = path.as_uri()
        deadline = now() + min(self.timeout, 60)
        while True:
            if self.pull:
                # Deliberately omit previousResultId: RA's constant resultId is not a revision.
                report = self.call("textDocument/diagnostic", {"textDocument": {"uri": uri}}, deadline)
                items = report["items"]
            else:
                while self.published.get(uri, {}).get("version") != self.versions[uri]:
                    self._receive(deadline)
                items = self.published.pop(uri)["diagnostics"]
            errors = [
                d for d in items if d.get("severity") == 1 and d["range"]["start"]["line"] >= first_line
            ]
            if bool(errors) == expect_error:
                return errors
            if now() >= deadline:
                raise TimeoutError(f"no expected L1 diagnostic transition: {errors[:1]}")
            time.sleep(0.01)

    def query(self, name, path, text, needle=""):
        doc = {"uri": path.as_uri()}
        if name == "outline":
            return self.call("textDocument/documentSymbol", {"textDocument": doc})
        if name == "search_api":
            return self.call("workspace/symbol", {"query": needle})
        params = {"textDocument": doc, "position": position(text, needle)}
        if name == "references":
            params["context"] = {"includeDeclaration": True}
        method = {
            "symbol": "textDocument/hover",
            "references": "textDocument/references",
            "implementations": "textDocument/implementation",
            "expand_macro": "rust-analyzer/expandMacro",
        }[name]
        return self.call(method, params)


# Stable anchors make the *same* edits meaningful in a lib, bin or virtual workspace.
# Each invalidation is confined to the private copy, and is checked before timing
# the next one. These are controlled intra-crate probes, not repo-specific API edits.
PROBE = """
#[allow(dead_code, missing_docs)]
pub mod erythro_d_probe {
    pub trait ErythroDProbe { fn read(&self) -> u32; }
    pub struct Reader;
    impl ErythroDProbe for Reader { fn read(&self) -> u32 { 7 } }
    macro_rules! erythro_value { ($x:expr) => { $x }; }
    pub fn transform(value: u32) -> u32 { value + 1 }
    pub fn consume(input: &impl ErythroDProbe) -> u32 {
        transform(erythro_value!(input.read()))
    }
}
"""


def choose_source(root, env, source):
    if source:
        path = (root / source).resolve(strict=True)
    else:
        meta = json.loads(
            setup_command(root, env, "metadata", "--locked", "--no-deps", "--format-version=1")
        )
        candidates = [
            (0 if "lib" in t["kind"] else 1 if "bin" in t["kind"] else 2, t["src_path"])
            for p in meta["packages"]
            if p["id"] in meta["workspace_members"]
            for t in p["targets"]
            if {"lib", "bin", "proc-macro"} & set(t["kind"])
        ]
        if not candidates:
            raise ValueError("no lib/bin found; pass --source relative/to/file.rs")
        path = Path(min(candidates)[1]).resolve(strict=True)
    if not path.is_relative_to(root) or path.suffix != ".rs":
        raise ValueError("source must be a Rust file inside the copied workspace")
    return path


def measure_l1(root, env, file, original, args):
    text = original + PROBE
    file.write_text(text)
    with Sampler(root.parent) as sampler, RustAnalyzer(root, env, args.timeout) as ra:
        cold = ra.initialize()
        ra.sync(file, text)
        hover = ra.query("symbol", file, text, "ErythroDProbe")
        phases = cold["progress"]
        build = [p for p in phases if "compile-time-deps" in p["title"]]
        index = [p for p in phases if p["title"] in ("Indexing", "Roots Scanned")]
        ready = bool(hover and build and index and cold["status"]["health"] == "ok")
        cold.update(
            project_load_ms=build[0]["begin_ms"] if build else None,
            build_data_ms=round(sum(p["end_ms"] - p["begin_ms"] for p in build), 3),
            build_data_end_ms=build[-1]["end_ms"] if build else None,
            index_end_ms=index[-1]["end_ms"] if index else None,
            semantic_ready_ms=ms(ra.start) if ready else None,
            state="SemanticReady" if ready else "Degraded",
        )
        first = original.count("\n") + 1
        ra.diagnostics(file, first, False)
        edits = {
            "syntax": ("value + 1", "value +"),
            "body": ("value + 1", "false"),
            "public_signature": ("transform(value: u32)", "transform(value: bool)"),
        }
        queries = {
            "outline": "",
            "search_api": "ErythroDProbe",
            "symbol": "ErythroDProbe",
            "references": "ErythroDProbe",
            "implementations": "ErythroDProbe",
            "expand_macro": "erythro_value!",
        }
        observations = {name: [] for name in (*edits, *queries)}
        for _ in range(args.samples):
            for name, change in edits.items():
                changed = original + PROBE.replace(*change)
                start = now()
                file.write_text(changed)
                ra.sync(file, changed, save=True)
                errors = ra.diagnostics(file, first, True)
                observations[name].append({"ms": ms(start), "errors": [e.get("code") for e in errors]})
                file.write_text(text)
                ra.sync(file, text, save=True)
                ra.diagnostics(file, first, False)
            for name, needle in queries.items():
                start = now()
                response = ra.query(name, file, text, needle)
                count = len(response) if isinstance(response, list) else int(bool(response))
                observations[name].append({"ms": ms(start), "results": count})
        warm = {k: dict(distribution(row["ms"] for row in v), samples=v) for k, v in observations.items()}
        idle = memory_snapshot()
        evict = now()
        ra.close()
        after = memory_snapshot()
        released = bool(idle["rss_mb"] and not after["processes"])
        eviction = {"before": idle, "after": after, "wall_ms": ms(evict), "full_rss_return": released}
    if idle["pss_mb"] > sampler.peak["pss_mb"]:
        sampler.peak = idle
    return dict(cold=cold, warm=warm, idle_eviction=eviction, **sampler.report())


def revise(text, revision):
    """Only modify the appended probe, even when the user's code has similar lines."""
    return text.removesuffix(PROBE) + PROBE.replace("value + 1 }", f"value + {revision} }}")


def compiler_running(job):
    for pid in descendants(job.proc.pid):
        try:
            argv = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
            if b"--crate-name" in argv and b"--print" not in argv and b"___" not in argv:
                return True
        except (FileNotFoundError, ProcessLookupError):
            continue
    return False


def check_result(job):
    out, err = job.output()
    stats = job.stats()
    is_l2 = job.command[1] == "check"
    finished = None
    if is_l2:
        try:
            for line in out.splitlines():
                event = json.loads(line)
                if event.get("reason") == "build-finished":
                    finished = event["success"]
        except (ValueError, KeyError, AttributeError):
            finished = None
    ok = stats["exit_code"] == 0 and not job.timed_out and (not is_l2 or finished is True)
    stats.update(ok=ok, lock_messages=err.count(b"Blocking waiting for file lock"))
    if not ok:
        stats["error_tail"] = (out[-1000:] + err[-1000:]).decode(errors="replace")
    return stats


def burst(root, file, env, text, args):
    def edit(revision):
        body = revise(text, revision)
        file.write_text(body)
        return body

    with Sampler(root.parent) as sampler:
        edit(2)
        with Job(root, env, CHECK) as job:
            deadline = now() + args.timeout
            while not job.done.is_set() and now() < deadline and not compiler_running(job):
                time.sleep(0.002)
            observed = not job.done.is_set() and now() < deadline
            start = now()
            edit(3)
            job.cancel()
            mid = dict(job.stats(), compiler_observed=observed, edit_to_reap_ms=ms(start))

        # Real trailing-edge debounce, with at most one running job and the
        # latest dirty revision. The last pull bypasses any additional wait.
        start = now()
        discarded = []
        for revision in range(20):
            expected = edit(revision + 4)
            last_edit = now()
            fire = last_edit + args.debounce_ms / 1000
            if revision == 19:
                break
            next_edit = last_edit + args.edit_interval_ms / 1000
            if fire < next_edit:
                time.sleep(max(0, fire - now()))
                with Job(root, env, CHECK) as running:
                    time.sleep(max(0, next_edit - now()))
                    discarded.append(running.cancel().stats())
            else:
                time.sleep(max(0, next_edit - now()))
        edits_ms = ms(start)
        time.sleep(max(0, fire - now()))
        pull = now()
        with Job(root, env, CHECK) as last:
            final = check_result(last.wait(args.timeout))
            final["validated"] = file.read_text() == expected
            wait = ms(pull)
    runs = [mid, *discarded, final]
    cancelled = [j for j in runs if j["cancelled"]]
    wasted = sum(j["cpu_ms"] for j in cancelled)
    total = sum(j["cpu_ms"] for j in runs)
    return dict(
        mid_build=mid,
        edits=20,
        edits_ms=edits_ms,
        debounce_ms=args.debounce_ms,
        builds_started=len(discarded) + 1,
        coalesced=19 - len(discarded),
        superseded=discarded,
        final=final,
        diagnostics_get_ms=wait,
        cancelled_cpu_ms=round(wasted, 3),
        cancelled_cpu_ratio=wasted / total if total else None,
        cancelled_wall_ms=round(sum(j["wall_ms"] for j in cancelled), 3),
        **sampler.report(),
    )


def measure_locks(jobs, timeout):
    # A Cargo "Blocking" line has no matching unlock line. Sample actual kernel
    # waiter rows instead of mislabelling the rest of compilation as lock time.
    waited = {job.proc.pid: 0.0 for job in jobs}
    start = prev = now()
    while any(not job.done.is_set() for job in jobs):
        if now() - start > timeout:
            break  # The per-job waiters own timeout and cancellation.
        blocked = set()
        for line in Path("/proc/locks").read_text().splitlines():
            parts = line.split()
            if len(parts) > 5 and parts[1] == "->":
                blocked.add(int(parts[5]))
        sample = now()
        for pid in blocked & waited.keys():
            waited[pid] += sample - prev
        prev = sample
        time.sleep(0.005)
    return {pid: round(seconds * 1000, 3) for pid, seconds in waited.items()}


def contention(sandbox, trees, args):
    def validated_result(job, file, expected):
        row = check_result(job.wait(args.timeout))
        row["validated"] = file.read_text() == expected
        if job.command[1] == "check":
            # Time publication independently of the other tree and slower tests.
            row["diagnostics_get_ms"] = ms(job.start)
        return row

    test = ["cargo", "test", "--workspace", "--locked"]
    if args.no_run:
        test.append("--no-run")
    # Prime both trees equivalently. No timings flags and no shared target
    # between worktrees. L2 and L3 within each tree deliberately share one lane.
    warmup = []
    for root, env, _, _ in trees:
        for cmd in (CHECK, test if args.no_run else [*test, "--no-run"]):
            with Job(root, env, cmd) as job:
                warmup.append(check_result(job.wait(args.timeout)))
    runs = []
    with Sampler(sandbox) as sampler:
        for sample in range(args.samples):
            pending = []
            with ThreadPoolExecutor(max_workers=2 * len(trees)) as pool, contextlib.ExitStack() as stack:
                for index, (root, env, file, text) in enumerate(trees):
                    expected = revise(text, 100 + sample + index + 100 * len(trees))
                    file.write_text(expected)
                    for level, cmd in (("L3", test), ("L2", CHECK)):
                        job = stack.enter_context(Job(root, env, cmd))
                        pending.append(
                            (index, level, job, pool.submit(validated_result, job, file, expected))
                        )
                locks = measure_locks([row[2] for row in pending], args.timeout)
                for index, level, job, future in pending:
                    row = future.result()
                    row.update(level=level, tree=index, sample=sample, lock_wait_ms=locks[job.proc.pid])
                    runs.append(row)
    l2 = [r for r in runs if r["level"] == "L2" and r["ok"] and r["validated"]]
    return dict(
        worktrees=len(trees),
        runs=runs,
        warmup=warmup,
        diagnostics_get=distribution(r["diagnostics_get_ms"] for r in l2),
        lock_wait=distribution(r["lock_wait_ms"] for r in runs),
        lock_method="/proc/locks blocked PID, sampled ~5 ms; short waits may be missed",
        all_ok=all(r["ok"] for r in warmup + runs) and all(r["validated"] for r in runs),
        **sampler.report(),
    )


def experiment(repo, sandbox, args):
    root = copy_workspace(repo, sandbox / "a")
    env = cargo_env(sandbox / "lane-a", args.jobs)
    generated = not (root / "Cargo.lock").is_file()
    if generated:
        setup_command(root, env, "generate-lockfile")
    file = choose_source(root, env, args.source)
    rel = file.relative_to(root)
    original = file.read_text()
    result = {
        "repo": str(repo),
        "source": str(rel),
        "lock_generated_in_copy": generated,
        "jobs_per_cargo": args.jobs,
        "samples": args.samples,
        "embedded_ra_ap_worker": "not_built_yet_p0_uses_lsp",
        "cargo": setup_command(root, env, "--version").decode().strip(),
        "l1": measure_l1(root, env, file, original, args),
    }
    if not args.l1_only:
        text = original + PROBE
        other = copy_workspace(root, sandbox / "b")
        trees = [
            (root, env, file, text),
            (other, cargo_env(sandbox / "lane-b", args.jobs), other / rel, text),
        ]
        result["burst"] = burst(root, file, env, text, args)
        result["same_lane"] = contention(sandbox, trees[:1], args)
        result["parallel"] = contention(sandbox, trees, args)
    return result


def markdown(result):
    l1, cold = result["l1"], result["l1"]["cold"]
    idle = l1["idle_eviction"]
    lines = [
        "# Experiment D — private rust-analyzer",
        "",
        f"Input: `{result['repo']}`, controlled probe in `{result['source']}`.",
        f"Embedded worker: `{result['embedded_ra_ap_worker']}` (no A/B claim).",
        "",
        (
            f"**{cold['state']}** · initialize {cold['initialize_ms']} ms · "
            f"ProjectLoad {cold['project_load_ms']} ms · BuildData {cold['build_data_ms']} ms · "
            f"SemanticReady {cold['semantic_ready_ms']} ms from spawn."
        ),
        (
            f"Tree peak PSS {l1['peak_pss_mb']} MiB; VmRSS fallbacks: {l1['rss_fallback']}. "
            f"Idle RSS {idle['before']['rss_mb']} → {idle['after']['rss_mb']} MiB "
            f"(fully released: {idle['full_rss_return']})."
        ),
        "",
        "| Warm L1 (provisional) | n | p50 ms | p95 ms | empty results |",
        "|---|---:|---:|---:|---:|",
    ]
    for name, data in l1["warm"].items():
        empty = sum(s.get("results") == 0 for s in data["samples"])
        lines.append(f"| {name} | {data['n']} | {data['p50_ms']} | {data['p95_ms']} | {empty} |")
    if "burst" in result:
        b = result["burst"]
        lines.extend(
            [
                "",
                (
                    f"20 edits: {b['coalesced']} coalesced. Mid-build cancelled: "
                    f"{b['mid_build']['cancelled']}; discarded CPU {b['cancelled_cpu_ms']} ms, "
                    f"wall {b['cancelled_wall_ms']} ms, CPU ratio {b['cancelled_cpu_ratio']}. "
                    f"Final check OK: {b['final']['ok'] and b['final']['validated']}."
                ),
                "",
                (
                    "| L2 + L3 | n L2 | p50 ms | p95 ms | lock p95 ms | peak PSS MiB | "
                    "disk Δ MiB | peak disk MiB | all OK |"
                ),
                "|---|---:|---:|---:|---:|---:|---:|---:|---|",
            ]
        )
        for key in ("same_lane", "parallel"):
            c = result[key]
            d = c["diagnostics_get"]
            lines.append(
                f"| {c['worktrees']} tree(s) | {d['n']} | {d['p50_ms']} | {d['p95_ms']} "
                f"| {c['lock_wait']['p95_ms']} | {c['peak_pss_mb']} | "
                f"{c['disk_delta_mb']} | {c['disk_peak_mb']} | {c['all_ok']} |"
            )
        lines.extend(
            [
                "",
                result["parallel"]["lock_method"] + ". "
                "Only successful, validated checks enter diagnostics.get percentiles.",
            ]
        )
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("repo", "work-dir", "output-json", "output-md"):
        parser.add_argument("--" + key, type=Path, required=True)
    parser.add_argument("--source", help="relative lib.rs/main.rs to instrument (auto via metadata)")
    parser.add_argument("--samples", type=int, default=5, help="warm repetitions per case")
    cpus = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else (os.cpu_count() or 4)
    parser.add_argument("--jobs", type=int, default=max(1, cpus // 4))
    parser.add_argument("--timeout", type=int, default=1200, help="seconds per operation")
    parser.add_argument("--debounce-ms", type=int, default=250)
    parser.add_argument("--edit-interval-ms", type=int, default=25)
    parser.add_argument("--l1-only", action="store_true", help="omit contention and cancellation")
    parser.add_argument("--no-run", action="store_true", help="L3 build only (default: run tests)")
    args = parser.parse_args()
    if min(args.samples, args.jobs, args.timeout) < 1 or min(args.debounce_ms, args.edit_interval_ms) < 0:
        parser.error("invalid sample count, jobs or time")
    repo = prepare(args.repo, args)
    with tempfile.TemporaryDirectory(dir=args.work_dir, prefix="experiment-d-") as temp:
        result = experiment(repo, Path(temp), args)
        write_reports(args, result, markdown(result))


if __name__ == "__main__":
    main()
