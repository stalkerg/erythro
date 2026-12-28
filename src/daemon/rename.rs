//! Validate a semantic edit plan in memory before staging any replacements.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backends::CargoBackend;
use crate::protocol::{ContextRenameResponse, TextEditItem};
use anyhow::{Context, Result, ensure};
use tokio::task::spawn_blocking;

use crate::daemon::workspace::Workspace;

static TEMP_PREFIX: LazyLock<String> =
    LazyLock::new(|| format!(".erythro-rename-{}-", std::process::id()));

pub(super) fn is_staging_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(TEMP_PREFIX.as_str()) && name.ends_with(".tmp"))
}

pub(super) async fn apply(
    tree: &Workspace,
    cargo: &dyn CargoBackend,
    plan: ContextRenameResponse,
) -> Result<ContextRenameResponse> {
    let root = tree.root.clone();
    let (mut plan, files) = spawn_blocking(move || -> Result<_> {
        let files = prepare(&root, &plan.edits)?;
        Ok((plan, files))
    })
    .await??;
    // A semantic query can take long enough for the editor to change the
    // source. Never apply positions from an older workspace revision.
    ensure!(
        tree.scan(cargo, &[]).await?.revision_id == plan.revision_id,
        "workspace changed during rename; request a new plan"
    );
    let (touched, outcome) = spawn_blocking(move || {
        let mut touched = Vec::new();
        let outcome = publish(files, &mut touched);
        (touched, outcome)
    })
    .await?;
    // Replacement is atomic per file. Even if a later rename fails, notify
    // the workspace of every file already replaced.
    if !touched.is_empty() {
        plan.revision_id = tree.scan_touched(cargo, &touched).await?.0.revision_id;
    }
    outcome?;
    plan.files_changed = touched.len();
    plan.applied = true;
    Ok(plan)
}

fn prepare(root: &Path, edits: &[TextEditItem]) -> Result<Vec<Replacement>> {
    let mut by_name = BTreeMap::<&str, Vec<_>>::new();
    for edit in edits {
        by_name.entry(&edit.file).or_default().push(edit);
    }
    // Resolve each spelling once, then validate aliases as a single file.
    let mut by_path = BTreeMap::<PathBuf, Vec<_>>::new();
    for (name, edits) in by_name {
        let path = Path::new(name);
        ensure!(
            !path.components().any(|part| part == Component::ParentDir),
            "rename path traversal: {name}"
        );
        let path = root
            .join(path)
            .canonicalize()
            .with_context(|| format!("cannot resolve rename target: {name}"))?;
        ensure!(path.starts_with(root), "rename outside workspace: {name}");
        by_path.entry(path).or_default().extend(edits);
    }
    by_path
        .into_iter()
        .map(|(path, edits)| {
            let meta = fs::metadata(&path)?;
            ensure!(meta.is_file(), "not a regular file: {}", path.display());
            let mut text = fs::read_to_string(&path)?;
            let original = blake3::hash(text.as_bytes());
            edit_text(&mut text, edits)?;
            Ok(Replacement {
                path,
                original,
                text,
                permissions: meta.permissions(),
                temp: None,
            })
        })
        .collect()
}

fn edit_text(text: &mut String, mut edits: Vec<&TextEditItem>) -> Result<()> {
    // erythro-lsp normalizes one-based columns to Unicode scalars rather
    // than bytes or UTF-16 units. Allow the position just past the last
    // character, but never point into a CRLF pair or spill into another line.
    let starts: Vec<_> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let offset = |line: u32, col: u32| -> Option<usize> {
        let index = line.checked_sub(1)? as usize;
        let start = *starts.get(index)?;
        let line = match starts.get(index + 1) {
            Some(next) => {
                let line = &text[start..next - 1];
                line.strip_suffix('\r').unwrap_or(line)
            }
            None => &text[start..],
        };
        let byte = line
            .char_indices()
            .map(|(i, _)| i)
            .chain([line.len()])
            .nth(col.checked_sub(1)? as usize)?;
        Some(start + byte)
    };
    edits.sort_by_key(|e| (e.line_start, e.col_start, e.line_end, e.col_end));
    let mut ranges = Vec::with_capacity(edits.len());
    let mut previous_end = 0;
    for e in edits {
        let start = offset(e.line_start, e.col_start).with_context(|| {
            format!(
                "invalid rename position {}:{}:{}",
                e.file, e.line_start, e.col_start
            )
        })?;
        let end = offset(e.line_end, e.col_end).with_context(|| {
            format!(
                "invalid rename position {}:{}:{}",
                e.file, e.line_end, e.col_end
            )
        })?;
        ensure!(start <= end, "reversed rename range in {}", e.file);
        ensure!(
            start >= previous_end,
            "overlapping rename edits in {}",
            e.file
        );
        previous_end = end;
        ranges.push((start..end, &e.new_text));
    }
    for (range, replacement) in ranges.into_iter().rev() {
        text.replace_range(range, replacement);
    }
    Ok(())
}

struct Replacement {
    path: PathBuf,
    original: blake3::Hash,
    text: String,
    permissions: fs::Permissions,
    temp: Option<PathBuf>,
}

impl Drop for Replacement {
    fn drop(&mut self) {
        if let Some(temp) = &self.temp {
            let _ = fs::remove_file(temp);
        }
    }
}

fn publish(mut files: Vec<Replacement>, touched: &mut Vec<PathBuf>) -> Result<()> {
    // Stage every file first, so e.g. a write failure leaves all originals intact.
    for file in &mut files {
        ensure!(
            file.path.canonicalize()? == file.path,
            "rename target changed"
        );
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let temp = file
            .path
            .with_file_name(format!("{}{nonce}.tmp", *TEMP_PREFIX));
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        file.temp = Some(temp);
        out.write_all(file.text.as_bytes())?;
        out.set_permissions(file.permissions.clone())?;
        out.sync_all()?;
    }
    for file in &files {
        ensure!(
            file.path.canonicalize()? == file.path
                && blake3::hash(&fs::read(&file.path)?) == file.original,
            "rename target changed: {}",
            file.path.display()
        );
    }
    for mut file in files {
        fs::rename(file.temp.as_ref().unwrap(), &file.path)?;
        file.temp = None;
        touched.push(file.path.clone());
    }
    Ok(())
}
