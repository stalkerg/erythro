#!/usr/bin/env python3
"""Experiment B: wall-clock cost of a separate, synchronous LLVM coverage lane.

Run only on trusted Cargo workspaces. This copies sources, not an OS sandbox.
The baseline runs libtest suites directly (no doctests); only the collector
spawns one process per test. --max-tests bounds both sides of the comparison.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import resource
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from collections import defaultdict
from contextlib import closing
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path
from time import perf_counter


def child_cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def run(cmd, cwd, env, *, check=True):
    cpu, start = child_cpu(), perf_counter()
    result = subprocess.run(
        cmd, cwd=cwd, env=env, capture_output=True, text=True, errors="replace", check=False
    )
    wall_s, cpu_s = perf_counter() - start, child_cpu() - cpu
    if check and result.returncode:
        raise RuntimeError(f"{cmd[0]} exited {result.returncode}: {tail(result)}")
    return result, wall_s, cpu_s


def tail(result):
    return (result.stdout[-1500:] + "\n" + result.stderr[-1500:]).strip()


def toolchain(root, env):
    def output(*cmd):
        return run(cmd, root, env)[0].stdout.strip()

    rustc = output("rustc", "-vV")
    versions = dict(line.split(": ", 1) for line in rustc.splitlines() if ": " in line)
    sysroot = Path(output("rustc", "--print", "sysroot"))
    host_dir = sysroot / "lib" / "rustlib" / versions["host"]
    lib_dirs = [str(p) for p in (sysroot / "lib", host_dir / "lib") if p.is_dir()]
    info = {
        "rustc": rustc,
        "cargo": output("cargo", "-V"),
        "llvm": versions["LLVM version"],
        "lib_dirs": lib_dirs,
    }
    for name in ("llvm-profdata", "llvm-cov"):
        path = shutil.which(name, path=str(host_dir / "bin")) or shutil.which(name, path=env["PATH"])
        if not path:
            raise RuntimeError(f"Missing {name}; install llvm-tools for {rustc.splitlines()[0]}")
        match = re.search(r"LLVM version (\S+)", output(path, "--version"))
        if not match or match[1].split(".")[0] != info["llvm"].split(".")[0]:
            raise RuntimeError(f"{path} does not match rustc LLVM {info['llvm']}")
        info[name] = {"path": path, "version": match[1]}
    return info


def disk_bytes(path):
    """Apparent bytes, counting Cargo's hardlinked outputs just once."""
    total, seen = 0, set()
    for directory, _, files in os.walk(path):
        for name in files:
            stat = (Path(directory) / name).lstat()
            key = stat.st_dev, stat.st_ino
            if key not in seen:
                seen.add(key)
                total += stat.st_size
    return total


def lane_env(env, target, flags=""):
    return dict(env, CARGO_TARGET_DIR=str(target), CARGO_BUILD_BUILD_DIR=str(target), RUSTFLAGS=flags)


@dataclass
class Binary:
    exe: Path
    cwd: Path
    kind: str

    def runtime_env(self, env):
        # Running a libtest binary directly bypasses Cargo's runtime environment.
        paths = [str(self.exe.parent), str(Path(env["CARGO_TARGET_DIR"]) / "debug/deps")]
        if env.get("LD_LIBRARY_PATH"):
            paths.append(env["LD_LIBRARY_PATH"])
        return dict(env, CARGO_MANIFEST_DIR=str(self.cwd), LD_LIBRARY_PATH=os.pathsep.join(paths))


@dataclass
class Suite:
    binaries: dict[str, Binary]
    children: list[Path]
    tests: list[tuple[str, str]]
    env: dict[str, str]


def build(root, env):
    cmd = ["cargo", "test", "--workspace", "--no-run", "--message-format=json"]
    if (root / "Cargo.lock").exists():
        cmd.append("--locked")
    proc, elapsed, _ = run(cmd, root, env)
    binaries, children = {}, []
    for message in map(json.loads, proc.stdout.splitlines()):
        if message["reason"] != "compiler-artifact" or not message["executable"]:
            continue
        target, exe = message["target"], Path(message["executable"])
        if not message["profile"]["test"]:
            if "bin" in target["kind"]:
                children.append(exe)
            continue
        cwd = Path(message["manifest_path"]).parent
        kind = target["kind"][0]
        # Paths/hashes of test *executables* differ between lanes and rebuilds.
        binary_id = f"{cwd.relative_to(root)}:{kind}:{target['name']}"
        if binary_id in binaries:
            raise RuntimeError(f"Ambiguous Cargo test target: {binary_id}")
        binaries[binary_id] = Binary(exe, cwd, kind)
    if not binaries:
        raise RuntimeError("cargo test --no-run produced no test binaries")
    return Suite(binaries, children, [], env), elapsed


