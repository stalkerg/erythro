#!/usr/bin/env python3
"""Experiment A: isolated edit-to-result benchmarks for trusted Rust workspaces.

Run from anywhere; neither repository paths nor target directories need be unique.
The sandbox is a copy, not a security boundary: Cargo runs build scripts and tests.
Requires Python 3.10+, Cargo and a Unix host. No --timings or privileged tools.
"""

import argparse
import json
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from collections import defaultdict, deque
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path.home() / "tmp/erythro-step0"
WRAPPER = Path(__file__).resolve().with_name("linker_timer_wrapper.sh")
MIB = 1024 * 1024
INTERVAL = 0.1


def capture(src, env, *cmd):
    result = subprocess.run(
        cmd, cwd=src, env=env, check=False, capture_output=True, text=True, errors="replace"
    )
    if result.returncode:
        raise RuntimeError(f"{' '.join(cmd)}: {result.stderr[-2000:]}")
    return result.stdout.strip()


def copy_source(source, dest):
    # Don't follow symlinks into an original checkout, including during edits.
    shutil.copytree(source, dest, symlinks=True, ignore=shutil.ignore_patterns(".git", "target"))
    for path in dest.rglob("*"):
        if path.is_symlink() and not path.resolve().is_relative_to(dest):
            raise ValueError(f"symlink leaves the sandbox: {path.relative_to(dest)}")


def discover(meta, src):
    """Use package paths, not dependency aliases. Binary-only crates aren't deps."""
    packages = {p["name"]: p for p in meta["packages"]}
    libs, roots, tests, scripts = {}, {}, [], {}
    for name, pkg in packages.items():
        if not Path(pkg["manifest_path"]).resolve().is_relative_to(src):
            raise ValueError(f"external member: {name}")
        for t in pkg["targets"]:
            path = Path(t["src_path"]).resolve()
            if not path.is_relative_to(src):
                raise ValueError(f"external target: {path}")
            key = f"{name}:{t['name']}"
            if "custom-build" in t["kind"]:
                scripts[name] = path
            elif "test" in t["kind"]:
                tests.append(key)
            elif "bin" in t["kind"] and not t.get("required-features"):
                roots.setdefault(name, path)
            elif set(t["kind"]) & {"lib", "rlib", "dylib", "proc-macro"}:
                libs[name] = path
                roots[name] = path
            elif set(t["kind"]) & {"staticlib", "cdylib"}:
                roots.setdefault(name, path)
    if not roots:
        raise ValueError("no default binary or library targets")
    reverse = defaultdict(set)
    deps = defaultdict(set)
    for name, pkg in packages.items():
        for dep in pkg["dependencies"]:
            if not dep.get("path"):
                continue
            path = Path(dep["path"]).resolve()
            if not path.is_relative_to(src):
                raise ValueError(f"external path dependency: {path}")
            parent = dep["name"]
            if dep["kind"] != "dev" and parent in libs:
                deps[name].add(parent)
                reverse[parent].add(name)

    def reachable(graph, name):
        seen, todo = set(), [name]
        while todo:
            for node in graph[todo.pop()] - seen:
                seen.add(node)
                todo.append(node)
        return seen

    defaults = set(meta.get("workspace_default_members", ()))
    # Prefer a real application over a standalone tool or an empty shell.
    leaf = max(
        roots,
        key=lambda n: (
            not reverse[n],
            packages[n]["id"] in defaults,
            len(reachable(deps, n)),
            len(packages[n]["dependencies"]),
        ),
    )
    upstream = reachable(deps, leaf)
    candidates = [
        n for n in libs if reverse[n] and not any("proc-macro" in t["kind"] for t in packages[n]["targets"])
    ]
    base = max(
        candidates, key=lambda n: (n in upstream, len(reachable(reverse, n)), len(reverse[n])), default=None
    )
    info = {
        "packages": len(packages),
        "leaf": leaf,
        "leaf_dependencies": sorted(upstream),
        "base": base,
        "reverse_deps": sorted(reachable(reverse, base)) if base else [],
        "integration_tests": tests,
        "build_scripts": {n: str(p.relative_to(src)) for n, p in scripts.items()},
    }
    return info, roots, scripts


