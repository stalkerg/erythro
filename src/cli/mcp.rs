//! Stateless MCP facade. Only framed JSON-RPC messages belong on stdout.
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use crate::protocol::{
    BuildLogsParams, CheckCommand, ClientContext, DiagnosticsGetParams, MAX_CONTEXT_BATCH,
    RpcRequest, RpcResponse, SemanticProgress, SemanticState, TargetKindScope, TestsRunParams,
    VerifyDiscoverParams, VerifyKind, VerifyRunParams,
};
use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::cli::client::{self, capture_client_context, request};
use crate::cli::{Command, Context, DocsAction, output};

const MCP_INSTRUCTIONS: &str = "\
Use erythro whenever a Rust project has a Cargo.toml instead of running raw `cargo check`, `cargo clippy`, `cargo test`, grepping Rust symbols with `rg`, or reading `~/.cargo/registry`.
- Start with `rust_workspace { action: \"status\" }` (if `trusted: false` and the user asked to work on this repo, call `action: \"trust\"`).
- Use `rust_check` (check/clippy, `deny_warnings: true` for `-D warnings`), `rust_test` (`mode: \"affected\"` while iterating, `mode: \"workspace\", include_doctests: true` before finishing), `rust_context` (by `symbol` name or `kind: \"batch\"`, plus `rename`/`effects`), `rust_docs` (workspace, exact `Cargo.lock` dependency APIs, and `std`), and `rust_verify` (miri/sanitizers/mutants/harnesses).
- Pass all edited paths in `touched_paths`. Completed compile/test/verify failures return normal JSON (`isError: false`); always inspect the JSON verdict (`status`, `ok`, `complete`, `auth`).
- Prefer these MCP tools whenever `erythro` is configured (including as a deferred/lazy MCP namespace — load and call the `rust_*` tools). Fall back to the `erythro` CLI in the shell only when MCP is unavailable or for CLI-only `erythro doctor` (both share the same warm daemon).";

fn tool(name: &str, description: &str, mut properties: Value, required: &[&str]) -> Value {
    properties["root"] = json!({"type": "string", "description": "Workspace root; defaults to the client workspace."});
    properties["full"] = json!({"type":"boolean","default":false,"description":"Return the full daemon result instead of compact JSON."});
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type":"object", "properties":properties, "required":required, "additionalProperties":false}
    })
}

static TOOLS: LazyLock<[Value; 7]> = LazyLock::new(|| {
    let string = json!({"type":"string"});
    let nonempty = json!({"type":"string","minLength":1});
    let coordinate = json!({"type":"integer","minimum":1});
    let strings = json!({"type":"array","items":string});
    let flag = json!({"type":"boolean"});
    let number = json!({"type":"integer","minimum":0});
    let context_file = json!({
        "type":"string","minLength":1,
        "description":"Rust file for outline, narrowing a symbol lookup or specifying an exact position. Effects also accepts a file alone."
    });
    let outline_path = json!({
        "type":"string","minLength":1,"description":"Alias for file in outline only. Do not pass both."
    });
    let verdict = "Completed compile/test/verify failures return normal JSON (isError: false); incomplete, untrusted, build_error, timeout or execution failures set isError: true. Always inspect the JSON verdict.";
    [
        tool(
            "rust_workspace",
            "Inspect crates, rust-analyzer warmup or job status; trust a reviewed workspace once (trusted=false revokes).",
            json!({"action":{"type":"string","enum":["overview","status","trust"]},"trusted":flag}),
            &["action"],
        ),
        tool(
            "rust_check",
            &format!(
                "Check or lint the workspace or packages. Pass touched_paths after edits. Only authoritative L2 is final. {verdict}"
            ),
            json!({
                "command":{"type":"string","enum":["check","clippy"]},
                "deny_warnings":{"type":"boolean","default":false,"description":"Fail on compiler or Clippy warnings (CI-equivalent -D warnings)."},
                "packages":strings,"all_targets":flag,
                "target_kinds":{"type":"string","enum":["default","lib","bins","tests","all_targets"],"description":"Select Cargo targets. all_targets: true is shorthand for target_kinds: \"all_targets\"."},
                "target_triple":{"type":"string","description":"Explicit target triple (--target); omit to use Cargo's default."},
                "features":strings,"all_features":flag,"no_default_features":flag,"touched_paths":strings,
                "min_level":{"type":"string","enum":["L2","L1"]},"wait_ms":number,
                "severity":{"type":"string","enum":["error","warning","note","help"]},
                "limit":number,"diff_from_revision":number,"force_refresh":flag,
                "retry_superseded":{"type":"boolean","default":true,"description":"Retry once if edits supersede the check."}
            }),
            &[],
        ),
        tool(
            "rust_test",
            &format!(
                "Run a filter, packages or the workspace. Use affected with touched_paths for fast target pruning, workspace for final verification. Doctests are opt-in. {verdict}"
            ),
            json!({
                "mode":{"type":"string","enum":["filter","crate","workspace","affected"]},
                "filter":string,"packages":strings,"include_doctests":flag,"features":strings,
                "all_features":flag,"no_default_features":flag,"touched_paths":strings,"timeout_ms":number,
                "test_threads":{"type":"integer","minimum":1,"description":"Override test concurrency, not build jobs."},
                "extra_args":strings,
                "no_hooks":{"type":"boolean","default":false,"description":"Skip workspace test setup and teardown."},
                "linker":{"type":"string","enum":crate::cli::LINKERS},
                "codegen":{"type":"string","enum":["llvm","cranelift"]}
            }),
            &[],
        ),
        tool(
            "rust_context",
            r#"Prefer rust_context over rg/grep for compiler-resolved Rust navigation via rust-analyzer: callers (references), implementations, definitions and types (symbol), outlines, API search, macro expansion, effects and rename. No column counting: pass symbol ("Handler" or "Config::secret") with optional file and line, or exact 1-based file + line + col. Batch read-only lookups with kind: "batch", queries: [...]. Rename previews edits unless apply=true."#,
            json!({
                "kind":{"type":"string","enum":["outline","search_api","symbol","references","implementations","expand_macro","rename","effects","batch"],
                        "description":"Use file for outline (path is an alias), query for search_api, queries for batch, and symbol or an exact source position for other operations."},
                "queries":{"type":"array","minItems":1,"maxItems":MAX_CONTEXT_BATCH,
                    "items":{"type":"object","required":["kind"],"additionalProperties":false,
                        "properties":{
                            "kind":{"type":"string","enum":["outline","search_api","symbol","references","implementations","expand_macro","effects"],
                                    "description":"Use file for outline (path is an alias) and query for search_api."},
                            "symbol":nonempty,"file":context_file,"line":coordinate,"col":coordinate,
                            "path":outline_path,"query":nonempty,"include_deps":flag,"limit":number
                        }
                    }
                },
                "symbol":{"type":"string","minLength":1,"description":"Name or qualified name (e.g. Handler or Config::secret) for symbol, references, implementations, expand_macro, rename or effects. Add file and optionally line to disambiguate."},
                "file":context_file,
                "line":{"type":"integer","minimum":1,"description":"1-based line in file. With symbol, no col is needed."},
                "col":{"type":"integer","minimum":1,"description":"1-based character column for an exact position; requires file and line. Omit for symbol lookups by name."},
                "new_name":{"type":"string","minLength":1,"description":"Required for rename only: the replacement identifier."},
                "apply":{"type":"boolean","default":false,"description":"Rename only: set true to write edits after reviewing the preview."},
                "path":outline_path,"query":nonempty,"include_deps":flag,"limit":number
            }),
            &["kind"],
        ),
        tool(
            "rust_logs",
            "Tail the latest or specified job, or cancel a job (omit job_id to cancel all in this worktree).",
            json!({"action":{"type":"string","enum":["logs","cancel"]},"job_id":string,"tail_lines":number}),
            &[],
        ),
        tool(
            "rust_verify",
            &format!(
                "Discover Miri candidates and existing harnesses by package, or run one L4 kind. For run, target is a test filter (miri/sanitizer), mutation regex (mutants) or harness name (harness). {verdict}"
            ),
            json!({
                "action":{"type":"string","enum":["discover","run"]},
                "kind":{"type":"string","enum":["miri","sanitizer","mutants","harness"],"description":"Required for run only."},
                "sanitizer":{"type":"string","enum":["address","thread"]},
                "harness_kind":{"type":"string","enum":["proptest","loom","kani"]},
                "target":string,"packages":strings,
                "files":{"type":"array","items":string,"description":"Source files for mutants only."},
                "cases":{"type":"integer","minimum":1,"maximum":u32::MAX,"description":"Generated proptest cases (harness only)."},
                "timeout_ms":number
            }),
            &["action"],
        ),
        tool(
            "rust_docs",
            "Discover erythro capabilities, active Rust toolchain/edition features, stdlib docs, workspace docs, and exact Cargo.lock dependency APIs & doc comments.",
            json!({
                "action":{"type":"string","enum":["capabilities","crates","item","items","search"]},
                "path":{"type":"string","description":"One Rust path, e.g. tokio::sync::watch::Sender. Use crate@version::Item to disambiguate locked versions."},
                "paths":{"type":"array","items":string,"minItems":1,"maxItems":crate::cli::MAX_DOC_PATHS,"description":"Batch Rust paths in one request with action items (also accepted for item instead of path)."},
                "query":{"type":"string","description":"Required for search: match names, signatures and doc comments."},
                "crate_name":{"type":"string","description":"Restrict search to one crate."},
                "include_self":{"type":"boolean","default":true,"description":"Include erythro capabilities and verdict rules."},
                "include_rust":{"type":"boolean","default":true,"description":"Include Rust and workspace capabilities."},
                "include_deps":{"type":"boolean","default":true,"description":"Include locked dependencies in crates or search."},
                "include_std":{"type":"boolean","description":"Include the standard library (default true for crates, false for search)."},
                "limit":{"type":"integer","minimum":0,"description":"Maximum search hits or item children."}
            }),
            &["action"],
        ),
    ]
});

