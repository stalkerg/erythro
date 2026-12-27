//! Best-effort context for authoritative compiler errors. No worker startup here.

use std::path::Path;
use std::time::Duration;

use erythro_protocol::{
    Diagnostic, DiagnosticSemanticContext, DiagnosticSeverity, SemanticState, SourceSpan,
};
use tokio::time::{Instant, timeout, timeout_at};

use crate::source::{Document, Documents, Item, Point, params, tokens};
use crate::{LspWorker, find_references, mapping, uri::file_uri};

const BUDGET: Duration = Duration::from_millis(200);
const PROBE: Duration = Duration::from_millis(25);

fn not_send(d: &Diagnostic) -> bool {
    d.message
        .contains("future cannot be sent between threads safely")
        || d.message.contains("is not `Send`")
}

fn eligible(d: &Diagnostic) -> bool {
    d.severity == DiagnosticSeverity::Error
        && d.span.is_some()
        && (matches!(
            d.code.as_deref(),
            Some("E0382" | "E0499" | "E0502" | "E0505" | "E0507" | "E0515" | "E0596" | "E0597")
        ) || not_send(d))
}

pub async fn run(worker: &LspWorker, diagnostics: &mut [Diagnostic]) {
    let deadline = Instant::now() + BUDGET;
    let mut docs = Documents::new(512 * 1024);
    for diagnostic in diagnostics.iter_mut().filter(|d| eligible(d)).take(3) {
        if worker.state() != SemanticState::Ready || Instant::now() >= deadline {
            break;
        }
        worker.touch();
        // Keep inexpensive fields already found even if a later query times out.
        let mut context = DiagnosticSemanticContext::default();
        let result = timeout_at(
            deadline,
            enrich(worker, &mut docs, diagnostic, &mut context),
        )
        .await;
        if context != DiagnosticSemanticContext::default() {
            diagnostic.semantic_context = Some(context);
        }
        if result.is_err() {
            break;
        }
    }
}

async fn enrich(
    worker: &LspWorker,
    docs: &mut Documents,
    d: &Diagnostic,
    ctx: &mut DiagnosticSemanticContext,
) {
    let Some(span) = &d.span else { return };
    let Ok(doc) = docs.get(worker, Path::new(&span.file)).await else {
        return;
    };
    let enclosing = doc.enclosing_fn((span.line_start, span.col_start));
    ctx.enclosing_symbol = enclosing.map(|item| item.name.clone());

    let mut seen = Vec::new();
    for span in std::iter::once(span).chain(d.related_spans.iter().take(4)) {
        let Ok(file) = docs.get(worker, Path::new(&span.file)).await else {
            continue;
        };
        // The primary span may be a spawn call, with the actual suspension
        // point in a different async function identified by a rustc note.
        if ctx.await_points.is_empty()
            && (not_send(d) || d.code.as_deref() == Some("E0597"))
            && let Some(item) = file.enclosing_fn((span.line_start, span.col_start))
            && let Some(body) = file.body(item)
        {
            ctx.await_points = await_points(body, item.start, span.line_start, not_send(d));
        }
        // rustc sometimes points directly at a type declaration in a child help.
        if let Some(item) = file.items.iter().find(|i| {
            matches!(i.kind, "struct" | "enum") && i.contains((span.line_start, span.col_start))
        }) {
            add_definition(ctx, &file, item);
        }
        for point in probe_points(&file.text, span) {
            if seen.contains(&(&span.file, point)) {
                continue;
            }
            seen.push((&span.file, point));
            probe(worker, docs, &file.uri, point, ctx).await;
        }
    }

    if let Some(item) = enclosing
        && let Ok(Ok(refs)) = timeout(
            PROBE,
            find_references(worker, params(&doc.uri, item.name_at)),
        )
        .await
    {
        ctx.callers_count = refs.as_array().map(Vec::len);
    }
}

fn await_points(body: &str, start: Point, near: u32, send_error: bool) -> Vec<u32> {
    let tokens = tokens(body, start);
    // A !Send future may also be an async block inside a synchronous function.
    if !send_error
        && !tokens
            .iter()
            .take_while(|t| t.text != "fn")
            .any(|t| t.text == "async")
    {
        return vec![];
    }
    let mut lines: Vec<_> = tokens
        .windows(2)
        .filter(|w| w[0].text == "." && w[1].text == "await")
        .map(|w| w[1].at.0)
        .collect();
    lines.dedup();
    lines.sort_by_key(|line| line.abs_diff(near));
    lines.truncate(8);
    lines.sort_unstable();
    lines
}

/// A borrow span often covers only the receiver of a method call. Query the
/// method itself too, to expose the &self / &mut self conflict.
fn probe_points(source: &str, span: &SourceSpan) -> Vec<Point> {
    let (line, col) = (span.line_start, span.col_start);
    if line == 0 || col == 0 {
        return vec![];
    }
    let Some(text) = source.lines().nth(line as usize - 1) else {
        return vec![];
    };
    let mut points = vec![(line, col)];
    let tokens = tokens(text, (line, 1));
    if let Some(i) = tokens
        .iter()
        .position(|t| t.at.1 >= col && !matches!(t.text, "&" | "mut" | "*"))
    {
        let rest = &tokens[i..];
        if rest[0].at.1 != col {
            points.push(rest[0].at);
        }
        if let [_, dot, method, paren, ..] = rest
            && dot.text == "."
            && paren.text == "("
        {
            points.push(method.at);
        }
    }
    points
}

