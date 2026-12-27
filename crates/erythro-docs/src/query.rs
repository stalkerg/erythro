//! Query only the public API tree, retaining the requested path through aliases.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::Arc;

use erythro_protocol::{
    BackendError, DocEntrySummary, DocItemDetail, DocItemKind as Kind, DocMethodSummary, DocOrigin,
    DocSearchHit, DocsItemResponse,
};

use crate::cache::Cache;
use crate::index::{Entry, Index, join};
use crate::metadata::{Graph, NO_SRC, Package, normalize};
use crate::parser::{Export, summary};

const COMPACT_DOCS: usize = 2000;

fn split(path: &str) -> (&str, &str) {
    path.split_once("::").unwrap_or((path, ""))
}

fn forward<'a>(graph: &'a Graph, from: &Package, export: &Export) -> Option<(&'a Package, String)> {
    let (name, rest) = split(&export.target);
    Some((graph.dependency(from, name)?, rest.to_owned()))
}

fn resolve(
    cache: &Cache,
    graph: &Graph,
    package: &Package,
    path: &str,
    depth: usize,
) -> Result<Option<(Arc<Index>, String)>, BackendError> {
    if depth > 8 {
        return Ok(None);
    }
    let index = cache.get(package)?;
    let mut key = String::new();
    let mut rest = path;
    while !rest.is_empty() {
        let Some(parent) = index.entries.get(&key) else {
            return Ok(None);
        };
        let (name, tail) = split(rest);
        if let Some(target) = parent.children.get(name) {
            key.clone_from(target);
            rest = tail;
            continue;
        }
        // Follow the exact resolved dependency edge, including renamed and
        // version-disambiguated crates. A glob forwards the whole remaining path.
        for export in &parent.external {
            if export.alias.as_deref().is_some_and(|alias| alias != name) {
                continue;
            }
            if let Some((dep, prefix)) = forward(graph, package, export) {
                let suffix = if export.alias.is_some() { tail } else { rest };
                let path = if suffix.is_empty() {
                    prefix
                } else {
                    join(&prefix, suffix)
                };
                if let Some(found) = resolve(cache, graph, dep, &path, depth + 1)? {
                    return Ok(Some(found));
                }
            }
        }
        return Ok(None);
    }
    Ok(index.entries.contains_key(&key).then_some((index, key)))
}

fn card(
    package: &Package,
    path: String,
    index: &Index,
    entry: &Entry,
    max: usize,
    full: bool,
) -> DocItemDetail {
    let mut children: Vec<_> = entry.fields.iter().take(max).cloned().collect();
    for field in &mut children {
        field.path = join(&path, &field.name);
    }
    let mut methods = Vec::new();
    let mut truncated = entry.fields.len() > max;
    for (name, target) in &entry.children {
        let Some(child) = index.entries.get(target) else {
            continue;
        };
        if child.kind == Kind::Method {
            if methods.len() == max {
                truncated = true;
                continue;
            }
            methods.push(DocMethodSummary {
                name: name.clone(),
                signature: child.signature.clone(),
                source: Some(child.source.clone()),
                summary: summary(&child.docs),
            });
        } else {
            if children.len() == max {
                truncated = true;
                continue;
            }
            children.push(DocEntrySummary {
                name: name.clone(),
                kind: child.kind,
                path: join(&path, name),
                signature: Some(child.signature.clone()),
                source: Some(child.source.clone()),
                summary: summary(&child.docs),
            });
        }
    }
    for export in &entry.external {
        let Some(name) = &export.alias else { continue };
        if children.iter().any(|c| &c.name == name) {
            continue;
        }
        if children.len() == max {
            truncated = true;
            break;
        }
        children.push(DocEntrySummary {
            kind: Kind::Reexport,
            name: name.clone(),
            path: join(&path, name),
            signature: Some(format!("pub use {}", export.target)),
            source: None,
            summary: None,
        });
    }
    let mut docs = entry.docs.as_str();
    if !full && let Some((i, _)) = docs.char_indices().nth(COMPACT_DOCS) {
        docs = &docs[..i];
        truncated = true;
    }
    DocItemDetail {
        kind: entry.kind,
        path,
        crate_name: package.info.name.clone(),
        crate_version: package.info.version.clone(),
        origin: package.info.origin,
        source: Some(entry.source.clone()),
        signature: Some(entry.signature.clone()),
        summary: summary(docs),
        docs: (!docs.is_empty()).then(|| docs.to_owned()),
        children,
        methods,
        trait_impls: entry.traits.clone(),
        truncated,
    }
}

