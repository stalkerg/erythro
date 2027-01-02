//! Semantic navigation, batch read-only context queries, rename, and effects routing.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;

use crate::protocol::*;
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, to_value};

use crate::daemon::resolve;
use crate::daemon::server::{Coordinator, pull};
use crate::daemon::workspace::Workspace;

const MAX_BATCH_CONCURRENCY: usize = 4;
const STANDALONE_DEP_DEF_CONCURRENCY: usize = 4;
const BATCH_DEP_DEF_CONCURRENCY: usize = 2;

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_owned()
    }
}

/// Poll up to `limit` futures concurrently within the owning task, preserving slot order.
/// Dropping the returned future drops every active sub-future before releasing outer guards.
/// Individual future panics are caught per slot so sibling queries still complete cleanly.
pub(super) async fn run_bounded<T, F>(
    limit: usize,
    items: Vec<F>,
) -> Vec<std::result::Result<T, String>>
where
    F: Future<Output = T>,
{
    let limit = limit.max(1);
    let total = items.len();
    let mut pending = items.into_iter().enumerate();
    let mut active: Vec<(usize, Pin<Box<F>>)> = Vec::with_capacity(limit.min(total));
    let mut results: Vec<Option<std::result::Result<T, String>>> =
        (0..total).map(|_| None).collect();

    std::future::poll_fn(|cx| {
        while active.len() < limit {
            let Some((idx, fut)) = pending.next() else {
                break;
            };
            active.push((idx, Box::pin(fut)));
        }
        let mut i = 0;
        while i < active.len() {
            let poll = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                active[i].1.as_mut().poll(cx)
            }));
            match poll {
                Ok(Poll::Ready(value)) => {
                    let (idx, _) = active.swap_remove(i);
                    results[idx] = Some(Ok(value));
                    if let Some((next_idx, next_fut)) = pending.next() {
                        active.push((next_idx, Box::pin(next_fut)));
                    }
                }
                Ok(Poll::Pending) => i += 1,
                Err(payload) => {
                    let (idx, panicked) = active.swap_remove(i);
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        drop(panicked);
                    }));
                    results[idx] = Some(Err(panic_message(payload)));
                    if let Some((next_idx, next_fut)) = pending.next() {
                        active.push((next_idx, Box::pin(next_fut)));
                    }
                }
            }
        }
        if active.is_empty() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;

    results.into_iter().map(Option::unwrap).collect()
}

impl Coordinator {
    pub(crate) async fn context(self: &Arc<Self>, query: Query) -> Result<Value> {
        let (ctx, file, name) = query.inputs()?;
        let tree = self.open(ctx).await?;
        let _session = pull(&tree, ctx).await?;
        let _semantic = tree.semantic.lock().await;
        let file = checked_file(&tree, file).await?;
        let revision_id = self.sync_context(&tree, ctx, file.as_slice()).await?;
        self.execute_context(
            &tree,
            revision_id,
            &query,
            file.as_ref(),
            name,
            STANDALONE_DEP_DEF_CONCURRENCY,
        )
        .await
    }

