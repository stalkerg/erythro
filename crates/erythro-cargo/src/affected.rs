//! Stage 1 selects Cargo packages before compilation, never individual test results.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use erythro_protocol::{AffectedSelection, BackendError, CrateInfo};

use crate::{FileStamp, RealCargoBackend, file_stamp};

const CONFIG: &[&str] = &[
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
    /// Direct *-sys dependencies, including crates outside the workspace.
    pub sys_dependents: BTreeSet<String>,
    members: Vec<Member>,
    inputs: Vec<(PathBuf, FileStamp)>,
}

impl WorkspaceGraph {
    pub fn new(root: &Path, crates: Vec<CrateInfo>, sys_dependents: BTreeSet<String>) -> Self {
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
            pending.push(index);
        }

        // Dev-dependencies can create cycles. Cargo package names are unique
        // within a workspace, so the visited set also provides stable ordering.
        let mut selected = BTreeSet::new();
        while let Some(index) = pending.pop() {
            if selected.insert(&self.crates[index].name) {
                pending.extend(&self.members[index].dependents);
            }
        }
        let packages: Vec<_> = selected.into_iter().cloned().collect();
        let full_workspace = packages.len() == self.members.len();
        let reason = if full_workspace {
            "all_members_affected".into()
        } else {
            format!("affected_crates:{}", packages.join(","))
        };
        AffectedSelection {
            packages,
            full_workspace,
            reason,
            fallback_reason: None,
        }
    }
}

fn fallback(reason: impl Into<String>) -> AffectedSelection {
    AffectedSelection {
        packages: vec![],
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
        if manifest
            || relative.ends_with("Cargo.lock")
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
    Ok(backend
        .workspace_graph(&root, env, None)
        .await?
        .select(&paths))
}

#[cfg(test)]
mod tests {
    use super::*;
    use erythro_protocol::TargetInfo;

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
        );
        let source = graph.select(&["/ws/gen/src/lib.rs".into()]);
        assert_eq!(source.packages, ["generated", "lib"]);
        let script = graph.select(&["/ws/gen/src/generate.rs".into()]);
        assert!(script.full_workspace && script.fallback_reason.is_some());
    }
}