@dataclass
class Edit:
    path: Path
    pattern: str
    note: str
    version: int = 0

    def set(self, version):
        if version == self.version:
            return
        before = self.pattern.replace("@N@", str(self.version))
        after = self.pattern.replace("@N@", str(version))
        text = self.path.read_text(encoding="utf-8")
        if text.count(before) != 1:
            raise ValueError(f"edit anchor lost or ambiguous in {self.path}")
        self.path.write_text(text.replace(before, after), encoding="utf-8")
        self.version = version


def prepare_edits(src, meta, info, roots, scripts):
    """Seed compatible probes once, before cold builds. Change one input at a time."""
    edits = {}
    leaf, base = info["leaf"], info["base"]

    def seed(name, path, pattern, note, pos=None, replace_len=0):
        path = path.resolve()
        if not path.is_relative_to(src):
            raise ValueError(f"edit outside sandbox: {path}")
        text = path.read_text(encoding="utf-8")
        pos = len(text) if pos is None else pos
        path.write_text(text[:pos] + pattern.replace("@N@", "0") + text[pos + replace_len :], encoding="utf-8")
        edits[name] = Edit(path, pattern, note)

    path = roots[leaf]
    # Only touch uncomplicated private function headers, never const fn or pub fn.
    match = re.search(r"(?m)^(?:async )?fn (\w+)\([^{};\n]*\)[^{};\n]*\{", path.read_text(encoding="utf-8"))
    if match:
        seed("private", path, "\n    let _erythro_body = @N@_u32;\n", f"local in fn {match[1]}", match.end())
    else:
        seed(
            "private",
            path,
            "\n#[allow(dead_code)]\nfn __erythro_leaf() -> u32 { @N@ }\n",
            "synthetic private fn body",
        )
    seed("comment", roots[base or leaf], "\n// erythro comment @N@\n", "comment only")
    if base:
        seed(
            "api",
            roots[base],
            "\n#[doc(hidden)]\npub fn __erythro_api(x: [u8; @N@]) -> [u8; @N@] { __erythro_generic(x).0 }\n",
            "public signature (array length), no call-site changes",
        )
    seed(
        "generic",
        roots[base or leaf],
        "\n#[allow(dead_code)]\nfn __erythro_generic<T>(v: T) -> (T, u32) { (v, @N@) }\n",
        "generic fn body",
    )
    if scripts:
        path = next(
            (scripts[n] for n in [leaf, base, *info["leaf_dependencies"]] if n in scripts),
            next(iter(scripts.values())),
        )
        main = re.search(r"(?m)^fn main\(\)[^{};\n]*\{", path.read_text(encoding="utf-8"))
        if main:
            seed(
                "build_rs",
                path,
                '\n    println!("cargo:rustc-env=ERYTHRO_INPUT=@N@");\n',
                "build script output",
                main.end(),
            )
        else:
            seed("build_rs", path, "\nconst _: u32 = @N@;\n", "build script source")

    def priority(pkg):
        name = pkg["name"]
        return name != leaf, name not in info["leaf_dependencies"]

    for pkg in sorted(meta["packages"], key=priority):
        if not pkg["features"]:
            continue
        path = Path(pkg["manifest_path"])
        text = path.read_text(encoding="utf-8")
        table = re.search(r"(?ms)^\[features\][^\n]*\n(.*?)(?=^\[|\Z)", text)
        if not table:
            continue
        default = re.search(r"(?m)^[ \t]*default\s*=\s*\[", table[1])
        if default:
            # A single contiguous replace must cover both the definition and use.
            pos = table.start(1) + default.start()
            pattern = "erythro_probe_@N@ = []\n" + default[0] + '"erythro_probe_@N@",'
        elif "default" not in pkg["features"]:
            pos = table.start(1)
            pattern = 'erythro_probe_@N@ = []\ndefault = ["erythro_probe_@N@"]\n'
        else:
            continue
        seed("feature", path, pattern, "active empty feature renamed", pos, len(default[0]) if default else 0)
        break
    seed("lock_comment", src / "Cargo.lock", "\n# erythro @N@\n", "lockfile comment, same graph")
    return edits


def disk_bytes(root):
    """Allocated lane bytes, counting hardlinked artifacts once. Outside the timer."""
    seen = set()
    size = 0
    todo = [root]
    while todo:
        with os.scandir(todo.pop()) as entries:
            for entry in entries:
                if entry.is_dir(follow_symlinks=False):
                    todo.append(entry.path)
                    continue
                st = entry.stat(follow_symlinks=False)
                if st.st_nlink > 1:
                    key = (st.st_dev, st.st_ino)
                    if key in seen:
                        continue
                    seen.add(key)
                size += st.st_blocks * 512
    return size


