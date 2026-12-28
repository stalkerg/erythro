//! Resolve exact package IDs and enabled features, never manifest version requirements.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::backends::BackendError;
use crate::protocol::{DocCrateInfo, DocOrigin, ToolchainIdentity, env_digest};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;

use crate::launch::docs::cache::{MAX_WORKSPACES, Slots};
use crate::launch::docs::{Env, command, worker_error};

pub const STD: [&str; 3] = ["std", "core", "alloc"];
pub const INSTALL: &str = "rustup component add rust-src";
pub const NO_SRC: &str = "rust-src component not installed; run: rustup component add rust-src";

pub fn std_src(sysroot: &Path, name: &str) -> PathBuf {
    sysroot
        .join("lib/rustlib/src/rust/library")
        .join(name)
        .join("src/lib.rs")
}

pub fn normalize(name: &str) -> String {
    name.replace('-', "_")
}

pub struct CrateSpec<'a> {
    pub name: String,
    pub version: Option<&'a str>,
}

impl<'a> CrateSpec<'a> {
    pub fn parse(spec: &'a str) -> Self {
        let (name, version) = spec
            .split_once('@')
            .map_or((spec, None), |(name, version)| (name, Some(version)));
        Self {
            name: normalize(name),
            version,
        }
    }

    pub fn is_std(&self) -> bool {
        STD.contains(&self.name.as_str())
    }

    fn matches_version(&self, version: &str) -> bool {
        let Some(wanted) = self.version else {
            return true;
        };
        // Only major and major.minor are prefixes. Preserve an exact version's
        // prerelease and build suffixes, and never match 0.8 against 0.80.
        version == wanted
            || (wanted.split('.').count() <= 2
                && wanted.split('.').all(|part| part.parse::<u64>().is_ok())
                && version
                    .strip_prefix(wanted)
                    .is_some_and(|s| s.starts_with('.')))
    }
}

pub struct Package {
    pub info: DocCrateInfo,
    pub id: String,
    pub name: String,
    pub src: PathBuf,
    pub base: PathBuf,
    pub direct: bool,
    pub local: bool,
    pub edges: HashMap<String, String>,
}

impl Package {
    fn standard(tc: &ToolchainIdentity, name: &str) -> Self {
        let src = std_src(&tc.sysroot, name);
        Self {
            info: DocCrateInfo {
                name: name.into(),
                version: tc
                    .rustc_version
                    .trim_start_matches("rustc ")
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .into(),
                origin: DocOrigin::Stdlib,
                edition: None,
                rust_version: None,
                summary: None,
                indexed: false,
                features: Vec::new(),
            },
            id: format!("{name}@{}", tc.id()),
            name: name.into(),
            base: src.parent().unwrap().parent().unwrap().to_owned(),
            src,
            direct: false,
            local: false,
            edges: HashMap::new(),
        }
    }
}

#[derive(Default)]
pub struct Graph {
    pub packages: Vec<Package>,
    // Different workspace members may resolve the same edge name differently.
    aliases: HashMap<String, HashSet<String>>,
}

impl Graph {
    pub fn stdlib(tc: &ToolchainIdentity) -> Self {
        Self {
            packages: STD.iter().map(|name| Package::standard(tc, name)).collect(),
            ..Self::default()
        }
    }

    pub fn find(&self, spec: &CrateSpec<'_>) -> Vec<&Package> {
        let candidates = self
            .packages
            .iter()
            .filter(|p| spec.matches_version(&p.info.version));
        // Prefer Cargo's resolved names. If "rand" is the 0.9 edge, a query
        // for rand@0.8 may still name a package imported as rand_08.
        if let Some(ids) = self.aliases.get(&spec.name) {
            let direct: Vec<_> = candidates.clone().filter(|p| ids.contains(&p.id)).collect();
            if !direct.is_empty() {
                return direct;
            }
        }
        candidates
            .filter(|p| p.name == spec.name || normalize(&p.info.name) == spec.name)
            .collect()
    }

