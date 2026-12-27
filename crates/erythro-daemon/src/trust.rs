//! A fail-closed, per-user allowlist. Only explicit trust requests update it.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};

pub(crate) struct TrustStore {
    file: PathBuf,
    roots: BTreeSet<PathBuf>,
}

impl TrustStore {
    pub fn load(file: PathBuf) -> Result<Self> {
        let roots = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid workspace trust file")?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { file, roots })
    }

    pub fn is_trusted(&self, root: &Path) -> bool {
        // Never follow a newly substituted symlink at a previously trusted path.
        self.roots.contains(root) && root.canonicalize().is_ok_and(|path| path == root)
    }

    pub fn set_trusted(&mut self, root: &Path, trusted: bool) -> Result<()> {
        let canonical = root.canonicalize()?;
        ensure!(
            canonical == root && canonical.is_dir(),
            "workspace root changed"
        );
        let mut next = self.roots.clone();
        let changed = if trusted {
            next.insert(canonical)
        } else {
            next.remove(&canonical)
        };
        if !changed {
            return Ok(());
        }

        let parent = self.file.parent().context("invalid trust file path")?;
        fs::create_dir_all(parent)?;
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        let temp = parent.join(format!(".erythro-trust-{}-{nonce}", std::process::id()));
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        let mut write = || -> Result<()> {
            serde_json::to_writer_pretty(&mut out, &next)?;
            out.write_all(b"\n")?;
            out.sync_all()?;
            fs::rename(&temp, &self.file)?;
            Ok(())
        };
        if let Err(err) = write() {
            let _ = fs::remove_file(temp);
            return Err(err);
        }
        // Keep the live policy unchanged if any step of the replacement failed.
        self.roots = next;
        Ok(())
    }
}