def nextest_listing(root, suite):
    cmd = ["cargo", "nextest", "list", "--workspace", "--locked", "--message-format=json"]
    doc = json.loads(run(cmd, root, suite.env)[0].stdout)
    by_path = {Path(row["binary-path"]): row for row in doc["rust-suites"].values()}
    listing = {}
    for key, binary in suite.binaries.items():
        row = by_path[binary.exe]
        if row.get("status", "listed") != "listed":
            raise ValueError(f"nextest did not list {key}")
        listing[key] = {
            name: case["ignored"]
            for name, case in row["testcases"].items()
            if case.get("kind", "test") == "test"
        }
    return listing


def libtest_listing(suite):
    def names(binary, *args):
        cmd = [binary.exe, "--list", "--format", "terse", *args]
        proc, _, _ = run(cmd, binary.cwd, binary.runtime_env(suite.env))
        return {s.removesuffix(": test") for s in proc.stdout.splitlines() if s.endswith(": test")}

    listing = {}
    for key, binary in suite.binaries.items():
        tests = names(binary)
        ignored = names(binary, "--ignored") if tests else set()
        listing[key] = {name: name in ignored for name in tests}
    return listing


def discover(root, suite):
    start = perf_counter()
    info = {"method": "libtest", "binaries": len(suite.binaries)}
    listing = None
    if suite.env["RUSTFLAGS"] and shutil.which("cargo-nextest", path=suite.env["PATH"]):
        try:
            listing = nextest_listing(root, suite)
            info["method"] = "cargo nextest list"
        except (RuntimeError, ValueError, KeyError) as exc:
            info["fallback_reason"] = str(exc)
    if listing is None:
        listing = libtest_listing(suite)
    suite.tests = sorted(
        (key, name) for key, cases in listing.items() for name, ignored in cases.items() if not ignored
    )
    if not suite.tests:
        raise RuntimeError("No runnable libtest tests discovered")
    info["ignored"] = sum(map(len, listing.values())) - len(suite.tests)
    info["tests"] = len(suite.tests)
    info["wall_s"] = perf_counter() - start
    return info


def prepare(root, env):
    _, cold_s = build(root, env)
    suite, warm_s = build(root, env)
    size = disk_bytes(env["CARGO_TARGET_DIR"])
    discovery = discover(root, suite)
    return suite, {
        "cold_build_s": cold_s,
        "warm_build_s": warm_s,
        "discovery": discovery,
        "artifact_bytes": size,
    }


def passed(proc, expected):
    return proc.returncode == 0 and f"test result: ok. {expected} passed; 0 failed;" in proc.stdout


def execute(suite, tests):
    """Time libtest, not a second Cargo invocation, in both full and selected runs."""
    groups = defaultdict(list)
    for key, name in tests:
        groups[key].append(name)
    full = tests == suite.tests
    wall_s = unit_s = 0.0
    failures = []
    for key, names in groups.items():
        binary = suite.binaries[key]
        # No O(n^2) exact-name filtering on a normal, uncapped full run.
        batch = len(names) if full else 256
        for i in range(0, len(names), batch):
            chunk = names[i : i + batch]
            cmd = [binary.exe, "--test", "--format", "terse"]
            if not full:
                cmd.extend(["--exact", *chunk])
            proc, elapsed, _ = run(cmd, binary.cwd, binary.runtime_env(suite.env), check=False)
            wall_s += elapsed
            if binary.kind != "test":
                unit_s += elapsed
            if not passed(proc, len(chunk)):
                failures.append({"binary_id": key, "exit": proc.returncode, "tail": tail(proc)})
    return {
        "wall_s": wall_s,
        "unit_s": unit_s,
        "tests": len(tests),
        "binaries": len(groups),
        "failures": failures,
    }


def l3(build_s, discovery, execution):
    fixed = build_s + discovery["wall_s"]
    total = fixed + execution["wall_s"]
    return {
        "build_discovery_s": fixed,
        "total_s": total,
        "execution_pct": 100 * execution["wall_s"] / total,
        "unit_upper_bound_pct": 100 * execution["unit_s"] / total,
    }


