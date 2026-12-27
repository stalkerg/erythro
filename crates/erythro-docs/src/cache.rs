//! Per-file workspace reuse and disposable, atomic on-disk crate indices.

use std::collections::HashMap;
use std::fs::{self, File};
use std::hash::Hash;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use erythro_protocol::{BackendError, DocCrateInfo, DocOrigin};
use walkdir::WalkDir;

use crate::index::Index;
use crate::metadata::{Package, stamp};
use crate::parser::{self, Module};

const MAX_FILE: u64 = 2 * 1024 * 1024;
const MAX_INDEX: u64 = 64 * 1024 * 1024;
const CACHE_VERSION: u32 = 3;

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
        let path = path.canonicalize().ok()?;
        if !path.starts_with(&self.base) || path.extension()? != "rs" {
            return None;
        }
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

type Slots<K, T> = Mutex<HashMap<K, Arc<Mutex<T>>>>;

#[derive(Default)]
pub struct Cache {
    dir: PathBuf,
    workspaces: Slots<(PathBuf, PathBuf), Workspace>,
    dependencies: Slots<PathBuf, Option<Arc<Index>>>,
}

fn slot<K: Eq + Hash, T: Default>(slots: &Slots<K, T>, key: K) -> Arc<Mutex<T>> {
    slots
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key)
        .or_default()
        .clone()
}

impl Cache {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            ..Self::default()
        }
    }

    fn workspace(&self, package: &Package) -> Arc<Mutex<Workspace>> {
        slot(
            &self.workspaces,
            (package.base.clone(), package.src.clone()),
        )
    }

    pub fn get(&self, package: &Package) -> Result<Arc<Index>, BackendError> {
        if package.info.origin == DocOrigin::Workspace {
            return self
                .workspace(package)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .index(package);
        }
        let path = self.disk_path(package);
        let slot = slot(&self.dependencies, path.clone());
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
            let slot = self.workspace(package);
            let cached = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(index) = &cached.index
                && cached.files.inputs.get(&package.src) == Some(&stamp(&package.src))
            {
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
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&path)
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
            &hash.finalize().to_hex()[..24]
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
        }
        result
    }

    #[cfg(test)]
    pub fn parse_count(&self, root: &Path, src: &Path) -> usize {
        slot(&self.workspaces, (root.to_owned(), src.to_owned()))
            .lock()
            .unwrap()
            .files
            .parses
    }
}
