//! Parse while draining both pipes. A long backtrace can push the actual
//! diagnostic out of build.logs well before the process terminates.
use crate::protocol::{VerifyFinding, VerifySummary};
use serde_json::Value;

use super::{Tool, harness_matches};
use crate::launch::cargo::process::append_tail;

pub(super) const MAX_FINDINGS: usize = 32;

fn compact(s: &str, max: usize) -> String {
    s[..s.floor_char_boundary(max)].trim().to_owned()
}

fn location(line: &str) -> Option<String> {
    let word = line.split_whitespace().find(|w| w.contains(".rs:"))?;
    Some(compact(word.trim_matches(['(', ')', ':', ',']), 300))
}

fn finding(kind: &str, text: &str) -> VerifyFinding {
    VerifyFinding {
        kind: kind.into(),
        location: location(text),
        summary: compact(text, 400),
        seed: None,
        counterexample: None,
    }
}

#[derive(Default)]
pub(super) struct Report {
    pub summary: VerifySummary,
    pub findings: Vec<VerifyFinding>,
    failure: Option<VerifyFinding>,
}

impl Report {
    fn push(&mut self, finding: VerifyFinding) {
        if self.findings.len() < MAX_FINDINGS {
            self.findings.push(finding);
        }
    }

    fn mutant(&mut self, outcome: &str, name: &str) -> bool {
        match outcome {
            "CaughtMutant" | "Caught" | "caught" | "CAUGHT" => self.summary.passed += 1,
            "MissedMutant" | "Missed" | "missed" | "MISSED" | "Survived" | "SURVIVED" => {
                self.summary.failed += 1;
                self.push(finding("survived", name));
            }
            "Timeout" | "Unviable" | "TIMEOUT" | "UNVIABLE" | "timeout" | "unviable" => {
                self.summary.skipped += 1;
            }
            _ => return false,
        }
        true
    }

    pub fn mutants_json(bytes: &[u8]) -> Option<Self> {
        let json: Value = serde_json::from_slice(bytes).ok()?;
        let mut report = Self::default();
        // The initial unmutated baseline is not a checked mutant.
        let outcomes = json.get("outcomes").unwrap_or(&json).as_array();
        if outcomes.is_none() && !json["caught"].is_number() && !json["missed"].is_number() {
            return None;
        }
        for entry in outcomes.into_iter().flatten() {
            let status = entry["summary"].as_str()?;
            if entry["scenario"] == "Baseline" || status == "Success" {
                continue;
            }
            let mutant = entry
                .pointer("/scenario/Mutant")
                .or_else(|| entry.get("mutant"))
                .unwrap_or(entry);
            let name = mutant["name"]
                .as_str()
                .or_else(|| mutant.as_str())
                .or_else(|| entry["name"].as_str())
                .or_else(|| mutant["file"].as_str())
                .unwrap_or("surviving mutant");
            if !report.mutant(status, name) {
                return None;
            }
        }
        // Some producers include only missed mutants in the detailed list.
        let count = |key: &str| {
            json[key]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0) as usize
        };
        let s = &mut report.summary;
        s.passed = s.passed.max(count("caught"));
        s.failed = s.failed.max(count("missed"));
        s.skipped = s.skipped.max(count("timeout") + count("unviable"));
        Some(report)
    }

    pub fn merge(&mut self, other: Self) {
        self.summary.passed += other.summary.passed;
        self.summary.failed += other.summary.failed;
        self.summary.skipped += other.summary.skipped;
        self.failure = self.failure.take().or(other.failure);
        self.findings.extend(
            other
                .findings
                .into_iter()
                .take(MAX_FINDINGS - self.findings.len()),
        );
    }

    pub fn finish(&mut self) {
        // Structured diagnostics on stderr take precedence over a generic
        // libtest failure on stdout for the same test.
        if self.findings.is_empty()
            && let Some(failure) = self.failure.take()
        {
            self.push(failure);
        }
        let s = &mut self.summary;
        // Miri and sanitizers can abort the test binary before a libtest result.
        if s.failed == 0 && !self.findings.is_empty() {
            s.failed = self.findings.len();
        }
        s.checked = s.passed + s.failed + s.skipped;
    }
}

#[derive(Default)]
pub(super) struct Output {
    report: Report,
    cases: VerifySummary,
    saw_case: bool,
    failure: Option<String>,
    seed: Option<String>,
    input: bool,
    trace: String,
    panic: Option<String>,
}

