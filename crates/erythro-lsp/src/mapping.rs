//! Translate LSP payloads to compact, one-based protocol values.

use std::collections::HashMap;
use std::path::Path;

use erythro_protocol::{Diagnostic, DiagnosticSeverity, LocationItem, SourceSpan, SymbolItem};
use serde_json::Value;

use crate::uri::{display_path, file_path};

pub fn position(pos: &Value) -> Option<(u32, u32)> {
    let one_based = |v: &Value| u32::try_from(v.as_u64()?).ok()?.checked_add(1);
    Some((one_based(&pos["line"])?, one_based(&pos["character"])?))
}

fn span(file: String, range: &Value, label: Option<String>) -> Option<SourceSpan> {
    let (line_start, col_start) = position(&range["start"])?;
    let (line_end, col_end) = position(&range["end"])?;
    Some(SourceSpan {
        file,
        line_start,
        col_start,
        line_end,
        col_end,
        label,
    })
}

pub fn diagnostics(root: &Path, path: &Path, items: &[Value]) -> Vec<Diagnostic> {
    let file = display_path(root, path);
    items
        .iter()
        .filter_map(|d| {
            let severity = match d["severity"].as_u64() {
                Some(2) => DiagnosticSeverity::Warning,
                Some(3) => DiagnosticSeverity::Note,
                Some(4) => DiagnosticSeverity::Help,
                _ => DiagnosticSeverity::Error,
            };
            let related_spans = d["relatedInformation"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|info| {
                    let loc = &info["location"];
                    let path = file_path(loc["uri"].as_str()?)?;
                    span(
                        display_path(root, &path),
                        &loc["range"],
                        info["message"].as_str().map(str::to_owned),
                    )
                })
                .collect();
            Some(Diagnostic {
                file: Some(file.clone()),
                span: span(file.clone(), &d["range"], None),
                code: match &d["code"] {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                },
                severity,
                message: d["message"].as_str()?.to_owned(),
                provisional: true,
                suggested_fixes: Vec::new(),
                related_spans,
                semantic_context: None,
            })
        })
        .collect()
}

pub fn symbol_kind(kind: u64) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "trait",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "variant",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type_parameter",
        _ => "unknown",
    }
}

fn symbol(item: &Value, file: &str, container: Option<&str>) -> Option<SymbolItem> {
    let range = item
        .get("selectionRange")
        .or_else(|| item.get("range"))
        .unwrap_or(&item["location"]["range"]);
    let (line, col) = position(&range["start"])?;
    Some(SymbolItem {
        name: item["name"].as_str()?.to_owned(),
        kind: symbol_kind(item["kind"].as_u64()?).to_owned(),
        file: file.to_owned(),
        line,
        col,
        container: item["containerName"]
            .as_str()
            .or(container)
            .map(str::to_owned),
        detail: item["detail"].as_str().map(str::to_owned),
    })
}

pub fn outline(file: &str, result: &Value) -> Vec<SymbolItem> {
    fn visit(file: &str, items: &Value, container: Option<&str>, out: &mut Vec<SymbolItem>) {
        for item in items.as_array().into_iter().flatten() {
            if let Some(symbol) = symbol(item, file, container) {
                out.push(symbol);
            }
            visit(file, &item["children"], item["name"].as_str(), out);
        }
    }
    let mut out = Vec::new();
    visit(file, result, None, &mut out);
    out
}

pub fn workspace_symbols(
    root: &Path,
    result: &Value,
    include_deps: bool,
    limit: usize,
) -> Vec<SymbolItem> {
    result
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let path = file_path(item["location"]["uri"].as_str()?)?;
            if !include_deps && !path.starts_with(root) {
                return None;
            }
            symbol(item, &display_path(root, &path), None)
        })
        .take(limit)
        .collect()
}

fn location(root: &Path, loc: &Value) -> Option<LocationItem> {
    // Definition and implementation may return LocationLink instead of Location.
    let uri = loc.get("targetUri").unwrap_or(&loc["uri"]);
    let range = loc
        .get("targetSelectionRange")
        .or_else(|| loc.get("targetRange"))
        .unwrap_or(&loc["range"]);
    let path = file_path(uri.as_str()?)?;
    let (line, col) = position(&range["start"])?;
    Some(LocationItem {
        file: display_path(root, &path),
        line,
        col,
        preview: None,
    })
}

/// Resolve locations without opening their files (which can be outside the workspace).
pub fn targets<'a>(root: &'a Path, result: &'a Value) -> impl Iterator<Item = LocationItem> + 'a {
    result
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(result))
        .iter()
        .filter_map(|loc| location(root, loc))
}

