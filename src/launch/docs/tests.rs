use std::fs;
use std::os::unix::fs::PermissionsExt;

use crate::protocol::DocItemKind as Kind;

use super::test_support::{Temp, toolchain};
use super::*;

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
        format!(
            "metadata --format-version 1 --locked --offline --filter-platform {}\n",
            tc.host
        )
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
        let mut rust: crate::protocol::RustCapabilities = serde_json::from_value(serde_json::json!({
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

fn workspace(name: &str, lib: &str) -> (Temp, RealDocsBackend) {
    let temp = Temp::new();
    let root = &temp.0;
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), lib).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n[workspace]\n"),
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        format!("version = 4\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
    )
    .unwrap();
    let backend = RealDocsBackend::new(DocsBackendConfig {
        cache_dir: root.join("cache"),
    });
    (temp, backend)
}

#[tokio::test]
async fn offline_metadata_miss_preserves_the_cargo_error_and_suggests_fetching() {
    let (temp, backend) = workspace("missing", "");
    let mut tc = toolchain();
    tc.cargo_path = temp.0.join("cargo");
    fs::write(
        &tc.cargo_path,
        r#"#!/bin/sh
echo "$*" >> calls
echo "error: failed to download missing-crate v1.2.3" >&2
echo "attempting to make an HTTP request, but --offline was specified" >&2
exit 101
"#,
    )
    .unwrap();
    fs::set_permissions(&tc.cargo_path, fs::Permissions::from_mode(0o755)).unwrap();
    let err = backend
        .get_item(&temp.0, &Env::new(), &tc, "missing", 60, false)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("missing-crate v1.2.3") && err.contains("cargo fetch --locked"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("calls")).unwrap(),
        format!(
            "metadata --format-version 1 --locked --offline --filter-platform {}\n",
            tc.host
        )
    );
}

#[tokio::test]
async fn explicit_exports_beat_globs_in_either_order_and_through_other_globs() {
    let (temp, backend) = workspace(
        "exports",
        r#"
mod a { pub struct Thing; pub struct Other; }
mod b { pub use super::source::Thing; }
mod source { pub enum Thing { Chosen } }
pub use a::*;
pub use b::Thing;
pub mod reverse {
    pub use super::b::Thing;
    pub use super::a::*;
}
mod facade {
    pub use super::a::*;
    pub use super::source::Thing;
}
pub mod nested { pub use super::facade::*; }
"#,
    );
    let tc = toolchain();
    let env = Env::new();
    for module in ["exports", "exports::reverse", "exports::nested"] {
        let item = backend
            .get_item(&temp.0, &env, &tc, &format!("{module}::Thing"), 60, false)
            .await
            .unwrap()
            .item
            .unwrap();
        assert_eq!(item.kind, Kind::Enum, "{module}");
        assert_eq!(item.children[0].name, "Chosen");
        assert!(
            backend
                .get_item(&temp.0, &env, &tc, &format!("{module}::Other"), 60, false)
                .await
                .unwrap()
                .found
        );
    }
}

#[tokio::test]
async fn oauth2_recursive_secret_type_is_public_at_its_invocation() {
    let (temp, backend) = workspace("oauth2", "mod types; pub use crate::types::AccessToken;");
    let source = include_str!("fixtures/oauth2_types.rs");
    fs::write(temp.0.join("src/types.rs"), source).unwrap();
    let line = source
        .lines()
        .position(|l| l.starts_with("new_secret_type!"))
        .unwrap()
        + 1;
    let origin = format!("src/types.rs:{line}");
    let tc = toolchain();
    let env = Env::new();
    let get = |path| backend.get_item(&temp.0, &env, &tc, path, 60, true);
    let token = get("oauth2::AccessToken").await.unwrap();
    assert!(token.found, "{token:?}");
    let token = token.item.unwrap();
    assert_eq!(token.kind, Kind::Struct);
    assert_eq!(
        token.docs.as_deref(),
        Some("Access token returned by the token endpoint and used to access protected resources.")
    );
    assert_eq!(token.source.as_ref(), Some(&origin));
    assert!(token.trait_impls.iter().any(|t| t == "Debug"));
    assert_eq!(token.methods.len(), 3);
    for (name, expected) in [
        (
            "new",
            "Create a new `AccessToken` to wrap the given `String`.",
        ),
        (
            "secret",
            "Get the secret contained within this `AccessToken`.",
        ),
        (
            "into_secret",
            "Get the secret contained within this `AccessToken`.",
        ),
    ] {
        let method = token.methods.iter().find(|m| m.name == name).unwrap();
        assert_eq!(method.summary.as_deref(), Some(expected));
        assert_eq!(method.source.as_ref(), Some(&origin));
    }
    let method = get("oauth2::AccessToken::secret").await.unwrap();
    assert!(method.found, "{method:?}");
    let method = method.item.unwrap();
    assert_eq!(method.kind, Kind::Method);
    assert_eq!(method.source.as_ref(), Some(&origin));
    assert_eq!(
        method.signature.as_deref(),
        Some("pub fn secret(&self) -> &String")
    );
    assert_eq!(
        method.docs.as_deref(),
        Some(
            "Get the secret contained within this `AccessToken`.\n\n# Security Warning\n\nLeaking this value may compromise the security of the OAuth2 flow."
        )
    );
}

