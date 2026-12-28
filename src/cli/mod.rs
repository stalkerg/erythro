//! `erythro` CLI and MCP stdio facade.
mod args;
mod batch;
mod client;
mod doctor;
mod mcp;
mod output;
mod setup;
#[cfg(test)]
mod tests;

use std::process::ExitCode;

use anyhow::Result;
use clap::{CommandFactory, Parser};
use serde_json::json;

use crate::launch;
use crate::protocol::default_socket_path;

pub(crate) use args::{Cli, Command, Context, Daemon, DocsAction, LINKERS, MAX_DOC_PATHS};
pub(crate) use batch::batch_request;
use client::capture_client_context;

async fn run(cli: Cli) -> Result<ExitCode> {
    let socket = cli.socket.unwrap_or_else(default_socket_path);
    let command = match cli.command {
        Command::Doctor => return doctor::run(&socket, cli.pretty).await,
        Command::Setup(setup) => return setup.run(&socket, cli.root, cli.pretty).await,
        Command::Mcp => {
            mcp::serve(&socket, cli.root).await?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Daemon(Daemon::Start {
            lanes_dir,
            trust_file,
            debounce_ms,
            jobs,
        }) => {
            launch::start_daemon(socket, lanes_dir, trust_file, debounce_ms, jobs).await?;
            return Ok(ExitCode::SUCCESS);
        }
        command => command,
    };
    let req = command.request(capture_client_context(cli.root)?)?;
    let (result, ok) = match client::call(&socket, &req).await {
        Ok(result) => {
            let ok = client::succeeded(&req, &result);
            (result, ok)
        }
        Err(error) => {
            println!("{}", json!({"error":error}));
            return Ok(ExitCode::FAILURE);
        }
    };
    if cli.pretty {
        println!("{}", output::pretty(&req.method, result)?);
    } else if cli.full {
        println!("{result}");
    } else {
        println!("{}", output::compact(&req.method, result)?);
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(crate) fn entry() -> ExitCode {
    let cli = Cli::parse();
    // clap checks conflicts within each subcommand before propagating globals.
    // Also reject flags split across levels, e.g. --pretty check --full.
    if cli.pretty && (cli.full || matches!(cli.json, Some(None))) {
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--pretty cannot be combined with --full or --json",
            )
            .exit();
    }
    let mcp = matches!(cli.command, Command::Mcp);
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    // Only the daemon needs a pool. Keep short-lived shell invocations cheap.
    let mut runtime = if matches!(cli.command, Command::Daemon(Daemon::Start { .. })) {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    match runtime
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(run(cli)))
    {
        Ok(code) => code,
        Err(error) => {
            if mcp {
                eprintln!("{error:#}");
            } else {
                println!("{}", json!({"error": {"message":format!("{error:#}")}}));
            }
            ExitCode::FAILURE
        }
    }
}
