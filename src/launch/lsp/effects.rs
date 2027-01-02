//! Bounded, workspace-only effect navigation. Never a test-cache input.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::backends::{BackendError, DocumentGuard};
use crate::protocol::{
    EffectCompleteness as Flag, EffectSource, EffectTag as Tag, EffectsInspectResponse,
    SemanticState,
};
use serde::Deserialize;

use crate::launch::lsp::source::{Document, Documents, Item, LspPosition, Point, tokens};
use crate::launch::lsp::{LspWorker, mapping, uri::display_path};

const MAX_DEPTH: usize = 4;
const MAX_ITEMS: usize = 20;
const MAX_CALLS: usize = 100;
const MAX_SOURCES: usize = 24;

// Match paths on segment boundaries. A trailing '(' requires a call, '!' a
// macro, '::' a namespace, and '*' a type-name prefix (e.g. AtomicUsize).
const RULES: &[(Tag, &[&str])] = &[
    (
        Tag::Fs,
        &[
            "std::fs",
            "tokio::fs",
            "File::open(",
            "File::create(",
            "OpenOptions",
            "read_to_string(",
            "write(",
            "remove_file(",
            "create_dir(",
            "create_dir_all(",
            "TempDir",
        ],
    ),
    (
        Tag::Net,
        &[
            "std::net",
            "tokio::net",
            "TcpStream",
            "TcpListener",
            "UdpSocket",
            "reqwest::",
            "hyper::",
            "axum::",
            "sqlx::",
            "libsql::",
            "redis::",
        ],
    ),
    (
        Tag::Env,
        &[
            "env!",
            "option_env!",
            "std::env::var(",
            "std::env::vars(",
            "std::env::set_var(",
            "std::env::current_dir(",
            "std::env::args(",
        ],
    ),
    (
        Tag::Clock,
        &[
            "SystemTime::now(",
            "Instant::now(",
            "tokio::time::sleep(",
            "std::thread::sleep(",
            "chrono::",
            "jiff::",
        ],
    ),
    (
        Tag::Process,
        &[
            "std::process::Command",
            "tokio::process::Command",
            "std::process::exit(",
            "libc::kill(",
        ],
    ),
    (Tag::Ffi, &["libc::"]),
    (
        Tag::GlobalState,
        &[
            "OnceLock",
            "LazyLock",
            "thread_local!",
            "Atomic*",
            "core::sync::atomic",
            "std::sync::once_lock",
            "std::sync::lazy_lock",
        ],
    ),
    (Tag::Rand, &["rand::", "getrandom", "RandomState"]),
    (
        Tag::Spawn,
        &["std::thread::spawn(", "tokio::spawn(", "spawn_blocking("],
    ),
    (
        Tag::Stdio,
        &[
            "println!",
            "eprintln!",
            "print!",
            "eprint!",
            "std::io::stdin(",
            "std::io::stdout(",
            "std::io::stderr(",
        ],
    ),
];

// Scan arguments even for known macros: format!("{}", load()) still calls load.
fn known_macro(path: &str) -> bool {
    let name = match path.split_once("::") {
        Some(("tracing" | "log", _)) => return true,
        Some(("std" | "core" | "alloc", name)) => name,
        Some(_) => return false,
        None => path,
    };
    matches!(
        name,
        "format"
            | "format_args"
            | "vec"
            | "matches"
            | "assert"
            | "assert_eq"
            | "assert_ne"
            | "debug_assert"
            | "debug_assert_eq"
            | "debug_assert_ne"
            | "unreachable"
            | "unimplemented"
            | "todo"
            | "panic"
            | "cfg"
            | "stringify"
            | "concat"
            | "include_str"
            | "include_bytes"
            | "line"
            | "column"
            | "file"
            | "module_path"
            | "env"
            | "option_env"
            | "eprintln"
            | "println"
            | "print"
            | "eprint"
            | "dbg"
            | "write"
            | "writeln"
    )
}

