//! Isolated per-worktree private `rust-analyzer` LSP client implementing `SemanticBackend`.

mod effects;
mod enrich;
mod framing;
#[cfg(test)]
mod integration;
mod mapping;
mod session;
mod source;
mod uri;
mod worker;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::backends::*;
use crate::protocol::*;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock};

use source::Source;
use worker::LspWorker;

/// Configuration for `RustAnalyzerBackend`.
#[derive(Debug, Clone)]
pub struct LspBackendConfig {
    pub max_workers: usize,
    pub idle_timeout_secs: u64,
    pub request_timeout_ms: u64,
}

impl Default for LspBackendConfig {
    fn default() -> Self {
        Self {
            max_workers: 2,
            idle_timeout_secs: 600,
            request_timeout_ms: 10_000,
        }
    }
}

/// Manages one private `rust-analyzer` child process per active worktree.
pub struct RustAnalyzerBackend {
    pub config: LspBackendConfig,
    workers: RwLock<HashMap<WorktreeId, Arc<LspWorker>>>,
    // Serialize admission and eviction without holding a map lock over process I/O.
    lifecycle: Mutex<()>,
}

impl RustAnalyzerBackend {
    pub fn new(config: LspBackendConfig) -> Self {
        Self {
            config,
            workers: RwLock::default(),
            lifecycle: Mutex::new(()),
        }
    }

    async fn running_worker(
        &self,
        id: &str,
        root: &Path,
    ) -> Result<Option<Arc<LspWorker>>, BackendError> {
        let worker = self
            .workers
            .read()
            .await
            .get(id)
            .cloned()
            .filter(|worker| worker.state() != SemanticState::Stopped);
        let Some(worker) = worker else {
            return Ok(None);
        };
        if worker.root() != root && tokio::fs::canonicalize(root).await? != worker.root() {
            return Err(BackendError::SemanticUnavailable(format!(
                "worktree root mismatch for {id}"
            )));
        }
        worker.touch();
        Ok(Some(worker))
    }

    async fn worker(&self, id: &str, root: &Path) -> Result<Arc<LspWorker>, BackendError> {
        self.running_worker(id, root)
            .await?
            .ok_or_else(|| BackendError::SemanticUnavailable(format!("no running worker for {id}")))
    }

    async fn ready(&self, id: &str, root: &Path) -> Result<Arc<LspWorker>, BackendError> {
        let worker = self.worker(id, root).await?;
        worker.wait_ready().await?;
        Ok(worker)
    }

    async fn at_position(
        &self,
        id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        expected: Option<&DocumentGuard>,
    ) -> Result<Positioned, BackendError> {
        if line == 0 || col == 0 {
            return Err(BackendError::Execution(
                "line and column must be one-based".into(),
            ));
        }
        let worker = self.ready(id, root).await?;
        let (uri, source, generation, digest) = worker.sync_source_versioned(file).await?;
        if let Some(expected) = expected {
            if let Some(expected_gen) = expected.generation
                && generation != Some(expected_gen)
            {
                return Err(BackendError::Execution(worker::STALE_DOCUMENT_ERROR.into()));
            }
            if let Some(expected_digest) = expected.digest.as_deref()
                && digest.as_deref() != Some(expected_digest)
            {
                return Err(BackendError::Execution(worker::STALE_DOCUMENT_ERROR.into()));
            }
        }
        let position = source
            .to_lsp((line, col))
            .ok_or_else(|| BackendError::Execution("position outside source".into()))?;
        let path = worker.root().join(file);
        let doc_guard = generation.map(|generation| (path, generation));
        Ok(Positioned {
            worker,
            params: position.params(&uri),
            source,
            doc_guard,
        })
    }

    /// Called under `lifecycle`. Evict stopped sessions first, then the least recently used.
    async fn victims(&self, idle_secs: u64, max_workers: usize) -> Vec<Arc<LspWorker>> {
        self.select_victims(idle_secs, max_workers, max_workers == 0)
            .await
    }

    // Admission can also leave zero slots (max_workers = 1). Only an explicit
    // emergency reap may interrupt requests holding a running worker.
    async fn select_victims(
        &self,
        idle_secs: u64,
        capacity: usize,
        force: bool,
    ) -> Vec<Arc<LspWorker>> {
        let mut workers = self.workers.write().await;
        let mut ordered: Vec<_> = workers
            .iter()
            .map(|(id, w)| {
                (
                    w.state() != SemanticState::Stopped,
                    w.last_used(),
                    id.clone(),
                )
            })
            .collect();
        ordered.sort_unstable();
        let mut victims = Vec::new();
        for (running, last_used, id) in ordered {
            if !running
                || force
                || (Arc::strong_count(&workers[&id]) == 1
                    && (workers.len() > capacity
                        || last_used.elapsed() >= Duration::from_secs(idle_secs)))
            {
                victims.push(workers.remove(&id).unwrap());
            }
        }
        victims
    }
}

