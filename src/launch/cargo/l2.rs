use crate::backends::{BackendError, L2ExecutionResult, L2RunRequest};
use crate::protocol::{
    BuildLogRecord, CheckCommand, Diagnostic, DiagnosticSeverity, DiagnosticStatus, SourceSpan,
    SuggestedFix,
};
use serde::Deserialize;
use tokio::sync::watch;

use crate::launch::cargo::CargoBackendConfig;
use crate::launch::cargo::lanes::Lease;
use crate::launch::cargo::process::{Job, Stage, build_error, cargo_command, lockfile_error};
use crate::launch::cargo::toolchain;

#[derive(Deserialize)]
#[serde(tag = "reason", rename_all = "kebab-case")]
enum CargoEvent {
    CompilerMessage {
        message: Message,
    },
    BuildFinished {
        success: bool,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Message {
    message: String,
    level: String,
    code: Option<Code>,
    #[serde(default)]
    spans: Vec<Span>,
    #[serde(default)]
    children: Vec<Message>,
}

#[derive(Deserialize)]
struct Code {
    code: String,
}

#[derive(Deserialize)]
struct Span {
    file_name: String,
    line_start: u32,
    column_start: u32,
    line_end: u32,
    column_end: u32,
    label: Option<String>,
    #[serde(default)]
    is_primary: bool,
    suggested_replacement: Option<String>,
}

impl Message {
    fn diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic {
            file: None,
            span: None,
            code: self.code.as_ref().map(|c| c.code.clone()),
            severity: match self.level.as_str() {
                "error" | "error: internal compiler error" | "fatal" => DiagnosticSeverity::Error,
                "warning" => DiagnosticSeverity::Warning,
                "help" => DiagnosticSeverity::Help,
                _ => DiagnosticSeverity::Note,
            },
            message: self.message.clone(),
            provisional: false,
            suggested_fixes: vec![],
            related_spans: vec![],
            semantic_context: None,
        };
        self.collect_spans(&mut diagnostic, true);
        diagnostic
    }

    fn collect_spans(&self, diagnostic: &mut Diagnostic, top_level: bool) {
        for s in &self.spans {
            let span = SourceSpan {
                file: s.file_name.clone(),
                line_start: s.line_start,
                col_start: s.column_start,
                line_end: s.line_end,
                col_end: s.column_end,
                label: s.label.clone(),
            };
            if let Some(replacement) = &s.suggested_replacement {
                diagnostic.suggested_fixes.push(SuggestedFix {
                    file: span.file.clone(),
                    line_start: span.line_start,
                    col_start: span.col_start,
                    line_end: span.line_end,
                    col_end: span.col_end,
                    replacement: replacement.clone(),
                    message: Some(self.message.clone()),
                });
            }
            if top_level && s.is_primary && diagnostic.span.is_none() {
                diagnostic.file = Some(span.file.clone());
                diagnostic.span = Some(span);
            } else if top_level || s.suggested_replacement.is_none() {
                diagnostic.related_spans.push(span);
            }
        }
        // rustc usually places suggestions in child help diagnostics.
        for child in &self.children {
            child.collect_spans(diagnostic, false);
        }
    }
}

#[derive(Default)]
struct CargoOutput {
    diagnostics: Vec<Diagnostic>,
    finished: Option<bool>,
    invalid_json: bool,
}

impl CargoOutput {
    fn line(&mut self, line: &str) {
        match serde_json::from_str::<CargoEvent>(line) {
            Ok(CargoEvent::CompilerMessage { message }) => {
                // --all-targets can report the same diagnostic for a target and its test build.
                let diagnostic = message.diagnostic();
                if !self.diagnostics.contains(&diagnostic) {
                    self.diagnostics.push(diagnostic);
                }
            }
            Ok(CargoEvent::BuildFinished { success }) => self.finished = Some(success),
            Ok(CargoEvent::Other) => {}
            Err(_) if line.trim_start().starts_with('{') => self.invalid_json = true,
            Err(_) => {}
        }
    }

