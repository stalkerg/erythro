//! Link module declarations, re-exports and impl blocks into a crate-local index.
//! Keys are definition paths relative to the crate; exports point at keys rather
//! than copying subtrees, so even a recursive re-export is finite.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use erythro_protocol::{BackendError, DocEntrySummary, DocItemKind as Kind};
use serde::{Deserialize, Serialize};

use crate::cache::Files;
use crate::metadata::Package;
use crate::parser::{Decl, Export, Implementation, Module, summary};

#[derive(Serialize, Deserialize)]
pub struct Entry {
    pub kind: Kind,
    pub signature: String,
    pub docs: String,
    pub source: String,
    pub children: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<DocEntrySummary>,
    pub traits: Vec<String>,
    pub external: Vec<Export>,
}

impl Entry {
    fn new(kind: Kind, signature: String, docs: String, source: String) -> Self {
        Self {
            kind,
            signature,
            docs,
            source,
            children: BTreeMap::new(),
            fields: Vec::new(),
            traits: Vec::new(),
            external: Vec::new(),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Index {
    pub entries: BTreeMap<String, Entry>,
}

pub fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}::{name}")
    }
}

struct Builder<'a> {
    base: &'a Path,
    files: &'a mut Files,
    index: Index,
    active: HashSet<PathBuf>,
    visited: HashSet<(PathBuf, String)>,
    exports: Vec<(String, Export)>,
    implementations: Vec<(String, String, Implementation)>,
    remaining: usize,
}

impl Index {
    pub fn build(package: &Package, files: &mut Files) -> Result<Self, BackendError> {
        let root = files.load(&package.src).ok_or_else(|| {
            BackendError::Execution(format!(
                "cannot index Rust source: {}",
                package.src.display()
            ))
        })?;
        let mut builder = Builder {
            base: &package.base,
            files,
            active: HashSet::from([package.src.clone()]),
            visited: HashSet::new(),
            exports: Vec::new(),
            implementations: Vec::new(),
            index: Self::default(),
            remaining: 4096,
        };
        let source = builder.source(&package.src);
        builder.index.entries.insert(
            String::new(),
            Entry::new(
                Kind::Crate,
                format!("crate {}", package.name),
                root.docs.clone(),
                format!("{source}:1"),
            ),
        );
        let dir = package.src.parent().unwrap_or(&package.base);
        builder.module("", &root, &package.src, dir, dir, 0);
        builder.link();
        Ok(builder.index)
    }

    // Internal resolution may cross a private module on its way to a public
    // export. Ordinary lookups only follow the public children map.
    fn local(&self, module: &str, target: &str) -> Option<String> {
        let mut base = module;
        let mut rest = target;
        if let Some(path) = rest.strip_prefix("crate::") {
            base = "";
            rest = path;
        } else if let Some(path) = rest.strip_prefix("self::") {
            rest = path;
        } else {
            while let Some(path) = rest.strip_prefix("super::") {
                base = base.rsplit_once("::").map_or("", |(s, _)| s);
                rest = path;
            }
        }
        let resolve = |start: &str| {
            let mut key = start.to_owned();
            for part in rest.split("::") {
                if let Some(child) = self.entries.get(&key)?.children.get(part) {
                    key.clone_from(child);
                } else {
                    key = join(&key, part);
                    self.entries.get(&key)?;
                }
            }
            Some(key)
        };
        resolve(base).or_else(|| {
            (rest == target && !base.is_empty())
                .then(|| resolve(""))
                .flatten()
        })
    }
}