async fn find_references(worker: &LspWorker, mut params: Value) -> Result<Value, BackendError> {
    params["context"] = json!({"includeDeclaration":false});
    worker.request("textDocument/references", params).await
}

struct Positioned {
    worker: Arc<LspWorker>,
    params: Value,
    source: Source,
    doc_guard: Option<(PathBuf, u64)>,
}

impl Positioned {
    fn guard(&self) -> Option<(&Path, u64)> {
        self.doc_guard
            .as_ref()
            .map(|(path, generation)| (path.as_path(), *generation))
    }

    fn workspace_only(&self) -> bool {
        self.doc_guard.is_none()
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, BackendError> {
        self.worker
            .request_for_document(method, params, self.guard())
            .await
    }

    async fn optional_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Option<Value>, BackendError> {
        self.worker
            .optional_request_for_document(method, params, self.guard())
            .await
    }

    async fn find_references(&self) -> Result<Value, BackendError> {
        let mut params = self.params.clone();
        params["context"] = json!({"includeDeclaration":false});
        self.request("textDocument/references", params).await
    }
}

#[async_trait]
impl SemanticBackend for RustAnalyzerBackend {
    async fn ensure_started(
        &self,
        worktree_id: &str,
        root: &Path,
        toolchain: &ToolchainIdentity,
        env: &BTreeMap<String, String>,
    ) -> Result<SemanticState, BackendError> {
        if self.config.max_workers == 0 {
            return Err(BackendError::SemanticUnavailable(
                "semantic workers disabled".into(),
            ));
        }
        let root = tokio::fs::canonicalize(root).await?;
        let identity = canonical_hash(&(toolchain, env));
        let _lifecycle = self.lifecycle.lock().await;
        let previous = {
            let mut workers = self.workers.write().await;
            if let Some(worker) = workers.get(worktree_id)
                && worker.state() != SemanticState::Stopped
                && worker.root() == root
                && worker.identity == identity
            {
                worker.touch();
                return Ok(worker.state());
            }
            workers.remove(worktree_id)
        };
        if let Some(worker) = previous {
            worker.stop().await?;
        }
        for worker in self
            .select_victims(
                self.config.idle_timeout_secs,
                self.config.max_workers - 1,
                false,
            )
            .await
        {
            worker.stop().await?;
        }
        if self.workers.read().await.len() >= self.config.max_workers {
            return Err(BackendError::SemanticUnavailable(
                "all semantic workers are busy".into(),
            ));
        }
        let worker = LspWorker::start(
            root,
            toolchain,
            env,
            identity,
            self.config.request_timeout_ms,
        )
        .await?;
        let worker = Arc::new(worker);
        worker.prime_library_index();
        let state = worker.state();
        self.workers
            .write()
            .await
            .insert(worktree_id.to_owned(), worker);
        Ok(state)
    }

    async fn state(&self, worktree_id: &str) -> SemanticState {
        self.workers
            .read()
            .await
            .get(worktree_id)
            .map_or(SemanticState::Stopped, |w| w.state())
    }

    async fn progress(&self, worktree_id: &str) -> Option<SemanticProgress> {
        // Status polling must not refresh the worker's idle deadline.
        self.workers.read().await.get(worktree_id)?.progress()
    }

    async fn sync_files(
        &self,
        worktree_id: &str,
        root: &Path,
        paths: &[PathBuf],
    ) -> Result<(), BackendError> {
        let worker = self.worker(worktree_id, root).await?;
        for path in paths {
            worker.sync_changed(path).await?;
        }
        Ok(())
    }

    async fn refresh_open_documents(
        &self,
        worktree_id: &str,
        root: &Path,
    ) -> Result<(), BackendError> {
        if let Some(worker) = self.running_worker(worktree_id, root).await? {
            worker.refresh_open_documents().await?;
        }
        Ok(())
    }

    async fn file_diagnostics(
        &self,
        worktree_id: &str,
        root: &Path,
        paths: &[PathBuf],
    ) -> Result<Vec<Diagnostic>, BackendError> {
        let worker = self.ready(worktree_id, root).await?;
        let mut diagnostics = Vec::new();
        for path in paths {
            if path.extension().is_some_and(|ext| ext == "rs") {
                diagnostics.extend(worker.diagnostics(path).await?);
            }
        }
        Ok(diagnostics)
    }

