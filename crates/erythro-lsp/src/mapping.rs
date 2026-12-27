//! Translate LSP payloads to compact, one-based protocol values.

use std::collections::HashMap;
use std::path::Path;

use erythro_protocol::{
    BackendError, Diagnostic, DiagnosticSeverity, LocationItem, SourceSpan, SymbolItem,
    TextEditItem,
};
use serde_json::Value;

use crate::source::Point;
use crate::uri::{display_path, file_path};

pub fn position(pos: &Value) -> Option<(u32, u32)> {
    let one_based = |v: &Value| u32::try_from(v.as_u64()?).ok()?.checked_add(1);
    Some((one_based(&pos["line"])?, one_based(&pos["character"])?))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf16,
    Utf32,
}

fn invalid_range() -> BackendError {
    BackendError::Execution("invalid rename range".into())
}

impl PositionEncoding {
    // Take a prefix ending at a one-based column, never splitting a surrogate pair.
    fn prefix(self, line: &str, col: u32) -> Result<&str, BackendError> {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut remaining = col.checked_sub(1).ok_or_else(invalid_range)?;
        let mut bytes = 0;
        for c in line.chars() {
            if remaining == 0 {
                break;
            }
            let width = match self {
                Self::Utf16 => c.len_utf16() as u32,
                Self::Utf32 => 1,
            };
            remaining = remaining.checked_sub(width).ok_or_else(invalid_range)?;
            bytes += c.len_utf8();
        }
        (remaining == 0)
            .then_some(&line[..bytes])
            .ok_or_else(invalid_range)
    }

    pub fn rename_column(self, text: &str, (line, col): Point) -> Result<u32, BackendError> {
        if self == Self::Utf32 {
            return Ok(col);
        }
        let line = text
            .split('\n')
            .nth(line as usize - 1)
            .ok_or_else(invalid_range)?;
        let prefix = Self::Utf32.prefix(line, col)?;
        u32::try_from(prefix.encode_utf16().count() + 1).map_err(|_| invalid_range())
    }
}

fn cannot_rename() -> BackendError {
    BackendError::Execution("symbol at position cannot be renamed".into())
}

pub fn prepared_name(
    result: &Value,
    text: &str,
    encoding: PositionEncoding,
) -> Result<Option<String>, BackendError> {
    if result.is_null() {
        return Err(cannot_rename());
    }
    if let Some(name) = result["placeholder"].as_str() {
        return Ok(Some(name.to_owned()));
    }
    if result["defaultBehavior"] == true {
        return Ok(None);
    }
    let range = result.get("range").unwrap_or(result);
    let offset = |pos: &Value| -> Result<usize, BackendError> {
        let (line, col) = position(pos).ok_or_else(invalid_range)?;
        let start = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .nth(line as usize - 1)
            .ok_or_else(invalid_range)?;
        let line = text[start..].split('\n').next().unwrap();
        Ok(start + encoding.prefix(line, col)?.len())
    };
    let name = text
        .get(offset(&range["start"])?..offset(&range["end"])?)
        .ok_or_else(invalid_range)?;
    Ok(Some(name.to_owned()))
}

fn invalid_edit() -> BackendError {
    BackendError::Execution("invalid rename workspace edit".into())
}

fn outside_workspace() -> BackendError {
    BackendError::Execution("cannot rename symbol outside workspace".into())
}

fn text_edit(
    file: &str,
    item: &Value,
    utf16_lines: Option<&[&str]>,
) -> Result<TextEditItem, BackendError> {
    let point = |pos: &Value| -> Result<Point, BackendError> {
        let (line, mut col) = position(pos).ok_or_else(invalid_range)?;
        if let Some(lines) = utf16_lines {
            let s = lines.get(line as usize - 1).ok_or_else(invalid_range)?;
            let prefix = PositionEncoding::Utf16.prefix(s, col)?;
            col = prefix.chars().count() as u32 + 1;
        }
        Ok((line, col))
    };
    let (line_start, col_start) = point(&item["range"]["start"])?;
    let (line_end, col_end) = point(&item["range"]["end"])?;
    if (line_start, col_start) > (line_end, col_end) {
        return Err(invalid_range());
    }
    Ok(TextEditItem {
        file: file.to_owned(),
        line_start,
        col_start,
        line_end,
        col_end,
        new_text: item["newText"]
            .as_str()
            .ok_or_else(invalid_edit)?
            .to_owned(),
    })
}

