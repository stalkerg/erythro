//! Resolve exact package IDs and enabled features, never manifest version requirements.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use erythro_protocol::{BackendError, DocCrateInfo, DocOrigin, ToolchainIdentity, env_digest};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::{Env, command};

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
    aliases: HashMap<String, String>,
}

impl Graph {
    pub fn stdlib(tc: &ToolchainIdentity) -> Self {
        Self {
            packages: STD.iter().map(|name| Package::standard(tc, name)).collect(),
            ..Self::default()
        }
    }

    pub fn find(&self, name: &str) -> Option<&Package> {
        self.packages
            .iter()
            .find(|p| p.name == name || normalize(&p.info.name) == name)
            .or_else(|| self.by_id(self.aliases.get(name)?))
    }

    fn by_id(&self, id: &str) -> Option<&Package> {
        self.packages.iter().find(|p| p.id == id)
    }

    pub fn dependency(&self, from: &Package, name: &str) -> Option<&Package> {
        if from.info.origin == DocOrigin::Stdlib {
            return self.find(if name == "alloc_crate" { "alloc" } else { name });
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
    inputs: Vec<(PathBuf, Stamp)>,
    graph: Arc<Graph>,
}

#[derive(Default)]
pub struct Catalog {
    // Coalesce simultaneous requests without serializing unrelated worktrees.
    roots: Mutex<HashMap<PathBuf, Arc<Mutex<Option<Snapshot>>>>>,
}

impl Catalog {
    pub async fn invalidate(&self, root: &Path) {
        self.roots.lock().await.remove(root);
    }

    pub async fn load(
        &self,
        root: &Path,
        env: &Env,
        tc: &ToolchainIdentity,
    ) -> Result<Arc<Graph>, BackendError> {
        let slot = self
            .roots
            .lock()
            .await
            .entry(root.to_owned())
            .or_default()
            .clone();
        let mut slot = slot.lock().await;
        let key = (env_digest(env), tc.id(), tc.cargo_path.clone());
        if let Some(snapshot) = slot.as_ref()
            && snapshot.key == key
            && snapshot.inputs.iter().all(|(p, old)| stamp(p) == *old)
        {
            return Ok(snapshot.graph.clone());
        }
        let mut cargo = command(&tc.cargo_path, root, env);
        cargo.args(["metadata", "--format-version", "1", "--locked"]);
        let out = tokio::time::timeout(Duration::from_secs(30), cargo.output())
            .await
            .map_err(|_| BackendError::TimedOut(30_000))??;
        if !out.status.success() {
            return Err(BackendError::Execution(format!(
                "cargo metadata --locked: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let metadata: Metadata = serde_json::from_slice(&out.stdout)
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
        let graph = Arc::new(metadata.graph(root));
        *slot = Some(Snapshot {
            key,
            inputs,
            graph: graph.clone(),
        });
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
                    graph.aliases.insert(edge.name.clone(), edge.pkg.clone());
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
