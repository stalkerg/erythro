//! Optional human summaries. The default JSON path never drops response fields.
use std::fmt::Write;

use anyhow::Result;
use erythro_protocol::*;
use serde_json::Value;

pub fn pretty(method: &str, result: Value) -> Result<String> {
    let mut text = String::new();
    match method {
        "workspace.trust" => {
            let r: WorkspaceTrustResponse = serde_json::from_value(result)?;
            write!(text, "{}: trusted={}", r.root.display(), r.trusted)?;
        }
        "workspace.overview" => {
            let r: WorkspaceOverviewResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "{} @ {}: trusted={}, semantic={:?}",
                r.root.display(),
                r.revision_id,
                r.trusted,
                r.semantic_state
            )?;
            writeln!(text, "{}", r.toolchain_identity.rustc_version)?;
            for package in r.crates {
                writeln!(
                    text,
                    "{} {}: {}",
                    package.name, package.version, package.manifest_path
                )?;
            }
        }
        "workspace.status" => {
            let r: WorkspaceStatusResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "{} @ {}: trusted={}, semantic={:?}",
                r.root.display(),
                r.revision_id,
                r.trusted,
                r.semantic_state
            )?;
            writeln!(
                text,
                "PSS {} MiB, disk {} MiB, {} active jobs: {}",
                r.total_pss_mb,
                r.disk_mb,
                r.active_jobs.len(),
                r.active_jobs.join(", ")
            )?;
        }
        "diagnostics.get" => {
            let r: DiagnosticsGetResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "{:?} {:?} ({}; {} @ {}): {} errors, {} warnings",
                r.source,
                r.status,
                if r.authoritative {
                    "authoritative"
                } else {
                    "provisional"
                },
                r.scope,
                r.current_revision,
                r.summary.errors,
                r.summary.warnings
            )?;
            for d in r.diagnostics {
                if let Some(s) = d.span {
                    write!(text, "{}:{}:{}: ", s.file, s.line_start, s.col_start)?;
                }
                writeln!(
                    text,
                    "{:?} {}: {}",
                    d.severity,
                    d.code.unwrap_or_default(),
                    d.message
                )?;
            }
            if let Some(error) = r.build_error {
                writeln!(text, "{}", error.message)?;
            }
        }
        "tests.run" => {
            let r: TestsRunResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "{} @ {} (complete: {}): {} passed, {} failed, {} timed out, {} skipped",
                r.backend,
                r.revision_id,
                r.complete,
                r.summary.passed,
                r.summary.failed,
                r.summary.timed_out,
                r.summary.skipped
            )?;
            for case in r.tests {
                if matches!(case.status, TestOutcome::Failed | TestOutcome::TimedOut) {
                    writeln!(
                        text,
                        "{} {}: {:?}\n{}",
                        case.binary_id,
                        case.name,
                        case.status,
                        case.failure_tail.unwrap_or_default()
                    )?;
                }
            }
            if let Some(error) = r.build_error {
                writeln!(text, "{}", error.message)?;
            }
        }
        "build.logs" => {
            let r: BuildLogsResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "{}: {}\n{}\n{}",
                r.job_id, r.command, r.stdout_tail, r.stderr_tail
            )?;
        }
        "context.outline" | "context.search_api" => {
            let items = if method == "context.outline" {
                serde_json::from_value::<ContextOutlineResponse>(result)?.items
            } else {
                serde_json::from_value::<ContextSearchApiResponse>(result)?.matches
            };
            for item in items {
                writeln!(
                    text,
                    "{}:{}:{}: {} {} {}",
                    item.file,
                    item.line,
                    item.col,
                    item.kind,
                    item.name,
                    item.detail.unwrap_or_default()
                )?;
            }
        }
        "context.references" | "context.implementations" => {
            let r: ContextLocationsResponse = serde_json::from_value(result)?;
            for loc in r.locations {
                writeln!(
                    text,
                    "{}:{}:{}: {}",
                    loc.file,
                    loc.line,
                    loc.col,
                    loc.preview.unwrap_or_default()
                )?;
            }
        }
        "context.expand_macro" => {
            let r: ContextExpandMacroResponse = serde_json::from_value(result)?;
            return Ok(r
                .expanded
                .unwrap_or_else(|| "No expansion available".into()));
        }
        "context.symbol" => {
            let r: ContextSymbolResponse = serde_json::from_value(result)?;
            if let Some(def) = r.definition {
                writeln!(text, "{}:{}:{}", def.file, def.line, def.col)?;
            }
            writeln!(
                text,
                "{} ({} callers)\n{}",
                r.signature.unwrap_or_default(),
                r.callers_count,
                r.docs.unwrap_or_default()
            )?;
        }
        "job.cancel" => {
            let r: JobCancelResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "Cancelled {} jobs: {}",
                r.cancelled.len(),
                r.cancelled.join(", ")
            )?;
        }
        "daemon.ping" => writeln!(text, "Daemon running (PID {})", result["pid"])?,
        "daemon.shutdown" => writeln!(text, "Daemon shutdown requested")?,
        _ => return Ok(serde_json::to_string_pretty(&result)?),
    }
    Ok(text.trim_end().to_owned())
}
