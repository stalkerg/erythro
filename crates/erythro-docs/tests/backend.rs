mod common;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use common::{Temp, toolchain};
use erythro_docs::{DocsBackendConfig, RealDocsBackend};
use erythro_protocol::{DocItemKind as Kind, DocOrigin, DocsBackend};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn backend(base: &Temp) -> RealDocsBackend {
    RealDocsBackend::new(DocsBackendConfig {
        cache_dir: base.0.join("cache"),
    })
}

#[tokio::test]
async fn discovery_without_trust_or_root_never_executes_cargo() {
    let tmp = Temp::new();
    let docs = backend(&tmp);
    let mut tc = toolchain();
    tc.cargo_path = tmp.0.join("cargo");
    tc.sysroot = tmp.0.join("absent");
    fs::write(
        &tc.cargo_path,
        "#!/bin/sh\necho called > \"$MARKER\"\nexit 1\n",
    )
    .unwrap();
    fs::write(
        tmp.0.join("rustc"),
        r#"#!/bin/sh
[ "$PWD" = "/" ] && [ "$RUSTUP_AUTO_INSTALL" = 0 ] || exit 1
case "$*" in
  "--version --verbose") echo "rustc 1.79.0"; echo "host: test-host";;
  "--print sysroot") echo "$PATH";;