#[tokio::test]
async fn unresolved_local_reexports_explain_misses_without_suggesting_them() {
    let (temp, backend) = workspace(
        "doc-test",
        r#"
mod generated { external_proc_macro!(); }
pub use crate::generated::Token;
pub use self::generated::TokenBuilder;
pub use generated::TokenRecord;
pub struct Tokenizer;
pub mod nested {
    pub use super::generated::Token as OtherToken;
}
"#,
    );
    let tc = toolchain();
    let env = Env::new();
    let get = |path| backend.get_item(&temp.0, &env, &tc, path, 60, false);
    for (path, target) in [
        (" ::doc-test::Token:: ", "crate::generated::Token"),
        ("doc_test::TokenBuilder", "self::generated::TokenBuilder"),
        (
            "doc_test::nested::OtherToken::new",
            "super::generated::Token",
        ),
    ] {
        let miss = get(path).await.unwrap();
        assert!(!miss.found);
        let note = miss.note.unwrap();
        assert!(note.contains(target) && note.contains("rust_context search_api"));
        for suggestion in miss.suggestions {
            assert_eq!(suggestion, "doc_test::Tokenizer");
        }
    }
    let miss = get("doc_test::Token").await.unwrap();
    assert_eq!(miss.suggestions, ["doc_test::Tokenizer"]);
    let root = get("doc_test").await.unwrap().item.unwrap();
    assert_eq!(root.children.len(), 2);
    assert!(
        root.children
            .iter()
            .all(|c| c.name == "Tokenizer" || c.name == "nested")
    );
}