    fn by_id(&self, id: &str) -> Option<&Package> {
        self.packages.iter().find(|p| p.id == id)
    }

    pub fn dependency(&self, from: &Package, name: &str) -> Option<&Package> {
        if from.info.origin == DocOrigin::Stdlib {
            let name = if name == "alloc_crate" { "alloc" } else { name };
            return self.packages.iter().find(|p| p.name == name);
        }
        self.by_id(from.edges.get(name)?)
    }
}

#[derive(Deserialize)]
struct Metadata {
    workspace_members: HashSet<String>,
    packages: Vec<Manifest>,
    resolve: Resolve,
}
#[derive(Deserialize)]
struct Manifest {
    id: String,
    name: String,
    version: String,
    edition: String,
    rust_version: Option<String>,
    description: Option<String>,
    source: Option<String>,
    manifest_path: PathBuf,
    targets: Vec<Target>,
}
#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
}
#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}
#[derive(Deserialize)]
struct Node {
    id: String,
    features: Vec<String>,
    deps: Vec<Edge>,
}
#[derive(Deserialize)]
struct Edge {
    name: String,
    pkg: String,
}

type Stamp = Option<(SystemTime, u64)>;

pub fn stamp(path: &Path) -> Stamp {
    let meta = path.metadata().ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

struct Snapshot {
    key: (String, String, PathBuf),
    inputs: Arc<[(PathBuf, Stamp)]>,
    graph: Arc<Graph>,
}

impl Snapshot {
    async fn unchanged(&self) -> Result<bool, BackendError> {
        let inputs = self.inputs.clone();
        spawn_blocking(move || inputs.iter().all(|(p, old)| stamp(p) == *old))
            .await
            .map_err(worker_error)
    }

    fn parse(
        root: &Path,
        key: (String, String, PathBuf),
        data: &[u8],
    ) -> Result<Self, BackendError> {
        let metadata: Metadata = serde_json::from_slice(data)
            .map_err(|e| BackendError::Execution(format!("invalid cargo metadata: {e}")))?;
        let inputs = [root.join("Cargo.toml"), root.join("Cargo.lock")]
            .into_iter()
            .chain(
                metadata
                    .packages
                    .iter()
                    .filter(|p| p.source.is_none())
                    .map(|p| p.manifest_path.clone()),
            )
            .map(|p| {
                let s = stamp(&p);
                (p, s)
            })
            .collect();
        Ok(Self {
            key,
            inputs,
            graph: Arc::new(metadata.graph(root)),
        })
    }
}

#[derive(Default)]
pub struct Catalog {
    // Coalesce simultaneous requests without serializing unrelated worktrees.
    roots: Slots<PathBuf, Mutex<Option<Snapshot>>, MAX_WORKSPACES>,
}

impl Catalog {
    pub fn invalidate(&self, root: &Path) {
        self.roots.remove(&root.to_owned());
    }

    pub async fn load(
        &self,
        root: &Path,
        env: &Env,
        tc: &ToolchainIdentity,
    ) -> Result<Arc<Graph>, BackendError> {
        let slot = self.roots.slot(root.to_owned());
        let mut slot = slot.lock().await;
        let key = (env_digest(env), tc.id(), tc.cargo_path.clone());
        if let Some(snapshot) = slot.as_ref()
            && snapshot.key == key
            && snapshot.unchanged().await?
        {
            return Ok(snapshot.graph.clone());
        }
        let mut cargo = command(&tc.cargo_path, root, env);
        cargo.args(["metadata", "--format-version", "1", "--locked", "--offline"]);
        if !tc.host.is_empty() && tc.host != "unknown" {
            cargo.args(["--filter-platform", &tc.host]);
        }
        let out = tokio::time::timeout(Duration::from_secs(30), cargo.output())
            .await
            .map_err(|_| BackendError::TimedOut(30_000))??;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let hint = if stderr.contains("--offline")
                || stderr.contains("offline mode")
                || stderr.contains("failed to download")
                || stderr.contains("no matching package named")
            {
                "\nFetch missing dependency sources with `cargo fetch --locked` when online, then retry."
            } else {
                ""
            };
            return Err(BackendError::Execution(format!(
                "cargo metadata --locked --offline: {}{hint}",
                stderr.trim()
            )));
        }
        let root = root.to_owned();
        let snapshot = spawn_blocking(move || Snapshot::parse(&root, key, &out.stdout))
            .await
            .map_err(worker_error)??;
        let graph = snapshot.graph.clone();
        *slot = Some(snapshot);
        Ok(graph)
    }
}