fn tool_request(
    name: &str,
    mut args: Value,
    default_root: Option<&Path>,
) -> Result<(RpcRequest, bool)> {
    let schema = TOOLS
        .iter()
        .find(|tool| tool["name"] == name)
        .context("unknown tool")?;
    let fields = args
        .as_object_mut()
        .context("arguments must be an object")?;
    // Never let tool arguments inject cwd, env, lockfile_mode or future RPC-only fields.
    for (key, value) in fields.iter() {
        ensure!(
            !schema["inputSchema"]["properties"][key].is_null(),
            "unknown argument: {key}"
        );
        ensure!(!value.is_null(), "null is not a valid value for {key}");
    }
    let full = fields
        .remove("full")
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or(false);
    let root = fields
        .remove("root")
        .map(serde_json::from_value)
        .transpose()?
        .or_else(|| default_root.map(Path::to_owned));
    let ctx = capture_client_context(root)?;
    let req = match name {
        "rust_workspace" => match args["action"].as_str() {
            Some("trust") => {
                let trusted = args
                    .get("trusted")
                    .map(|v| v.as_bool().context("trusted must be a boolean"))
                    .transpose()?
                    .unwrap_or(true);
                Command::Trust {
                    untrust: !trusted,
                    dir: None,
                }
                .request(ctx)
            }
            Some("overview") => Command::Overview.request(ctx),
            Some("status") => Command::Status.request(ctx),
            _ => bail!("expected action overview, status or trust"),
        },
        "rust_check" => {
            fields
                .entry("retry_superseded")
                .or_insert(Value::Bool(true));
            let mut p: DiagnosticsGetParams = serde_json::from_value(args)?;
            ensure!(
                matches!(
                    p.command,
                    None | Some(CheckCommand::Check | CheckCommand::Clippy)
                ),
                "expected command check or clippy"
            );
            ensure!(
                !p.all_targets
                    || matches!(p.target_kinds, None | Some(TargetKindScope::AllTargets)),
                "all_targets: true conflicts with target_kinds other than \"all_targets\""
            );
            p.ctx = ctx;
            request("diagnostics.get", p)
        }
        "rust_test" => {
            let mut p: TestsRunParams = serde_json::from_value(args)?;
            ensure!(p.test_threads != Some(0), "test_threads must be positive");
            p.ctx = ctx;
            request("tests.run", p)
        }
        "rust_verify" => match fields.remove("action").as_ref().and_then(Value::as_str) {
            Some("discover") => {
                ensure!(
                    fields.keys().all(|k| k == "packages"),
                    "discover only accepts packages, root and full"
                );
                let mut p: VerifyDiscoverParams = serde_json::from_value(args)?;
                p.ctx = ctx;
                request("verify.discover", p)
            }
            Some("run") => {
                let has_files = fields.contains_key("files");
                let mut p: VerifyRunParams = serde_json::from_value(args)?;
                ensure!(
                    p.kind == VerifyKind::Sanitizer || p.sanitizer.is_none(),
                    "sanitizer requires kind sanitizer"
                );
                ensure!(
                    p.kind == VerifyKind::Harness
                        || (p.harness_kind.is_none() && p.cases.is_none()),
                    "harness_kind and cases require kind harness"
                );
                ensure!(p.cases != Some(0), "cases must be positive");
                ensure!(
                    p.kind == VerifyKind::Mutants || !has_files,
                    "files is only valid for kind mutants"
                );
                p.ctx = ctx;
                request("verify.run", p)
            }
            _ => bail!("expected action discover or run"),
        },
        "rust_context" if fields.get("kind").is_some_and(|kind| kind == "batch") => {
            let queries = fields.remove("queries").context("batch requires queries")?;
            ensure!(
                fields.len() == 1,
                "batch only accepts kind, queries, root and full"
            );
            if let Some(items) = queries.as_array() {
                for (i, item) in items.iter().enumerate() {
                    if let Some(fields) = item.as_object() {
                        ensure!(
                            !fields.values().any(Value::is_null),
                            "queries[{i}]: null is not a valid argument"
                        );
                    }
                }
            }
            crate::cli::batch_request(ctx, queries)
        }
        "rust_context" => {
            ensure!(
                !fields.contains_key("queries"),
                "queries requires kind batch"
            );
            serde_json::from_value::<Context>(args)?.request(ctx)
        }
        "rust_docs" => {
            if fields.contains_key("paths") && args["action"] == "item" {
                args["action"] = json!("items");
            }
            serde_json::from_value::<DocsAction>(args)?.request(ctx, full)
        }
        "rust_logs" => {
            let action = fields.remove("action").unwrap_or_else(|| json!("logs"));
            let p: BuildLogsParams = serde_json::from_value(args)?;
            match action.as_str() {
                Some("cancel") => Command::Cancel { job_id: p.job_id }.request(ctx),
                Some("logs") => Command::Logs {
                    job_id: p.job_id,
                    tail: p.tail_lines,
                }
                .request(ctx),
                _ => bail!("expected action logs or cancel"),
            }
        }
        _ => bail!("unknown tool"),
    }?;
    Ok((req, full))
}

fn content(payload: Value, error: bool) -> Value {
    json!({"content":[{"type":"text","text":payload.to_string()}],"isError":error})
}

/// Completed negative verification verdicts (compiler/clippy errors, failing
/// tests, or L4 findings) are normal diagnostic results (`isError: false`) so
/// MCP hosts do not wrap them as broken-tool errors. Incomplete runs, build or
/// lockfile errors, untrusted workspaces, timeouts, and missing matches/targets
/// still set `isError: true`.
fn mcp_is_error(req: &RpcRequest, result: &Value) -> bool {
    if client::succeeded(req, result) {
        return false;
    }
    let completed_negative_verdict = match req.method.as_str() {
        "diagnostics.get" => {
            result["status"] == "failed"
                && result["build_error"].is_null()
                && result["requested_revision"].is_u64()
                && result["requested_revision"] == result["current_revision"]
                && ((result["source"] == "L2" && result["authoritative"] == true)
                    || (req.params["min_level"] == "L1" && result["source"] == "L1"))
        }
        "tests.run" => {
            result["complete"] == true
                && result["no_matches"] != true
                && result["build_error"].is_null()
        }
        "verify.run" => result["status"] == "failed" && result["build_error"].is_null(),
        _ => false,
    };
    !completed_negative_verdict
}

