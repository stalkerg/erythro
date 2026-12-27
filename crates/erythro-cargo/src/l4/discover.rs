//! Lexical discovery, not macro expansion. Keep literals opaque except for
//! the ABI in an extern declaration. Line numbers are one-based.
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use erythro_protocol::{DiscoveredHarness, HarnessKind, VerifyDiscoverResponse};
use walkdir::WalkDir;

use crate::affected::WorkspaceGraph;

pub(super) fn scan(
    root: &Path,
    graph: &WorkspaceGraph,
    packages: &[String],
) -> io::Result<VerifyDiscoverResponse> {
    let mut result = VerifyDiscoverResponse {
        revision_id: 0,
        harnesses: vec![],
        miri_candidate_packages: vec![],
        ffi_excluded_packages: vec![],
    };
    for krate in &graph.crates {
        if !packages.is_empty() && !packages.contains(&krate.name) {
            continue;
        }
        let dir = Path::new(&krate.manifest_path)
            .parent()
            .ok_or_else(|| io::Error::other("invalid member manifest path"))?;
        let mut ffi = graph.sys_dependents.contains(&krate.name);
        // Stop at nested packages: their sources must not classify a parent.
        let files = WalkDir::new(dir)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                e.depth() == 0
                    || !e.file_type().is_dir()
                    || (!matches!(e.file_name().to_str(), Some("target" | ".git" | ".erythro"))
                        && !e.path().join("Cargo.toml").is_file())
            });
        for entry in files {
            let entry = entry?;
            let file = entry.path();
            if !entry.file_type().is_file() || file.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let source = std::fs::read_to_string(file)?;
            let build = file.ends_with("build.rs")
                || krate.targets.iter().any(|t| {
                    Path::new(&t.src_path) == file && t.kinds.iter().any(|k| k == "custom-build")
                });
            let relative = file.strip_prefix(root).unwrap_or(file).to_string_lossy();
            ffi |= inspect(&source, build, |kind, name, line| {
                result.harnesses.push(DiscoveredHarness {
                    kind,
                    package: krate.name.clone(),
                    name: name.into(),
                    file: relative.to_string(),
                    line,
                });
            });
        }
        if ffi {
            result.ffi_excluded_packages.push(krate.name.clone());
        } else {
            result.miri_candidate_packages.push(krate.name.clone());
        }
    }
    Ok(result)
}

fn ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn token_len(s: &str) -> usize {
    if s.starts_with("//") {
        return s.find('\n').unwrap_or(s.len());
    }
    if s.starts_with("/*") {
        let (mut depth, mut i) = (1, 2);
        while let Some(pair) = s.as_bytes().get(i..i + 2) {
            match pair {
                b"/*" => depth += 1,
                b"*/" => depth -= 1,
                _ => {
                    i += 1;
                    continue;
                }
            }
            i += 2;
            if depth == 0 {
                return i;
            }
        }
        return s.len();
    }
    let literal = s.strip_prefix(['b', 'c']).unwrap_or(s);
    if let Some(raw) = literal.strip_prefix('r') {
        let hashes = raw.len() - raw.trim_start_matches('#').len();
        if let Some(body) = raw[hashes..].strip_prefix('"') {
            let end = format!("\"{}", &raw[..hashes]);
            return body
                .find(&end)
                .map_or(s.len(), |i| s.len() - body.len() + i + end.len());
        }
    }
    if let Some(quote @ ('"' | '\'')) = literal.chars().next() {
        let body = &literal[1..];
        // A lifetime or label has no closing apostrophe.
        if quote == '\'' && body.starts_with(ident) && body.chars().nth(1) != Some('\'') {
            return s.len() - body.trim_start_matches(ident).len();
        }
        let mut chars = body.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == quote {
                return s.len() - body.len() + i + 1;
            }
            if c == '\\' {
                chars.next();
            }
        }
        return s.len();
    }
    if s.starts_with("::") {
        2
    } else if s.starts_with(ident) {
        s.len() - s.trim_start_matches(ident).len()
    } else {
        s.chars().next().unwrap().len_utf8()
    }
}

fn tokens(mut src: &str) -> impl Iterator<Item = (&str, u32)> {
    let mut line = 1;
    std::iter::from_fn(move || {
        while !src.is_empty() {
            let (word, rest) = src.split_at(token_len(src));
            src = rest;
            let start = line;
            line += word.bytes().filter(|b| *b == b'\n').count() as u32;
            if !word.starts_with(char::is_whitespace)
                && !word.starts_with("//")
                && !word.starts_with("/*")
            {
                return Some((word, start));
            }
        }
        None
    })
}

#[derive(Default)]
struct Scope {
    function: Option<usize>,
    cfg_loom: bool,
    proptest: bool,
}

#[derive(Default)]
struct Attributes {
    kind: Option<HarnessKind>,
    cfg_loom: bool,
    test: bool,
}

