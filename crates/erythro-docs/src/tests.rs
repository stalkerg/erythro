use std::fs;
use std::os::unix::fs::PermissionsExt;

use erythro_protocol::DocItemKind as Kind;

use super::*;
use common::{Temp, toolchain};

#[test]
fn headers_docs_methods_and_reexports() {
    let module = parser::parse(
        r#"
//! Crate overview.
//!
//! More detail.
pub use inner::{A, B as C, nested::*};
/// Read items.
#[doc = "Contains no hidden fields."]
pub struct Reader<T> { pub count: usize, hidden: T }
impl<T> Reader<T> {
    /// Find one item.
    pub async fn get_item(&self, path: &str) -> Result<DocsItemResponse, BackendError> {
        unreachable!()
    }
    fn hidden() {}
}
impl<T> std::fmt::Debug for Reader<T> {}
pub trait Scan: Send { fn next(&mut self) -> Option<u8>; }
pub enum Color { Red, Blue }
pub type Word = u32;
pub const TOP: Word = 99;
pub static NAME: &str = "reader";
#[macro_export] macro_rules! read { () => {} }
pub fn open() -> Reader<i32> { unreachable!() }
fn not_public() {}
"#,
    );
    assert_eq!(module.docs, "Crate overview.\n\nMore detail.");
    assert_eq!(
        module.items[0].docs,
        "Read items.\nContains no hidden fields."
    );
    assert_eq!(module.items[0].signature, "pub struct Reader<T>");
    assert_eq!(module.items[0].members.len(), 1);
    assert_eq!(module.items[0].members[0].signature, "pub count: usize");
    assert_eq!(module.items[1].signature, "pub trait Scan: Send");
    assert_eq!(
        module.items[1].members[0].signature,
        "fn next(&mut self) -> Option<u8>"
    );
    assert_eq!(module.items[2].members.len(), 2);
    assert_eq!(module.items[3].signature, "pub type Word = u32");
    assert_eq!(module.items[4].signature, "pub const TOP: Word");
    assert_eq!(module.items[5].signature, "pub static NAME: &str");
    assert_eq!(module.items[6].kind, Kind::Macro);
    assert_eq!(module.items[7].signature, "pub fn open() -> Reader<i32>");
    assert_eq!(module.items.len(), 8);
    let methods = &module.implementations[0].methods;
    assert_eq!(methods.len(), 1);
    assert_eq!(
        methods[0].signature,
        "pub async fn get_item(&self, path: &str) -> Result<DocsItemResponse, BackendError>"
    );
    assert_eq!(methods[0].line, 11);
    assert_eq!(
        module.implementations[1].trait_name.as_deref(),
        Some("Debug")
    );
    assert_eq!(module.exports[1].alias.as_deref(), Some("C"));
    assert_eq!(module.exports[2].target, "inner::nested");
    assert!(module.exports[2].alias.is_none());
}

#[test]
fn unsupported_and_incomplete_syntax_preserve_sibling_docs() {
    for invalid in ["pub experimental syntax! {}", "unfinished! {"] {
        let text = format!(
            "//! Overview\n{invalid}\n/// A survivor\npub fn survives(x: u8) -> u8 {{ x }}"
        );
        assert!(syn::parse_file(&text).is_err());
        let parsed = parser::parse(&text);
        assert_eq!(parsed.docs, "Overview");
        assert_eq!(parsed.items[0].docs, "A survivor");
        assert_eq!(parsed.items[0].signature, "pub fn survives(x: u8) -> u8");
        assert_eq!(parsed.items[0].line, 4);
    }
}

