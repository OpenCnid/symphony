//! Agent Runner: workspace + prompt + coding-agent backend (SPEC.md sections 10.7 and 16.5).
//!
//! The execution layer is pluggable. SPEC.md section 10 targets the Codex app-server, which stays
//! the default; [`claude_code`] is an extension that drives the Claude Code CLI in headless mode.
//! Everything above this layer -- orchestration, workspaces, hooks, trackers, observability -- is
//! identical for both, because the spec's abstraction levels (section 3.2) keep the agent protocol
//! inside the execution layer.

pub mod bridge;
pub mod claude_code;
pub mod codex;
pub mod events;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use crate::config::{AgentKind, ServiceConfig};
use crate::error::{AgentError, AttemptError};
use crate::model::Issue;
use crate::template::{self, CONTINUATION_PROMPT};
use crate::tracker::TrackerAdapter;
use crate::util::Cancel;
use crate::workspace::WorkspaceManager;

pub use claude_code::ClaudeCodeSession;
pub use codex::CodexSession;
pub use events::{AgentEvent, AgentEventKind, TokenUsage};

/// Callback used to forward runtime events to the orchestrator.
pub type EventSink = Arc<dyn Fn(AgentEvent) + Send + Sync>;

/// Everything a backend needs to launch and drive one session.
pub struct SessionOptions {
    /// Effective configuration snapshot. Backends read their own section from it.
    pub config: Arc<ServiceConfig>,
    /// Absolute per-issue workspace path; also the agent's `cwd`.
    pub workspace_path: PathBuf,
    /// Workspace root, used to re-check the containment invariant before launch.
    pub workspace_root: PathBuf,
    /// Adapter bound to this session for provider-native tool execution.
    ///
    /// Bound once at startup: a workflow reload must never make an in-flight session advertise one
    /// provider and execute another (SPEC.md section 10.5).
    pub adapter: Arc<dyn TrackerAdapter>,
    /// The issue this session is working, used as provider-native tool context.
    pub issue: Issue,
    /// Where runtime events are delivered.
    pub on_event: EventSink,
}

/// Result of one streamed turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    /// The turn identity assigned by the backend.
    pub turn_id: String,
    /// `<thread_id>-<turn_id>`.
    pub session_id: String,
}

/// A live coding-agent session with an established thread.
///
/// One session spans many turns: the subprocess stays alive across continuation turns and is
/// stopped only when the worker run ends (SPEC.md section 10.3).
#[async_trait]
pub trait AgentSession: Send {
    /// Opaque thread identity reused by every continuation turn in this session.
    fn thread_id(&self) -> &str;

    /// Number of turns started within this worker lifetime.
    fn turn_count(&self) -> u32;

    /// OS process ID of the agent subprocess, when known.
    fn pid(&self) -> Option<String>;

    /// Start a turn and stream it to completion.
    async fn run_turn(
        &mut self,
        prompt: &str,
        issue: &Issue,
        cancel: &mut Cancel,
    ) -> Result<TurnOutcome, AgentError>;

    /// Terminate the subprocess and everything it spawned.
    async fn stop(self: Box<Self>);
}

/// Launch the backend selected by `agent.kind`.
pub async fn start_session(options: SessionOptions) -> Result<Box<dyn AgentSession>, AgentError> {
    match options.config.agent.kind {
        AgentKind::Codex => Ok(Box::new(CodexSession::start(options).await?)),
        AgentKind::ClaudeCode => Ok(Box::new(ClaudeCodeSession::start(options).await?)),
    }
}

