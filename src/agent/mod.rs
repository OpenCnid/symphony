//! Agent Runner: workspace + prompt + app-server client (SPEC.md sections 10.7 and 16.5).

pub mod app_server;
pub mod events;

use std::sync::Arc;

use crate::config::ServiceConfig;
use crate::error::AttemptError;
use crate::model::Issue;
use crate::template::{self, CONTINUATION_PROMPT};
use crate::tracker::TrackerAdapter;
use crate::util::Cancel;
use crate::workspace::WorkspaceManager;

pub use app_server::{AppServerSession, EventSink, SessionOptions};
pub use events::{AgentEvent, AgentEventKind, TokenUsage};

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
/// Follows SPEC.md section 16.5: prepare the workspace, run `before_run`, start one app-server
/// session, then loop turns on that live thread while the tracker still says the issue is active
/// and routable, up to `agent.max_turns`. `after_run` always runs once the workspace exists.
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

/// Start the app-server session and drive its turn loop.
async fn run_session(
    request: &AttemptRequest,
    workspace_path: &std::path::Path,
    cancel: &mut Cancel,
) -> Result<AttemptSummary, AttemptError> {
    let mut session = AppServerSession::start(SessionOptions {
        codex: request.config.codex.clone(),
        workspace_path: workspace_path.to_path_buf(),
        workspace_root: request.config.workspace.root.clone(),
        adapter: Arc::clone(&request.adapter),
        on_event: Arc::clone(&request.on_event),
    })
    .await?;

    let result = turn_loop(request, &mut session, cancel).await;
    session.stop().await;
    result
}

/// Run turns on one live thread until the issue stops being eligible or the turn budget runs out.
async fn turn_loop(
    request: &AttemptRequest,
    session: &mut AppServerSession,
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
