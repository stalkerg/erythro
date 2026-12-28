use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::backends::*;
use crate::launch::cargo::{CargoBackendConfig, RealCargoBackend};
use crate::protocol::*;
use anyhow::Result;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use walkdir::WalkDir;

struct Sandbox {
    base: PathBuf,
    root: PathBuf,
    cargo: RealCargoBackend,
    env: BTreeMap<String, String>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

impl Sandbox {
    fn new() -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let home_tmp = PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp");
        let parent = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .filter(|dir| dir.starts_with(&home_tmp))
            .unwrap_or(home_tmp);
        fs::create_dir_all(&parent)?;
        let base = parent.join(format!(
            "erythro-cargo-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&base)?;
        let sandbox = Self {
            root: base.join("ws"),
            cargo: RealCargoBackend::new(CargoBackendConfig {
                lanes_root: base.join("lanes"),
                ..Default::default()
            }),
            env: BTreeMap::from([
                ("PATH".into(), std::env::var("PATH")?),
                (
                    "CARGO_HOME".into(),
                    base.join("cargo").display().to_string(),
                ),
                (
                    "CARGO_TARGET_DIR".into(),
                    base.join("wrong-target").display().to_string(),
                ),
                (
                    "CARGO_BUILD_BUILD_DIR".into(),
                    base.join("wrong-build").display().to_string(),
                ),
            ]),
            base,
        };
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/fixtures/erythro-bench-ws");
        for entry in WalkDir::new(&source)
            .into_iter()
            .filter_entry(|e| e.file_name() != "target")
        {
            let entry = entry?;
            let dest = sandbox.root.join(entry.path().strip_prefix(&source)?);
            if entry.file_type().is_dir() {
                fs::create_dir(dest)?;
            } else {
                fs::copy(entry.path(), dest)?;
            }
        }
        Ok(sandbox)
    }

    fn lane(&self, purpose: LanePurpose) -> ArtifactLane {
        ArtifactLane {
            worktree_id: worktree_id_for_path(&self.root),
            toolchain_id: "test".into(),
            purpose,
        }
    }

    fn spec(&self, command: CheckCommand) -> CheckSpec {
        CheckSpec {
            command,
            cwd: self.root.clone(),
            manifest_path: self.root.join("Cargo.toml"),
            packages: vec![],
            workspace: true,
            target_kinds: TargetKindScope::Default,
            target_triple: None,
            profile: None,
            features: vec![],
            all_features: false,
            no_default_features: false,
            toolchain_id: "test".into(),
            compiler_flags: vec![],
            target_args: vec![],
            extra_args: vec![],
            environment_digest: env_digest(&self.env),
            lockfile_mode: LockfileMode::default(),
        }
    }

    fn check(&self) -> L2RunRequest {
        L2RunRequest {
            job_id: "check".into(),
            lane: self.lane(LanePurpose::L2CheckClippy),
            spec: self.spec(CheckCommand::Check),
            env: self.env.clone(),
            jobs: 2,
            timeout_ms: Some(60_000),
        }
    }

    fn tests(&self) -> L3RunRequest {
        L3RunRequest {
            job_id: "test".into(),
            root: self.root.clone(),
            lane: self.lane(LanePurpose::L3Test),
            mode: TestRunMode::Workspace,
            filter: None,
            include_doctests: false,
            spec: self.spec(CheckCommand::Test),
            env: self.env.clone(),
            jobs: 2,
            timeout_ms: Some(60_000),
            linker: None,
            codegen: None,
            test_threads: None,
            no_hooks: false,
        }
    }

    async fn affected(&self, paths: &[&str]) -> Result<AffectedSelection> {
        let paths: Vec<_> = paths.iter().map(PathBuf::from).collect();
        Ok(self
            .cargo
            .select_affected_packages(&self.root, &self.env, &paths)
            .await?)
    }

    fn script(&mut self, name: &str, body: &str) -> Result<()> {
        let bin = self.base.join("cargo/bin");
        fs::create_dir_all(&bin)?;
        let path = bin.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        self.env.insert(
            "PATH".into(),
            format!("{}:{}", bin.display(), self.env["PATH"]),
        );
        Ok(())
    }
}

fn no_cancel() -> watch::Receiver<bool> {
    watch::channel(false).1
}

#[tokio::test]
async fn resolves_workspace_toolchain_and_graph() -> Result<()> {
    let s = Sandbox::new()?;
    let root =
        crate::host::discover_cargo_workspace_root(&s.root.join("crates/leaf-a/src"), false)?;
    assert_eq!(root, s.root.canonicalize()?);
    let tc = s.cargo.resolve_toolchain(&root, &s.env).await?;
    assert!(tc.cargo_path.is_file() && tc.rustc_path.is_file() && tc.sysroot.is_dir());
    assert!(!tc.host.is_empty() && !tc.commit_hash.is_empty());
    assert!(tc.clippy_path.is_some_and(|p| p.is_file()));
    let members = s.cargo.load_metadata(&root, &s.env).await?;
    assert_eq!(members.len(), 5);
    let leaf = members.iter().find(|p| p.name == "leaf-a").unwrap();
    assert_eq!(leaf.dependencies, ["build-gen", "core", "macros"]);
    assert!(leaf.features.iter().any(|f| f == "clippy-trap"));
    assert!(
        leaf.targets
            .iter()
            .any(|t| t.name == "a_quote" && t.kinds == ["test"])
    );
    Ok(())
}

#[tokio::test]
async fn affected_tracks_renamed_workspace_dependencies_and_multiple_edits() -> Result<()> {
    let s = Sandbox::new()?;
    let leaf = s.affected(&["./crates/leaf-a/src/lib.rs"]).await?;
    assert_eq!(leaf.packages, ["leaf-a"]);
    assert!(!leaf.full_workspace && leaf.fallback_reason.is_none());
    assert_eq!(leaf.reason, "affected_crates:leaf-a");
    let core = s.root.join("crates/core/src/lib.rs");
    let shared = s
        .cargo
        .select_affected_packages(&s.root, &s.env, &[core])
        .await?;
    assert_eq!(shared.packages, ["core", "leaf-a", "leaf-b"]);
    assert!(!shared.full_workspace && shared.fallback_reason.is_none());
    let both = s
        .affected(&[
            "crates/leaf-a/../leaf-b/src/deleted.rs",
            "crates/leaf-a/tests/data/reading.txt",
            "crates/leaf-a/src/lib.rs",
        ])
        .await?;
    assert_eq!(both.reason, "affected_crates:leaf-a,leaf-b");
    Ok(())
}

#[tokio::test]
async fn affected_falls_back_for_ambiguous_or_graph_changing_inputs() -> Result<()> {
    let s = Sandbox::new()?;
    fs::write(s.base.join("outside"), "not owned")?;
    std::os::unix::fs::symlink(s.base.join("outside"), s.root.join("crates/leaf-a/link"))?;
    let empty = s.affected(&[]).await?;
    assert!(empty.full_workspace && empty.packages.is_empty() && empty.fallback_reason.is_some());
    for path in [
        "Cargo.toml",
        "Cargo.lock",
        ".erythro.toml",
        ".cargo/config",
        ".cargo/config.toml",
        "crates/leaf-a/.cargo/config.local",
        "rust-toolchain",
        "rust-toolchain.toml",
        "crates/leaf-b/Cargo.toml",
        "crates/macros/src/lib.rs",
        "crates/build-gen/build.rs",
        "crates/build-gen/data/spec.txt",
        "crates/leaf-a/link",
        "shared/input.txt",
        "../outside",
    ] {
        let full = s.affected(&["crates/leaf-a/src/lib.rs", path]).await?;
        assert!(
            full.full_workspace && full.packages.is_empty() && full.target_args.is_empty(),
            "{path}: {full:?}"
        );
        assert_eq!(full.reason, "fallback_full_workspace");
        assert!(
            full.fallback_reason
                .is_some_and(|reason| !reason.is_empty())
        );
    }
    // No valid metadata exists during a half-written manifest edit.
    fs::write(s.root.join("Cargo.toml"), "[workspace")?;
    assert!(s.affected(&["Cargo.toml"]).await?.full_workspace);
    Ok(())
}

#[tokio::test]
async fn affected_l3_fallback_tests_every_member_not_only_cargo_defaults() -> Result<()> {
    let s = Sandbox::new()?;
    let manifest = s.root.join("Cargo.toml");
    let workspace = fs::read_to_string(&manifest)?.replace(
        "[workspace]",
        "[workspace]\ndefault-members = [\"crates/leaf-b\"]",
    );
    fs::write(&manifest, workspace)?;
    let mut req = s.tests();
    req.mode = TestRunMode::Affected;
    req.spec.workspace = false;
    let result = s.cargo.run_l3(req, no_cancel()).await?;
    assert!(
        result.complete && result.build_error.is_none(),
        "{:?}",
        result.log
    );
    assert_eq!(
        result.selection_reason.as_deref(),
        Some("fallback_full_workspace")
    );
    assert!(result.effective_filtered);
    assert!(result.log.command.contains("--workspace"));
    assert!(!result.log.command.contains(" -p "));
    assert_eq!(result.summary.passed, 12, "{:?}", result.log);
    Ok(())
}

#[tokio::test]
async fn metadata_and_affected_share_cache_and_revalidate_member_edges() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.env.insert("REAL_CARGO".into(), env!("CARGO").into());
    s.script(
        "cargo",
        r#"
        echo "$*" >> invocations
        exec "$REAL_CARGO" "$@"
    "#,
    )?;
    let count = || {
        fs::read_to_string(s.root.join("invocations"))
            .unwrap()
            .lines()
            .count()
    };
    let members = s.cargo.load_metadata(&s.root, &s.env).await?;
    let leaf = "crates/leaf-a/src/lib.rs";
    for _ in 0..3 {
        assert_eq!(s.affected(&[leaf]).await?.packages, ["leaf-a"]);
        assert_eq!(s.cargo.load_metadata(&s.root, &s.env).await?, members);
    }
    assert_eq!(count(), 1);
    let mut other = s.env.clone();
    other.insert("CARGO_NET_OFFLINE".into(), "true".into());
    s.cargo.load_metadata(&s.root, &other).await?;
    assert_eq!(count(), 2);
    for file in ["Cargo.lock", "Cargo.toml"] {
        let path = s.root.join(file);
        fs::write(&path, fs::read_to_string(&path)? + "\n")?;
        s.affected(&[leaf]).await?;
    }
    assert_eq!(count(), 4);