impl Output {
    pub fn line(&mut self, tool: Tool, line: &str, filters: &[String]) {
        let line = line.trim();
        let case = line
            .strip_prefix("test ")
            .and_then(|s| s.rsplit_once(" ... "));
        match tool {
            Tool::Mutants => {
                if let Some((status, name)) = line.split_once(char::is_whitespace) {
                    self.report.mutant(status, name.trim());
                }
                return;
            }
            Tool::Kani => {
                self.kani(line);
                return;
            }
            Tool::Proptest => self.proptest(line),
            Tool::Loom => {
                // A libtest name (e.g. tests::no_deadlock) is not diagnostic text.
                if case.is_none() {
                    self.loom(line);
                }
            }
            Tool::Miri | Tool::Asan | Tool::Tsan => self.runtime_error(tool, line),
        }
        // Prefer per-case results so that an unrelated test whose name merely
        // contains a disabled harness name cannot certify that harness.
        let filtered_harness = matches!(tool, Tool::Proptest | Tool::Loom) && !filters.is_empty();
        if let Some((name, status)) = case {
            self.saw_case = true;
            if filtered_harness
                && status == "ok"
                && !filters.iter().any(|f| harness_matches(name, f))
            {
                return;
            }
            match status {
                "ok" => self.cases.passed += 1,
                "FAILED" => {
                    self.cases.failed += 1;
                    self.failure = Some(compact(name, 240));
                }
                s if s.starts_with("ignored") => self.cases.skipped += 1,
                _ => {}
            }
        } else if let Some(summary) = line.strip_prefix("test result: ")
            && let Some((_, counts)) = summary.split_once(". ")
        {
            for count in counts.split(';') {
                let Some((n, what)) = count.trim().split_once(' ') else {
                    continue;
                };
                let Ok(n) = n.parse::<u32>() else { continue };
                let n = n as usize;
                let s = &mut self.report.summary;
                match what {
                    // Counts alone cannot prove which harness ran.
                    "passed" if !filtered_harness => s.passed = s.passed.saturating_add(n),
                    "failed" => s.failed = s.failed.saturating_add(n),
                    "ignored" => s.skipped = s.skipped.saturating_add(n),
                    _ => {}
                }
            }
        }
    }

    fn runtime_error(&mut self, tool: Tool, line: &str) {
        let (kind, marker) = match tool {
            Tool::Miri => ("undefined_behavior", "Undefined Behavior:"),
            Tool::Asan => ("asan", "ERROR: AddressSanitizer:"),
            Tool::Tsan => ("tsan", "WARNING: ThreadSanitizer:"),
            _ => return,
        };
        if let Some(index) = line.find(marker) {
            self.report.push(finding(kind, &line[index..]));
        } else if let Some(last) = self.report.findings.last_mut()
            && last.location.is_none()
        {
            last.location = location(line);
        }
    }

    fn proptest(&mut self, line: &str) {
        if line.starts_with("---- ") {
            self.seed = None;
            self.input = false;
        }
        // The default persistence backend prints a separate "cc <hash>" line.
        let seed = line
            .strip_prefix("proptest:")
            .and_then(|message| {
                message
                    .split_once("seed")
                    .map(|(_, value)| value.trim_start_matches([' ', ':', '=']))
            })
            .or_else(|| (line.starts_with("cc ") || line.starts_with("xs ")).then_some(line));
        if let Some(seed) = seed.filter(|s| !s.is_empty()) {
            self.seed = Some(compact(seed, 180));
            if self.input
                && let Some(last) = self.report.findings.last_mut()
            {
                last.seed = self.seed.take();
            }
            return;
        }
        if let Some((_, input)) = line.split_once("minimal failing input:") {
            let mut f = finding("property", "proptest found a counterexample");
            f.counterexample = Some(compact(input, 1024));
            f.seed = self.seed.take();
            f.location = self.panic.take();
            self.report.push(f);
            self.input = true;
        } else if line.contains("panicked at") {
            self.panic = location(line);
        } else if line.starts_with("successes:")
            || line == "failures:"
            || line.starts_with("test result:")
        {
            self.input = false;
        } else if self.input
            && !line.is_empty()
            && let Some(input) = self
                .report
                .findings
                .last_mut()
                .and_then(|f| f.counterexample.as_mut())
            && input.len() < 1024
        {
            if !input.is_empty() {
                input.push('\n');
            }
            input.push_str(&compact(line, 1024 - input.len()));
        }
    }

