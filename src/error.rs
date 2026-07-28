//! Typed error surfaces.
//!
//! Every error type here exposes a stable `category()` string so operators and tests can assert on
//! a portable identifier instead of a human-readable message. The categories are the ones named in
//! SPEC.md sections 5.5, 10.6 and 11.4.

use std::path::PathBuf;

use thiserror::Error;

/// Workflow loading, parsing and prompt-rendering failures (SPEC.md section 5.5).
#[derive(Debug, Error)]
pub enum WorkflowError {
    /// `WORKFLOW.md` could not be read.
    #[error("missing_workflow_file: cannot read workflow file at {path}: {source}")]
    MissingWorkflowFile {
        /// Path that was attempted.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },

    /// The file could not be parsed (bad YAML, unterminated front matter, ...).
    #[error("workflow_parse_error: {message}")]
    WorkflowParseError {
        /// Human-readable detail.
        message: String,
    },

    /// Front matter parsed, but did not decode to a mapping.
    #[error(
        "workflow_front_matter_not_a_map: front matter must decode to a YAML mapping, got {found}"
    )]
    WorkflowFrontMatterNotAMap {
        /// The YAML kind that was found instead of a mapping.
        found: &'static str,
    },

    /// The prompt template failed to compile.
    #[error("template_parse_error: {message}")]
    TemplateParseError {
        /// Human-readable detail.
        message: String,
    },

    /// The prompt template failed to render (unknown variable, unknown filter, ...).
    #[error("template_render_error: {message}")]
    TemplateRenderError {
        /// Human-readable detail.
        message: String,
    },
}

impl WorkflowError {
    /// Stable, machine-comparable category identifier.
    pub fn category(&self) -> &'static str {
        match self {
            Self::MissingWorkflowFile { .. } => "missing_workflow_file",
            Self::WorkflowParseError { .. } => "workflow_parse_error",
            Self::WorkflowFrontMatterNotAMap { .. } => "workflow_front_matter_not_a_map",
            Self::TemplateParseError { .. } => "template_parse_error",
            Self::TemplateRenderError { .. } => "template_render_error",
        }
    }

    /// True when the error blocks new dispatches until an operator fixes the file.
    ///
    /// Per SPEC.md section 5.5, workflow read/YAML errors gate dispatch while template errors only
    /// fail the affected run attempt.
    pub fn blocks_dispatch(&self) -> bool {
        matches!(
            self,
            Self::MissingWorkflowFile { .. }
                | Self::WorkflowParseError { .. }
                | Self::WorkflowFrontMatterNotAMap { .. }
        )
    }
}

/// Configuration coercion/validation failures (SPEC.md sections 6.1 and 6.3).
#[derive(Debug, Error)]
pub enum ConfigError {
    /// A config value had the wrong YAML/JSON type.
    #[error("invalid_config_type: `{key}` must be {expected}, got {found}")]
    InvalidType {
        /// Dotted config key.
        key: String,
        /// What the config layer expected.
        expected: &'static str,
        /// What was actually present.
        found: String,
    },

    /// A config value was of the right type but outside the accepted range.
    #[error("invalid_config_value: `{key}` {message}")]
    InvalidValue {
        /// Dotted config key.
        key: String,
        /// Human-readable detail.
        message: String,
    },

    /// A REQUIRED config value was absent.
    #[error("missing_config_value: `{key}` is required ({message})")]
    Missing {
        /// Dotted config key.
        key: String,
        /// Human-readable detail.
        message: String,
    },

    /// A path value could not be normalized to an absolute path.
    #[error("invalid_config_path: `{key}` could not be resolved: {message}")]
    InvalidPath {
        /// Dotted config key.
        key: String,
        /// Human-readable detail.
        message: String,
    },
}

impl ConfigError {
    /// Stable, machine-comparable category identifier.
    pub fn category(&self) -> &'static str {
        match self {
            Self::InvalidType { .. } => "invalid_config_type",
            Self::InvalidValue { .. } => "invalid_config_value",
            Self::Missing { .. } => "missing_config_value",
            Self::InvalidPath { .. } => "invalid_config_path",
        }
    }
}

/// Issue tracker adapter failures (SPEC.md section 11.4).
#[derive(Debug, Error)]
pub enum TrackerError {
    /// `tracker.kind` names an adapter this build does not implement.
    #[error("unsupported_tracker_kind: {message}")]
    UnsupportedTrackerKind {
        /// Human-readable detail.
        message: String,
    },