esac
"#,
    )
    .unwrap();
    for name in ["rustc", "cargo"] {
        fs::set_permissions(tmp.0.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let marker = tmp.0.join("called");
    let env = BTreeMap::from([
        ("PATH".into(), tmp.0.display().to_string()),
        ("MARKER".into(), marker.display().to_string()),
    ]);
    let workspace = root();
    for (root, trusted, toolchain) in [
        (Some(workspace.as_path()), false, Some(&tc)),
        (None, true, Some(&tc)),
        (Some(workspace.as_path()), false, None),
    ] {
        let info = docs
            .capabilities(root, &env, trusted, toolchain, true, true)
            .await
            .unwrap();
        assert_eq!(info.trusted, trusted);
        assert_eq!(info.capabilities.len(), 10);
        assert_eq!(info.verdict_rules.len(), 5);
        assert!(
            info.host_tools
                .iter()
                .any(|t| t.name == "cargo" && t.available)
        );
        assert!(
            info.host_tools
                .iter()
                .any(|t| t.name == "cargo-nextest" && !t.available)
        );
        let rust = info.rust.unwrap();
        assert!(rust.workspace_crates.is_empty() && rust.direct_dependencies.is_empty());
        assert_eq!(
            rust.rust_src_hint.as_deref(),
            Some("rustup component add rust-src")
        );
        if toolchain.is_none() {
            assert_eq!(rust.host.as_deref(), Some("test-host"));
            assert_eq!(rust.sysroot.as_ref(), Some(&tmp.0));
        }
        assert!(!marker.exists());
    }
    let result = docs
        .capabilities(Some(&workspace), &env, true, Some(&tc), true, false)
        .await
        .unwrap();
    assert!(result.rust.is_none());
    assert!(!marker.exists());
    let missing = docs
        .get_item(&workspace, &env, &tc, "std::sync::OnceLock", 60, false)
        .await
        .unwrap();
    assert!(!missing.found);
    assert_eq!(
        missing.note.as_deref(),
        Some("rust-src component not installed; run: rustup component add rust-src")
    );
    assert!(!marker.exists());
}

#[tokio::test]
async fn trusted_workspace_capabilities_paths_and_ranked_search() {
    let tmp = Temp::new();
    let docs = backend(&tmp);
    let root = root();
    let tc = toolchain();
    let env = BTreeMap::new();
    let info = docs
        .capabilities(Some(&root), &env, true, Some(&tc), true, true)
        .await
        .unwrap();
    assert!(
        info.capabilities
            .iter()
            .any(|c| c.name == "docs" && c.mcp_tool.as_deref() == Some("rust_docs"))
    );
    let rust = info.rust.unwrap();
    assert_eq!(rust.editions, ["2024"]);
    assert!(rust.msrv.is_some());
    assert!(
        rust.language_features
            .iter()
            .any(|f| f.contains("let chains"))
    );
    assert!(
        rust.workspace_crates
            .iter()
            .any(|c| c.name == "erythro-protocol"
                && c.summary.as_deref().unwrap().contains("Shared protocol"))
    );
    for (name, feature) in [("clap", "derive"), ("tokio", "sync"), ("serde", "derive")] {
        let dep = rust
            .direct_dependencies
            .iter()
            .find(|d| d.name == name)
            .unwrap();
        assert!(dep.features.iter().any(|f| f == feature));
        assert!(dep.version.split('.').count() >= 3);
        assert!(!dep.indexed);
    }
    assert!(
        !rust
            .direct_dependencies
            .iter()
            .any(|d| d.name == "clap_builder")
    );
    assert!(!tmp.0.join("cache").exists());
    let local = docs
        .list_crates(&root, &env, &tc, false, false)
        .await
        .unwrap();
    assert!(local.dependencies.is_empty() && local.stdlib.is_empty());
    let rust_only = docs
        .capabilities(Some(&root), &env, true, Some(&tc), false, true)
        .await
        .unwrap();
    assert!(
        rust_only.capabilities.is_empty()
            && rust_only.host_tools.is_empty()
            && rust_only.verdict_rules.is_empty()
    );
    assert!(rust_only.rust.is_some());
    for path in [
        "erythro_protocol::CheckSpec",
        "erythro-protocol::CheckSpec",
        "erythro_protocol::types::CheckSpec",
    ] {
        let card = docs
            .get_item(&root, &env, &tc, path, 60, false)
            .await
            .unwrap()
            .item
            .unwrap();
        assert_eq!(card.kind, Kind::Struct);
        assert_eq!(card.origin, DocOrigin::Workspace);
        assert_eq!(card.signature.as_deref(), Some("pub struct CheckSpec"));
        assert!(card.docs.unwrap().contains("Exact identity"));
        assert!(
            card.source
                .unwrap()
                .starts_with("crates/erythro-protocol/src/types.rs:")
        );
        assert!(card.children.iter().any(|c| c.name == "command"));
        assert!(card.methods.iter().any(|m| m.name == "id"));
    }
    let limited = docs
        .get_item(&root, &env, &tc, "erythro_protocol", 2, false)
        .await
        .unwrap()
        .item
        .unwrap();
    assert!(limited.truncated);
    assert_eq!(limited.children.len(), 2);
    let miss = docs
        .get_item(&root, &env, &tc, "erythro_protocol::checksPe", 60, false)
        .await
        .unwrap();
    assert!(!miss.found && miss.suggestions.len() <= 5);
    assert!(
        miss.suggestions
            .contains(&"erythro_protocol::CheckSpec".into())
    );
    let ranked = docs
        .search(&root, &env, &tc, "checkSPEC", None, false, false, 5)
        .await
        .unwrap()
        .hits;
    assert_eq!(ranked[0].path, "erythro_protocol::CheckSpec");
    assert_eq!(ranked[0].matched_in, "name");
    assert!(ranked.len() <= 5);
    let hits = docs
        .search(
            &root,
            &env,
            &tc,
            "verifiCation EXACT",
            Some("erythro-protocol"),
            false,
            false,
            20,
        )
        .await
        .unwrap()
        .hits;
    assert!(
        hits.iter()
            .any(|hit| hit.path == "erythro_protocol::CheckSpec" && hit.matched_in == "docs")
    );
    assert!(!tmp.0.join("cache").exists());
}

#[tokio::test]
async fn locked_reexports_and_disk_cache_round_trip() {
    let tmp = Temp::new();
    let root = root();
    let tc = toolchain();
    let env = BTreeMap::new();
    let docs = backend(&tmp);
    let path = "serde::Serialize";
    let card = docs
        .get_item(&root, &env, &tc, path, 60, true)
        .await
        .unwrap()
        .item
        .unwrap();
    assert_eq!(card.path, path);
    assert_eq!(card.origin, DocOrigin::Dependency);
    assert_eq!(card.kind, Kind::Trait);
    assert!(card.docs.as_deref().is_some_and(|d| d.len() > 100));
    assert!(card.methods.iter().any(|m| m.name == "serialize"));
    let cache = tmp.0.join("cache");
    let files = || {
        fs::read_dir(&cache)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                assert_eq!(path.extension().unwrap(), "json");
                let time = path.metadata().unwrap().modified().unwrap();
                (path, time)
            })
            .collect::<BTreeMap<_, _>>()
    };
    let before = files();
    assert!(before.keys().any(|p| {
        p.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("serde-")
    }));
    drop(docs);
    let docs = backend(&tmp);
    assert_eq!(
        docs.get_item(&root, &env, &tc, path, 60, true)
            .await
            .unwrap()
            .item
            .unwrap(),
        card
    );
    assert_eq!(before, files());
    for path in before.keys() {
        fs::write(path, b"{incomplete").unwrap();
    }
    let recovered = backend(&tmp)
        .get_item(&root, &env, &tc, path, 60, true)
        .await
        .unwrap();
    assert_eq!(recovered.item.as_ref(), Some(&card));
    assert_eq!(files().len(), before.len());
    let hits = docs
        .search(
            &root,
            &env,
            &tc,
            "serialize",
            Some("serde"),
            false,
            false,
            3,
        )
        .await
        .unwrap()
        .hits;
    assert_eq!(hits[0].path, path);
    let parser = docs
        .get_item(&root, &env, &tc, "clap::Parser", 60, false)
        .await
        .unwrap()
        .item
        .unwrap();
    assert_eq!(parser.kind, Kind::Trait);
    assert!(parser.methods.iter().any(|m| m.name == "parse"));
    let sender = docs
        .get_item(&root, &env, &tc, "tokio::sync::watch::Sender", 60, false)
        .await
        .unwrap()
        .item
        .unwrap();
    assert_eq!(sender.kind, Kind::Struct);
    assert!(sender.methods.iter().any(|m| m.name == "send"));
}