#[tokio::test]
async fn module_tree_incremental_edits_and_boundaries() {
    let temp = Temp::new();
    let root = &temp.0;
    let src = root.join("src");
    let lib = src.join("lib.rs");
    let leaf = src.join("tree/deep/leaf.rs");
    fs::create_dir_all(leaf.parent().unwrap()).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='doc-test'\nversion='0.1.0'\nedition='2024'\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"doc-test\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        &lib,
        r#"//! Top level.
mod tree;
pub use tree::*;
#[path = "other.rs"] pub mod renamed;
pub mod missing;
pub mod generated;
#[path = "lib.rs"] mod cycle;
pub mod inline {
    //! Inside.
    pub fn hello() {}
}
"#,
    )
    .unwrap();
    fs::write(
        src.join("tree.rs"),
        "mod deep; pub use deep::{Foo, Bar as Baz};",
    )
    .unwrap();
    fs::write(src.join("tree/deep/mod.rs"), "mod leaf; pub use leaf::*;").unwrap();
    fs::write(&leaf, "/// Original.\npub struct Foo;\npub struct Bar; impl Clone for Foo {} impl Foo { pub fn get(&self) -> u8 { 0 } }").unwrap();
    fs::write(
        src.join("other.rs"),
        "//! Other.\npub enum Mode { First, Second }",
    )
    .unwrap();
    let generated = fs::File::create(src.join("generated.rs")).unwrap();
    generated.set_len(2 * 1024 * 1024 + 1).unwrap();
    let backend = RealDocsBackend::new(DocsBackendConfig {
        cache_dir: root.join("cache"),
    });
    let mut tc = toolchain();
    let env = Env::from([("REAL_CARGO".to_owned(), tc.cargo_path.display().to_string())]);
    tc.cargo_path = root.join("cargo");
    fs::write(
        &tc.cargo_path,
        "#!/bin/sh\necho \"$*\" >> calls\nexec \"$REAL_CARGO\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&tc.cargo_path, fs::Permissions::from_mode(0o755)).unwrap();
    let item = |path| backend.get_item(root, &env, &tc, path, 60, false);
    let foo = item("doc-test::Foo").await.unwrap().item.unwrap();
    assert_eq!(foo.summary.as_deref(), Some("Original."));
    assert_eq!(foo.source.as_deref(), Some("src/tree/deep/leaf.rs:2"));
    assert_eq!(foo.trait_impls, ["Clone"]);
    assert_eq!(foo.methods[0].signature, "pub fn get(&self) -> u8");
    assert!(item("doc_test::Baz").await.unwrap().found);
    assert!(item("doc_test::renamed::Mode").await.unwrap().found);
    assert_eq!(
        item("doc_test::renamed")
            .await
            .unwrap()
            .item
            .unwrap()
            .docs
            .as_deref(),
        Some("Other.")
    );
    assert_eq!(
        item("doc_test::inline")
            .await
            .unwrap()
            .item
            .unwrap()
            .docs
            .as_deref(),
        Some("Inside.")
    );
    assert!(!item("doc_test::tree::deep::Foo").await.unwrap().found);
    assert_eq!(backend.cache.parse_count(root, &lib), 5);

    fs::write(
        &leaf,
        "/// Updated!\npub struct Foo;\nimpl Foo { pub fn get(&self) -> u16 { 0 } }",
    )
    .unwrap();
    backend
        .invalidate_paths(root, std::slice::from_ref(&leaf))
        .await;
    let updated = item("doc_test::Foo::get").await.unwrap().item.unwrap();
    assert_eq!(
        updated.signature.as_deref(),
        Some("pub fn get(&self) -> u16")
    );
    assert_eq!(
        item("doc_test::Foo")
            .await
            .unwrap()
            .item
            .unwrap()
            .docs
            .as_deref(),
        Some("Updated!")
    );
    assert_eq!(backend.cache.parse_count(root, &lib), 6);
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        "metadata --format-version 1 --locked\n"
    );
    let modified = leaf.metadata().unwrap().modified().unwrap();
    fs::write(
        &leaf,
        "/// Changed!\npub struct Foo;\nimpl Foo { pub fn get(&self) -> u16 { 0 } }",
    )
    .unwrap();
    fs::File::open(&leaf)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    backend.invalidate_paths(root, &[]).await;
    assert_eq!(
        item("doc_test::Foo")
            .await
            .unwrap()
            .item
            .unwrap()
            .docs
            .as_deref(),
        Some("Changed!")
    );
    assert!(!item("doc_test::Baz").await.unwrap().found);
    assert_eq!(backend.cache.parse_count(root, &lib), 7);
    fs::remove_file(&leaf).unwrap();
    backend.invalidate_paths(root, &[leaf]).await;
    assert!(!item("doc_test::Foo").await.unwrap().found);
    assert_eq!(backend.cache.parse_count(root, &lib), 7);
}

#[test]
fn language_highlights_require_both_version_and_edition() {
    for (version, edition, chains, afit) in [
        ("rustc 1.74.0", "2021", false, false),
        ("1.85.0", "2024", false, true),
        ("1.88.0", "2021", false, true),
        ("rustc 1.100.0-nightly", "2024", true, true),
    ] {
        let mut rust: erythro_protocol::RustCapabilities = serde_json::from_value(serde_json::json!({
            "rustc_version":version, "rust_src_available":false,
            "workspace_crates":[{"name":"p","version":"1","origin":"workspace","edition":edition}]
        })).unwrap();
        capabilities::describe(&mut rust);
        let features = rust.language_features.join(", ");
        assert_eq!(features.contains("let chains"), chains);
        assert_eq!(features.contains("AFIT"), afit);
        assert!(features.contains("OnceLock"));
    }
}