pub async fn locations(root: &Path, result: &Value, limit: usize) -> Vec<LocationItem> {
    let mut locations: Vec<_> = targets(root, result).take(limit).collect();

    // Keep server order, but read each referenced file only once.
    let mut by_file = HashMap::<_, Vec<_>>::new();
    for loc in &mut locations {
        by_file.entry(root.join(&loc.file)).or_default().push(loc);
    }
    for (path, entries) in by_file {
        if let Ok(source) = tokio::fs::read_to_string(path).await {
            let lines: Vec<_> = source.lines().collect();
            for entry in entries {
                entry.preview = lines
                    .get(entry.line as usize - 1)
                    .map(|line| line.trim().to_owned());
            }
        }
    }
    locations
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn split_markdown(text: &str) -> (Option<String>, Option<String>) {
    let mut rest = text.trim();
    let mut signature = None;
    // RA typically emits two leading fences: the module path, then the declaration.
    // Stop at the separator so examples in the documentation stay fenced.
    while let Some((_, body)) = rest.strip_prefix("```").and_then(|v| v.split_once('\n')) {
        let Some((code, after)) = body.split_once("\n```") else {
            break;
        };
        signature = nonempty(code);
        rest = after.trim_start();
    }
    rest = rest.strip_prefix("---").unwrap_or(rest).trim_start();
    if rest.starts_with("size = ") && rest.lines().next().is_some_and(|l| l.contains("align = ")) {
        rest = rest.split_once("\n---").map_or("", |(_, docs)| docs);
    }
    (signature, nonempty(rest))
}

pub fn hover(contents: &Value) -> (Option<String>, Option<String>) {
    match contents {
        Value::Array(items) => {
            let mut signature = None;
            let mut docs = Vec::new();
            for item in items {
                let (code, doc) = hover(item);
                if code.is_some() {
                    signature = code;
                }
                docs.extend(doc);
            }
            (signature, nonempty(&docs.join("\n\n")))
        }
        Value::String(text) => split_markdown(text),
        _ => {
            let text = contents["value"].as_str().unwrap_or_default();
            if contents.get("language").is_some() {
                (nonempty(text), None)
            } else if contents["kind"] == "plaintext" {
                let (decl, docs) = text.trim().split_once("\n\n").unwrap_or((text, ""));
                (nonempty(decl), nonempty(docs))
            } else {
                split_markdown(text)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn markdown_keeps_examples_but_not_the_module_path() {
        let text = "\n```rust\nmy_crate::mod_a\n```\n\n```rust\npub fn f()\n```\n\n---\n\nExample:\n```rust\nf();\n```";
        assert_eq!(
            split_markdown(text),
            (
                Some("pub fn f()".into()),
                Some("Example:\n```rust\nf();\n```".into())
            )
        );
        assert_eq!(
            split_markdown("```rust\npub struct S;\n```"),
            (Some("pub struct S;".into()), None)
        );
        assert_eq!(
            split_markdown("```rust\npub struct S;\n```\n---\nsize = 0, align = 0x1"),
            (Some("pub struct S;".into()), None)
        );
        assert_eq!(
            split_markdown("Only docs."),
            (None, Some("Only docs.".into()))
        );
        assert_eq!(
            hover(&json!([{"language":"rust","value":"fn f()"}, "Doc"])),
            (Some("fn f()".into()), Some("Doc".into()))
        );
        assert_eq!(hover(&Value::Null), (None, None));
    }

    #[test]
    fn rust_symbol_kinds() {
        for (kind, name) in [
            (6, "method"),
            (8, "field"),
            (11, "trait"),
            (12, "function"),
            (22, "variant"),
            (23, "struct"),
            (99, "unknown"),
        ] {
            assert_eq!(symbol_kind(kind), name);
        }
    }

    #[test]
    fn filters_dependencies_before_limiting_matches() {
        let symbols = json!(["file:///ws-extra/dep.rs","file:///ws/src/lib.rs"].map(|uri| json!({
            "kind":23, "name":"Record", "location":{"uri":uri, "range":{"start":{"line":1,"character":2}}}
        })));
        let local = workspace_symbols(Path::new("/ws"), &symbols, false, 1);
        assert_eq!(local[0].file, "src/lib.rs");
        assert_eq!((local[0].line, local[0].col), (2, 3));
        assert_eq!(
            workspace_symbols(Path::new("/ws"), &symbols, true, 1)[0].file,
            "/ws-extra/dep.rs"
        );
    }
}