    pub(crate) async fn context_batch(
        self: &Arc<Self>,
        p: ContextBatchParams,
    ) -> Result<ContextBatchResponse> {
        ensure!(
            (1..=MAX_CONTEXT_BATCH).contains(&p.queries.len()),
            "context.batch requires 1..={MAX_CONTEXT_BATCH} queries"
        );
        let tree = self.open(&p.ctx).await?;
        let _session = pull(&tree, &p.ctx).await?;
        let _semantic = tree.semantic.lock().await;

        // Keep validation failures in their original slots, but never pass an
        // unchecked path to the shared scan or the semantic worker.
        let mut valid_paths = Vec::new();
        let mut prepared = Vec::with_capacity(p.queries.len());
        for q in p.queries {
            let kind = q.kind_name();
            let query = Query::from(q);
            let checked = query.batch_file(&tree).await;
            if let Ok(Some(path)) = &checked
                && !valid_paths.contains(path)
            {
                valid_paths.push(path.clone());
            }
            prepared.push((kind, query, checked));
        }

        let revision_id = self.sync_context(&tree, &p.ctx, &valid_paths).await?;
        let mut results: Vec<Option<ContextBatchEntry>> = vec![None; prepared.len()];
        let mut run_slots = Vec::with_capacity(prepared.len());
        let mut futs = Vec::with_capacity(prepared.len());
        for (idx, (kind, query, checked)) in prepared.into_iter().enumerate() {
            let target = query.target();
            let file = match checked {
                Ok(file) => file,
                Err(err) => {
                    results[idx] = Some(batch_entry(kind, target, Err(err)));
                    continue;
                }
            };
            run_slots.push((idx, kind, target.clone()));
            let tree = &tree;
            futs.push(async move {
                let outcome = match query.inputs() {
                    Ok((_, _, name)) => {
                        self.execute_context(
                            tree,
                            revision_id,
                            &query,
                            file.as_ref(),
                            name,
                            BATCH_DEP_DEF_CONCURRENCY,
                        )
                        .await
                    }
                    Err(err) => Err(err),
                };
                batch_entry(kind, target, outcome)
            });
        }
        let completed = run_bounded(MAX_BATCH_CONCURRENCY, futs).await;
        for ((slot, kind, target), outcome) in run_slots.into_iter().zip(completed) {
            let entry = match outcome {
                Ok(entry) => entry,
                Err(msg) => batch_entry(
                    kind,
                    target,
                    Err(anyhow::anyhow!("context query panicked: {msg}")),
                ),
            };
            results[slot] = Some(entry);
        }
        Ok(ContextBatchResponse {
            revision_id,
            results: results.into_iter().map(Option::unwrap).collect(),
        })
    }

    async fn sync_context(
        &self,
        tree: &Workspace,
        ctx: &ClientContext,
        paths: &[PathBuf],
    ) -> Result<RevisionId> {
        let cargo = &self.server.cargo;
        let lsp = &self.server.lsp;
        let revision_id = tree.scan(cargo.as_ref(), paths).await?.revision_id;
        let toolchain = cargo.resolve_toolchain(&tree.root, &ctx.env).await?;
        tree.sync_semantic(lsp.as_ref(), &toolchain, ctx).await?;
        Ok(revision_id)
    }

