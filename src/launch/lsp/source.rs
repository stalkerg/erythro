//! One-based scalar source ranges and the negotiated LSP position codec.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::backends::BackendError;
use serde_json::{Value, json};

use crate::launch::lsp::{LspWorker, mapping};

pub type Point = (u32, u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionEncoding {
    Utf8,
    Utf16,
    Utf32,
}

impl PositionEncoding {
    // Reject offsets inside a UTF-8 sequence or UTF-16 surrogate pair.
    fn prefix(self, line: &str, mut units: u32) -> Option<&str> {
        if self == Self::Utf8 {
            return line.get(..units as usize);
        }
        let mut bytes = 0;
        for c in line.chars() {
            if units == 0 {
                break;
            }
            let width = if self == Self::Utf16 {
                c.len_utf16()
            } else {
                1
            };
            units = units.checked_sub(width as u32)?;
            bytes += c.len_utf8();
        }
        (units == 0).then_some(&line[..bytes])
    }

    fn to_lsp_character(self, line: &str, col: u32) -> Option<u32> {
        let scalars = col.checked_sub(1)?;
        let prefix = Self::Utf32.prefix(line, scalars)?;
        match self {
            Self::Utf8 => u32::try_from(prefix.len()).ok(),
            Self::Utf16 => u32::try_from(prefix.encode_utf16().count()).ok(),
            Self::Utf32 => Some(scalars),
        }
    }

    fn scalar_column(self, line: &str, character: u32) -> Option<u32> {
        if self == Self::Utf32 {
            return character.checked_add(1);
        }
        let prefix = self.prefix(line, character)?;
        u32::try_from(prefix.chars().count()).ok()?.checked_add(1)
    }
}

/// Keep server-to-server positions in wire units, including definition targets
/// that we must not open (e.g. dependencies during effect inspection).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

impl LspPosition {
    pub fn parse(pos: &Value) -> Option<Self> {
        Some(Self {
            line: u32::try_from(pos["line"].as_u64()?).ok()?,
            character: u32::try_from(pos["character"].as_u64()?).ok()?,
        })
    }

    pub fn point(self, source: Option<&Source>) -> Option<Point> {
        let col = if let Some(source) = source
            && let Some(line) = source.line(self.line)
        {
            source.encoding.scalar_column(line, self.character)?
        } else {
            // A navigation result can outlive its file or line.
            self.character.checked_add(1)?
        };
        Some((self.line.checked_add(1)?, col))
    }

    pub fn params(self, uri: &str) -> Value {
        json!({"textDocument":{"uri":uri}, "position":{"line":self.line, "character":self.character}})
    }
}

/// Index a snapshot once, rather than rescanning it for every symbol or edit.
pub struct Source {
    pub text: String,
    pub encoding: PositionEncoding,
    starts: Vec<usize>,
}

impl Source {
    pub fn new(text: String, encoding: PositionEncoding) -> Self {
        let starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            text,
            encoding,
            starts,
        }
    }

    pub fn line(&self, line: u32) -> Option<&str> {
        let index = line as usize;
        let start = *self.starts.get(index)?;
        let end = self
            .starts
            .get(index + 1)
            .map_or(self.text.len(), |i| i - 1);
        let line = &self.text[start..end];
        Some(line.strip_suffix('\r').unwrap_or(line))
    }

    pub fn to_lsp(&self, (line, col): Point) -> Option<LspPosition> {
        let line = line.checked_sub(1)?;
        let character = self.encoding.to_lsp_character(self.line(line)?, col)?;
        Some(LspPosition { line, character })
    }

    fn offset(&self, line: u32, units: u32, encoding: PositionEncoding) -> Option<usize> {
        let prefix = encoding.prefix(self.line(line)?, units)?;
        Some(self.starts[line as usize] + prefix.len())
    }

    pub fn lsp_offset(&self, pos: LspPosition) -> Option<usize> {
        self.offset(pos.line, pos.character, self.encoding)
    }
}

#[derive(Debug)]
pub struct Item {
    pub kind: &'static str,
    pub name: String,
    pub name_at: LspPosition,
    pub start: Point,
    pub end: Point,
}

impl Item {
    fn collect(items: &Value, source: &Source, out: &mut Vec<Self>) {
        for item in items.as_array().into_iter().flatten() {
            let range = &item["range"];
            if let (Some(name), Some(kind), Some(start), Some(end), Some(name_at)) = (
                item["name"].as_str(),
                item["kind"].as_u64(),
                mapping::position(&range["start"], Some(source)),
                mapping::position(&range["end"], Some(source)),
                LspPosition::parse(&item["selectionRange"]["start"]),
            ) {
                out.push(Self {
                    kind: mapping::symbol_kind(kind),
                    name: name.into(),
                    name_at,
                    start,
                    end,
                });
            }
            Self::collect(&item["children"], source, out);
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
    pub path: PathBuf,
    pub uri: String,
    pub source: Source,
    pub items: Vec<Item>,
    pub generation: Option<u64>,
    pub digest: Option<String>,
}

impl Document {
    pub fn enclosing_fn(&self, point: Point) -> Option<&Item> {
        self.items
            .iter()
            .rev()
            .find(|i| i.is_fn() && i.contains(point))
    }

    pub fn body(&self, item: &Item) -> Option<&str> {
        let offset = |(line, col): Point| {
            self.source
                .offset(line - 1, col - 1, PositionEncoding::Utf32)
        };
        self.source.text.get(offset(item.start)?..offset(item.end)?)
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
            if worker.document_generation(&doc.path) != doc.generation {
                return Err(BackendError::Execution(
                    crate::launch::lsp::worker::STALE_DOCUMENT_ERROR.into(),
                ));
            }
            return Ok(doc.clone());
        }
        let path = tokio::fs::canonicalize(path).await?;
        if let Some(doc) = self.files.get(&path) {
            if worker.document_generation(&doc.path) != doc.generation {
                return Err(BackendError::Execution(
                    crate::launch::lsp::worker::STALE_DOCUMENT_ERROR.into(),
                ));
            }
            return Ok(doc.clone());
        }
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
        let (uri, source, generation, digest) = worker.sync_source_versioned(&path).await?;
        let mut items = vec![];
        let symbols = worker
            .document_symbols(&uri, generation.map(|g| (path.as_path(), g)))
            .await?;
        Item::collect(&symbols, &source, &mut items);
        let doc = Arc::new(Document {
            path: path.clone(),
            uri,
            source,
            items,
            generation,
            digest,
        });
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
