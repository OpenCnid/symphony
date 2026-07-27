//! Symphony -- a Rust implementation of the Symphony service specification.
//!
//! Symphony is a long-running automation service that continuously reads work from a configured
//! issue tracker, creates an isolated workspace for each issue, and runs a coding agent session for
//! that issue inside the workspace.
//!
//! The module layout mirrors the abstraction levels in SPEC.md section 3.2:
//!
//! * [`workflow`] + [`config`] -- policy and configuration layers (`WORKFLOW.md`).
//! * [`orchestrator`] -- coordination layer (poll loop, eligibility, concurrency, retries).
//! * [`workspace`] + [`hooks`] + [`agent`] -- execution layer.
//! * [`tracker`] -- integration layer (issue tracker adapters).
//! * [`logging`] + [`http`] -- observability layer.

pub mod agent;
pub mod config;
pub mod error;
pub mod hooks;
pub mod http;
pub mod logging;
pub mod model;
pub mod orchestrator;
pub mod shell;
pub mod template;
pub mod tracker;
pub mod util;
pub mod watch;
pub mod workflow;
pub mod workspace;

/// Client name reported to the Codex app-server during `initialize`.
pub const CLIENT_NAME: &str = "symphony-orchestrator";
/// Human-readable client title reported to the Codex app-server.
pub const CLIENT_TITLE: &str = "Symphony Orchestrator";
/// Client version reported to the Codex app-server.
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