    async fn enrich_diagnostics(
        &self,
        worktree_id: &str,
        root: &Path,
        diagnostics: &mut [Diagnostic],
    ) -> Result<(), BackendError> {
        // L2 is authoritative. Do not even queue behind worker admission.
        let worker = self.workers.try_read().ok().and_then(|workers| {
            workers
                .get(worktree_id)
                .filter(|w| w.state() == SemanticState::Ready && w.root() == root)
                .cloned()
        });
        if let Some(worker) = worker {
            enrich::run(&worker, diagnostics).await;
        }
        Ok(())
    }

    async fn outline(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
    ) -> Result<Vec<SymbolItem>, BackendError> {
        Ok(self.outline_guarded(worktree_id, root, file).await?.0)
    }

    async fn outline_guarded(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
    ) -> Result<(Vec<SymbolItem>, Option<DocumentGuard>), BackendError> {
        let worker = self.ready(worktree_id, root).await?;
        let (uri, source, generation, digest) = worker.sync_source_versioned(file).await?;
        let path = worker.root().join(file);
        let result = worker
            .document_symbols(&uri, generation.map(|g| (path.as_path(), g)))
            .await?;
        let items = mapping::outline(&uri::display_path(worker.root(), file), &result, &source);
        let guard = generation.map(|g| DocumentGuard {
            digest,
            generation: Some(g),
        });
        Ok((items, guard))
    }

    async fn document_snapshot(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
    ) -> Result<Option<DocumentGuard>, BackendError> {
        let Some(worker) = self.running_worker(worktree_id, root).await? else {
            return Ok(None);
        };
        Ok(worker.document_snapshot(file))
    }

    async fn session_generation(
        &self,
        worktree_id: &str,
        root: &Path,
    ) -> Result<Option<SessionWatermark>, BackendError> {
        let Some(worker) = self.running_worker(worktree_id, root).await? else {
            return Ok(None);
        };
        Ok(Some(worker.session_watermark()))
    }

    async fn inspect_effects(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: Option<u32>,
        col: Option<u32>,
        symbol: Option<&str>,
        guard: Option<&DocumentGuard>,
    ) -> Result<EffectsInspectResponse, BackendError> {
        let worker = self.ready(worktree_id, root).await?;
        worker
            .bounded(effects::inspect(&worker, file, line, col, symbol, guard))
            .await
    }

    async fn search_api(
        &self,
        worktree_id: &str,
        root: &Path,
        query: &str,
        include_deps: bool,
        limit: usize,
    ) -> Result<Vec<SymbolItem>, BackendError> {
        let worker = self.ready(worktree_id, root).await?;
        let mut symbols = Vec::new();
        // RA's '#' includes functions and methods. '*' searches the library
        // index *instead* of the workspace, so query that index separately.
        for prefix in ["#", "*#"] {
            if symbols.len() == limit || (prefix.contains('*') && !include_deps) {
                break;
            }
            let result = worker
                .request(
                    "workspace/symbol",
                    json!({"query":format!("{prefix}{query}")}),
                )
                .await?;
            symbols.extend(
                mapping::workspace_symbols(
                    worker.root(),
                    &result,
                    include_deps,
                    limit - symbols.len(),
                    worker.encoding,
                )
                .await,
            );
        }
        Ok(symbols)
    }

    async fn symbol_info(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        guard: Option<&DocumentGuard>,
    ) -> Result<ContextSymbolResponse, BackendError> {
        let pos = self
            .at_position(worktree_id, root, file, line, col, guard)
            .await?;
        let workspace_only = pos.workspace_only();
        let (hover, definition, references) = tokio::try_join!(
            pos.request("textDocument/hover", pos.params.clone()),
            pos.request("textDocument/definition", pos.params.clone()),
            pos.find_references()
        )?;
        let (signature, docs) = mapping::hover(&hover["contents"]);
        let callers_count = if workspace_only {
            mapping::targets(pos.worker.root(), &references)
                .filter(|target| !Path::new(&target.file).is_absolute())
                .count()
        } else {
            references.as_array().map_or(0, Vec::len)
        };
        Ok(ContextSymbolResponse {
            revision_id: 0,
            resolved: None,
            signature,
            docs,
            definition: mapping::locations(
                pos.worker.root(),
                &definition,
                1,
                file,
                &pos.source,
                false,
            )
            .await
            .pop(),
            callers_count,
        })
    }