fn matches_path(path: &str, next: &str, rule: &str) -> bool {
    if rule.ends_with("::") {
        return path.starts_with(rule);
    }
    if let Some(prefix) = rule.strip_suffix('*') {
        return path.split("::").any(|part| part.starts_with(prefix));
    }
    if rule.ends_with(['(', '!']) {
        let (name, marker) = rule.split_at(rule.len() - 1);
        return next == marker
            && (name != "write" || path == "write" || path.ends_with("fs::write"))
            && path
                .strip_suffix(name)
                .is_some_and(|p| p.is_empty() || p.ends_with("::"));
    }
    path.strip_prefix(rule)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with("::"))
        || (rule.starts_with(char::is_uppercase) && path.split("::").any(|segment| segment == rule))
}

#[derive(Default)]
struct Footprint {
    tags: BTreeSet<Tag>,
    flags: BTreeSet<Flag>,
    direct_unsafe: bool,
    sources: Vec<EffectSource>,
    incomplete: bool,
}

impl Footprint {
    fn record(&mut self, tag: Option<Tag>, file: &str, line: u32, reason: &str) {
        let tag = match tag {
            Some(tag) => {
                self.tags.insert(tag);
                serde_json::to_value(tag)
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_owned()
            }
            None => {
                self.direct_unsafe = true;
                "direct_unsafe".into()
            }
        };
        let location = format!("{file}:{line}");
        if self.sources.len() < MAX_SOURCES
            && !self
                .sources
                .iter()
                .any(|s| s.tag == tag && s.location == location)
        {
            self.sources.push(EffectSource {
                tag,
                location,
                reason: reason.chars().take(100).collect(),
            });
        }
    }

    fn boundary(&mut self, file: &str, line: u32, path: &str, next: &str) -> bool {
        let mut matched = false;
        for &(tag, rules) in RULES {
            if rules.iter().any(|rule| matches_path(path, next, rule)) {
                self.record(Some(tag), file, line, path);
                matched = true;
            }
        }
        matched
    }

    fn finish(mut self, target: String) -> EffectsInspectResponse {
        if self.flags.is_empty() && !self.incomplete {
            self.flags.insert(Flag::ExactWithinWorkspace);
        }
        self.flags.insert(Flag::DropNotTracked);
        EffectsInspectResponse {
            revision_id: 0,
            target,
            completeness_flags: self.flags.into_iter().collect(),
            effects: self.tags.into_iter().collect(),
            direct_unsafe: self.direct_unsafe,
            sources: self.sources,
        }
    }