    /// `tracker.provider` was rejected by the selected adapter.
    #[error("invalid_tracker_config: {message}")]
    InvalidTrackerConfig {
        /// Human-readable detail.
        message: String,
    },

    /// A documented secret resolved to nothing.
    #[error("missing_tracker_secret: {message}")]
    MissingTrackerSecret {
        /// Human-readable detail.
        message: String,
    },

    /// Transport failure talking to the provider.
    #[error("tracker_request: {message}")]
    TrackerRequest {
        /// Human-readable detail.
        message: String,
    },

    /// Non-success HTTP status (or provider equivalent).
    #[error("tracker_status: {message}")]
    TrackerStatus {
        /// Human-readable detail.
        message: String,
        /// Provider status code when available.
        status: Option<u16>,
    },

    /// Malformed or semantically invalid payload.
    #[error("tracker_response: {message}")]
    TrackerResponse {
        /// Human-readable detail.
        message: String,
    },

    /// Pagination integrity failure (cursor loop, page budget exhausted, ...).
    #[error("tracker_pagination: {message}")]
    TrackerPagination {
        /// Human-readable detail.
        message: String,
    },

    /// The provider signalled rate limiting.
    #[error("tracker_rate_limited: {message}")]
    TrackerRateLimited {
        /// Human-readable detail.
        message: String,
        /// Suggested wait before retrying, when the provider supplies one.
        retry_after_ms: Option<u64>,
    },

    /// The adapter does not implement an OPTIONAL write operation.
    ///
    /// Distinct from a failure: nothing went wrong, the capability simply does not exist. The
    /// console uses `TrackerCapabilities` to avoid offering these in the first place.
    #[error("unsupported_tracker_operation: {message}")]
    UnsupportedOperation {
        /// Human-readable detail.
        message: String,
    },
}

impl TrackerError {
    /// Stable, machine-comparable category identifier.
    pub fn category(&self) -> &'static str {
        match self {
            Self::UnsupportedTrackerKind { .. } => "unsupported_tracker_kind",
            Self::InvalidTrackerConfig { .. } => "invalid_tracker_config",
            Self::MissingTrackerSecret { .. } => "missing_tracker_secret",
            Self::TrackerRequest { .. } => "tracker_request",
            Self::TrackerStatus { .. } => "tracker_status",
            Self::TrackerResponse { .. } => "tracker_response",
            Self::TrackerPagination { .. } => "tracker_pagination",
            Self::TrackerRateLimited { .. } => "tracker_rate_limited",
            Self::UnsupportedOperation { .. } => "unsupported_tracker_operation",
        }
    }

    /// Whether retrying the same call soon could plausibly succeed.
    ///
    /// The orchestrator only relies on success vs. failure; this is operator-facing detail.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            Self::TrackerRequest { .. }
                | Self::TrackerStatus { .. }
                | Self::TrackerRateLimited { .. }
                | Self::TrackerPagination { .. }
        )
    }
}

/// Coding-agent session failures (SPEC.md section 10.6).
#[derive(Debug, Error)]
pub enum AgentError {
    /// The launcher shell or the configured `codex.command` could not be started.
    #[error("codex_not_found: {message}")]
    CodexNotFound {
        /// Human-readable detail.
        message: String,
    },

    /// Safety invariant violated: the requested cwd is not the per-issue workspace.
    #[error("invalid_workspace_cwd: {message}")]
    InvalidWorkspaceCwd {
        /// Human-readable detail.
        message: String,
    },

    /// A request/response exchange exceeded `codex.read_timeout_ms`.
    #[error("response_timeout: {message}")]
    ResponseTimeout {
        /// Human-readable detail.
        message: String,
    },

    /// A turn stream went silent for longer than `codex.turn_timeout_ms`.
    #[error("turn_timeout: {message}")]
    TurnTimeout {
        /// Human-readable detail.
        message: String,
    },

    /// The app-server subprocess exited while a request or turn was in flight.
    #[error("port_exit: {message}")]
    PortExit {
        /// Human-readable detail.
        message: String,
    },

    /// The app-server returned a JSON-RPC error response.
    #[error("response_error: {message}")]
    ResponseError {
        /// Human-readable detail.
        message: String,
    },

    /// The app-server reported `turn/failed`.
    #[error("turn_failed: {message}")]
    TurnFailed {
        /// Human-readable detail.
        message: String,
    },

