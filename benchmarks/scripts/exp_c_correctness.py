#!/usr/bin/env python3
"""Experiment C: establish Cargo ground truth on isolated, offline Rust fixtures."""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from contextlib import contextmanager
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[1] / "fixtures"
SMALL = "small-crate"
WS = "erythro-bench-ws"
DEFAULT_WORK = Path.home() / "tmp/erythro-step0/exp-c"
PRICE_BUG = ("bench_core::scaled(units, build_gen::RATE)", "bench_core::scaled(units, build_gen::RATE) + 1")


@contextmanager
def mutate(path, old, new):
    """Make one checked edit and restore it without rolling back the mtime."""
    original = path.read_text(encoding="utf-8")
    if original.count(old) != 1:
        raise ValueError(f"Expected exactly one {old!r} in {path}")
    path.write_text(original.replace(old, new), encoding="utf-8")
    try:
        yield
    finally:
        path.write_text(original, encoding="utf-8")


def lane(path):
    return {"CARGO_TARGET_DIR": str(path), "CARGO_BUILD_BUILD_DIR": str(path)}


def test_results(out):
    results = re.findall(r"^test (.+?) \.\.\. (ok|FAILED)$", out, re.MULTILINE)
    names = sorted(test for test, _ in results)
    failed = sorted(test for test, status in results if status == "FAILED")
    return names, failed


