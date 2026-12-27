use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use erythro_protocol::ToolchainIdentity;

pub struct Temp(pub PathBuf);

impl Temp {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let home_tmp = PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp");
        let parent = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .filter(|dir| dir.starts_with(&home_tmp))
            .unwrap_or(home_tmp);
        fs::create_dir_all(&parent).unwrap();
        let base = parent.join(format!(
            "erythro-docs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&base).unwrap();
        Self(base.canonicalize().unwrap())
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn toolchain() -> ToolchainIdentity {
    let run = |args: &[&str]| {
        let out = Command::new("rustc")
            .env("RUSTUP_AUTO_INSTALL", "0")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let version = run(&["-vV"]);
    let field = |key| {
        version
            .lines()
            .find_map(|s| s.strip_prefix(key))
            .unwrap()
            .to_owned()
    };
    ToolchainIdentity {
        rustc_path: "rustc".into(),
        cargo_path: env!("CARGO").into(),
        clippy_path: None,
        rust_analyzer_path: None,
        nextest_path: None,
        host: field("host: "),
        commit_hash: field("commit-hash: "),
        rustc_version: version.lines().next().unwrap().into(),
        sysroot: run(&["--print", "sysroot"]).trim_end().into(),
    }
}