fn tool_result(req: &RpcRequest, value: Value, full: bool) -> Value {
    let error = mcp_is_error(req, &value);
    if full {
        return content(value, error);
    }
    match output::compact(&req.method, value) {
        Ok(payload) => content(payload, error),
        Err(err) => content(json!({"error":{"message":err.to_string()}}), true),
    }
}

#[derive(Deserialize, PartialEq)]
struct SemanticStatus {
    semantic_state: SemanticState,
    semantic_progress: Option<SemanticProgress>,
}

#[derive(Default)]
struct Progress {
    last: Option<SemanticStatus>,
    step: u32,
}

impl Progress {
    fn notification(&mut self, token: &Value, value: Value) -> Option<Value> {
        let current: SemanticStatus = serde_json::from_value(value).ok()?;
        if self.last.as_ref() == Some(&current) {
            return None;
        }
        let status = self.last.insert(current);
        if status.semantic_state != SemanticState::Loading {
            return None;
        }
        let progress = status.semantic_progress.as_ref();
        let percentage = progress.and_then(|p| p.percentage);
        let detail = progress
            .map(output::progress_summary)
            .unwrap_or_else(|| "loading".into());
        self.step = self.step.saturating_add(1);
        let mut params = json!({
            "progressToken":token, "progress":percentage.unwrap_or(self.step),
            "message":format!("rust-analyzer: {detail}")
        });
        if let Some(pct) = percentage {
            params["total"] = json!(100);
            self.step = self.step.max(pct);
        }
        Some(json!({"jsonrpc":"2.0","method":"notifications/progress","params":params}))
    }
}

async fn poll_progress(
    socket: &Path,
    req: &RpcRequest,
    token: &Value,
    frames: &mpsc::Sender<String>,
) {
    let mut ticks = interval_at(
        Instant::now() + Duration::from_millis(400),
        Duration::from_millis(1200),
    );
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticks.tick().await;
    // Preserve the resolved root, cwd and environment of this exact call.
    let Ok(ctx) = ClientContext::deserialize(&req.params) else {
        return;
    };
    let Ok(status) = Command::Status.request(ctx) else {
        return;
    };
    let mut progress = Progress::default();
    loop {
        if let Some(value) = client::probe(socket, &status).await
            && let Some(frame) = progress.notification(token, value)
            && frames.send(frame.to_string()).await.is_err()
        {
            return;
        }
        ticks.tick().await;
    }
}

fn valid_id(value: &Value) -> bool {
    value.is_string() || value.is_i64() || value.is_u64()
}

async fn call(
    socket: &Path,
    root: Option<&Path>,
    name: &str,
    args: Value,
    token: &Value,
    frames: &mpsc::Sender<String>,
) -> Value {
    let (req, full) = match tool_request(name, args, root) {
        Ok(call) => call,
        Err(error) => return content(json!({"error":{"message":error.to_string()}}), true),
    };
    let operation = client::call(socket, &req);
    tokio::pin!(operation);
    let result = if name == "rust_context" && valid_id(token) {
        // This scoped poller is dropped (even mid-probe) before we enqueue the
        // response. Prefer a ready reply over a simultaneous progress update.
        tokio::select! {
            biased;
            result = &mut operation => result,
            () = poll_progress(socket, &req, token, frames) => operation.await,
        }
    } else {
        operation.await
    };
    match result {
        Ok(value) => tool_result(&req, value, full),
        Err(error) => content(json!({"error":error}), true),
    }
}

async fn dispatch(
    socket: &Path,
    root: Option<&Path>,
    line: &[u8],
    frames: &mpsc::Sender<String>,
) -> Option<RpcResponse> {
    let Ok(mut message) = serde_json::from_slice::<Value>(line) else {
        return Some(RpcResponse::err(Value::Null, -32700, "Parse error"));
    };
    if message["jsonrpc"] != "2.0" || !message["method"].is_string() {
        return Some(RpcResponse::err(Value::Null, -32600, "Invalid Request"));
    }
    // No reply or side effects for notifications, including notifications/initialized.
    let id = message.get("id")?.clone();
    if !valid_id(&id) {
        return Some(RpcResponse::err(Value::Null, -32600, "Invalid request ID"));
    }
    let mut params = message
        .get_mut("params")
        .map(Value::take)
        .unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Some(RpcResponse::err(id, -32602, "Expected object params"));
    }
    let value = match message["method"].as_str()? {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, "2025-03-26" | "2025-06-18" | "2025-11-25"))
                .unwrap_or("2024-11-05");
            json!({
                "protocolVersion":version,
                "capabilities":{"tools":{}},
                "serverInfo":{"name":"erythro","version":env!("CARGO_PKG_VERSION")},
                "instructions":MCP_INSTRUCTIONS
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":*TOOLS}),
        "tools/call" => {
            let args = params
                .get_mut("arguments")
                .map(Value::take)
                .unwrap_or_else(|| json!({}));
            let Some(name) = params["name"].as_str() else {
                return Some(RpcResponse::err(id, -32602, "Missing tool name"));
            };
            call(
                socket,
                root,
                name,
                args,
                &params["_meta"]["progressToken"],
                frames,
            )
            .await
        }
        _ => return Some(RpcResponse::err(id, -32601, "Method not found")),
    };
    Some(RpcResponse::ok(id, value))
}

pub async fn serve(socket: &Path, root: Option<PathBuf>) -> Result<()> {
    serve_io(
        socket,
        root,
        BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
    )
    .await
}

