//! `erythro` — local Rust verification and code-intelligence daemon, CLI, and MCP server.

mod backends;
mod cli;
mod daemon;
mod host;
mod launch;
mod protocol;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::entry()
}

#[cfg(test)]
mod architecture_tests {
    use std::path::Path;
    use walkdir::WalkDir;

    fn scan_dir(dir: &Path, forbidden: &[&str]) {
        for entry in WalkDir::new(dir).into_iter().filter_map(Result::ok) {
            let path = entry.path();
            if !entry.file_type().is_file() || path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(path).unwrap();
            for (idx, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                for pat in forbidden {
                    assert!(
                        !trimmed.contains(pat),
                        "architectural boundary violation in {}:{}: found `{pat}` in `{trimmed}`",
                        path.display(),
                        idx + 1,
                    );
                }
            }
        }
    }

    #[test]
    fn internal_module_layering_is_enforced() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        scan_dir(
            &src.join("protocol"),
            &[
                "crate::backends",
                "crate::cli",
                "crate::daemon",
                "crate::launch",
            ],
        );
        scan_dir(&src.join("daemon"), &["crate::cli", "crate::launch"]);
        scan_dir(
            &src.join("cli"),
            &[
                "crate::daemon",
                "crate::launch::cargo",
                "crate::launch::lsp",
                "crate::launch::docs",
            ],
        );
        scan_dir(
            &src.join("launch/cargo"),
            &[
                "crate::cli",
                "crate::daemon",
                "crate::launch::lsp",
                "crate::launch::docs",
            ],
        );
        scan_dir(
            &src.join("launch/lsp"),
            &[
                "crate::cli",
                "crate::daemon",
                "crate::launch::cargo",
                "crate::launch::docs",
            ],
        );
        scan_dir(
            &src.join("launch/docs"),
            &[
                "crate::cli",
                "crate::daemon",
                "crate::launch::cargo",
                "crate::launch::lsp",
            ],
        );
    }
}
