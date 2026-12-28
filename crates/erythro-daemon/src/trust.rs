//! A fail-closed, per-user allowlist. Only explicit trust requests update it.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

fn stamp(file: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(file).ok()?;
    Some(FileStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    })
}

fn read_roots(file: &Path) -> Result<BTreeSet<PathBuf>> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("invalid workspace trust file"),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e.into()),
    }
}

pub(crate) struct TrustStore {
    file: PathBuf,
    stamp: Option<FileStamp>,
    roots: BTreeSet<PathBuf>,
}

impl TrustStore {
    pub fn load(file: PathBuf) -> Result<Self> {
        let current = stamp(&file);
        let roots = read_roots(&file)?;
        Ok(Self {
            file,
            stamp: current,
            roots,
        })
    }

    fn reload_if_changed(&mut self) {
        let current = stamp(&self.file);
        if current == self.stamp {
            return;
        }
        match read_roots(&self.file) {
            Ok(roots) => {
                self.roots = roots;
                self.stamp = current;
            }
            Err(_) => {
                // Fail closed if an external edit corrupted the trust file.
                self.roots.clear();
                self.stamp = current;
            }
        }
    }

    pub fn is_trusted(&mut self, root: &Path) -> bool {
        self.reload_if_changed();
        // Never follow a newly substituted symlink at a previously trusted path.
        self.roots.contains(root) && root.canonicalize().is_ok_and(|path| path == root)
    }

    pub fn set_trusted(&mut self, root: &Path, trusted: bool) -> Result<()> {
        let parent = self.file.parent().context("invalid trust file path")?;
        fs::create_dir_all(parent)?;
        // Lock a stable sibling: rename replaces the allowlist inode. Closing
        // the file releases the lock on every return path, including errors.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(parent.join("trusted.lock"))?;
        lock.lock()?;
        let canonical = root.canonicalize()?;
        ensure!(
            canonical == root && canonical.is_dir(),
            "workspace root changed"
        );
        // Never merge a write against the cached copy from before the lock.
        let current = stamp(&self.file);
        let mut next = read_roots(&self.file)?;
        let changed = if trusted {
            next.insert(canonical)
        } else {
            next.remove(&canonical)
        };
        if !changed {
            self.roots = next;
            self.stamp = current;
            return Ok(());
        }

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
        self.stamp = stamp(&self.file);
        Ok(())
    }
}
