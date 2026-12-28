//! Per-file workspace reuse and disposable, atomic on-disk crate indices.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backends::BackendError;
use crate::protocol::{DocCrateInfo, DocOrigin};
use walkdir::WalkDir;

use crate::launch::docs::index::Index;
use crate::launch::docs::metadata::{Package, stamp};
use crate::launch::docs::parser::{self, Module};

const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_INDEX: u64 = 64 * 1024 * 1024;
const CACHE_VERSION: u32 = 4;
const DIGEST_LEN: usize = 24;
const MAX_DISK_ENTRIES: usize = 256;
const MAX_DEPENDENCIES: usize = 64;
pub const MAX_WORKSPACES: usize = 8;

struct ParsedFile {
    hash: blake3::Hash,
    module: Arc<Module>,
}

#[derive(Default)]
pub struct Files {
    base: PathBuf,
    inputs: HashMap<PathBuf, Option<(SystemTime, u64)>>,
    parsed: HashMap<PathBuf, ParsedFile>,
    bytes: u64,
    #[cfg(test)]
    parses: usize,
}

fn read(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

impl Files {
    pub fn exists(&mut self, path: &Path) -> bool {
        let stamp = stamp(path);
        self.inputs.insert(path.to_owned(), stamp);
        stamp.is_some()
    }

    pub fn load(&mut self, path: &Path) -> Option<Arc<Module>> {
        if !self.exists(path) {
            return None;
        }
        let canonical = path.canonicalize().ok()?;
        if !canonical.starts_with(&self.base) || canonical.extension()? != "rs" {
            return None;
        }
        // Retain and invalidate parsed files by canonical path even when a
        // module declaration followed a symlink or a relative #[path].
        if canonical != path {
            self.inputs.insert(canonical.clone(), self.inputs[path]);
        }
        let path = canonical;
        let bytes = read(&path, MAX_FILE.min(MAX_INDEX - self.bytes))?;
        self.bytes += bytes.len() as u64;
        let hash = blake3::hash(&bytes);
        if let Some(cached) = self.parsed.get(&path)
            && hash == cached.hash
        {
            return Some(cached.module.clone());
        }
        let module = Arc::new(parser::parse(std::str::from_utf8(&bytes).ok()?));
        #[cfg(test)]
        {
            self.parses += 1;
        }
        self.parsed.insert(
            path,
            ParsedFile {
                hash,
                module: module.clone(),
            },
        );
        Some(module)
    }
}

#[derive(Default)]
struct Workspace {
    files: Files,
    index: Option<Arc<Index>>,
}

impl Workspace {
    fn index(&mut self, package: &Package) -> Result<Arc<Index>, BackendError> {
        if let Some(index) = &self.index
            && self.files.inputs.iter().all(|(p, s)| stamp(p) == *s)
        {
            return Ok(index.clone());
        }
        self.files.base = package.base.canonicalize()?;
        self.files.inputs.clear();
        self.files.bytes = 0;
        self.index = None;
        let index = Arc::new(Index::build(package, &mut self.files)?);
        self.files
            .parsed
            .retain(|path, _| self.files.inputs.contains_key(path));
        self.index = Some(index.clone());
        Ok(index)
    }

    fn invalidate(&mut self, paths: &[PathBuf]) {
        // Empty means the watcher observed a different revision but could not
        // attribute it. Recheck hashes, keeping all unchanged parsed files.
        if paths.is_empty() || paths.iter().any(|p| p.ends_with("Cargo.toml")) {
            self.index = None;
        }
        for path in paths {
            if self.files.parsed.remove(path).is_some() || self.files.inputs.contains_key(path) {
                self.index = None;
            }
        }
    }
}

/// Small, bounded LRU shared by the catalog and both index caches. Keep the
/// lock only for bookkeeping; an evicted slot stays alive for in-flight users.
#[derive(Default)]
pub struct Slots<K, T, const CAPACITY: usize> {
    entries: Mutex<VecDeque<(K, Arc<T>)>>,
}

impl<K: Eq, T: Default, const CAPACITY: usize> Slots<K, T, CAPACITY> {
    pub fn slot(&self, key: K) -> Arc<T> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let value = entries
            .iter()
            .position(|(k, _)| *k == key)
            .and_then(|i| entries.remove(i))
            .map(|(_, slot)| slot)
            .unwrap_or_default();
        entries.push_back((key, value.clone()));
        if entries.len() > CAPACITY {
            let evicted = entries.pop_front();
            drop(entries);
            drop(evicted);
        }
        value
    }

    fn peek(&self, key: &K) -> Option<Arc<T>> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value.clone())
    }

    pub fn remove(&self, key: &K) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(k, _)| k != key);
    }
}

