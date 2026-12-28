//! Agent JSON projections and optional human summaries of validated RPC results.
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::fmt::Write;

use crate::protocol::*;
use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::cli::client;

mod docs;
#[cfg(test)]
mod tests;

/// The daemon protocol stays unchanged. Only project known methods, and decode
/// their required fields rather than defaulting a missing verdict to success.
pub fn compact(method: &str, result: Value) -> Result<Value> {
    Ok(match method {
        "diagnostics.get" => diagnostics(serde_json::from_value(result)?),
        "tests.run" => {
            let ok = client::tests_succeeded(&result);
            test_run(serde_json::from_value(result)?, ok)
        }
        "verify.discover" => {
            let r: VerifyDiscoverResponse = serde_json::from_value(result)?;
            let harnesses: Vec<_> = r
                .harnesses
                .into_iter()
                .map(|h| {
                    json!({
                        "kind":h.kind, "package":h.package, "name":h.name,
                        "at":format!("{}:{}", h.file, h.line)
                    })
                })
                .collect();
            json!({
                "rev":r.revision_id, "harnesses":harnesses,
                "miri":r.miri_candidate_packages, "ffi_excluded":r.ffi_excluded_packages
            })
        }
        "verify.run" => verify_run(serde_json::from_value(result)?),
        "docs.capabilities" => docs::capabilities(serde_json::from_value(result)?),
        "docs.crates" => docs::crates(serde_json::from_value(result)?),
        "docs.item" => docs::item(serde_json::from_value(result)?),
        "docs.items" => docs::items(serde_json::from_value(result)?),
        "docs.search" => docs::search(serde_json::from_value(result)?),
        "context.batch" => {
            let r: ContextBatchResponse = serde_json::from_value(result)?;
            let results = r
                .results
                .into_iter()
                .map(compact_entry)
                .collect::<Result<Vec<_>>>()?;
            json!({"rev":r.revision_id, "results":results})
        }
        "context.outline" => {
            let r: ContextOutlineResponse = serde_json::from_value(result)?;
            let items: Vec<_> = r
                .items
                .into_iter()
                .map(|s| {
                    let mut item = format!("{} {} @{}:{}", s.kind, s.name, s.line, s.col);
                    if let Some(detail) = s.detail.filter(|d| !d.is_empty()) {
                        item.push_str(&format!(" ({detail})"));
                    }
                    item
                })
                .collect();
            json!({"rev":r.revision_id, "items":items})
        }
        "context.search_api" => {
            let r: ContextSearchApiResponse = serde_json::from_value(result)?;
            let matches: Vec<_> = r.matches.iter().map(symbol_summary).collect();
            json!({"rev":r.revision_id, "matches":matches})
        }
        "context.symbol" => {
            let r: ContextSymbolResponse = serde_json::from_value(result)?;
            let out = sparse(json!({
                "rev":r.revision_id, "sig":r.signature, "callers":r.callers_count,
                "def":r.definition.as_ref().map(location),
                "docs":r.docs.map(|docs| docs.trim().chars().take(300).collect::<String>())
            }));
            with_resolved(out, r.resolved)
        }
        "context.references" | "context.implementations" => {
            let r: ContextLocationsResponse = serde_json::from_value(result)?;
            let locs: Vec<_> = r
                .locations
                .into_iter()
                .map(|loc| {
                    let mut at = location(&loc);
                    if let Some(preview) = loc.preview.filter(|p| !p.is_empty()) {
                        at.push_str(" | ");
                        at.push_str(&preview);
                    }
                    at
                })
                .collect();
            let mut out = json!({"rev":r.revision_id, "locs":locs});
            if r.truncated {
                out["truncated"] = json!(true);
            }
            with_resolved(out, r.resolved)
        }
        "context.expand_macro" => {
            let r: ContextExpandMacroResponse = serde_json::from_value(result)?;
            let out = sparse(json!({"rev":r.revision_id, "name":r.name, "code":r.expanded}));
            with_resolved(out, r.resolved)
        }
        "context.rename" => {
            let r: ContextRenameResponse = serde_json::from_value(result)?;
            let edits: Vec<_> = r.edits.iter().map(rename_edit).collect();
            let out = json!({
                "rev":r.revision_id, "applied":r.applied, "old":r.old_name,
                "new":r.new_name, "files":r.files_changed, "edits":edits
            });
            with_resolved(out, r.resolved)
        }
        "effects.inspect" => {
            let r: EffectsInspectResponse = serde_json::from_value(result)?;
            let sources: Vec<_> = r
                .sources
                .into_iter()
                .map(|s| format!("{} @{}: {}", s.tag, s.location, s.reason))
                .collect();
            json!({
                "rev":r.revision_id, "target":r.target, "effects":r.effects,
                "unsafe":r.direct_unsafe, "flags":r.completeness_flags, "sources":sources
            })
        }
        _ => result,
    })
}