SCHEMA = """
BEGIN;
CREATE TABLE tests (
    id INTEGER PRIMARY KEY, binary_id TEXT, test_name TEXT, status TEXT, revision INTEGER,
    UNIQUE(binary_id, test_name)
);
CREATE TABLE functions (
    id INTEGER PRIMARY KEY, file TEXT, line INTEGER, col INTEGER, function TEXT,
    UNIQUE(file, line, col)
);
CREATE INDEX by_function ON functions(function);
CREATE TABLE hits (
    function_id INTEGER, test_id INTEGER, PRIMARY KEY(function_id, test_id)
) WITHOUT ROWID;
CREATE INDEX by_test ON hits(test_id);
CREATE VIEW coverage AS
    SELECT file, function, line, col, binary_id, test_name
    FROM hits JOIN functions f ON f.id=function_id JOIN tests t ON t.id=test_id;
"""


@lru_cache(maxsize=256)
def source_lines(path):
    return path.read_bytes().splitlines(keepends=True)


def location(root, file, line, col):
    # LLVM uses 1-based byte columns. Prefer a source name over a mangled symbol.
    lines = source_lines(root / file)
    return b"".join(lines[line - 1 : line + 15])[col - 1 :]


FN = re.compile(rb"^[^{};]*?\bfn\s+((?:r#)?\w+)\b")


def covered_functions(doc, root):
    hits = {}
    for entry in doc["data"]:
        for fn in entry["functions"]:
            if not fn["count"]:
                continue
            for line, col, _, _, count, file_id, *_ in fn["regions"]:
                if not count:
                    continue
                path = root / fn["filenames"][file_id]
                if not path.is_relative_to(root) or path.suffix != ".rs":
                    continue
                file = str(path.relative_to(root))
                if ".." in path.parts or not path.is_file():
                    continue
                match = FN.match(location(root, file, line, col))
                hits[file, line, col] = match[1].decode() if match else fn["name"]
                break  # One source anchor per covered function, not one per region.
    return hits


def store_test(db, key, name, revision, status, hits):
    values = key, name
    db.execute("INSERT OR IGNORE INTO tests(binary_id,test_name) VALUES (?,?)", values)
    test_id = db.execute("SELECT id FROM tests WHERE binary_id=? AND test_name=?", values).fetchone()[0]
    db.execute("UPDATE tests SET status=?, revision=? WHERE id=?", (status, revision, test_id))
    db.execute("DELETE FROM hits WHERE test_id=?", (test_id,))
    db.executemany(
        "INSERT OR IGNORE INTO functions(file,line,col,function) VALUES (?,?,?,?)",
        ((*loc, fn) for loc, fn in hits.items()),
    )
    db.executemany(
        "INSERT INTO hits SELECT id, ? FROM functions WHERE file=? AND line=? AND col=?",
        ((test_id, *loc) for loc in hits),
    )


def attempt(root, suite, key, name, tools, folder):
    binary = suite.binaries[key]
    env = dict(suite.env, LLVM_PROFILE_FILE=str(folder / "%m-%p.profraw"))
    proc, elapsed, _ = run([binary.exe, "--exact", name], binary.cwd, binary.runtime_env(env), check=False)
    raw = list(folder.glob("*.profraw"))
    merged = folder / "merged.profdata"
    info = {
        "binary_id": key,
        "test_name": name,
        "test_s": elapsed,
        "exit": proc.returncode,
        "profraw_files": len(raw),
        "profraw_bytes": sum(p.stat().st_size for p in raw),
        "status": "coverage_unknown",
    }
    hits = {}
    try:
        if proc.returncode:
            raise ValueError(f"test exit {proc.returncode}: {tail(proc)}")
        if not raw:
            raise ValueError("missing profraw")
        if not passed(proc, 1):
            raise ValueError(f"expected one passing test: {tail(proc)}")
        merge = [tools["llvm-profdata"]["path"], "merge", "-sparse", *raw, "-o", merged]
        # --summary-only omits functions. One full export includes both summaries
        # and function regions, so don't pay for a second pass through the binary.
        export = [
            tools["llvm-cov"]["path"],
            "export",
            binary.exe,
            f"--instr-profile={merged}",
            "--skip-expansions",
        ]
        if len(raw) > 1:
            for child in suite.children:
                export.extend(["-object", child])
        for step, cmd in (("profdata", merge), ("cov", export)):
            proc, wall_s, cpu_s = run(cmd, root, env, check=False)
            info[step + "_wall_s"] = wall_s
            info[step + "_cpu_s"] = cpu_s
            if proc.returncode:
                raise ValueError(f"{step}: {tail(proc)}")
        hits = covered_functions(json.loads(proc.stdout), root)
        if not hits:
            raise ValueError("no covered workspace functions in export")
        info["status"] = "ok"
    except (ValueError, KeyError, IndexError) as exc:
        info["error"] = str(exc)
    info["profdata_bytes"] = merged.stat().st_size if merged.exists() else 0
    info["functions"] = len(hits)
    return info, hits


