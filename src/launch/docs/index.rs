//! Link module declarations, re-exports and impl blocks into a crate-local index.
//! Keys are definition paths relative to the crate; exports point at keys rather
//! than copying subtrees, so even a recursive re-export is finite.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::backends::BackendError;
use crate::protocol::{DocEntrySummary, DocItemKind as Kind};
use serde::{Deserialize, Serialize};

use crate::launch::docs::cache::Files;
use crate::launch::docs::macros::{Budget, Scope};
use crate::launch::docs::metadata::Package;
use crate::launch::docs::parser::{
    self, Decl, Event, Export, Implementation, Module, Submodule, summary,
};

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
    /// Retained only to explain a miss, never advertised as a public child.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unresolved: BTreeMap<String, String>,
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
            unresolved: BTreeMap::new(),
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

#[derive(Clone, Copy)]
struct Location<'a> {
    file: &'a Path,
    dir: &'a Path,
    path_dir: &'a Path,
    depth: usize,
    macro_depth: usize,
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
    macros: Scope,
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
            macros: Scope::default(),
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
        builder.module(
            "",
            &root,
            Location {
                file: &package.src,
                dir,
                path_dir: dir,
                depth: 0,
                macro_depth: 0,
            },
            &mut Budget::default(),
        );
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

    fn module(&mut self, key: &str, module: &Module, loc: Location<'_>, budget: &mut Budget) {
        let source = self.source(loc.file);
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
        for event in &module.events {
            match event {
                Event::Define {
                    name,
                    rules,
                    exported,
                } => self.macros.define(name, rules, *exported),
                Event::Invoke { name, args, line } => {
                    let tokens = self.macros.expand(name, args, loc.macro_depth, budget);
                    if let Some(expanded) = parser::expanded(tokens, *line) {
                        self.module(
                            key,
                            &expanded,
                            Location {
                                macro_depth: loc.macro_depth + 1,
                                ..loc
                            },
                            budget,
                        );
                    }
                }
                Event::Module(child) => {
                    // #[macro_use] extends the parent's textual scope. A normal
                    // module inherits but does not leak its own definitions.
                    if !child.macro_use {
                        self.macros.enter();
                    }
                    let subkey = self.insert(key, &child.decl, &source, child.public);
                    self.submodule(
                        &subkey,
                        child,
                        Location {
                            depth: loc.depth + 1,
                            ..loc
                        },
                        budget,
                    );
                    if !child.macro_use {
                        self.macros.leave();
                    }
                }
            }
        }
    }

    fn submodule(
        &mut self,
        subkey: &str,
        child: &Submodule,
        loc: Location<'_>,
        budget: &mut Budget,
    ) {
        if loc.depth > 32 || self.remaining == 0 {
            return;
        }
        self.remaining -= 1;
        let name = child.decl.name.trim_start_matches("r#");
        let dir = loc.dir;
        let explicit = child.path.as_ref().map(|p| loc.path_dir.join(p));
        if let Some(inline) = &child.inline {
            let next = explicit.unwrap_or_else(|| dir.join(name));
            self.module(
                subkey,
                inline,
                Location {
                    dir: &next,
                    path_dir: &next,
                    ..loc
                },
                budget,
            );
            return;
        }
        let (path, next) = if let Some(path) = explicit {
            let Some(parent) = path.parent() else {
                return;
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
        if !self.visited.insert((path.clone(), subkey.to_owned())) {
            return;
        }
        let Some(sub) = self.files.load(&path) else {
            return;
        };
        let Ok(path) = path.canonicalize() else {
            return;
        };
        if !self.active.insert(path.clone()) {
            return;
        }
        if let Some(entry) = self.index.entries.get_mut(subkey) {
            if !entry.docs.is_empty() && !sub.docs.is_empty() {
                entry.docs.push_str("\n\n");
            }
            entry.docs.push_str(&sub.docs);
        }
        let path_dir = path.parent().unwrap_or(&next);
        self.module(
            subkey,
            &sub,
            Location {
                file: &path,
                dir: &next,
                path_dir,
                macro_depth: 0,
                ..loc
            },
            // A generated mod declaration can load a real file. Calls inside
            // that file are separate source invocations with their own limits.
            &mut Budget::default(),
        );
        self.active.remove(&path);
    }

    fn link(&mut self) {
        // Reserve explicit names before propagating any glob. The explicit
        // target may only resolve on a later pass (or in a different crate);
        // copying a glob first would also leak it into downstream modules.
        let mut explicit: HashMap<&str, HashSet<&str>> = HashMap::new();
        for (key, export) in &self.exports {
            if let Some(alias) = &export.alias {
                explicit.entry(key).or_default().insert(alias);
            }
        }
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
                    let reserved = explicit.get(key.as_str());
                    for (name, path) in names {
                        if reserved.is_some_and(|set| set.contains(name.as_str())) {
                            continue;
                        }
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
        // Lazy cross-crate lookups must try named exports before globs, too.
        self.exports
            .sort_by_key(|(_, export)| export.alias.is_none());
        for (key, export) in self.exports.drain(..) {
            if self.index.local(&key, &export.target).is_some() {
                continue;
            }
            let first = export.target.split("::").next().unwrap_or_default();
            let local = matches!(first, "crate" | "self" | "super")
                || self.index.local(&key, first).is_some();
            let entry = self.index.entries.get_mut(&key).unwrap();
            if local {
                if let Some(name) = export.alias {
                    entry.unresolved.insert(name, export.target);
                }
            } else {
                entry.external.push(export);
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
