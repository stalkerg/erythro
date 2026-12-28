//! Thin user-level coordinator daemon for `erythro`: Unix socket JSON-RPC server,
//! workspace trust store, file watcher with coalesce debounce, speculative L2 scheduler,
//! and multi-worktree resource budgeting.

use std::path::PathBuf;
use std::sync::Arc;

use erythro_protocol::{
    CargoBackend, DocsBackend, NoopDocsBackend, SemanticBackend, default_socket_path,
};

mod context;
mod rename;
mod resolve;
mod scheduler;
mod server;
mod transport;
mod trust;
mod watcher;
mod workspace;

#[cfg(test)]
mod tests;

/// Runtime configuration for `DaemonServer`.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub trust_file: PathBuf,
    pub auto_trust: bool,
    pub trusted_dirs: Vec<PathBuf>,
    pub debounce_ms: u64,
    pub global_cpu_budget: usize,
    pub max_semantic_workers: usize,
    pub prewarm_semantic: bool,
    pub semantic_idle_secs: u64,
    pub max_pss_mb: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let config_dir = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".config")
            });
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let auto_trust = std::env::var("ERYTHRO_AUTO_TRUST").is_ok_and(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        });
        let trusted_dirs = std::env::var_os("ERYTHRO_TRUST_DIRS")
            .map(|raw| {
                std::env::split_paths(&raw)
                    .filter(|p| !p.as_os_str().is_empty())
                    .filter_map(|p| p.canonicalize().ok())
                    .filter(|p| p.is_dir() && p.parent().is_some())
                    .collect()
            })
            .unwrap_or_default();
        Self {
            socket_path: default_socket_path(),
            trust_file: config_dir.join("erythro").join("trusted.json"),
            auto_trust,
            trusted_dirs,
            debounce_ms: 250,
            global_cpu_budget: cpus.clamp(2, 16),
            max_semantic_workers: 2,
            prewarm_semantic: !std::env::var("ERYTHRO_PREWARM_SEMANTIC")
                .is_ok_and(|v| v == "0" || v.eq_ignore_ascii_case("false")),
            semantic_idle_secs: 600,
            max_pss_mb: 16 * 1024,
        }
    }
}

/// Persistent coordinator daemon with pluggable Cargo, semantic and docs backends.
pub struct DaemonServer {
    pub config: DaemonConfig,
    pub cargo: Arc<dyn CargoBackend>,
    pub lsp: Arc<dyn SemanticBackend>,
    pub docs: Arc<dyn DocsBackend>,
}

impl DaemonServer {
    pub fn new(
        config: DaemonConfig,
        cargo: Arc<dyn CargoBackend>,
        lsp: Arc<dyn SemanticBackend>,
    ) -> Self {
        Self {
            config,
            cargo,
            lsp,
            docs: Arc::new(NoopDocsBackend),
        }
    }

    /// Replace the no-op documentation backend. Invalidation paths are absolute;
    /// an empty list means the snapshot changed without any known edit paths.
    pub fn with_docs(mut self, docs: Arc<dyn DocsBackend>) -> Self {
        self.docs = docs;
        self
    }
}
