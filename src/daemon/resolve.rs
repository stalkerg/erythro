//! Resolve semantic targets without guessing between declarations.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use crate::backends::{DocumentGuard, SemanticBackend};
use crate::protocol::{LocationItem, PositionTarget, SymbolItem, canonical_hash};
use anyhow::{Context, Result, anyhow, bail, ensure};

use crate::daemon::context::run_bounded;
use crate::daemon::workspace::Workspace;

pub(super) struct ResolvedTarget {
    pub at: PositionTarget,
    pub guard: Option<DocumentGuard>,
    pub location: Option<LocationItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResolveMode {
    ReadOnlyWithDeps(usize),
    WorkspaceOnly,
    StrictRename,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct Ambiguous {
    message: String,
    pub candidates: Vec<SymbolItem>,
}

/// Validate a read-only dependency file returned by rust-analyzer's library index.
async fn dependency_file(file: &Path) -> Result<PathBuf> {
    ensure!(
        file.is_absolute() && !file.components().any(|part| part == Component::ParentDir),
        "invalid dependency file path: {}",
        file.display()
    );
    let path = tokio::fs::canonicalize(file)
        .await
        .with_context(|| format!("cannot resolve dependency file: {}", file.display()))?;
    ensure!(
        tokio::fs::metadata(&path).await?.is_file(),
        "not a regular file: {}",
        file.display()
    );
    Ok(path)
}

/// Check before passing a caller-supplied path to the scan and LSP sync barrier.
pub(super) async fn workspace_file(root: &Path, file: &Path) -> Result<PathBuf> {
    ensure!(
        !file.components().any(|part| part == Component::ParentDir),
        "workspace path traversal: {}",
        file.display()
    );
    let path = tokio::fs::canonicalize(root.join(file))
        .await
        .with_context(|| format!("cannot resolve workspace file: {}", file.display()))?;
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("file outside workspace: {}", file.display()))?;
    ensure!(
        tokio::fs::metadata(&path).await?.is_file(),
        "not a regular file: {}",
        file.display()
    );
    Ok(relative.to_owned())
}

pub(super) struct Name<'a> {
    full: &'a str,
    prefix: Vec<&'a str>,
    pub leaf: &'a str,
}

fn ident(name: &str) -> &str {
    name.strip_prefix("r#").unwrap_or(name)
}

impl<'a> Name<'a> {
    pub fn parse(full: &'a str) -> Result<Self> {
        let mut prefix: Vec<_> = full
            .split("::")
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(ident)
            .collect();
        let leaf = prefix
            .pop()
            .filter(|s| !s.is_empty())
            .context("symbol must not be empty")?;
        Ok(Self { full, prefix, leaf })
    }

    pub fn matches_leaf(&self, actual: &str) -> bool {
        ident(actual) == self.leaf
    }

    fn in_outline(&self, item: &SymbolItem) -> bool {
        self.matches_leaf(&item.name)
            && self
                .prefix
                .last()
                .is_none_or(|parent| in_container(item, parent))
    }
}

// rust-analyzer labels inherent methods under "impl Type" in document outlines
// but may report just "Type" in workspace/symbol.
fn in_container(item: &SymbolItem, expected: &str) -> bool {
    item.container
        .as_deref()
        .is_some_and(|name| ident(name.strip_prefix("impl ").unwrap_or(name)) == expected)
}

fn matches_segment(part: &str, expected: &str) -> bool {
    if part == expected || (part.contains('-') && part.replace('-', "_") == expected) {
        return true;
    }
    // Cargo registry directories are "<crate>-<semver>" (e.g. "bevy_light-0.20.1"
    // or "proc-macro2-1.0.112"). Match the crate name prefix before "-<digits>.".
    part.match_indices('-').any(|(idx, _)| {
        let rest = &part[idx + 1..];
        let Some((major, _)) = rest.split_once('.') else {
            return false;
        };
        if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let stem = &part[..idx];
        stem == expected || (stem.contains('-') && stem.replace('-', "_") == expected)
    })
}

