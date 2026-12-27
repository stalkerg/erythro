//! Thin user-level coordinator daemon for `erythro`: Unix socket JSON-RPC server,
//! workspace trust store, file watcher with coalesce debounce, speculative L2 scheduler,
//! and multi-worktree resource budgeting.

use std::path::PathBuf;
use std::sync::Arc;

use erythro_protocol::{CargoBackend, SemanticBackend, default_socket_path};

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
    pub debounce_ms: u64,
    pub global_cpu_budget: usize,
    pub max_semantic_workers: usize,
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
        Self {
            socket_path: default_socket_path(),
            trust_file: config_dir.join("erythro").join("trusted.json"),
            debounce_ms: 250,
            global_cpu_budget: cpus.clamp(2, 16),
            max_semantic_workers: 2,
            semantic_idle_secs: 600,
            max_pss_mb: 16 * 1024,
        }
    }
}

/// Persistent coordinator daemon generic over `CargoBackend` and `SemanticBackend`.
pub struct DaemonServer {
    pub config: DaemonConfig,
    pub cargo: Arc<dyn CargoBackend>,
    pub lsp: Arc<dyn SemanticBackend>,
}

impl DaemonServer {
    pub fn new(
        config: DaemonConfig,
        cargo: Arc<dyn CargoBackend>,
        lsp: Arc<dyn SemanticBackend>,
    ) -> Self {
        Self { config, cargo, lsp }
    }
}