def collect(root, suite, tests, db, index, tools, revision):
    start = perf_counter()
    available = set(suite.tests)
    if not revision:
        db.executescript(SCHEMA)
    rows = []
    peak = peak_profiles = 0
    with db:
        for key, name in tests:
            # Even failed attempts are isolated; no raw profile survives this loop body.
            with tempfile.TemporaryDirectory(dir=suite.env["TMPDIR"]) as folder:
                if (key, name) in available:
                    row, hits = attempt(root, suite, key, name, tools, Path(folder))
                else:
                    row, hits = (
                        {
                            "binary_id": key,
                            "test_name": name,
                            "status": "coverage_unknown",
                            "error": "test missing in LLVM lane",
                        },
                        {},
                    )
                store_test(db, key, name, revision, row["status"], hits)
                rows.append(row)
                transient = row.get("profraw_bytes", 0) + row.get("profdata_bytes", 0)
                peak_profiles = max(peak_profiles, transient)
                peak = max(peak, transient + disk_bytes(index.parent))
    wall = perf_counter() - start
    size = index.stat().st_size
    metrics = (
        "test_s",
        "profraw_files",
        "profraw_bytes",
        "profdata_wall_s",
        "profdata_cpu_s",
        "cov_wall_s",
        "cov_cpu_s",
    )
    totals = {k: sum(row.get(k, 0) for row in rows) for k in metrics}
    return {
        **totals,
        "wall_s": wall,
        "attempts": rows,
        "postprocess_wall_s": totals["profdata_wall_s"] + totals["cov_wall_s"],
        "postprocess_cpu_s": totals["profdata_cpu_s"] + totals["cov_cpu_s"],
        "coverage_unknown": sum(r["status"] != "ok" for r in rows),
        "index_bytes": size,
        "peak_profile_bytes": peak_profiles,
        "peak_profiles_and_index_bytes": max(peak, size),
    }


# Insert a statement, not a comment. Keep line numbers stable for unrefreshed rows.
INSERT = b" let _ = 0_u8;"


def choose_edit(root, db):
    """Find a simple covered declaration. Never edit an arbitrary fn-like string."""
    names = {row[0].split("::")[-1] for row in db.execute("SELECT test_name FROM tests")}
    fallback = None
    for file, line, col, function in db.execute(
        "SELECT file,line,col,function FROM functions ORDER BY file,line,col"
    ):
        text = location(root, file, line, col)
        header = FN.match(text)
        if not header:
            continue
        brace = text.find(b"{", header.end())
        signature = text[:brace]
        if brace < 0 or re.search(rb";|//|/\*|[\"#]", signature):
            continue
        if signature.count(b"(") != signature.count(b")") or signature.rstrip().endswith((b"<", b",")):
            continue
        body = text[brace + 1 :].split(b"}", 1)[0]
        if body.lstrip().startswith(b"#!"):
            continue
        is_test = function in names or "tests" in Path(file).parts
        has_call = bool(re.search(rb"\w\s*(?:::<[^>]+>)?!?\s*\(", body))
        kind = "test" if is_test else "has_calls" if has_call else "leaf"
        offset = sum(map(len, source_lines(root / file)[: line - 1])) + col - 1 + brace + 1
        edit = {
            "file": file,
            "function": function,
            "line": line,
            "col": col,
            "kind": kind,
            "offset": offset,
            "insert": INSERT.decode(),
        }
        if kind == "leaf":
            return edit
        if not fallback or (fallback["kind"] == "test" and not is_test):
            fallback = edit
    return fallback


