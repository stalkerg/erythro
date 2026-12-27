#!/usr/bin/env python3
"""Replay MW-1..4 on a trusted medium Rust workspace (Linux, Python 3.10+).

Compare synchronous Cargo/nextest/rg against a real, isolated erythro daemon.
Builds and edits happen only in disposable copies. Run on a quiet machine.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import math
import os
import re
import shutil
import signal
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HOME = Path.home()
WORKFLOWS = ("MW-1", "MW-2", "MW-3", "MW-4")
MODES = ("baseline", "erythro")
PROBE = "erythro_replay_stale_green_probe"


def arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    parser.add_argument(
        "--repo", type=Path, default=Path("/home/stalkerg/projects/baryon"), help="trusted Cargo workspace"
    )
    parser.add_argument(
        "--erythro-bin",
        type=Path,
        default=Path(__file__).resolve().parents[2] / "target/release/erythro",
        help="compiled P1 CLI",
    )
    parser.add_argument(
        "--work-dir", type=Path, default=HOME / "tmp/erythro-p1/baryon-wf", help="disk-backed scratch root"
    )
    parser.add_argument(
        "--bin-dir", type=Path, default=HOME / "tmp/erythro-step0/bin", help="prepend to PATH for cargo-nextest"
    )
    parser.add_argument("--pauses", default="1.5,4.0", help="comma-separated LLM pauses in seconds")
    parser.add_argument("--jobs", type=int, default=12, help="jobs per Cargo command")
    parser.add_argument("--timeout", type=int, default=900, help="seconds per command")
    parser.add_argument("--output-json", type=Path, default=argparse.SUPPRESS, help="default: WORK_DIR/replay.json")
    parser.add_argument("--output-md", type=Path, default=argparse.SUPPRESS, help="default: WORK_DIR/replay.md")
    args = parser.parse_args()
    try:
        args.pauses = [float(p) for p in args.pauses.split(",")]
    except ValueError:
        parser.error("expected comma-separated numeric pauses")
    if (
        not all(math.isfinite(p) and p >= 0 for p in args.pauses)
        or len(set(args.pauses)) != len(args.pauses)
        or min(args.jobs, args.timeout) < 1
    ):
        parser.error("use distinct non-negative pauses and positive jobs and timeout")
    args.repo = args.repo.resolve()
    args.work_dir = args.work_dir.resolve()
    args.bin_dir = args.bin_dir.resolve()
    args.erythro_bin = args.erythro_bin.resolve()
    args.output_json = getattr(args, "output_json", args.work_dir / "replay.json").resolve()
    args.output_md = getattr(args, "output_md", args.work_dir / "replay.md").resolve()
    for path in (args.work_dir, args.output_json, args.output_md):
        if path.is_relative_to(args.repo) or path.is_relative_to("/tmp"):
            parser.error(f"choose a disk path outside the input workspace and /tmp: {path}")
    if args.output_json == args.output_md:
        parser.error("use different paths for JSON and Markdown")
    if not (args.repo / "Cargo.lock").is_file() or not (args.repo / "Cargo.toml").is_file():
        parser.error("expected a Cargo workspace with a committed lockfile")
    if not args.erythro_bin.is_file() or not os.access(args.erythro_bin, os.X_OK):
        parser.error("pass a compiled executable with --erythro-bin")
    return args


def copy_workspace(src, dst):
    def ignore(directory, names):
        skipped = {".git", "target"}
        for name in set(names) - skipped:
            path = Path(directory) / name
            if path.is_symlink() and (
                Path(os.readlink(path)).is_absolute() or not path.resolve().is_relative_to(src)
            ):
                raise ValueError(f"link escapes the disposable copy: {path}")
        return skipped

    shutil.copytree(src, dst, symlinks=True, ignore=ignore)


def discover(root, metadata):
    """Choose a tested leaf, an upstream library and a real trait with implementations."""
    members = {p["name"]: p for p in metadata["packages"] if p["id"] in metadata["workspace_members"]}
    consumers = {name: set() for name in members}
    sources = {}
    for name, package in members.items():
        Path(package["manifest_path"]).resolve().relative_to(root)
        for dep in package["dependencies"]:
            if dep.get("path"):
                Path(dep["path"]).resolve().relative_to(root)
                if dep["name"] in members:
                    consumers[dep["name"]].add(name)
        for target in package["targets"]:
            path = Path(target["src_path"]).resolve().relative_to(root)
            if not target.get("required-features") and set(target["kind"]) & {"bin", "lib", "rlib"}:
                sources.setdefault(name, path)

    def has_tests(name):
        if any("test" in t["kind"] for t in members[name]["targets"]):
            return True
        return any("#[test]" in f.read_text() for f in (root / sources[name]).parent.rglob("*.rs"))

    private_fn = re.compile(r"(?m)^(?:async )?fn (\w+)\([^\n{]*\)[^\n{]*\{")
    candidates = [
        n
        for n in sources
        if not consumers[n] and has_tests(n) and private_fn.search((root / sources[n]).read_text())
    ]
    if not candidates:
        raise ValueError("MW-1/3 need a leaf package with tests and a private function")
    leaf = max(candidates, key=lambda n: (sources[n] == Path("src/main.rs"), n == "authenticator-app", n))
    libraries = [n for n in sources if consumers[n] and sources[n].name == "lib.rs"]
    if not libraries:
        raise ValueError("MW-2 needs a library with workspace reverse dependencies")
    base = max(libraries, key=lambda n: (n == "proton-pass-totp", len(consumers[n]), n))

    text = (root / sources[leaf]).read_text()
    functions = list(private_fn.finditer(text))
    function = next((m for m in functions if m[1] != "main"), functions[0])

    # Prefer Baryon's cross-crate SecretStore trait; support small smoke fixtures too.
    preferred = root / "crates/authenticator-security/src/keyring_store.rs"
    files = [preferred] if preferred.exists() else sorted(root.rglob("*.rs"))
    for path in files:
        source = path.read_text()
        for match in re.finditer(r"(?m)^pub trait (\w+)", source):
            if re.search(rf"\bimpl\b[^\n]*\b{match[1]}\s+for\b", source):
                return {
                    "members": len(members),
                    "leaf": leaf,
                    "leaf_file": str(sources[leaf]),
                    "function": function[1],
                    "body_offset": function.end(),
                    "base": base,
                    "base_file": str(sources[base]),
                    "trait": match[1],
                    "trait_file": str(path.relative_to(root)),
                    "line": source.count("\n", 0, match.start(1)) + 1,
                    "col": match.start(1) - source.rfind("\n", 0, match.start(1)),
                }
    raise ValueError("MW-4 needs a public trait with an implementation")


def tree_pss():
    """Sum Linux proportional set size over descendants, including separate process groups."""
    pending, seen, kib = [os.getpid()], set(), 0
    while pending:
        pid = pending.pop()
        if pid in seen:
            continue
        seen.add(pid)
        proc = Path(f"/proc/{pid}")
        try:
            if pid != os.getpid():
                for line in (proc / "smaps_rollup").read_text().splitlines():
                    if line.startswith("Pss:"):
                        kib += int(line.split()[1])
                        break
            # A child can belong to any thread of a multithreaded daemon.
            for children in (proc / "task").glob("*/children"):
                with contextlib.suppress(FileNotFoundError, ProcessLookupError):
                    pending.extend(map(int, children.read_text().split()))
        except (FileNotFoundError, ProcessLookupError):
            continue
    return kib / 1024


@contextlib.contextmanager
def sample_pss():
    peak = [0]
    stop = threading.Event()

    def sample():
        while not stop.is_set():
            peak[0] = max(peak[0], tree_pss())
            stop.wait(0.1 if peak[0] else 0.01)

    with ThreadPoolExecutor(max_workers=1) as pool:
        task = pool.submit(sample)
        try:
            yield peak
        finally:
            stop.set()
            task.result()


def run(root, env, args, timeout, allowed=(0,)):
    with subprocess.Popen(
        args,
        cwd=root,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    ) as proc:
        try:
            out, err = proc.communicate(timeout=timeout)
        except BaseException:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            raise
    if proc.returncode not in allowed:
        raise RuntimeError(f"{args} exited {proc.returncode}: {(out + err)[-1500:]!r}")
    return subprocess.CompletedProcess(args, proc.returncode, out, err)


@contextlib.contextmanager
def daemon(args, sandbox, root, env):
    socket = sandbox / "d.sock"
    if len(os.fsencode(socket)) >= 108:
        raise ValueError("Unix socket path too long; choose a shorter --work-dir")
    cli = [str(args.erythro_bin), "--socket", str(socket), "--root", str(root), "--json"]
    # The scheduler reserves half its CPU budget for a second worktree.
    start = [
        *cli,
        "daemon",
        "start",
        "--trust-file",
        str(sandbox / "trust.json"),
        "--lanes-dir",
        str(sandbox / "lanes"),
        "--jobs",
        str(2 * args.jobs),
    ]
    with (
        (sandbox / "daemon.log").open("w+b") as log,
        subprocess.Popen(
            start, cwd=root, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True
        ) as proc,
    ):
        try:
            deadline = time.monotonic() + 10
            while not socket.is_socket():
                if proc.poll() is not None or time.monotonic() >= deadline:
                    log.seek(0)
                    raise RuntimeError(f"daemon did not start: {log.read()[-1500:]!r}")
                time.sleep(0.01)
            run(root, env, [*cli, "daemon", "status"], 5)
            trust = json.loads(run(root, env, [*cli, "trust"], 10).stdout)
            if not trust["trusted"] or Path(trust["root"]) != root:
                raise RuntimeError("daemon did not trust the isolated workspace")
            yield cli, proc
        finally:
            try:
                if proc.poll() is None and socket.is_socket():
                    run(root, env, [*cli, "daemon", "stop"], 10)
                    proc.wait(timeout=15)
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGKILL)


def navigation(sites, cli):
    path, name = sites["trait_file"], sites["trait"]
    leaf, function = sites["leaf_file"], sites["function"]
    if cli:
        pos = [path, str(sites["line"]), str(sites["col"])]
        return [
            [*cli, "context", "outline", path],
            [*cli, "context", "symbol", *pos],
            [*cli, "context", "refs", *pos],
            [*cli, "context", "impls", *pos],
            [*cli, "effects", leaf, "--symbol", function],
        ]
    return [
        ["rg", "-n", r"^\s*(pub )?(trait|struct|enum|impl|fn)\b", path],
        ["cat", path],
        ["rg", "-n", "-t", "rust", rf"\b{name}\b", "."],
        ["rg", "-n", "-t", "rust", rf"\bimpl\b.*\b{name}\s+for\b", "."],
        ["cat", leaf],
    ]


def valid_navigation(results, revision, sites):
    outline, symbol, refs, impls, effects = [json.loads(r.stdout) for r in results]
    return bool(
        all(r.returncode == 0 for r in results)
        and any(sites["trait"] in item for item in outline.get("items", []))
        and (symbol.get("sig") or symbol.get("def"))
        and refs.get("locs")
        and impls.get("locs")
        and effects.get("target") == sites["function"]
        and effects.get("flags")
        and all(r.get("rev") == revision for r in (outline, symbol, refs, impls, effects))
    )


def l2_ok(reply):
    return (
        reply.get("status") == "ok"
        and reply.get("auth") is True
        and reply.get("level") == "L2"
        and reply.get("scope") == "workspace"
        and reply.get("errors") == 0
        and "req_rev" not in reply
        and "err" not in reply
        and "comp" not in reply
    )


def affected_ok(reply, leaf):
    # A successful partial run is deliberately not a complete CLI green.
    return (
        reply.get("complete") is False
        and reply.get("ok") is False
        and reply.get("sel") == f"affected_crates:{leaf}"
        and not reply.get("fallback")
        and reply.get("passed", 0) > 0
        and reply.get("failed") == 0
        and not any(reply.get(k) for k in ("timed_out", "failures", "err", "error"))
    )


def prime_semantics(call, cli, nav, revision, sites):
    # Baryon's BuildData can exceed a single LSP request's 10 s timeout.
    start = time.monotonic()
    first = call(nav[0], (0, 1))
    if first.returncode:
        if b"timed out" not in first.stdout.lower():
            raise RuntimeError(f"semantic startup failed: {first.stdout[-1500:]!r}")
        while time.monotonic() - start < 180:
            state = json.loads(call([*cli, "overview"]).stdout)["semantic_state"]
            if state != "loading":
                break
            time.sleep(0.5)
        first = call(nav[0])
    responses = [first, *(call(cmd) for cmd in nav[1:])]
    if not valid_navigation(responses, revision, sites):
        raise RuntimeError("incomplete semantic warmup: " + str([r.stdout[-500:] for r in responses]))
    return round((time.monotonic() - start) * 1000, 3)


def replay(args, root, env, sites, cli, process):
    def call(cmd, allowed=(0,)):
        # Never let the auto-starting client replace a crashed private daemon
        # with one using the user's normal artifact and trust directories.
        if process is not None and process.poll() is not None:
            raise RuntimeError("isolated daemon exited during replay")
        return run(root, env, cmd, args.timeout, allowed)

    leaf, base = sites["leaf_file"], sites["base_file"]
    leaf_text, base_text = (root / leaf).read_text(), (root / base).read_text()
    body = sites["body_offset"]
    lock = (root / "Cargo.lock").read_bytes()
    nav = navigation(sites, cli)
    if cli:
        budget = str(args.timeout * 1000)
        check = [*cli, "check", "--wait-ms", budget]
        tests = [*cli, "test", "--mode", "affected", "--touched", leaf, "--timeout-ms", budget]
    else:
        # erythro check defaults to the entire workspace, not Cargo's default-members.
        check = ["cargo", "check", "--locked", "--workspace"]
        tests = [
            "cargo",
            "nextest",
            "run",
            "--locked",
            "--workspace",
            "--no-fail-fast",
            "--build-jobs",
            str(args.jobs),
            "--test-threads",
            str(args.jobs),
        ]

    def guard_lock():
        if (root / "Cargo.lock").read_bytes() != lock:
            raise RuntimeError("Cargo.lock changed during replay; refusing invalid comparison")

    # Prime each measured spec once, including the selected -p build (workspace
    # feature unification can make --workspace artifacts different).
    # Some repos (like baryon) have build.rs generating files inside src/ during
    # the first cold build, which legitimately triggers optimistic `superseded`.
    setup = {}
    before = time.monotonic()
    first_check = call(check, (0, 1) if cli else (0,))
    if cli and json.loads(first_check.stdout).get("status") == "superseded":
        first_check = call(check)
    elif first_check.returncode != 0:
        raise RuntimeError(f"warmup check failed: {first_check.stdout!r}")
    setup["cold_check_ms"] = round((time.monotonic() - before) * 1000, 3)
    before = time.monotonic()
    if cli:
        ws_tests = [*cli, "test", "--mode", "workspace", "--timeout-ms", budget]
        full_warm = call(ws_tests, (0, 1))
        if "superseded" in full_warm.stdout.decode("utf-8", "replace"):
            full_warm = call(ws_tests, (0, 1))
        if full_warm.returncode != 0:
            raise RuntimeError(f"warmup workspace tests failed: {full_warm.stdout!r}")
    first_tests = call(tests, (0, 1) if cli else (0,))
    if cli and "superseded" in first_tests.stdout.decode("utf-8", "replace"):
        first_tests = call(tests, (0, 1))
    setup["cold_test_ms"] = round((time.monotonic() - before) * 1000, 3)
    revision = 0
    if cli:
        if not l2_ok(json.loads(first_check.stdout)) or not affected_ok(
            json.loads(first_tests.stdout), sites["leaf"]
        ):
            raise RuntimeError(f"unexpected warmup: {first_check.stdout!r}, {first_tests.stdout!r}")
        revision = json.loads(first_tests.stdout)["rev"]
        setup["cold_navigation_ms"] = prime_semantics(call, cli, nav, revision, sites)
    else:
        for cmd in nav:
            call(cmd)
    guard_lock()

    rows = []
    # Dirty paths accumulate until a successful full test run. Execute all MW-3
    # samples before touching the base crate so MW-3 measures only leaf edits.
    for workflow in ("MW-3", "MW-1", "MW-2", "MW-4"):
        for pause in args.pauses:
            variant = len(rows) + 1
            changed = base if workflow == "MW-2" else leaf
            if workflow == "MW-3":
                commands = [tests]
            elif workflow == "MW-4":
                commands = nav
            elif cli:
                commands = [[*check, *(["--workspace"] if workflow == "MW-2" else []), "--touched", changed]]
            else:
                commands = [check]

            with sample_pss() as peak:
                start = time.monotonic()
                if workflow != "MW-4":
                    if workflow == "MW-2":
                        text = (
                            base_text
                            + f"\n#[doc(hidden)]\npub fn __erythro_api(x: [u8; {variant}]) -> [u8; {variant}] {{ x }}\n"
                        )
                    else:
                        text = leaf_text[:body] + f"\n    let _ = {variant}_u32;" + leaf_text[body:]
                    (root / changed).write_text(text)
                edit_end = time.monotonic()
                if workflow in ("MW-1", "MW-2"):
                    time.sleep(pause)
                pull = time.monotonic()
                results = [call(cmd, (0, 1) if cli else (0,)) for cmd in commands]
                end = time.monotonic()

            guard_lock()
            payload = sum(len(r.stdout) + len(r.stderr) for r in results)
            row = {
                "workflow": workflow,
                "pause_s": pause,
                "mode": "erythro" if cli else "baseline",
                "agent_wait_ms": round((edit_end - start + end - pull) * 1000, 3),
                "total_wall_ms": round((end - start) * 1000, 3),
                "payload_bytes": payload,
                "estimated_tokens": math.ceil(payload / 4),
                "peak_pss_mb": round(peak[0], 2) or None,
                "exit_codes": [r.returncode for r in results],
                "false_green_count": 0,
                "valid": True,
            }
            if cli and workflow == "MW-4":
                row["valid"] = valid_navigation(results, revision, sites)
                if not row["valid"]:
                    row["unexpected_response"] = [r.stdout.decode(errors="replace")[-500:] for r in results]
            elif cli:
                result = results[0]
                data = json.loads(result.stdout)
                current = data.get("rev", 0)
                if workflow == "MW-3":
                    valid = affected_ok(data, sites["leaf"])
                    row.update(
                        selection_reason=data.get("sel"), complete=data.get("complete"), passed=data.get("passed")
                    )
                    claims_green = result.returncode == 0 or data.get("ok") is True
                else:
                    valid = result.returncode == 0 and l2_ok(data)
                    row["speculative_hit"] = data.get("cached", False)
                    claims_green = result.returncode == 0 or data.get("status") == "ok"
                valid = valid and current > revision
                row["false_green_count"] = int(claims_green and (not valid or workflow == "MW-3"))
                row["valid"] = valid and not row["false_green_count"]
                row["revision"] = current
                if not row["valid"]:
                    row["unexpected_response"] = result.stdout.decode(errors="replace")[-1000:]
                revision = current
            rows.append(row)

    # A negative control makes the false-green gate meaningful even on an
    # otherwise green trace. Pull immediately after the edit, outside timing.
    (root / leaf).write_text(f'{leaf_text}\ncompile_error!("{PROBE}");\n')
    failed = call([*check, "--touched", leaf] if cli else check, (0, 1, 101))
    marker = PROBE.encode() in failed.stdout + failed.stderr
    if cli:
        data = json.loads(failed.stdout)
        green = failed.returncode == 0 or data.get("status") == "ok"
        detected = (
            not green
            and marker
            and data.get("status") == "failed"
            and data.get("auth") is True
            and data.get("level") == "L2"
            and data.get("rev", 0) > revision
        )
    else:
        green = failed.returncode == 0
        detected = not green and marker
    setup["negative_control"] = {"detected": detected, "false_green_count": int(green)}
    guard_lock()
    return setup, rows


def evaluate(rows, setup):
    def total(mode, field, workflows):
        return sum(r[field] for r in rows if r["mode"] == mode and r["workflow"] in workflows)

    def ratio(field, workflows):
        denominator = total("erythro", field, workflows)
        return total("baseline", field, workflows) / denominator if denominator else None

    false = sum(r["false_green_count"] for r in rows) + sum(
        s["negative_control"]["false_green_count"] for s in setup.values()
    )
    correct = (
        not false
        and all(r["valid"] for r in rows)
        and all(s["negative_control"]["detected"] for s in setup.values())
    )
    speed = {w: ratio("agent_wait_ms", [w]) for w in WORKFLOWS}
    # Match the Step 0 gates: don't let verbose nextest progress buy a context
    # pass or a fast L2 hit hide a slow L3. Also report pooled ratios separately.
    context = ratio("payload_bytes", ("MW-1", "MW-2", "MW-4"))
    wait_ok = all((speed[w] or 0) >= 2 for w in WORKFLOWS[:3])
    context_ok = (context or 0) >= 2
    return {
        "false_green_count": false,
        "correctness_ok": correct,
        "wait_speedup": ratio("agent_wait_ms", WORKFLOWS[:3]),
        "speedup_by_workflow": speed,
        "token_reduction": ratio("estimated_tokens", WORKFLOWS),
        "context_reduction": context,
        "wait_2x": wait_ok,
        "context_2x": context_ok,
        "verdict": "GO" if correct and wait_ok and context_ok else "NO-GO",
    }


def markdown(report):
    g = report["gates"]
    cold_a, cold_b = (report["setup"][mode] for mode in MODES)
    lines = [
        "# Medium-workspace replay",
        "",
        (
            f"**{g['verdict']}** · correctness {g['correctness_ok']} · false greens {g['false_green_count']} · "
            f"wait ≥2× {g['wait_2x']} · context ≥2× {g['context_2x']}."
        ),
        "",
        (
            f"Workspace: `{report['repo']}` · leaf `{report['sites']['leaf']}` · base `{report['sites']['base']}` · "
            f"trait `{report['sites']['trait']}`."
        ),
        "",
        (
            "A = Cargo + nextest + rg/file reads. B = real erythro. Warm wait includes edits and CLI calls, "
            "not priming or LLM pauses. Only MW-1/2 pause; MW-3/4 repeat per profile. "
            "MW-3 runs first so earlier base edits cannot broaden its dirty set."
        ),
        "",
        (
            f"Cold priming (excluded, ms): checks A/B {cold_a['cold_check_ms']}/{cold_b['cold_check_ms']}; "
            f"tests A/B {cold_a['cold_test_ms']}/{cold_b['cold_test_ms']}; "
            f"semantic navigation B {cold_b['cold_navigation_ms']}."
        ),
        "",
        "| Workflow | Pause profile (s) | Wait ms A/B | Speedup | Bytes A/B | Tokens A/B | Reduction | Peak PSS MiB A/B | B evidence |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for pair in report["comparisons"]:
        a, b = pair["baseline"], pair["erythro"]
        evidence = b.get("selection_reason") or (
            f"cached={b['speculative_hit']}" if "speculative_hit" in b else "navigation"
        )
        lines.append(
            f"| {a['workflow']} | {a['pause_s']} | {a['agent_wait_ms']}/{b['agent_wait_ms']} | "
            f"{pair['wait_speedup']:.2f}× | {a['payload_bytes']}/{b['payload_bytes']} | "
            f"{a['estimated_tokens']}/{b['estimated_tokens']} | {pair['token_reduction']:.2f}× | "
            f"{a['peak_pss_mb'] or '—'}/{b['peak_pss_mb'] or '—'} | {evidence if b['valid'] else 'INVALID'} |"
        )
    lines += [
        "",
        (
            "Wait gate: each warm edit workflow (MW-1/2/3) ≥2×. Context gate: diagnostics + navigation "
            "(MW-1/2/4) bytes ≥2×. All payloads include stdout and stderr; tokens ≈ bytes/4. "
            "PSS samples all child processes at 10–100 ms intervals; — means no sample. "
            "The final compile-error probe is untimed."
        ),
        "",
        "| Profile | Pooled edit wait | Context | All tokens | Verdict |",
        "|---|---:|---:|---:|---|",
    ]
    for profile, gate in [*report["by_pause"].items(), ("All", g)]:
        lines.append(
            f"| {profile} | {gate['wait_speedup']:.2f}× | {gate['context_reduction']:.2f}× | "
            f"{gate['token_reduction']:.2f}× | {gate['verdict']} |"
        )
    return "\n".join(lines) + "\n"


def main():
    args = arguments()
    args.work_dir.mkdir(parents=True, exist_ok=True)
    rows, setup = [], {}
    with tempfile.TemporaryDirectory(dir=args.work_dir, prefix="mw-") as temp:
        parent = Path(temp)
        source = parent / "source"
        copy_workspace(args.repo, source)
        env = dict(
            os.environ,
            PATH=f"{args.bin_dir}:{os.environ['PATH']}",
            CARGO_BUILD_JOBS=str(args.jobs),
            CARGO_TERM_COLOR="never",
            CARGO_TERM_PROGRESS_WHEN="never",
        )
        for name in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"):
            env.pop(name, None)
        for name in ("cargo", "cargo-nextest", "rg", "cat"):
            if not shutil.which(name, path=env["PATH"]):
                raise RuntimeError(f"missing required executable: {name}")
        for mode in MODES:
            with tempfile.TemporaryDirectory(dir=parent, prefix=mode) as folder:
                sandbox = Path(folder)
                root = sandbox / "ws"
                copy_workspace(source, root)
                target = str(sandbox / "target")
                tmp = sandbox / "tmp"
                tmp.mkdir()
                env.update(
                    TMPDIR=str(tmp),
                    TMP=str(tmp),
                    TEMP=str(tmp),
                    CARGO_TARGET_DIR=target,
                    CARGO_BUILD_TARGET_DIR=target,
                    CARGO_BUILD_BUILD_DIR=target,
                )
                if mode == "baseline":
                    # Reject an old CLI before spending minutes building the baseline.
                    help_text = run(root, env, [args.erythro_bin, "test", "--help"], 10).stdout
                    if b"affected" not in help_text:
                        raise RuntimeError("--erythro-bin must support test --mode affected and effects")
                    run(root, env, [args.erythro_bin, "effects", "--help"], 10)
                metadata = run(
                    root, env, ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], args.timeout
                )
                current = discover(root, json.loads(metadata.stdout))
                if mode == "baseline":
                    sites = current
                elif sites != current:
                    raise RuntimeError("workspace metadata differs between modes")
                session = (
                    daemon(args, sandbox, root, env) if mode == "erythro" else contextlib.nullcontext(([], None))
                )
                with session as (cli, process):
                    setup[mode], measured = replay(args, root, env, sites, cli, process)
                    rows.extend(measured)

    indexed = {(r["workflow"], r["pause_s"], r["mode"]): r for r in rows}
    comparisons = []
    for pause in args.pauses:
        for workflow in WORKFLOWS:
            a, b = (indexed[workflow, pause, mode] for mode in MODES)
            comparisons.append(
                {
                    "baseline": a,
                    "erythro": b,
                    "wait_speedup": a["agent_wait_ms"] / b["agent_wait_ms"],
                    "token_reduction": a["estimated_tokens"] / b["estimated_tokens"],
                }
            )
    report = {
        "repo": str(args.repo),
        "erythro_bin": str(args.erythro_bin),
        "jobs_per_command": args.jobs,
        "pauses_s": args.pauses,
        "sites": sites,
        "setup": setup,
        "comparisons": comparisons,
        "gates": evaluate(rows, setup),
        "by_pause": {str(p): evaluate([r for r in rows if r["pause_s"] == p], setup) for p in args.pauses},
    }
    for path, text in ((args.output_json, json.dumps(report, indent=2) + "\n"), (args.output_md, markdown(report))):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
    print(json.dumps(report["gates"], indent=2))
    print(args.output_json, args.output_md, sep="\n")


if __name__ == "__main__":
    main()