    async fn execute_context(
        &self,
        tree: &Workspace,
        revision_id: RevisionId,
        query: &Query,
        file: Option<&PathBuf>,
        name: Option<resolve::Name<'_>>,
        dep_concurrency: usize,
    ) -> Result<Value> {
        let lsp = &self.server.lsp;
        let id = &tree.id;
        let root = &tree.root;
        let mode = match query {
            Query::Symbol(_) | Query::References(_) | Query::Implementations(_) => {
                resolve::ResolveMode::ReadOnlyWithDeps(dep_concurrency)
            }
            Query::Rename(_) => resolve::ResolveMode::StrictRename,
            _ => resolve::ResolveMode::WorkspaceOnly,
        };
        let position = |line, col| {
            resolve::resolve_target(lsp.as_ref(), tree, file, line, col, name.as_ref(), mode)
        };
        Ok(match query {
            Query::Outline(_) => to_value(ContextOutlineResponse {
                revision_id,
                items: lsp
                    .outline(id, root, file.context("outline requires a path")?)
                    .await?,
            })?,
            Query::Search(p) => to_value(ContextSearchApiResponse {
                revision_id,
                matches: lsp
                    .search_api(id, root, &p.query, p.include_deps, p.limit.unwrap_or(50))
                    .await?,
            })?,
            Query::Symbol(p) => {
                let resolved = position(p.line, p.col).await?;
                let mut result = lsp
                    .symbol_info(
                        id,
                        root,
                        &resolved.at.file,
                        resolved.at.line,
                        resolved.at.col,
                        resolved.guard.as_ref(),
                    )
                    .await?;
                result.revision_id = revision_id;
                result.resolved = resolved.location;
                to_value(result)?
            }
            Query::References(p) | Query::Implementations(p) => {
                let resolved = position(p.line, p.col).await?;
                let limit = p.limit.unwrap_or(50);
                let fetch = limit.saturating_add(1);
                let mut locations = if matches!(query, Query::References(_)) {
                    lsp.references(
                        id,
                        root,
                        &resolved.at.file,
                        resolved.at.line,
                        resolved.at.col,
                        fetch,
                        resolved.guard.as_ref(),
                    )
                    .await?
                } else {
                    lsp.implementations(
                        id,
                        root,
                        &resolved.at.file,
                        resolved.at.line,
                        resolved.at.col,
                        fetch,
                        resolved.guard.as_ref(),
                    )
                    .await?
                };
                let truncated = locations.len() > limit;
                locations.truncate(limit);
                to_value(ContextLocationsResponse {
                    revision_id,
                    resolved: resolved.location,
                    locations,
                    truncated,
                })?
            }
            Query::Expand(p) => {
                let resolved = position(p.line, p.col).await?;
                let mut result = lsp
                    .expand_macro(
                        id,
                        root,
                        &resolved.at.file,
                        resolved.at.line,
                        resolved.at.col,
                        resolved.guard.as_ref(),
                    )
                    .await?;
                result.revision_id = revision_id;
                result.resolved = resolved.location;
                to_value(result)?
            }
            Query::Rename(p) => {
                ensure!(!p.new_name.trim().is_empty(), "new_name must not be empty");
                let resolved = position(p.line, p.col).await?;
                // Edits can span open files whose watcher events have not arrived yet.
                lsp.refresh_open_documents(id, root).await?;
                let mut result = lsp
                    .rename(
                        id,
                        root,
                        &resolved.at.file,
                        resolved.at.line,
                        resolved.at.col,
                        &p.new_name,
                        resolved.guard.as_ref(),
                    )
                    .await?;
                if let (Some(name), Some(actual)) = (&name, &result.old_name) {
                    ensure!(
                        name.matches_leaf(actual),
                        "rename target mismatch: requested '{}', but rust-analyzer resolved '{actual}'",
                        name.leaf
                    );
                }
                result.revision_id = revision_id;
                result.resolved = resolved.location;
                result.applied = false;
                if p.apply {
                    result = crate::daemon::rename::apply(tree, self.server.cargo.as_ref(), result)
                        .await?;
                }
                to_value(result)?
            }
            Query::Effects(p) => {
                let mut result = if let Some(file) = file {
                    lsp.inspect_effects(id, root, file, p.line, p.col, p.symbol.as_deref(), None)
                        .await?
                } else if let Some(name) = name {
                    let (at, guard) = resolve::workspace_position(
                        lsp.as_ref(),
                        tree,
                        &name,
                        resolve::ResolveMode::WorkspaceOnly,
                    )
                    .await?;
                    lsp.inspect_effects(
                        id,
                        root,
                        &at.file,
                        Some(at.line),
                        Some(at.col),
                        Some(name.leaf),
                        guard.as_ref(),
                    )
                    .await?
                } else {
                    bail!("effects requires a file or symbol");
                };
                result.revision_id = revision_id;
                to_value(result)?
            }
        })
    }
}

fn batch_entry(kind: &str, target: Option<String>, outcome: Result<Value>) -> ContextBatchEntry {
    let kind = kind.to_string();
    match outcome {
        Ok(value) => ContextBatchEntry {
            kind,
            target,
            ok: true,
            result: Some(value),
            error: None,
            candidates: vec![],
        },
        Err(err) => ContextBatchEntry {
            kind,
            target,
            ok: false,
            result: None,
            error: Some(err.to_string()),
            candidates: err
                .downcast_ref::<resolve::Ambiguous>()
                .map(|a| a.candidates.clone())
                .unwrap_or_default(),
        },
    }
}

async fn checked_file(tree: &Workspace, file: Option<&Path>) -> Result<Option<PathBuf>> {
    match file {
        Some(path) => Ok(Some(resolve::workspace_file(&tree.root, path).await?)),
        None => Ok(None),
    }
}

pub(crate) enum Query {
    Outline(ContextOutlineParams),
    Search(ContextSearchApiParams),
    Symbol(ContextSymbolParams),
    References(ContextLocationsParams),
    Implementations(ContextLocationsParams),
    Expand(ContextExpandMacroParams),
    Rename(ContextRenameParams),
    Effects(EffectsInspectParams),
}