/// Everything one worker attempt needs.
///
/// The config, prompt template and adapter are snapshotted when the attempt is dispatched: a
/// workflow reload applies to future runs and must not mutate an in-flight session.
pub struct AttemptRequest {
    /// The issue this attempt is working on.
    pub issue: Issue,
    /// `None` on the first run, `Some(n >= 1)` on retries and continuations.
    pub attempt: Option<u32>,
    /// Effective configuration snapshot.
    pub config: Arc<ServiceConfig>,
    /// Prompt template snapshot.
    pub prompt_template: String,
    /// Tracker adapter bound to this session.
    pub adapter: Arc<dyn TrackerAdapter>,
    /// Workspace manager built from the same config snapshot.
    pub workspace_manager: WorkspaceManager,
    /// Where runtime events are delivered.
    pub on_event: EventSink,
}

/// What a completed attempt reports back to the orchestrator.
#[derive(Debug, Clone)]
pub struct AttemptSummary {
    /// Number of coding-agent turns started within this worker lifetime.
    pub turns: u32,
    /// Most recent issue snapshot the worker observed.
    pub last_issue: Issue,
}

/// Run one worker attempt end to end.
///
/// Follows SPEC.md section 16.5: prepare the workspace, run `before_run`, start one agent session,
/// then loop turns on that live thread while the tracker still says the issue is active and
/// routable, up to `agent.max_turns`. `after_run` always runs once the workspace exists.
pub async fn run_attempt(
    request: AttemptRequest,
    cancel: &mut Cancel,
) -> Result<AttemptSummary, AttemptError> {
    let identifier = request.issue.identifier.clone();

    let workspace = request
        .workspace_manager
        .create_for_issue(&identifier)
        .await?;

    request
        .workspace_manager
        .run_before_run(&workspace, &identifier)
        .await?;

    // Past this point the workspace exists and `after_run` must run whatever happens.
    let outcome = run_session(&request, &workspace.path, cancel).await;

    request
        .workspace_manager
        .run_after_run(&workspace, &identifier)
        .await;

    outcome
}

/// Start the agent session and drive its turn loop.
async fn run_session(
    request: &AttemptRequest,
    workspace_path: &std::path::Path,
    cancel: &mut Cancel,
) -> Result<AttemptSummary, AttemptError> {
    let mut session = start_session(SessionOptions {
        config: Arc::clone(&request.config),
        workspace_path: workspace_path.to_path_buf(),
        workspace_root: request.config.workspace.root.clone(),
        adapter: Arc::clone(&request.adapter),
        issue: request.issue.clone(),
        on_event: Arc::clone(&request.on_event),
    })
    .await?;

    let result = turn_loop(request, session.as_mut(), cancel).await;
    session.stop().await;
    result
}

/// Run turns on one live thread until the issue stops being eligible or the turn budget runs out.
async fn turn_loop(
    request: &AttemptRequest,
    session: &mut dyn AgentSession,
    cancel: &mut Cancel,
) -> Result<AttemptSummary, AttemptError> {
    let max_turns = request.config.agent.max_turns;
    let active_states = &request.config.tracker.active_states;
    let required_labels = &request.config.tracker.required_labels;

    let mut issue = request.issue.clone();
    let mut turn_number: u32 = 1;

    loop {
        // Only the first turn carries the rendered task prompt; the thread already holds it
        // afterwards, so continuation turns send guidance instead (SPEC.md section 7.1).
        let prompt = if turn_number == 1 {
            template::render_prompt(&request.prompt_template, &issue, request.attempt)?
        } else {
            CONTINUATION_PROMPT.to_string()
        };

        session.run_turn(&prompt, &issue, cancel).await?;

        // Re-check the tracker before spending another turn on this issue.
        let refreshed = request
            .adapter
            .fetch_issues_by_ids(&[issue.id.clone()])
            .await?;
        let Some(next) = refreshed.into_iter().find(|i| i.id == issue.id) else {
            break;
        };
        issue = next;

        if !issue.state_matches(active_states) || !issue.is_routable(required_labels) {
            break;
        }
        if turn_number >= max_turns {
            break;
        }
        turn_number += 1;
    }

    Ok(AttemptSummary {
        turns: session.turn_count(),
        last_issue: issue,
    })
}