#[tokio::test]
async fn batch_preserves_order_duplicates_and_origins_and_enforces_limit_before_metadata() {
    let temp = Temp::new();
    let root = temp.0.join("ws");
    let dep = temp.0.join("dep-lib");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname='dep-lib'\nversion='0.1.0'\nedition='2024'\n",
    )
    .unwrap();
    fs::write(dep.join("src/lib.rs"), "pub trait Serialize {}\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[workspace]\n[package]\nname='demo-protocol'\nversion='0.1.0'\nedition='2024'\n[dependencies]\ndep-lib={{path={:?}}}\n",
            dep
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "/// Exact identity.\npub struct CheckSpec { pub ok: bool, pub extra: u8 }\n",
    )
    .unwrap();
    let backend = RealDocsBackend::new(DocsBackendConfig {
        cache_dir: temp.0.join("cache"),
    });
    let mut tc = toolchain();
    assert!(
        std::process::Command::new(&tc.cargo_path)
            .args(["generate-lockfile", "--offline"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success()
    );
    tc.sysroot = temp.0.clone();
    let src = std_src(&tc.sysroot, "std");
    fs::create_dir_all(src.parent().unwrap()).unwrap();
    fs::write(src, "pub struct Marker;").unwrap();
    let env = Env::new();
    let paths = [
        "demo-protocol::CheckSpec",
        "::std::Marker",
        "dep_lib::Serialize",
        "demo_protocol::CheckSpelling",
        "demo-protocol::CheckSpec",
        "core::missing",
        "missing_crate::Thing",
    ]
    .map(str::to_owned);
    let batch = backend
        .get_items(&root, &env, &tc, &paths, 1, false)
        .await
        .unwrap();
    assert_eq!(batch.items.len(), paths.len());
    for (entry, path) in batch.items.iter().zip(&paths) {
        assert_eq!(&entry.path, path);
        let single = backend
            .get_item(&root, &env, &tc, path, 1, false)
            .await
            .unwrap();
        assert_eq!(entry.found, single.found);
        assert_eq!(entry.item, single.item);
        assert_eq!(entry.note, single.note);
        assert_eq!(entry.suggestions, single.suggestions);
    }
    for (i, origin) in [
        DocOrigin::Workspace,
        DocOrigin::Stdlib,
        DocOrigin::Dependency,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(batch.items[i].item.as_ref().unwrap().origin, origin);
    }
    assert!(!batch.items[3].found);
    assert_eq!(batch.items[5].note.as_deref(), Some(NO_SRC));
    let absent = temp.0.join("not-a-workspace");
    let std_only = vec!["std::Marker".to_owned(); 32];
    let batch = backend
        .get_items(&absent, &env, &tc, &std_only, 60, false)
        .await
        .unwrap();
    assert_eq!(batch.items.len(), 32);
    assert!(batch.items.iter().all(|entry| entry.found));
    let oversized = vec!["workspace::Thing".to_owned(); 33];
    let error = backend
        .get_items(&absent, &env, &tc, &oversized, 60, false)
        .await
        .unwrap_err();
    assert!(matches!(error, BackendError::Execution(msg) if msg == "batch docs limit is 32 paths"));
}

#[tokio::test]
async fn macro_scope_follows_source_order_and_module_boundaries() {
    let (temp, backend) = workspace(
        "scopes",
        r#"make!(TooEarly);
macro_rules! make { ($n:ident) => { pub struct $n; } }
imported!(TooEarly);
#[macro_use] mod definitions;
pub mod inner {
    make!(Inherited);
    macro_rules! make { ($n:ident) => { pub enum $n { Value } } }
    make!(Shadowed);
    imported!(FromFile);
    macro_rules! hidden { () => { pub struct Leaked; } }
}
hidden!();
make!(Outer);
imported!(First);
#[macro_use] mod inline {
    macro_rules! imported { ($n:ident) => { pub trait $n { fn run(&self); } } }
}
imported!(Second);
crate::exported!(Third);
pub mod child;
"#,
    );
    fs::write(
        temp.0.join("src/definitions.rs"),
        r#"
macro_rules! imported { ($name:ident) => { make![$name]; } }
#[macro_export] macro_rules! exported { ($name:ident) => { pub fn $name() {} } }
"#,
    )
    .unwrap();
    fs::write(temp.0.join("src/child.rs"), "make!(FromParent);").unwrap();
    let tc = toolchain();
    let env = Env::new();
    let get = |path| backend.get_item(&temp.0, &env, &tc, path, 60, true);
    for path in ["scopes::TooEarly", "scopes::Leaked"] {
        assert!(!get(path).await.unwrap().found);
    }
    for (path, kind, source) in [
        ("scopes::inner::Inherited", Kind::Struct, "src/lib.rs:6"),
        ("scopes::inner::Shadowed", Kind::Enum, "src/lib.rs:8"),
        ("scopes::inner::FromFile", Kind::Enum, "src/lib.rs:9"),
        ("scopes::Outer", Kind::Struct, "src/lib.rs:13"),
        ("scopes::First", Kind::Struct, "src/lib.rs:14"),
        ("scopes::Second::run", Kind::Method, "src/lib.rs:18"),
        ("scopes::Third", Kind::Function, "src/lib.rs:19"),
        ("scopes::exported", Kind::Macro, "src/definitions.rs:3"),
        ("scopes::child::FromParent", Kind::Struct, "src/child.rs:1"),
    ] {
        let reply = get(path).await.unwrap();
        assert!(reply.found, "{path}: {reply:?}");
        let item = reply.item.unwrap();
        assert_eq!(item.kind, kind, "{path}");
        assert_eq!(item.source.as_deref(), Some(source));
    }
}

