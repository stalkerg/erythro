use std::collections::BTreeSet;
use std::path::Path;

use crate::protocol::{TestCaseResult, TestOutcome};
use serde::Deserialize;

use crate::launch::cargo::process::append_tail;

const FAILURE_LIMIT: usize = 2048;

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    event: String,
    name: Option<String>,
    reason: Option<String>,
    stdout: Option<String>,
    stderr: Option<String>,
    exec_time: Option<f64>,
    ignored: Option<usize>,
}

#[derive(Default)]
pub(super) struct Nextest {
    pub tests: Vec<TestCaseResult>,
    pub started: bool,
    pub malformed: bool,
    pending: BTreeSet<String>,
    ignored: usize,
    missing_ignored: BTreeSet<String>,
}

// nextest encodes the binary and the libtest name as "crate::target$name".
fn nextest_name(name: &str) -> (&str, &str) {
    name.split_once('$').unwrap_or(("nextest", name))
}

impl Nextest {
    pub fn uncaptured_line(&mut self, line: &str) {
        // With --nocapture, nextest forwards arbitrary test stdout alongside
        // its own events. Only parse the libtest-json records.
        if !line.starts_with(r#"{"type":"#) {
            return;
        }
        // nextest 0.9.154 emits a literal newline before the closing quote
        // of this placeholder. Omit it so the failure uses the stderr tail.
        if let Some(prefix) =
            line.strip_suffix(r#","stdout":"(stdout not captured)\n(stderr not captured)"#)
        {
            self.line(&format!("{prefix}}}"));
        } else {
            self.line(line);
        }
    }

    pub fn line(&mut self, line: &str) {
        if line.is_empty() {
            return;
        }
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            self.malformed = true;
            return;
        };
        self.started = true;
        if event.kind == "suite" {
            // nextest can split a binary across suites and omit an ignored
            // event. Only infer skips when the suite count accounts for every
            // outstanding start. A later explicit outcome takes precedence.
            if event.ignored == Some(self.ignored + self.pending.len()) {
                self.missing_ignored.append(&mut self.pending);
            }
            self.pending.clear();
            self.ignored = 0;
            return;
        }
        if event.kind != "test" {
            return;
        }
        let Some(name) = event.name else {
            self.malformed = true;
            return;
        };
        if event.event == "started" {
            self.pending.insert(name);
            return;
        }
        self.pending.remove(&name);
        self.missing_ignored.remove(&name);
        let status = match event.event.as_str() {
            "ok" => TestOutcome::Passed,
            "ignored" | "skipped" => {
                self.ignored += 1;
                TestOutcome::Skipped
            }
            "timeout" | "timed_out" => TestOutcome::TimedOut,
            "failed" if event.reason.as_deref() == Some("time limit exceeded") => {
                TestOutcome::TimedOut
            }
            "failed" => TestOutcome::Failed,
            _ => {
                self.malformed = true;
                return;
            }
        };
        let (binary_id, name) = nextest_name(&name);
        let failure_tail =
            matches!(status, TestOutcome::Failed | TestOutcome::TimedOut).then(|| {
                let mut tail = String::new();
                for text in [event.stdout, event.stderr, event.reason]
                    .into_iter()
                    .flatten()
                {
                    append_tail(&mut tail, &text, FAILURE_LIMIT);
                }
                tail.trim().to_owned()
            });
        self.tests.push(TestCaseResult {
            binary_id: binary_id.into(),
            name: name.into(),
            status,
            duration_ms: (event.exec_time.unwrap_or_default() * 1000.).round() as u64,
            failure_tail,
        });
    }

    pub fn finish(mut self) -> Vec<TestCaseResult> {
        for name in self.missing_ignored {
            let (binary_id, name) = nextest_name(&name);
            self.tests.push(TestCaseResult {
                binary_id: binary_id.into(),
                name: name.into(),
                status: TestOutcome::Skipped,
                duration_ms: 0,
                failure_tail: None,
            });
        }
        self.tests
    }
}

/// Cargo writes executable names to stderr and libtest writes results to
/// stdout. Match suites by ordinal after both streams drain, not by arrival time.
#[derive(Default)]
pub(super) struct Libtest {
    tests: Vec<TestCaseResult>,
    suites: Vec<usize>,
    capture: Option<usize>,
    serial_uncaptured: bool,
    pending: Option<String>,
}

impl Libtest {
    pub fn new(serial_uncaptured: bool) -> Self {
        Self {
            serial_uncaptured,
            ..Self::default()
        }
    }

    pub fn line(&mut self, line: &str) {
        if line == "failures:" || line.starts_with("test result:") {
            self.capture = None;
            self.pending = None;
        } else if let Some(name) = line
            .strip_prefix("---- ")
            .and_then(|s| s.strip_suffix(" stdout ----"))
        {
            let start = self.suites.last().copied().unwrap_or(0);
            self.capture = (start..self.tests.len()).find(|&i| {
                let case = &self.tests[i];
                case.name == name && case.status == TestOutcome::Failed
            });
        } else if let Some(index) = self.capture {
            let tail = self.tests[index].failure_tail.get_or_insert_default();
            append_tail(tail, line, FAILURE_LIMIT);
            append_tail(tail, "\n", FAILURE_LIMIT);
        } else if line.starts_with("running ")
            && (line.ends_with(" tests") || line.ends_with(" test"))
        {
            self.suites.push(self.tests.len());
        } else if let Some((name, result)) = line
            .strip_prefix("test ")
            .and_then(|s| s.rsplit_once(" ... "))
            .or_else(|| self.pending.as_deref().map(|name| (name, line)))
        {
            let status = match result {
                "ok" => TestOutcome::Passed,
                "FAILED" => TestOutcome::Failed,
                "TIMEOUT" | "timed out" => TestOutcome::TimedOut,
                _ if result.starts_with("ignored") => TestOutcome::Skipped,
                _ => {
                    // In serial --nocapture mode, the harness prints the name
                    // before running the test, then its status after stdout.
                    if self.serial_uncaptured && self.pending.is_none() {
                        self.pending = Some(name.into());
                    }
                    return;
                }
            };
            self.tests.push(TestCaseResult {
                binary_id: String::new(),
                name: name.into(),
                status,
                // Stable libtest does not publish per-case timings.
                duration_ms: 0,
                failure_tail: None,
            });
            self.pending = None;
        }
    }

