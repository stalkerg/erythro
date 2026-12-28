//! Select Cargo packages and targets before compilation, never individual test results.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::backends::BackendError;
use crate::protocol::{AffectedSelection, CheckSpec, CrateInfo, TargetInfo};

use crate::launch::cargo::rust_source::tokens;
use crate::launch::cargo::{FileStamp, RealCargoBackend, blocking, file_stamp};

const CONFIG: &[&str] = &[
    ".erythro.toml",
    ".cargo/config.toml",
    ".cargo/config",
    "rust-toolchain",
    "rust-toolchain.toml",
];

struct Member {
    dir: PathBuf,
    proc_macro: bool,
    build_script: Option<PathBuf>,
    dependents: Vec<usize>,
}

pub(crate) struct WorkspaceGraph {
    pub crates: Vec<CrateInfo>,
    pub default_members: BTreeSet<String>,
    /// Direct *-sys dependencies, including crates outside the workspace.
    pub sys_dependents: BTreeSet<String>,
    members: Vec<Member>,
    inputs: Vec<(PathBuf, FileStamp)>,
}

impl WorkspaceGraph {
    pub fn new(
        root: &Path,
        crates: Vec<CrateInfo>,
        default_members: BTreeSet<String>,
        sys_dependents: BTreeSet<String>,
    ) -> Self {
        let mut inputs: Vec<_> = CONFIG.iter().map(|file| root.join(file)).collect();
        let mut members = Vec::with_capacity(crates.len());
        let mut by_name = BTreeMap::new();
        for (index, krate) in crates.iter().enumerate() {
            by_name.insert(&krate.name, index);
            let manifest = Path::new(&krate.manifest_path);
            let dir = manifest.parent().expect("Cargo manifest has a parent");
            // A member can change dependencies without changing the root manifest
            // or lockfile. Also notice auto-discovered build scripts appearing.
            if dir != root {
                inputs.push(manifest.to_owned());
            }
            inputs.push(dir.join("build.rs"));
            // Adding a Cargo target need not change a manifest. In particular,
            // a stale "no integration tests" result would incorrectly select --lib.
            inputs.push(dir.join("src"));
            for targets in [dir.join("src/bin"), dir.join("tests")] {
                if let Ok(entries) = fs::read_dir(&targets) {
                    for entry in entries.flatten() {
                        if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                            inputs.push(entry.path()); // <name>/main.rs
                        }
                    }
                }
                inputs.push(targets);
            }
            let target = |kind: &str| {
                krate
                    .targets
                    .iter()
                    .find(|t| t.kinds.iter().any(|k| k == kind))
            };
            members.push(Member {
                dir: dir.to_owned(),
                proc_macro: target("proc-macro").is_some(),
                build_script: target("custom-build").map(|t| PathBuf::from(&t.src_path)),
                dependents: vec![],
            });
        }
        for (index, krate) in crates.iter().enumerate() {
            for dep in &krate.dependencies {
                if let Some(&dependency) = by_name.get(dep) {
                    members[dependency].dependents.push(index);
                }
            }
        }
        Self {
            crates,
            default_members,
            sys_dependents,
            members,
            inputs: inputs
                .into_iter()
                .map(|path| {
                    let stamp = file_stamp(&path);
                    (path, stamp)
                })
                .collect(),
        }
    }

    /// True unless metadata unambiguously shows the selected Cargo packages have no doctestable target.
    pub fn has_doctestable_targets(&self, canonical_root: &Path, spec: &CheckSpec) -> bool {
        let is_doctestable = |krate: &CrateInfo| {
            krate.targets.iter().any(|target| {
                target
                    .kinds
                    .iter()
                    .any(|kind| matches!(kind.as_str(), "lib" | "rlib" | "dylib" | "proc-macro"))
            })
        };
        if !spec.packages.is_empty() {
            let mut doctestable = false;
            for pkg in &spec.packages {
                let Some(krate) = self.crates.iter().find(|c| &c.name == pkg) else {
                    return true;
                };
                doctestable |= is_doctestable(krate);
            }
            doctestable
        } else if spec.workspace {
            self.crates.is_empty() || self.crates.iter().any(is_doctestable)
        } else {
            if self.crates.is_empty() {
                return true;
            }
            if !self.crates.iter().any(is_doctestable) {
                return false;
            }
            let at_root = spec
                .cwd
                .canonicalize()
                .ok()
                .is_some_and(|cwd| cwd == canonical_root);
            if at_root && !self.default_members.is_empty() {
                self.crates
                    .iter()
                    .filter(|c| self.default_members.contains(&c.name))
                    .any(is_doctestable)
            } else {
                true
            }
        }
    }

    pub fn is_current(&self) -> bool {
        self.inputs
            .iter()
            .all(|(path, stamp)| file_stamp(path) == *stamp)
    }

    fn select(&self, paths: &[PathBuf]) -> AffectedSelection {
        let mut pending = Vec::new();
        for path in paths {
            let Some((index, member)) = self
                .members
                .iter()
                .enumerate()
                .filter(|(_, m)| path.starts_with(&m.dir))
                .max_by_key(|(_, m)| m.dir.as_os_str().len())
            else {
                return fallback(format!("no owning workspace member: {}", path.display()));
            };
            let name = &self.crates[index].name;
            if member.proc_macro {
                return fallback(format!("proc-macro member changed: {name}"));
            }
            // Cargo metadata cannot tell which inputs a build script reads. For
            // shared generators treat non-source data, helper scripts and custom
            // script paths conservatively. Ordinary Rust sources still propagate
            // through every reverse edge; a leaf generator has no other consumers.
            let relative = path.strip_prefix(&member.dir).unwrap();
            let source =
                relative.starts_with("src") && relative.extension().is_some_and(|e| e == "rs");
            if !member.dependents.is_empty()
                && (relative == Path::new("build.rs")
                    || member
                        .build_script
                        .as_ref()
                        .is_some_and(|script| path == script || !source))
            {
                return fallback(format!("shared build-script input changed: {name}"));
            }
            let non_exported = select_targets(
                &member.dir,
                &self.crates[index].targets,
                std::slice::from_ref(path),
            )
            .is_some_and(|args| {
                matches!(args.first().map(String::as_str), Some("--test" | "--bin"))
            });
            pending.push((index, !non_exported));
        }

        // Dev-dependencies can create cycles. Cargo package names are unique
        // within a workspace, so the visited set also provides stable ordering.
        // Integration tests and binaries are not importable by downstream crates.
        let owner = pending.first().map(|&(i, _)| i);
        let mut selected = BTreeSet::new();
        let mut propagated = BTreeSet::new();
        let mut queue = Vec::new();
        for (index, propagate) in pending {
            selected.insert(&self.crates[index].name);
            if propagate && propagated.insert(index) {
                queue.extend(self.members[index].dependents.iter().copied());
            }
        }
        while let Some(index) = queue.pop() {
            selected.insert(&self.crates[index].name);
            if propagated.insert(index) {
                queue.extend(self.members[index].dependents.iter().copied());
            }
        }
        let packages: Vec<_> = selected.into_iter().cloned().collect();
        let target_args = match (packages.as_slice(), owner) {
            ([_], Some(i)) => select_targets(&self.members[i].dir, &self.crates[i].targets, paths)
                .unwrap_or_default(),
            _ => vec![],
        };
        let full_workspace = target_args.is_empty() && packages.len() == self.members.len();
        let reason = if full_workspace {
            "all_members_affected".into()
        } else {
            selection_reason(&packages, &target_args)
        };
        AffectedSelection {
            packages,
            target_args,
            full_workspace,
            reason,
            fallback_reason: None,
        }
    }
}