    fn loom(&mut self, line: &str) {
        let diagnostic = line.strip_prefix("error: ").unwrap_or(line);
        let diagnostic = diagnostic.strip_prefix("loom: ").unwrap_or(diagnostic);
        if line.contains("panicked at") {
            self.panic = Some(compact(line, 300));
        } else if !line.is_empty()
            && let Some(panic) = self.panic.take()
        {
            let mut f = finding("loom", line);
            f.location = location(&panic);
            self.report.push(f);
        } else if diagnostic
            .split_whitespace()
            .next()
            .is_some_and(|word| word.trim_end_matches([';', ':', ',']) == "deadlock")
            || diagnostic.starts_with("Causality violation")
        {
            self.report.push(finding("loom", line));
        }
    }

    fn kani(&mut self, line: &str) {
        if line.starts_with("Checking harness") {
            self.trace.clear();
        }
        if line.starts_with("VERIFICATION") {
            if line.contains("FAILED") {
                self.report.summary.failed += 1;
                self.report.push(finding("kani", line));
            } else if line.contains("SUCCESSFUL") {
                self.report.summary.passed += 1;
            }
        }
        if !line.is_empty() {
            append_tail(&mut self.trace, line, 1024);
            append_tail(&mut self.trace, "\n", 1024);
        }
    }

