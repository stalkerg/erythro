//! Shared host environment isolation, tool discovery, install hints, and
//! filesystem-only Cargo workspace root detection.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;
use toml_edit::{ImDocument, Item};

/// Only these host environment variables cross the daemon boundary by default.
/// A missing client `PATH` must never cause full daemon environment inheritance.
pub const HOST_DEFAULT_ENV_KEYS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "SHELL",
    "TERM",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "PATH",
];

/// Construct a child command with a clean environment: cleared host env,
/// whitelisted host defaults, and the client's captured build environment overlaid.
pub fn isolated_command(
    program: impl AsRef<OsStr>,
    dir: &Path,
    env: &BTreeMap<String, String>,
) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for &key in HOST_DEFAULT_ENV_KEYS {
        if !env.contains_key(key)
            && let Some(value) = std::env::var_os(key)
        {
            if matches!(key, "TMPDIR" | "TMP" | "TEMP") {
                let path = Path::new(&value);
                if !path.is_absolute() || !path.is_dir() {
                    continue;
                }
            }
            cmd.env(key, value);
        }
    }
    cmd.current_dir(dir)
        .envs(env)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

/// Parse a positive integer environment override (ignoring empty, zero, or non-numeric values).
pub fn env_positive_u64(key: &str, default: u64) -> u64 {
    parse_positive_u64(std::env::var(key).ok().as_deref(), default)
}

fn parse_positive_u64(raw: Option<&str>, default: u64) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&value| value > 0)
        .unwrap_or(default)
}

/// Return true if `path` exists as a regular executable file.
pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// Search `PATH` (from `env` if present, otherwise the host process) for an executable `name`.
/// When `root` is `Some`, relative `PATH` entries are resolved against `root`; when `None`,
/// only absolute `PATH` entries are considered.
pub fn find_program(
    name: &str,
    root: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
) -> Option<PathBuf> {
    let path = env
        .and_then(|e| e.get("PATH").map(OsString::from))
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&path)
        .filter_map(|dir| match root {
            Some(base) => Some(base.join(dir).join(name)),
            None if dir.is_absolute() => Some(dir.join(name)),
            None => None,
        })
        .find(|candidate| is_executable(candidate))
}

/// Locate a Rust toolchain binary, resolving rustup proxy symlinks/hardlinks against `sysroot`
/// so an uninstalled component proxy is never mistaken for an installed tool.
pub fn resolve_rustup_tool(
    name: &str,
    root: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    sysroot: Option<&Path>,
) -> Option<PathBuf> {
    let path = find_program(name, root, env)?;
    let is_proxy = path.canonicalize().is_ok_and(|p| p.ends_with("rustup"))
        || fs::metadata(path.with_file_name("rustup")).is_ok_and(|proxy| {
            fs::metadata(&path)
                .is_ok_and(|file| (file.dev(), file.ino()) == (proxy.dev(), proxy.ino()))
        });
    if is_proxy {
        let component = sysroot?.join("bin").join(name);
        return is_executable(&component).then_some(component);
    }
    Some(path)
}

/// Canonical installation hint for Rust toolchain and verification tools.
pub fn tool_install_hint(tool: &str) -> &'static str {
    match tool {
        "rustc" | "cargo" | "rust-lld" => "rustup toolchain install stable --profile minimal",
        "clippy" | "cargo-clippy" => "rustup component add clippy",
        "rust-analyzer" => "rustup component add rust-analyzer",
        "rust-src" => "rustup component add rust-src",
        "nightly" => "rustup toolchain install nightly",
        "miri" => "rustup toolchain install nightly && rustup +nightly component add miri",
        "asan" | "tsan" => {
            "rustup toolchain install nightly && rustup +nightly component add rust-src"
        }
        "rustc-codegen-cranelift" => {
            "rustup toolchain install nightly --component rustc-codegen-cranelift-preview"
        }
        "cargo-mutants" => "cargo install --locked cargo-mutants",
        "cargo-kani" | "kani" => "cargo install --locked kani-verifier && cargo kani setup",
        "wild" => "cargo install --locked wild-linker",
        _ => "install Cargo and add it to PATH",
    }
}

#[derive(Default)]
struct WorkspaceManifest {
    workspace: bool,
    package_workspace: Option<PathBuf>,
    members: Vec<PathBuf>,
    exclude: Vec<PathBuf>,
}