fn matches_prefix(item: &SymbolItem, prefix: &[&str]) -> bool {
    let Some((parent, earlier)) = prefix.split_last() else {
        return true;
    };
    // Crate and module components occur in order, possibly separated by
    // layout directories such as "src". A module can also be a file stem.
    let path = Path::new(&item.file);
    let mut parts = path
        .parent()
        .into_iter()
        .flat_map(Path::iter)
        .chain(path.file_stem())
        .filter_map(|part| part.to_str());
    let mut component = |name: &str| parts.any(|part| matches_segment(part, name));
    earlier.iter().all(|segment| component(segment))
        && (in_container(item, parent) || component(parent))
}

async fn source_line(root: &Path, file: &Path, line: u32) -> Result<String> {
    let source = tokio::fs::read_to_string(root.join(file))
        .await
        .with_context(|| format!("cannot read {}", file.display()))?;
    source
        .lines()
        .nth((line - 1) as usize)
        .map(str::to_owned)
        .with_context(|| format!("line {line} not found in {}", file.display()))
}

async fn source_line_with_digest(root: &Path, file: &Path, line: u32) -> Result<(String, String)> {
    let source = tokio::fs::read_to_string(root.join(file))
        .await
        .with_context(|| format!("cannot read {}", file.display()))?;
    let digest = canonical_hash(&source);
    let text = source
        .lines()
        .nth((line - 1) as usize)
        .map(str::to_owned)
        .with_context(|| format!("line {line} not found in {}", file.display()))?;
    Ok((text, digest))
}

fn on_line(file: &Path, line: u32, text: &str, leaf: &str) -> Result<u32> {
    let is_ident = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let mut columns = Vec::new();
    let mut previous = 0;
    let mut column = 1;
    for (offset, _) in text.match_indices(leaf) {
        // Use the start of the token for both "type" and "r#type".
        let start = text[..offset].strip_suffix("r#").map_or(offset, str::len);
        if (leaf == "r" && text[offset..].starts_with("r#"))
            || text.as_bytes()[..start].last().is_some_and(is_ident)
            || text
                .as_bytes()
                .get(offset + leaf.len())
                .is_some_and(is_ident)
        {
            continue;
        }
        column += text[previous..start].chars().count() as u32;
        previous = start;
        columns.push(column);
    }
    match columns.as_slice() {
        [] => bail!(
            "symbol '{leaf}' not found on {}:{line}; check the line or pass file, line and col",
            file.display()
        ),
        [col] => Ok(*col),
        _ => bail!(Ambiguous {
            message: format!(
                "ambiguous symbol '{leaf}' on {}:{line} at columns {columns:?}; pass file, line and col",
                file.display()
            ),
            candidates: columns
                .into_iter()
                .take(10)
                .map(|col| SymbolItem {
                    name: leaf.to_owned(),
                    kind: "identifier".into(),
                    file: file.display().to_string(),
                    line,
                    col,
                    container: None,
                    detail: None,
                })
                .collect(),
        }),
    }
}