pub(crate) fn selection_reason(packages: &[String], args: &[String]) -> String {
    let packages = packages.join(",");
    let targets = match args.first().map(String::as_str) {
        None => return format!("affected_crates:{packages}"),
        Some(flag @ ("--test" | "--bin")) => {
            let names: Vec<_> = args.iter().skip(1).step_by(2).map(String::as_str).collect();
            format!("{}:{}", &flag[2..], names.join(","))
        }
        Some(_) => args
            .iter()
            .map(|s| s.trim_start_matches("--"))
            .collect::<Vec<_>>()
            .join(","),
    };
    format!("affected_targets:{packages}:{targets}")
}

fn is_library(target: &TargetInfo) -> bool {
    target.kinds.iter().any(|kind| {
        matches!(
            kind.as_str(),
            "lib" | "rlib" | "dylib" | "cdylib" | "staticlib"
        )
    })
}

fn select_targets(dir: &Path, targets: &[TargetInfo], paths: &[PathBuf]) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Edit {
        Test,
        Bin,
        Lib,
    }

    let tests = dir.join("tests");
    let mut names = BTreeSet::new();
    let mut kind = None;
    for path in paths {
        // Only tests/<name>/main.rs can own a directory. A flat test like
        // tests/<name>.rs must never claim helpers under tests/common/.
        let mut owners = targets.iter().filter(|target| {
            let root = Path::new(&target.src_path);
            root == path
                || (target.kinds == ["test"]
                    && root.ends_with("main.rs")
                    && root.parent().is_some_and(|parent| {
                        parent.parent() == Some(&tests) && path.starts_with(parent)
                    }))
        });
        let owner = owners.next();
        if owners.next().is_some() {
            return None;
        }
        let edit = match owner {
            Some(t) if t.kinds == ["test"] => {
                // A second custom target in that directory might share a helper.
                let root = Path::new(&t.src_path);
                let parent = root.parent()?;
                if root != path
                    && targets
                        .iter()
                        .any(|other| other != t && Path::new(&other.src_path).starts_with(parent))
                {
                    return None;
                }
                names.insert(&t.name);
                Edit::Test
            }
            Some(t) if t.kinds == ["bin"] => {
                names.insert(&t.name);
                Edit::Bin
            }
            Some(t) if !is_library(t) => return None,
            _ => Edit::Lib,
        };
        if kind.replace(edit).is_some_and(|previous| previous != edit) {
            return None;
        }
    }

    let bins = targets.iter().filter(|t| t.kinds == ["bin"]);
    let flag = match kind? {
        Edit::Test => "--test",
        Edit::Bin if targets.iter().any(is_library) || bins.count() > 1 => "--bin",
        Edit::Bin => return None,
        Edit::Lib => return library_args(dir, targets, paths),
    };
    Some(
        names
            .into_iter()
            .flat_map(|name| [flag.to_owned(), name.clone()])
            .collect(),
    )
}

