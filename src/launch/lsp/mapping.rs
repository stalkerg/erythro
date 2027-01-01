//! Translate LSP payloads to compact, one-based protocol values.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::backends::BackendError;
use crate::protocol::{
    Diagnostic, DiagnosticSeverity, LocationItem, SourceSpan, SymbolItem, TextEditItem,
};
use serde_json::Value;

use crate::launch::lsp::source::{LspPosition, Point, PositionEncoding, Source};
use crate::launch::lsp::uri::{display_path, file_path};

pub fn position(pos: &Value, source: Option<&Source>) -> Option<Point> {
    LspPosition::parse(pos)?.point(source)
}

fn invalid_range() -> BackendError {
    BackendError::Execution("invalid rename range".into())
}

fn cannot_rename() -> BackendError {
    BackendError::Execution("symbol at position cannot be renamed".into())
}

pub fn prepared_name(result: &Value, source: &Source) -> Result<Option<String>, BackendError> {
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
    let offset = |pos: &Value| {
        LspPosition::parse(pos)
            .and_then(|pos| source.lsp_offset(pos))
            .ok_or_else(invalid_range)
    };
    let name = source
        .text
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
    source: Option<&Source>,
) -> Result<TextEditItem, BackendError> {
    let point = |pos: &Value| position(pos, source).ok_or_else(invalid_range);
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
        let source = if encoding != PositionEncoding::Utf32 {
            Some(Source::new(
                tokio::fs::read_to_string(&path).await?,
                encoding,
            ))
        } else {
            None
        };
        for item in items.as_array().ok_or_else(invalid_edit)? {
            edits.push(text_edit(file, item, source.as_ref())?);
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

/// Read each secondary file at most once per result. Missing files still
/// yield locations, with one-based wire offsets and no preview.
#[derive(Default)]
struct Sources(HashMap<PathBuf, Option<Source>>);

impl Sources {
    async fn get(&mut self, path: PathBuf, encoding: PositionEncoding) -> Option<&Source> {
        use std::collections::hash_map::Entry;
        match self.0.entry(path) {
            Entry::Occupied(entry) => entry.into_mut().as_ref(),
            Entry::Vacant(entry) => {
                let text = if tokio::fs::metadata(entry.key())
                    .await
                    .is_ok_and(|m| m.is_file())
                {
                    tokio::fs::read_to_string(entry.key()).await.ok()
                } else {
                    None
                };
                entry
                    .insert(text.map(|s| Source::new(s, encoding)))
                    .as_ref()
            }
        }
    }
}

fn span(
    file: String,
    range: &Value,
    label: Option<String>,
    source: Option<&Source>,
) -> Option<SourceSpan> {
    let (line_start, col_start) = position(&range["start"], source)?;
    let (line_end, col_end) = position(&range["end"], source)?;
    Some(SourceSpan {
        file,
        line_start,
        col_start,
        line_end,
        col_end,
        label,
    })
}

pub async fn diagnostics(
    root: &Path,
    path: &Path,
    source: &Source,
    items: &[Value],
) -> Vec<Diagnostic> {
    let file = display_path(root, path);
    let mut sources = Sources::default();
    let mut diagnostics = Vec::new();
    for d in items {
        let Some(message) = d["message"].as_str() else {
            continue;
        };
        let severity = match d["severity"].as_u64() {
            Some(2) => DiagnosticSeverity::Warning,
            Some(3) => DiagnosticSeverity::Note,
            Some(4) => DiagnosticSeverity::Help,
            _ => DiagnosticSeverity::Error,
        };
        let mut related_spans = Vec::new();
        for info in d["relatedInformation"].as_array().into_iter().flatten() {
            let loc = &info["location"];
            let Some(target) = loc["uri"].as_str().and_then(file_path) else {
                continue;
            };
            let file = display_path(root, &target);
            let related = if target == path {
                Some(source)
            } else if source.encoding != PositionEncoding::Utf32 {
                sources.get(target, source.encoding).await
            } else {
                None
            };
            if let Some(span) = span(
                file,
                &loc["range"],
                info["message"].as_str().map(str::to_owned),
                related,
            ) {
                related_spans.push(span);
            }
        }
        diagnostics.push(Diagnostic {
            file: Some(file.clone()),
            span: span(file.clone(), &d["range"], None, Some(source)),
            code: match &d["code"] {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            },
            severity,
            message: message.to_owned(),
            provisional: true,
            suggested_fixes: Vec::new(),
            related_spans,
            semantic_context: None,
        });
    }
    diagnostics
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

fn symbol(
    item: &Value,
    file: &str,
    container: Option<&str>,
    source: Option<&Source>,
) -> Option<SymbolItem> {
    let range = item
        .get("selectionRange")
        .or_else(|| item.get("range"))
        .unwrap_or(&item["location"]["range"]);
    let (line, col) = position(&range["start"], source)?;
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

pub fn outline(file: &str, result: &Value, source: &Source) -> Vec<SymbolItem> {
    fn visit(
        file: &str,
        items: &Value,
        container: Option<&str>,
        source: &Source,
        out: &mut Vec<SymbolItem>,
    ) {
        for item in items.as_array().into_iter().flatten() {
            if let Some(symbol) = symbol(item, file, container, Some(source)) {
                out.push(symbol);
            }
            visit(file, &item["children"], item["name"].as_str(), source, out);
        }
    }
    let mut out = Vec::new();
    visit(file, result, None, source, &mut out);
    out
}

pub async fn workspace_symbols(
    root: &Path,
    result: &Value,
    include_deps: bool,
    limit: usize,
    encoding: PositionEncoding,
) -> Vec<SymbolItem> {
    let mut symbols = Vec::new();
    let mut sources = Sources::default();
    for item in result.as_array().into_iter().flatten() {
        if symbols.len() == limit {
            break;
        }
        let Some(path) = item["location"]["uri"].as_str().and_then(file_path) else {
            continue;
        };
        if !include_deps && !path.starts_with(root) {
            continue;
        }
        let file = display_path(root, &path);
        let source = if encoding != PositionEncoding::Utf32 {
            sources.get(path, encoding).await
        } else {
            None
        };
        if let Some(symbol) = symbol(item, &file, None, source) {
            symbols.push(symbol);
        }
    }
    symbols
}

pub struct Target {
    pub file: String,
    pub position: LspPosition,
}

fn location(root: &Path, loc: &Value) -> Option<Target> {
    // Definition and implementation may return LocationLink instead of Location.
    let uri = loc.get("targetUri").unwrap_or(&loc["uri"]);
    let range = loc
        .get("targetSelectionRange")
        .or_else(|| loc.get("targetRange"))
        .unwrap_or(&loc["range"]);
    let path = file_path(uri.as_str()?)?;
    Some(Target {
        file: display_path(root, &path),
        position: LspPosition::parse(&range["start"])?,
    })
}

/// Resolve locations without opening their files (which can be outside the workspace).
pub fn targets<'a>(root: &'a Path, result: &'a Value) -> impl Iterator<Item = Target> + 'a {
    result
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(result))
        .iter()
        .filter_map(|loc| location(root, loc))
}

pub async fn locations(
    root: &Path,
    result: &Value,
    limit: usize,
    file: &Path,
    source: &Source,
    workspace_only: bool,
) -> Vec<LocationItem> {
    let mut locations = Vec::new();
    let mut sources = Sources::default();
    let synced = root.join(file);
    for target in targets(root, result)
        .filter(|target| !workspace_only || !Path::new(&target.file).is_absolute())
        .take(limit)
    {
        let path = root.join(&target.file);
        let source = if path == synced {
            Some(source)
        } else {
            sources.get(path, source.encoding).await
        };
        let Some((line, col)) = target.position.point(source) else {
            continue;
        };
        locations.push(LocationItem {
            file: target.file,
            line,
            col,
            preview: source
                .and_then(|s| s.line(target.position.line))
                .map(|line| line.trim().to_owned()),
        });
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
    use crate::launch::lsp::uri::file_uri;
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
        let base = std::env::var_os("TMPDIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp"));
        std::fs::create_dir_all(&base)?;
        let dir = base.join(format!("erythro-mapping-edits-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src"))?;
        std::fs::write(
            dir.join("src/lib.rs"),
            "pub fn alpha_symbol_name() {}\n// line 2\nfn other() {}\n",
        )?;
        std::fs::write(dir.join("src/mapping.rs"), "pub fn helper() {}\n")?;
        let root = dir.canonicalize()?;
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
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn positions_round_trip_and_slice_the_synced_text() -> anyhow::Result<()> {
        for (encoding, start) in [
            (PositionEncoding::Utf8, 7),
            (PositionEncoding::Utf16, 4),
            (PositionEncoding::Utf32, 3),
        ] {
            let source = Source::new("intro\r\n🦀 λfoo".into(), encoding);
            let item = edit(1, start, start + 3);
            let range = &item["range"];
            assert_eq!(source.to_lsp((2, 4)), LspPosition::parse(&range["start"]));
            let converted = text_edit("lib.rs", &item, Some(&source))?;
            assert_eq!((converted.line_start, converted.col_start), (2, 4));
            assert_eq!((converted.line_end, converted.col_end), (2, 7));
            assert_eq!(prepared_name(range, &source)?.as_deref(), Some("foo"));
            assert_eq!(
                prepared_name(&json!({"range":range, "placeholder":"alias"}), &source)?.as_deref(),
                Some("alias")
            );
            if encoding != PositionEncoding::Utf32 {
                let split = edit(1, 1, start);
                assert!(text_edit("lib.rs", &split, Some(&source)).is_err());
                assert!(prepared_name(&split, &source).is_err());
            }
            assert!(matches!(
                prepared_name(&Value::Null, &source),
                Err(BackendError::Execution(s)) if s == "symbol at position cannot be renamed"
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn secondary_locations_and_related_spans_use_their_own_lines() -> anyhow::Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
        let path = root.join("main.rs");
        let target = file_uri(&root.join("src/launch/lsp/fixtures/positions.rs"))?;
        let absent = file_uri(&root.join("absent.rs"))?;
        let source = Source::new("fn main() {}\n".to_owned(), PositionEncoding::Utf16);
        let range = &edit(2, 12, 17)["range"];
        let refs = json!([
            {"uri":target, "range":range},
            {"uri":absent, "range":range},
            {"uri":target, "range":edit(99,12,17)["range"]}
        ]);
        let hits = locations(&root, &refs, 3, &path, &source, false).await;
        assert_eq!((hits[0].line, hits[0].col), (3, 12));
        assert!(hits[0].preview.as_deref().unwrap().contains("entry"));
        for hit in &hits[1..] {
            assert_eq!(hit.col, 13);
            assert!(hit.preview.is_none());
        }
        let items = [json!({
            "message":"test", "range":edit(0,3,7)["range"],
            "relatedInformation":[{"location":refs[0],"message":"declaration"}]
        })];
        let result = diagnostics(&root, &path, &source, &items).await;
        let span = &result[0].related_spans[0];
        assert_eq!((span.col_start, span.col_end), (12, 17));
        let external = file_uri(&root.parent().unwrap().join("Cargo.toml"))?;
        let mixed = json!([
            {"uri":external, "range":range},
            {"uri":target, "range":range},
        ]);
        let ws_only = locations(&root, &mixed, 1, &path, &source, true).await;
        assert_eq!(ws_only.len(), 1);
        assert_eq!(ws_only[0].file, "src/launch/lsp/fixtures/positions.rs");
        Ok(())
    }

    #[tokio::test]
    async fn rename_rejects_external_uris_and_partial_or_empty_plans() -> anyhow::Result<()> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .canonicalize()?;
        let local = file_uri(&root.join("main.rs"))?;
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

    #[tokio::test]
    async fn filters_dependencies_before_limiting_matches() {
        let symbols = json!(["file:///ws-extra/dep.rs","file:///ws/src/lib.rs"].map(|uri| json!({
            "kind":23, "name":"Record", "location":{"uri":uri, "range":{"start":{"line":1,"character":2}}}
        })));
        let local = workspace_symbols(
            Path::new("/ws"),
            &symbols,
            false,
            1,
            PositionEncoding::Utf16,
        )
        .await;
        assert_eq!(local[0].file, "src/lib.rs");
        assert_eq!((local[0].line, local[0].col), (2, 3));
        assert_eq!(
            workspace_symbols(Path::new("/ws"), &symbols, true, 1, PositionEncoding::Utf16).await
                [0]
            .file,
            "/ws-extra/dep.rs"
        );
    }
}