    fn result(self, log: BuildLogRecord, locked: bool, duration_ms: u64) -> L2ExecutionResult {
        let (status, error) = if locked {
            (
                DiagnosticStatus::LockfileOutOfDate,
                Some(build_error(&log, true)),
            )
        } else if self
            .diagnostics
            .iter()
            .any(|d| d.severity == DiagnosticSeverity::Error)
        {
            (DiagnosticStatus::Failed, None)
        } else if log.exit_code == Some(0) && self.finished == Some(true) && !self.invalid_json {
            (DiagnosticStatus::Ok, None)
        } else {
            let mut info = build_error(&log, false);
            if log.exit_code == Some(0) {
                info.message = if self.finished != Some(true) {
                    "Cargo exited with code 0 without confirming build-finished { success: true }"
                } else {
                    "Cargo exited with code 0 but emitted invalid JSON"
                }
                .into();
            }
            (DiagnosticStatus::BuildError, Some(info))
        };
        L2ExecutionResult {
            status,
            diagnostics: self.diagnostics,
            build_error: error,
            log,
            duration_ms,
        }
    }
}

pub(crate) async fn run_l2(
    config: &CargoBackendConfig,
    mut req: L2RunRequest,
    cancel: watch::Receiver<bool>,
) -> Result<L2ExecutionResult, BackendError> {
    let stage = match req.spec.command {
        CheckCommand::Check => Stage::Check,
        CheckCommand::Clippy => Stage::Clippy,
        _ => {
            return Err(BackendError::Execution(
                "expected an L2 check or clippy spec".into(),
            ));
        }
    };
    // This CheckSpec marker represents a lint policy, not a replacement for
    // the client's rustflags. Clippy accepts lint arguments after Cargo's --.
    let flags = &mut req.spec.compiler_flags;
    if flags.iter().any(|flag| flag == "-Dwarnings") {
        flags.retain(|flag| flag != "-Dwarnings");
        let deny = ["-D".into(), "warnings".into()];
        if stage == Stage::Clippy {
            req.spec.extra_args.extend(deny);
        } else {
            flags.extend(deny);
            toolchain::append_rustflags(&mut req.env, flags);
            flags.clear();
        }
    }
    let mut job = Job::new(cancel, req.timeout_ms);
    let lease = Lease::acquire(config, &req.lane).await?;
    let mut cmd = cargo_command(stage, &req.spec, &req.env, req.jobs, &lease, false);
    if !req.spec.extra_args.is_empty() {
        cmd.arg("--").args(&req.spec.extra_args);
    }
    let mut output = CargoOutput::default();
    let mut locked = false;
    let log = job
        .run(
            &req.job_id,
            &mut cmd,
            |line| output.line(line),
            |line| locked |= lockfile_error(line),
        )
        .await?;
    Ok(output.result(log, locked, job.elapsed_ms()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(code: i32) -> BuildLogRecord {
        BuildLogRecord {
            job_id: "check-1".into(),
            command: "cargo check".into(),
            exit_code: Some(code),
            stdout_tail: String::new(),
            stderr_tail: "error: failed to run custom build command".into(),
        }
    }

    fn type_error() -> serde_json::Value {
        serde_json::json!({
            "reason": "compiler-message",
            "message": {
                "message": "wrong type", "level": "error", "code": {"code": "E0308"},
                "spans": [
                    {"file_name": "b.rs", "line_start": 1, "line_end": 2,
                     "column_start": 3, "column_end": 4, "label": "declared here"},
                    {"file_name": "a.rs", "line_start": 5, "line_end": 6,
                     "column_start": 7, "column_end": 8, "label": "expected u8", "is_primary": true}
                ],
                "children": [{
                    "level": "help", "message": "try this",
                    "spans": [{"file_name": "a.rs", "line_start": 5, "line_end": 6,
                               "column_start": 7, "column_end": 8, "is_primary": true,
                               "suggested_replacement": "42"}]
                }]
            }
        })
    }

    #[test]
    fn deduplicates_identical_diagnostics_across_targets() {
        let mut output = CargoOutput::default();
        let mut message = type_error();
        let line = message.to_string();
        output.line(&line);
        output.line(&line);
        assert_eq!(output.diagnostics.len(), 1);

        message["profile"] = serde_json::json!({"test": true});
        output.line(&message.to_string());
        assert_eq!(output.diagnostics.len(), 1);
    }

    #[test]
    fn preserves_distinct_spans_and_fixes_in_first_seen_order() {
        let message = type_error();
        let line = message.to_string();
        for (path, value) in [
            ("/spans/1/column_start", 6.into()),
            ("/spans/1/label", "expected u16".into()),
            ("/spans/0/label", "defined here".into()),
            ("/children/0/spans/0/suggested_replacement", "43".into()),
        ] {
            let mut other = message.clone();
            *other["message"].pointer_mut(path).unwrap() = value;
            let mut output = CargoOutput::default();
            output.line(&line);
            let first = output.diagnostics[0].clone();
            output.line(&other.to_string());
            output.line(&line);
            assert_eq!(output.diagnostics.len(), 2, "{path}");
            assert_eq!(output.diagnostics[0], first, "{path}");
        }
    }

    #[test]
    fn parses_secondary_spans_and_child_suggestions() {
        let mut output = CargoOutput::default();
        output.line(r#"{"reason":"compiler-artifact","target":{}}"#);
        output.line(&type_error().to_string());
        let result = output.result(log(101), false, 1);
        assert_eq!(result.status, DiagnosticStatus::Failed);
        assert!(result.build_error.is_none());
        let d = &result.diagnostics[0];
        assert_eq!(d.file.as_deref(), Some("a.rs"));
        assert_eq!(d.span.as_ref().unwrap().col_start, 7);
        assert_eq!(d.code.as_deref(), Some("E0308"));
        assert!(!d.provisional);
        assert_eq!(d.related_spans[0].file, "b.rs");
        assert_eq!(d.suggested_fixes[0].replacement, "42");
        assert_eq!(d.suggested_fixes[0].message.as_deref(), Some("try this"));
    }

    #[test]
    fn successful_finish_does_not_override_compiler_or_stream_errors() {
        let mut output = CargoOutput::default();
        output.line(
            r#"{"reason":"compiler-message","message":{"message":"bad type","level":"error"}}"#,
        );
        output.line(r#"{"reason":"build-finished","success":true}"#);
        let result = output.result(log(0), false, 1);
        assert_eq!(result.status, DiagnosticStatus::Failed);
        assert!(result.build_error.is_none());
        assert_eq!(result.diagnostics[0].message, "bad type");

        let mut output = CargoOutput::default();
        output.line(r#"{"reason":"compiler-message","m"#);
        output.line(r#"{"reason":"build-finished","success":true}"#);
        let result = output.result(log(0), false, 1);
        assert_eq!(result.status, DiagnosticStatus::BuildError);
        assert!(result.build_error.unwrap().message.contains("invalid JSON"));
    }

    #[test]
    fn failed_or_truncated_build_without_diagnostics_is_not_green() {
        for (line, code) in [
            ("", 0),
            (r#"{"reason":"compiler-artifact","target":{}}"#, 0),
            (r#"{"reason":"build-finished","success":false}"#, 0),
            (r#"{"reason":"build-finished","success":false}"#, 101),
            (r#"{"reason":"build-finished","success":true}"#, 101),
            (r#"{"reason":"compiler-message","m"#, 0),
            ("", 101),
        ] {
            let mut output = CargoOutput::default();
            output.line(line);
            let mut record = log(code);
            record.stdout_tail = "s".repeat(crate::launch::cargo::process::LOG_LIMIT);
            record
                .stderr_tail
                .push_str(&"\n   Compiling a dependency\n\n".repeat(100));
            record.stderr_tail.push_str(&"\u{1f980}".repeat(200));
            record
                .stderr_tail
                .push_str("\n\n  build.rs: missing input\n");
            let result = output.result(record.clone(), false, 9);
            assert_eq!(result.status, DiagnosticStatus::BuildError);
            assert_eq!(result.log, record);
            let info = result.build_error.unwrap();
            assert_eq!(info.exit_code, Some(code));
            assert_eq!(info.job_id, Some(result.log.job_id));
            if code == 0 {
                assert!(info.message.contains("build-finished { success: true }"));
            } else {
                assert!(
                    info.message
                        .starts_with("error: failed to run custom build")
                );
            }
            let tail = info.stderr_tail.unwrap();
            assert!(tail.len() <= 600);
            assert!(!tail.contains("\n\n"));
            assert!(tail.ends_with("build.rs: missing input"));
        }
    }

    #[test]
    fn compact_build_error_preserves_last_twelve_nonempty_lines() {
        let mut record = log(101);
        record.stderr_tail.push_str(&"\n\n  \ncause".repeat(14));
        let error = build_error(&record, false);
        assert_eq!(error.stderr_tail.unwrap(), ["cause"; 12].join("\n"));
    }

    #[test]
    fn detects_old_and_new_lockfile_errors() {
        for line in [
            "error: cannot update the lock file Cargo.lock because --locked was passed",
            "the lock file needs to be updated but --locked was passed to prevent this",
        ] {
            let result = CargoOutput::default().result(log(101), lockfile_error(line), 1);
            assert_eq!(result.status, DiagnosticStatus::LockfileOutOfDate);
        }
        assert!(!lockfile_error(
            "Blocking waiting for file lock on package cache"
        ));
    }
}