fn symbol_summary(s: &SymbolItem) -> String {
    format!("{} {} {}:{}:{}", s.kind, s.name, s.file, s.line, s.col)
}

// Only recurse into read-only, non-batch projections.
fn method_for_kind(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "outline" => "context.outline",
        "search_api" => "context.search_api",
        "symbol" => "context.symbol",
        "references" => "context.references",
        "implementations" => "context.implementations",
        "expand_macro" => "context.expand_macro",
        "effects" => "effects.inspect",
        _ => bail!("invalid batch result kind: {kind}"),
    })
}

fn compact_entry(entry: ContextBatchEntry) -> Result<Value> {
    if !entry.ok {
        let candidates: Vec<_> = entry.candidates.iter().map(symbol_summary).collect();
        return Ok(sparse(json!({
            "kind":entry.kind, "target":entry.target, "ok":false,
            "error":entry.error, "candidates":candidates
        })));
    }
    let method = method_for_kind(&entry.kind)?;
    let mut out = compact(method, entry.result.context("missing batch result")?)?;
    out.as_object_mut()
        .context("expected batch result object")?
        .remove("rev");
    out["kind"] = Value::String(entry.kind);
    if let Some(target) = entry.target {
        out["target"] = Value::String(target);
    }
    out["ok"] = Value::Bool(true);
    Ok(out)
}

fn pretty_batch(text: &mut String, r: ContextBatchResponse) -> Result<()> {
    let total = r.results.len();
    let ok = r.results.iter().filter(|entry| entry.ok).count();
    writeln!(text, "Batch @ {} ({ok}/{total} ok)", r.revision_id)?;
    for (i, entry) in r.results.into_iter().enumerate() {
        write!(text, "\n[{}/{total}] {}", i + 1, entry.kind)?;
        if let Some(target) = entry.target {
            write!(text, " {target}")?;
        }
        writeln!(text)?;
        if entry.ok {
            let method = method_for_kind(&entry.kind)?;
            let result = entry.result.context("missing batch result")?;
            writeln!(text, "{}", pretty(method, result)?)?;
        } else {
            writeln!(
                text,
                "ERROR: {}",
                entry.error.as_deref().unwrap_or("lookup failed")
            )?;
            for candidate in entry.candidates {
                writeln!(text, "  - {}", symbol_summary(&candidate))?;
            }
        }
    }
    Ok(())
}

fn location(loc: &LocationItem) -> String {
    format!("{}:{}:{}", loc.file, loc.line, loc.col)
}

fn with_resolved(mut out: Value, resolved: Option<LocationItem>) -> Value {
    if let Some(loc) = resolved {
        out["at"] = Value::String(location(&loc));
    }
    out
}

fn pretty_resolved(text: &mut String, resolved: Option<LocationItem>) -> std::fmt::Result {
    if let Some(loc) = resolved {
        writeln!(text, "Resolved: {}", location(&loc))?;
    }
    Ok(())
}

fn rename_edit(edit: &TextEditItem) -> String {
    format!(
        "{}:{}:{}-{}:{} => {:?}",
        edit.file, edit.line_start, edit.col_start, edit.line_end, edit.col_end, edit.new_text
    )
}

/// Omit optional fields only. Keep false and zero, including empty diffs.
fn sparse(mut object: Value) -> Value {
    if let Some(fields) = object.as_object_mut() {
        fields.retain(|_, value| match value {
            Value::Null => false,
            Value::String(s) => !s.is_empty(),
            Value::Array(v) => !v.is_empty(),
            Value::Object(m) => !m.is_empty(),
            _ => true,
        });
    }
    object
}

fn fix_range(f: &SuggestedFix) -> String {
    format!(
        "{}:{}:{}-{}:{}",
        f.file, f.line_start, f.col_start, f.line_end, f.col_end
    )
}