fn describe(items: &[SymbolItem]) -> String {
    items
        .iter()
        .map(|item| {
            let parent = item
                .container
                .as_ref()
                .map_or(String::new(), |s| format!("{s}::"));
            format!(
                "{} {parent}{} {}:{}:{}",
                item.kind, item.name, item.file, item.line, item.col
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn unique(
    symbol: &str,
    mut items: Vec<SymbolItem>,
    suggestions: &[SymbolItem],
    searched_deps: bool,
) -> Result<SymbolItem> {
    let mut seen = HashSet::new();
    items.retain(|item| seen.insert((item.file.clone(), item.line, item.col)));
    if items.is_empty() {
        let scope = if searched_deps {
            "workspace or dependencies"
        } else {
            "workspace"
        };
        let hint = if suggestions.is_empty() {
            String::new()
        } else {
            format!("; did you mean: {}?", describe(suggestions))
        };
        bail!("symbol '{symbol}' not found in {scope}{hint}");
    }
    if items.len() > 1 {
        items.truncate(10);
        bail!(Ambiguous {
            message: format!(
                "ambiguous symbol '{symbol}': {}; pass file and line with the symbol, or file, line and col",
                describe(&items)
            ),
            candidates: items,
        });
    }
    let item = items.pop().unwrap();
    ensure!(
        item.line > 0 && item.col > 0,
        "invalid symbol position for '{symbol}'"
    );
    Ok(item)
}

fn workspace_item(item: &SymbolItem) -> bool {
    let file = Path::new(&item.file);
    file.is_relative() && !file.components().any(|part| part == Component::ParentDir)
}

fn apply_definition(item: &mut SymbolItem, def: LocationItem) {
    if def.line > 0 && def.col > 0 {
        item.file = def.file;
        item.line = def.line;
        item.col = def.col;
    }
}

type DepOrigin = (PathBuf, u32, u32);
type DepOrigins = HashMap<(String, u32, u32), Vec<DepOrigin>>;

async fn dependency_matches(
    lsp: &dyn SemanticBackend,
    id: &str,
    root: &Path,
    name: &Name<'_>,
    workspace_count: usize,
    dep_concurrency: usize,
) -> Result<(Vec<SymbolItem>, Vec<SymbolItem>, DepOrigins)> {
    let mut matches = Vec::new();
    let mut suggestions = Vec::new();

    // Try qualified lookup first so rust-analyzer can narrow directly to a crate/module
    // even when the leaf name has many fuzzy hits across dependencies.
    if !name.prefix.is_empty() {
        let raw = lsp.search_api(id, root, name.full, true, 64).await?;
        for item in raw.into_iter().filter(|item| !workspace_item(item)) {
            if name.matches_leaf(&item.name) && matches_prefix(&item, &name.prefix) {
                matches.push(item);
            }
        }
    }

    if matches.is_empty() {
        // Reserve room beyond workspace hits so the '*#' library query is not starved.
        let budget = workspace_count.saturating_add(256);
        let raw = lsp.search_api(id, root, name.leaf, true, budget).await?;
        for item in raw.into_iter().filter(|item| !workspace_item(item)) {
            if name.matches_leaf(&item.name) && matches_prefix(&item, &name.prefix) {
                matches.push(item);
            } else if suggestions.len() < 5 {
                suggestions.push(item);
            }
        }
    }

    let mut seen = HashSet::new();
    matches.retain(|item| seen.insert((item.file.clone(), item.line, item.col)));

    // Collapse pub-use re-export chains (e.g. bevy_pbr / bevy_light / tokio::net)
    // onto their single canonical declaration so references/impls resolve cleanly.
    // Track original external re-export provenance in case a dependency re-exports a workspace item.
    let mut dep_origins: DepOrigins = HashMap::new();
    if matches.len() <= 16 && !matches.is_empty() {
        let originals: Vec<DepOrigin> = matches
            .iter()
            .map(|item| (PathBuf::from(&item.file), item.line, item.col))
            .collect();
        let futs: Vec<_> = originals
            .iter()
            .map(|(file, line, col)| {
                let file = file.clone();
                let (line, col) = (*line, *col);
                async move {
                    lsp.definition(id, root, &file, line, col)
                        .await
                        .ok()
                        .flatten()
                }
            })
            .collect();
        let defs = run_bounded(dep_concurrency, futs).await;
        for ((item, origin), def) in matches.iter_mut().zip(originals).zip(defs) {
            if let Ok(Some(def)) = def {
                apply_definition(item, def);
                dep_origins
                    .entry((item.file.clone(), item.line, item.col))
                    .or_default()
                    .push(origin);
            }
        }
    }

    Ok((matches, suggestions, dep_origins))
}

pub(super) async fn workspace_position(
    lsp: &dyn SemanticBackend,
    tree: &Workspace,
    name: &Name<'_>,
    mode: ResolveMode,
) -> Result<(PositionTarget, Option<DocumentGuard>)> {
    let id = &tree.id;
    let root = &tree.root;
    let strict_for_rename = mode == ResolveMode::StrictRename;
    let truncated_error = || {
        anyhow!(
            "workspace symbol list was truncated while resolving '{}'; narrow the search with file or use file:line:col",
            name.full
        )
    };
    let search = async |query: &str, limit: usize| -> Result<_> {
        // Check the raw list before discarding fuzzy hits or duplicate locations.
        let mut raw = lsp.search_api(id, root, query, false, limit + 1).await?;
        let truncated = raw.len() > limit;
        if truncated && strict_for_rename {
            return Err(truncated_error());
        }
        raw.truncate(limit);
        let raw_len = raw.len();
        Ok((raw.into_iter().filter(workspace_item), truncated, raw_len))
    };
    let mut matches = Vec::new();
    let mut suggestions = Vec::new();
    let mut outline_guards: HashMap<PathBuf, DocumentGuard> = HashMap::new();
    let watermark = lsp.session_generation(id, root).await?;
    let (items, mut truncated, workspace_count) = search(name.leaf, 256).await?;
    for item in items {
        if name.matches_leaf(&item.name) && matches_prefix(&item, &name.prefix) {
            matches.push(item);
        } else if suggestions.len() < 5 {
            suggestions.push(item);
        }
    }

    // workspace/symbol may omit fields and inherent methods. Restrict the
    // fallback to files declaring the requested parent; never walk the tree.
    if matches.is_empty()
        && !truncated
        && let Some((container, prefix)) = name.prefix.split_last()
    {
        let mut files = HashSet::new();
        let (parents, parents_truncated, _) = search(container, 64).await?;
        truncated = parents_truncated;
        for parent in parents {
            if ident(&parent.name) != *container || !matches_prefix(&parent, prefix) {
                continue;
            }
            let file = workspace_file(root, Path::new(&parent.file)).await?;
            if !files.insert(file.clone()) {
                continue;
            }
            if files.len() > 5 {
                // A single hit from a truncated search is not a unique target.
                if !matches.is_empty() {
                    unique(name.full, matches, &[], false)?;
                } else if truncated {
                    return Err(truncated_error());
                }
                bail!(
                    "too many files declare '{container}'; pass file or a more specific symbol path"
                );
            }
            let (outline, guard) = lsp.outline_guarded(id, root, &file).await?;
            if let Some(guard) = guard {
                outline_guards.insert(file.clone(), guard);
            }
            matches.extend(
                outline
                    .into_iter()
                    .filter(|item| name.in_outline(item) && workspace_item(item)),
            );
        }
    }
    if truncated && matches.is_empty() {
        return Err(truncated_error());
    }

    let mut searched_deps = false;
    let mut dep_origins: DepOrigins = HashMap::new();
    if matches.is_empty()
        && let ResolveMode::ReadOnlyWithDeps(dep_concurrency) = mode
    {
        searched_deps = true;
        let (dep_matches, dep_suggestions, origins) =
            dependency_matches(lsp, id, root, name, workspace_count, dep_concurrency).await?;
        matches = dep_matches;
        dep_origins = origins;
        if suggestions.is_empty() {
            suggestions = dep_suggestions;
        }
    }

    let mut item = unique(name.full, matches, &suggestions, searched_deps)?;
    let item_dep_origins = dep_origins
        .remove(&(item.file.clone(), item.line, item.col))
        .unwrap_or_default();
    let dep_concurrency = match mode {
        ResolveMode::ReadOnlyWithDeps(limit) => limit.max(1),
        _ => 1,
    };
    let (file, guard) = if workspace_item(&item) {
        let file = workspace_file(root, Path::new(&item.file)).await?;
        if let Some(guard) = outline_guards.remove(&file) {
            // Sync the resolved file, then verify its snapshot still matches the
            // outline that produced these coordinates.
            lsp.sync_files(id, root, std::slice::from_ref(&file))
                .await?;
            let after = lsp.document_snapshot(id, root, &file).await?;
            if after.as_ref().is_some_and(|after| after != &guard)
                || (after.is_none() && (watermark.is_some() || guard.generation.is_some()))
            {
                bail!("document changed during semantic query; retry with current source");
            }
            (file, Some(guard))
        } else {
            let before = lsp.document_snapshot(id, root, &file).await?;
            let current_watermark = lsp.session_generation(id, root).await?;
            let edited_during_search = watermark.is_some()
                && current_watermark
                    .is_some_and(|cur| cur.edit_generation != watermark.unwrap().edit_generation);
            if edited_during_search {
                bail!("document changed during semantic query; retry with current source");
            }
            // The workspace scan already covered Rust sources, but this file
            // was not an explicit input to the initial LSP sync.
            lsp.sync_files(id, root, std::slice::from_ref(&file))
                .await?;
            let after = lsp.document_snapshot(id, root, &file).await?;
            let after_sync_watermark = lsp.session_generation(id, root).await?;
            if watermark.is_some()
                && after_sync_watermark
                    .is_some_and(|cur| cur.edit_generation != watermark.unwrap().edit_generation)
            {
                bail!("document changed during semantic query; retry with current source");
            }

            let opened_before_search = before.as_ref().is_some_and(|snap| {
                snap.generation
                    .is_some_and(|g| watermark.is_none_or(|w| g < w.open_generation))
            });
            if opened_before_search {
                if after != before {
                    bail!("document changed during semantic query; retry with current source");
                }
                (file, after)
            } else if let Some(after_snap) = after {
                // The document was unopened (or first-opened concurrently) when lookup ran.
                // Reconfirm the target against the now-synchronized document.
                let recheck_watermark = after_sync_watermark;
                if !item_dep_origins.is_empty() {
                    let futs: Vec<_> = item_dep_origins
                        .iter()
                        .map(|(orig_file, orig_line, orig_col)| {
                            let orig_file = orig_file.clone();
                            let (orig_line, orig_col) = (*orig_line, *orig_col);
                            async move {
                                lsp.definition(id, root, &orig_file, orig_line, orig_col)
                                    .await
                            }
                        })
                        .collect();
                    let reconfirmed = run_bounded(dep_concurrency, futs).await;
                    let mut agreed: Option<(u32, u32)> = None;
                    for outcome in reconfirmed {
                        let confirmed = outcome
                            .map_err(|_| {
                                anyhow!(
                                    "document changed during semantic query; retry with current source"
                                )
                            })??
                            .ok_or_else(|| {
                                anyhow!(
                                    "document changed during semantic query; retry with current source"
                                )
                            })?;
                        let confirmed_file = workspace_file(root, Path::new(&confirmed.file))
                            .await
                            .map_err(|_| {
                                anyhow!(
                                    "document changed during semantic query; retry with current source"
                                )
                            })?;
                        if confirmed_file != file || confirmed.line == 0 || confirmed.col == 0 {
                            bail!(
                                "document changed during semantic query; retry with current source"
                            );
                        }
                        let pos = (confirmed.line, confirmed.col);
                        if agreed.is_some_and(|prev| prev != pos) {
                            bail!(
                                "document changed during semantic query; retry with current source"
                            );
                        }
                        agreed = Some(pos);
                    }
                    let (confirmed_line, confirmed_col) = agreed.ok_or_else(|| {
                        anyhow!("document changed during semantic query; retry with current source")
                    })?;
                    if lsp.document_snapshot(id, root, &file).await?.as_ref() != Some(&after_snap)
                        || (recheck_watermark.is_some()
                            && lsp.session_generation(id, root).await?.is_some_and(|cur| {
                                cur.edit_generation != recheck_watermark.unwrap().edit_generation
                            }))
                    {
                        bail!("document changed during semantic query; retry with current source");
                    }
                    item.line = confirmed_line;
                    item.col = confirmed_col;
                } else {
                    let (recheck_items, recheck_truncated, _) = search(name.leaf, 256).await?;
                    if recheck_truncated && strict_for_rename {
                        return Err(truncated_error());
                    }
                    let recheck_matches: Vec<_> = recheck_items
                        .filter(|cand| {
                            name.matches_leaf(&cand.name) && matches_prefix(cand, &name.prefix)
                        })
                        .collect();
                    let confirmed =
                        unique(name.full, recheck_matches, &[], false).map_err(|_| {
                            anyhow!(
                                "document changed during semantic query; retry with current source"
                            )
                        })?;
                    let confirmed_file = workspace_file(root, Path::new(&confirmed.file))
                        .await
                        .map_err(|_| {
                            anyhow!(
                                "document changed during semantic query; retry with current source"
                            )
                        })?;
                    if confirmed_file != file
                        || lsp.document_snapshot(id, root, &file).await?.as_ref()
                            != Some(&after_snap)
                        || (recheck_watermark.is_some()
                            && lsp.session_generation(id, root).await?.is_some_and(|cur| {
                                cur.edit_generation != recheck_watermark.unwrap().edit_generation
                            }))
                    {
                        bail!("document changed during semantic query; retry with current source");
                    }
                    item = confirmed;
                }
                (file, Some(after_snap))
            } else if watermark.is_some() {
                // Backend supports generation/snapshot tracking, yet the file has no synced
                // snapshot after sync_files (e.g. disappeared during sync): never bind stale coords.
                bail!("document changed during semantic query; retry with current source");
            } else {
                let text = tokio::fs::read_to_string(root.join(&file))
                    .await
                    .with_context(|| format!("cannot read {}", file.display()))?;
                (
                    file,
                    Some(DocumentGuard {
                        digest: Some(canonical_hash(&text)),
                        generation: None,
                    }),
                )
            }
        }
    } else {
        (dependency_file(Path::new(&item.file)).await?, None)
    };
    Ok((
        PositionTarget {
            file,
            line: item.line,
            col: item.col,
        },
        guard,
    ))
}

/// Exact coordinates intentionally omit the optional resolution metadata.
pub(super) async fn resolve_target(
    lsp: &dyn SemanticBackend,
    tree: &Workspace,
    file: Option<&PathBuf>,
    line: Option<u32>,
    col: Option<u32>,
    name: Option<&Name<'_>>,
    mode: ResolveMode,
) -> Result<ResolvedTarget> {
    let Some(name) = name else {
        let (Some(file), Some(line), Some(col)) = (file, line, col) else {
            bail!("pass file, line and col, or a symbol");
        };
        return Ok(ResolvedTarget {
            at: PositionTarget {
                file: file.clone(),
                line,
                col,
            },
            guard: None,
            location: None,
        });
    };
    let root = &tree.root;
    let (at, guard, preview) = match (file, line) {
        (Some(file), Some(line)) => {
            let (text, digest) = source_line_with_digest(root, file, line).await?;
            let col = on_line(file, line, &text, name.leaf)?;
            (
                PositionTarget {
                    file: file.clone(),
                    line,
                    col,
                },
                Some(DocumentGuard {
                    digest: Some(digest),
                    generation: None,
                }),
                Some(text),
            )
        }
        (Some(file), None) => {
            let (outline, guard) = lsp.outline_guarded(&tree.id, root, file).await?;
            let matches: Vec<_> = outline
                .into_iter()
                .filter(|item| name.in_outline(item))
                .collect();
            ensure!(
                !matches.is_empty(),
                "symbol '{}' not found in {}",
                name.full,
                file.display()
            );
            let item = unique(name.full, matches, &[], false)?;
            (
                PositionTarget {
                    file: file.clone(),
                    line: item.line,
                    col: item.col,
                },
                guard,
                None,
            )
        }
        (None, None) => {
            let (at, guard) = workspace_position(lsp, tree, name, mode).await?;
            (at, guard, None)
        }
        (None, Some(_)) => bail!("line requires file; pass a symbol alone for workspace search"),
    };
    let preview = match preview {
        Some(text) => Some(text),
        None => source_line(root, &at.file, at.line).await.ok(),
    };
    let location = LocationItem {
        file: at.file.display().to_string(),
        line: at.line,
        col: at.col,
        preview: preview.map(|s| s.trim().to_owned()),
    };
    Ok(ResolvedTarget {
        at,
        guard,
        location: Some(location),
    })
}