def apply_edit(root, edit):
    path, pos = root / edit["file"], edit["offset"]
    if not path.resolve().is_relative_to(root):
        raise RuntimeError("Edit outside sandbox")
    data = path.read_bytes()
    if data[pos - 1 : pos] != b"{":
        raise RuntimeError("Source changed since coverage collection")
    path.write_bytes(data[:pos] + INSERT + data[pos:])
    source_lines.cache_clear()


def incremental(root, baseline, llvm, limit, db, index, tools, edit):
    apply_edit(root, edit)
    plain, rebuild_s = build(root, baseline.env)
    discovery = discover(root, plain)
    tests = plain.tests[:limit]
    start = perf_counter()
    known = set(
        db.execute(
            "SELECT binary_id,test_name FROM coverage WHERE file=? AND line=? AND col=?",
            (edit["file"], edit["line"], edit["col"]),
        )
    )
    unknown = set(db.execute("SELECT binary_id,test_name FROM tests WHERE status='coverage_unknown'"))
    fallback = plain.tests != baseline.tests or baseline.tests != llvm.tests
    selected = tests if fallback else [test for test in tests if test in known or test in unknown]
    selection_s = perf_counter() - start
    full = execute(plain, tests)
    fast = execute(plain, selected)
    instrumented, llvm_rebuild = build(root, llvm.env)
    llvm_discovery = discover(root, instrumented)
    drift = fallback or instrumented.tests != plain.tests
    if drift:
        # A changed test universe invalidates old pairs. Don't retain stale links.
        db.execute("DELETE FROM hits")
        db.execute("DELETE FROM tests")
    refresh = tests if drift else selected
    update = collect(root, instrumented, refresh, db, index, tools, revision=1)
    update_s = llvm_rebuild + llvm_discovery["wall_s"] + update["wall_s"]
    metrics = l3(rebuild_s, discovery, full)
    fast_total = metrics["build_discovery_s"] + selection_s + fast["wall_s"] + update_s
    return {
        "baseline_rebuild_s": rebuild_s,
        "baseline_discovery": discovery,
        "full_execution": full,
        "full_l3": metrics,
        "selection_s": selection_s,
        "selected_execution": fast,
        "selection_reason": "suite_changed" if fallback else "function_union_coverage_unknown",
        "known_hits": len(known),
        "unknown_fallbacks": len(unknown),
        "suite_changed": drift,
        "stale_fraction": len(refresh) / len(tests),
        "llvm_rebuild_s": llvm_rebuild,
        "llvm_discovery": llvm_discovery,
        "update": update,
        "update_s": update_s,
        "fast_with_update_s": fast_total,
        "net_savings_s": metrics["total_s"] - fast_total,
    }


def economics(report, horizon):
    base, llvm, initial = report["baseline"], report["instrumented"], report["initial_map"]
    cost = llvm["cold_build_s"] + llvm["discovery"]["wall_s"] + initial["wall_s"]
    edit, iteration = report["edit"], report["incremental"]
    result = {
        "map_build_cost_s": cost,
        "typical_iterations": horizon,
        "iterations_measured": 0,
        "avg_net_iteration_savings_s": None,
        "N_break_even": None,
        "status": "unavailable",
        "coverage": "INCONCLUSIVE",
        "reasons": [],
    }
    if not iteration:
        result["reasons"].append("no editable covered function")
        return result
    saving = iteration["net_savings_s"]
    result["iterations_measured"] = 1
    result["avg_net_iteration_savings_s"] = saving
    result["N_break_even"] = cost / saving if saving > 0 else "inf"
    result["status"] = "finite" if saving > 0 else "does_not_break_even"
    checks = [
        (report["sampled"], "partial suite (--max-tests)"),
        (edit["kind"] != "leaf", "no simple non-test leaf found"),
        (iteration["suite_changed"], "test inventories differ"),
        (initial["coverage_unknown"] or iteration["update"]["coverage_unknown"], "coverage_unknown"),
        (
            base["execution"]["failures"]
            or iteration["full_execution"]["failures"]
            or iteration["selected_execution"]["failures"],
            "test failure or count mismatch",
        ),
    ]
    result["reasons"] = [reason for failed, reason in checks if failed]
    if not result["reasons"]:
        result["coverage"] = "GO" if saving > 0 and cost / saving <= horizon else "NO-GO"
        if result["coverage"] == "NO-GO":
            result["reasons"].append("non-positive savings" if saving <= 0 else "beyond horizon")
    warm = iteration["full_l3"]
    result["l3_5s"] = "NO-GO: prune Cargo targets first" if warm["build_discovery_s"] > 5 else "within budget"
    share = warm["unit_upper_bound_pct"]
    result["test_cache"] = (
        "NO-GO (<5%)"
        if share < 5
        else "borderline (5–10%)"
        if share < 10
        else "candidate only (>=10%, purity unverified)"
    )
    return result