async fn probe(
    worker: &LspWorker,
    docs: &mut Documents,
    uri: &str,
    at: Point,
    ctx: &mut DiagnosticSemanticContext,
) {
    let request = |method| timeout(PROBE, worker.request(method, params(uri, at)));
    let (hover, definition, ty) = tokio::join!(
        request("textDocument/hover"),
        request("textDocument/definition"),
        request("textDocument/typeDefinition"),
    );
    for (is_type, result) in [(false, definition), (true, ty)] {
        let Ok(Ok(result)) = result else { continue };
        for target in mapping::targets(worker.root(), &result).take(2) {
            let path = Path::new(&target.file);
            if path.is_absolute() {
                // Request the declaration, not a copy of a library source file.
                if is_type
                    && let Ok(uri) = file_uri(path)
                    && let Ok(Ok(reply)) = timeout(
                        PROBE,
                        worker.request(
                            "textDocument/hover",
                            params(&uri, (target.line, target.col)),
                        ),
                    )
                    .await
                {
                    add_hover(ctx, &reply);
                }
            } else if let Ok(doc) = docs.get(worker, path).await
                && let Some(item) = doc
                    .items
                    .iter()
                    .find(|i| i.name_at == (target.line, target.col))
            {
                add_definition(ctx, &doc, item);
            }
        }
    }
    if let Ok(Ok(hover)) = hover {
        add_hover(ctx, &hover);
    }
}

fn add_hover(ctx: &mut DiagnosticSemanticContext, hover: &serde_json::Value) {
    if let Some(decl) = mapping::hover(&hover["contents"]).0 {
        if decl.contains("fn ") {
            push(&mut ctx.conflicting_signatures, &decl);
        } else if decl.contains("struct ") || decl.contains("enum ") {
            push(&mut ctx.involved_types, &decl);
        }
    }
}

fn add_definition(ctx: &mut DiagnosticSemanticContext, doc: &Document, item: &Item) {
    let Some(mut body) = doc.body(item) else {
        return;
    };
    while body.trim_start().starts_with("///") {
        let Some((_, rest)) = body.split_once('\n') else {
            return;
        };
        body = rest;
    }
    if item.is_fn() {
        push(
            &mut ctx.conflicting_signatures,
            body.split('{').next().unwrap_or_default(),
        );
    } else if matches!(item.kind, "struct" | "enum") {
        push(&mut ctx.involved_types, body);
    }
}

fn push(values: &mut Vec<String>, value: &str) {
    let value: String = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(240)
        .collect();
    if !value.is_empty() && values.len() < 4 && !values.contains(&value) {
        values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LspBackendConfig, RustAnalyzerBackend};
    use erythro_protocol::SemanticBackend;

    fn diagnostic(code: &str) -> Diagnostic {
        serde_json::from_value(serde_json::json!({
            "severity":"error","message":"moved","code":code,
            "span":{"file":"src/lib.rs","line_start":1,"line_end":1,"col_start":2,"col_end":3}
        }))
        .unwrap()
    }

    #[test]
    fn filters_only_targeted_errors_with_spans() {
        for code in [
            "E0382", "E0499", "E0502", "E0505", "E0507", "E0515", "E0596", "E0597",
        ] {
            assert!(eligible(&diagnostic(code)));
        }
        let mut d = diagnostic("E0308");
        assert!(!eligible(&d));
        for msg in [
            "future cannot be sent between threads safely",
            "value is not `Send`",
        ] {
            d.message = msg.into();
            assert!(eligible(&d));
        }
        d.severity = DiagnosticSeverity::Warning;
        assert!(!eligible(&d));
        d.severity = DiagnosticSeverity::Error;
        d.span = None;
        assert!(!eligible(&d));
    }

    #[test]
    fn compact_context_deduplicates_and_truncates_by_character() {
        let mut types = vec![];
        let decl = format!(
            "pub struct Packet {{\n    pub text: {},\n}}",
            "λ".repeat(300)
        );
        push(&mut types, &decl);
        push(&mut types, &decl);
        assert_eq!(types.len(), 1);
        assert_eq!(types[0].chars().count(), 240);
        assert!(types[0].starts_with("pub struct Packet { pub text: λ"));
    }

    #[test]
    fn only_real_await_points_near_the_error() {
        let body =
            "pub async fn f() {\n a().await; // .await\n\".await\";\n b().await; c().await;\n}";
        assert_eq!(await_points(body, (5, 2), 8, false), [6, 8]);
        let block = "fn f() { async { a().await }; }";
        assert!(await_points(block, (3, 1), 4, false).is_empty());
        assert_eq!(await_points(block, (3, 1), 4, true), [3]);
    }

    #[tokio::test]
    async fn never_starts_or_waits_for_a_worker() {
        let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
        let mut errors = [diagnostic("E0382")];
        let root = Path::new("/missing");
        backend
            .enrich_diagnostics("absent", root, &mut errors)
            .await
            .unwrap();
        let workers = backend.workers.write().await;
        timeout(
            PROBE,
            backend.enrich_diagnostics("absent", root, &mut errors),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(workers.is_empty());
        assert!(errors[0].semantic_context.is_none());
    }
}