    let manifest = s.root.join("crates/leaf-b/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?
            + "\n[dev-dependencies]\nrenamed = { package = 'leaf-a', path = '../leaf-a' }\n",
    )?;
    assert_eq!(s.affected(&[leaf]).await?.packages, ["leaf-a", "leaf-b"]);
    assert_eq!(count(), 5);
    Ok(())
}

#[tokio::test]
async fn affected_l3_prunes_before_build_and_marks_partial_success() -> Result<()> {
    let s = Sandbox::new()?;
    let selection = s.affected(&["crates/leaf-a/src/lib.rs"]).await?;
    let mut req = s.tests();
    req.mode = TestRunMode::Affected;
    req.spec.packages = selection.packages;
    req.spec.workspace = selection.full_workspace;
    // The sibling must not even be built.
    fs::write(
        s.root.join("crates/leaf-b/src/lib.rs"),
        "compile_error!(\"unrelated\");",
    )?;
    let result = s.cargo.run_l3(req, no_cancel()).await?;
    assert!(
        !result.complete && result.build_error.is_none(),
        "{:?}",
        result.log
    );
    assert_eq!(result.selection_reason, Some(selection.reason));
    assert!(result.log.command.contains("-p leaf-a"));
    assert!(!result.log.command.contains("--workspace"));
    assert_eq!(result.log.command.matches(" -p ").count(), 1);
    assert_eq!(result.summary.passed, 5, "{:?}", result.log);
    assert!(
        result
            .tests
            .iter()
            .any(|case| case.name == "quotes_trimmed_reading")
    );
    Ok(())
}

#[tokio::test]
async fn barrier_tracks_data_touched_paths_and_relative_worktree_gitdir() -> Result<()> {
    let s = Sandbox::new()?;
    let root = &s.root;
    fs::create_dir(s.base.join("gitdir"))?;
    fs::write(root.join(".git"), "gitdir: ../gitdir\n")?;
    fs::write(root.join("custom.txt"), "first")?;
    let hints = [
        root.join("custom.txt"),
        "custom.txt".into(),
        "../outside".into(),
    ];
    let first = s.cargo.scan_snapshot(root, &hints, 0, None).await?;
    for ignored in ["target", ".erythro"] {
        fs::create_dir(root.join(ignored))?;
        fs::write(root.join(ignored).join("ignored.rs"), "irrelevant")?;
    }
    fs::write(s.base.join("outside"), "unrelated")?;
    fs::write(s.base.join("gitdir/index.lock"), "")?;
    let next = s
        .cargo
        .scan_snapshot(root, &hints, 1, Some(&first.content_digest))
        .await?;
    assert!(next.git_index_locked);
    assert_eq!(next.revision_id, 1);
    assert_eq!(next.file_count, first.file_count);
    let mut current = next;
    for name in [
        "custom.txt",
        "crates/leaf-a/tests/data/reading.txt",
        "crates/build-gen/data/spec.txt",
    ] {
        fs::write(root.join(name), "changed")?;
        let changed = s
            .cargo
            .scan_snapshot(
                root,
                &hints,
                current.revision_id,
                Some(&current.content_digest),
            )
            .await?;
        assert_eq!(changed.revision_id, current.revision_id + 1);
        current = changed;
    }
    Ok(())
}

#[tokio::test]
async fn first_hint_after_include_str_deletion_invalidates_the_snapshot() -> Result<()> {
    let s = Sandbox::new()?;
    let src = s.root.join("crates/core/src");
    let schema = src.join("schema.sql");
    fs::write(&schema, "SELECT 1;")?;
    fs::write(
        src.join("lib.rs"),
        r#"pub const SCHEMA: &str = include_str!("schema.sql");"#,
    )?;
    let mut check = s.check();
    check.spec.packages = vec!["core".into()];
    let before = s.cargo.scan_snapshot(&s.root, &[], 0, None).await?;
    let green = s.cargo.run_l2(check.clone(), no_cancel()).await?;
    assert_eq!(green.status, DiagnosticStatus::Ok, "{:?}", green.log);

    fs::remove_file(&schema)?;
    let deleted = s
        .cargo
        .scan_snapshot(
            &s.root,
            std::slice::from_ref(&schema),
            before.revision_id,
            Some(&before.content_digest),
        )
        .await?;
    assert_ne!(deleted.content_digest, before.content_digest);
    assert_eq!(deleted.revision_id, before.revision_id + 1);
    let failed = s.cargo.run_l2(check, no_cancel()).await?;
    assert_eq!(failed.status, DiagnosticStatus::Failed, "{:?}", failed.log);
    assert!(
        failed
            .diagnostics
            .iter()
            .any(|d| d.message.contains("schema.sql"))
    );

    std::os::unix::fs::symlink(&src, s.root.join("alias"))?;
    std::os::unix::fs::symlink(&s.base, s.root.join("outside"))?;
    let hints = ["alias/schema.sql".into(), "outside/schema.sql".into()];
    let same = s
        .cargo
        .scan_snapshot(
            &s.root,
            &hints,
            deleted.revision_id,
            Some(&deleted.content_digest),
        )
        .await?;
    assert_eq!(same, deleted);
    fs::write(schema, "")?;
    let restored = s
        .cargo
        .scan_snapshot(
            &s.root,
            &hints,
            deleted.revision_id,
            Some(&deleted.content_digest),
        )
        .await?;
    assert_ne!(restored.content_digest, deleted.content_digest);
    Ok(())
}

#[tokio::test]
async fn locked_check_and_clippy_do_not_substitute_for_one_another() -> Result<()> {
    let s = Sandbox::new()?;
    let mut req = s.check();
    let dir = s.cargo.config.lanes_root.join(req.lane.dir_name());
    let baseline = s.cargo.run_l2(req.clone(), no_cancel()).await?;
    assert_eq!(baseline.status, DiagnosticStatus::Ok, "{:?}", baseline.log);
    assert!(baseline.log.command.contains("--locked"));
    assert!(dir.join(".erythro-lease").is_file() && dir.join("debug").is_dir());
    assert!(!s.root.join("target").exists());
    assert!(!s.base.join("wrong-target").exists() && !s.base.join("wrong-build").exists());

    req.spec.packages.push("leaf-a".into());
    req.spec.features.push("clippy-trap".into());
    req.spec.command = CheckCommand::Clippy;
    let clippy = s.cargo.run_l2(req.clone(), no_cancel()).await?;
    assert_eq!(clippy.status, DiagnosticStatus::Ok, "{:?}", clippy.log);
    req.spec.command = CheckCommand::Check;
    let check = s.cargo.run_l2(req.clone(), no_cancel()).await?;
    assert_eq!(check.status, DiagnosticStatus::Failed);
    assert!(
        check
            .diagnostics
            .iter()
            .any(|d| d.message.contains("clippy-trap"))
    );

    req.spec.features = vec!["dev-trap".into()];
    req.spec.target_kinds = TargetKindScope::AllTargets;
    let all = s.cargo.run_l2(req.clone(), no_cancel()).await?;
    assert_eq!(all.status, DiagnosticStatus::Ok, "{:?}", all.log);
    req.spec.target_kinds = TargetKindScope::Lib;
    let lib = s.cargo.run_l2(req, no_cancel()).await?;
    assert_eq!(lib.status, DiagnosticStatus::Failed);
    assert!(
        lib.diagnostics
            .iter()
            .any(|d| d.code.as_deref() == Some("E0425"))
    );
    Ok(())
}

#[tokio::test]
async fn deny_warnings_fails_l2_with_compiler_diagnostics_and_keeps_client_flags() -> Result<()> {
    let s = Sandbox::new()?;
    fs::write(
        s.root.join("crates/core/src/lib.rs"),
        r#"
        #[cfg(not(from_client))]
        compile_error!("client flags were lost");
        pub fn identity(n: u32) -> u32 {
            let unused = 1;
            n + 0
        }
        "#,
    )?;
    for (command, lint) in [
        (CheckCommand::Clippy, "clippy::identity_op"),
        (CheckCommand::Check, "unused_variables"),
    ] {
        let mut req = s.check();
        req.spec.command = command;
        req.spec.packages = vec!["core".into()];
        req.env.insert(
            "RUSTFLAGS".into(),
            "--cfg from_client --check-cfg=cfg(from_client)".into(),
        );
        let permissive = s.cargo.run_l2(req.clone(), no_cancel()).await?;
        assert_eq!(
            permissive.status,
            DiagnosticStatus::Ok,
            "{:?}",
            permissive.log
        );
        assert!(
            permissive.diagnostics.iter().any(|d| {
                d.severity == DiagnosticSeverity::Warning && d.code.as_deref() == Some(lint)
            }),
            "{:?}",
            permissive.diagnostics
        );

        req.spec.compiler_flags.push("-Dwarnings".into());
        let strict = s.cargo.run_l2(req, no_cancel()).await?;
        assert_eq!(strict.status, DiagnosticStatus::Failed, "{:?}", strict.log);
        assert!(strict.build_error.is_none());
        assert_ne!(strict.log.exit_code, Some(0));
        assert_eq!(
            strict.log.command.ends_with(" -- -D warnings"),
            command == CheckCommand::Clippy
        );
        assert!(
            strict.diagnostics.iter().any(|d| {
                d.severity == DiagnosticSeverity::Error && d.code.as_deref() == Some(lint)
            }),
            "{:?}",
            strict.diagnostics
        );
        assert!(
            !strict
                .diagnostics
                .iter()
                .any(|d| d.message.contains("client flags were lost"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn deny_warnings_extends_encoded_flags_or_clippy_arguments_once() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script(
        "cargo",
        r#"
        printf '%s\n' "$CARGO_ENCODED_RUSTFLAGS" "$RUSTFLAGS"
        echo '{"reason":"build-finished","success":true}'
    "#,
    )?;
    let mut req = s.check();
    req.env
        .insert("CARGO_ENCODED_RUSTFLAGS".into(), "--cfg\x1fclient".into());
    req.env.insert("RUSTFLAGS".into(), "--cfg shadowed".into());
    req.spec.compiler_flags.push("-Dwarnings".into());
    let check = s.cargo.run_l2(req.clone(), no_cancel()).await?;
    assert!(
        check
            .log
            .stdout_tail
            .starts_with("--cfg\x1fclient\x1f-D\x1fwarnings\n")
    );
    req.spec.command = CheckCommand::Clippy;
    req.spec.extra_args = vec!["-W".into(), "clippy::pedantic".into()];
    let clippy = s.cargo.run_l2(req, no_cancel()).await?;
    assert!(
        clippy
            .log
            .stdout_tail
            .starts_with("--cfg\x1fclient\n--cfg shadowed\n")
    );
    assert!(
        clippy
            .log
            .command
            .ends_with(" -- -W clippy::pedantic -D warnings")
    );
    Ok(())
}

#[tokio::test]
async fn exact_l2_flags_override_client_paths_and_keep_bounded_tails() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script(
        "cargo",
        r#"
        test "$CARGO_TARGET_DIR" = "$EXPECTED" || exit 20
        test "$CARGO_BUILD_BUILD_DIR" = "$EXPECTED" || exit 21
        test "$RUSTFLAGS" = "-C debuginfo=1" || exit 22
        test -z "$CARGO_ENCODED_RUSTFLAGS" || exit 23
        printf '%20000s\n' x
        printf '%20000s\n' x >&2
        printf '%s\n' "$@"
        echo '{"reason":"build-finished","success":true}'
    "#,
    )?;
    let mut req = s.check();
    let dir = s.cargo.config.lanes_root.join(req.lane.dir_name());
    req.env.insert("EXPECTED".into(), dir.display().to_string());
    req.env
        .insert("CARGO_ENCODED_RUSTFLAGS".into(), "old-flags".into());
    req.spec.command = CheckCommand::Clippy;
    req.spec.target_kinds = TargetKindScope::Bins;
    req.spec.target_triple = Some("aarch64-unknown-linux-gnu".into());
    req.spec.profile = Some("release".into());
    req.spec.features = vec!["a".into(), "b".into()];
    req.spec.no_default_features = true;
    req.spec.lockfile_mode = LockfileMode::Frozen;
    req.spec.compiler_flags = vec!["-C".into(), "debuginfo=1".into()];
    req.spec.extra_args = vec!["-D".into(), "warnings".into()];
    let result = s.cargo.run_l2(req, no_cancel()).await?;
    assert_eq!(result.status, DiagnosticStatus::Ok, "{:?}", result.log);
    assert_eq!(result.log.stdout_tail.len(), 16 * 1024);
    assert_eq!(result.log.stderr_tail.len(), 16 * 1024);
    let args: Vec<_> = result.log.stdout_tail.lines().skip(1).collect();
    assert_eq!(
        args,
        [
            "clippy",
            "--message-format=json",
            "--manifest-path",
            s.root.join("Cargo.toml").to_str().unwrap(),
            "--jobs",
            "2",
            "--frozen",
            "--workspace",
            "--bins",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--profile",
            "release",
            "--features",
            "a,b",
            "--no-default-features",
            "--",
            "-D",
            "warnings",
            r#"{"reason":"build-finished","success":true}"#
        ]
    );
    Ok(())
}

#[tokio::test]
async fn l2_rejects_exit_zero_without_a_successful_finish() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("cargo", r#"printf '%s' "$STREAM""#)?;
    for stream in [
        "",
        r#"{"reason":"compiler-artifact"}"#,
        r#"{"reason":"build-finished","success":"#,
        r#"{"reason":"build-finished","success":false}"#,
    ] {
        let mut req = s.check();
        req.env.insert("STREAM".into(), stream.into());
        let result = s.cargo.run_l2(req, no_cancel()).await?;
        assert_eq!(result.status, DiagnosticStatus::BuildError, "{stream:?}");
        assert_eq!(result.log.stdout_tail, stream);
        let error = result.build_error.unwrap();
        assert_eq!(error.exit_code, Some(0));
        assert!(error.message.contains("build-finished { success: true }"));
    }
    Ok(())
}

#[tokio::test]
async fn build_script_and_stale_lock_are_not_green() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.env.insert("ERYTHRO_BUILD_MODE".into(), "fail".into());
    let check = s.cargo.run_l2(s.check(), no_cancel()).await?;
    assert_eq!(check.status, DiagnosticStatus::BuildError);
    assert!(
        check
            .build_error
            .unwrap()
            .stderr_tail
            .unwrap()
            .contains("ERYTHRO_BUILD_MODE=fail")
    );
    let mut req = s.tests();
    req.mode = TestRunMode::Filter;
    req.filter = Some("quotes_trimmed".into());
    let test = s.cargo.run_l3(req, no_cancel()).await?;
    assert!(!test.complete && !test.no_matches);
    assert!(test.build_error.is_some() && test.tests.is_empty());
    if std::env::split_paths(&s.env["PATH"]).any(|dir| dir.join("cargo-nextest").is_file()) {
        assert_eq!(
            test.backend, "cargo-nextest",
            "a failed build must not be retried"
        );
        assert!(test.fallback_reason.is_none());
    }

    s.env.remove("ERYTHRO_BUILD_MODE");
    let lock = s.root.join("Cargo.lock");
    let before = fs::read(&lock)?;
    let manifest = s.root.join("crates/core/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?.replace("0.1.0", "0.1.1"),
    )?;
    let stale = s.cargo.run_l2(s.check(), no_cancel()).await?;
    assert_eq!(
        stale.status,
        DiagnosticStatus::LockfileOutOfDate,
        "{:?}",
        stale.log
    );
    assert_eq!(before, fs::read(lock)?);
    Ok(())
}

async fn check_filters(s: &Sandbox, runner: &str) -> Result<()> {
    let mut req = s.tests();
    req.mode = TestRunMode::Filter;
    req.filter = Some("quotes_trimemd".into());
    let missing = s.cargo.run_l3(req.clone(), no_cancel()).await?;
    assert_eq!(missing.backend, runner, "{:?}", missing.log);
    assert!(missing.build_error.is_none(), "{:?}", missing.log);
    assert!(missing.no_matches && !missing.complete, "{:?}", missing.log);
    assert_eq!(missing.summary.passed, 0);
    assert!(missing.tests.is_empty());

    req.filter = Some("quotes_trimmed".into());
    let filtered = s.cargo.run_l3(req, no_cancel()).await?;
    assert_eq!(filtered.backend, runner, "{:?}", filtered.log);
    assert!(
        filtered.complete && !filtered.no_matches,
        "{:?}",
        filtered.log
    );
    assert_eq!(filtered.summary.passed, 1, "{:?}", filtered.log);
    assert_eq!(filtered.tests[0].name, "quotes_trimmed_reading");
    assert!(!filtered.tests[0].binary_id.is_empty());
    Ok(())
}

#[tokio::test]
async fn real_l3_filters_with_nextest_and_cargo_test() -> Result<()> {
    let mut s = Sandbox::new()?;
    if std::env::split_paths(&s.env["PATH"]).any(|dir| dir.join("cargo-nextest").is_file()) {
        check_filters(&s, "cargo-nextest").await?;
    }
    s.script(
        "cargo-nextest",
        "echo 'error: unsupported libtest-json' >&2; exit 2",
    )?;
    check_filters(&s, "cargo-test").await
}

#[tokio::test]
async fn filter_then_workspace_with_doctests() -> Result<()> {
    let s = Sandbox::new()?;
    let mut req = s.tests();
    req.include_doctests = true;
    // Workspace mode accepts an explicit filter too.
    req.filter = Some("MissingInvoice".into());
    let missing = s.cargo.run_l3(req.clone(), no_cancel()).await?;
    assert!(missing.no_matches && !missing.complete, "{:?}", missing.log);
    assert_eq!(missing.summary.doc_count, Some(0));

    // Only a doctest matches this filter.
    req.filter = Some("Invoice".into());
    let docs = s.cargo.run_l3(req.clone(), no_cancel()).await?;
    assert!(docs.complete && !docs.no_matches, "{:?}", docs.log);
    assert!(docs.effective_filtered);
    assert_eq!(docs.summary.passed, 1, "{:?}", docs.log);
    assert_eq!(docs.summary.doc_count, Some(1));
    assert!(docs.tests[0].binary_id.starts_with("doctest:"));

    req.filter = None;
    let result = s.cargo.run_l3(req, no_cancel()).await?;
    assert!(result.complete && !result.no_matches, "{:?}", result.log);
    assert!(!result.effective_filtered);
    assert_eq!(result.summary.passed, 16, "{:?}", result.log);
    assert_eq!(result.summary.doc_count, Some(4));
    assert_eq!(
        result
            .tests
            .iter()
            .filter(|t| t.binary_id.starts_with("doctest:"))
            .count(),
        4
    );
    assert_eq!(result.log.command.matches("--doc").count(), 1);
    assert!(result.log.stdout_tail.len() <= 16384 && result.log.stderr_tail.len() <= 16384);
    Ok(())
}

#[tokio::test]
async fn workspace_request_selectors_independently_mark_the_run_filtered() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("cargo", "exit 0")?;
    for (packages, targets, extra) in [
        (vec!["core".into()], vec![], vec![]),
        (vec![], vec!["--lib".into()], vec![]),
        (vec![], vec![], vec!["--ignored".into()]),
    ] {
        let mut req = s.tests();
        req.spec.packages = packages;
        req.spec.target_args = targets;
        req.spec.extra_args = extra;
        let result = s.cargo.run_l3(req, no_cancel()).await?;
        assert!(result.effective_filtered, "{:?}", result.log);
    }
    Ok(())
}

#[tokio::test]
async fn empty_unfiltered_suite_is_complete() -> Result<()> {
    let s = Sandbox::new()?;
    let mut req = s.tests();
    req.mode = TestRunMode::Crate;
    req.spec.packages = vec!["macros".into()];
    let result = s.cargo.run_l3(req.clone(), no_cancel()).await?;
    assert!(result.tests.is_empty());
    assert!(result.complete && !result.no_matches, "{:?}", result.log);
    assert_eq!(result.summary.doc_count, None);

    req.include_doctests = true;
    let result = s.cargo.run_l3(req, no_cancel()).await?;
    assert!(result.tests.is_empty());
    assert!(result.complete && !result.no_matches, "{:?}", result.log);
    assert!(result.log.command.contains("--doc"));
    assert_eq!(result.summary.doc_count, Some(0));
    Ok(())
}

#[tokio::test]
async fn skipped_or_failed_doctest_build_has_no_count() -> Result<()> {
    for (script, ran_docs) in [
        ("exit 101", false),
        (r#"case " $* " in *" --doc "*) exit 101 ;; esac"#, true),
    ] {
        let mut s = Sandbox::new()?;
        s.script("cargo", script)?;
        let mut req = s.tests();
        req.include_doctests = true;
        let result = s.cargo.run_l3(req, no_cancel()).await?;
        assert!(result.build_error.is_some(), "{:?}", result.log);
        assert_eq!(result.log.command.contains("--doc"), ran_docs);
        assert_eq!(result.summary.doc_count, None);
    }
    Ok(())
}

#[tokio::test]
async fn doctest_only_run_counts_failed_cases_unless_interrupted() -> Result<()> {
    for (finish, count) in [("exit 101", Some(1)), ("kill -KILL $$", None)] {
        let mut s = Sandbox::new()?;
        s.script(
            "cargo",
            &format!("echo 'running 1 test'; echo 'test doc ... FAILED'; {finish}"),
        )?;
        let mut req = s.tests();
        req.spec.command = CheckCommand::Doctest;
        req.include_doctests = true;
        let result = s.cargo.run_l3(req, no_cancel()).await?;
        assert_eq!(result.summary.failed, 1, "{:?}", result.log);
        assert_eq!(result.summary.doc_count, count, "{:?}", result.log);
    }
    Ok(())
}

#[tokio::test]
async fn rejected_nextest_format_falls_back_without_double_doctests() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script(
        "cargo-nextest",
        "echo 'error: invalid value libtest-json for --message-format' >&2\nexit 2",
    )?;
    let mut req = s.tests();
    req.mode = TestRunMode::Crate;
    req.spec.packages = vec!["leaf-a".into()];
    req.spec.features = vec!["extra".into()];
    req.include_doctests = true;
    let result = s.cargo.run_l3(req, no_cancel()).await?;
    assert_eq!(result.backend, "cargo-test");
    assert!(result.fallback_reason.unwrap().contains("libtest-json"));
    assert_eq!(result.summary.passed, 7, "{:?}", result.log);
    assert_eq!(result.summary.doc_count, Some(1));
    Ok(())
}

#[tokio::test]
async fn real_test_failure_is_not_a_build_error_or_a_reason_to_retry() -> Result<()> {
    let s = Sandbox::new()?;
    let source = s.root.join("crates/leaf-a/tests/a_quote.rs");
    let text = fs::read_to_string(&source)?.replace("Some(20)", "Some(21)");
    fs::write(
        &source,
        format!("{text}\n#[test]\n#[ignore]\nfn skipped() {{}}\n"),
    )?;
    let mut req = s.tests();
    req.mode = TestRunMode::Crate;
    req.spec.packages = vec!["leaf-a".into()];
    let result = s.cargo.run_l3(req.clone(), no_cancel()).await?;
    assert_eq!(result.summary.failed, 1, "{:?}", result.log);
    assert_eq!(result.summary.skipped, 1);
    assert!(result.build_error.is_none());
    assert_ne!(result.log.exit_code, Some(0));
    let case = result
        .tests
        .iter()
        .find(|t| t.status == TestOutcome::Failed)
        .unwrap();
    assert_eq!(case.name, "quotes_trimmed_reading");
    assert!(case.failure_tail.as_ref().unwrap().contains("Some(21)"));

    req.filter = Some("skipped".into());
    let ignored = s.cargo.run_l3(req, no_cancel()).await?;
    assert_eq!(ignored.summary.skipped, 1, "{:?}", ignored.log);
    assert_eq!(ignored.summary.passed, 0);
    assert!(ignored.complete && !ignored.no_matches);
    Ok(())
}

#[tokio::test]
async fn lane_gc_counts_hardlinks_once_honors_active_and_then_ttl() -> Result<()> {
    let mut s = Sandbox::new()?;
    let root = &s.cargo.config.lanes_root;
    let active = s.lane(LanePurpose::L2CheckClippy);
    let mut oldest = active.clone();
    oldest.toolchain_id = "older".into();
    let newest = s.lane(LanePurpose::L3Test);
    for (lane, age) in [(&active, 30), (&oldest, 20), (&newest, 10)] {
        let dir = root.join(lane.dir_name());
        fs::create_dir_all(&dir)?;
        fs::File::create(dir.join(".erythro-lease"))?
            .set_modified(SystemTime::now() - Duration::from_secs(age))?;
        fs::File::create(dir.join("data"))?.set_len(1024 * 1024)?;
        fs::hard_link(dir.join("data"), dir.join("copy"))?;
        assert_eq!(s.cargo.lane_disk_mb(lane).await, 1);
    }
    fs::create_dir(root.join("unrelated"))?;
    s.cargo.config.max_disk_mb = 2;
    s.cargo.gc_lanes(std::slice::from_ref(&active)).await?;
    assert!(root.join(active.dir_name()).exists() && root.join(newest.dir_name()).exists());
    assert!(!root.join(oldest.dir_name()).exists());
    s.cargo.config.lane_idle_ttl_secs = 0;
    s.cargo.gc_lanes(&[]).await?;
    assert!(!root.join(active.dir_name()).exists() && !root.join(newest.dir_name()).exists());
    assert!(root.join("unrelated").exists());
    Ok(())
}

#[cfg(target_os = "linux")]
fn process_exited(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.starts_with(" Z ")),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(not(target_os = "linux"))]
fn process_exited(pid: u32) -> bool {
    // SAFETY: signal zero checks for the descendant without sending a signal.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[tokio::test]
async fn cancellation_kills_term_resistant_descendant_and_lease_protects_running_job() -> Result<()>
{
    let mut s = Sandbox::new()?;
    s.script(
        "cargo",
        r#"
        trap '' TERM
        sh -c 'echo $$ > child.pid; exec sleep 30' &
        wait
    "#,
    )?;
    s.cargo.config.lane_idle_ttl_secs = 0;
    let req = s.check();
    let dir = s.cargo.config.lanes_root.join(req.lane.dir_name());
    let (tx, rx) = watch::channel(false);
    let stop = async {
        let pid = loop {
            if let Ok(text) = fs::read_to_string(s.root.join("child.pid"))
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                break pid;
            }
            sleep(Duration::from_millis(5)).await;
        };
        s.cargo.gc_lanes(&[]).await.unwrap();
        assert!(dir.is_dir());
        tx.send(true).unwrap();
        pid
    };
    let (result, pid) = timeout(Duration::from_secs(5), async {
        tokio::join!(s.cargo.run_l2(req, rx), stop)
    })
    .await?;
    assert!(matches!(result, Err(BackendError::Cancelled)));
    timeout(Duration::from_secs(2), async {
        while !process_exited(pid) {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await?;
    s.cargo.gc_lanes(&[]).await?;
    assert!(!dir.exists());
    Ok(())
}

#[tokio::test]
async fn l3_deadline_is_enforced_even_without_cancel_sender() -> Result<()> {
    let mut s = Sandbox::new()?;
    s.script("cargo", "exec sleep 30")?;
    let mut req = s.tests();
    req.timeout_ms = Some(50);
    let result = timeout(Duration::from_secs(3), s.cargo.run_l3(req, no_cancel())).await?;
    assert!(matches!(result, Err(BackendError::TimedOut(50))));
    Ok(())
}

#[tokio::test]
async fn supplemental_doctests_skip_bin_only_packages_without_failing() -> Result<()> {
    let s = Sandbox::new()?;
    let bin_root = s.root.join("bin-only-pkg");
    fs::create_dir_all(bin_root.join("src"))?;
    fs::write(
        bin_root.join("Cargo.toml"),
        "[workspace]\n\n[package]\nname = \"bin-only-pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    fs::write(
        bin_root.join("src/main.rs"),
        "fn main() {}\n#[test]\nfn bin_unit_works() { assert_eq!(2 + 2, 4); }\n",
    )?;
    let mut req = s.tests();
    req.root = bin_root.clone();
    req.spec.cwd = bin_root.clone();
    req.spec.manifest_path = bin_root.join("Cargo.toml");
    req.spec.lockfile_mode = LockfileMode::Unlocked;
    req.include_doctests = true;
    let result = s.cargo.run_l3(req, no_cancel()).await?;
    assert!(result.build_error.is_none(), "{:?}", result.log);
    assert!(result.complete && !result.no_matches, "{:?}", result.log);
    assert_eq!(result.summary.passed, 1, "{:?}", result.log);
    assert_eq!(result.summary.doc_count, None);
    assert!(!result.log.command.contains("--doc"), "{:?}", result.log);
    Ok(())
}

mod hooks;
mod targets;
mod verification;