def copy_sources(repo, dest):
    shutil.copytree(
        repo, dest, symlinks=True, dirs_exist_ok=True, ignore=shutil.ignore_patterns(".git", "target")
    )
    for path in dest.rglob("*"):
        if path.is_symlink() and not path.resolve().is_relative_to(dest):
            raise RuntimeError(f"External symlink in source copy: {path.relative_to(dest)}")


def reference(repo, sandbox, env, edit, sampled):
    if not shutil.which("cargo-affected", path=env["PATH"]):
        return "not_installed"
    root = sandbox / "reference"
    env = lane_env(env, sandbox / "reference-target")
    info = {}
    # cargo-affected needs an actual HEAD. Fetch just that revision into an
    # independent, disposable repo, never checkout or commit in the source.
    if (repo / ".git").exists() and shutil.which("git", path=env["PATH"]):
        clone = ["git", "clone", "--quiet", "--no-local", "--no-checkout", "--depth=1", repo, root]
        try:
            run(clone, sandbox, env)
            run(["git", "read-tree", "HEAD"], root, env)
        except RuntimeError as exc:
            return {"setup_error": str(exc)}
    copy_sources(repo, root)
    if (root / ".git").exists():
        info["dirty_before_edit"] = (
            run(["git", "diff", "--quiet", "HEAD"], root, env, check=False)[0].returncode != 0
        )
    for action in ["status"] if sampled else ["collect", "run"]:
        if action != "collect" and edit:
            apply_edit(root, edit)
        proc, wall, cpu = run(["cargo", "affected", action], root, env, check=False)
        info[action] = {"exit": proc.returncode, "wall_s": wall, "cpu_s": cpu, "tail": tail(proc)}
        if proc.returncode:
            break
    if sampled:
        info["collect"] = "skipped: --max-tests limits the run"
    return info


def experiment(args, sandbox):
    root, tmp = sandbox / "repo", sandbox / "tmp"
    tmp.mkdir()
    copy_sources(args.repo, root)
    env = dict(
        os.environ,
        TMPDIR=str(tmp),
        TMP=str(tmp),
        TEMP=str(tmp),
        LLVM_PROFILE_FILE=os.devnull,
        GIT_CEILING_DIRECTORIES=str(sandbox),
    )
    for name in ("CARGO_ENCODED_RUSTFLAGS", "GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"):
        env.pop(name, None)
    if args.bin_dir:
        env["PATH"] = str(args.bin_dir.resolve()) + os.pathsep + env["PATH"]
    tools = toolchain(root, env)
    if tools.get("lib_dirs"):
        extra = list(tools["lib_dirs"])
        if env.get("LD_LIBRARY_PATH"):
            extra.append(env["LD_LIBRARY_PATH"])
        env["LD_LIBRARY_PATH"] = os.pathsep.join(extra)
    plain, base = prepare(root, lane_env(env, sandbox / "plain"))
    tests = plain.tests[: args.max_tests]
    base["execution"] = execute(plain, tests)
    for mode in ("cold", "warm"):
        base[mode + "_l3"] = l3(base[mode + "_build_s"], base["discovery"], base["execution"])
    llvm, inst = prepare(root, lane_env(env, sandbox / "llvm", "-C instrument-coverage"))
    inst["ratios_vs_baseline"] = {
        k: inst[k] / base[k] for k in ("cold_build_s", "warm_build_s", "artifact_bytes")
    }
    index = sandbox / "index" / "coverage.sqlite3"
    index.parent.mkdir()
    with closing(sqlite3.connect(index)) as db:
        initial = collect(root, llvm, tests, db, index, tools, revision=0)
        edit = choose_edit(root, db)
        step = incremental(root, plain, llvm, args.max_tests, db, index, tools, edit) if edit else None
        unknown = db.execute("SELECT COUNT(*) FROM tests WHERE status='coverage_unknown'").fetchone()[0]
    peaks = [initial["peak_profiles_and_index_bytes"]]
    artifacts = base["artifact_bytes"] + inst["artifact_bytes"]
    if step:
        peaks.append(step["update"]["peak_profiles_and_index_bytes"])
        artifacts = max(artifacts, disk_bytes(sandbox / "plain") + disk_bytes(sandbox / "llvm"))
    kept = None
    size = index.stat().st_size
    if args.keep_index:
        kept = str(index.rename(args.work_dir / f"{sandbox.name}.sqlite3"))
    report = {
        "repo": str(args.repo),
        "toolchain": tools,
        "tests": len(tests),
        "sampled": len(tests) < len(plain.tests),
        "baseline": base,
        "instrumented": inst,
        "initial_map": initial,
        "edit": edit,
        "incremental": step,
        "coverage_unknown": unknown,
        "disk": {
            "index_path": kept,
            "final_index_bytes": size,
            "peak_profiles_and_index_bytes": max(peaks),
            "peak_including_artifacts_bytes": artifacts + max(peaks),
        },
    }
    report["economics"] = economics(report, args.typical_iterations)
    # Release the two Cargo lanes before starting a third, optional collector.
    for lane in ("plain", "llvm"):
        shutil.rmtree(sandbox / lane)
    report["cargo_affected"] = reference(args.repo, sandbox, env, edit, report["sampled"])
    return report


