//! Host discovery and optional trusted workspace capabilities.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use erythro_protocol::{
    CapabilityEntry, DocsCapabilitiesResponse, HostToolStatus, RustCapabilities, ToolchainIdentity,
};

use crate::metadata::{INSTALL, std_src};
use crate::{Env, command};

fn entries(test_config: bool) -> Vec<CapabilityEntry> {
    [
        ("navigate", "context", "context", Some("rust_context"),
         r#"Prefer rust_context over rg for Rust navigation. Find callers with rust_context { kind: "references", symbol: "Config::secret" } or erythro context refs --symbol Config::secret. No column counting: narrow by file and line or use exact 1-based FILE LINE COL. Look up definitions, implementations and macro expansions, outline files or search APIs. Batch up to 16 read-only lookups with erythro context batch symbol:Config refs:Config::secret or rust_context { kind: "batch", queries: [...] }. Check each result's ok. Preview with erythro context rename --symbol old_fn --to new_fn or rust_context { kind: "rename", symbol: "old_fn", new_name: "new_fn" }; write only with --apply or apply: true."#),
        ("check", "diagnostics", "check", Some("rust_check"),
         "Compile or lint (--clippy); use --deny-warnings or deny_warnings: true to treat warnings as errors. Pass changed paths and compare revisions for a diagnostic diff."),
        ("test", "tests", "test", Some("rust_test"),
         "Run affected, filtered, crate or workspace tests. Use --mode workspace --doctests for full coverage."),
        ("verify", "verification", "verify", Some("rust_verify"),
         "Discover harnesses; run scoped Miri, sanitizer, mutation, proptest, Loom or Kani checks."),
        ("docs", "context", "docs", Some("rust_docs"),
         r#"Discover capabilities, list --crates, inspect Rust paths or --search local and locked docs (--crate NAME, --std). Select a dependency by alias or crate@version::Item (e.g. rand@0.8::Rng or rand@0.9.1::Rng). Batch up to 32 paths with erythro docs PATH1 PATH2 or rust_docs { action: "items", paths: [...] }."#),
        ("effects", "context", "effects", Some("rust_context"),
         r#"Inspect best-effort effects, direct unsafe sites, sources and incompleteness flags with erythro effects --symbol load or rust_context { kind: "effects", symbol: "load" }."#),
        ("logs", "jobs", "logs", Some("rust_logs"),
         "Read a job's log tail by ID or cancel a job with erythro cancel."),
        ("workspace", "workspace", "status/trust/overview", Some("rust_workspace"),
         "Inspect jobs and toolchains, grant or revoke trust (linked git worktrees inherit trust from a trusted main checkout; CLI also supports `erythro trust --dir PATH` for a parent folder), and list workspace crates. Trusted workspaces warm up rust-analyzer automatically in the background (disable with ERYTHRO_PREWARM_SEMANTIC=0). See live semantic_progress in erythro status (workspace.status)."),
        ("setup", "setup", "setup", None,
         "Install the agent skill and configure an MCP client."),
        ("doctor", "setup", "doctor", None,
         "Inspect host tools, installation hints and daemon reachability without workspace trust."),
    ].into_iter().map(|(name, category, cli, mcp, summary)| CapabilityEntry {
        name: name.into(), category: category.into(), cli: format!("erythro {cli}"),
        mcp_tool: mcp.map(str::to_owned),
        summary: if name == "test" && test_config {
            format!("{summary} Workspace .erythro.toml can configure test setup and teardown hooks; skip hooks with --no-hooks or no_hooks: true.")
        } else {
            summary.into()
        },
    }).collect()
}

fn rules() -> Vec<String> {
    [
        "A current workspace check requires status == \"ok\", level == \"L2\", auth == true, errors == 0, scope == \"workspace\" and no err, req_rev or comp.",
        "Clippy and cargo check never share verdicts. L1 and diagnostic diffs are not build verdicts.",
        "Pruned affected tests report complete: false and a nonzero exit even if all selected tests passed.",
        "Only passed verifies a selected deep-check target. Missing tools and no_targets are not passes.",
        "Effects are best-effort context, not proof of purity or grounds for skipping tests.",
    ].into_iter().map(str::to_owned).collect()
}

fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

fn program(env: &Env, name: &str) -> Option<PathBuf> {
    let path = env
        .get("PATH")
        .map(Into::into)
        .or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| executable(p))
}

async fn probe(env: &Env, args: &[&str]) -> Option<String> {
    let rustc = program(env, "rustc")?;
    let mut cmd = command(&rustc, Path::new("/"), env);
    let out = tokio::time::timeout(Duration::from_secs(3), cmd.args(args).output())
        .await
        .ok()?
        .ok()?;
    let value = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !value.is_empty()).then_some(value)
}

fn tools(env: &Env, sysroot: Option<&Path>, host: Option<&str>) -> Vec<HostToolStatus> {
    let find = |name: &str| {
        let path = program(env, name)?;
        // A rustup symlink or hardlink is not proof that a component is installed.
        let file = path.metadata().ok()?;
        if path.canonicalize().is_ok_and(|p| p.ends_with("rustup"))
            || path
                .with_file_name("rustup")
                .metadata()
                .is_ok_and(|r| (r.dev(), r.ino()) == (file.dev(), file.ino()))
        {
            let real = sysroot?.join("bin").join(name);
            return executable(&real).then_some(real);
        }
        Some(path)
    };
    let status = |name: &str, path: Option<PathBuf>| HostToolStatus {
        name: name.into(),
        available: path.is_some(),
        detail: path.map(|p| p.display().to_string()),
    };
    let src = sysroot.map(|s| std_src(s, "std")).filter(|p| p.is_file());
    let mut result = vec![
        status("rustc", find("rustc")),
        status("cargo", find("cargo")),
        status(
            "clippy",
            find("cargo-clippy")
                .or_else(|| find("clippy-driver"))
                .or_else(|| find("clippy")),
        ),
        status("rust-analyzer", find("rust-analyzer")),
        status("cargo-nextest", find("cargo-nextest")),
        status("rust-src", src),
        status("miri", find("miri").or_else(|| find("cargo-miri"))),
        status("cargo-mutants", find("cargo-mutants")),
        status("cargo-kani", find("cargo-kani")),
    ];
    if cfg!(target_os = "linux") {
        let bundled = sysroot
            .zip(host)
            .map(|(s, h)| s.join("lib/rustlib").join(h).join("bin/rust-lld"))
            .filter(|p| executable(p));
        result.push(status(
            "lld",
            find("ld.lld").or_else(|| find("lld")).or(bundled),
        ));
        result.push(status("mold", find("mold")));
        result.push(status("wild", find("wild").or_else(|| find("ld.wild"))));
    } else if cfg!(target_os = "macos") {
        result.push(status("ld", find("ld")));
    }
    result
}

fn version(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.trim_start_matches("rustc ").split(['.', '-', ' ']);
    Some((
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ))
}

pub fn describe(rust: &mut RustCapabilities) {
    rust.editions = rust
        .workspace_crates
        .iter()
        .filter_map(|p| p.edition.clone())
        .collect();
    rust.editions.sort();
    rust.editions.dedup();
    rust.msrv = rust
        .workspace_crates
        .iter()
        .filter_map(|p| p.rust_version.as_ref())
        .filter_map(|s| version(s).map(|v| (v, s)))
        .min()
        .map(|(_, s)| s.clone());
    let Some(release) = rust.rustc_version.as_deref().and_then(version) else {
        return;
    };
    let edition_2024 = rust.editions.iter().any(|e| e == "2024");
    let modern = rust.editions.is_empty() || rust.editions.iter().any(|e| e.as_str() >= "2018");
    for (minor, applies, feature) in [
        (65, true, "let-else"),
        (70, true, "std::sync::OnceLock"),
        (75, modern, "async fn in trait (AFIT)"),
        (75, true, "RPITIT"),
        (80, true, "std::sync::LazyLock"),
        (85, modern, "async closures (Rust 1.85+)"),
        (
            85,
            edition_2024,
            "RPIT lifetime capture rules (edition 2024)",
        ),
        (
            85,
            edition_2024,
            "unsafe extern blocks required (edition 2024)",
        ),
        (85, edition_2024, "gen reserved (edition 2024)"),
        (
            88,
            edition_2024,
            "let chains in if/while (Rust 1.88+, edition 2024)",
        ),
    ] {
        if applies && release >= (1, minor, 0) {
            rust.language_features.push(feature.into());
        }
    }
}

pub async fn discover(
    root: Option<&Path>,
    env: &Env,
    tc: Option<&ToolchainIdentity>,
    trusted: bool,
    include_self: bool,
    include_rust: bool,
) -> DocsCapabilitiesResponse {
    let (rustc_version, host, sysroot) = if let Some(tc) = tc {
        (
            Some(tc.rustc_version.clone()),
            Some(tc.host.clone()),
            Some(tc.sysroot.clone()),
        )
    } else if include_rust || include_self {
        let (version, path) = tokio::join!(
            probe(env, &["--version", "--verbose"]),
            probe(env, &["--print", "sysroot"]),
        );
        let lines = version.as_deref().unwrap_or_default();
        (
            lines.lines().next().map(str::to_owned),
            lines
                .lines()
                .find_map(|l| l.strip_prefix("host: "))
                .map(str::to_owned),
            path.map(PathBuf::from).filter(|p| p.is_absolute()),
        )
    } else {
        (None, None, None)
    };
    let rust_src_available = sysroot
        .as_ref()
        .is_some_and(|s| std_src(s, "std").is_file());
    let test_config = trusted
        && include_self
        && root.is_some_and(|root| {
            root.join(".erythro.toml")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file())
        });
    DocsCapabilitiesResponse {
        erythro_version: env!("CARGO_PKG_VERSION").into(),
        revision_id: 0,
        trusted,
        capabilities: if include_self {
            entries(test_config)
        } else {
            Vec::new()
        },
        verdict_rules: include_self.then(rules).unwrap_or_default(),
        host_tools: if include_self {
            tools(env, sysroot.as_deref(), host.as_deref())
        } else {
            Vec::new()
        },
        rust: include_rust.then(|| RustCapabilities {
            rustc_version,
            host,
            sysroot,
            rust_src_available,
            rust_src_hint: (!rust_src_available).then(|| INSTALL.into()),
            editions: Vec::new(),
            msrv: None,
            language_features: Vec::new(),
            workspace_crates: Vec::new(),
            direct_dependencies: Vec::new(),
        }),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn discovery_explains_symbol_navigation_and_background_warmup() {
        let entries = super::entries(false);
        let navigate = entries.iter().find(|e| e.name == "navigate").unwrap();
        assert_eq!(navigate.mcp_tool.as_deref(), Some("rust_context"));
        assert!(navigate.summary.contains("refs --symbol"));
        assert!(navigate.summary.contains(r#"symbol: "Config::secret""#));
        assert!(navigate.summary.contains("erythro context batch"));
        assert!(navigate.summary.contains(r#"kind: "batch", queries:"#));
        assert!(entries.iter().any(|e| e.summary.contains("rust-analyzer")
            && e.summary.contains("semantic_progress")
            && e.summary.contains("workspace.status")
            && e.summary.contains("ERYTHRO_PREWARM_SEMANTIC=0")));
    }
}
