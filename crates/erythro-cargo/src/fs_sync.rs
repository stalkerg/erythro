use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use erythro_protocol::{RevisionId, WorkspaceSnapshot};
use walkdir::WalkDir;

const MAX_CONTENT_SIZE: u64 = 4 * 1024 * 1024;

fn watched(relative: &Path) -> bool {
    relative.extension().is_some_and(|ext| ext == "rs")
        || matches!(
            relative.file_name().and_then(|v| v.to_str()),
            Some("Cargo.toml" | "Cargo.lock" | "rust-toolchain" | "rust-toolchain.toml")
        )
        || relative.ends_with(".cargo/config.toml")
        || relative.ends_with(".cargo/config")
        || relative
            .parent()
            .is_some_and(|dir| dir.iter().any(|part| part == "data"))
}

fn git_index_locked(root: &Path) -> io::Result<bool> {
    let git = root.join(".git");
    let dir = if git.is_file() {
        let text = fs::read_to_string(&git)?;
        let Some(path) = text.trim_end().strip_prefix("gitdir:") else {
            return Ok(false);
        };
        root.join(path.trim_start())
    } else {
        git
    };
    dir.join("index.lock").try_exists()
}

fn files(root: &Path, touched: &[PathBuf]) -> io::Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    let entries = WalkDir::new(root).into_iter().filter_entry(|e| {
        e.depth() == 0 || !matches!(e.file_name().to_str(), Some("target" | ".git" | ".erythro"))
    });
    for entry in entries {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let path = entry.path();
        let relative = path
            .strip_prefix(root)
            .expect("walk is rooted at the workspace");
        if !watched(relative) {
            continue;
        }
        if entry.file_type().is_file()
            || (entry.file_type().is_symlink()
                && path
                    .canonicalize()
                    .is_ok_and(|p| p.starts_with(root) && p.is_file()))
        {
            paths.insert(relative.to_owned());
        }
    }
    for path in touched {
        let path = match root.join(path).canonicalize() {
            Ok(path) => path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if let Ok(relative) = path.strip_prefix(root)
            && path.is_file()
        {
            paths.insert(relative.to_owned());
        }
    }
    Ok(paths)
}

fn digest(root: &Path, files: &BTreeSet<PathBuf>) -> io::Result<String> {
    let mut hash = blake3::Hasher::new();
    for relative in files {
        let path = root.join(relative);
        let name = relative.as_os_str().as_encoded_bytes();
        // Length-prefix both fields to distinguish adjacent variable-length records.
        hash.update(&(name.len() as u64).to_le_bytes());
        hash.update(name);
        let metadata = path.metadata()?;
        if metadata.len() <= MAX_CONTENT_SIZE {
            let bytes = fs::read(path)?;
            hash.update(b"C");
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(&bytes);
        } else {
            let modified = metadata.modified()?.duration_since(UNIX_EPOCH).map_or_else(
                |e| -(e.duration().as_nanos() as i128),
                |d| d.as_nanos() as i128,
            );
            hash.update(b"M");
            hash.update(&metadata.len().to_le_bytes());
            hash.update(&modified.to_le_bytes());
        }
    }
    Ok(hash.finalize().to_hex().to_string())
}

pub(crate) fn scan_snapshot(
    root: &Path,
    touched: &[PathBuf],
    prev_revision: RevisionId,
    prev_digest: Option<&str>,
) -> io::Result<WorkspaceSnapshot> {
    let root = root.canonicalize()?;
    let paths = files(&root, touched)?;
    let content_digest = digest(&root, &paths)?;
    let changed = prev_digest != Some(&content_digest);
    Ok(WorkspaceSnapshot {
        revision_id: prev_revision + u64::from(changed),
        content_digest,
        file_count: paths.len(),
        git_index_locked: git_index_locked(&root)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_order_and_duplicate_hints_do_not_change_revision() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut paths = [
            PathBuf::from("src/lib.rs"),
            root.join("Cargo.toml"),
            root.join("src/lib.rs"),
        ];
        let first = scan_snapshot(root, &paths, 25, None).unwrap();
        assert_eq!(first.revision_id, 26);
        paths.reverse();
        let second = scan_snapshot(root, &paths, 26, Some(&first.content_digest)).unwrap();
        assert_eq!(first, second);
        let changed = scan_snapshot(root, &[], 26, Some("different")).unwrap();
        assert_eq!(changed.revision_id, 27);
        assert_eq!(changed.content_digest, first.content_digest);
    }
}