class Experiment:
    def __init__(self, root):
        self.root = root
        self.crates = root / WS / "crates"
        self.cases = []
        tmp = root / "tmp"
        tmp.mkdir()
        self.env = dict(
            os.environ,
            TMPDIR=str(tmp),
            TMP=str(tmp),
            TEMP=str(tmp),
            CARGO_TERM_COLOR="never",
            **lane(root / "target"),
        )
        self.env.pop("ERYTHRO_BUILD_MODE", None)
        for fixture in (SMALL, WS):
            shutil.copytree(
                FIXTURES / fixture, root / fixture, ignore=shutil.ignore_patterns("target", ".git")
            )

    def execute(self, fixture, argv, environment):
        return subprocess.run(
            argv,
            cwd=self.root / fixture,
            env={**self.env, **environment},
            capture_output=True,
            text=True,
            timeout=180,
            check=False,
        )

    def cargo(self, name, command, *args, fixture=WS, error=None, **environment):
        """A red probe requires both Cargo's failure exit and the intended cause."""
        argv = ["cargo", command, "--offline", "--locked", *args]
        proc = self.execute(fixture, argv, environment)
        expected = 101 if error else 0
        case = {
            "name": name,
            "fixture": fixture,
            "command": argv,
            "env": environment,
            "exit_code": proc.returncode,
            "expected_exit_code": expected,
            "checks": {"exit_code": proc.returncode == expected},
            "evidence": {},
        }
        if error:
            case["expected_stderr"] = error
            case["checks"]["failure_reason"] = error in proc.stderr
            if error in proc.stderr:
                case["evidence"]["error"] = error
        if proc.returncode != 0 or error:
            case["stderr_tail"] = proc.stderr[-2000:]
        if command == "test" and proc.returncode:
            case["failing_targets"] = re.findall(r"to rerun pass `([^`]+)`", proc.stderr)
        self.cases.append(case)
        return case, proc.stdout

    def suite(self, name, failures=(), *, fixture=WS, scope=("--workspace",), inventory=None, **environment):
        # Stable libtest doesn't expose JSON. Fixture test names are unique across
        # binaries; cross-check every parsed name against the libtest summaries.
        case, out = self.cargo(
            name,
            "test",
            *scope,
            "--no-fail-fast",
            fixture=fixture,
            error="to rerun pass" if failures else None,
            **environment,
        )
        names, failed = test_results(out)
        counts = re.findall(r"^test result: \w+\. (\d+) passed; (\d+) failed;", out, re.MULTILINE)
        case["expected_failing_tests"] = sorted(failures)
        case["evidence"] = {"tests_run": len(names), "failing_tests": failed}
        case["checks"].update(
            all_results_parsed=bool(names) and len(names) == sum(int(p) + int(f) for p, f in counts),
            unique_names=len(set(names)) == len(names),
            failing_tests=failed == sorted(failures) and len(failed) == sum(int(f) for _, f in counts),
        )
        if inventory is None:
            case["inventory"] = names
        else:
            case["checks"]["full_inventory"] = names == sorted(inventory)
        if not all(case["checks"].values()):
            case["stdout_tail"] = out[-2000:]
        return case

    def runners(self, small_tests):
        # Each --exact invocation starts a fresh process for the same test binary.
        # This models process isolation, not an invocation of nextest.
        for caller in ("shared", "alpha", "beta"):
            tests = "tests::once_lock::"
            selection = [tests, "--test-threads=1"] if caller == "shared" else ["--exact", tests + caller]
            case, out = self.cargo(
                f"once_lock.{caller}", "test", "--lib", "--", "--show-output", *selection, fixture=SMALL
            )
            observed = dict(re.findall(r"ONCE_LOCK:(\w+):(\w+)", out))
            case["evidence"]["first_initializer"] = observed
            if caller == "shared":
                ok = set(observed) == {"alpha", "beta"} and len(set(observed.values())) == 1
            else:
                ok = observed == {caller: caller}
            case["checks"]["process_state"] = ok

        # A binary-only runner cannot discover the examples compiled by rustdoc.
        for flag in ("--tests", "--doc"):
            case, out = self.cargo(
                f"discovery.{flag[2:]}", "test", "--workspace", flag, "--", "--list", fixture=SMALL
            )
            listed = sorted(re.findall(r"^(.+): test$", out, re.MULTILINE))
            expected = sorted(
                test.removesuffix(" - should panic")
                for test in small_tests
                if ("(line " in test) == (flag == "--doc")
            )
            case["evidence"]["listed_tests"] = listed
            case["checks"]["discovery"] = bool(listed) and listed == expected

    def check_specs(self):
        leaf = ("-p", "leaf-a")
        flags = (*leaf, "--lib", "--features", "clippy-trap")
        self.cargo("clippy_trap.clippy", "clippy", *flags)
        self.cargo("clippy_trap.check", "check", *flags, error="clippy-trap: check sees this")

        flags = (*leaf, "--features", "dev-trap")
        self.cargo("dev_dependency.all_targets", "check", *flags, "--all-targets")
        self.cargo(
            "dev_dependency.lib",
            "check",
            *flags,
            "--lib",
            error="error[E0425]: cannot find function `sample`",
        )

        # Only the intersection of cfg(test) and the optional feature is broken.
        with mutate(
            self.crates / "leaf-a/src/lib.rs",
            "use macros::Label;",
            'use macros::Label;\n#[cfg(all(test, feature = "extra"))]\n'
            'compile_error!("test-only extra failure");',
        ):
            self.cargo("cfg_test.extra_lib", "check", *leaf, "--lib", "--features", "extra")
            self.cargo("cfg_test.default_tests", "check", *leaf, "--tests")
            self.cargo(
                "cfg_test.extra_tests",
                "check",
                *leaf,
                "--tests",
                "--features",
                "extra",
                error="test-only extra failure",
            )

        lock = self.root / WS / "Cargo.lock"
        before = lock.read_bytes()
        with mutate(self.crates / "leaf-a/Cargo.toml", 'version = "0.1.0"', 'version = "0.2.0"'):
            case, _ = self.cargo(
                "locked.out_of_date", "check", "--workspace", error="cannot update the lock file"
            )
            unchanged = lock.read_bytes() == before
            case["checks"]["lockfile_unchanged"] = unchanged
            case["evidence"]["lockfile_unchanged"] = unchanged

    def build_script(self):
        # Keep the same lane and inputs; only the tracked environment changes.
        for phase in ("warm", "fail", "recover"):
            fail = phase == "fail"
            case, out = self.cargo(
                f"build_script.{phase}",
                "check",
                "-p",
                "build-gen",
                "--message-format=json",
                error="build-gen: ERYTHRO_BUILD_MODE=fail" if fail else None,
                **({"ERYTHRO_BUILD_MODE": "fail"} if fail else {}),
            )
            events = [json.loads(line) for line in out.splitlines()]
            finished = [e["success"] for e in events if e["reason"] == "build-finished"]
            messages = sum(e["reason"] == "compiler-message" for e in events)
            # An empty diagnostics array alone must never produce a green answer.
            green = case["exit_code"] == 0 and finished == [True]
            case["checks"].update(build_finished=finished == [not fail], verdict=green != fail)
            case["evidence"].update(
                build_finished=finished, compiler_messages=messages, verdict="ok" if green else "build_error"
            )
            if fail:
                case["cargo_json"] = events
                case["checks"]["empty_diagnostic_trap"] = messages == 0

    def mutations(self, baseline):
        a = ["quotes_embedded_reading", "quotes_trimmed_reading"]
        b = ["sums_embedded_batch", "tests::sums_multiple_readings"]
        price = ["tests::prices_one_unit", *a]
        # No clean builds in between: exercise both forward and reverse invalidation.
        with mutate(self.crates / "build-gen/data/spec.txt", "10", "20"):
            self.suite("rerun_if_changed.spec", price + b, inventory=baseline)
        self.suite("rerun_if_changed.restored", inventory=baseline)
        with mutate(self.crates / "leaf-a/tests/data/reading.txt", "12", "13"):
            self.suite("include_str.reading", ["quotes_embedded_reading"], inventory=baseline)
        self.suite("include_str.restored", inventory=baseline)

        with mutate(self.crates / "leaf-a/src/lib.rs", *PRICE_BUG):
            self.suite("regression.leaf_body", price, inventory=baseline)

        core = self.crates / "core/src/lib.rs"
        docs = [test for test in baseline if test.startswith("crates/core/src/lib.rs - ")]
        reading = [test for test in docs if " - Reading (line " in test]
        if len(reading) != 1:
            raise ValueError("Expected one Reading doctest in the baseline")
        with mutate(core, "pub units: u32", "units: u32"):
            self.cargo("public_api.core_only", "check", "-p", "core")
            case, out = self.cargo(
                "public_api.consumers",
                "check",
                "--workspace",
                "--keep-going",
                "--message-format=json",
                error="could not compile",
            )
            events = [json.loads(line) for line in out.splitlines()]
            consumers = sorted(
                {
                    e["target"]["name"]
                    for e in events
                    if e["reason"] == "compiler-message"
                    and (e["message"]["code"] or {}).get("code") == "E0616"
                }
            )
            case["checks"]["both_consumers"] = consumers == ["leaf_a", "leaf_b"]
            case["evidence"]["E0616"] = consumers
            # Compilation blocked the workspace; don't invent runtime failures.
            case, out = self.cargo(
                "public_api.workspace", "test", "--workspace", "--no-fail-fast", error="error[E0616]"
            )
            blocked = "test result:" not in out and case["checks"]["failure_reason"]
            case["checks"]["compile_error"] = blocked
            case["evidence"]["blocked_before_tests"] = blocked
            self.suite("public_api.doctest", reading, scope=("-p", "core", "--doc"), inventory=docs)

        # Control: the bug alone is invisible while the factory returns A. After
        # a clean dispatch change, a stale map for A would miss the same edit.
        bug = (
            "map(|units| Reading { units })",
            "map(|units: u32| Reading { units: units.saturating_add(1) })",
        )
        with mutate(core, *bug):
            self.suite("dyn_parser.unreachable_bug", inventory=baseline)
        with mutate(core, "Box::new(ParserA)", "Box::new(ParserB)"):
            self.suite("dyn_parser.swap", inventory=baseline)
            with mutate(core, *bug):
                self.suite("dyn_parser.bug", a + b + ["handles_zero_units"] + reading, inventory=baseline)
        self.suite("workspace.restored", inventory=baseline)

    def worktree_isolation(self):
        # Both trees must exist *before* compiling the good one. Cargo may treat
        # the older inputs in the broken copy as fresh if the output lane is shared.
        other = "second-copy"
        shutil.copytree(self.root / WS, self.root / other)
        scope = ("-p", "leaf-a", "--test", "a_quote")
        shared = lane(self.root / "shared")
        expected = ["quotes_trimmed_reading"]
        with mutate(self.root / other / "crates/leaf-a/src/lib.rs", *PRICE_BUG):
            good = self.suite("worktree.clean", scope=scope, **shared)
            control = self.execute(other, good["command"], shared)
            case = self.suite(
                "worktree.isolated",
                expected,
                fixture=other,
                scope=scope,
                inventory=good["inventory"],
                **lane(self.root / "isolated"),
            )
        # Record the unsafe configuration separately: future Cargo versions
        # that rebuild correctly should pass too. Isolation MUST catch the bug.
        names, failed = test_results(control.stdout)
        case["checks"]["control_ran"] = (
            all(good["checks"].values())
            and names == good["inventory"]
            and (control.returncode, failed) in [(0, []), (101, expected)]
        )
        case["shared_target_control"] = {
            "env": shared,
            "exit_code": control.returncode,
            "tests_run": len(names),
            "failing_tests": failed,
            "false_green": control.returncode == 0 if all(case["checks"].values()) else None,
        }

    def run(self):
        for fixture in (SMALL, WS):
            self.cargo(f"{fixture}.build", "build", "--workspace", fixture=fixture)
        small = self.suite("small-crate.baseline", fixture=SMALL)["inventory"]
        self.runners(small)
        baseline = self.suite("workspace.baseline")["inventory"]
        self.mutations(baseline)
        self.suite(
            "workspace.extra",
            scope=("--workspace", "--features", "extra"),
            inventory=baseline + ["tests::charges_fee", "tests::respects_budget"],
        )
        self.check_specs()
        self.build_script()
        self.worktree_isolation()