impl WorkspaceManifest {
    fn read(dir: &Path) -> io::Result<Option<Self>> {
        let path = dir.join("Cargo.toml");
        match fs::metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::other(format!(
                    "not a regular file: {}",
                    path.display()
                )));
            }
            Ok(_) => {}
        }
        let text = fs::read_to_string(&path)?;
        let doc = ImDocument::parse(text).map_err(|e| {
            io::Error::other(format!(
                "cannot determine workspace boundary in {}: {e}",
                path.display()
            ))
        })?;
        let mut manifest = Self::default();
        if let Some(ws) = doc.get("workspace").and_then(Item::as_table_like) {
            manifest.workspace = true;
            if let Some(arr) = ws.get("members").and_then(Item::as_array) {
                for item in arr.iter() {
                    if let Some(s) = item.as_str() {
                        manifest.members.push(PathBuf::from(s));
                    }
                }
            }
            if let Some(arr) = ws.get("exclude").and_then(Item::as_array) {
                for item in arr.iter() {
                    if let Some(s) = item.as_str() {
                        manifest.exclude.push(PathBuf::from(s));
                    }
                }
            }
        }
        for section in ["package", "project"] {
            if let Some(pkg) = doc.get(section).and_then(Item::as_table_like)
                && let Some(ws_path) = pkg.get("workspace").and_then(Item::as_str)
            {
                manifest.package_workspace = Some(PathBuf::from(ws_path));
                break;
            }
        }
        Ok(Some(manifest))
    }

    fn excludes(&self, dir: &Path, package: &Path) -> bool {
        // Cargo gives explicit member paths precedence over exclusions.
        let covers = |path: &PathBuf| package.starts_with(dir.join(path));
        self.exclude.iter().any(covers) && !self.members.iter().any(covers)
    }
}

/// Filesystem-only Cargo workspace root discovery (never spawns `cargo` or `rustup`).
/// When `implicit` is true, stops searching above `.git` boundaries and ignores
/// `package.workspace` redirects. When `implicit` is false, inspects `package.workspace`
/// and checks ancestor `[workspace]` tables to detect whether `dir` is nested inside
/// another workspace.
pub fn discover_cargo_workspace_root(dir: &Path, implicit: bool) -> io::Result<PathBuf> {
    let mut nearest = None;
    for ancestor in dir.ancestors() {
        if let Some(manifest) = WorkspaceManifest::read(ancestor)? {
            let package = *nearest.get_or_insert(ancestor);
            if !implicit
                && package == ancestor
                && let Some(path) = manifest.package_workspace
            {
                return fs::canonicalize(package.join(path));
            }
            if manifest.workspace {
                if manifest.excludes(ancestor, package) {
                    return Ok(package.to_owned());
                }
                return Ok(ancestor.to_owned());
            }
        }
        if implicit && ancestor.join(".git").try_exists()? {
            break;
        }
    }
    Ok(nearest.unwrap_or(dir).to_owned())
}