def markdown(report):
    base, llvm = report["baseline"], report["instrumented"]
    ratios, disk, econ = llvm["ratios_vs_baseline"], report["disk"], report["economics"]
    edit, step = report["edit"], report["incremental"]
    lines = [
        "# Experiment B — Per-Test LLVM Coverage Break-Even",
        "",
        f"**Coverage: {econ['coverage']}**. " + "; ".join(econ["reasons"]),
        "",
        (
            f"- Project: `{report['repo']}`; `{report['toolchain']['rustc'].splitlines()[0]}`, "
            f"LLVM {report['toolchain']['llvm']}."
        ),
        (
            f"- Tests: {report['tests']} of {base['discovery']['tests']} "
            f"(excluding ignored and doctests). LLVM discovery: {llvm['discovery']['method']}."
        ),
        "",
        "## Build and Execution",
        "",
        "| Lane | Cold, s | Warm no-op, s | Discovery, s | Artifacts, bytes |",
        "|---|---:|---:|---:|---:|",
    ]
    for label, row in (("Baseline", base), ("LLVM coverage", llvm)):
        lines.append(
            f"| {label} | {row['cold_build_s']:.4f} | {row['warm_build_s']:.4f} | "
            f"{row['discovery']['wall_s']:.4f} | {row['artifact_bytes']} |"
        )
    lines += [
        (
            f"| LLVM / baseline | {ratios['cold_build_s']:.2f}x | {ratios['warm_build_s']:.2f}x | — | "
            f"{ratios['artifact_bytes']:.2f}x |"
        ),
        "",
        "| Baseline L3 | Build + discovery, s | Tests, s | Total, s | Tests / L3 | Unit / L3 <= |",
        "|---|---:|---:|---:|---:|---:|",
    ]
    scenarios = [("Cold", base["cold_l3"]), ("Warm no-op", base["warm_l3"])]
    if step:
        scenarios.append(("Warm edit", step["full_l3"]))
    for label, row in scenarios:
        lines.append(
            f"| {label} | {row['build_discovery_s']:.4f} | "
            f"{row['total_s'] - row['build_discovery_s']:.4f} | {row['total_s']:.4f} | "
            f"{row['execution_pct']:.2f}% | {row['unit_upper_bound_pct']:.2f}% |"
        )
    lines += [
        "",
        (
            "Cold and no-op reuse one discovery and execution measurement. Libtest time includes "
            "process startup; unit-test share is an upper bound for pure tests without hermeticity proof."
        ),
        "",
        "## Coverage Map",
        "",
        "| Phase | Tests | Unknown | Collect, s | LLVM wall / CPU, s | profraw, count / bytes | Peak profiles, bytes |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    phases = [("Initial build", report["initial_map"])]
    if step:
        phases.append(("Incremental update", step["update"]))
    for label, row in phases:
        lines.append(
            f"| {label} | {len(row['attempts'])} | {row['coverage_unknown']} | {row['wall_s']:.4f} | "
            f"{row['postprocess_wall_s']:.4f} / {row['postprocess_cpu_s']:.4f} | "
            f"{row['profraw_files']} / {row['profraw_bytes']} | {row['peak_profile_bytes']} |"
        )
    lines += [
        "",
        (
            f"- Peak profiles + SQLite: {disk['peak_profiles_and_index_bytes']} bytes. "
            f"Final index: {disk['final_index_bytes']} bytes (`{disk['index_path'] or 'removed'}`)."
        ),
        (
            f"- Estimated peak with both Cargo lanes: {disk['peak_including_artifacts_bytes']} bytes "
            "(apparent sizes at phase boundaries, excluding source copy)."
        ),
        f"- Cold map = LLVM cold + discovery + collect: **{econ['map_build_cost_s']:.4f} s**.",
    ]
    if step:
        n = econ["N_break_even"]
        n_text = f"{n:.2f}" if isinstance(n, float) else n
        lines += [
            "",
            f"## Edit `{edit['file']}:{edit['line']} {edit['function']}` ({edit['kind']})",
            "",
            (
                f"- Selected {step['selected_execution']['tests']} of {step['full_execution']['tests']}; "
                f"unknown: {step['unknown_fallbacks']}. Updated {step['stale_fraction']:.1%} of map."
            ),
            (
                f"- Full L3: {step['full_l3']['total_s']:.4f} s. Selected + update: {step['fast_with_update_s']:.4f} s "
                f"(same build & discovery + select {step['selection_s']:.6f} s + tests "
                f"{step['selected_execution']['wall_s']:.4f} s + update {step['update_s']:.4f} s, "
                f"including LLVM rebuild {step['llvm_rebuild_s']:.4f} s)."
            ),
            (
                f"- Net savings (1 edit): {step['net_savings_s']:.4f} s. "
                f"**N_break_even = {n_text}** ({econ['status']}). Horizon: {econ['typical_iterations']} "
                "iterations (run assumption, not a plan threshold)."
            ),
            f"- Warm build + discovery <= 5 s: {econ['l3_5s']}. Unit-test cache: {econ['test_cache']}.",
            "- Time verdict applies to synchronous local updates; evaluate disk budget separately.",
        ]
    ref = report["cargo_affected"]
    lines += ["", "## cargo-affected", ""]
    if isinstance(ref, str):
        lines.append(f"`{ref}`")
    else:
        for key, value in ref.items():
            if isinstance(value, dict):
                value = f"{value['wall_s']:.4f} s, exit {value['exit']}"
            lines.append(f"- {key}: {value}")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path, default=Path.home() / "tmp/erythro-step0/exp-b")
    parser.add_argument("--output-json", type=Path)
    parser.add_argument("--output-md", type=Path)
    parser.add_argument("--bin-dir", type=Path, help="Prepend this directory to PATH for Cargo plugins")
    parser.add_argument("--max-tests", type=int, help="Limit both lanes to the same first N tests")
    parser.add_argument(
        "--keep-index", action="store_true", help="Keep a unique SQLite file under --work-dir"
    )
    parser.add_argument(
        "--typical-iterations",
        type=int,
        default=10,
        help="Assumed session length for the break-even gate (default: 10)",
    )
    args = parser.parse_args()
    args.repo, args.work_dir = args.repo.resolve(), args.work_dir.resolve()
    output_json = (args.output_json or args.work_dir / "exp-b.json").resolve()
    output_md = (args.output_md or args.work_dir / "exp-b.md").resolve()
    if not (args.repo / "Cargo.toml").is_file():
        parser.error("--repo must contain Cargo.toml")
    if (args.max_tests is not None and args.max_tests < 1) or args.typical_iterations < 1:
        parser.error("test and iteration counts must be positive")
    if output_json == output_md or any(
        p.is_relative_to(args.repo) for p in (args.work_dir, output_json, output_md)
    ):
        parser.error("use distinct output files and place all work and reports outside --repo")
    args.work_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="exp-b-", dir=args.work_dir) as directory:
        report = experiment(args, Path(directory))
    for output in (output_json, output_md):
        output.parent.mkdir(parents=True, exist_ok=True)
    output_json.write_text(
        json.dumps(report, indent=2, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8"
    )
    output_md.write_text(markdown(report), encoding="utf-8")
    print(f"{report['economics']['coverage']}: {output_json}  {output_md}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, ValueError, sqlite3.Error) as error:
        sys.exit(f"Experiment B: {error}")