async fn serve_io(
    socket: &Path,
    root: Option<PathBuf>,
    input: impl AsyncBufRead + Unpin,
    mut stdout: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut lines = input.split(b'\n');
    // Keep ping and rust_logs/cancel available while a check or test blocks.
    // Each call enqueues its notifications and final reply in order. Only this
    // loop owns stdout, including when draining pending calls after EOF.
    let (frames, mut writer) = mpsc::channel::<String>(32);
    let mut pending = JoinSet::<Result<()>>::new();
    let mut eof = false;
    while !eof || !pending.is_empty() || !writer.is_empty() {
        tokio::select! {
            Some(done) = pending.join_next(), if !pending.is_empty() => done??,
            Some(mut frame) = writer.recv() => {
                frame.push('\n');
                stdout.write_all(frame.as_bytes()).await?;
                stdout.flush().await?;
            }
            line = lines.next_segment(), if !eof && pending.len() < 32 => {
                let Some(line) = line? else {
                    eof = true;
                    continue;
                };
                let socket = socket.to_owned();
                let root = root.clone();
                let frames = frames.clone();
                pending.spawn(async move {
                    if let Some(reply) = dispatch(&socket, root.as_deref(), &line, &frames).await {
                        frames.send(serde_json::to_string(&reply)?).await?;
                    }
                    Ok(())
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::client::tests::MockDaemon;
    use tokio::net::UnixStream;
    use tokio::time::timeout;

    async fn handle(line: &str) -> Option<RpcResponse> {
        let (frames, _rx) = mpsc::channel(1);
        dispatch(Path::new("unused.sock"), None, line.as_bytes(), &frames).await
    }

    async fn reply(mut stream: UnixStream, req: RpcRequest, result: Value) {
        let frame = serde_json::to_string(&RpcResponse::ok(req.id, result)).unwrap();
        stream
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
    }

    #[test]
    fn progress_only_reports_changed_loading_status_and_counts_steps_without_percentages() {
        let token = json!(42);
        let mut updates = Progress::default();
        let loading = json!({"semantic_state":"loading"});
        let first = updates.notification(&token, loading.clone()).unwrap();
        assert_eq!(first["params"]["progress"], 1);
        assert!(first["params"].get("total").is_none());
        assert!(updates.notification(&token, loading.clone()).is_none());
        let indexing = json!({"semantic_state":"loading","semantic_progress":{"stage":"Indexing"}});
        let second = updates.notification(&token, indexing.clone()).unwrap();
        assert_eq!(second["params"]["progress"], 2);
        assert!(updates.notification(&token, indexing).is_none());
        for state in ["degraded", "ready", "stopped"] {
            assert!(
                updates
                    .notification(&token, json!({"semantic_state":state}))
                    .is_none()
            );
        }
        let restart = updates.notification(&token, loading).unwrap();
        assert_eq!(restart["params"]["progress"], 3);
        assert_eq!(restart["params"]["progressToken"], token);
    }

    #[tokio::test]
    async fn cold_context_streams_progress_then_drops_the_in_flight_probe_before_reply() {
        let daemon = MockDaemon::new();
        let input = json!({
            "jsonrpc":"2.0", "id":1, "method":"tools/call",
            "params":{"name":"rust_context","_meta":{"progressToken":"warm"},
                "arguments":{"kind":"batch","root":"project","queries":[{"kind":"symbol","symbol":"Config"}]}}
        }).to_string();
        let (stdout, client) = tokio::io::duplex(1024);
        let server = serve_io(
            &daemon.socket,
            Some("/default".into()),
            input.as_bytes(),
            stdout,
        );
        let scenario = async {
            let mut lines = BufReader::new(client).lines();
            let (tool, req) = daemon.accept_request().await;
            assert_eq!(req.method, "context.batch");
            let (probe, status) = daemon.accept_request().await;
            assert_eq!(status.method, "workspace.status");
            assert_eq!(
                status.params["root"],
                json!(std::env::current_dir().unwrap().join("project"))
            );
            for key in ["root", "cwd", "env"] {
                assert_eq!(status.params[key], req.params[key]);
            }
            assert!(status.params.get("queries").is_none());
            reply(probe, status, json!({
                "semantic_state":"loading",
                "semantic_progress":{"stage":"Indexing","percentage":64,"message":"128/200 crates","elapsed_ms":4200}
            })).await;
            let update: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                update,
                json!({
                    "jsonrpc":"2.0","method":"notifications/progress",
                    "params":{"progressToken":"warm","progress":64,"total":100,
                              "message":"rust-analyzer: Indexing 64%: 128/200 crates, 4.2s"}
                })
            );
            // Do not reply to the next status probe. It must not delay or
            // outlive the original response, even when stdin has reached EOF.
            let (_pending, next) = daemon.accept_request().await;
            assert_eq!(next.method, "workspace.status");
            reply(
                tool,
                req,
                json!({"revision_id":5,"results":[
                    {"kind":"symbol","ok":true,"result":{"revision_id":5,"callers_count":2}}
                ]}),
            )
            .await;
            let response: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(response["id"], 1);
            assert_eq!(response["result"]["isError"], false);
            assert!(lines.next_line().await.unwrap().is_none());
        };
        let (result, ()) = timeout(Duration::from_secs(6), async {
            tokio::join!(server, scenario)
        })
        .await
        .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn progress_requires_both_a_context_call_and_a_string_or_integer_token() {
        let daemon = MockDaemon::new();
        let input = [
            json!({"name":"rust_context","arguments":{"kind":"symbol","symbol":"Config","full":true}}),
            json!({"name":"rust_context","_meta":{"progressToken":false},"arguments":{"kind":"effects","file":"lib.rs","full":true}}),
            json!({"name":"rust_workspace","_meta":{"progressToken":3},"arguments":{"action":"status","full":true}}),
        ];
        let lines = input
            .iter()
            .enumerate()
            .map(|(i, params)| {
                json!({"jsonrpc":"2.0","id":i,"method":"tools/call","params":params}).to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut output = Vec::new();
        let server = serve_io(&daemon.socket, None, lines.as_bytes(), &mut output);
        let scenario = async {
            let mut calls = Vec::new();
            for _ in &input {
                calls.push(daemon.accept_request().await);
            }
            assert!(
                timeout(Duration::from_millis(650), daemon.accept_request())
                    .await
                    .is_err()
            );
            for (stream, req) in calls {
                reply(
                    stream,
                    req,
                    json!({"semantic_state":"loading","semantic_progress":{"stage":"Indexing"}}),
                )
                .await;
            }
        };
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(server, scenario)
        })
        .await
        .unwrap();
        result.unwrap();
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.lines().count(), input.len());
        for line in output.lines() {
            let frame: Value = serde_json::from_str(line).unwrap();
            assert!(frame["id"].is_number() && frame.get("method").is_none());
        }
    }

    #[tokio::test]
    async fn initialization_and_ping_are_local_and_notifications_are_silent() {
        let response = handle(r#"{"jsonrpc":"2.0","id":"s","method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#).await.unwrap();
        assert_eq!(response.id, "s");
        let init = response.result.unwrap();
        assert_eq!(init["protocolVersion"], "2024-11-05");
        assert_eq!(init["serverInfo"]["name"], "erythro");
        assert_eq!(init["capabilities"], json!({"tools":{}}));
        let instructions = init["instructions"].as_str().unwrap();
        for needle in [
            "Cargo.toml",
            "rust_check",
            "rust_test",
            "rust_context",
            "rust_docs",
        ] {
            assert!(
                instructions.contains(needle),
                "missing {needle} in {instructions}"
            );
        }
        assert!(
            handle(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        let ping = handle(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#)
            .await
            .unwrap();
        assert_eq!(ping.result, Some(json!({})));
    }

    #[tokio::test]
    async fn lists_exactly_the_seven_public_tools() {
        let reply = handle(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .unwrap();
        let result = reply.result.unwrap();
        let tools = result["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "rust_workspace",
                "rust_check",
                "rust_test",
                "rust_context",
                "rust_logs",
                "rust_verify",
                "rust_docs",
            ]
        );
        for tool in [&tools[1], &tools[2], &tools[5]] {
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .contains("isError: true")
            );
        }
        let check = &tools[1]["inputSchema"]["properties"];
        assert_eq!(check["retry_superseded"]["type"], "boolean");
        assert_eq!(check["retry_superseded"]["default"], true);
        assert_eq!(check["deny_warnings"]["type"], "boolean");
        assert_eq!(check["deny_warnings"]["default"], false);
        assert_eq!(check["target_kinds"]["type"], "string");
        assert_eq!(
            check["target_kinds"]["enum"],
            json!(["default", "lib", "bins", "tests", "all_targets"])
        );
        assert_eq!(check["target_triple"]["type"], "string");
        let test = &tools[2]["inputSchema"]["properties"];
        assert_eq!(
            test["linker"]["enum"],
            json!(["default", "auto", "lld", "mold", "wild"])
        );
        assert_eq!(test["codegen"]["enum"], json!(["llvm", "cranelift"]));
        assert_eq!(test["test_threads"]["minimum"], 1);
        assert_eq!(test["extra_args"]["items"]["type"], "string");
        assert_eq!(test["no_hooks"]["default"], false);
        let context = &tools[3]["inputSchema"]["properties"];
        assert_eq!(tools[3]["inputSchema"]["required"], json!(["kind"]));
        let description = tools[3]["description"].as_str().unwrap();
        assert!(description.contains("rg/grep") && description.contains("No column counting"));
        assert!(description.contains(r#"kind: "batch""#) && description.contains("queries"));
        assert_eq!(
            context["kind"]["enum"],
            json!([
                "outline",
                "search_api",
                "symbol",
                "references",
                "implementations",
                "expand_macro",
                "rename",
                "effects",
                "batch"
            ])
        );
        let queries = &context["queries"];
        assert_eq!(queries["type"], "array");
        assert_eq!(queries["minItems"], 1);
        assert_eq!(queries["maxItems"], MAX_CONTEXT_BATCH);
        let item = &queries["items"];
        assert_eq!(item["type"], "object");
        assert_eq!(item["required"], json!(["kind"]));
        assert_eq!(item["additionalProperties"], false);
        let fields = &item["properties"];
        assert_eq!(
            fields["kind"]["enum"],
            json!([
                "outline",
                "search_api",
                "symbol",
                "references",
                "implementations",
                "expand_macro",
                "effects"
            ])
        );
        assert_eq!(fields.as_object().unwrap().len(), 9);
        for schema in [context, fields] {
            for key in ["kind", "file", "path"] {
                assert!(
                    schema[key]["description"]
                        .as_str()
                        .unwrap()
                        .contains("outline")
                );
            }
            for key in ["file", "path"] {
                assert_eq!(schema[key]["minLength"], 1);
            }
        }
        for key in [
            "symbol",
            "file",
            "line",
            "col",
            "path",
            "query",
            "include_deps",
            "limit",
        ] {
            assert_eq!(fields[key]["type"], context[key]["type"], "{key}");
        }
        assert_eq!(fields["line"]["minimum"], 1);
        assert_eq!(fields["col"]["minimum"], 1);
        for kind in [
            "symbol",
            "references",
            "implementations",
            "expand_macro",
            "rename",
            "effects",
        ] {
            assert!(
                context["kind"]["enum"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(kind))
            );
            assert!(
                context["symbol"]["description"]
                    .as_str()
                    .unwrap()
                    .contains(kind)
            );
        }
        for key in ["symbol", "file", "line", "col", "new_name", "apply", "kind"] {
            assert!(context[key]["description"].is_string(), "{key}");
        }
        assert_eq!(context["line"]["minimum"], 1);
        assert_eq!(context["col"]["minimum"], 1);
        assert_eq!(context["new_name"]["type"], "string");
        assert_eq!(context["apply"]["default"], false);
        let verify = &tools[5]["inputSchema"];
        assert_eq!(verify["required"], json!(["action"]));
        assert_eq!(
            verify["properties"]["action"]["enum"],
            json!(["discover", "run"])
        );
        let docs = &tools[6]["inputSchema"];
        assert_eq!(docs["required"], json!(["action"]));
        assert_eq!(
            docs["properties"]["action"]["enum"],
            json!(["capabilities", "crates", "item", "items", "search"])
        );
        assert_eq!(docs["properties"]["paths"]["type"], "array");
        assert_eq!(docs["properties"]["paths"]["items"]["type"], "string");
        for tool in tools {
            assert_eq!(tool["inputSchema"]["properties"]["root"]["type"], "string");
            assert_eq!(tool["inputSchema"]["properties"]["full"]["type"], "boolean");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        }
    }

    #[test]
    fn check_forwards_warning_policy_and_cargo_targets() {
        let (req, _) = tool_request("rust_check", json!({}), None).unwrap();
        assert_eq!(req.params["deny_warnings"], false);
        assert!(req.params["target_kinds"].is_null());
        assert!(req.params["target_triple"].is_null());
        for kind in ["default", "lib", "bins", "tests", "all_targets"] {
            let args = json!({
                "command":"clippy", "deny_warnings":true,
                "target_kinds":kind, "target_triple":"wasm32-unknown-unknown"
            });
            let (req, _) = tool_request("rust_check", args, None).unwrap();
            assert_eq!(req.method, "diagnostics.get");
            assert_eq!(req.params["command"], "clippy");
            assert_eq!(req.params["deny_warnings"], true);
            assert_eq!(req.params["target_kinds"], kind);
            assert_eq!(req.params["target_triple"], "wasm32-unknown-unknown");
        }
        for bad in [
            json!({"deny_warnings":"true"}),
            json!({"target_kinds":"examples"}),
            json!({"target_triple":42}),
        ] {
            assert!(tool_request("rust_check", bad, None).is_err());
        }
    }

    #[test]
    fn check_accepts_all_targets_alias_but_rejects_conflicting_scopes() {
        for args in [
            json!({"all_targets":true}),
            json!({"all_targets":true,"target_kinds":"all_targets"}),
            json!({"all_targets":false,"target_kinds":"tests"}),
        ] {
            let (req, _) = tool_request("rust_check", args.clone(), None).unwrap();
            assert_eq!(req.params["all_targets"], args["all_targets"]);
            assert_eq!(req.params["target_kinds"], args["target_kinds"]);
        }
        for kind in ["default", "lib", "bins", "tests"] {
            let args = json!({"all_targets":true,"target_kinds":kind});
            let error = tool_request("rust_check", args, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("all_targets") && error.contains("target_kinds"));
        }
    }

    #[test]
    fn check_retries_by_default_and_test_accepts_auto_linker() {
        for (args, expected) in [
            (json!({}), true),
            (json!({"retry_superseded":true}), true),
            (json!({"retry_superseded":false}), false),
        ] {
            let (req, _) = tool_request("rust_check", args, None).unwrap();
            assert_eq!(req.params["retry_superseded"], expected);
        }
        assert!(tool_request("rust_check", json!({"retry_superseded":"false"}), None).is_err());
        let (req, _) = tool_request("rust_test", json!({"linker":"auto"}), None).unwrap();
        assert_eq!(req.params["linker"], "auto");
    }

    #[tokio::test]
    async fn malformed_requests_return_protocol_errors_without_exiting() {
        for (line, code) in [
            ("{", -32700),
            ("[]", -32600),
            (r#"{"jsonrpc":"2.0","method":"ping","id":[]}"#, -32600),
            (r#"{"jsonrpc":"2.0","method":"missing","id":1}"#, -32601),
            (r#"{"jsonrpc":"2.0","method":"tools/call","id":2}"#, -32602),
        ] {
            assert_eq!(handle(line).await.unwrap().error.unwrap().code, code);
        }
        let reply = handle(r#"{"jsonrpc":"2.0","method":"tools/call","id":5,"params":{"name":"rust_context","arguments":{"kind":"symbol"}}}"#).await.unwrap();
        let result = reply.result.unwrap();
        assert_eq!(result["isError"], true);
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(body["error"]["message"].is_string());
    }

    #[test]
    fn validates_tool_arguments_and_routes_with_the_client_context() {
        let root = Some(Path::new("/default"));
        for args in [
            json!({"command":"test"}),
            json!({"env":{"CC":"bad"}}),
            json!({"lockfile_mode":"unlocked"}),
            json!({"full":"true"}),
            json!({"full":null}),
        ] {
            assert!(tool_request("rust_check", args, root).is_err());
        }
        let (req, _) = tool_request(
            "rust_workspace",
            json!({"action":"trust","root":"/other","trusted":false}),
            root,
        )
        .unwrap();
        assert_eq!(req.params["root"], "/other");
        assert_eq!(req.params["trusted"], false);
        let (check, full) = tool_request(
            "rust_check",
            json!({"min_level":"L2","touched_paths":["a.rs"]}),
            root,
        )
        .unwrap();
        assert!(!full);
        assert_eq!(check.params["root"], "/default");
        assert_eq!(check.params["touched_paths"][0], "a.rs");
        let (test, _) = tool_request(
            "rust_test",
            json!({"mode":"affected","linker":"lld","codegen":"cranelift"}),
            root,
        )
        .unwrap();
        assert_eq!(test.method, "tests.run");
        assert_eq!(test.params["mode"], "affected");
        assert_eq!(test.params["linker"], "lld");
        assert_eq!(test.params["codegen"], "cranelift");
        assert!(tool_request("rust_test", json!({"linker":"sh"}), root).is_err());
        assert!(tool_request("rust_test", json!({"codegen":"gcc"}), root).is_err());
        assert_eq!(
            tool_request("rust_logs", json!({"action":"cancel"}), root)
                .unwrap()
                .0
                .method,
            "job.cancel"
        );
        for kind in ["symbol", "references", "implementations", "expand_macro"] {
            let (req, _) = tool_request(
                "rust_context",
                json!({"kind":kind,"file":"lib.rs","line":1,"col":5}),
                root,
            )
            .unwrap();
            assert_eq!(req.method, format!("context.{kind}"));
            assert_eq!(req.params["col"], 5);
        }
        let (effects, full) = tool_request(
            "rust_context",
            json!({"kind":"effects","file":"lib.rs","symbol":"load","full":true}),
            root,
        )
        .unwrap();
        assert!(full);
        assert_eq!(effects.method, "effects.inspect");
        assert_eq!(effects.params["symbol"], "load");
        assert!(effects.params.get("full").is_none());
        assert!(
            tool_request(
                "rust_context",
                json!({"kind":"effects","file":"lib.rs","col":0}),
                root
            )
            .is_err()
        );
    }

    #[test]
    fn context_outline_accepts_one_nonempty_file_or_path_and_sends_path() {
        for key in ["file", "path"] {
            let query = json!({"kind":"outline",(key):"src/lib.rs"});
            let (single, _) = tool_request("rust_context", query.clone(), None).unwrap();
            assert_eq!(single.method, "context.outline");
            assert_eq!(single.params["path"], "src/lib.rs");
            assert!(single.params.get("file").is_none());

            let args = json!({"kind":"batch","queries":[query]});
            let (batch, _) = tool_request("rust_context", args, None).unwrap();
            assert_eq!(batch.method, "context.batch");
            assert_eq!(
                batch.params["queries"],
                json!([{"kind":"outline","path":"src/lib.rs"}])
            );
        }
        for (query, message) in [
            (
                json!({"kind":"outline","file":"a.rs","path":"a.rs"}),
                "duplicate field",
            ),
            (json!({"kind":"outline","file":""}), "must not be empty"),
            (json!({"kind":"outline","path":""}), "must not be empty"),
            (json!({"kind":"outline","file":" "}), "must not be empty"),
            (json!({"kind":"outline","path":" "}), "must not be empty"),
        ] {
            let batch = json!({"kind":"batch","queries":[query]});
            for args in [query, batch] {
                let err = tool_request("rust_context", args.clone(), None).unwrap_err();
                assert!(err.to_string().contains(message), "{args}: {err}");
            }
        }
    }

    #[test]
    fn context_routes_symbols_and_optional_hints_without_inventing_coordinates() {
        for (kind, symbol) in [
            ("symbol", "Config::secret"),
            ("references", "Config::secret"),
            ("implementations", "Handler"),
            ("expand_macro", "make_handler"),
            ("rename", "Config::old"),
            ("effects", "load"),
        ] {
            for (file, line) in [
                (None, None),
                (Some("src/config.rs"), None),
                (Some("src/config.rs"), Some(42)),
            ] {
                let name = if file.is_some() && kind == "references" {
                    "secret"
                } else {
                    symbol
                };
                let mut args = json!({"kind":kind,"symbol":name});
                if let Some(path) = file {
                    args["file"] = json!(path);
                }
                if let Some(n) = line {
                    args["line"] = json!(n);
                }
                if kind == "rename" {
                    args["new_name"] = json!("new_field");
                }
                let (req, _) = tool_request("rust_context", args.clone(), None)
                    .unwrap_or_else(|e| panic!("{args}: {e}"));
                if kind == "effects" {
                    assert_eq!(req.method, "effects.inspect");
                } else {
                    assert_eq!(req.method, format!("context.{kind}"));
                }
                assert_eq!(req.params["file"], json!(file));
                assert_eq!(req.params["line"], json!(line));
                assert!(req.params["col"].is_null());
                assert_eq!(req.params["symbol"], name);
                if kind == "rename" {
                    assert_eq!(req.params["new_name"], "new_field");
                    assert_eq!(req.params["apply"], false);
                }
            }
        }
        for args in [
            json!({"kind":"references","symbol":"secret","limit":3}),
            json!({"kind":"implementations","symbol":"Handler","limit":10}),
            json!({"kind":"rename","symbol":"Config::old","new_name":"new_field","apply":true}),
            json!({"kind":"effects","file":"lib.rs"}),
            json!({"kind":"effects","file":"lib.rs","line":1,"col":2}),
            json!({"kind":"effects","file":"lib.rs","line":1,"col":2,"symbol":"load"}),
        ] {
            let (req, _) = tool_request("rust_context", args.clone(), None).unwrap();
            for (key, value) in args.as_object().unwrap() {
                if key != "kind" {
                    assert_eq!(&req.params[key], value, "{args}: {key}");
                }
            }
        }
    }

    #[test]
    fn context_rejects_incomplete_targets_and_arguments_for_other_kinds() {
        for (args, message) in [
            (json!({"kind":"symbol"}), "provide a symbol"),
            (
                json!({"kind":"references","file":"lib.rs","line":1}),
                "provide a symbol",
            ),
            (
                json!({"kind":"implementations","file":"lib.rs"}),
                "provide a symbol",
            ),
            (
                json!({"kind":"expand_macro","symbol":"  "}),
                "symbol must not be empty",
            ),
            (
                json!({"kind":"references","symbol":"secret","file":""}),
                "file must not be empty",
            ),
            (
                json!({"kind":"references","symbol":"secret","line":1}),
                "line requires file",
            ),
            (
                json!({"kind":"symbol","file":"lib.rs","col":1}),
                "col requires line",
            ),
            (
                json!({"kind":"rename","symbol":"old","file":"lib.rs"}),
                "requires new_name",
            ),
            (
                json!({"kind":"rename","symbol":"old","new_name":" "}),
                "new_name must not be empty",
            ),
            (
                json!({"kind":"rename","symbol":"old","file":"lib.rs","line":1,"col":1,"new_name":"new"}),
                "not both",
            ),
            (json!({"kind":"effects"}), "requires a file or symbol"),
            (
                json!({"kind":"effects","symbol":"load","line":1}),
                "line requires file",
            ),
            (
                json!({"kind":"effects","file":"lib.rs","col":2}),
                "col requires line",
            ),
            (
                json!({"kind":"effects","symbol":""}),
                "symbol must not be empty",
            ),
        ] {
            let error = tool_request("rust_context", args.clone(), None).unwrap_err();
            assert!(error.to_string().contains(message), "{args}: {error}");
        }
        for args in [
            json!({"kind":"symbol","symbol":"Foo","file":"lib.rs","line":0}),
            json!({"kind":"references","symbol":"Foo","apply":true}),
            json!({"kind":"references","symbol":"Foo","query":"A"}),
            json!({"kind":"implementations","symbol":"Foo","new_name":"Bar"}),
            json!({"kind":"expand_macro","symbol":"foo","limit":1}),
            json!({"kind":"rename","symbol":"old","new_name":"new","limit":1}),
            json!({"kind":"effects","symbol":"load","apply":true}),
            json!({"kind":"outline","path":"lib.rs","symbol":"Foo"}),
            json!({"kind":"search_api","query":"Foo","symbol":"Foo"}),
        ] {
            assert!(
                tool_request("rust_context", args.clone(), None).is_err(),
                "{args}"
            );
        }
    }

    #[test]
    fn context_batch_routes_read_only_queries_and_retains_item_errors_as_data() {
        let args = json!({
            "kind":"batch", "root":"/repo", "full":true,
            "queries":[
                {"kind":"symbol","symbol":"Config","file":"src/lib.rs","line":10},
                {"kind":"references","file":"src/lib.rs","line":10,"col":2,"limit":5},
                {"kind":"implementations","symbol":"Handler"},
                {"kind":"outline","path":"src/lib.rs"},
                {"kind":"search_api","query":"Watch","include_deps":false,"limit":4},
                {"kind":"expand_macro","symbol":"my_macro"},
                {"kind":"effects","file":"src/lib.rs","line":10,"col":2,"symbol":"load"},
                {"kind":"effects","file":"src/lib.rs"}
            ]
        });
        let (req, full) =
            tool_request("rust_context", args.clone(), Some(Path::new("/default"))).unwrap();
        assert!(full);
        assert_eq!(req.method, "context.batch");
        assert_eq!(req.params["root"], "/repo");
        assert!(req.params.get("kind").is_none() && req.params.get("full").is_none());
        for (i, query) in args["queries"].as_array().unwrap().iter().enumerate() {
            for (key, value) in query.as_object().unwrap() {
                assert_eq!(req.params["queries"][i][key], *value);
            }
        }
        let mut raw =
            json!({"revision_id":2,"results":[{"kind":"symbol","ok":false,"error":"not found"}]});
        for full in [false, true] {
            assert_eq!(tool_result(&req, raw.clone(), full)["isError"], false);
        }
        raw["results"].as_array_mut().unwrap().push(json!({
            "kind":"references","ok":true,"result":{"revision_id":2,"locations":[]}
        }));
        assert_eq!(tool_result(&req, raw, false)["isError"], false);
    }

    #[test]
    fn context_batch_rejects_cross_kind_fields_bad_sizes_and_invalid_targets() {
        let valid = json!({"kind":"symbol","symbol":"Config"});
        for args in [
            json!({"kind":"batch"}),
            json!({"kind":"batch","queries":valid}),
            json!({"kind":"batch","queries":[]}),
            json!({"kind":"batch","queries":vec![valid.clone(); MAX_CONTEXT_BATCH+1]}),
            json!({"kind":"batch","queries":[valid],"symbol":"Config"}),
            json!({"kind":"batch","queries":[valid],"apply":false}),
            json!({"kind":"batch","queries":[valid],"limit":3}),
            json!({"kind":"symbol","symbol":"Config","queries":[valid]}),
        ] {
            assert!(
                tool_request("rust_context", args.clone(), None).is_err(),
                "{args}"
            );
        }
        for bad in [
            json!(1),
            json!({}),
            json!({"kind":"batch","queries":[valid]}),
            json!({"kind":"rename","symbol":"old","new_name":"new"}),
            json!({"kind":"outline","path":" "}),
            json!({"kind":"search_api","query":""}),
            json!({"kind":"search_api","query":"x","limit":-1}),
            json!({"kind":"symbol","symbol":"Foo","file":null}),
            json!({"kind":"symbol","symbol":"Foo","root":"/other"}),
            json!({"kind":"symbol","symbol":"Foo","limit":3}),
            json!({"kind":"symbol","symbol":"Foo","file":"lib.rs","line":1,"col":1}),
            json!({"kind":"symbol","symbol":"Foo","file":"lib.rs","line":0}),
            json!({"kind":"references","symbol":" "}),
            json!({"kind":"references","symbol":"Foo","line":1}),
            json!({"kind":"references","symbol":"Foo","apply":false}),
            json!({"kind":"implementations","file":"lib.rs","line":2}),
            json!({"kind":"expand_macro","file":"lib.rs","col":2}),
            json!({"kind":"effects"}),
            json!({"kind":"effects","file":" "}),
            json!({"kind":"effects","file":"lib.rs","line":1,"col":0}),
        ] {
            let args = json!({"kind":"batch","queries":[valid,bad]});
            let error = tool_request("rust_context", args, None).unwrap_err();
            assert!(error.to_string().contains("queries[1]"), "{bad}: {error}");
        }
    }

    #[test]
    fn test_runner_options_are_validated_and_forwarded_verbatim() {
        let args =
            json!({"test_threads":1, "no_hooks":true, "extra_args":["--skip","with spaces"]});
        let (req, _) = tool_request("rust_test", args.clone(), None).unwrap();
        assert_eq!(req.method, "tests.run");
        for key in ["test_threads", "no_hooks", "extra_args"] {
            assert_eq!(req.params[key], args[key]);
        }
        for bad in [
            json!({"test_threads":0}),
            json!({"test_threads":-1}),
            json!({"extra_args":["--skip",1]}),
            json!({"no_hooks":"true"}),
        ] {
            assert!(tool_request("rust_test", bad, None).is_err());
        }
    }

    #[test]
    fn rename_requires_a_name_and_only_applies_when_requested() {
        let args = json!({"kind":"rename","file":"lib.rs","line":3,"col":7,"new_name":"run"});
        for apply in [false, true] {
            let mut input = args.clone();
            if apply {
                input["apply"] = json!(true);
            }
            let (req, _) = tool_request("rust_context", input, None).unwrap();
            assert_eq!(req.method, "context.rename");
            assert_eq!(req.params["apply"], apply);
            for key in ["file", "line", "col", "new_name"] {
                assert_eq!(req.params[key], args[key]);
            }
        }
        for bad in [
            json!({"kind":"rename","file":"lib.rs","line":1,"col":1}),
            json!({"kind":"rename","file":"lib.rs","line":1,"col":1,"new_name":" "}),
            json!({"kind":"rename","file":"lib.rs","line":0,"col":1,"new_name":"run"}),
            json!({"kind":"rename","file":"lib.rs","line":1,"col":1,"new_name":"run","apply":"true"}),
            json!({"kind":"symbol","file":"lib.rs","line":1,"col":1,"apply":true}),
        ] {
            assert!(
                tool_request("rust_context", bad.clone(), None).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn verify_routes_discovery_and_only_accepts_matching_run_arguments() {
        let root = Some(Path::new("/default"));
        let (req, full) = tool_request(
            "rust_verify",
            json!({
                "action":"discover", "packages":["api"], "root":"/repo", "full":true
            }),
            root,
        )
        .unwrap();
        assert!(full);
        assert_eq!(req.method, "verify.discover");
        assert_eq!(req.params["packages"], json!(["api"]));
        assert_eq!(req.params["root"], "/repo");
        assert!(req.params.get("action").is_none());
        for mut args in [
            json!({"kind":"miri"}),
            json!({"kind":"sanitizer","sanitizer":"address"}),
            json!({"kind":"mutants","files":["src/lib.rs"]}),
            json!({"kind":"harness","harness_kind":"loom","cases":20}),
        ] {
            args["action"] = json!("run");
            args["timeout_ms"] = json!(90);
            args["target"] = json!("lock");
            args["packages"] = json!(["lib"]);
            let (req, full) = tool_request("rust_verify", args.clone(), root).unwrap();
            assert!(!full);
            assert_eq!(req.method, "verify.run");
            assert_eq!(req.params["root"], "/default");
            for (key, val) in args.as_object().unwrap() {
                if key != "action" {
                    assert_eq!(&req.params[key], val);
                }
            }
        }
        for value in [
            json!({}),
            json!({"action":"list"}),
            json!({"action":"run"}),
            json!({"action":"discover","kind":"miri"}),
            json!({"action":"discover","packages":"lib"}),
            json!({"action":"run","kind":"clippy"}),
            json!({"action":"run","kind":"miri","sanitizer":"address"}),
            json!({"action":"run","kind":"miri","files":["a.rs"]}),
            json!({"action":"run","kind":"miri","files":[]}),
            json!({"action":"run","kind":"mutants","cases":2}),
            json!({"action":"run","kind":"sanitizer","sanitizer":"memory"}),
            json!({"action":"run","kind":"sanitizer","harness_kind":"kani"}),
            json!({"action":"run","kind":"harness","harness_kind":"custom"}),
            json!({"action":"run","kind":"harness","cases":0}),
            json!({"action":"run","kind":"harness","timeout_ms":-1}),
            json!({"action":"run","kind":"harness","env":{}}),
            json!({"action":"run","kind":"miri","touched_paths":[]}),
        ] {
            assert!(
                tool_request("rust_verify", value.clone(), root).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn docs_dispatches_all_actions_with_scoped_defaults() {
        let root = Some(Path::new("/default"));
        for (args, method, expected) in [
            (
                json!({"action":"capabilities"}),
                "docs.capabilities",
                json!({"include_self":true,"include_rust":true}),
            ),
            (
                json!({"action":"capabilities","include_self":false,"include_rust":true}),
                "docs.capabilities",
                json!({"include_self":false,"include_rust":true}),
            ),
            (
                json!({"action":"capabilities","include_rust":false}),
                "docs.capabilities",
                json!({"include_self":true,"include_rust":false}),
            ),
            (
                json!({"action":"crates"}),
                "docs.crates",
                json!({"include_deps":true,"include_std":true}),
            ),
            (
                json!({"action":"crates","include_deps":false,"include_std":false}),
                "docs.crates",
                json!({"include_deps":false,"include_std":false}),
            ),
            (
                json!({"action":"item","path":"std::sync::OnceLock"}),
                "docs.item",
                json!({"path":"std::sync::OnceLock","include_full_docs":false,"max_children":null}),
            ),
            (
                json!({"action":"search","query":"watch channel"}),
                "docs.search",
                json!({"query":"watch channel","include_deps":true,"include_std":false}),
            ),
            (
                json!({"action":"search","query":"init","crate_name":"std","include_deps":false,"include_std":true,"limit":2}),
                "docs.search",
                json!({"query":"init","crate_name":"std","include_deps":false,"include_std":true,"limit":2}),
            ),
        ] {
            let (req, full) = tool_request("rust_docs", args, root).unwrap();
            assert!(!full);
            assert_eq!(req.method, method);
            assert_eq!(req.params["root"], "/default");
            assert!(req.params.get("action").is_none());
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&req.params[key], value, "{method}: {key}");
            }
        }
    }

    #[test]
    fn docs_paths_batch_for_both_item_actions_including_singleton_arrays() {
        for action in ["items", "item"] {
            for paths in [json!(["pkg::A"]), json!(["pkg@1.0.0::B", "pkg@2.0.0::A"])] {
                let (req, full) = tool_request(
                    "rust_docs",
                    json!({
                        "action":action, "paths":paths, "limit":3, "full":true
                    }),
                    None,
                )
                .unwrap();
                assert!(full);
                assert_eq!(req.method, "docs.items");
                assert_eq!(req.params["paths"], paths);
                assert_eq!(req.params["max_children"], 3);
                assert_eq!(req.params["include_full_docs"], true);
                assert!(req.params.get("path").is_none());
            }
        }
    }

    #[test]
    fn docs_item_full_requests_unabridged_docs_and_returns_the_raw_response() {
        let raw = json!({
            "revision_id":42, "found":true,
            "item":{"path":"tokio::sync::watch::Sender","kind":"struct","crate_name":"tokio",
                    "crate_version":"1.40.0","origin":"dependency","docs":"Sends values."}
        });
        for full in [false, true] {
            let (req, raw_output) = tool_request(
                "rust_docs",
                json!({"action":"item","path":"tokio::sync::watch::Sender","limit":5,"root":"/repo","full":full}),
                Some(Path::new("/default")),
            ).unwrap();
            assert_eq!(req.params["root"], "/repo");
            assert_eq!(req.params["max_children"], 5);
            assert_eq!(req.params["include_full_docs"], full);
            assert!(req.params.get("limit").is_none() && req.params.get("full").is_none());
            let result = tool_result(&req, raw.clone(), raw_output);
            assert_eq!(result["isError"], false);
            let body: Value =
                serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
            if full {
                assert_eq!(body, raw);
            } else {
                assert_eq!(body["rev"], 42);
                assert_eq!(body["docs"], "Sends values.");
            }
        }
    }

    #[test]
    fn docs_rejects_missing_invalid_and_cross_action_arguments() {
        for args in [
            json!({}),
            json!({"action":"list"}),
            json!({"action":"item"}),
            json!({"action":"item","path":" "}),
            json!({"action":"item","path":"std","include_std":false}),
            json!({"action":"item","path":"std","limit":-1}),
            json!({"action":"item","path":"std","include_full_docs":true}),
            json!({"action":"items","path":"std"}),
            json!({"action":"item","paths":["std"],"path":"std"}),
            json!({"action":"items","paths":[]}),
            json!({"action":"items","paths":vec!["std";33]}),
            json!({"action":"item","paths":["std"," "]}),
            json!({"action":"items","paths":["std",1]}),
            json!({"action":"search","query":"x","paths":["std"]}),
            json!({"action":"capabilities","include_self":"false"}),
            json!({"action":"crates","query":"watch"}),
            json!({"action":"search"}),
            json!({"action":"search","query":"","crate_name":"std"}),
            json!({"action":"search","query":"sync","crate_name":" "}),
            json!({"action":"search","query":"watch","env":{}}),
        ] {
            assert!(
                tool_request("rust_docs", args.clone(), None).is_err(),
                "{args}"
            );
        }
    }

    #[test]
    fn verify_results_separate_completed_findings_from_execution_errors() {
        let (req, _) =
            tool_request("rust_verify", json!({"action":"run","kind":"miri"}), None).unwrap();
        for status in [
            "passed",
            "failed",
            "build_error",
            "timed_out",
            "superseded",
            "untrusted_workspace",
            "tool_unavailable",
            "no_targets",
        ] {
            let reply = json!({
                "revision_id":1,"kind":"miri","tool":"miri","status":status,
                "summary":{"checked":1,"passed":1,"failed":0,"skipped":0,"duration_ms":50}
            });
            let expected_is_error = !matches!(status, "passed" | "failed");
            for full in [false, true] {
                let data = tool_result(&req, reply.clone(), full);
                assert_eq!(data["isError"], expected_is_error, "{status}");
            }
        }
    }

    #[test]
    fn check_and_test_results_separate_completed_failures_from_incomplete_or_tool_errors() {
        let (check_req, _) = tool_request("rust_check", json!({}), None).unwrap();
        for (status, expected_is_error) in [
            ("ok", false),
            ("failed", false),
            ("build_error", true),
            ("lockfile_out_of_date", true),
            ("superseded", true),
            ("timeout", true),
            ("untrusted_workspace", true),
        ] {
            let reply = json!({
                "check_spec_id":"spec",
                "requested_revision":2,
                "current_revision":2,
                "scope":"workspace",
                "completeness":"workspace",
                "source":"L2",
                "authoritative":true,
                "status":status,
                "summary":{"errors": u32::from(status == "failed"), "warnings":0, "total_before_limit": u32::from(status == "failed")},
                "diagnostics":[],
                "duration_ms":12,
                "from_cache":false
            });
            for full in [false, true] {
                let data = tool_result(&check_req, reply.clone(), full);
                assert_eq!(data["isError"], expected_is_error, "{status} full={full}");
            }
        }

        let (req, _) = tool_request("rust_test", json!({}), None).unwrap();
        let mut value = json!({
            "revision_id":5, "check_spec_id":"abc", "backend":"cargo-test",
            "complete":false, "tests":[],
            "summary":{"passed":1,"failed":0,"timed_out":0,"skipped":0,"duration_ms":25}
        });
        for (complete, no_matches, failed) in [
            (false, false, 0),
            (true, false, 0),
            (true, false, 1),
            (true, true, 0),
        ] {
            value["complete"] = json!(complete);
            value["no_matches"] = json!(no_matches);
            value["summary"]["passed"] = json!(u32::from(!no_matches && failed == 0));
            value["summary"]["failed"] = json!(failed);
            let ok = complete && !no_matches && failed == 0;
            let expected_is_error = !complete || no_matches;
            for full in [false, true] {
                let result = tool_result(&req, value.clone(), full);
                assert_eq!(result["isError"], expected_is_error);
                let body: Value =
                    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
                if full {
                    assert_eq!(body, value);
                } else {
                    assert_eq!(body["rev"], 5);
                    assert_eq!(body["ok"], ok);
                    assert!(body.get("summary").is_none());
                }
            }
        }
    }
}
