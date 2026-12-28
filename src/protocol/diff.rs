//! Diagnostic deduplication, severity filtering, budgeting, and revision diffing.

use std::collections::HashSet;

use crate::protocol::types::{Diagnostic, DiagnosticSeverity};

fn diagnostic_key(
    d: &Diagnostic,
) -> (
    Option<&str>,
    Option<u32>,
    Option<&str>,
    DiagnosticSeverity,
    &str,
) {
    (
        d.file.as_deref(),
        d.span.as_ref().map(|s| s.line_start),
        d.code.as_deref(),
        d.severity,
        d.message.as_str(),
    )
}

/// Compute newly introduced and resolved diagnostics compared to a baseline revision.
pub fn diff_diagnostics(
    baseline: &[Diagnostic],
    current: &[Diagnostic],
) -> (Vec<Diagnostic>, usize) {
    let base_keys: HashSet<_> = baseline.iter().map(diagnostic_key).collect();
    let curr_keys: HashSet<_> = current.iter().map(diagnostic_key).collect();

    let added: Vec<Diagnostic> = current
        .iter()
        .filter(|d| !base_keys.contains(&diagnostic_key(d)))
        .cloned()
        .collect();
    let resolved = baseline
        .iter()
        .filter(|d| !curr_keys.contains(&diagnostic_key(d)))
        .count();

    (added, resolved)
}

/// Filter by minimum severity (errors first), sort deterministically, and apply a limit.
pub fn filter_and_budget_diagnostics(
    diagnostics: &[Diagnostic],
    min_severity: Option<DiagnosticSeverity>,
    limit: Option<usize>,
) -> (Vec<Diagnostic>, usize, bool) {
    let mut filtered: Vec<Diagnostic> = diagnostics
        .iter()
        .filter(|d| match min_severity {
            Some(max_ord) => d.severity <= max_ord,
            None => true,
        })
        .cloned()
        .collect();

    filtered.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| {
                a.span
                    .as_ref()
                    .map(|s| s.line_start)
                    .cmp(&b.span.as_ref().map(|s| s.line_start))
            })
            .then_with(|| a.message.cmp(&b.message))
    });

    let total = filtered.len();
    let mut truncated = false;
    if let Some(lim) = limit
        && filtered.len() > lim
    {
        filtered.truncate(lim);
        truncated = true;
    }

    (filtered, total, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::types::SourceSpan;

    fn diag(file: &str, line: u32, sev: DiagnosticSeverity, msg: &str) -> Diagnostic {
        Diagnostic {
            file: Some(file.into()),
            span: Some(SourceSpan {
                file: file.into(),
                line_start: line,
                col_start: 1,
                line_end: line,
                col_end: 5,
                label: None,
            }),
            code: Some("E0308".into()),
            severity: sev,
            message: msg.into(),
            provisional: false,
            suggested_fixes: vec![],
            related_spans: vec![],
            semantic_context: None,
        }
    }

    #[test]
    fn diff_and_budget_prioritize_errors() {
        let base = vec![
            diag("a.rs", 10, DiagnosticSeverity::Warning, "unused var"),
            diag("b.rs", 20, DiagnosticSeverity::Error, "old error"),
        ];
        let curr = vec![
            diag("a.rs", 10, DiagnosticSeverity::Warning, "unused var"),
            diag("c.rs", 30, DiagnosticSeverity::Error, "new error"),
            diag("d.rs", 40, DiagnosticSeverity::Warning, "new warn"),
        ];

        let (added, resolved) = diff_diagnostics(&base, &curr);
        assert_eq!(resolved, 1);
        assert_eq!(added.len(), 2);

        let (budgeted, total, truncated) = filter_and_budget_diagnostics(&added, None, Some(1));
        assert_eq!(total, 2);
        assert!(truncated);
        assert_eq!(budgeted[0].severity, DiagnosticSeverity::Error);
        assert_eq!(budgeted[0].message, "new error");
    }
}