#[tokio::test]
async fn nested_bitflags_style_repetitions_and_rust_fragments() {
    let (temp, backend) = workspace(
        "generated",
        r#"
macro_rules! bitflags {
    (
        $(#[$outer:meta])*
        $vis:vis struct $name:ident: $ty:ty {
            $(
                $(#[$inner:ident $($args:tt)*])*
                const $flag:ident = $value:expr;
            )+
        }
        $($tail:tt)*
    ) => {
        $(#[$outer])* $vis struct $name($ty);
        impl $name {
            $(
                $(#[$inner $($args)*])*
                pub fn $flag() -> $ty { $value }
            )+
        }
        bitflags! { $($tail)* }
    };
    () => {};
}
bitflags! {
    /// Flags API.
    #[derive(Debug)]
    pub struct Flags: u32 {
        /// First flag.
        #[inline]
        const first = 1 << 0;
        const second = 1 << 1;
    }
    struct Hidden: u32 { const internal = 0; }
    pub struct More: u64 { const last = 4; }
}
macro_rules! typed {
    (@make $id:ident ($p:path, $lt:lifetime, $pat:pat) [$b:block] $stmt:stmt; $item:item
            $( $method:ident : $ty:ty $(= $doc:literal)? ),+ $(,)?) => {
        $item
        pub struct $id;
        impl $p for $id {}
        impl $id {
            $( $(#[doc = $doc])? pub fn $method(&$lt self) -> $ty {
                $stmt;
                match 0 { $pat => $b, _ => unreachable!() }
            } )+
        }
    };
    ($($other:tt)*) => { pub struct WrongArm; };
}
typed!(@make Value (std::fmt::Debug, 'static, 0 | 1) [{ None }] let x = 1;
       pub enum Mode { On, Off }
       read: Result<u32, String> = "Read it.", write: Option<i32>,);
macro_rules! single_tt {
    ($op:tt, $lt:tt) => {
        #[doc = concat!(stringify!($op), " ", stringify!($lt))]
        pub struct Single;
    }
}
single_tt!(=>, 'static);
#[doc = concat!("A ", stringify!(Value), " ", concat!(2, '!', true), ".")]
pub struct Plain;
"#,
    );
    let tc = toolchain();
    let env = Env::new();
    let get = |path| backend.get_item(&temp.0, &env, &tc, path, 60, true);
    for path in ["generated::Hidden", "generated::WrongArm"] {
        assert!(!get(path).await.unwrap().found);
    }
    for (path, docs) in [
        ("generated::Flags", Some("Flags API.")),
        ("generated::Flags::first", Some("First flag.")),
        ("generated::Flags::second", None),
        ("generated::More::last", None),
        ("generated::Value::read", Some("Read it.")),
        ("generated::Value::write", None),
        ("generated::Mode::On", None),
        ("generated::Plain", Some("A Value 2!true.")),
        ("generated::Single", Some("=> 'static")),
    ] {
        let reply = get(path).await.unwrap();
        assert!(reply.found, "{path}: {reply:?}");
        assert_eq!(reply.item.unwrap().docs.as_deref(), docs);
    }
    assert_eq!(
        get("generated::Value")
            .await
            .unwrap()
            .item
            .unwrap()
            .trait_impls,
        ["Debug"]
    );
}

#[tokio::test]
async fn macro_limits_apply_across_recursion_and_preserve_siblings() {
    let lib = r#"
macro_rules! forever { () => { forever!(); } }
forever!();
macro_rules! chain {
    ($head:ident $(,$tail:ident)*) => { pub struct $head; chain!($($tail),*); };
    () => {};
}
chain!(One, Two, Three, Four, Five, Six, Seven, Eight, Nine);
macro_rules! duplicate {
    ($value:literal) => {
        #[doc = concat!($value, $value)]
        pub struct TooLarge;
    }
}
duplicate!("PAYLOAD");
macro_rules! sibling { ($n:ident, $v:literal) => { #[doc = $v] pub struct $n; } }
macro_rules! branch {
    ($v:literal) => { sibling!(First, $v); sibling!(Second, $v); }
}
branch!("BRANCH");
macro_rules! empty { ($($v:vis)*) => { pub struct Empty; } }
empty!(not_visibility);
macro_rules! partial { () => { unsupported syntax; pub struct Survivor; } }
partial!();
pub struct After;
"#
    .replace("PAYLOAD", &"x".repeat(33 * 1024))
    .replace("BRANCH", &"x".repeat(20 * 1024));
    let (temp, backend) = workspace("limits", &lib);
    let tc = toolchain();
    let env = Env::new();
    let get = |path| backend.get_item(&temp.0, &env, &tc, path, 60, true);
    for path in [
        "limits::Eight",
        "limits::Survivor",
        "limits::After",
        "limits::First",
    ] {
        assert!(get(path).await.unwrap().found, "{path}");
    }
    for path in [
        "limits::Nine",
        "limits::TooLarge",
        "limits::Empty",
        "limits::Second",
    ] {
        assert!(!get(path).await.unwrap().found, "{path}");
    }
}

#[tokio::test]
async fn capabilities_advertise_batch_and_rename_but_only_trusted_workspace_hooks() {
    let (temp, backend) = workspace("example", "");
    let tc = toolchain();
    let env = Env::new();
    let capabilities =
        |trusted| backend.capabilities(Some(&temp.0), &env, trusted, Some(&tc), true, false);
    for (configured, trusted) in [(false, true), (true, false), (true, true)] {
        if configured {
            fs::write(temp.0.join(".erythro.toml"), "[test]\nsetup = ['prepare']").unwrap();
        }
        let info = capabilities(trusted).await.unwrap();
        let summary = |name| {
            info.capabilities
                .iter()
                .find(|e| e.name == name)
                .unwrap()
                .summary
                .as_str()
        };
        assert!(summary("docs").contains("erythro docs PATH1 PATH2"));
        assert!(summary("docs").contains(r#"action: "items""#));
        assert!(summary("docs").contains("crate@version::Item"));
        assert!(summary("check").contains("--deny-warnings"));
        assert!(summary("check").contains("deny_warnings: true"));
        assert!(summary("navigate").contains("erythro context rename"));
        assert!(summary("navigate").contains(r#"kind: "rename""#));
        assert_eq!(
            summary("test").contains(".erythro.toml"),
            configured && trusted
        );
    }
}