fn suggest(query: &str, paths: impl IntoIterator<Item = String>) -> Vec<String> {
    let needle = query.rsplit("::").next().unwrap_or_default().to_lowercase();
    let mut scores = Vec::new();
    for path in paths {
        let name = path.rsplit("::").next().unwrap_or_default().to_lowercase();
        let prefix = name
            .chars()
            .zip(needle.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let rank = if name == needle {
            0
        } else if name.starts_with(&needle) {
            1
        } else if name.contains(&needle) || needle.contains(&name) {
            2
        } else if prefix >= 3 {
            3
        } else {
            continue;
        };
        scores.push((rank, std::cmp::Reverse(prefix), path.len(), path));
    }
    scores.sort_unstable();
    scores.dedup();
    scores.into_iter().take(5).map(|(_, _, _, p)| p).collect()
}

pub fn item(
    cache: &Cache,
    graph: &Graph,
    path: &str,
    max: usize,
    full: bool,
) -> Result<DocsItemResponse, BackendError> {
    let mut result = DocsItemResponse {
        revision_id: 0,
        found: false,
        item: None,
        suggestions: Vec::new(),
        note: None,
    };
    let (name, rest) = split(path);
    let Some(package) = graph.find(&normalize(name)) else {
        result.suggestions = suggest(
            &normalize(name),
            graph.packages.iter().map(|p| p.name.clone()),
        );
        result.note = Some("Crate not found in this workspace or its locked dependencies.".into());
        return Ok(result);
    };
    if package.info.origin == DocOrigin::Stdlib && !package.src.is_file() {
        result.note = Some(NO_SRC.into());
        return Ok(result);
    }
    if let Some((index, key)) = resolve(cache, graph, package, rest, 0)? {
        let path = if rest.is_empty() {
            package.name.clone()
        } else {
            join(&package.name, rest)
        };
        result.found = true;
        result.item = Some(card(package, path, &index, &index.entries[&key], max, full));
    } else {
        let index = cache.get(package)?;
        let candidates = paths(&index, &package.name, "").flat_map(|(path, key)| {
            let aliases = index
                .entries
                .get(key)
                .into_iter()
                .flat_map(|entry| &entry.external)
                .filter_map(|export| export.alias.as_ref())
                .map(|name| join(&path, name))
                .collect::<Vec<_>>();
            std::iter::once(path).chain(aliases)
        });
        result.suggestions = suggest(rest, candidates);
    }
    Ok(result)
}

// Breadth-first traversal prefers the shortest API path. Visit a re-exported
// module's subtree once even when it is reachable under several names.
fn paths<'a>(
    index: &'a Index,
    root: &str,
    start: &'a str,
) -> impl Iterator<Item = (String, &'a str)> {
    let mut queue = VecDeque::from([(root.to_owned(), start)]);
    let mut visited = HashSet::new();
    std::iter::from_fn(move || {
        let (path, key) = queue.pop_front()?;
        if visited.insert(key)
            && let Some(entry) = index.entries.get(key)
        {
            for (name, child) in &entry.children {
                queue.push_back((join(&path, name), child.as_str()));
            }
        }
        Some((path, key))
    })
}

pub type Ranked = (u8, DocSearchHit);

fn score(terms: &[String], path: &str, signature: &str, docs: &str) -> Option<(u8, &'static str)> {
    let path = path.to_lowercase();
    let name = path.rsplit("::").next()?;
    let mut sig = None;
    let mut text = None;
    let mut rank = 0;
    for term in terms {
        // Hyphen normalization belongs to Rust names, not to prose. For
        // instance "best-effort" must still match a literal doc comment.
        let normalized = term.contains('-').then(|| normalize(term));
        let ident = normalized.as_deref().unwrap_or(term);
        let part = if name == ident || path == ident {
            0
        } else if name.starts_with(ident) {
            1
        } else if name.contains(ident) {
            2
        } else if path.contains(ident) {
            3
        } else if sig
            .get_or_insert_with(|| signature.to_lowercase())
            .contains(term)
        {
            4
        } else if text
            .get_or_insert_with(|| docs.to_lowercase())
            .contains(term)
        {
            5
        } else {
            return None;
        };
        rank = rank.max(part);
    }
    Some((
        rank,
        match rank {
            5 => "docs",
            4 => "signature",
            _ => "name",
        },
    ))
}

fn hit(package: &Package, terms: &[String], path: String, entry: &Entry) -> Option<Ranked> {
    let (rank, matched_in) = score(terms, &path, &entry.signature, &entry.docs)?;
    Some((
        rank,
        DocSearchHit {
            kind: entry.kind,
            path,
            crate_name: package.info.name.clone(),
            crate_version: package.info.version.clone(),
            origin: package.info.origin,
            signature: Some(entry.signature.clone()),
            summary: summary(&entry.docs),
            source: Some(entry.source.clone()),
            matched_in: matched_in.into(),
        },
    ))
}

pub fn search(
    cache: &Cache,
    graph: &Graph,
    package: &Package,
    terms: &[String],
    scoped: bool,
) -> Result<Vec<Ranked>, BackendError> {
    let index = cache.get(package)?;
    let mut best = BTreeMap::new();
    for (path, key) in paths(&index, &package.name, "") {
        let Some(entry) = index.entries.get(key) else {
            continue;
        };
        if let Some(candidate) = hit(package, terms, path.clone(), entry) {
            let current = best
                .entry(key.to_owned())
                .or_insert_with(|| candidate.clone());
            if candidate.0 < current.0 {
                *current = candidate;
            }
        }
        // Avoid pulling in every transitive package during an unscoped search.
        // Explicit aliases can be checked by name before opening the target.
        for export in &entry.external {
            let Some((dep, prefix)) = forward(graph, package, export) else {
                continue;
            };
            let alias = export.alias.as_deref().map(|name| join(&path, name));
            let base = alias.as_deref().unwrap_or(&path);
            if !scoped && (alias.is_none() || score(terms, base, "", "").is_none()) {
                let prefix = format!("{}::", base.to_lowercase());
                if !terms
                    .iter()
                    .any(|term| normalize(term).starts_with(&prefix))
                {
                    continue;
                }
            }
            if let Some((external, key)) = resolve(cache, graph, dep, &prefix, 1)? {
                // A named export includes the item; a glob includes only its children.
                for (p, k) in paths(&external, base, &key).skip(usize::from(alias.is_none())) {
                    if let Some(entry) = external.entries.get(k)
                        && let Some(candidate) = hit(package, terms, p.clone(), entry)
                    {
                        best.entry(p).or_insert(candidate);
                    }
                }
            }
        }
    }
    Ok(best.into_values().collect())
}
