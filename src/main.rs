//! Symphony CLI and host lifecycle (SPEC.md section 17.7).
//!
//! ```text
//! symphony [OPTIONS] [path-to-WORKFLOW.md]
//! ```
//!
//! Exit codes: `0` on a clean start and shutdown, `1` when startup validation fails, `2` on a
//! usage error.

use std::path::PathBuf;
use std::process::ExitCode;

use symphony::orchestrator::{Orchestrator, OrchestratorHandle};
use symphony::{http, logging, watch, workflow};

/// Startup validation failed, or the host could not run.
const EXIT_STARTUP_FAILED: u8 = 1;
/// The command line could not be parsed.
const EXIT_USAGE: u8 = 2;

const USAGE: &str = "\
symphony -- orchestrate coding agents to get project work done

USAGE:
    symphony [OPTIONS] [path-to-WORKFLOW.md]

ARGS:
    <path-to-WORKFLOW.md>    Workflow file to run. Defaults to ./WORKFLOW.md

OPTIONS:
    --port <PORT>       Serve the dashboard and JSON API on PORT (loopback).
                        Overrides `server.port` from the workflow front matter.
                        Use 0 to request an ephemeral port.
    --log-file <PATH>   Mirror structured logs to PATH in addition to stderr.
    -h, --help          Print this help.
    -V, --version       Print the version.

ENVIRONMENT:
    SYMPHONY_LOG        Log filter, using `tracing` syntax (default: info).
";

/// Parsed command line.
struct Args {
    workflow_path: Option<PathBuf>,
    port: Option<u16>,
    log_file: Option<PathBuf>,
}

/// Outcome of argument parsing.
enum Parsed {
    Run(Args),
    /// Print text and exit zero (`--help`, `--version`).
    Print(String),
    /// Print text and exit with a usage error.
    Usage(String),
}

fn parse_args(argv: Vec<String>) -> Parsed {
    let mut args = Args {
        workflow_path: None,
        port: None,
        log_file: None,
    };
    let mut iter = argv.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Parsed::Print(USAGE.to_string()),
            "-V" | "--version" => {
                return Parsed::Print(format!("symphony {}", symphony::CLIENT_VERSION))
            }
            "--port" => match iter.next() {
                Some(value) => match value.parse::<u16>() {
                    Ok(port) => args.port = Some(port),
                    Err(_) => {
                        return Parsed::Usage(format!("`--port` expects 0..=65535, got `{value}`"))
                    }
                },
                None => return Parsed::Usage("`--port` requires a value".into()),
            },
            "--log-file" => match iter.next() {
                Some(value) => args.log_file = Some(PathBuf::from(value)),
                None => return Parsed::Usage("`--log-file` requires a value".into()),
            },
            other if other.starts_with('-') && other != "-" => {
                return Parsed::Usage(format!("unknown option `{other}`"))
            }
            other => {
                if args.workflow_path.is_some() {
                    return Parsed::Usage(format!("unexpected extra argument `{other}`"));
                }
                args.workflow_path = Some(PathBuf::from(other));
            }
        }
    }

    Parsed::Run(args)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1).collect()) {
        Parsed::Run(args) => args,
        Parsed::Print(text) => {
            println!("{text}");
            return ExitCode::SUCCESS;
        }
        Parsed::Usage(message) => {
            eprintln!("error: {message}\n\n{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    logging::init(args.log_file.as_deref());

    let workflow_path = workflow::resolve_path(args.workflow_path.as_deref());
    if !workflow_path.is_file() {
        // Distinguishing the two cases matters: a typo'd explicit path and a missing default are
        // very different operator mistakes.
        let hint = match args.workflow_path {
            Some(_) => format!("workflow file `{}` does not exist", workflow_path.display()),
            None => format!(
                "no `{}` in the current directory; pass an explicit path",
                workflow::DEFAULT_WORKFLOW_FILE
            ),
        };
        tracing::error!(outcome = "failed", reason = %hint, "startup failed");
        eprintln!("error: {hint}");
        return ExitCode::from(EXIT_STARTUP_FAILED);
    }

    let (orchestrator, handle) = match Orchestrator::start(workflow_path.clone()) {
        Ok(started) => started,
        Err(e) => {
            tracing::error!(
                outcome = "failed",
                category = e.category(),
                reason = %e,
                "startup validation failed"
            );
            eprintln!("error: startup validation failed: {e}");
            return ExitCode::from(EXIT_STARTUP_FAILED);
        }
    };

    // CLI `--port` overrides `server.port` when both are present (SPEC.md section 13.7).
    let port = args.port.or(orchestrator.config().server.port);
    let server = match port {
        Some(port) => match http::serve(port, handle.clone()).await {
            Ok(server) => Some(server),
            Err(e) => {
                tracing::error!(
                    outcome = "failed",
                    port,
                    reason = %e,
                    "http server could not bind"
                );
                eprintln!("error: could not bind HTTP port {port}: {e}");
                return ExitCode::from(EXIT_STARTUP_FAILED);
            }
        },
        None => None,
    };

    // Held for the process lifetime; dropping the watcher stops change detection.
    let _watcher = match watch::spawn(&workflow_path, handle.clone()) {
        Ok(watcher) => Some(watcher),
        Err(e) => {
            // Missing filesystem events only cost promptness: every poll tick re-validates too.
            tracing::warn!(
                outcome = "degraded",
                reason = %e,
                "workflow watch unavailable; falling back to per-tick reload"
            );
            None
        }
    };

    tokio::spawn(shutdown_signal(handle.clone()));

    tracing::info!(
        workflow = %workflow_path.display(),
        http = server
            .as_ref()
            .map(|s| s.local_addr.to_string())
            .unwrap_or_else(|| "disabled".into()),
        outcome = "completed",
        "symphony started"
    );

    orchestrator.run().await;

    if let Some(server) = server {
        server.shutdown();
    }
    ExitCode::SUCCESS
}

/// Ask the orchestrator to stop on Ctrl-C, or on SIGTERM where the platform has it.
async fn shutdown_signal(handle: OrchestratorHandle) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }

    tracing::info!(outcome = "detected", "shutdown signal received");
    handle.shutdown();
}