#[derive(Default)]
pub struct Cache {
    dir: PathBuf,
    workspaces: Slots<(PathBuf, PathBuf), Mutex<Workspace>, MAX_WORKSPACES>,
    dependencies: Slots<PathBuf, Mutex<Option<Arc<Index>>>, MAX_DEPENDENCIES>,
}

impl Cache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            ..Self::default()
        }
    }

    pub fn get(&self, package: &Package) -> Result<Arc<Index>, BackendError> {
        if package.info.origin == DocOrigin::Workspace {
            return self
                .workspaces
                .slot((package.base.clone(), package.src.clone()))
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .index(package);
        }
        let path = self.disk_path(package);
        let slot = self.dependencies.slot(path.clone());
        let mut cached = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = cached.as_ref() {
            return Ok(index.clone());
        }
        let index = match read(&path, MAX_INDEX)
            .and_then(|data| serde_json::from_slice::<Index>(&data).ok())
            .filter(|idx| idx.entries.contains_key(""))
        {
            Some(index) => index,
            None => {
                let mut files = Files {
                    base: package.base.canonicalize()?,
                    ..Files::default()
                };
                let index = Index::build(package, &mut files)?;
                if let Err(e) = self.save(&path, &index) {
                    tracing::debug!(?path, "cannot persist docs: {e}");
                }
                index
            }
        };
        let index = Arc::new(index);
        *cached = Some(index.clone());
        Ok(index)
    }

    pub fn info(&self, package: &Package) -> DocCrateInfo {
        let mut info = package.info.clone();
        if info.origin == DocOrigin::Workspace {
            // A listing must not evict the indices of recently queried crates.
            let slot = self
                .workspaces
                .peek(&(package.base.clone(), package.src.clone()));
            let index = slot.and_then(|slot| {
                let cached = slot.lock().unwrap_or_else(|e| e.into_inner());
                cached
                    .index
                    .clone()
                    .filter(|_| cached.files.inputs.get(&package.src) == Some(&stamp(&package.src)))
            });
            if let Some(index) = index {
                info.indexed = true;
                info.summary = parser::summary(&index.entries[""].docs).or(info.summary);
            } else if let Some(bytes) = read(&package.src, MAX_FILE)
                && let Ok(text) = std::str::from_utf8(&bytes)
            {
                // Listing must not eagerly parse the whole workspace.
                info.summary = parser::crate_summary(text).or(info.summary);
            }
        } else {
            let path = self.disk_path(package);
            info.indexed = path.is_file()
                || self
                    .dependencies
                    .peek(&path)
                    .is_some_and(|s| s.try_lock().is_ok_and(|idx| idx.is_some()));
        }
        info
    }

    pub fn invalidate(&self, root: &Path, changed: &[PathBuf]) {
        let paths: Vec<_> = changed
            .iter()
            .map(|p| {
                let absolute = root.join(p);
                absolute.canonicalize().unwrap_or(absolute)
            })
            .collect();
        let workspaces: Vec<_> = self
            .workspaces
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|((base, _), _)| base == root)
            .map(|(_, s)| s.clone())
            .collect();
        for workspace in workspaces {
            workspace
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .invalidate(&paths);
        }
    }

    fn disk_path(&self, package: &Package) -> PathBuf {
        // Registry and git package IDs pin immutable sources. Unlike those IDs,
        // a path package's version need not change when a module is edited.
        let mut hash = blake3::Hasher::new();
        hash.update(&CACHE_VERSION.to_le_bytes());
        hash.update(package.id.as_bytes());
        let mut include = |path: &Path| {
            hash.update(path.as_os_str().as_encoded_bytes());
            if let Some((time, size)) = stamp(path) {
                hash.update(&size.to_le_bytes());
                hash.update(
                    &time
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                        .to_le_bytes(),
                );
            }
        };
        include(&package.src);
        if package.local {
            for file in WalkDir::new(&package.base)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|e| e.file_name() != "target" && e.file_name() != ".git")
                .filter_map(Result::ok)
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "rs"))
            {
                include(file.path());
            }
        }
        let name = package.info.name.replace(['/', '\\'], "_");
        let version = package.info.version.replace(['/', '\\'], "_");
        self.dir.join(format!(
            "{name}-{version}-{}.json",
            &hash.finalize().to_hex()[..DIGEST_LEN]
        ))
    }

    fn save(&self, path: &Path, index: &Index) -> io::Result<()> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(&self.dir)?;
        let temp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = File::create_new(&temp)?;
        let result = (|| {
            let data = serde_json::to_vec(index)?;
            io::Write::write_all(&mut file, &data)?;
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        } else if let Err(e) = self.prune() {
            tracing::debug!("cannot prune docs cache: {e}");
        }
        result
    }

    // The cache directory is configurable. Only remove our own completed
    // name-version-<digest>.json files, including those from older schemas.
    fn prune(&self) -> io::Result<()> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let name = entry.file_name();
            if let Some((prefix, hash)) = name
                .to_str()
                .and_then(|s| s.strip_suffix(".json"))
                .and_then(|s| s.rsplit_once('-'))
                && prefix.contains('-')
                && hash.len() == DIGEST_LEN
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && let Ok(meta) = entry.metadata()
                && meta.is_file()
                && let Ok(modified) = meta.modified()
            {
                files.push((modified, entry.path()));
            }
        }
        if files.len() > MAX_DISK_ENTRIES {
            files.sort_unstable();
            let excess = files.len() - MAX_DISK_ENTRIES;
            for (_, path) in files.into_iter().take(excess) {
                let _ = fs::remove_file(path);
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn parse_count(&self, root: &Path, src: &Path) -> usize {
        self.workspaces
            .slot((root.to_owned(), src.to_owned()))
            .lock()
            .unwrap()
            .files
            .parses
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::docs::metadata::Graph;
    use crate::launch::docs::test_support::{Temp, toolchain};
    use crate::launch::docs::{DocsBackendConfig, RealDocsBackend};

    #[test]
    fn backend_evicts_the_least_recently_used_dependency_index() {
        let tmp = Temp::new();
        let backend = RealDocsBackend::new(DocsBackendConfig {
            cache_dir: tmp.0.join("cache"),
        });
        let cache = &backend.cache;
        let mut package = Graph::stdlib(&toolchain()).packages.remove(0);
        package.info.origin = DocOrigin::Dependency;
        package.base = tmp.0.clone();
        package.src = tmp.0.join("lib.rs");
        fs::write(&package.src, "pub struct Marker;").unwrap();
        let mut lookup = |i: usize| {
            package.id = format!("dep@1.0.{i}");
            cache.get(&package).unwrap()
        };
        let first = lookup(0);
        let second = lookup(1);
        for i in 2..MAX_DEPENDENCIES {
            lookup(i);
        }
        assert!(Arc::ptr_eq(&first, &lookup(0)));
        lookup(MAX_DEPENDENCIES);
        assert_eq!(
            cache.dependencies.entries.lock().unwrap().len(),
            MAX_DEPENDENCIES
        );
        assert!(Arc::ptr_eq(&first, &lookup(0)));
        assert!(!Arc::ptr_eq(&second, &lookup(1)));
    }

    #[test]
    fn disk_gc_only_removes_old_completed_indices() {
        let tmp = Temp::new();
        let cache = Cache::new(tmp.0.clone());
        let path = |n| tmp.0.join(format!("dep-1.0.0-{n:024x}.json"));
        for i in 0..MAX_DISK_ENTRIES {
            File::create(path(i)).unwrap();
        }
        let oldest = path(42);
        File::open(&oldest)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        let unrelated = tmp.0.join("settings.json");
        let pending = path(0).with_extension("123.456.tmp");
        File::create(&unrelated).unwrap();
        File::create(&pending).unwrap();
        cache
            .save(&path(MAX_DISK_ENTRIES), &Index::default())
            .unwrap();
        assert!(!oldest.exists());
        assert!(pending.exists() && unrelated.exists() && path(MAX_DISK_ENTRIES).exists());
        assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), MAX_DISK_ENTRIES + 2);
    }
}
