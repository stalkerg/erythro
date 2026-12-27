//! One-based source ranges shared by effect inspection and diagnostic enrichment.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use erythro_protocol::BackendError;
use serde_json::{Value, json};

use crate::{LspWorker, mapping};

pub type Point = (u32, u32);

pub fn params(uri: &str, (line, col): Point) -> Value {
    json!({"textDocument":{"uri":uri}, "position":{"line":line-1, "character":col-1}})
}

#[derive(Debug)]
pub struct Item {
    pub kind: &'static str,
    pub name: String,
    pub name_at: Point,
    pub start: Point,
    pub end: Point,
}

impl Item {
    fn collect(items: &Value, out: &mut Vec<Self>) {
        for item in items.as_array().into_iter().flatten() {
            let range = &item["range"];
            if let (Some(name), Some(kind), Some(start), Some(end), Some(name_at)) = (
                item["name"].as_str(),
                item["kind"].as_u64(),
                mapping::position(&range["start"]),
                mapping::position(&range["end"]),
                mapping::position(&item["selectionRange"]["start"]),
            ) {
                out.push(Self {
                    kind: mapping::symbol_kind(kind),
                    name: name.into(),
                    name_at,
                    start,
                    end,
                });
            }
            Self::collect(&item["children"], out);
        }
    }

    pub fn contains(&self, point: Point) -> bool {
        self.start <= point && point < self.end
    }

    pub fn is_fn(&self) -> bool {
        matches!(self.kind, "function" | "method")
    }
}

pub struct Document {
    pub uri: String,
    pub text: Arc<str>,
    pub items: Vec<Item>,
}

impl Document {
    pub fn enclosing_fn(&self, point: Point) -> Option<&Item> {
        self.items
            .iter()
            .rev()
            .find(|i| i.is_fn() && i.contains(point))
    }

    pub fn body(&self, item: &Item) -> Option<&str> {
        // We negotiate UTF-32 with RA. Columns count characters, not bytes.
        let offset = |(line, col): Point| {
            let start = if line == 1 {
                0
            } else {
                self.text.match_indices('\n').nth(line as usize - 2)?.0 + 1
            };
            let line = self.text[start..].split('\n').next()?;
            Some(
                start
                    + line
                        .chars()
                        .take(col as usize - 1)
                        .map(char::len_utf8)
                        .sum::<usize>(),
            )
        };
        self.text.get(offset(item.start)?..offset(item.end)?)
    }
}

/// Per-request source and outline cache. Bound input bytes as well as LSP
/// latency: a timeout alone cannot preempt synchronous parsing of a huge file.
pub struct Documents {
    files: HashMap<PathBuf, Arc<Document>>,
    remaining: u64,
}

impl Documents {
    pub fn new(byte_budget: u64) -> Self {
        Self {
            files: HashMap::new(),
            remaining: byte_budget,
        }
    }

    pub async fn get(
        &mut self,
        worker: &LspWorker,
        file: &Path,
    ) -> Result<Arc<Document>, BackendError> {
        let path = worker.root().join(file);
        if let Some(doc) = self.files.get(&path) {
            return Ok(doc.clone());
        }
        let path = tokio::fs::canonicalize(path).await?;
        if !path.starts_with(worker.root()) || path.extension().is_none_or(|e| e != "rs") {
            return Err(BackendError::Execution(
                "expected a workspace Rust source file".into(),
            ));
        }
        let meta = tokio::fs::metadata(&path).await?;
        if !meta.is_file() || meta.len() > self.remaining {
            return Err(BackendError::Execution(
                "source exceeds analysis budget or is not a regular file".into(),
            ));
        }
        self.remaining -= meta.len();
        let (uri, text) = worker.sync_source(&path).await?;
        let mut items = vec![];
        Item::collect(&worker.document_symbols(&uri).await?, &mut items);
        let doc = Arc::new(Document { uri, text, items });
        self.files.insert(path, doc.clone());
        Ok(doc)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Token<'a> {
    pub text: &'a str,
    pub at: Point,
}

fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Consume a comment or literal as a unit so text inside one cannot be
/// mistaken for code. Keep literal tokens opaque (including the C ABI).
fn opaque(s: &str) -> Option<usize> {
    if s.starts_with("//") {
        return Some(s.find('\n').unwrap_or(s.len()));
    }
    if s.starts_with("/*") {
        let mut depth = 1;
        let mut i = 2;
        while i + 1 < s.len() {
            match &s.as_bytes()[i..i + 2] {
                b"/*" => depth += 1,
                b"*/" => depth -= 1,
                _ => {
                    i += 1;
                    continue;
                }
            }
            i += 2;
            if depth == 0 {
                return Some(i);
            }
        }
        return Some(s.len());
    }
    let literal = s.strip_prefix(['b', 'c']).unwrap_or(s);
    if let Some(raw) = literal.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        let body = raw[hashes..].strip_prefix('"')?;
        let closing = format!("\"{}", &raw[..hashes]);
        return Some(
            body.find(&closing)
                .map_or(s.len(), |i| s.len() - body.len() + i + closing.len()),
        );
    }
    let quote = literal.chars().next()?;
    if quote == '\'' {
        // Lifetimes and labels have no closing quote.
        let rest = &literal[1..];
        let first = rest.chars().next()?;
        if first != '\\' && !rest[first.len_utf8()..].starts_with('\'') {
            return Some(s.len() - rest.trim_start_matches(ident).len());
        }
    } else if quote != '"' {
        return None;
    }
    let mut chars = literal[1..].char_indices();
    while let Some((i, c)) = chars.next() {
        if c == quote {
            return Some(s.len() - literal.len() + i + 2);
        }
        if c == '\\' {
            chars.next();
        }
    }
    Some(s.len())
}

pub fn tokens(mut s: &str, mut at: Point) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    while let Some(c) = s.chars().next() {
        let len = opaque(s).unwrap_or_else(|| {
            if ident(c) {
                s.len() - s.trim_start_matches(ident).len()
            } else if s.starts_with("::") {
                2
            } else {
                c.len_utf8()
            }
        });
        let (token, rest) = s.split_at(len);
        if !c.is_whitespace() && !token.starts_with("//") && !token.starts_with("/*") {
            out.push(Token { text: token, at });
        }
        for c in token.chars() {
            if c == '\n' {
                at = (at.0 + 1, 1);
            } else {
                at.1 += 1;
            }
        }
        s = rest;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_nested_comments_and_preserves_character_columns() {
        let src = r##"fn λ<'a>(x: &'a str) { /* /* {} */ .await */
    "🦀\""; r#"print!()"#; 'x'; // unsafe {
    λ(x);
}"##;
        let tokens = tokens(src, (1, 1));
        assert!(
            !tokens
                .iter()
                .any(|t| matches!(t.text, "print" | "unsafe" | "await"))
        );
        assert_eq!(tokens.iter().rfind(|t| t.text == "λ").unwrap().at, (3, 5));
    }
}