impl Builder<'_> {
    fn source(&self, path: &Path) -> String {
        path.strip_prefix(self.base)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    fn insert(&mut self, parent: &str, decl: &Decl, source: &str, public: bool) -> String {
        let parent = if decl.kind == Kind::Macro { "" } else { parent };
        let key = join(parent, &decl.name);
        self.index.entries.entry(key.clone()).or_insert_with(|| {
            let mut entry = Entry::new(
                decl.kind,
                decl.signature.clone(),
                decl.docs.clone(),
                format!("{source}:{}", decl.line),
            );
            // Fields are not associated paths: Foo::len can be a method even
            // when Foo has a public field named len. Preserve declaration order.
            if decl.kind == Kind::Struct {
                entry.fields = decl
                    .members
                    .iter()
                    .map(|field| DocEntrySummary {
                        name: field.name.clone(),
                        kind: field.kind,
                        path: join(&key, &field.name),
                        signature: Some(field.signature.clone()),
                        source: Some(format!("{source}:{}", field.line)),
                        summary: summary(&field.docs),
                    })
                    .collect();
            }
            entry
        });
        if public && let Some(entry) = self.index.entries.get_mut(parent) {
            entry.children.insert(decl.name.clone(), key.clone());
        }
        if decl.kind != Kind::Struct {
            for member in &decl.members {
                self.insert(&key, member, source, true);
            }
        }
        key
    }

    fn module(
        &mut self,
        key: &str,
        module: &Module,
        file: &Path,
        dir: &Path,
        path_dir: &Path,
        depth: usize,
    ) {
        if depth > 32 || self.remaining == 0 {
            return;
        }
        self.remaining -= 1;
        let source = self.source(file);
        for decl in &module.items {
            self.insert(key, decl, &source, true);
        }
        self.exports
            .extend(module.exports.iter().map(|e| (key.to_owned(), e.clone())));
        self.implementations.extend(
            module
                .implementations
                .iter()
                .map(|i| (key.to_owned(), source.clone(), i.clone())),
        );
        for call in &module.calls {
            if let Some(body) = module.definitions.get(call) {
                self.module(key, body, file, dir, path_dir, depth + 1);
            }
        }

        for child in &module.modules {
            let name = child.decl.name.trim_start_matches("r#");
            let subkey = self.insert(key, &child.decl, &source, child.public);
            let explicit = child.path.as_ref().map(|p| path_dir.join(p));
            if let Some(inline) = &child.inline {
                let next = explicit.unwrap_or_else(|| dir.join(name));
                self.module(&subkey, inline, file, &next, &next, depth + 1);
                continue;
            }
            let (path, next) = if let Some(path) = explicit {
                let Some(parent) = path.parent() else {
                    continue;
                };
                (path.clone(), parent.to_owned())
            } else {
                let flat = dir.join(format!("{name}.rs"));
                let next = dir.join(name);
                let path = if self.files.exists(&flat) {
                    flat
                } else {
                    next.join("mod.rs")
                };
                (path, next)
            };
            // The same file may be declared twice in mutually exclusive
            // cfg branches, or deliberately reused under two different names.
            if !self.visited.insert((path.clone(), subkey.clone())) {
                continue;
            }
            let Some(sub) = self.files.load(&path) else {
                continue;
            };
            let Ok(path) = path.canonicalize() else {
                continue;
            };
            if !self.active.insert(path.clone()) {
                continue;
            }
            if let Some(entry) = self.index.entries.get_mut(&subkey) {
                if !entry.docs.is_empty() && !sub.docs.is_empty() {
                    entry.docs.push_str("\n\n");
                }
                entry.docs.push_str(&sub.docs);
            }
            if child.macro_use {
                for call in &module.calls {
                    if !module.definitions.contains_key(call)
                        && let Some(body) = sub.definitions.get(call)
                    {
                        self.module(key, body, &path, dir, path_dir, depth + 1);
                    }
                }
            }
            let path_dir = path.parent().unwrap_or(&next);
            self.module(&subkey, &sub, &path, &next, path_dir, depth + 1);
            self.active.remove(&path);
        }
    }

    fn link(&mut self) {
        // A glob can itself re-export another glob. Iterate to a fixed point
        // independent of declaration order, with a bound for pathological graphs.
        for _ in 0..32 {
            let mut changed = false;
            for (key, export) in &self.exports {
                let Some(target) = self.index.local(key, &export.target) else {
                    continue;
                };
                if let Some(alias) = &export.alias {
                    let children = &mut self.index.entries.get_mut(key).unwrap().children;
                    if !children.contains_key(alias) {
                        children.insert(alias.clone(), target);
                        changed = true;
                    }
                } else {
                    let names = self.index.entries[&target].children.clone();
                    let children = &mut self.index.entries.get_mut(key).unwrap().children;
                    for (name, path) in names {
                        if let std::collections::btree_map::Entry::Vacant(e) = children.entry(name)
                        {
                            e.insert(path);
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        for (key, export) in self.exports.drain(..) {
            if self.index.local(&key, &export.target).is_none() {
                self.index
                    .entries
                    .get_mut(&key)
                    .unwrap()
                    .external
                    .push(export);
            }
        }
        for (key, source, item) in std::mem::take(&mut self.implementations) {
            let Some(target) = self.index.local(&key, &item.ty) else {
                continue;
            };
            if let Some(name) = item.trait_name {
                let traits = &mut self.index.entries.get_mut(&target).unwrap().traits;
                if !traits.contains(&name) {
                    traits.push(name);
                }
            }
            for method in &item.methods {
                self.insert(&target, method, &source, true);
            }
        }
    }
}