fn diagnostic(d: Diagnostic) -> Value {
    let at = d
        .span
        .as_ref()
        .map(|s| format!("{}:{}:{}", s.file, s.line_start, s.col_start))
        .or(d.file);
    let primary = d.span.as_ref().and_then(|s| s.label.as_deref());
    let label = primary.filter(|&label| label != d.message);
    let primary_label = primary.map(str::trim);
    let sev = match d.severity {
        DiagnosticSeverity::Error => "err",
        DiagnosticSeverity::Warning => "warn",
        DiagnosticSeverity::Note => "note",
        DiagnosticSeverity::Help => "help",
    };
    let mut seen = HashSet::new();
    let mut rel = Vec::new();
    for s in &d.related_spans {
        let label = s
            .label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != d.message && Some(*l) != primary_label);
        // Compare full labels before shortening them. Unlabeled spans identify only a line.
        let key = (&s.file, s.line_start, label.map(|l| (s.col_start, l)));
        if seen.insert(key) {
            rel.push(match label {
                Some(l) => format!(
                    "{}:{}:{} | {}",
                    s.file,
                    s.line_start,
                    s.col_start,
                    excerpt(l, 160)
                ),
                None => format!("{}:{}", s.file, s.line_start),
            });
        }
    }
    let ctx = d.semantic_context.map(|c| {
        sparse(json!({
            "sym":c.enclosing_symbol, "types":c.involved_types, "sigs":c.conflicting_signatures,
            "await":c.await_points, "callers":c.callers_count
        }))
    });
    let mut item = sparse(json!({
        "at":at, "sev":sev, "code":d.code, "msg":d.message, "label":label, "rel":rel, "ctx":ctx
    }));
    if d.provisional {
        item["provisional"] = json!(true);
    }
    if let Some(fix) = d.suggested_fixes.iter().find(|f| !f.replacement.is_empty())
        && d.span.as_ref().is_none_or(|s| {
            s.file != fix.file
                || s.line_start != fix.line_start
                || s.col_start != fix.col_start
                || s.line_end != fix.line_end
                || s.col_end != fix.col_end
        })
    {
        item["fix_at"] = Value::String(fix_range(fix));
    }
    match d.suggested_fixes.as_slice() {
        [] => {}
        [fix] if !fix.replacement.is_empty() => item["fix"] = json!(fix.replacement),
        fixes => {
            // Preserve locations for multi-part changes and empty replacements (deletions).
            let edits: Vec<_> = fixes
                .iter()
                .map(|f| format!("{} => {:?}", fix_range(f), f.replacement))
                .collect();
            item["fix"] = json!(edits.join("; "));
        }
    }
    item
}

fn diagnostics(r: DiagnosticsGetResponse) -> Value {
    let s = r.summary;
    let mut out = json!({
        "rev":r.current_revision, "status":r.status, "level":r.source, "auth":r.authoritative,
        "scope":r.scope,
        "added":s.added_since_diff, "resolved":s.resolved_since_diff
    });
    if r.from_cache || r.status == DiagnosticStatus::Ok {
        out["cached"] = json!(r.from_cache);
    }
    if r.build_error.is_none() || s.errors != 0 {
        out["errors"] = json!(s.errors);
    }
    if r.build_error.is_none() || s.warnings != 0 {
        out["warnings"] = json!(s.warnings);
    }
    if r.requested_revision != r.current_revision {
        out["req_rev"] = json!(r.requested_revision);
    }
    match r.completeness {
        Completeness::Workspace => {}
        Completeness::PartialPackage => out["comp"] = json!("pkg"),
        Completeness::FileOnly => out["comp"] = json!("file"),
    }
    if s.truncated {
        out["truncated"] = json!(true);
        out["total"] = json!(s.total_before_limit);
    }
    if let Some(error) = r.build_error {
        build_error(&mut out, error, r.job_id);
    } else {
        if matches!(
            r.status,
            DiagnosticStatus::Timeout | DiagnosticStatus::BuildError | DiagnosticStatus::Superseded
        ) {
            out["job"] = json!(r.job_id);
        }
        if r.diagnostics.is_empty() {
            return sparse(out);
        }
        // Keep counts from the full result, not from a filtered or deduplicated view.
        let mut boilerplate = HashSet::new();
        let mut indices = HashMap::<Value, usize>::new();
        let mut diags = Vec::<Value>::new();
        for d in r.diagnostics {
            if d.severity == DiagnosticSeverity::Error
                && let Some(code) = &d.code
            {
                // This boilerplate rustc note adds nothing to an already
                // visible error code. Keep notes with spans, fixes or context.
                let msg =
                    format!("For more information about this error, try `rustc --explain {code}`.");
                boilerplate.insert(json!({"sev":"note", "msg":msg}));
            }
            let item = diagnostic(d);
            if item["sev"] == "note" && boilerplate.contains(&item) {
                continue;
            }
            match indices.entry(item) {
                Entry::Vacant(entry) => {
                    let idx = diags.len();
                    diags.push(entry.key().clone());
                    entry.insert(idx);
                }
                Entry::Occupied(entry) => {
                    let diag = &mut diags[*entry.get()];
                    let count = diag["n"].as_u64().unwrap_or(1) + 1;
                    diag["n"] = json!(count);
                }
            }
        }
        out["diags"] = Value::Array(diags);
    }
    sparse(out)
}