    /// The app-server reported `turn/cancelled`.
    #[error("turn_cancelled: {message}")]
    TurnCancelled {
        /// Human-readable detail.
        message: String,
    },

    /// The agent asked for operator input; this implementation fails such turns (see SECURITY.md).
    #[error("turn_input_required: {message}")]
    TurnInputRequired {
        /// Human-readable detail.
        message: String,
    },

    /// The run was cancelled by the orchestrator (reconciliation, stall, or shutdown).
    #[error("cancelled: {message}")]
    Cancelled {
        /// Human-readable detail.
        message: String,
    },
}

impl AgentError {
    /// Stable, machine-comparable category identifier.
    pub fn category(&self) -> &'static str {
        match self {
            Self::CodexNotFound { .. } => "codex_not_found",
            Self::InvalidWorkspaceCwd { .. } => "invalid_workspace_cwd",
            Self::ResponseTimeout { .. } => "response_timeout",
            Self::TurnTimeout { .. } => "turn_timeout",
            Self::PortExit { .. } => "port_exit",
            Self::ResponseError { .. } => "response_error",
            Self::TurnFailed { .. } => "turn_failed",
            Self::TurnCancelled { .. } => "turn_cancelled",
            Self::TurnInputRequired { .. } => "turn_input_required",
            Self::Cancelled { .. } => "cancelled",
        }
    }
}

/// Workspace lifecycle failures (SPEC.md sections 9 and 14.1).
#[derive(Debug, Error)]
pub enum WorkspaceError {
    /// The workspace root or per-issue directory could not be created.
    #[error("workspace_create_failed: {message}")]
    CreateFailed {
        /// Human-readable detail.
        message: String,
    },

    /// Safety invariant 2 violated: resolved path escaped the workspace root.
    #[error("workspace_outside_root: {message}")]
    OutsideRoot {
        /// Human-readable detail.
        message: String,
    },

    /// The workspace location exists but is not a directory.
    #[error("workspace_not_a_directory: {message}")]
    NotADirectory {
        /// Human-readable detail.
        message: String,
    },

    /// A fatal hook (`after_create` / `before_run`) failed or timed out.
    #[error("workspace_hook_failed: {message}")]
    HookFailed {
        /// Human-readable detail.
        message: String,
    },
}

impl WorkspaceError {
    /// Stable, machine-comparable category identifier.
    pub fn category(&self) -> &'static str {
        match self {
            Self::CreateFailed { .. } => "workspace_create_failed",
            Self::OutsideRoot { .. } => "workspace_outside_root",
            Self::NotADirectory { .. } => "workspace_not_a_directory",
            Self::HookFailed { .. } => "workspace_hook_failed",
        }
    }
}

/// Anything that can make a single worker attempt fail.
///
/// The orchestrator only distinguishes success from failure, but the category is carried into logs
/// and the retry queue so operators can see *why* a run is backing off.
#[derive(Debug, Error)]
pub enum AttemptError {
    /// Workspace preparation failed.
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    /// Prompt construction failed.
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    /// The coding-agent session failed.
    #[error(transparent)]
    Agent(#[from] AgentError),
    /// A tracker read needed by the worker loop failed.
    #[error(transparent)]
    Tracker(#[from] TrackerError),
}

impl AttemptError {
    /// Stable, machine-comparable category identifier.
    pub fn category(&self) -> &'static str {
        match self {
            Self::Workspace(e) => e.category(),
            Self::Workflow(e) => e.category(),
            Self::Agent(e) => e.category(),
            Self::Tracker(e) => e.category(),
        }
    }

    /// True when the failure was an orchestrator-initiated cancellation rather than a fault.
    pub fn is_cancellation(&self) -> bool {
        matches!(self, Self::Agent(AgentError::Cancelled { .. }))
    }
}

/// Reasons dispatch preflight validation (SPEC.md section 6.3) can fail.
#[derive(Debug, Error)]
pub enum ValidationError {
    /// The workflow file could not be loaded or parsed.
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    /// The typed config layer rejected a value.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The tracker adapter could not be constructed from `tracker.provider`.
    #[error(transparent)]
    Tracker(#[from] TrackerError),
}

impl ValidationError {
    /// Stable, machine-comparable category identifier.
    pub fn category(&self) -> &'static str {
        match self {
            Self::Workflow(e) => e.category(),
            Self::Config(e) => e.category(),
            Self::Tracker(e) => e.category(),
        }
    }
}