fn inspect(source: &str, build: bool, mut found: impl FnMut(HarnessKind, &str, u32)) -> bool {
    let (words, lines): (Vec<_>, Vec<_>) = tokens(source).unzip();
    let mut scopes = Vec::<Scope>::new();
    let mut attrs = Attributes::default();
    let mut function = None;
    let mut harnesses = BTreeMap::new();
    let mut ffi = false;
    let mut file_loom = false;
    for i in 0..words.len() {
        let in_loom = file_loom || scopes.last().is_some_and(|scope| scope.cfg_loom);
        match &words[i..] {
            ["extern", "\"C\"" | "\"C-unwind\"", ..]
            | ["#", "[", "link", "(", ..]
            | ["libc", "::", ..] => ffi = true,
            ["cc", "::", "Build", ..] if build => ffi = true,
            ["#", "[", "kani", "::", "proof", ..] => attrs.kind = Some(HarnessKind::Kani),
            ["#", "[", "proptest", ..] => attrs.kind = Some(HarnessKind::Proptest),
            ["#", "[", "test", ..] => attrs.test = true,
            ["#", "[", "cfg", "(", "loom", ")", ..] => attrs.cfg_loom = true,
            ["#", "!", "[", "cfg", "(", "loom", ")", ..] => {
                if let Some(scope) = scopes.last_mut() {
                    scope.cfg_loom = true;
                } else {
                    file_loom = true;
                }
            }
            ["fn", name, ..] if name.starts_with(ident) => {
                function = Some(i + 1);
                let kind = if scopes.last().is_some_and(|s| s.proptest) {
                    Some(HarnessKind::Proptest)
                } else if attrs.test && (in_loom || attrs.cfg_loom) {
                    Some(HarnessKind::Loom)
                } else {
                    attrs.kind
                };
                if let Some(kind) = kind {
                    harnesses.insert(i + 1, kind);
                }
            }
            ["{", ..] => {
                scopes.push(Scope {
                    function: function.take(),
                    cfg_loom: in_loom || attrs.cfg_loom,
                    proptest: words[..i].ends_with(&["proptest", "!"]),
                });
                attrs = Attributes::default();
            }
            ["}", ..] | [";", ..] => {
                if words[i] == "}" {
                    scopes.pop();
                }
                attrs = Attributes::default();
                function = None;
            }
            ["loom", "::", "model", "(", ..] => {
                if let Some(index) = scopes.iter().rev().find_map(|s| s.function) {
                    harnesses.entry(index).or_insert(HarnessKind::Loom);
                }
            }
            _ => {}
        }
    }
    for (index, kind) in harnesses {
        found(kind, words[index], lines[index]);
    }
    ffi
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_scopes_attributes_and_opaque_text() {
        let source = r###"// #[kani::proof] fn fake() {}
/* nested /* proptest! { fn hidden() {} } */ #[link(name = "skip")] */
const FAKE: &str = r##" " } #[proptest] fn fake() { libc::foo(); }"##;
fn ordinary<'a>(s: &'a str) { let x = '"'; let _ = "loom::model( \""; }
proptest::proptest! { #[test] fn first(x in 0..5) {}
    fn second(y in 1..8) { let _ = '🦀'; } }
#[proptest] pub fn third() {}
fn check() { if ok() { loom :: model (|| {}); } loom::model(|| {}); }
#[cfg(loom)] mod tests { fn helper() {} #[test] fn race() {} }
#[test] fn ordinary_test() {}
#[kani::proof]
#[kani::unwind(3)] pub fn prove() {}"###;
        let mut harnesses = vec![];
        let ffi = inspect(source, false, |kind, name, line| {
            harnesses.push((kind, name.to_owned(), line));
        });
        use HarnessKind::*;
        assert!(!ffi);
        assert_eq!(
            harnesses,
            [
                (Proptest, "first".into(), 5),
                (Proptest, "second".into(), 6),
                (Proptest, "third".into(), 7),
                (Loom, "check".into(), 8),
                (Loom, "race".into(), 9),
                (Kani, "prove".into(), 12),
            ]
        );
    }

    #[test]
    fn only_ffi_evidence_excludes_a_package() {
        let ffi = |src: &str, build| inspect(src, build, |_, _, _| {});
        assert!(ffi("unsafe extern /* ABI */ \"C\" {}", false));
        assert!(ffi("#[link(name = \"z\")]", false));
        assert!(ffi("unsafe { libc :: getpid() }", false));
        assert!(ffi("cc::Build::new()", true));
        assert!(!ffi("cc::Build::new()", false));
        assert!(!ffi(
            "unsafe fn add(ptr: *mut u8) { unsafe { *ptr += 1 }; }",
            false
        ));
        assert!(!ffi("fn ordinary() {} // libc::getpid()", false));
    }
}