    async fn definition(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
    ) -> Result<Option<LocationItem>, BackendError> {
        let pos = self
            .at_position(worktree_id, root, file, line, col, None)
            .await?;
        let definition = pos
            .request("textDocument/definition", pos.params.clone())
            .await?;
        Ok(
            mapping::locations(pos.worker.root(), &definition, 1, file, &pos.source, false)
                .await
                .pop(),
        )
    }

    async fn references(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        limit: usize,
        guard: Option<&DocumentGuard>,
    ) -> Result<Vec<LocationItem>, BackendError> {
        let pos = self
            .at_position(worktree_id, root, file, line, col, guard)
            .await?;
        let result = pos.find_references().await?;
        Ok(mapping::locations(
            pos.worker.root(),
            &result,
            limit,
            file,
            &pos.source,
            pos.workspace_only(),
        )
        .await)
    }

    async fn implementations(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        limit: usize,
        guard: Option<&DocumentGuard>,
    ) -> Result<Vec<LocationItem>, BackendError> {
        let pos = self
            .at_position(worktree_id, root, file, line, col, guard)
            .await?;
        let result = pos
            .request("textDocument/implementation", pos.params.clone())
            .await?;
        Ok(mapping::locations(
            pos.worker.root(),
            &result,
            limit,
            file,
            &pos.source,
            pos.workspace_only(),
        )
        .await)
    }

    async fn expand_macro(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        guard: Option<&DocumentGuard>,
    ) -> Result<ContextExpandMacroResponse, BackendError> {
        let pos = self
            .at_position(worktree_id, root, file, line, col, guard)
            .await?;
        let result = pos
            .request("rust-analyzer/expandMacro", pos.params.clone())
            .await?;
        Ok(ContextExpandMacroResponse {
            revision_id: 0,
            resolved: None,
            name: result["name"].as_str().map(str::to_owned),
            expanded: result["expansion"].as_str().map(str::to_owned),
        })
    }

    async fn rename(
        &self,
        worktree_id: &str,
        root: &Path,
        file: &Path,
        line: u32,
        col: u32,
        new_name: &str,
        guard: Option<&DocumentGuard>,
    ) -> Result<ContextRenameResponse, BackendError> {
        if new_name.is_empty()
            || new_name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(BackendError::Execution("invalid rename target".into()));
        }
        let pos = self
            .at_position(worktree_id, root, file, line, col, guard)
            .await?;
        let old_name = match pos
            .optional_request("textDocument/prepareRename", pos.params.clone())
            .await?
        {
            Some(result) => mapping::prepared_name(&result, &pos.source)?,
            None => None,
        };
        let mut params = pos.params.clone();
        params["newName"] = json!(new_name);
        let result = pos.request("textDocument/rename", params).await?;
        let edits =
            mapping::workspace_edits(pos.worker.root(), &result, pos.worker.encoding).await?;
        let files_changed = edits.chunk_by(|a, b| a.file == b.file).count();
        Ok(ContextRenameResponse {
            revision_id: 0,
            resolved: None,
            old_name,
            new_name: new_name.to_owned(),
            applied: false,
            files_changed,
            edits,
        })
    }

    async fn stop_worktree(&self, worktree_id: &str) -> Result<(), BackendError> {
        let _lifecycle = self.lifecycle.lock().await;
        let worker = self.workers.write().await.remove(worktree_id);
        if let Some(worker) = worker {
            worker.stop().await?;
        }
        Ok(())
    }

    async fn reap_idle(&self, idle_secs: u64, max_workers: usize) -> usize {
        let _lifecycle = self.lifecycle.lock().await;
        let victims = self
            .victims(idle_secs, max_workers.min(self.config.max_workers))
            .await;
        let mut count = 0;
        for worker in victims {
            match worker.stop().await {
                Ok(()) => count += 1,
                Err(error) => tracing::warn!(%error, "failed to reap rust-analyzer worker"),
            }
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn progress_without_a_worker_does_not_start_one() {
        let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
        assert_eq!(backend.progress("absent").await, None);
        assert!(backend.workers.read().await.is_empty());
    }

    #[tokio::test]
    async fn refresh_without_a_worker_does_not_require_a_workspace() {
        let backend = RustAnalyzerBackend::new(LspBackendConfig::default());
        backend
            .refresh_open_documents("absent", Path::new("missing-root"))
            .await
            .unwrap();
        assert!(backend.workers.read().await.is_empty());
    }
}