/// Keep the error headline and final cause even when a long path separates them.
fn excerpt(text: &str, limit: usize) -> String {
    let len = text.chars().count();
    if len <= limit {
        return text.to_owned();
    }
    let front = limit / 2;
    text.chars()
        .take(front)
        .chain(['…'])
        .chain(text.chars().skip(len - limit + front + 1))
        .collect()
}

fn log_lines(text: &str) -> impl DoubleEndedIterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("note: run with `RUST_BACKTRACE="))
}

fn build_summary(error: &BuildErrorInfo) -> String {
    let message = error.message.trim();
    if error.kind == "lockfile_out_of_date" {
        // Preserve the actual policy and avoid repeating Cargo's suggestion
        // to bypass it. A lockfile change needs an explicit decision.
        return ["--locked", "--frozen"]
            .into_iter()
            .find(|flag| message.contains(flag))
            .map_or_else(
                || excerpt(message, 140),
                |flag| format!("Cargo.lock needs an update ({flag})"),
            );
    }
    let mut lines: Vec<_> = log_lines(error.stderr_tail.as_deref().unwrap_or_default())
        .rev()
        .filter(|&line| {
            line != message
                && !matches!(line, "Caused by:" | "--- stderr" | "--- stdout")
                && !line.starts_with("process didn't exit successfully:")
                && !line.starts_with("Blocking ")
                && !line.starts_with("Compiling ")
                && !line.starts_with("Checking ")
        })
        .take(4)
        .collect();
    lines.reverse();
    let mut summary = excerpt(message, 140);
    if let Some(package) = message.strip_prefix("error: failed to run custom build command for ")
        && let Some((name, _)) = package.split_once(" (")
    {
        summary = format!("build script failed for {}", name.trim_matches('`'));
    }
    for line in lines {
        summary.push('\n');
        summary.push_str(line);
    }
    summary
}

fn build_error(out: &mut Value, error: BuildErrorInfo, job: Option<JobId>) {
    let mut summary = build_summary(&error);
    if summary.trim().is_empty() {
        summary = error.kind;
    }
    if let Some(id) = job.or(error.job_id) {
        out["job"] = json!(id);
        summary.push_str(&format!("\nerythro logs --job-id {id}"));
    }
    out["err"] = json!(excerpt(summary.trim(), 350));
}

fn test_run(r: TestsRunResponse, ok: bool) -> Value {
    let s = r.summary;
    let fallback = match r.fallback_reason.as_deref() {
        Some("cargo-nextest not found on PATH") => Some("no nextest"),
        reason => reason,
    };
    let mut out = json!({
        "rev":r.revision_id, "ok":ok, "complete":r.complete,
        "passed":s.passed, "failed":s.failed, "ms":s.duration_ms,
        "sel":r.selection_reason.filter(|s| s != "workspace"), "fallback":fallback
    });
    if r.no_matches {
        out["no_matches"] = json!(true);
    }
    if s.timed_out != 0 {
        out["timed_out"] = json!(s.timed_out);
    }
    if s.skipped != 0 {
        out["skipped"] = json!(s.skipped);
    }
    if let Some(error) = r.build_error {
        out["status"] = json!(error.kind);
        build_error(&mut out, error, r.job_id);
    }
    let mut doctests = false;
    let mut doc_passed = false;
    let mut failures = Vec::new();
    for case in r.tests {
        if case.binary_id == "doctest" || case.binary_id.starts_with("doctest:") {
            doctests = true;
            doc_passed |= case.status == TestOutcome::Passed;
        }
        if matches!(case.status, TestOutcome::Failed | TestOutcome::TimedOut) {
            let mut failure = json!({"test":case.name, "bin":case.binary_id});
            if case.status == TestOutcome::TimedOut {
                failure["timed_out"] = json!(true);
            }
            if let Some(tail) = case.failure_tail {
                let tail = log_lines(&tail).collect::<Vec<_>>().join("\n");
                failure["tail"] = json!(excerpt(&tail, 350));
            }
            failures.push(sparse(failure));
        }
    }
    if doctests {
        out["doctests"] = json!(true);
        // A skipped-only doctest suite must not certify an explicit doc check.
        if !doc_passed {
            out["doc_passed"] = json!(false);
        }
    } else if s.doc_count == Some(0) {
        out["doc_count"] = json!(0);
    }
    out["failures"] = Value::Array(failures);
    sparse(out)
}

