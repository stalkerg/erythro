//! Composition root wiring concrete backends into `DaemonServer`.
//!
//! Keeping `cargo`, `lsp`, and `docs` as private child modules guarantees at compile time
//! that neither `daemon` nor `cli` can depend on concrete backend implementations.

mod cargo;
mod docs;
mod lsp;

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;

use crate::daemon::{DaemonConfig, DaemonServer};
use cargo::{CargoBackendConfig, RealCargoBackend};
use docs::{DocsBackendConfig, RealDocsBackend};
use lsp::{LspBackendConfig, RustAnalyzerBackend};

pub(crate) async fn start_daemon(
    socket_path: PathBuf,
    lanes_dir: Option<PathBuf>,
    trust_file: Option<PathBuf>,
    debounce_ms: Option<u64>,
    jobs: Option<NonZeroUsize>,
) -> Result<()> {
    let mut config = DaemonConfig {
        socket_path,
        ..Default::default()
    };
    if let Some(file) = trust_file {
        config.trust_file = file;
    }
    if let Some(ms) = debounce_ms {
        config.debounce_ms = ms;
    }
    if let Some(jobs) = jobs {
        config.global_cpu_budget = jobs.get();
    }
    let mut cargo_config = CargoBackendConfig::default();
    if let Some(path) = lanes_dir {
        cargo_config.lanes_root = path;
    }
    let cargo = Arc::new(RealCargoBackend::new(cargo_config));
    let lsp = Arc::new(RustAnalyzerBackend::new(LspBackendConfig::default()));
    let docs = Arc::new(RealDocsBackend::new(DocsBackendConfig::default()));
    DaemonServer::new(config, cargo, lsp, docs).run().await?;
    Ok(())
}
