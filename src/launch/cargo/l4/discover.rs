//! Lexical discovery, not macro expansion. Keep literals opaque except for
//! the ABI in an extern declaration. Line numbers are one-based.
use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use crate::protocol::{DiscoveredHarness, HarnessKind, VerifyDiscoverResponse};
use walkdir::WalkDir;

use crate::launch::cargo::affected::WorkspaceGraph;
use crate::launch::cargo::rust_source::{ident, tokens};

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
                    name,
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

#[derive(Default)]
struct Scope<'a> {
    module: Option<&'a str>,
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

fn qualified(scopes: &[Scope<'_>], name: &str) -> String {
    scopes
        .iter()
        .filter_map(|scope| scope.module)
        .chain([name])
        .collect::<Vec<_>>()
        .join("::")
}

fn inspect(source: &str, build: bool, mut found: impl FnMut(HarnessKind, String, u32)) -> bool {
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
                    harnesses.insert(i + 1, (kind, qualified(&scopes, name)));
                }
            }
            ["{", ..] => {
                scopes.push(Scope {
                    module: match &words[..i] {
                        [.., "mod", name] | [.., "mod", "r", "#", name] => Some(name),
                        _ => None,
                    },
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
                    harnesses
                        .entry(index)
                        .or_insert_with(|| (HarnessKind::Loom, qualified(&scopes, words[index])));
                }
            }
            _ => {}
        }
    }
    for (index, (kind, name)) in harnesses {
        found(kind, name, lines[index]);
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
            harnesses.push((kind, name, line));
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
                (Loom, "tests::race".into(), 9),
                (Kani, "prove".into(), 12),
            ]
        );
    }

    #[test]
    fn nested_modules_qualify_all_harness_forms_without_leaking_to_siblings() {
        let source = r#"
            pub mod outer {
                mod prop {
                    proptest! { fn roundtrip(x in 0..5) {} }
                    #[proptest] fn direct() {}
                }
                mod concurrent { fn nested() { if ready() { loom::model(|| {}); } } }
                #[kani::proof] fn theorem() {}
            }
            #[cfg(loom)] mod other { #[test] fn roundtrip() {} }
            #[kani::proof] fn top_level() {}
        "#;
        let mut names = vec![];
        inspect(source, false, |_, name, _| names.push(name));
        assert_eq!(
            names,
            [
                "outer::prop::roundtrip",
                "outer::prop::direct",
                "outer::concurrent::nested",
                "outer::theorem",
                "other::roundtrip",
                "top_level",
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