def sample_memory(pid, done, peaks):
    """Sample the process tree, including children launched by non-main threads."""
    if not Path("/proc/self").exists():
        return
    while not done.wait(0.01):
        todo, seen = [str(pid)], set()
        rss = pss = 0
        while todo:
            child = todo.pop()
            if child in seen:
                continue
            seen.add(child)
            proc = Path("/proc") / child
            try:
                for item in (proc / "task").iterdir():
                    try:
                        todo.extend((item / "children").read_text().split())
                    except OSError:
                        pass  # thread exited
                for line in (proc / "smaps_rollup").read_text().splitlines():
                    if line.startswith("Rss:"):
                        rss += int(line.split()[1])
                    elif line.startswith("Pss:"):
                        pss += int(line.split()[1])
            except OSError:
                pass  # short-lived process or unavailable accounting
        for key, kib in (("peak_rss_mib", rss), ("peak_pss_mib", pss)):
            if kib:
                peaks[key] = max(peaks.get(key, 0), kib / 1024)
        if done.wait(INTERVAL - 0.01):
            return


def link_stats(records):
    # Merge concurrent intervals. A sum can exceed the entire build wall time.
    total = busy = end = 0
    for record in sorted(records, key=lambda r: r["ts"]):
        start = record["ts"]
        duration = round(record["duration_ms"] * 1e6)
        total += duration
        busy += max(0, start + duration - max(start, end))
        end = max(end, start + duration)
    return {
        "link_count": len(records),
        "link_sum_ms": total / 1e6,
        "link_critical_path_ms": busy / 1e6,
        "links": records,
    }


def measure(src, env, argv, packages, timeout):
    """Keep child output streaming so first-error and test boundaries are timed."""
    log = Path(env["ERYTHRO_LINKER_LOG"])
    log.write_bytes(b"")
    tail = deque(maxlen=12)
    rebuilt, waits, peaks = set(), set(), {}
    first_error = build = starting = summary = None
    test_count = None
    done, timed_out = threading.Event(), threading.Event()
    start = time.monotonic_ns()
    proc = subprocess.Popen(
        argv,
        cwd=src,
        env=env,
        start_new_session=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
    )

    def kill():
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass

    def expire():
        timed_out.set()
        kill()

    timer = threading.Timer(timeout, expire)
    sampler = threading.Thread(target=sample_memory, args=(proc.pid, done, peaks))
    sampler.start()
    timer.start()
    try:
        for line in proc.stdout:
            ms = (time.monotonic_ns() - start) / 1e6
            line = line.strip()
            error = line.startswith(("error:", "error[", "FAIL ", "test result: FAILED"))
            if line.startswith('{"reason":'):
                try:
                    data = json.loads(line)
                except ValueError:
                    continue
                if data["reason"] == "build-finished":
                    build = ms
                elif data["reason"] == "compiler-artifact":
                    pkg = packages.get(data["package_id"])
                    if pkg and not data["fresh"]:
                        rebuilt.add(pkg)
                elif data["reason"] == "compiler-message":
                    error = data["message"]["level"] == "error"
                    line = data["message"]["message"]
                if not error:
                    continue
            if "Blocking waiting for file lock" in line:
                waits.add(line)
            if match := re.match(r"running (\d+) tests?\b", line):
                test_count = (test_count or 0) + int(match[1])
            if argv[1] == "nextest":
                if line.startswith("Finished ") and "profile" in line:
                    build = ms
                elif line.startswith("Starting "):
                    starting = ms
                    if match := re.search(r"(\d+) tests?\b", line):
                        test_count = int(match[1])
                elif line.startswith("Summary "):
                    summary = ms
            if error and first_error is None:
                first_error = ms
            if line:
                tail.append(line[:300])
        code = proc.wait()
        finish = time.monotonic_ns()
    finally:
        timer.cancel()
        done.set()
        if proc.poll() is None:
            kill()
            proc.wait()
        proc.stdout.close()
        sampler.join()

    wall = (finish - start) / 1e6
    row = dict(
        argv=argv,
        exit_code=code,
        start_ns=start,
        wall_ms=wall,
        status="timeout" if timed_out.is_set() else "error" if code else "ok",
        first_error_ms=first_error,
        lock_waits=sorted(waits),
        rebuilt=sorted(rebuilt),
        **peaks,
    )
    if code:
        row["error"] = "\n".join(tail)
    if test_count is not None:
        row["tests_reported"] = test_count
    records = [json.loads(line) for line in log.read_text().splitlines()]
    row.update(link_stats(records))
    if "--list" in argv or argv[1:3] == ["nextest", "list"]:
        if build is not None:
            row["discovery_ms"] = wall - build
    elif argv[1] == "nextest":
        if starting is not None:
            row["test_execution_ms"] = (summary or wall) - starting
            if build is not None:
                row["discovery_ms"] = starting - build
    elif argv[1] == "test" and "--no-run" not in argv:
        if build is not None:
            row["test_execution_ms"] = wall - build
    else:
        build = wall
    if build is not None and "--doc" not in argv:
        row["build_ms"] = build
        row["non_link_ms"] = max(0, build - row["link_critical_path_ms"])
    return row


