//! A fail-closed, per-user workspace trust allowlist with safe git worktree inheritance
//! and optional parent-directory prefixes or daemon-level auto-trust.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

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

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct StoredTrust {
    roots: BTreeSet<PathBuf>,
    prefixes: BTreeSet<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum TrustFile {
    Legacy(BTreeSet<PathBuf>),
    Structured {
        #[serde(default)]
        roots: BTreeSet<PathBuf>,
        #[serde(default)]
        prefixes: BTreeSet<PathBuf>,
    },
}

fn read_store(file: &Path) -> Result<StoredTrust> {
    match fs::read(file) {
        Ok(bytes) => match serde_json::from_slice::<TrustFile>(&bytes)
            .context("invalid workspace trust file")?
        {
            TrustFile::Legacy(roots) => Ok(StoredTrust {
                roots,
                prefixes: BTreeSet::new(),
            }),
            TrustFile::Structured { roots, prefixes } => Ok(StoredTrust { roots, prefixes }),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(StoredTrust::default()),
        Err(e) => Err(e.into()),
    }
}

/// Resolve the primary checkout workspace root for a linked git worktree, purely
/// from the filesystem and with two-way verification so an untrusted directory
/// cannot spoof membership in a trusted repository. Supports both repo-root
/// workspaces and monorepo subdirectories inside a linked worktree.
fn linked_worktree_main_root(root: &Path) -> Option<PathBuf> {
    let (wt_git_root, dot_git) = root
        .ancestors()
        .find_map(|ancestor| {
            let candidate = ancestor.join(".git");
            let meta = fs::symlink_metadata(&candidate).ok()?;
            Some((ancestor, candidate, meta))
        })
        .and_then(|(ancestor, candidate, meta)| {
            // A linked worktree has a regular `.git` file pointing to `<common>/worktrees/<name>`.
            meta.is_file().then_some((ancestor, candidate))
        })?;
    let rel = root.strip_prefix(wt_git_root).ok()?;
    let content = fs::read_to_string(&dot_git).ok()?;
    let gitdir_raw = content
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    if gitdir_raw.is_empty() {
        return None;
    }
    let gitdir_path = Path::new(gitdir_raw);
    let gitdir = if gitdir_path.is_absolute() {
        gitdir_path.to_path_buf()
    } else {
        wt_git_root.join(gitdir_path)
    }
    .canonicalize()
    .ok()?;
    if !gitdir.is_dir() {
        return None;
    }

    // Two-way verification: `<gitdir>/gitdir` must point back to `<wt_git_root>/.git`.
    let back_raw = fs::read_to_string(gitdir.join("gitdir")).ok()?;
    let back_trimmed = back_raw.trim();
    if back_trimmed.is_empty() {
        return None;
    }
    let back_path = Path::new(back_trimmed);
    let back_resolved = if back_path.is_absolute() {
        back_path.to_path_buf()
    } else {
        gitdir.join(back_path)
    }
    .canonicalize()
    .ok()?;
    if back_resolved != dot_git.canonicalize().ok()? {
        return None;
    }

    // Resolve the repository's shared `.git` directory from `<gitdir>/commondir`.
    let common_raw = fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common_trimmed = common_raw.trim();
    if common_trimmed.is_empty() {
        return None;
    }
    let common_path = Path::new(common_trimmed);
    let common_dir = if common_path.is_absolute() {
        common_path.to_path_buf()
    } else {
        gitdir.join(common_path)
    }
    .canonicalize()
    .ok()?;

    // Ensure `<gitdir>` actually lives under `<common_dir>/worktrees/`.
    let expected_worktrees = common_dir.join("worktrees").canonicalize().ok()?;
    if gitdir.parent()? != expected_worktrees {
        return None;
    }
    if common_dir.file_name()?.to_str()? != ".git" {
        return None;
    }
    let main_repo = common_dir.parent()?.canonicalize().ok()?;
    let main_root = if rel.as_os_str().is_empty() {
        main_repo
    } else {
        main_repo.join(rel).canonicalize().ok()?
    };
    main_root.is_dir().then_some(main_root)
}

pub(crate) struct TrustStore {
    file: PathBuf,
    auto_trust: bool,
    env_prefixes: BTreeSet<PathBuf>,
    stamp: Option<FileStamp>,
    stored: StoredTrust,
}

impl TrustStore {
    pub fn load(file: PathBuf, auto_trust: bool, trusted_dirs: Vec<PathBuf>) -> Result<Self> {
        let current = stamp(&file);
        let stored = read_store(&file)?;
        let env_prefixes = trusted_dirs
            .into_iter()
            .filter_map(|p| p.canonicalize().ok())
            .filter(|p| p.is_dir() && p.parent().is_some())
            .collect();
        Ok(Self {
            file,
            auto_trust,
            env_prefixes,
            stamp: current,
            stored,
        })
    }

    fn reload_if_changed(&mut self) {
        let current = stamp(&self.file);
        if current == self.stamp {
            return;
        }
        match read_store(&self.file) {
            Ok(stored) => {
                self.stored = stored;
                self.stamp = current;
            }
            Err(_) => {
                // Fail closed if an external edit corrupted the trust file.
                self.stored = StoredTrust::default();
                self.stamp = current;
            }
        }
    }

    fn matches_direct_or_prefix(&self, path: &Path) -> bool {
        if self.stored.roots.contains(path) {
            return true;
        }
        self.stored
            .prefixes
            .iter()
            .chain(self.env_prefixes.iter())
            .any(|prefix| path.starts_with(prefix))
    }

    pub fn is_trusted(&mut self, root: &Path) -> bool {
        self.reload_if_changed();
        // Never follow a newly substituted symlink at a previously trusted path.
        if !root.canonicalize().is_ok_and(|path| path == root) {
            return false;
        }
        if self.auto_trust {
            return true;
        }
        if self.matches_direct_or_prefix(root) {
            return true;
        }
        // Linked git worktrees inherit trust from their verified main checkout.
        linked_worktree_main_root(root)
            .is_some_and(|main_root| self.matches_direct_or_prefix(&main_root))
    }

    pub fn set_trusted(&mut self, root: &Path, trusted: bool) -> Result<()> {
        self.mutate(root, trusted, false)
    }

    pub fn set_prefix_trusted(&mut self, dir: &Path, trusted: bool) -> Result<()> {
        self.mutate(dir, trusted, true)
    }

    fn mutate(&mut self, path: &Path, trusted: bool, prefix: bool) -> Result<()> {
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
        let canonical = path.canonicalize()?;
        ensure!(
            canonical == path && canonical.is_dir(),
            "workspace root changed"
        );
        if prefix && trusted {
            ensure!(
                canonical.parent().is_some(),
                "refusing to trust the filesystem root as a prefix"
            );
        }
        // Never merge a write against the cached copy from before the lock.
        let current = stamp(&self.file);
        let mut next = read_store(&self.file)?;
        let set = if prefix {
            &mut next.prefixes
        } else {
            &mut next.roots
        };
        let changed = if trusted {
            set.insert(canonical)
        } else {
            set.remove(&canonical)
        };
        if !changed {
            self.stored = next;
            self.stamp = current;
            return Ok(());
        }

        let nonce = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let temp = parent.join(format!(".erythro-trust-{}-{nonce}", std::process::id()));
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        let mut write = || -> Result<()> {
            if next.prefixes.is_empty() {
                serde_json::to_writer_pretty(&mut out, &next.roots)?;
            } else {
                serde_json::to_writer_pretty(
                    &mut out,
                    &TrustFile::Structured {
                        roots: next.roots.clone(),
                        prefixes: next.prefixes.clone(),
                    },
                )?;
            }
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
        self.stored = next;
        self.stamp = stamp(&self.file);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("et-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_linked_worktree(main_repo: &Path, worktree: &Path, name: &str) {
        let wt_gitdir = main_repo.join(".git/worktrees").join(name);
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(worktree).unwrap();
        let wt_dot_git = worktree.join(".git");
        fs::write(&wt_dot_git, format!("gitdir: {}\n", wt_gitdir.display())).unwrap();
        fs::write(
            wt_gitdir.join("gitdir"),
            format!("{}\n", wt_dot_git.display()),
        )
        .unwrap();
        fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
    }

    #[test]
    fn linked_worktree_inherits_trust_from_main_repo_and_blocks_spoofing() {
        let dir = TempDir::new();
        let main_repo = dir.0.join("repo");
        let worktree = dir.0.join("wt-1");
        let spoof = dir.0.join("spoof");
        make_linked_worktree(&main_repo, &worktree, "wt-1");
        fs::create_dir_all(&spoof).unwrap();
        // Spoof points at the real worktree gitdir, but gitdir/gitdir points to wt-1, not spoof.
        fs::write(
            spoof.join(".git"),
            format!(
                "gitdir: {}\n",
                main_repo.join(".git/worktrees/wt-1").display()
            ),
        )
        .unwrap();

        let mut store = TrustStore::load(dir.0.join("trusted.json"), false, vec![]).unwrap();
        assert!(!store.is_trusted(&main_repo));
        assert!(!store.is_trusted(&worktree));

        store.set_trusted(&main_repo, true).unwrap();
        assert!(store.is_trusted(&main_repo));
        assert!(store.is_trusted(&worktree));
        assert!(!store.is_trusted(&spoof));

        store.set_trusted(&main_repo, false).unwrap();
        assert!(!store.is_trusted(&worktree));
    }

    #[test]
    fn prefix_trust_and_auto_trust_work_and_persist_cleanly() {
        let dir = TempDir::new();
        let projects = dir.0.join("projects");
        let app = projects.join("app");
        let other = dir.0.join("other");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&other).unwrap();
        let trust_file = dir.0.join("trusted.json");

        let mut store = TrustStore::load(trust_file.clone(), false, vec![]).unwrap();
        assert!(store.set_prefix_trusted(Path::new("/"), true).is_err());
        store.set_prefix_trusted(&projects, true).unwrap();
        assert!(store.is_trusted(&app));
        assert!(!store.is_trusted(&other));

        // Fresh load from disk reads structured format and keeps prefix trust.
        let mut reloaded = TrustStore::load(trust_file.clone(), false, vec![]).unwrap();
        assert!(reloaded.is_trusted(&app));
        assert!(!reloaded.is_trusted(&other));

        // Removing the prefix revokes access and writes legacy array format.
        reloaded.set_prefix_trusted(&projects, false).unwrap();
        assert!(!reloaded.is_trusted(&app));
        let raw = fs::read_to_string(&trust_file).unwrap();
        assert!(raw.trim().starts_with('['));

        // Env prefixes and auto_trust.
        let mut env_store = TrustStore::load(trust_file.clone(), false, vec![projects]).unwrap();
        assert!(env_store.is_trusted(&app));
        assert!(!env_store.is_trusted(&other));

        let mut auto_store = TrustStore::load(trust_file, true, vec![]).unwrap();
        assert!(auto_store.is_trusted(&other));
    }
}