fn library_args(dir: &Path, targets: &[TargetInfo], paths: &[PathBuf]) -> Option<Vec<String>> {
    if !targets.iter().any(is_library) || !targets.iter().any(|t| t.kinds == ["bin"]) {
        return None;
    }
    let src = dir.join("src");
    let mut modules = BTreeSet::new();
    for path in paths {
        let relative = path.strip_prefix(&src).ok()?;
        if relative.starts_with("bin") || relative.extension()? != "rs" {
            return None;
        }
        // A binary's `mod foo;` may own foo.rs, foo/mod.rs or foo/nested.rs.
        modules.insert(relative.file_stem()?.to_str()?);
        for parent in relative.parent()?.iter() {
            modules.insert(parent.to_str()?);
        }
    }
    for bin in targets.iter().filter(|t| t.kinds == ["bin"]) {
        let source = fs::read_to_string(&bin.src_path).ok()?;
        if bin_may_own(&source, &modules) {
            return None;
        }
    }
    let mut args = vec!["--lib".into()];
    if targets.iter().any(|t| t.kinds == ["test"]) {
        // Cargo may also build binaries for integration tests (CARGO_BIN_EXE_*).
        args.push("--tests".into());
    }
    Some(args)
}

fn bin_may_own(source: &str, modules: &BTreeSet<&str>) -> bool {
    let words: Vec<_> = tokens(source).map(|(word, _)| word).collect();
    (0..words.len()).any(|i| match &words[i..] {
        // Neither #[path] nor include! is constrained by the module name.
        ["[" | ",", "path", "=", ..] | ["include", "!", ..] | ["mod", "$", ..] => true,
        ["mod", "r", "#", name, ..] | ["mod", name, ..] => modules.contains(name),
        _ => false,
    })
}