#[tokio::test]
async fn installed_rust_src_has_real_docs_and_methods() {
    let tc = toolchain();
    if !tc
        .sysroot
        .join("lib/rustlib/src/rust/library/std/src/lib.rs")
        .is_file()
    {
        return;
    }
    let tmp = Temp::new();
    let docs = backend(&tmp);
    for (path, method) in [
        ("std::sync::OnceLock", "get_or_init"),
        ("core::pin::Pin", "new"),
        ("std::pin::Pin", "new"),
        ("alloc::vec::Vec", "new"),
        ("std::sync::Arc", "new"),
    ] {
        let result = docs
            .get_item(&root(), &BTreeMap::new(), &tc, path, 60, false)
            .await
            .unwrap();
        assert!(result.found, "{path}: {result:?}");
        let card = result.item.unwrap();
        assert_eq!(card.origin, DocOrigin::Stdlib);
        assert!(card.methods.iter().any(|m| m.name == method), "{path}");
        assert!(
            card.docs
                .is_some_and(|s| (100..=2000).contains(&s.chars().count()))
        );
    }
}

#[tokio::test]
async fn broad_search_covers_direct_dependencies_not_the_entire_graph() {
    let tmp = Temp::new();
    let docs = backend(&tmp);
    let root = root();
    let tc = toolchain();
    let env = BTreeMap::new();
    for term in [
        "CheckSpec",
        "serde::Serialize",
        "clap::Parser",
        "tokio::sync::watch::Sender",
    ] {
        let result = docs
            .search(&root, &env, &tc, term, None, true, false, 20)
            .await
            .unwrap();
        assert!(result.note.is_none(), "{:?}", result.note);
        assert!(result.hits[0].path.ends_with(term));
        assert_eq!(result.hits[0].matched_in, "name");
    }
    assert!(fs::read_dir(tmp.0.join("cache")).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("memchr-")
    }));
}

#[tokio::test]
async fn compact_unicode_docs_and_search_ranking() {
    let tmp = Temp::new();
    let docs = backend(&tmp);
    let mut tc = toolchain();
    tc.sysroot = tmp.0.clone();
    let src = tc.sysroot.join("lib/rustlib/src/rust/library/std/src");
    fs::create_dir_all(&src).unwrap();
    let long = "λ".repeat(2300);
    fs::write(
        src.join("lib.rs"),
        format!(
            r#"
/// First paragraph.
/// Continued.
///
/// {long}
pub struct Token;
pub struct Tokenize;
pub struct HasToken;
pub fn parse(value: Token) {{}}
/// A best-effort token reader.
pub fn scan() {{}}
"#
        ),
    )
    .unwrap();
    let env = BTreeMap::new();
    for full in [false, true] {
        let item = docs
            .get_item(&tmp.0, &env, &tc, "std::Token", 1, full)
            .await
            .unwrap()
            .item
            .unwrap();
        assert_eq!(item.summary.as_deref(), Some("First paragraph. Continued."));
        assert_eq!(item.truncated, !full);
        let text = item.docs.unwrap();
        if full {
            assert!(text.ends_with(&long));
        } else {
            assert_eq!(text.chars().count(), 2000);
        }
    }
    let hits = docs
        .search(&tmp.0, &env, &tc, "TOKEN", Some("std"), false, true, 10)
        .await
        .unwrap()
        .hits;
    let ranked: Vec<_> = hits
        .iter()
        .map(|h| (h.path.as_str(), h.matched_in.as_str()))
        .collect();
    assert_eq!(
        ranked,
        [
            ("std::Token", "name"),
            ("std::Tokenize", "name"),
            ("std::HasToken", "name"),
            ("std::parse", "signature"),
            ("std::scan", "docs"),
        ]
    );
    let hits = docs
        .search(
            &tmp.0,
            &env,
            &tc,
            "best-effort scan",
            Some("std"),
            false,
            false,
            1,
        )
        .await
        .unwrap()
        .hits;
    assert_eq!(hits[0].path, "std::scan");
}