    pub fn finish(mut self, tool: Tool) -> Report {
        if tool == Tool::Loom
            && let Some(panic) = self.panic.take()
        {
            self.report.push(finding("loom", &panic));
        }
        if let Some(last) = self.report.findings.last_mut()
            && tool == Tool::Kani
        {
            last.location = location(&self.trace);
            last.counterexample = Some(self.trace.trim().to_owned());
        }
        let c = self.cases;
        if self.saw_case {
            self.report.summary = c;
        }
        if self.report.findings.is_empty() && self.report.summary.failed != 0 {
            let name = self.failure.as_deref().unwrap_or("test");
            self.report.failure = Some(finding(tool.name(), &format!("{name} failed")));
        }
        self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(tool: Tool, text: &str) -> Report {
        let mut out = Output::default();
        for line in text.lines() {
            out.line(tool, line, &[]);
        }
        let mut report = out.finish(tool);
        report.finish();
        report
    }

    #[test]
    fn ub_and_sanitizer_abort_before_libtest_finishes() {
        for (tool, text, detail) in [
            (
                Tool::Miri,
                "error: Undefined Behavior: dangling pointer\n  --> src/lib.rs:5:8",
                "dangling pointer",
            ),
            (
                Tool::Asan,
                "==18==ERROR: AddressSanitizer: heap-use-after-free\n #0 in foo src/lib.rs:5:8",
                "heap-use-after-free",
            ),
            (
                Tool::Tsan,
                "WARNING: ThreadSanitizer: data race (pid=5)\n #0 in bar src/lib.rs:5:8",
                "data race",
            ),
        ] {
            let parsed = parse(tool, text);
            assert_eq!(parsed.summary.failed, 1);
            assert_eq!(
                parsed.findings[0].location.as_deref(),
                Some("src/lib.rs:5:8")
            );
            assert!(parsed.findings[0].summary.contains(detail));
        }
    }

    #[test]
    fn mutants_exclude_baseline_and_report_survivors() {
        let data = br#"{"outcomes":[
            {"scenario":"Baseline","summary":"Success"},
            {"scenario":{"Mutant":{"name":"src/a.rs:2:8: delete !"}},"summary":"MissedMutant"},
            {"summary":"CaughtMutant"}, {"summary":"Timeout"}, {"summary":"Unviable"}
        ], "caught":1,"missed":1,"timeout":1,"unviable":1}"#;
        let mut json = Report::mutants_json(data).unwrap();
        json.finish();
        let text = parse(
            Tool::Mutants,
            "CAUGHT test 1\nMISSED src/a.rs:2:8: delete !\nTIMEOUT test 2\nUNVIABLE test 4",
        );
        assert_eq!(json.summary, text.summary);
        assert_eq!(
            json.summary,
            VerifySummary {
                checked: 4,
                passed: 1,
                failed: 1,
                skipped: 2,
                duration_ms: 0,
            }
        );
        assert_eq!(json.findings, text.findings);
        assert_eq!(json.findings[0].location.as_deref(), Some("src/a.rs:2:8"));
        assert!(json.findings[0].summary.contains("delete !"));
        assert_eq!(
            parse(Tool::Mutants, &"MISSED x\n".repeat(100))
                .findings
                .len(),
            MAX_FINDINGS
        );
    }

    #[test]
    fn proptest_preserves_multiline_input_and_both_seed_formats() {
        let report = parse(
            Tool::Proptest,
            "test index ... FAILED\ntest range ... FAILED
---- index stdout ----
proptest: Saving this and future failures in failures.txt
cc abc012
thread 'index' panicked at src/lib.rs:12:3:
minimal failing input: items = [
    1,
]
successes: 3
---- range stdout ----
minimal failing input: n = 0
proptest: RNG seed: 42
successes: 1
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 filtered out",
        );
        assert_eq!(report.summary.failed, 2);
        assert_eq!(report.findings[0].seed.as_deref(), Some("cc abc012"));
        assert_eq!(
            report.findings[0].location.as_deref(),
            Some("src/lib.rs:12:3")
        );
        assert_eq!(
            report.findings[0].counterexample.as_deref(),
            Some("items = [\n1,\n]")
        );
        assert_eq!(report.findings[1].seed.as_deref(), Some("42"));
        assert_eq!(report.findings[1].counterexample.as_deref(), Some("n = 0"));
    }

    #[test]
    fn loom_panics_and_kani_verdicts() {
        let loom = parse(
            Tool::Loom,
            "thread 'q' panicked at src/q.rs:2:4:\ndeadlock; two blocked threads",
        );
        assert!(loom.findings[0].summary.contains("deadlock"));
        let proof = parse(
            Tool::Kani,
            "Checking harness q\nVERIFICATION:- FAILED\nCounterexample: a = 4",
        );
        assert_eq!(proof.summary.failed, 1);
        assert!(
            proof.findings[0]
                .counterexample
                .as_deref()
                .unwrap()
                .contains("a = 4")
        );
        assert_eq!(
            parse(Tool::Kani, "VERIFICATION:- SUCCESSFUL")
                .summary
                .passed,
            1
        );
    }

    #[test]
    fn loom_status_lines_are_not_deadlock_diagnostics() {
        let passed = parse(
            Tool::Loom,
            "Compiling deadlock v1.0.0
test tests::no_deadlock ... ok
test deadlock ... ok
test tests::deadlock ... ignored, checks deadlock
test result: ok. 2 passed; 0 failed; 1 ignored; 0 filtered out",
        );
        assert!(passed.findings.is_empty());
        assert_eq!(passed.summary.passed, 2);
        assert_eq!(passed.summary.skipped, 1);
        assert_eq!(passed.summary.failed, 0);
        for diagnostic in [
            "test tests::no_deadlock ... FAILED",
            "thread 'worker' panicked at src/lib.rs:2:1: deadlock!",
            "deadlock; threads = [blocked, blocked]",
            "error: loom: deadlock detected",
            "Causality violation: Concurrent write accesses",
        ] {
            let failed = parse(Tool::Loom, diagnostic);
            assert_eq!(failed.summary.failed, 1, "{diagnostic}");
            assert_eq!(failed.findings.len(), 1, "{diagnostic}");
        }
    }

    #[test]
    fn qualified_harnesses_require_a_full_path_or_a_segment_aligned_suffix() {
        for tool in [Tool::Proptest, Tool::Loom] {
            for (name, expected) in [
                ("prop::roundtrip", 1),
                ("nested::prop::roundtrip", 1),
                ("unit::roundtrip", 0),
                ("roundtrip", 0),
                ("notprop::roundtrip", 0),
                ("prop::roundtrip_more", 0),
            ] {
                let mut out = Output::default();
                let filters = ["prop::roundtrip".into()];
                out.line(tool, &format!("test {name} ... ok"), &filters);
                out.line(tool, "test result: ok. 1 passed; 0 failed;", &filters);
                assert_eq!(out.finish(tool).summary.passed, expected, "{name}");
            }
            let mut out = Output::default();
            out.line(
                tool,
                "test result: ok. 1 passed; 0 failed;",
                &["prop::roundtrip".into()],
            );
            assert_eq!(out.finish(tool).summary.passed, 0);
        }
    }

    #[test]
    fn substring_matches_dont_certify_disabled_harnesses() {
        let mut out = Output::default();
        for line in [
            "test unrelated_property ... ok",
            "test result: ok. 1 passed; 0 failed;",
        ] {
            out.line(Tool::Proptest, line, &["property".into()]);
        }
        assert_eq!(out.finish(Tool::Proptest).summary.passed, 0);
    }
}
