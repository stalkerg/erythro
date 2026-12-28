//! Batch read-only context query parsing and shared target validation.

use std::path::Path;

use crate::protocol::{
    ClientContext, ContextBatchParams, ContextBatchQuery, MAX_CONTEXT_BATCH, RpcRequest,
};
use anyhow::{Context as _, Result, ensure};
use clap::Args;
use serde_json::{Value, json};

use crate::cli::client::request;

pub(crate) fn nonempty(name: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "{name} must not be empty");
    Ok(())
}

pub(crate) fn validate_target(
    file: Option<&Path>,
    line: Option<u32>,
    col: Option<u32>,
    symbol: Option<&str>,
    effects: bool,
) -> Result<()> {
    if let Some(path) = file {
        nonempty("file", &path.to_string_lossy())?;
    }
    if let Some(name) = symbol {
        nonempty("symbol", name)?;
    }
    ensure!(
        line != Some(0) && col != Some(0),
        "line and col are 1-based"
    );
    ensure!(col.is_none() || line.is_some(), "col requires line");
    ensure!(line.is_none() || file.is_some(), "line requires file");
    if effects {
        // Effects also supports a file alone or a position filtered by name.
        ensure!(
            file.is_some() || symbol.is_some(),
            "effects requires a file or symbol"
        );
    } else {
        ensure!(
            symbol.is_none() || col.is_none(),
            "use a symbol or exact file, line and col, not both"
        );
        ensure!(
            symbol.is_some() || col.is_some(),
            "provide a symbol (--symbol NAME) or 1-based file, line and col"
        );
    }
    Ok(())
}

#[derive(Args)]
#[group(required = true, multiple = false)]
pub(crate) struct Batch {
    /// Read-only lookups, e.g. symbol:Config refs:Config::secret impls:Handler.
    /// Also accepts outline:PATH, search:QUERY, expand:MACRO and effects:NAME.
    #[arg(value_name = "SPECS", value_parser = batch_spec)]
    specs: Vec<Value>,
    /// Use a JSON array of query objects instead of shorthand lookups.
    #[arg(long, value_name = "JSON_ARRAY")]
    json: Option<String>,
    /// Read the JSON array from standard input.
    #[arg(long)]
    stdin: bool,
}

fn batch_spec(spec: &str) -> Result<Value> {
    let (kind, target) = spec.split_once(':').context("expected KIND:TARGET")?;
    let (kind, key) = match kind {
        "outline" => ("outline", "path"),
        "search" | "search_api" => ("search_api", "query"),
        "refs" | "references" => ("references", "symbol"),
        "impls" | "implementations" => ("implementations", "symbol"),
        "expand" | "expand_macro" => ("expand_macro", "symbol"),
        "symbol" | "effects" => (kind, "symbol"),
        _ => anyhow::bail!("unknown read-only context kind: {kind}"),
    };
    Ok(json!({"kind":kind, (key):target}))
}

impl Batch {
    pub(crate) fn request(
        self,
        ctx: ClientContext,
        stdin: impl std::io::Read,
    ) -> Result<RpcRequest> {
        let queries = if self.stdin {
            serde_json::from_reader(stdin)?
        } else if let Some(json) = self.json {
            serde_json::from_str(&json)?
        } else {
            Value::Array(self.specs)
        };
        batch_request(ctx, queries)
    }
}

pub(crate) fn batch_request(ctx: ClientContext, queries: Value) -> Result<RpcRequest> {
    let Value::Array(queries) = queries else {
        anyhow::bail!("queries must be a JSON array");
    };
    ensure!(
        (1..=MAX_CONTEXT_BATCH).contains(&queries.len()),
        "expected 1 to {MAX_CONTEXT_BATCH} queries"
    );
    let queries = queries
        .into_iter()
        .enumerate()
        .map(|(i, value)| {
            batch_query(value).map_err(|error| anyhow::anyhow!("queries[{i}]: {error}"))
        })
        .collect::<Result<_>>()?;
    request("context.batch", ContextBatchParams { ctx, queries })
}

fn batch_query(value: Value) -> Result<ContextBatchQuery> {
    use ContextBatchQuery as Q;
    let item: Q = serde_json::from_value(value)?;
    match &item {
        Q::Outline { path } => nonempty("path", &path.to_string_lossy())?,
        Q::SearchApi { query, .. } => nonempty("query", query)?,
        Q::Symbol {
            file,
            line,
            col,
            symbol,
        }
        | Q::References {
            file,
            line,
            col,
            symbol,
            ..
        }
        | Q::Implementations {
            file,
            line,
            col,
            symbol,
            ..
        }
        | Q::ExpandMacro {
            file,
            line,
            col,
            symbol,
        }
        | Q::Effects {
            file,
            line,
            col,
            symbol,
        } => validate_target(
            file.as_deref(),
            *line,
            *col,
            symbol.as_deref(),
            matches!(item, Q::Effects { .. }),
        )?,
    }
    Ok(item)
}