fn verify_run(r: VerifyRunResponse) -> Value {
    const MAX_FINDINGS: usize = 10;
    let s = r.summary;
    let omitted = r.findings.len().saturating_sub(MAX_FINDINGS);
    let findings: Vec<_> = r
        .findings
        .into_iter()
        .take(MAX_FINDINGS)
        .map(|f| {
            sparse(json!({
                "kind":f.kind, "at":f.location, "msg":excerpt(&f.summary, 240),
                "counterexample":f.counterexample.map(|input| excerpt(&input, 350)),
                "seed":f.seed
            }))
        })
        .collect();
    let mut out = json!({
        "rev":r.revision_id, "kind":r.kind, "tool":r.tool, "status":r.status,
        "checked":s.checked, "passed":s.passed, "failed":s.failed, "ms":s.duration_ms,
        "skipped":(s.skipped > 0).then_some(s.skipped), "findings":findings,
        "omitted_findings":(omitted > 0).then_some(omitted), "install_hint":r.install_hint
    });
    if let Some(error) = r.build_error {
        build_error(&mut out, error, r.job_id);
    } else if r.status != VerifyStatus::Passed {
        out["job"] = json!(r.job_id);
    }
    sparse(out)
}

pub fn progress_summary(p: &SemanticProgress) -> String {
    let mut detail = String::new();
    let mut append = |separator: &str, part: &str| {
        if part.trim().is_empty() {
            return;
        }
        if !detail.is_empty() {
            detail.push_str(separator);
        }
        detail.push_str(part.trim());
    };
    if let Some(stage) = &p.stage {
        append("", stage);
    }
    if let Some(percentage) = p.percentage {
        append(" ", &format!("{percentage}%"));
    }
    if let Some(health) = p.health.as_deref().filter(|s| *s != "ok") {
        append(", ", health);
    }
    if let Some(message) = &p.message {
        let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
        append(": ", &excerpt(&message, 160));
    }
    append(", ", &format!("{:.1}s", p.elapsed_ms as f64 / 1000.0));
    detail
}

