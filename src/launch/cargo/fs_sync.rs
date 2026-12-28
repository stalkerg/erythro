use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::protocol::{RevisionId, WorkspaceSnapshot};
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

// The leaf (and possibly its parents) no longer exists. Resolve surviving
// symlinks before processing ".." so a hint cannot escape the workspace.
fn missing_relative(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut resolved = root.to_owned();
    for part in path.strip_prefix(root).ok()?.components() {
        match part {
            Component::Normal(name) => {
                resolved.push(name);
                if resolved.is_symlink() {
                    resolved = resolved.canonicalize().ok()?;
                    if !resolved.starts_with(root) {
                        return None;
                    }
                }
            }
            Component::ParentDir if resolved != root => {
                resolved.pop();
            }
            _ => return None,
        }
    }
    let relative = resolved.strip_prefix(root).ok()?;
    (!relative.as_os_str().is_empty()).then(|| relative.to_owned())
}

#[derive(Default)]
struct Inputs {
    files: BTreeSet<PathBuf>,
    tombstones: BTreeSet<PathBuf>,
}

fn files(root: &Path, touched: &[PathBuf]) -> io::Result<Inputs> {
    let mut inputs = Inputs::default();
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
            inputs.files.insert(relative.to_owned());
        }
    }
    for path in touched {
        let path = root.join(path);
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(relative) = missing_relative(root, &path) {
                    inputs.tombstones.insert(relative);
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Ok(relative) = path.strip_prefix(root)
            && path.is_file()
        {
            inputs.files.insert(relative.to_owned());
        }
    }
    Ok(inputs)
}

fn digest(root: &Path, inputs: &Inputs) -> io::Result<String> {
    let mut hash = blake3::Hasher::new();
    for relative in &inputs.files {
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
    // A first hint may arrive only after deletion. Distinguish that state
    // from both an unobserved file and a present file with empty content.
    for relative in &inputs.tombstones {
        let name = relative.as_os_str().as_encoded_bytes();
        hash.update(&(name.len() as u64).to_le_bytes());
        hash.update(name);
        hash.update(b"T");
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
    let inputs = files(&root, touched)?;
    let content_digest = digest(&root, &inputs)?;
    let changed = prev_digest != Some(&content_digest);
    Ok(WorkspaceSnapshot {
        revision_id: prev_revision + u64::from(changed),
        content_digest,
        file_count: inputs.files.len(),
        git_index_locked: git_index_locked(&root)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tombstones_are_deduplicated_relative_records_and_never_escape_root() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .canonicalize()
            .unwrap();
        let scan = |paths: &[PathBuf]| scan_snapshot(&root, paths, 0, None).unwrap();
        let clean = scan(&[]);
        assert_eq!(
            scan(&[
                "../gone.sql".into(),
                root.join("src/../../gone.sql"),
                root.parent().unwrap().join("gone.sql"),
            ]),
            clean
        );
        let missing = scan(&["gone/a".into(), "gone/b".into()]);
        assert_eq!(missing.file_count, clean.file_count);
        assert_ne!(missing.content_digest, clean.content_digest);
        assert_ne!(missing, scan(&["gone/a".into(), "gone/c".into()]));
        assert_eq!(
            missing,
            scan(&[
                root.join("gone/b"),
                "./gone/../gone/a".into(),
                "gone/b".into(),
            ])
        );
    }

    #[test]
    fn snapshot_order_and_duplicate_hints_do_not_change_revision() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut paths = [
            PathBuf::from("src/main.rs"),
            root.join("Cargo.toml"),
            root.join("src/main.rs"),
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