impl Metadata {
    fn graph(self, root: &Path) -> Graph {
        let mut graph = Graph::default();
        let mut direct = HashSet::new();
        let mut nodes = HashMap::new();
        for node in self.resolve.nodes {
            if self.workspace_members.contains(&node.id) {
                for edge in &node.deps {
                    direct.insert(edge.pkg.clone());
                    graph
                        .aliases
                        .entry(normalize(&edge.name))
                        .or_default()
                        .insert(edge.pkg.clone());
                }
            }
            nodes.insert(node.id.clone(), node);
        }
        for package in self.packages {
            let Some(node) = nodes.remove(&package.id) else {
                continue;
            };
            let member = self.workspace_members.contains(&package.id);
            let Some(target) = package
                .targets
                .into_iter()
                .filter_map(|target| {
                    let priority = match target.kind.first()?.as_str() {
                        "lib" | "rlib" | "proc-macro" | "dylib" | "cdylib" | "staticlib" => 0,
                        "bin" => 1,
                        _ => return None,
                    };
                    Some((priority, target))
                })
                .min_by_key(|(priority, _)| *priority)
                .map(|(_, target)| target)
            else {
                continue;
            };
            let base = if member {
                root
            } else {
                package.manifest_path.parent().unwrap_or(root)
            };
            graph.packages.push(Package {
                info: DocCrateInfo {
                    name: package.name,
                    version: package.version,
                    edition: Some(package.edition),
                    rust_version: package.rust_version,
                    origin: if member {
                        DocOrigin::Workspace
                    } else {
                        DocOrigin::Dependency
                    },
                    features: node.features,
                    summary: package.description,
                    indexed: false,
                },
                name: normalize(&target.name),
                direct: !member && direct.contains(&package.id),
                id: package.id,
                base: base.to_owned(),
                local: package.source.is_none(),
                src: target.src_path,
                edges: node
                    .deps
                    .into_iter()
                    .map(|edge| (edge.name, edge.pkg))
                    .collect(),
            });
        }
        // Disambiguate a package supplied in several versions by preferring direct edges.
        graph.packages.sort_by(|a, b| {
            let key = |p: &Package| (p.info.origin != DocOrigin::Workspace, !p.direct);
            key(a)
                .cmp(&key(b))
                .then(a.info.name.cmp(&b.info.name))
                .then(a.id.cmp(&b.id))
        });
        graph
    }
}

#[cfg(test)]
mod tests {
    use super::CrateSpec;

    #[test]
    fn version_prefixes_stop_at_component_boundaries_and_leave_prereleases_intact() {
        let spec = CrateSpec::parse("my-crate@0.8");
        assert_eq!(spec.name, "my_crate");
        assert!(spec.matches_version("0.8.5"));
        assert!(!spec.matches_version("0.80.5"));
        assert!(CrateSpec::parse("crate@1").matches_version("1.9.0"));
        assert!(!CrateSpec::parse("crate@1.9.1").matches_version("1.9.10"));
        let rc = CrateSpec::parse("crate@1.2.3-rc.1");
        assert!(rc.matches_version("1.2.3-rc.1"));
        assert!(!rc.matches_version("1.2.3-rc.1.1"));
    }
}