def toolchains(src, env, host, rustc):
    """Never ask rustup to provision a missing nightly/toolchain."""

    def which(cmd):
        return shutil.which(cmd, path=env["PATH"])

    tools = {
        "default": env.get("ERYTHRO_REAL_LINKER", "cc"),
        "bfd": which("ld.bfd"),
        "mold": which("mold") or which("ld.mold"),
        "wild": which("wild") or which("ld.wild"),
        "cargo-nextest": which("cargo-nextest"),
        "clippy": which("cargo-clippy"),
        "nightly+cranelift": None,
    }
    nightlies = {"active": ["rustc"]} if "nightly" in rustc else {}
    if which("rustup"):
        for line in capture(src, env, "rustup", "toolchain", "list").splitlines():
            if line.startswith("nightly"):
                name = line.split()[0]
                nightlies[name] = ["rustup", "run", name, "rustc"]
    for name, cmd in nightlies.items():
        sysroot = capture(src, env, *cmd, "--print", "sysroot")
        directory = Path(sysroot) / "lib/rustlib" / host / "codegen-backends"
        if any(directory.glob("*rustc_codegen_cranelift*")):
            tools["nightly+cranelift"] = name
            break
    return {k: v or "not_installed" for k, v in tools.items()}


def backend_env(env, backend, tools):
    result = env.copy()
    if backend == "default":
        return result
    if backend == "nightly+cranelift":
        if tools[backend] != "active":
            result["RUSTUP_TOOLCHAIN"] = tools[backend]
        flag = "-Zcodegen-backend=cranelift"
    elif backend in ("wild", "mold") and shutil.which("clang", path=env["PATH"]):
        # --ld-path also works with a standalone binary without an ld.* symlink.
        result["ERYTHRO_REAL_LINKER"] = "clang"
        flag = "-Clink-arg=--ld-path=" + tools[backend]
    else:
        flag = "-Clink-arg=-fuse-ld=" + backend
    encoded = env.get("CARGO_ENCODED_RUSTFLAGS", "")
    flags = encoded.split("\x1f") if encoded else env.get("RUSTFLAGS", "").split()
    result["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join([*flags, flag])
    return result


class Experiment:
    def __init__(self, args, source, root, report):
        self.args, self.root, self.report = args, root, report
        self.src = root / "src"
        copy_source(source, self.src)
        tmp = root / "tmp"
        tmp.mkdir()
        self.env = dict(
            os.environ,
            TMPDIR=str(tmp),
            TEMP=str(tmp),
            TMP=str(tmp),
            CARGO_TERM_COLOR="never",
            CARGO_BUILD_JOBS=str(args.jobs),
            CARGO_INCREMENTAL="1",
            RUST_TEST_THREADS=str(args.jobs),
            PATH=str(args.bin_dir) + os.pathsep + os.environ["PATH"],
            CARGO_TARGET_DIR=str(root / "meta-target"),
            CARGO_BUILD_BUILD_DIR=str(root / "meta-build"),
        )
        self.env.pop("ERYTHRO_FUSE_LD", None)
        self.env.pop("CARGO_BUILD_TARGET_DIR", None)
        rustc = capture(self.src, self.env, "rustc", "-vV")
        host = re.search(r"(?m)^host: (.+)$", rustc)[1]
        self.env["CARGO_TARGET_" + host.upper().replace("-", "_") + "_LINKER"] = str(WRAPPER)
        self.tools = toolchains(self.src, self.env, host, rustc)
        report.update(
            rustc=rustc, cargo=capture(self.src, self.env, "cargo", "-V"), tools=self.tools, samples=[]
        )
        if self.available("cargo-nextest"):
            report["nextest_version"] = capture(self.src, self.env, "cargo", "nextest", "--version")
        meta = json.loads(
            capture(self.src, self.env, "cargo", "metadata", "--no-deps", "--format-version", "1")
        )
        if Path(meta["workspace_root"]).resolve() != self.src:
            raise ValueError("pass the workspace root containing Cargo.toml")
        info, roots, scripts = discover(meta, self.src)
        self.leaf = info["leaf"]
        self.has_docs = any(
            t.get("doctest")
            for p in meta["packages"]
            if not args.quick or p["name"] == self.leaf
            for t in p["targets"]
        )
        self.packages = {p["id"]: p["name"] for p in meta["packages"]}
        self.split = meta.get("build_directory") == self.env["CARGO_BUILD_BUILD_DIR"]
        report.update(workspace=info, build_dir_supported=self.split)
        if not (self.src / "Cargo.lock").exists():
            capture(self.src, self.env, "cargo", "generate-lockfile")
            report["lockfile_generated_in_copy"] = True
        # Resolve/download before measuring cold compilation, never modify an existing lock.
        capture(
            self.src,
            self.env,
            "cargo",
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            host,
        )
        self.edits = prepare_edits(self.src, meta, info, roots, scripts)
        leaf_packages = {self.leaf, *info["leaf_dependencies"]}
        self.leaf_files = {
            path for group in (roots, scripts) for name, path in group.items() if name in leaf_packages
        }
        self.leaf_files.update(
            Path(p["manifest_path"]).resolve() for p in meta["packages"] if p["name"] in leaf_packages
        )
        self.leaf_files.add(self.src / "Cargo.lock")
        report["edits"] = {
            k: {"file": str(e.path.relative_to(self.src)), "note": e.note} for k, e in self.edits.items()
        }

    def available(self, name):
        return self.tools[name] != "not_installed"

    def reset(self):
        for edit in self.edits.values():
            edit.set(0)

    def lane(self, root, key="shared", build_key=None, backend="default"):
        env = backend_env(self.env, backend, self.tools)
        env.update(
            CARGO_TARGET_DIR=str(root / key / "target"),
            CARGO_BUILD_BUILD_DIR=str(root / (build_key or key) / "build"),
            ERYTHRO_LINKER_LOG=str(self.root / f"{key}.jsonl"),
        )
        if not self.split:
            env["CARGO_BUILD_BUILD_DIR"] = env["CARGO_TARGET_DIR"]
        return env

    def run(self, case, mode, command, env, lane, *, concurrent=False):
        before = disk_bytes(lane) if not concurrent else None
        row = measure(self.src, env, ["cargo", *command], self.packages, self.args.timeout)
        row.update(
            case=case,
            mode=mode,
            temperature="warm_incremental" if mode in self.edits else mode,
            target_dir=str(Path(env["CARGO_TARGET_DIR"]).relative_to(self.root)),
            build_dir=str(Path(env["CARGO_BUILD_BUILD_DIR"]).relative_to(self.root)),
        )
        if not concurrent:
            row["disk_bytes"] = disk_bytes(lane)
            row["disk_delta_bytes"] = row["disk_bytes"] - before
        self.report["samples"].append(row)
        print(f"{case} {mode}: {row['status']} {row['wall_ms']:.1f} ms", file=sys.stderr)
        return row

    def series(self, name, command, env, lane, first, edits):
        # "first_use" is NOT cold: --quick reuses warmed dependencies.
        if self.run(name, first, command, env, lane)["status"] != "ok":
            return
        for mode in ["warm_noop", *edits]:
            for _ in range(self.args.repeats):
                if mode != "warm_noop":
                    edit = self.edits[mode]
                    edit.set(edit.version + 1)
                row = self.run(name, mode, command, env, lane)
                if row["status"] != "ok":
                    break

                if mode == "warm_noop" and name == "L3/default/no_run":
                    listing = [arg for arg in command if arg != "--no-run"]
                    self.run("L3/default/list", mode, [*listing, "--", "--list"], env, lane)
                    if self.has_docs:
                        docs = ["--doc" if arg == "--tests" else arg for arg in listing]
                        self.run("L3/default/doctest", mode, docs, env, lane)
                if mode == "warm_noop" and name == "L3/default/nextest":
                    listing = ["nextest", "list", *command[2 : command.index("--locked") + 1]]
                    self.run("L3/default/nextest_list", mode, listing, env, lane)

    def matrix(self, backend, commands):
        for _ in range(self.args.cold_repeats):
            with tempfile.TemporaryDirectory(dir=self.root) as tmp:
                lane = Path(tmp)
                env = self.lane(lane, backend=backend)
                for i, (name, cmd, edits) in enumerate(commands):
                    if i and not self.args.quick:
                        shutil.rmtree(lane)
                        lane.mkdir()
                    self.reset()
                    mode = "first_use" if i and self.args.quick else "cold"
                    self.series(name, cmd, env, lane, mode, edits)

    def transitions(self, layout):
        with tempfile.TemporaryDirectory(dir=self.root) as tmp:
            lane = Path(tmp)
            self.reset()
            steps = []
            for tool in ("check", "clippy"):
                key = "shared" if layout == "shared" else tool
                build = "shared" if layout == "shared_build" else key
                env = self.lane(lane, key, build)
                cmd = [tool, "--workspace", "--locked", "--message-format=json"]
                steps.append((tool, cmd, env))
            for i in range(self.args.repeats + 1):
                self.edits["private"].set(i)
                mode = "private" if i else "initial"
                for stage, cmd, env in [*steps, ("check_again", *steps[0][1:])]:
                    row = self.run(f"switch/{layout}/{stage}", mode, cmd, env, lane)
                    if row["status"] != "ok":
                        return
            if self.args.jobs < 2:
                return
            # Deliberate contention only here. Distinct log files even for a shared lane.
            with ThreadPoolExecutor(max_workers=2) as executor:
                for _ in range(self.args.repeats):
                    edit = self.edits["private"]
                    edit.set(edit.version + 1)
                    pending = []
                    for stage, cmd, env in steps:
                        pair_env = dict(
                            env,
                            CARGO_BUILD_JOBS=str(self.args.jobs // 2),
                            ERYTHRO_LINKER_LOG=str(self.root / f"{stage}.jsonl"),
                        )
                        pending.append(
                            executor.submit(
                                self.run,
                                f"parallel/{layout}/{stage}",
                                "private",
                                cmd,
                                pair_env,
                                lane,
                                concurrent=True,
                            )
                        )
                    rows = [f.result() for f in pending]
                    start = min(r["start_ns"] for r in rows)
                    elapsed = max((r["start_ns"] - start) / 1e6 + r["wall_ms"] for r in rows)
                    for row in rows:
                        row["parallel_pair_ms"] = elapsed

    def execute(self):
        edits = [k for k in self.edits if not self.args.quick or k not in ("generic", "lock_comment")]
        leaf_edits = [k for k in edits if self.edits[k].path in self.leaf_files]
        scopes = {
            "leaf": ["-p", self.leaf],
            "workspace": ["--workspace"],
            "all_targets": ["--workspace", "--all-targets"],
        }
        common = ["--locked", "--message-format=json"]
        tools = ["check", "clippy"] if self.available("clippy") else ["check"]
        l2 = [
            (f"L2/{tool}/{scope}", [tool, *flags, *common], leaf_edits if scope == "leaf" else edits)
            for tool in tools
            for scope, flags in scopes.items()
        ]
        self.matrix("default", l2)
        if "clippy" in tools:
            for layout in ["shared", "separate"] + (["shared_build"] if self.split else []):
                self.transitions(layout)

        scope = scopes["leaf" if self.args.quick else "workspace"]
        if self.args.quick:
            edits = leaf_edits
        tests = ["test", *scope, "--tests", *common]
        native = [("L3/default/no_run", [*tests, "--no-run"], edits), ("L3/default/test", tests, edits)]
        if self.available("cargo-nextest"):
            native.append(
                (
                    "L3/default/nextest",
                    [
                        "nextest",
                        "run",
                        *scope,
                        "--locked",
                        "--no-tests=warn",
                        "--test-threads",
                        str(self.args.jobs),
                    ],
                    edits,
                )
            )
        self.matrix("default", native)
        for backend in ("bfd", "mold", "wild", "nightly+cranelift"):
            if self.available(backend):
                self.matrix(
                    backend, [(f"L3/{backend}/test", tests, [e for e in edits if e in ("private", "api")])]
                )


METRICS = (
    "wall_ms",
    "first_error_ms",
    "build_ms",
    "non_link_ms",
    "link_sum_ms",
    "link_critical_path_ms",
    "discovery_ms",
    "test_execution_ms",
    "parallel_pair_ms",
    "peak_rss_mib",
    "peak_pss_mib",
    "disk_delta_bytes",
    "disk_bytes",
)


def stats(values):
    ordered = sorted(values)
    median = statistics.median(ordered)
    return {
        "n": len(ordered),
        "median": median,
        "p50": median,
        "p95": ordered[(95 * len(ordered) - 1) // 100],
        "max": ordered[-1],
    }


def summarize(samples):
    groups = defaultdict(list)
    for row in samples:
        groups[row["case"], row["mode"]].append(row)
    for (case, mode), rows in groups.items():
        ok = [r for r in rows if r["status"] == "ok"]
        item = {
            "case": case,
            "mode": mode,
            "n": len(ok),
            "failed": len(rows) - len(ok),
            "lock_waits": sum(bool(r["lock_waits"]) for r in rows),
        }
        for metric in METRICS:
            selected = rows if metric == "first_error_ms" else ok
            values = [r[metric] for r in selected if r.get(metric) is not None]
            if values:
                item[metric] = stats(values)
        yield item


def markdown(data):
    lines = [
        "# Experiment A — Cargo edit → result",
        "",
        (
            f"{data['date']} · jobs {data['jobs']} · repeats {data['repeats']} · "
            f"cold passes {data['cold_repeats']} · quick: {data['quick']}"
        ),
        "",
        *[f"- {note}" for note in data["method"]],
        "",
    ]
    for repo in data["repos"]:
        lines.extend([f"## {repo['source']}", ""])
        if "error" in repo:
            lines.extend(["Setup or measurement error:", "", "~~~", repo["error"], "~~~", ""])
        if "workspace" not in repo:
            continue
        ws = repo["workspace"]
        missing = ", ".join(k for k, v in repo["tools"].items() if v == "not_installed")
        lines.extend(
            [
                repo["rustc"].splitlines()[0] + " · " + repo["cargo"],
                "",
                (
                    f"- {ws['packages']} packages, {len(ws['integration_tests'])} integration "
                    f"targets, {len(ws['build_scripts'])} build scripts."
                ),
                (
                    f"- Leaf: {ws['leaf']}; base: {ws['base'] or 'n/a'} "
                    f"({len(ws['reverse_deps'])} declared consumers, transitive)."
                ),
                f"- Split build directory supported: {repo['build_dir_supported']}.",
                f"- not_installed: {missing or '—'}",
                "",
            ]
        )
        for name, edit in repo.get("edits", {}).items():
            lines.append(f"- {name}: {edit['file']} — {edit['note']}")
        lines.extend(
            [
                "",
                (
                    "| Case | Mode | OK / failed | p50 / p95 | Non-link | Link Σ / ∪ "
                    "| Discovery | Tests | RSS / PSS MiB | Δ MiB | Waits | Pair |"
                ),
                "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
            ]
        )
        for s in repo["summary"]:

            def fmt(key, stat="p50", factor=1, row=s):
                return f"{row[key][stat] / factor:.1f}" if key in row else "—"

            lines.append(
                f"| {s['case']} | {s['mode']} | {s['n']} / {s['failed']} | "
                f"{fmt('wall_ms')} / {fmt('wall_ms', 'p95')} | {fmt('non_link_ms')} | "
                f"{fmt('link_sum_ms')} / {fmt('link_critical_path_ms')} | "
                f"{fmt('discovery_ms')} | {fmt('test_execution_ms')} | "
                f"{fmt('peak_rss_mib', 'max')} / {fmt('peak_pss_mib', 'max')} | "
                f"{fmt('disk_delta_bytes', factor=MIB)} | {s['lock_waits']} | "
                f"{fmt('parallel_pair_ms')} |"
            )
        lines.append("")
        for sample in repo["samples"]:
            if sample["status"] != "ok":
                err = sample.get("first_error_ms")
                when = "" if err is None else f" (first error {err:.1f} ms)"
                lines.extend(
                    [
                        f"**{sample['case']} / {sample['mode']}: {sample['status']}**{when}",
                        "",
                        "~~~",
                        sample.get("error", "")[-500:],
                        "~~~",
                        "",
                    ]
                )
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repos", nargs="+", type=Path, required=True, help="trusted workspace roots, processed sequentially"
    )
    parser.add_argument(
        "--work-dir", type=Path, default=ROOT / "exp-a", help="sandbox parent (default: %(default)s)"
    )
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "bin", help="prepend to PATH")
    parser.add_argument("--output-json", type=Path, help="default: WORK_DIR/exp-a.json")
    parser.add_argument("--output-md", type=Path, help="default: WORK_DIR/exp-a.md")
    parser.add_argument(
        "--quick",
        action="store_true",
        help="reuse lanes, skip generic/lock edits, L3 leaf only, one warm repeat",
    )
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    parser.add_argument("--repeats", "--repeat", type=int, help="warm samples per case (default 3)")
    parser.add_argument(
        "--cold-repeats", type=int, default=1, help="independent cold passes through each matrix (default 1)"
    )
    parser.add_argument("--timeout", type=int, default=1800, help="seconds per measured command")
    args = parser.parse_args()
    if args.repeats is None:
        args.repeats = 1 if args.quick else 3
    if min(args.jobs, args.repeats, args.cold_repeats, args.timeout) < 1:
        parser.error("jobs, repeats, cold-repeats and timeout must be positive")
    if not os.access(WRAPPER, os.X_OK):
        parser.error(f"not executable: {WRAPPER}")
    args.bin_dir = args.bin_dir.expanduser().resolve()
    work = args.work_dir.expanduser().resolve()
    output = (args.output_json or work / "exp-a.json").expanduser().resolve()
    md = (args.output_md or work / "exp-a.md").expanduser().resolve()
    sources = [p.expanduser().resolve() for p in args.repos]
    for dest in (work, output, md):
        if dest.is_relative_to("/tmp") or any(dest.is_relative_to(s) for s in sources):
            parser.error(f"work and reports must be outside /tmp and source trees: {dest}")
    if output == md:
        parser.error("JSON and Markdown need different paths")
    for directory in (work, output.parent, md.parent):
        directory.mkdir(parents=True, exist_ok=True)
    data = {
        "date": datetime.now(timezone.utc).isoformat(),
        "jobs": args.jobs,
        "repeats": args.repeats,
        "cold_repeats": args.cold_repeats,
        "quick": args.quick,
        "method": [
            "Times in ms, median of successful runs; p95 nearest rank. Failures kept separately.",
            "Cold = empty target/build dirs, not cold package or OS cache. No --timings. "
            "Warm increments change a single seeded probe. L3 scope: "
            + ("leaf." if args.quick else "workspace."),
            "Default = native rustc linker selection via cc; bfd adds -Clink-arg=-fuse-ld=bfd.",
            (
                "Link Σ = summed monotonic cc intervals. ∪ = union (critical-path proxy, not "
                "the dependency DAG). Non-link = build wall outside ∪, including Cargo overhead. "
                "Concurrent compilation may overlap links."
            ),
            (
                "Cargo discovery = separate --list after build-finished; execution includes "
                "libtest's implicit enumeration. Nextest phases use Finished/Starting/Summary."
            ),
            (
                "Peak process-tree RSS/PSS sampled on Linux every ~100 ms. Δ = allocated lane "
                "file bytes, counting hardlinks once. Waits = runs reporting a Cargo lock wait."
            ),
            (
                "Switch = check → clippy → check; separate splits both dirs, shared_build "
                "splits targets only. Pair = concurrent check + clippy wall, half jobs each."
            ),
        ],
        "repos": [],
    }
    failed = False
    for source in sources:
        print(f"Experiment A: {source}", file=sys.stderr)
        report = {"source": str(source), "samples": []}
        data["repos"].append(report)
        try:
            with tempfile.TemporaryDirectory(dir=work, prefix="cargo-") as root:
                Experiment(args, source, Path(root), report).execute()
        except (OSError, ValueError, RuntimeError) as exc:
            report["error"] = str(exc)
            print(exc, file=sys.stderr)
            failed = True
        report["summary"] = list(summarize(report["samples"]))
        failed |= any(r["status"] != "ok" for r in report["samples"])
        output.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        md.write_text(markdown(data), encoding="utf-8")
    print(f"JSON: {output}\nMarkdown: {md}")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