/// Bounded filesystem-only BFS for child Cargo project roots under a manifestless
/// directory (e.g. a polyglot monorepo). Never follows symlinks or descends past a
/// discovered `Cargo.toml`, and bounds visited directories to stay fast on large trees.
pub fn find_child_cargo_roots(dir: &Path, max_depth: usize, limit: usize) -> Vec<PathBuf> {
    const MAX_DIRS_VISITED: usize = 512;
    let mut found = Vec::new();
    if limit == 0 || max_depth == 0 {
        return found;
    }
    let mut queue = VecDeque::new();
    queue.push_back((dir.to_path_buf(), 0usize));
    let mut visited = 0usize;

    while let Some((current, depth)) = queue.pop_front() {
        if found.len() >= limit || visited >= MAX_DIRS_VISITED {
            break;
        }
        visited += 1;
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        children.sort_unstable();

        for child in children {
            if found.len() >= limit {
                break;
            }
            let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.')
                || matches!(
                    name,
                    "target" | "node_modules" | "vendor" | "dist" | "build"
                )
            {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }
            if fs::symlink_metadata(child.join("Cargo.toml")).is_ok_and(|m| m.is_file()) {
                if let Ok(rel) = child.strip_prefix(dir) {
                    found.push(rel.to_path_buf());
                }
                continue;
            }
            if depth + 1 < max_depth && visited + queue.len() < MAX_DIRS_VISITED {
                queue.push_back((child, depth + 1));
            }
        }
    }
    found.sort_unstable();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_env(cmd: &Command, key: &str) -> Option<OsString> {
        cmd.as_std()
            .get_envs()
            .find_map(|(k, v)| (k == key).then(|| v.map(OsStr::to_os_string)).flatten())
    }

    #[test]
    fn isolated_command_filters_stale_or_invalid_host_temp_dirs() {
        let base = std::env::var_os("TMPDIR")
            .filter(|s| !s.is_empty() && Path::new(s).is_dir())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp"));
        if std::env::var_os("ERYTHRO_HOST_TMPDIR_CHILD").is_none() {
            fs::create_dir_all(&base).unwrap();
            let root = base.join(format!("erythro-host-tmp-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let live_dir = root.join("live");
            let file_path = root.join("not-a-dir");
            fs::create_dir_all(&live_dir).unwrap();
            fs::write(&file_path, b"x").unwrap();

            let cases = [
                ("live", live_dir.as_os_str(), OsStr::new(""), OsStr::new("")),
                (
                    "invalid",
                    OsStr::new("relative/tmp"),
                    OsStr::new(""),
                    file_path.as_os_str(),
                ),
            ];
            for (mode, tmpdir, tmp, temp) in cases {
                let out = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "host::tests::isolated_command_filters_stale_or_invalid_host_temp_dirs",
                    ])
                    .env("ERYTHRO_HOST_TMPDIR_CHILD", mode)
                    .env("TMPDIR", tmpdir)
                    .env("TMP", tmp)
                    .env("TEMP", temp)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success()
                        && String::from_utf8_lossy(&out.stdout).contains("1 passed"),
                    "mode={mode}: {out:?}"
                );
            }
            let _ = fs::remove_dir_all(&root);
            return;
        }

        let mode = std::env::var("ERYTHRO_HOST_TMPDIR_CHILD").unwrap();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let empty = BTreeMap::new();
        match mode.as_str() {
            "live" => {
                let live = PathBuf::from(std::env::var_os("TMPDIR").unwrap());
                assert!(live.is_absolute() && live.is_dir());
                let cmd = isolated_command("true", dir, &empty);
                assert_eq!(
                    command_env(&cmd, "TMPDIR").as_deref(),
                    Some(live.as_os_str())
                );
                assert_eq!(command_env(&cmd, "TMP"), None);
                assert_eq!(command_env(&cmd, "TEMP"), None);

                // Once the directory is removed, subsequent commands drop the stale host TMPDIR.
                fs::remove_dir_all(&live).unwrap();
                let stale = isolated_command("true", dir, &empty);
                assert_eq!(command_env(&stale, "TMPDIR"), None);

                // Explicit caller overrides are preserved verbatim.
                let explicit = BTreeMap::from([("TMPDIR".into(), "/explicit/missing".into())]);
                let overridden = isolated_command("true", dir, &explicit);
                assert_eq!(
                    command_env(&overridden, "TMPDIR").as_deref(),
                    Some(OsStr::new("/explicit/missing"))
                );
            }
            "invalid" => {
                let cmd = isolated_command("true", dir, &empty);
                assert_eq!(command_env(&cmd, "TMPDIR"), None);
                assert_eq!(command_env(&cmd, "TMP"), None);
                assert_eq!(command_env(&cmd, "TEMP"), None);
            }
            other => panic!("unexpected mode: {other}"),
        }
    }

    #[test]
    fn parses_positive_u64_overrides_or_keeps_default() {
        assert_eq!(parse_positive_u64(Some("4096"), 16_384), 4096);
        assert_eq!(parse_positive_u64(Some(" 8192\n"), 16_384), 8192);
        assert_eq!(parse_positive_u64(Some("0"), 16_384), 16_384);
        assert_eq!(parse_positive_u64(Some("-1"), 16_384), 16_384);
        assert_eq!(parse_positive_u64(Some("abc"), 16_384), 16_384);
        assert_eq!(parse_positive_u64(Some(""), 16_384), 16_384);
        assert_eq!(parse_positive_u64(None, 16_384), 16_384);
    }
}