fn semantic_summary(state: SemanticState, progress: Option<SemanticProgress>) -> String {
    match progress {
        Some(p) => format!("{state:?} ({})", progress_summary(&p)),
        None => format!("{state:?}"),
    }
}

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
                "{} @ {}: trusted={}, semantic={}",
                r.root.display(),
                r.revision_id,
                r.trusted,
                semantic_summary(r.semantic_state, r.semantic_progress)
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
                "{} @ {}: trusted={}, semantic={}",
                r.root.display(),
                r.revision_id,
                r.trusted,
                semantic_summary(r.semantic_state, r.semantic_progress)
            )?;
            writeln!(
                text,
                "Daemon tree memory {} MiB, disk {} MiB, {} active jobs: {}",
                r.total_pss_mb,
                r.disk_mb,
                r.active_jobs.len(),
                r.active_jobs.join(", ")
            )?;
            if let Some(warning) = r.version_warning {
                writeln!(text, "Warning: {warning}")?;
            }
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
            if r.no_matches {
                writeln!(text, "No tests matched filter")?;
            }
            if r.summary.doc_count == Some(0) {
                writeln!(text, "Doctests: 0 observed")?;
            }
            if let Some(selection) = r.selection_reason {
                writeln!(text, "Selection: {selection}")?;
            }
            if let Some(reason) = r.fallback_reason {
                writeln!(text, "Fallback: {reason}")?;
            }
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
        "verify.discover" => {
            let r: VerifyDiscoverResponse = serde_json::from_value(result)?;
            writeln!(text, "{} harnesses @ {}", r.harnesses.len(), r.revision_id)?;
            for h in r.harnesses {
                writeln!(
                    text,
                    "{}:{}: {:?} {} ({})",
                    h.file, h.line, h.kind, h.name, h.package
                )?;
            }
            writeln!(
                text,
                "Miri candidates: {}",
                r.miri_candidate_packages.join(", ")
            )?;
            writeln!(
                text,
                "Excluded for FFI: {}",
                r.ffi_excluded_packages.join(", ")
            )?;
        }
        "verify.run" => {
            let r: VerifyRunResponse = serde_json::from_value(result)?;
            let s = r.summary;
            let tool = if r.tool.is_empty() {
                format!("{:?}", r.kind)
            } else {
                r.tool
            };
            writeln!(
                text,
                "{tool} @ {}: {:?} ({} checked, {} passed, {} failed, {} skipped, {} ms)",
                r.revision_id, r.status, s.checked, s.passed, s.failed, s.skipped, s.duration_ms
            )?;
            for f in r.findings {
                if let Some(at) = f.location {
                    write!(text, "{at}: ")?;
                }
                writeln!(text, "{}: {}", f.kind, f.summary)?;
                if let Some(input) = f.counterexample {
                    writeln!(text, "  Counterexample: {input}")?;
                }
                if let Some(seed) = f.seed {
                    writeln!(text, "  Seed: {seed}")?;
                }
            }
            if let Some(error) = &r.build_error {
                writeln!(text, "{}", build_summary(error))?;
            }
            if let Some(hint) = r.install_hint {
                writeln!(text, "Install: {hint}")?;
            }
            if let Some(job) = r.job_id.or_else(|| r.build_error.and_then(|e| e.job_id)) {
                writeln!(text, "erythro logs --job-id {job}")?;
            }
        }
        "docs.capabilities" => {
            docs::pretty_capabilities(&mut text, serde_json::from_value(result)?)?
        }
        "docs.crates" => docs::pretty_crates(&mut text, serde_json::from_value(result)?)?,
        "docs.item" => docs::pretty_item(&mut text, serde_json::from_value(result)?)?,
        "docs.items" => docs::pretty_items(&mut text, serde_json::from_value(result)?)?,
        "docs.search" => docs::pretty_search(&mut text, serde_json::from_value(result)?)?,
        "build.logs" => {
            let r: BuildLogsResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "{}: {}\n{}\n{}",
                r.job_id, r.command, r.stdout_tail, r.stderr_tail
            )?;
        }
        "context.batch" => pretty_batch(&mut text, serde_json::from_value(result)?)?,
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
            pretty_resolved(&mut text, r.resolved)?;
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
            if r.truncated {
                writeln!(text, "(truncated; pass --limit N for more)")?;
            }
        }
        "context.expand_macro" => {
            let r: ContextExpandMacroResponse = serde_json::from_value(result)?;
            pretty_resolved(&mut text, r.resolved)?;
            text.push_str(r.expanded.as_deref().unwrap_or("No expansion available"));
            return Ok(text);
        }
        "context.rename" => {
            let r: ContextRenameResponse = serde_json::from_value(result)?;
            pretty_resolved(&mut text, r.resolved)?;
            let status = if r.applied { "Applied" } else { "Dry run" };
            writeln!(
                text,
                "{status}: {} → {} @ {} · edits: {}, files: {}",
                r.old_name.as_deref().unwrap_or("<symbol>"),
                r.new_name,
                r.revision_id,
                r.edits.len(),
                r.files_changed
            )?;
            for edit in &r.edits {
                writeln!(text, "  {}", rename_edit(edit))?;
            }
            if !r.applied && !r.edits.is_empty() {
                writeln!(text, "Use --apply to write these changes.")?;
            }
        }
        "context.symbol" => {
            let r: ContextSymbolResponse = serde_json::from_value(result)?;
            pretty_resolved(&mut text, r.resolved)?;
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
        "effects.inspect" => {
            let r: EffectsInspectResponse = serde_json::from_value(result)?;
            writeln!(
                text,
                "{} @ {} (best effort): {:?}",
                r.target, r.revision_id, r.effects
            )?;
            writeln!(
                text,
                "Direct unsafe: {}; flags: {:?}",
                r.direct_unsafe, r.completeness_flags
            )?;
            for s in r.sources {
                writeln!(text, "{} @{}: {}", s.tag, s.location, s.reason)?;
            }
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