fn fallback(reason: impl Into<String>) -> AffectedSelection {
    AffectedSelection {
        packages: vec![],
        target_args: vec![],
        full_workspace: true,
        reason: "fallback_full_workspace".into(),
        fallback_reason: Some(reason.into()),
    }
}

// Deleted files have no canonical path. Walk from the canonical workspace
// root and reject links: the link and its target can belong to different crates.
fn normalize(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut normalized = root.to_owned();
    for part in root.join(path).strip_prefix(root).ok()?.components() {
        match part {
            Component::Normal(name) => {
                normalized.push(name);
                match normalized.symlink_metadata() {
                    Ok(meta) if !meta.is_symlink() => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    _ => return None,
                }
            }
            Component::ParentDir if normalized != root => {
                normalized.pop();
            }
            _ => return None,
        }
    }
    (normalized != root).then_some(normalized)
}

pub(crate) async fn select(
    backend: &RealCargoBackend,
    root: &Path,
    env: &BTreeMap<String, String>,
    changed_paths: &[PathBuf],
) -> Result<AffectedSelection, BackendError> {
    if changed_paths.is_empty() {
        return Ok(fallback("no changed paths"));
    }
    let root = root.canonicalize()?;
    let mut paths = Vec::with_capacity(changed_paths.len());
    for changed in changed_paths {
        let Some(path) = normalize(&root, changed) else {
            return Ok(fallback(format!("unmapped path: {}", changed.display())));
        };
        // Check before invoking Cargo: the edit may have broken the manifest.
        let relative = path.strip_prefix(&root).unwrap();
        let manifest = relative.ends_with("Cargo.toml");
        let cargo_config = relative.parent().is_some_and(|p| p.ends_with(".cargo"))
            && relative
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"config"));
        if manifest
            || relative.ends_with("Cargo.lock")
            || cargo_config
            || CONFIG.iter().any(|file| relative.ends_with(file))
        {
            // A newly created manifest may match a workspace glob. It was not
            // among the previous graph's stamped inputs.
            if let Ok(mut cache) = backend.metadata_cache.write() {
                cache.retain(|key, _| key.0 != root);
            }
            let reason = if manifest && relative != Path::new("Cargo.toml") {
                "member manifest"
            } else {
                "workspace configuration"
            };
            return Ok(fallback(format!(
                "{reason} changed: {}",
                relative.display()
            )));
        }
        paths.push(path);
    }
    let graph = backend.workspace_graph(&root, env, None).await?;
    blocking(move || Ok(graph.select(&paths))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn krate(dir: &str, name: &str, dependencies: &[&str]) -> CrateInfo {
        CrateInfo {
            name: name.into(),
            version: "1.0.0".into(),
            manifest_path: format!("/ws/{dir}/Cargo.toml"),
            targets: vec![],
            features: vec![],
            dependencies: dependencies.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn target(kind: &str, name: &str, path: &str) -> TargetInfo {
        TargetInfo {
            name: name.into(),
            kinds: vec![kind.into()],
            src_path: format!("/ws/app/{path}"),
        }
    }

    #[test]
    fn single_member_test_roots_and_private_helpers_are_partial_and_sorted() {
        let mut app = krate("app", "app", &[]);
        app.targets = vec![
            target("test", "zeta", "tests/end_to_end.rs"),
            target("test", "api", "tests/api/main.rs"),
            target("test", "root", "tests/main.rs"),
        ];
        let graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![app],
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let result = graph.select(&[
            "/ws/app/tests/end_to_end.rs".into(),
            "/ws/app/tests/api/helpers/request.rs".into(),
            "/ws/app/tests/api/main.rs".into(),
            "/ws/app/tests/end_to_end.rs".into(),
        ]);
        assert_eq!(result.packages, ["app"]);
        assert_eq!(result.target_args, ["--test", "api", "--test", "zeta"]);
        assert_eq!(result.reason, "affected_targets:app:test:api,zeta");
        assert!(!result.full_workspace);
        let shared = graph.select(&[
            "/ws/app/tests/end_to_end.rs".into(),
            "/ws/app/tests/common/mod.rs".into(),
        ]);
        assert!(shared.full_workspace && shared.target_args.is_empty());
    }

    #[test]
    fn bin_roots_require_another_bin_or_a_library() {
        let main = target("bin", "app", "src/main.rs");
        let dir = Path::new("/ws/app");
        let paths = [PathBuf::from(&main.src_path)];
        assert!(select_targets(dir, std::slice::from_ref(&main), &paths).is_none());
        for kind in ["lib", "rlib", "dylib", "cdylib", "staticlib"] {
            let targets = [main.clone(), target(kind, "app", "src/lib.rs")];
            assert_eq!(
                select_targets(dir, &targets, &paths).unwrap(),
                ["--bin", "app"]
            );
        }
        let mut app = krate("app", "app", &[]);
        app.targets = vec![main, target("bin", "admin", "src/bin/admin.rs")];
        let graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![app],
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let result = graph.select(&[
            dir.join("src/main.rs"),
            dir.join("src/bin/admin.rs"),
            dir.join("src/main.rs"),
        ]);
        assert_eq!(result.target_args, ["--bin", "admin", "--bin", "app"]);
        assert_eq!(result.reason, "affected_targets:app:bin:admin,app");
        assert!(!result.full_workspace);
    }

    #[test]
    fn ambiguous_targets_and_reverse_dependents_prevent_pruning() {
        let mut app = krate("app", "app", &[]);
        app.targets = vec![
            target("test", "integration", "tests/api.rs"),
            target("test", "suite", "tests/suite/main.rs"),
            target("test", "extra", "tests/suite/extra.rs"),
            target("bin", "app", "src/main.rs"),
            target("lib", "app", "src/lib.rs"),
            target("example", "demo", "src/main.rs"),
        ];
        let dir = Path::new("/ws/app");
        for path in ["src/main.rs", "tests/suite/shared.rs"] {
            assert!(select_targets(dir, &app.targets, &[dir.join(path)]).is_none());
        }
        let downstream = krate("other", "consumer", &["app"]);
        let graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![app, downstream],
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let result = graph.select(&["/ws/app/src/lib.rs".into()]);
        assert_eq!(result.packages, ["app", "consumer"]);
        assert!(result.target_args.is_empty() && result.full_workspace);
    }

    #[test]
    fn module_guards_distinguish_declarations_from_strings_and_comments() {
        let modules = BTreeSet::from(["state"]);
        for root in [
            "mod state;",
            "pub(crate) mod /* shared */\nstate;",
            "mod r#state;",
            "#[path = \"state.rs\"] mod renamed;",
            "include!(\"state.rs\");",
        ] {
            assert!(bin_may_own(root, &modules), "{root}");
        }
        assert!(!bin_may_own(
            "mod stateful; let s = \"mod state;\"; // mod state;",
            &modules
        ));
    }

    #[test]
    fn deepest_owner_transitive_reverse_edges_and_cycles() {
        let graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![
                krate(".", "app", &["mid"]),
                krate("lib", "base", &[]),
                krate("lib/nested", "mid", &["base", "dev"]),
                krate("lib/dev", "dev", &["mid"]),
            ],
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let selection = graph.select(&["/ws/lib/nested/src/lib.rs".into()]);
        assert_eq!(selection.packages, ["app", "dev", "mid"]);
        assert_eq!(selection.reason, "affected_crates:app,dev,mid");
        assert!(!selection.full_workspace && selection.fallback_reason.is_none());
        let all = graph.select(&["/ws/lib/src/lib.rs".into()]);
        assert_eq!(all.packages, ["app", "base", "dev", "mid"]);
        assert_eq!(all.reason, "all_members_affected");
        assert!(all.full_workspace && all.fallback_reason.is_none());
    }

    #[test]
    fn script_under_src_is_distinct_from_ordinary_sources() {
        let mut generated = krate("gen", "generated", &[]);
        generated.targets.push(TargetInfo {
            name: "builder".into(),
            kinds: vec!["custom-build".into()],
            src_path: "/ws/gen/src/generate.rs".into(),
        });
        let graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![
                generated,
                krate("lib", "lib", &["generated"]),
                krate("other", "other", &[]),
            ],
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let source = graph.select(&["/ws/gen/src/lib.rs".into()]);
        assert_eq!(source.packages, ["generated", "lib"]);
        let script = graph.select(&["/ws/gen/src/generate.rs".into()]);
        assert!(script.full_workspace && script.fallback_reason.is_some());
    }

    #[test]
    fn non_exported_integration_test_in_upstream_crate_does_not_propagate() {
        let mut base = krate("base", "base", &[]);
        base.targets.push(TargetInfo {
            name: "base".into(),
            kinds: vec!["lib".into()],
            src_path: "/ws/base/src/lib.rs".into(),
        });
        base.targets.push(TargetInfo {
            name: "integration".into(),
            kinds: vec!["test".into()],
            src_path: "/ws/base/tests/integration.rs".into(),
        });
        let graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![base, krate("consumer", "consumer", &["base"])],
            BTreeSet::new(),
            BTreeSet::new(),
        );
        let test_only = graph.select(&["/ws/base/tests/integration.rs".into()]);
        assert_eq!(test_only.packages, ["base"]);
        assert_eq!(test_only.target_args, ["--test", "integration"]);
        assert_eq!(test_only.reason, "affected_targets:base:test:integration");
        assert!(!test_only.full_workspace);

        let mixed = graph.select(&[
            "/ws/base/tests/integration.rs".into(),
            "/ws/base/src/lib.rs".into(),
        ]);
        assert_eq!(mixed.packages, ["base", "consumer"]);
        assert!(mixed.target_args.is_empty());
    }

    #[test]
    fn doctestable_targets_distinguish_bin_only_cdylib_and_library_packages() {
        let mut bin_pkg = krate("app", "app", &[]);
        bin_pkg.targets = vec![target("bin", "app", "src/main.rs")];
        let mut cdylib_pkg = krate("ffi", "ffi", &[]);
        cdylib_pkg.targets = vec![target("cdylib", "ffi", "src/lib.rs")];
        let mut proc_macro_pkg = krate("macros", "macros", &[]);
        proc_macro_pkg.targets = vec![target("proc-macro", "macros", "src/lib.rs")];

        let graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![bin_pkg.clone(), cdylib_pkg.clone(), proc_macro_pkg],
            BTreeSet::from(["app".into()]),
            BTreeSet::new(),
        );
        let base_spec = || CheckSpec {
            command: crate::protocol::CheckCommand::Test,
            cwd: PathBuf::from("/ws"),
            manifest_path: PathBuf::from("/ws/Cargo.toml"),
            packages: vec![],
            workspace: true,
            target_kinds: crate::protocol::TargetKindScope::Default,
            target_triple: None,
            profile: None,
            features: vec![],
            all_features: false,
            no_default_features: false,
            lockfile_mode: crate::protocol::LockfileMode::Locked,
            compiler_flags: vec![],
            extra_args: vec![],
            target_args: vec![],
            toolchain_id: "tc".into(),
            environment_digest: "env".into(),
        };

        assert!(graph.has_doctestable_targets(Path::new("/ws"), &base_spec()));

        let mut bin_selected = base_spec();
        bin_selected.workspace = false;
        bin_selected.packages = vec!["app".into()];
        assert!(!graph.has_doctestable_targets(Path::new("/ws"), &bin_selected));

        let mut cdylib_selected = base_spec();
        cdylib_selected.workspace = false;
        cdylib_selected.packages = vec!["ffi".into()];
        assert!(!graph.has_doctestable_targets(Path::new("/ws"), &cdylib_selected));

        let mut mixed_selected = base_spec();
        mixed_selected.workspace = false;
        mixed_selected.packages = vec!["app".into(), "macros".into()];
        assert!(graph.has_doctestable_targets(Path::new("/ws"), &mixed_selected));

        let mut unknown_selected = base_spec();
        unknown_selected.workspace = false;
        unknown_selected.packages = vec!["missing".into()];
        assert!(graph.has_doctestable_targets(Path::new("/ws"), &unknown_selected));

        let bin_only_graph = WorkspaceGraph::new(
            Path::new("/ws"),
            vec![bin_pkg, cdylib_pkg],
            BTreeSet::from(["app".into()]),
            BTreeSet::new(),
        );
        assert!(!bin_only_graph.has_doctestable_targets(Path::new("/ws"), &base_spec()));
    }
}