def markdown(report):
    lines = [
        "# Experiment C — Cargo ground truth",
        "",
        f"**{report['passed']}/{len(report['cases'])} probes matched**; {report['rustc']}.",
        "A passing probe can require a specific failure. Exit codes are observed / expected.",
        "Process-per-test uses separate libtest invocations, not nextest.",
        "",
        "| Probe | Result | Exit | Evidence |",
        "|---|---|---|---|",
    ]
    for case in report["cases"]:
        verdict = "PASS" if case["passed"] else "FAIL"
        observed = case["evidence"]
        if "failing_tests" in observed:
            failed = ", ".join(observed["failing_tests"]) or "none"
            evidence = f"{observed['tests_run']} run; failed: {failed}"
            if "shared_target_control" in case:
                evidence += (
                    f"; unsafe shared-target false green: {case['shared_target_control']['false_green']}"
                )
        elif observed:
            evidence = "; ".join(f"{k}: {v}" for k, v in observed.items())
        else:
            evidence = " ".join(case["command"])
        evidence = evidence.replace("|", "\\|")
        lines.append(
            f"| `{case['name']}` | {verdict} | {case['exit_code']} / "
            f"{case['expected_exit_code']} | `` {evidence} `` |"
        )
    if "error" in report:
        lines.extend(["", f"**Experiment aborted:** {report['error']}"])
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--work-dir",
        type=Path,
        default=DEFAULT_WORK,
        help=f"parent of disposable sandbox (default: {DEFAULT_WORK})",
    )
    parser.add_argument("--output-json", type=Path, help="default: WORK_DIR/exp_c.json")
    parser.add_argument("--output-md", type=Path, help="default: WORK_DIR/exp_c.md")
    args = parser.parse_args()
    work = args.work_dir.expanduser().resolve()
    out_json = (args.output_json or work / "exp_c.json").expanduser().resolve()
    out_md = (args.output_md or work / "exp_c.md").expanduser().resolve()
    if out_json == out_md or any(p.is_relative_to(FIXTURES) for p in (work, out_json, out_md)):
        parser.error("Use distinct output paths and keep work and results outside the fixtures")
    work.mkdir(parents=True, exist_ok=True)
    report = {"experiment": "C", "cases": [], "rustc": "unknown"}
    try:
        with tempfile.TemporaryDirectory(dir=work, prefix="run-") as scratch:
            experiment = Experiment(Path(scratch))
            report["cases"] = experiment.cases
            for tool in ("rustc", "cargo"):
                report[tool] = subprocess.check_output(
                    [tool, "-V"], env=experiment.env, cwd=scratch, text=True
                ).strip()
            experiment.run()
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        report["error"] = str(exc)
        print(exc, file=sys.stderr)
    for case in report["cases"]:
        case["passed"] = all(case["checks"].values())
        if not case["passed"]:
            print(f"FAIL {case['name']}: {case['checks']}", file=sys.stderr)
    report["passed"] = sum(c["passed"] for c in report["cases"])
    report["ok"] = "error" not in report and report["passed"] == len(report["cases"])
    for path in (out_json, out_md):
        path.parent.mkdir(parents=True, exist_ok=True)
    out_json.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    out_md.write_text(markdown(report), encoding="utf-8")
    print(f"Experiment C: {report['passed']}/{len(report['cases'])} matched\n{out_json}\n{out_md}")
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
