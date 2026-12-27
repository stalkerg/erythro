use std::path::Path;

use erythro_protocol::{TestCaseResult, TestOutcome};
use serde::Deserialize;

use crate::process::append_tail;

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
}

#[derive(Default)]
pub(super) struct Nextest {
    pub tests: Vec<TestCaseResult>,
    pub started: bool,
    pub malformed: bool,
}

impl Nextest {
    pub fn line(&mut self, line: &str) {
        if line.is_empty() {
            return;
        }
        let Ok(event) = serde_json::from_str::<Event>(line) else {
            self.malformed = true;
            return;
        };
        self.started = true;
        if event.kind != "test" || event.event == "started" {
            return;
        }
        let status = match event.event.as_str() {
            "ok" => TestOutcome::Passed,
            "ignored" | "skipped" => TestOutcome::Skipped,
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
        let Some(name) = event.name else {
            self.malformed = true;
            return;
        };
        // nextest encodes the binary and the libtest name as "crate::target$name".
        let (binary_id, name) = name.split_once('$').unwrap_or(("nextest", &name));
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
}

/// Cargo writes executable names to stderr and libtest writes results to
/// stdout. Match suites by ordinal after both streams drain, not by arrival time.
#[derive(Default)]
pub(super) struct Libtest {
    tests: Vec<TestCaseResult>,
    suites: Vec<usize>,
    capture: Option<usize>,
}

impl Libtest {
    pub fn line(&mut self, line: &str) {
        if line == "failures:" || line.starts_with("test result:") {
            self.capture = None;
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
        {
            let status = match result {
                "ok" => TestOutcome::Passed,
                "FAILED" => TestOutcome::Failed,
                "TIMEOUT" | "timed out" => TestOutcome::TimedOut,
                _ if result.starts_with("ignored") => TestOutcome::Skipped,
                _ => return,
            };
            self.tests.push(TestCaseResult {
                binary_id: String::new(),
                name: name.into(),
                status,
                // Stable libtest does not publish per-case timings.
                duration_ms: 0,
                failure_tail: None,
            });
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