pub async fn workspace_edits(
    root: &Path,
    result: &Value,
    encoding: PositionEncoding,
) -> Result<Vec<TextEditItem>, BackendError> {
    let mut documents = Vec::new();
    if !result["changes"].is_null() {
        for (uri, items) in result["changes"].as_object().ok_or_else(invalid_edit)? {
            documents.push((uri.as_str(), items));
        }
    }
    if !result["documentChanges"].is_null() {
        for change in result["documentChanges"]
            .as_array()
            .ok_or_else(invalid_edit)?
        {
            if let Some(kind) = change.get("kind") {
                return Err(BackendError::Execution(format!(
                    "unsupported rename resource operation: {kind}"
                )));
            }
            let uri = change["textDocument"]["uri"]
                .as_str()
                .ok_or_else(invalid_edit)?;
            documents.push((uri, &change["edits"]));
        }
    }

    let mut edits = Vec::new();
    for (uri, items) in documents {
        let path = file_path(uri).ok_or_else(outside_workspace)?;
        let path = tokio::fs::canonicalize(path)
            .await
            .map_err(|_| outside_workspace())?;
        let file = path
            .strip_prefix(root)
            .map_err(|_| outside_workspace())?
            .to_str()
            .ok_or_else(invalid_edit)?;
        if !tokio::fs::metadata(&path).await?.is_file() {
            return Err(invalid_edit());
        }
        // Our preferred UTF-32 encoding already counts Unicode scalars. Only
        // UTF-16 servers need the document to translate their column offsets.
        let text = if encoding == PositionEncoding::Utf16 {
            Some(tokio::fs::read_to_string(&path).await?)
        } else {
            None
        };
        let lines = text.as_ref().map(|s| s.split('\n').collect::<Vec<_>>());
        for item in items.as_array().ok_or_else(invalid_edit)? {
            edits.push(text_edit(file, item, lines.as_deref())?);
        }
    }
    if edits.is_empty() {
        return Err(cannot_rename());
    }
    fn key(edit: &TextEditItem) -> (&str, u32, u32, u32, u32) {
        (
            &edit.file,
            edit.line_start,
            edit.col_start,
            edit.line_end,
            edit.col_end,
        )
    }
    edits.sort_by(|a, b| key(a).cmp(&key(b)));
    Ok(edits)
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
    use crate::uri::file_uri;
    use serde_json::json;

    fn edit(line: u32, start: u32, end: u32) -> Value {
        json!({
            "range": {
                "start": {"line":line, "character":start},
                "end": {"line":line, "character":end}
            },
            "newText": "renamed"
        })
    }

    #[tokio::test]
    async fn workspace_edits_sort_both_document_formats() -> anyhow::Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
        let lib = file_uri(&root.join("src/lib.rs"))?;
        let mapping = file_uri(&root.join("src/mapping.rs"))?;
        let items = [edit(2, 0, 3), edit(0, 12, 19), edit(0, 0, 4)];
        let mut annotated = edit(0, 1, 4);
        annotated["annotationId"] = json!("annotation");
        annotated["newText"] = json!("other");
        let changes = json!({"changes": {(mapping.clone()): [annotated], (lib.clone()): items}});
        let documents = json!({"documentChanges": [
            {"textDocument":{"uri":mapping,"version":null},"edits":[annotated]},
            {"textDocument":{"uri":lib,"version":7},"edits":items}
        ]});
        for (result, encoding) in [
            (changes, PositionEncoding::Utf16),
            (documents, PositionEncoding::Utf32),
        ] {
            let edits = workspace_edits(&root, &result, encoding).await?;
            let actual: Vec<_> = edits
                .iter()
                .map(|e| {
                    (
                        e.file.as_str(),
                        e.line_start,
                        e.col_start,
                        e.line_end,
                        e.col_end,
                        e.new_text.as_str(),
                    )
                })
                .collect();
            assert_eq!(
                actual,
                [
                    ("src/lib.rs", 1, 1, 1, 5, "renamed"),
                    ("src/lib.rs", 1, 13, 1, 20, "renamed"),
                    ("src/lib.rs", 3, 1, 3, 4, "renamed"),
                    ("src/mapping.rs", 1, 2, 1, 5, "other"),
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn rename_positions_round_trip_utf16_and_slice_the_synced_text() -> anyhow::Result<()> {
        let source = "intro\r\n🦀 λfoo";
        let lines = ["intro\r", "🦀 λfoo"];
        let encoding = PositionEncoding::Utf16;
        let item = edit(1, 4, 7);
        let range = &item["range"];
        assert_eq!(encoding.rename_column(source, (2, 4))?, 5);
        let converted = text_edit("lib.rs", &item, Some(&lines))?;
        assert_eq!((converted.line_start, converted.col_start), (2, 4));
        assert_eq!((converted.line_end, converted.col_end), (2, 7));
        assert_eq!(
            prepared_name(range, source, encoding)?.as_deref(),
            Some("foo")
        );
        assert_eq!(
            prepared_name(
                &json!({"range":range, "placeholder":"alias"}),
                source,
                encoding
            )?
            .as_deref(),
            Some("alias")
        );
        assert_eq!(
            prepared_name(&edit(1, 3, 6), source, PositionEncoding::Utf32)?.as_deref(),
            Some("foo")
        );
        assert!(text_edit("lib.rs", &edit(1, 1, 7), Some(&lines)).is_err());
        assert!(matches!(
            prepared_name(&Value::Null, source, encoding),
            Err(BackendError::Execution(s)) if s == "symbol at position cannot be renamed"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn rename_rejects_external_uris_and_partial_or_empty_plans() -> anyhow::Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .canonicalize()?;
        let local = file_uri(&root.join("lib.rs"))?;
        let valid = json!({"textDocument":{"uri":local}, "edits":[edit(0,0,1)]});
        let encoding = PositionEncoding::Utf32;
        for uri in [
            file_uri(&root.join("../Cargo.toml"))?,
            "file://host/lib.rs".into(),
        ] {
            let result = json!({"documentChanges":[
                valid, {"textDocument":{"uri":uri},"edits":[edit(0,0,1)]}
            ]});
            assert!(matches!(
                workspace_edits(&root, &result, encoding).await,
                Err(BackendError::Execution(s)) if s == "cannot rename symbol outside workspace"
            ));
        }
        for kind in ["create", "rename", "delete"] {
            let result = json!({"documentChanges":[valid, {"kind":kind}]});
            assert!(matches!(
                workspace_edits(&root, &result, encoding).await,
                Err(BackendError::Execution(s)) if s.contains("unsupported rename resource operation")
            ));
        }
        for result in [
            Value::Null,
            json!({"changes": {}}),
            json!({"documentChanges": [valid, {}]}),
            json!({"changes": {(local.clone()): [edit(0,0,1), edit(0,2,1)]}}),
            json!({"changes": {(local): [edit(0,0,1), {"range":edit(0,1,2)["range"]}]}}),
        ] {
            assert!(workspace_edits(&root, &result, encoding).await.is_err());
        }
        Ok(())
    }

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