    pub fn finish(mut self, binaries: &[String], docs: bool) -> Vec<TestCaseResult> {
        let fallback = if docs { "doctest" } else { "libtest" };
        let mut end = self.tests.len();
        for (idx, &start) in self.suites.iter().enumerate().rev() {
            let id = binaries.get(idx).map_or(fallback, String::as_str);
            for case in &mut self.tests[start..end] {
                case.binary_id = id.into();
            }
            end = start;
        }
        self.tests
    }
}

pub(super) fn binary_id(line: &str) -> Option<String> {
    let line = line.trim_start();
    if let Some(name) = line.strip_prefix("Doc-tests ") {
        return Some(format!("doctest:{name}"));
    }
    let (_, path) = line.strip_prefix("Running ")?.rsplit_once(" (")?;
    Some(
        Path::new(path.strip_suffix(')')?)
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncaptured_output_does_not_hide_failure_events() {
        let mut output = Nextest::default();
        for line in [
            "running 1 test",
            "test failing ... FAILED",
            r#"{"type":"test","event":"failed","name":"pkg$failing","stdout":"(stdout not captured)\n(stderr not captured)"#,
            r#""}"#,
        ] {
            output.uncaptured_line(line);
        }
        assert!(!output.malformed);
        assert_eq!(output.tests.len(), 1);
        assert_eq!(output.tests[0].status, TestOutcome::Failed);
        assert_eq!(output.tests[0].name, "failing");
    }

    #[test]
    fn parses_nextest_events_and_timeouts() {
        let mut output = Nextest::default();
        for line in [
            r#"{"type":"suite","event":"started","test_count":4}"#,
            r#"{"type":"test","event":"started","name":"pkg$pass"}"#,
            r#"{"type":"test","event":"ok","name":"pkg$pass","exec_time":0.012}"#,
            r#"{"type":"test","event":"ignored","name":"pkg$ignored"}"#,
            r#"{"type":"test","event":"failed","name":"pkg::integration$tests::fail","stdout":"panic!"}"#,
            r#"{"type":"test","event":"failed","name":"pkg$slow","reason":"time limit exceeded"}"#,
        ] {
            output.line(line);
        }
        assert!(!output.malformed);
        assert_eq!(output.tests.len(), 4);
        assert_eq!(output.tests[0].duration_ms, 12);
        assert_eq!(output.tests[1].status, TestOutcome::Skipped);
        assert_eq!(output.tests[2].binary_id, "pkg::integration");
        assert_eq!(output.tests[2].name, "tests::fail");
        assert_eq!(output.tests[2].status, TestOutcome::Failed);
        assert_eq!(output.tests[2].failure_tail.as_deref(), Some("panic!"));
        assert_eq!(output.tests[3].status, TestOutcome::TimedOut);
    }

    #[test]
    fn nextest_split_suite_accounts_for_missing_ignored_event_once() {
        let mut output = Nextest::default();
        for line in [
            r#"{"type":"suite","event":"started","test_count":3}"#,
            r#"{"type":"test","event":"started","name":"pkg$broken"}"#,
            r#"{"type":"test","event":"failed","name":"pkg$broken"}"#,
            r#"{"type":"test","event":"started","name":"pkg$ignored"}"#,
            r#"{"type":"suite","event":"failed","failed":1,"ignored":1}"#,
            r#"{"type":"suite","event":"started","test_count":3}"#,
            r#"{"type":"test","event":"ok","name":"pkg$other"}"#,
            r#"{"type":"suite","event":"ok","passed":1,"ignored":1}"#,
        ] {
            output.line(line);
        }
        let results = output.finish();
        assert_eq!(results.len(), 3);
        let skipped = results
            .iter()
            .find(|case| case.status == TestOutcome::Skipped)
            .unwrap();
        assert_eq!(skipped.name, "ignored");
        assert_eq!(skipped.binary_id, "pkg");
    }

    #[test]
    fn matches_suites_across_empty_binaries_and_isolates_failures() {
        let mut output = Libtest::default();
        for line in [
            "running 0 tests",
            "running 3 tests",
            "test one ... FAILED",
            "test two ... FAILED",
            "test three ... ignored, skipped",
            "failures:",
            "---- one stdout ----",
            "panic one",
            "---- two stdout ----",
            "panic two",
            "failures:",
            "    one",
            "    two",
        ] {
            output.line(line);
        }
        let tests = output.finish(&["empty".into(), "integration".into()], false);
        assert_eq!(tests[0].binary_id, "integration");
        assert_eq!(tests[0].failure_tail.as_deref(), Some("panic one\n"));
        assert_eq!(tests[1].failure_tail.as_deref(), Some("panic two\n"));
        assert_eq!(tests[2].status, TestOutcome::Skipped);
    }
}