    // Only the lexical markers are inferred from source. Actual call edges
    // (including methods and imports) are resolved by RA, not by name alone.
    fn scan(&mut self, file: &str, body: &str, start: Point) -> Vec<Call> {
        let tokens = tokens(body, start);
        let word = |i: usize| tokens.get(i).map_or("", |t| t.text);
        let mut calls = vec![];
        let mut i = 0;
        let mut angles = 0usize;
        while i < tokens.len() {
            let at = tokens[i].at;
            let prev = word(i.wrapping_sub(1));
            let (first, second) = (word(i), word(i + 1));
            match first {
                "#" if second == "[" || (second == "!" && word(i + 2) == "[") => {
                    if second == "!" {
                        i += 1;
                    }
                    if word(i + 2) == "link" && word(i + 3) == "(" {
                        self.record(Some(Tag::Ffi), file, at.0, "#[link]");
                    }
                    // Attribute arguments such as derive(Clone) are not calls.
                    let mut depth = 1;
                    i += 1;
                    while depth != 0 && i + 1 < tokens.len() {
                        i += 1;
                        match word(i) {
                            "[" => depth += 1,
                            "]" => depth -= 1,
                            _ => {}
                        }
                    }
                }
                "use" => {
                    // An unused import is not an effect.
                    while i < tokens.len() && word(i) != ";" {
                        i += 1;
                    }
                }
                "<" => angles += 1,
                ">" => angles = angles.saturating_sub(1),
                "where" => {
                    self.flags.insert(Flag::GenericParam);
                }
                "impl" if matches!(prev, ":" | ">" | "(" | "," | "&" | "=") => {
                    self.flags.insert(Flag::GenericParam);
                }
                "dyn" => {
                    self.flags.insert(Flag::DynamicDispatch);
                }
                "unsafe"
                    if matches!(second, "{" | "fn" | "impl")
                        || (second == "extern" && word(i + 3) == "fn") =>
                {
                    self.record(None, file, at.0, &format!("unsafe {second}"));
                }
                "extern" if second == "\"C\"" => {
                    self.record(Some(Tag::Ffi), file, at.0, "extern \"C\"")
                }
                "static" if second == "mut" => {
                    self.record(Some(Tag::GlobalState), file, at.0, "static mut")
                }
                _ if is_name(first)
                    && !matches!(prev, "fn" | "struct" | "enum" | "mod" | "type" | "trait") =>
                {
                    if angles > 0 && second == ":" && matches!(prev, "<" | ",") {
                        self.flags.insert(Flag::GenericParam);
                    }
                    let mut path = first.to_owned();
                    while word(i + 1) == "::" && is_name(word(i + 2)) {
                        i += 2;
                        path.push_str("::");
                        path.push_str(word(i));
                    }
                    let mut next = word(i + 1);
                    if next == "::" && word(i + 2) == "<" {
                        // Turbofish: retain the function's name as the definition position.
                        next = "(";
                    }
                    if next == "("
                        && !matches!(
                            first,
                            "if" | "while"
                                | "match"
                                | "for"
                                | "return"
                                | "let"
                                | "fn"
                                | "Fn"
                                | "FnMut"
                                | "FnOnce"
                        )
                        && !matches!(first, "std" | "core" | "alloc")
                    {
                        calls.push(Call {
                            path,
                            at: tokens[i].at,
                        });
                    } else {
                        self.boundary(file, at.0, &path, next);
                        if next == "!"
                            && matches!(word(i + 2), "(" | "[" | "{")
                            && !matches!(
                                first,
                                "if" | "while" | "match" | "return" | "break" | "in" | "yield"
                            )
                            && !known_macro(&path)
                        {
                            self.flags.insert(Flag::MacroNotExpanded);
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        calls
    }

    fn external(&mut self, file: &str, call: &Call, definition: Option<&str>) {
        let Some(definition) = definition else {
            // A lexical rule can still provide a hint, but it cannot resolve an edge.
            self.flags.insert(Flag::UnresolvedCall);
            self.boundary(file, call.at.0, &call.path, "(");
            return;
        };
        let standard = definition
            .rsplit_once("/library/")
            .is_some_and(|(_, tail)| {
                matches!(
                    tail.split_once("/src/"),
                    Some(("std" | "core" | "alloc" | "proc_macro" | "test", _))
                )
            });
        // e.g. ptr.write() and RwLock::write are not filesystem writes.
        if standard
            && call.path == "write"
            && !definition.contains("/src/io/")
            && !definition.contains("/src/fs")
        {
            return;
        }
        if self.boundary(file, call.at.0, &call.path, "(") {
            return;
        }
        // An import or rename can hide the crate/module at the call site.
        // Use only the target URI, never a dependency's source or preview.
        if let Some((base, module)) = definition.rsplit_once("/src/") {
            let dir = base.rsplit('/').next().unwrap_or_default();
            let package = dir
                .rsplit_once('-')
                .filter(|(_, version)| version.starts_with(|c: char| c.is_ascii_digit()))
                .map_or(dir, |(name, _)| name);
            let module = module
                .trim_end_matches(".rs")
                .trim_end_matches("/mod")
                .replace('/', "::");
            let full = format!("{package}::{module}::{}", call.path);
            if self.boundary(file, call.at.0, &full, "(") {
                return;
            }
            // Public APIs can be re-exported from nested private modules.
            let top = module.split("::").next().unwrap_or_default();
            let name = call.path.rsplit("::").next().unwrap_or_default();
            if self.boundary(file, call.at.0, &format!("{package}::{top}::{name}"), "(") {
                return;
            }
        }
        if !standard {
            self.flags.insert(Flag::UnlistedDep);
        }
    }
}

fn is_name(word: &str) -> bool {
    word.starts_with(|c: char| c == '_' || c.is_alphabetic())
}

struct Call {
    path: String,
    at: Point,
}

// A path dependency or vendored crate may be under root without being a
// workspace member. RA even returns such paths in its *local* symbol index.
#[derive(Deserialize)]
struct Workspace {
    workspace_root: PathBuf,
    target_directory: PathBuf,
    build_directory: Option<PathBuf>,
    workspace_members: HashSet<String>,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    manifest_path: PathBuf,
}

impl Workspace {
    async fn load(worker: &LspWorker) -> Result<Self, BackendError> {
        let output = worker
            .cargo()
            .args([
                "metadata",
                "--no-deps",
                "--format-version=1",
                "--locked",
                "--offline",
            ])
            .output()
            .await?;
        if !output.status.success() {
            return Err(BackendError::Execution(
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ));
        }
        let ws: Self = serde_json::from_slice(&output.stdout)
            .map_err(|e| BackendError::Execution(e.to_string()))?;
        if ws.workspace_root != worker.root() {
            return Err(BackendError::WorkspaceNotFound(
                worker.root().display().to_string(),
            ));
        }
        Ok(ws)
    }

    async fn member(&self, file: &Path) -> Result<Option<PathBuf>, BackendError> {
        let path = tokio::fs::canonicalize(self.workspace_root.join(file)).await?;
        if !path.starts_with(&self.workspace_root)
            || path.starts_with(&self.target_directory)
            || self
                .build_directory
                .as_ref()
                .is_some_and(|dir| path.starts_with(dir))
            || path.extension().is_none_or(|x| x != "rs")
        {
            return Ok(None);
        }
        for dir in path.ancestors().skip(1) {
            let manifest = dir.join("Cargo.toml");
            if tokio::fs::try_exists(&manifest).await? {
                return Ok(self
                    .packages
                    .iter()
                    .any(|p| p.manifest_path == manifest && self.workspace_members.contains(&p.id))
                    .then_some(path));
            }
            if dir == self.workspace_root {
                break;
            }
        }
        Ok(None)
    }
}

fn select<'d>(
    doc: &'d Document,
    line: Option<u32>,
    col: Option<u32>,
    symbol: Option<&str>,
) -> Result<Option<&'d Item>, BackendError> {
    if line == Some(0) || col == Some(0) || (line.is_none() && col.is_some()) {
        return Err(BackendError::Execution(
            "expected a one-based line and column".into(),
        ));
    }
    if symbol.is_none() && line.is_none() {
        return Ok(None);
    }
    let mut candidates = doc.items.iter().filter(|item| {
        symbol.is_none_or(|s| s == item.name)
            && line.is_none_or(|l| {
                col.map_or(item.start.0 <= l && l <= item.end.0, |c| {
                    item.contains((l, c))
                })
            })
    });
    let item = if symbol.is_some() {
        let first = candidates.next();
        if candidates.next().is_some() {
            return Err(BackendError::Execution(
                "ambiguous symbol; specify line and column".into(),
            ));
        }
        first
    } else {
        candidates.next_back()
    };
    item.map(Some)
        .ok_or_else(|| BackendError::Execution("no matching item in file".into()))
}

struct CalleeRecheck {
    caller_path: PathBuf,
    caller_generation: Option<u64>,
    def_params: serde_json::Value,
}

struct QueueEntry {
    path: PathBuf,
    position: Option<LspPosition>,
    guard: Option<DocumentGuard>,
    recheck: Option<CalleeRecheck>,
    depth: usize,
}

fn validate_doc_guard(doc: &Document, expected: &DocumentGuard) -> Result<(), BackendError> {
    if let Some(expected_gen) = expected.generation
        && doc.generation != Some(expected_gen)
    {
        return Err(BackendError::Execution(
            crate::launch::lsp::worker::STALE_DOCUMENT_ERROR.into(),
        ));
    }
    if let Some(expected_digest) = expected.digest.as_deref()
        && doc.digest.as_deref() != Some(expected_digest)
    {
        return Err(BackendError::Execution(
            crate::launch::lsp::worker::STALE_DOCUMENT_ERROR.into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct Walk {
    seen: HashSet<(PathBuf, Option<LspPosition>)>,
    queue: VecDeque<QueueEntry>,
    lookups: usize,
    footprint: Footprint,
}

impl Walk {
    fn enqueue(
        &mut self,
        path: PathBuf,
        point: Option<LspPosition>,
        guard: Option<DocumentGuard>,
        recheck: Option<CalleeRecheck>,
        depth: usize,
    ) {
        let key = (path, point);
        if self.seen.contains(&key) || self.seen.contains(&(key.0.clone(), None)) {
            return;
        }
        if depth > MAX_DEPTH || self.seen.len() >= MAX_ITEMS {
            self.footprint.flags.insert(Flag::BudgetExhausted);
            return;
        }
        self.seen.insert(key.clone());
        self.queue.push_back(QueueEntry {
            path: key.0,
            position: point,
            guard,
            recheck,
            depth,
        });
    }

    fn reserve_lookup(&mut self) -> bool {
        if self.lookups >= MAX_CALLS {
            self.footprint.flags.insert(Flag::BudgetExhausted);
            return false;
        }
        self.lookups += 1;
        true
    }
}

pub async fn inspect(
    worker: &LspWorker,
    file: &Path,
    line: Option<u32>,
    col: Option<u32>,
    symbol: Option<&str>,
    guard: Option<&DocumentGuard>,
) -> Result<EffectsInspectResponse, BackendError> {
    let ws = Workspace::load(worker).await?;
    let path = ws.member(file).await?.ok_or_else(|| {
        BackendError::Execution("target is not a workspace Rust source file".into())
    })?;
    let mut docs = Documents::new(8 * 1024 * 1024);
    let doc = docs.get(worker, &path).await?;
    if let Some(expected) = guard {
        validate_doc_guard(&doc, expected)?;
    }
    let item = select(&doc, line, col, symbol)?;
    let target = item.map_or_else(|| display_path(worker.root(), &path), |it| it.name.clone());
    let initial_guard = doc.generation.map(|g| DocumentGuard {
        digest: doc.digest.clone(),
        generation: Some(g),
    });
    let mut walk = Walk::default();
    walk.enqueue(path, item.map(|i| i.name_at), initial_guard, None, 0);
    while let Some(entry) = walk.queue.pop_front() {
        let QueueEntry {
            path,
            position,
            guard: entry_guard,
            recheck,
            depth,
        } = entry;
        let doc = match docs.get(worker, &path).await {
            Ok(doc) => doc,
            Err(BackendError::Execution(msg))
                if msg == crate::launch::lsp::worker::STALE_DOCUMENT_ERROR =>
            {
                return Err(BackendError::Execution(msg));
            }
            Err(_) => {
                // The initial document is already cached. A callee may have disappeared.
                walk.footprint.flags.insert(Flag::UnresolvedCall);
                continue;
            }
        };
        if let Some(expected) = entry_guard.as_ref() {
            validate_doc_guard(&doc, expected)?;
        }
        if let (Some(expected_point), Some(recheck)) = (position, recheck) {
            // Callee file was unopened (or first-opened concurrently) when textDocument/definition
            // ran. Charge the confirmation against the lookup budget, re-confirm the definition
            // edge now that docs.get has synchronized the callee, and revalidate the callee
            // generation after the confirmation returns before consuming its cached body.
            if !walk.reserve_lookup() {
                walk.footprint.flags.insert(Flag::UnresolvedCall);
                continue;
            }
            let caller_guard = recheck
                .caller_generation
                .map(|g| (recheck.caller_path.as_path(), g));
            let confirmed = worker
                .request_for_document("textDocument/definition", recheck.def_params, caller_guard)
                .await?;
            let confirmed_target = mapping::targets(worker.root(), &confirmed).next();
            let matches_edge = if let Some(loc) = confirmed_target {
                let target_path = Path::new(&loc.file);
                if target_path.is_absolute() || loc.position != expected_point {
                    false
                } else {
                    matches!(ws.member(target_path).await, Ok(Some(member)) if member == path)
                }
            } else {
                false
            };
            if worker.document_generation(&doc.path) != doc.generation || !matches_edge {
                return Err(BackendError::Execution(
                    crate::launch::lsp::worker::STALE_DOCUMENT_ERROR.into(),
                ));
            }
        }
        let file = display_path(worker.root(), &path);
        let (body, start) = if let Some(point) = position {
            let Some(item) = doc.items.iter().find(|i| i.name_at == point) else {
                walk.footprint.flags.insert(Flag::UnresolvedCall);
                continue;
            };
            if depth != 0 && !item.is_fn() {
                if !matches!(item.kind, "struct" | "variant") {
                    walk.footprint.flags.insert(Flag::UnresolvedCall);
                }
                continue;
            }
            let Some(text) = doc.body(item) else {
                walk.footprint.flags.insert(Flag::UnresolvedCall);
                continue;
            };
            (text, item.start)
        } else {
            (doc.source.text.as_str(), (1, 1))
        };
        for call in walk.footprint.scan(&file, body, start) {
            if !walk.reserve_lookup() {
                walk.footprint.boundary(&file, call.at.0, &call.path, "(");
                continue;
            }
            let Some(position) = doc.source.to_lsp(call.at) else {
                walk.footprint.external(&file, &call, None);
                continue;
            };
            let guard = doc.generation.map(|g| (doc.path.as_path(), g));
            let def_params = position.params(&doc.uri);
            let def_watermark = worker.session_watermark();
            let result = match worker
                .request_for_document("textDocument/definition", def_params.clone(), guard)
                .await
            {
                Ok(result) => Some(result),
                Err(BackendError::Execution(msg))
                    if msg == crate::launch::lsp::worker::STALE_DOCUMENT_ERROR =>
                {
                    return Err(BackendError::Execution(msg));
                }
                Err(_) => None,
            };
            let target = result.and_then(|result| mapping::targets(worker.root(), &result).next());
            let Some(loc) = target else {
                walk.footprint.external(&file, &call, None);
                continue;
            };
            let definition = Path::new(&loc.file);
            if definition.is_absolute() {
                walk.footprint.external(&file, &call, Some(&loc.file));
                continue;
            }
            match ws.member(definition).await {
                Ok(Some(member)) => {
                    let callee_snap = worker.document_snapshot(&member);
                    let after_watermark = worker.session_watermark();
                    let newly_opened = callee_snap.as_ref().is_some_and(|snap| {
                        snap.generation
                            .is_some_and(|g| g >= def_watermark.open_generation)
                    });
                    if newly_opened
                        && after_watermark.edit_generation != def_watermark.edit_generation
                    {
                        return Err(BackendError::Execution(
                            crate::launch::lsp::worker::STALE_DOCUMENT_ERROR.into(),
                        ));
                    }
                    let recheck = (callee_snap.is_none() || newly_opened).then(|| CalleeRecheck {
                        caller_path: doc.path.clone(),
                        caller_generation: doc.generation,
                        def_params,
                    });
                    walk.enqueue(member, Some(loc.position), callee_snap, recheck, depth + 1);
                }
                Ok(None) => walk.footprint.external(&file, &call, Some(&loc.file)),
                Err(_) => walk.footprint.external(&file, &call, None),
            }
        }
    }
    walk.footprint.incomplete |= worker.state() == SemanticState::Degraded;
    Ok(walk.footprint.finish(target))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(body: &str) -> EffectsInspectResponse {
        let mut output = Footprint::default();
        for call in output.scan("src/lib.rs", body, (1, 1)) {
            output.external("src/lib.rs", &call, None);
        }
        output.finish("test".into())
    }

    #[test]
    fn pure_code_strings_comments_and_panic_are_not_effects() {
        let response = summary(
            r##"
            #[allow(dead_code)]
            fn pure(x: i32, rand: u32, redis: u32) -> i32 {
                // unsafe { std::fs::write("a"); }
                let message = r#"println!("rand::rng()")"#;
                if x < 0 { panic!("unsafe fn std::env::var"); }
                x * 2
            }
        "##,
        );
        assert!(response.effects.is_empty());
        assert!(response.sources.is_empty());
        assert!(!response.direct_unsafe);
        assert_eq!(
            response.completeness_flags,
            [Flag::ExactWithinWorkspace, Flag::DropNotTracked]
        );
    }

    #[test]
    fn unexpanded_macros_preclude_exactness_for_all_delimiters() {
        for body in [
            "fn entry() { write_config!(); }",
            "fn entry() { crate::write_config ! [1]; }",
            "fn entry() { custom::format! { foo } }",
            "fn entry() { assert!(custom!()); }",
        ] {
            let result = summary(body);
            assert!(result.effects.is_empty());
            assert_eq!(
                result.completeness_flags,
                [Flag::DropNotTracked, Flag::MacroNotExpanded],
                "{body}"
            );
        }
    }

    #[test]
    fn known_macros_preserve_effects_and_scan_arguments() {
        let pure = summary(
            r#"fn f() {
            let value = std::format!("{}", 1);
            assert_eq!(value, "1");
            if !(false) { log::info!("ok"); tracing::debug!("ok"); }
            let _ = vec![1];
        }"#,
        );
        assert!(pure.effects.is_empty());
        assert_eq!(
            pure.completeness_flags,
            [Flag::ExactWithinWorkspace, Flag::DropNotTracked]
        );
        let io = summary(r#"fn f() { println!("{}", env!("HOME")); eprintln!("ok"); }"#);
        assert_eq!(io.effects, [Tag::Env, Tag::Stdio]);
        assert!(io.completeness_flags.contains(&Flag::ExactWithinWorkspace));
        assert_eq!(
            summary(r#"fn f() { format!("{}", write_config()); }"#).completeness_flags,
            [Flag::DropNotTracked, Flag::UnresolvedCall]
        );
    }

    #[test]
    fn unresolved_calls_keep_lexical_hints_without_claiming_exactness() {
        for body in ["fn f() { unknown(); }", "fn f() { File::open(path); }"] {
            let response = summary(body);
            assert_eq!(
                response.completeness_flags,
                [Flag::DropNotTracked, Flag::UnresolvedCall]
            );
        }
        assert_eq!(summary("fn f() { File::open(path); }").effects, [Tag::Fs]);
    }

    #[test]
    fn local_audit_and_boundary_rules_keep_concrete_sites() {
        let response = summary(
            "fn run() {
            File::open(path);
            tokio::net::TcpStream::connect(addr);
            std::env::var(\"HOME\");
            unsafe { ptr.read(); }
        }",
        );
        assert_eq!(response.effects, [Tag::Fs, Tag::Net, Tag::Env]);
        assert!(response.direct_unsafe);
        for (line, tag) in [(2, "fs"), (3, "net"), (4, "env"), (5, "direct_unsafe")] {
            assert!(
                response
                    .sources
                    .iter()
                    .any(|s| s.location == format!("src/lib.rs:{line}")
                        && s.tag == tag
                        && !s.reason.is_empty())
            );
        }
        assert!(summary("unsafe fn f() {}").direct_unsafe);
        assert!(summary("unsafe impl Send for T {}").direct_unsafe);
        assert!(!summary("fn f() { std::fs::read(path); }").direct_unsafe);
    }

    #[test]
    fn overlapping_rules_and_macro_boundaries() {
        let response = summary(
            "fn run() {
            libc::kill(pid, 0);
            static mut COUNTER: usize = 0;
            rand::rng();
            Instant::now();
            tokio::spawn(task);
            eprintln!(\"ok\");
        }",
        );
        assert_eq!(
            response.effects,
            [
                Tag::Clock,
                Tag::Process,
                Tag::Ffi,
                Tag::GlobalState,
                Tag::Rand,
                Tag::Spawn,
                Tag::Stdio
            ]
        );
        assert_eq!(
            summary("extern \"C\" { fn foreign(); }").effects,
            [Tag::Ffi]
        );
        assert_eq!(
            summary("fn f() { let x = AtomicBool::new(true); }").effects,
            [Tag::GlobalState]
        );
        assert!(
            summary("use std::fs; fn rewrite() { myprintln!(); }")
                .effects
                .is_empty()
        );
    }

    #[test]
    fn definition_uris_disambiguate_imports_without_reading_dependencies() {
        let mut result = Footprint::default();
        for (path, definition) in [
            ("Command::new", "/rust/library/std/src/process.rs"),
            ("thread::spawn", "/rust/library/std/src/thread/functions.rs"),
            ("write", "/rust/library/core/src/ptr/mut_ptr.rs"),
            ("client", "/registry/reqwest-0.12.0/src/lib.rs"),
            ("unknown", "/registry/something-0.1.0/src/lib.rs"),
        ] {
            result.external(
                "lib.rs",
                &Call {
                    path: path.into(),
                    at: (3, 2),
                },
                Some(definition),
            );
        }
        let response = result.finish("run".into());
        assert_eq!(response.effects, [Tag::Net, Tag::Process, Tag::Spawn]);
        assert_eq!(
            response.completeness_flags,
            [Flag::UnlistedDep, Flag::DropNotTracked]
        );
    }

    #[test]
    fn generic_and_dynamic_dispatch_preclude_exactness() {
        for item in [
            "fn f<T: Send>() {}",
            "fn f(r: impl Read) {}",
            "fn f<T>() where T: Fn() {}",
        ] {
            assert_eq!(
                summary(item).completeness_flags,
                [Flag::GenericParam, Flag::DropNotTracked]
            );
        }
        assert_eq!(
            summary("fn f(x: &dyn Read) {}").completeness_flags,
            [Flag::DynamicDispatch, Flag::DropNotTracked]
        );
    }

    #[test]
    fn transitive_workspace_cycle_visits_each_definition_once() {
        let mut walk = Walk::default();
        let a = Path::new("a.rs");
        let b = Path::new("b.rs");
        let name = Some(LspPosition {
            line: 0,
            character: 3,
        });
        walk.enqueue(a.into(), name, None, None, 0);
        let mut visits = 0;
        while let Some(entry) = walk.queue.pop_front() {
            let (file, depth) = (entry.path, entry.depth);
            visits += 1;
            let body = if file == a {
                "fn start() { helper(); }"
            } else {
                "fn helper() { std::fs::read(path); start(); }"
            };
            for call in walk.footprint.scan(file.to_str().unwrap(), body, (1, 1)) {
                let target = match call.path.as_str() {
                    "helper" => b,
                    "start" => a,
                    _ => panic!("unexpected call"),
                };
                walk.enqueue(target.into(), name, None, None, depth + 1);
            }
        }
        assert_eq!(visits, 2);
        let result = walk.footprint.finish("start".into());
        assert_eq!(result.effects, [Tag::Fs]);
        assert_eq!(result.sources[0].location, "b.rs:1");
        assert!(
            result
                .completeness_flags
                .contains(&Flag::ExactWithinWorkspace)
        );
    }

    #[test]
    fn traversal_limits_do_not_claim_exactness() {
        for depth in [1, MAX_DEPTH + 1] {
            let mut walk = Walk::default();
            for i in 0..100 {
                walk.enqueue(
                    "file.rs".into(),
                    Some(LspPosition {
                        line: i,
                        character: 0,
                    }),
                    None,
                    None,
                    depth,
                );
            }
            assert_eq!(walk.queue.len(), if depth == 1 { MAX_ITEMS } else { 0 });
            assert_eq!(
                walk.footprint.finish("file.rs".into()).completeness_flags,
                [Flag::DropNotTracked, Flag::BudgetExhausted]
            );
        }

        let mut walk = Walk::default();
        for _ in 0..MAX_CALLS {
            assert!(walk.reserve_lookup());
        }
        assert!(!walk.reserve_lookup());
        assert_eq!(
            walk.footprint.finish("file.rs".into()).completeness_flags,
            [Flag::DropNotTracked, Flag::BudgetExhausted]
        );
    }
}
