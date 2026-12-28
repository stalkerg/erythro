use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use erythro_protocol::{BackendError, CrateInfo, TargetInfo, ToolchainIdentity};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::watch;

use crate::{lanes::Lease, process::Job};

type Env = BTreeMap<String, String>;

// Only these host defaults may cross the daemon boundary. In particular, a
// missing client PATH must not enable inheritance of the entire daemon env.
const HOST_DEFAULTS: &[&str] = &[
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

pub(crate) fn command(program: impl AsRef<OsStr>, root: &Path, env: &Env) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for &key in HOST_DEFAULTS {
        if !env.contains_key(key)
            && let Some(value) = std::env::var_os(key)
        {
            cmd.env(key, value);
        }
    }
    cmd.current_dir(root)
        .envs(env)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

/// Cargo gives encoded flags precedence. Append to the effective client flags,
/// preserving argument boundaries (e.g. a linker path containing whitespace).
pub(crate) fn append_rustflags(env: &mut Env, extra: &[String]) {
    if env.contains_key("CARGO_ENCODED_RUSTFLAGS") || extra.iter().any(|s| s.contains(' ')) {
        let mut flags = env
            .get("CARGO_ENCODED_RUSTFLAGS")
            .cloned()
            .unwrap_or_else(|| {
                env.get("RUSTFLAGS")
                    .map(|s| s.split_whitespace().collect::<Vec<_>>().join("\x1f"))
                    .unwrap_or_default()
            });
        for arg in extra {
            if !flags.is_empty() {
                flags.push('\x1f');
            }
            flags.push_str(arg);
        }
        env.insert("CARGO_ENCODED_RUSTFLAGS".into(), flags);
    } else {
        let flags = env.entry("RUSTFLAGS".into()).or_default();
        if !flags.is_empty() {
            flags.push(' ');
        }
        flags.push_str(&extra.join(" "));
    }
}

pub(crate) async fn resolve_workspace_root(path: &Path) -> Result<PathBuf, BackendError> {
    let missing = || BackendError::WorkspaceNotFound(path.display().to_string());
    let canonical = tokio::fs::canonicalize(path).await.map_err(|_| missing())?;
    let cwd = if canonical.is_dir() {
        &canonical
    } else {
        canonical.parent().ok_or_else(missing)?
    };
    let output = command("cargo", cwd, &Env::new())
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .output()
        .await?;
    if output.status.success() {
        let manifest =
            String::from_utf8(output.stdout).map_err(|e| BackendError::Execution(e.to_string()))?;
        let dir = Path::new(manifest.trim_end())
            .parent()
            .ok_or_else(missing)?;
        return Ok(tokio::fs::canonicalize(dir).await?);
    }

    // A broken manifest should still be checkable, to surface Cargo's actual error.
    let mut nearest = None;
    for dir in cwd.ancestors() {
        if let Ok(manifest) = tokio::fs::read_to_string(dir.join("Cargo.toml")).await {
            nearest.get_or_insert(dir);
            if manifest
                .lines()
                .any(|line| line.trim_start().starts_with("[workspace]"))
            {
                return Ok(dir.to_owned());
            }
        }
    }
    nearest.map(Path::to_owned).ok_or_else(missing)
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

pub(crate) fn find_program(name: &str, root: &Path, env: &Env) -> Option<PathBuf> {
    let path = env
        .get("PATH")
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&path)
        .map(|dir| root.join(dir).join(name))
        .find(|path| executable(path))
}

fn resolved_tool(name: &str, root: &Path, env: &Env, sysroot: &Path) -> Option<PathBuf> {
    let path = find_program(name, root, env)?;
    // Canonicalizing a rustup proxy alone returns the rustup executable, which
    // loses argv[0] dispatch. Recognize both symlink and hardlink installations.
    let is_proxy = path.canonicalize().is_ok_and(|p| p.ends_with("rustup"))
        || fs::metadata(path.with_file_name("rustup")).is_ok_and(|proxy| {
            fs::metadata(&path)
                .is_ok_and(|file| (file.dev(), file.ino()) == (proxy.dev(), proxy.ino()))
        });
    if is_proxy {
        let component = sysroot.join("bin").join(name);
        return executable(&component).then_some(component);
    }
    Some(path)
}

async fn rustc(root: &Path, env: &Env, args: &[&str]) -> Result<String, BackendError> {
    let output = command("rustc", root, env)
        .args(args)
        .output()
        .await
        .map_err(|e| BackendError::Toolchain(format!("rustc: {e}")))?;
    if !output.status.success() {
        return Err(BackendError::Toolchain(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| BackendError::Toolchain(e.to_string()))
}

pub(crate) async fn resolve_toolchain(
    root: &Path,
    env: &Env,
) -> Result<ToolchainIdentity, BackendError> {
    let version = rustc(root, env, &["-vV"]).await?;
    let sysroot = PathBuf::from(rustc(root, env, &["--print", "sysroot"]).await?.trim_end());
    if sysroot.as_os_str().is_empty() {
        return Err(BackendError::Toolchain(
            "rustc returned an empty sysroot".into(),
        ));
    }
    let field = |key: &str| {
        version
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| BackendError::Toolchain(format!("missing {key} in rustc -vV")))
    };
    let tool = |name| resolved_tool(name, root, env, &sysroot);
    let required =
        |name| tool(name).ok_or_else(|| BackendError::Toolchain(format!("cannot locate {name}")));
    Ok(ToolchainIdentity {
        rustc_path: required("rustc")?,
        cargo_path: required("cargo")?,
        clippy_path: tool("cargo-clippy"),
        rust_analyzer_path: tool("rust-analyzer"),
        nextest_path: find_program("cargo-nextest", root, env),
        rustc_version: version.lines().next().unwrap_or_default().to_owned(),
        commit_hash: field("commit-hash:")?,
        host: field("host:")?,
        sysroot,
    })
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    manifest_path: String,
    targets: Vec<Target>,
    features: BTreeMap<String, serde::de::IgnoredAny>,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    src_path: String,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    path: Option<PathBuf>,
}

pub(crate) async fn load_metadata(
    root: &Path,
    env: &Env,
    run: Option<(&mut Job, &Lease)>,
) -> Result<(Vec<CrateInfo>, BTreeSet<String>), BackendError> {
    let mut cmd = command("cargo", root, env);
    cmd.args(["metadata", "--no-deps", "--format-version", "1"]);
    let mut standalone;
    let job = if let Some((job, lease)) = run {
        lease.configure(&mut cmd);
        job
    } else {
        standalone = Job::new(watch::channel(false).1, None);
        &mut standalone
    };
    let mut json = String::new();
    let log = job
        .run("metadata", &mut cmd, |line| json.push_str(line), |_| {})
        .await?;
    if log.exit_code != Some(0) {
        return Err(BackendError::Execution(log.stderr_tail));
    }
    parse_metadata(&json)
}

fn parse_metadata(json: &str) -> Result<(Vec<CrateInfo>, BTreeSet<String>), BackendError> {
    let mut metadata: Metadata = serde_json::from_str(json)
        .map_err(|e| BackendError::Execution(format!("invalid cargo metadata: {e}")))?;
    metadata
        .packages
        .retain(|p| metadata.workspace_members.contains(&p.id));
    // --no-deps identifies members by package ID but has no resolve.nodes.
    // Match local edges by manifest path, never the dependency's rename.
    // Keep normal, dev, optional, target-specific and build edges: any may
    // participate in a test build, and repeated dev edges need only one visit.
    let members: BTreeMap<_, _> = metadata
        .packages
        .iter()
        .map(|p| (PathBuf::from(&p.manifest_path), p.name.clone()))
        .collect();
    let names: BTreeSet<_> = members.values().collect();
    // Cargo reports the original name even for a renamed or inherited dependency.
    // Keep this evidence separately; CrateInfo exposes workspace edges only.
    let sys_dependents = metadata
        .packages
        .iter()
        .filter(|p| p.dependencies.iter().any(|d| d.name.ends_with("-sys")))
        .map(|p| p.name.clone())
        .collect();
    let mut crates: Vec<_> = metadata
        .packages
        .into_iter()
        .map(|p| {
            let dependencies: BTreeSet<_> = p
                .dependencies
                .into_iter()
                .filter_map(|d| match d.path {
                    Some(path) => members.get(&path.join("Cargo.toml")).cloned(),
                    // A [patch] may resolve a registry name to a member; without
                    // the resolved graph prefer an extra reverse edge to a miss.
                    None => names.contains(&d.name).then_some(d.name),
                })
                .collect();
            CrateInfo {
                name: p.name,
                version: p.version,
                manifest_path: p.manifest_path,
                features: p.features.into_keys().collect(),
                targets: p
                    .targets
                    .into_iter()
                    .map(|t| TargetInfo {
                        name: t.name,
                        kinds: t.kind,
                        src_path: t.src_path,
                    })
                    .collect(),
                dependencies: dependencies.into_iter().collect(),
            }
        })
        .collect();
    crates.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((crates, sys_dependents))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renamed_registry_sys_dependency_is_ffi_but_not_a_workspace_edge() {
        let json = r#"{"workspace_members":["a","b"],"packages":[
            {"id":"a","name":"pure","version":"1","manifest_path":"/a/Cargo.toml",
             "targets":[],"features":{},"dependencies":[{"name":"system"}]},
            {"id":"b","name":"bindings","version":"1","manifest_path":"/b/Cargo.toml",
             "targets":[],"features":{},"dependencies":[{"name":"z-sys","rename":"z"}]}
        ]}"#;
        let (crates, sys) = parse_metadata(json).unwrap();
        assert_eq!(sys, BTreeSet::from(["bindings".into()]));
        assert!(crates.iter().all(|c| c.dependencies.is_empty()));
    }
}