impl From<ContextBatchQuery> for Query {
    fn from(query: ContextBatchQuery) -> Self {
        // The batch owns the only client context. No per-item environment or
        // workspace can override it, and rename is not a batch variant.
        use ContextBatchQuery::*;
        match query {
            Outline { path } => Self::Outline(ContextOutlineParams {
                path,
                ..Default::default()
            }),
            SearchApi {
                query,
                include_deps,
                limit,
            } => Self::Search(ContextSearchApiParams {
                query,
                include_deps,
                limit,
                ..Default::default()
            }),
            Symbol {
                file,
                line,
                col,
                symbol,
            } => Self::Symbol(ContextSymbolParams {
                file,
                line,
                col,
                symbol,
                ..Default::default()
            }),
            References {
                file,
                line,
                col,
                symbol,
                limit,
            } => Self::References(ContextLocationsParams {
                file,
                line,
                col,
                symbol,
                limit,
                ..Default::default()
            }),
            Implementations {
                file,
                line,
                col,
                symbol,
                limit,
            } => Self::Implementations(ContextLocationsParams {
                file,
                line,
                col,
                symbol,
                limit,
                ..Default::default()
            }),
            ExpandMacro {
                file,
                line,
                col,
                symbol,
            } => Self::Expand(ContextExpandMacroParams {
                file,
                line,
                col,
                symbol,
                ..Default::default()
            }),
            Effects {
                file,
                line,
                col,
                symbol,
            } => Self::Effects(EffectsInspectParams {
                file,
                line,
                col,
                symbol,
                ..Default::default()
            }),
        }
    }
}

impl Query {
    fn target(&self) -> Option<String> {
        let (file, line, col, symbol) = match self {
            Self::Outline(p) => return Some(p.path.display().to_string()),
            Self::Search(p) => return Some(p.query.clone()),
            Self::Symbol(p) => (&p.file, p.line, p.col, &p.symbol),
            Self::References(p) | Self::Implementations(p) => (&p.file, p.line, p.col, &p.symbol),
            Self::Expand(p) => (&p.file, p.line, p.col, &p.symbol),
            Self::Rename(p) => (&p.file, p.line, p.col, &p.symbol),
            Self::Effects(p) => (&p.file, p.line, p.col, &p.symbol),
        };
        symbol.clone().or_else(|| {
            let path = file.as_ref()?.display();
            Some(match (line, col) {
                (Some(line), Some(col)) => format!("{path}:{line}:{col}"),
                _ => path.to_string(),
            })
        })
    }

    async fn batch_file(&self, tree: &Workspace) -> Result<Option<PathBuf>> {
        let (_, file, _) = self.inputs()?;
        checked_file(tree, file).await
    }

    fn inputs(&self) -> Result<(&ClientContext, Option<&Path>, Option<resolve::Name<'_>>)> {
        let (ctx, file, line, col, symbol) = match self {
            Self::Outline(p) => return Ok((&p.ctx, Some(&p.path), None)),
            Self::Search(p) => return Ok((&p.ctx, None, None)),
            Self::Symbol(p) => (&p.ctx, &p.file, p.line, p.col, &p.symbol),
            Self::References(p) | Self::Implementations(p) => {
                (&p.ctx, &p.file, p.line, p.col, &p.symbol)
            }
            Self::Expand(p) => (&p.ctx, &p.file, p.line, p.col, &p.symbol),
            Self::Rename(p) => (&p.ctx, &p.file, p.line, p.col, &p.symbol),
            Self::Effects(p) => (&p.ctx, &p.file, p.line, p.col, &p.symbol),
        };
        // Reject malformed targets before starting a worker or syncing a file.
        ensure!(
            file.as_deref()
                .is_none_or(|file| !file.as_os_str().is_empty()),
            "file must not be empty"
        );
        ensure!(
            line != Some(0) && col != Some(0),
            "line and col are 1-based"
        );
        ensure!(col.is_none() || line.is_some(), "col requires line");
        ensure!(line.is_none() || file.is_some(), "line requires file");
        let name = symbol.as_deref().map(resolve::Name::parse).transpose()?;
        if matches!(self, Self::Effects(_)) {
            ensure!(
                file.is_some() || name.is_some(),
                "effects requires a file or symbol"
            );
        } else {
            ensure!(
                name.is_some() || col.is_some(),
                "pass file, line and col, or a symbol"
            );
            ensure!(
                name.is_none() || col.is_none(),
                "pass either a symbol or exact file, line and col, not both"
            );
        }
        Ok((ctx, file.as_deref(), name))
    }
}
