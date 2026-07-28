//! The orchestrator: poll loop, dispatch, reconciliation and retries.
//!
//! Implements SPEC.md sections 7, 8 and 16. The orchestrator is the only component that mutates
//! scheduling state: workers, timers and the HTTP surface all reach it through one message channel,
//! so `claimed` and `running` can never race.

pub mod state;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::{mpsc, oneshot};

use crate::agent::{self, AgentEvent, AgentEventKind, AttemptRequest};
use crate::config::ServiceConfig;
use crate::error::{ConfigError, ValidationError};
use crate::model::{sort_for_dispatch, Issue, TokenCounts};
use crate::tracker::{self, TrackerAdapter};
use crate::util::cancel_pair;
use crate::workflow;
use crate::workspace::WorkspaceManager;

use state::{
    AttemptsView, CountsView, IssueDetail, OrchestratorState, RefreshAck, RetryEntry, RetryingView,
    RunningEntry, RunningView, Snapshot, SuspendedView, Termination, TokensView, TotalsView,
    WorkspaceView,
};

/// Fixed delay for the continuation retry scheduled after a clean worker exit.
pub const CONTINUATION_RETRY_DELAY_MS: u64 = 1_000;
/// Base delay for failure-driven exponential backoff.
pub const RETRY_BACKOFF_BASE_MS: u64 = 10_000;
/// A refresh request arriving within this window of the next tick is reported as coalesced.
const REFRESH_COALESCE_WINDOW_MS: u64 = 250;

/// Effective runtime bundle derived from one successful `WORKFLOW.md` load.
///
/// Cloned into each worker at dispatch time so an in-flight run keeps the config, prompt and
/// adapter it started with (SPEC.md sections 6.2 and 10.5).
#[derive(Clone)]
pub struct Effective {
    /// Typed configuration.
    pub config: Arc<ServiceConfig>,
    /// Prompt template body.
    pub prompt_template: String,
    /// Constructed tracker adapter.
    pub adapter: Arc<dyn TrackerAdapter>,
    /// Workspace manager built from the same config.
    pub workspace_manager: WorkspaceManager,
}

impl std::fmt::Debug for Effective {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Effective")
            .field("tracker_kind", &self.adapter.kind())
            .field("workspace_root", &self.workspace_manager.root())
            .field("poll_interval_ms", &self.config.polling.interval_ms)
            .finish_non_exhaustive()
    }
}

impl Effective {
    /// Load, validate and construct everything dispatch needs (SPEC.md section 6.3).
    ///
    /// This *is* the dispatch preflight: the workflow must parse, `tracker.kind` must name a
    /// supported adapter that accepts `tracker.provider`, and `codex.command` must be non-empty.
    pub fn load(workflow_path: &Path) -> Result<Self, ValidationError> {
        let definition = workflow::load(workflow_path)?;
        let config = ServiceConfig::from_workflow(&definition)?;

        if config.codex.command.trim().is_empty() {
            return Err(ValidationError::Config(ConfigError::Missing {
                key: "codex.command".into(),
                message: "the coding-agent launch command must not be empty".into(),
            }));
        }

        let adapter = tracker::build(&config.tracker)?;
        let workspace_manager = WorkspaceManager::new(&config.workspace, &config.hooks);

        Ok(Self {
            config: Arc::new(config),
            prompt_template: definition.effective_prompt().to_string(),
            adapter,
            workspace_manager,
        })
    }
}

/// Why a worker exited.
#[derive(Debug, Clone)]
pub enum WorkerOutcome {
    /// The worker finished its turn loop cleanly.
    Normal {
        /// Turns started within this worker lifetime.
        turns: u32,
    },
    /// The worker failed.
    Failed {
        /// Stable error category.
        category: &'static str,
        /// Human-readable detail.
        message: String,
    },
    /// The worker stopped because the orchestrator cancelled it.
    Cancelled,
}

/// Messages the orchestrator processes.
#[derive(Debug)]
pub enum Msg {
    /// Run a poll-and-dispatch cycle.
    Tick,
    /// An agent runtime event arrived for a running issue.
    CodexUpdate {
        /// Opaque dispatch identity.
        issue_id: String,
        /// The event.
        event: Box<AgentEvent>,
    },
    /// A worker task finished.
    WorkerExit {
        /// Opaque dispatch identity.
        issue_id: String,
        /// Why it finished.
        outcome: WorkerOutcome,
    },
    /// A scheduled retry came due.
    RetryTimer {
        /// Opaque dispatch identity.
        issue_id: String,
    },
    /// Produce a runtime snapshot.
    Snapshot(oneshot::Sender<Snapshot>),
    /// Produce issue-specific runtime detail.
    IssueDetail {
        /// Human-readable ticket key.
        identifier: String,
        /// Where to deliver the answer.
        reply: oneshot::Sender<Option<IssueDetail>>,
    },
    /// Queue an immediate poll + reconciliation cycle.
    RefreshNow(oneshot::Sender<RefreshAck>),
    /// `WORKFLOW.md` changed on disk.
    WorkflowChanged,
    /// Stop all workers and end the loop.
    Shutdown,
}

/// Why a synchronous snapshot request could not be served (SPEC.md section 13.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotError {
    /// The orchestrator did not answer within the caller's deadline.
    Timeout,
    /// The orchestrator is no longer running.
    Unavailable,
}

impl SnapshotError {
    /// Stable snake_case name used in the JSON API.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Cloneable handle used by the HTTP surface, the workflow watcher and signal handlers.
#[derive(Clone)]
pub struct OrchestratorHandle {
    tx: mpsc::UnboundedSender<Msg>,
}

impl OrchestratorHandle {
    /// Request a runtime snapshot.
    pub async fn snapshot(&self, deadline: Duration) -> Result<Snapshot, SnapshotError> {
        self.request(deadline, Msg::Snapshot).await
    }

    /// Request issue-specific runtime detail.
    pub async fn issue_detail(
        &self,
        identifier: &str,
        deadline: Duration,
    ) -> Result<Option<IssueDetail>, SnapshotError> {
        let identifier = identifier.to_string();
        self.request(deadline, move |reply| Msg::IssueDetail {
            identifier,
            reply,
        })
        .await
    }

    /// Queue an immediate poll + reconciliation cycle.
    pub async fn refresh(&self, deadline: Duration) -> Result<RefreshAck, SnapshotError> {
        self.request(deadline, Msg::RefreshNow).await
    }

    /// Tell the orchestrator that `WORKFLOW.md` changed.
    pub fn notify_workflow_changed(&self) {
        let _ = self.tx.send(Msg::WorkflowChanged);
    }

    /// Ask the orchestrator to stop.
    pub fn shutdown(&self) {
        let _ = self.tx.send(Msg::Shutdown);
    }

    async fn request<T>(
        &self,
        deadline: Duration,
        build: impl FnOnce(oneshot::Sender<T>) -> Msg,
    ) -> Result<T, SnapshotError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(build(reply_tx))
            .map_err(|_| SnapshotError::Unavailable)?;
        match tokio::time::timeout(deadline, reply_rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(SnapshotError::Unavailable),
            Err(_) => Err(SnapshotError::Timeout),
        }
    }
}

/// The scheduling authority.
pub struct Orchestrator {
    workflow_path: PathBuf,
    effective: Effective,
    state: OrchestratorState,
    tx: mpsc::UnboundedSender<Msg>,
    rx: mpsc::UnboundedReceiver<Msg>,
    /// Dispatch counts per issue, surfaced as `attempts.restart_count`.
    dispatch_counts: HashMap<String, u32>,
    /// Most recent failure reason per issue, surfaced as `last_error`.
    last_errors: HashMap<String, String>,
    /// Consecutive clean-exit continuations per issue, with the state they were observed in.
    continuations: HashMap<String, (u32, String)>,
    /// Issues whose continuation loop tripped the guard, with the state at trip time.
    ///
    /// A suspended issue is skipped by dispatch until its tracker state changes, which is the
    /// signal that something actually moved and the loop is no longer spinning.
    suspended: HashMap<String, (String, String)>,
}

impl Orchestrator {
    /// Validate configuration and build the orchestrator (SPEC.md section 16.1).
    ///
    /// Startup validation failure is fatal: the caller reports it and exits non-zero.
    pub fn start(workflow_path: PathBuf) -> Result<(Self, OrchestratorHandle), ValidationError> {
        let effective = Effective::load(&workflow_path)?;
        let (tx, rx) = mpsc::unbounded_channel();

        let state = OrchestratorState {
            poll_interval_ms: effective.config.polling.interval_ms,
            max_concurrent_agents: effective.config.agent.max_concurrent_agents,
            ..Default::default()
        };

        let handle = OrchestratorHandle { tx: tx.clone() };
        Ok((
            Self {
                workflow_path,
                effective,
                state,
                tx,
                rx,
                dispatch_counts: HashMap::new(),
                last_errors: HashMap::new(),
                continuations: HashMap::new(),
                suspended: HashMap::new(),
            },
            handle,
        ))
    }

    /// Effective configuration currently in force.
    pub fn config(&self) -> Arc<ServiceConfig> {
        Arc::clone(&self.effective.config)
    }

    /// Run the service until shutdown.
    pub async fn run(mut self) {
        self.startup_terminal_workspace_cleanup().await;

        // SPEC.md section 16.1 schedules the first tick immediately.
        let mut next_tick = Instant::now();

        loop {
            tokio::select! {
                biased;

                message = self.rx.recv() => {
                    match message {
                        None => break,
                        Some(Msg::Shutdown) => {
                            self.shutdown().await;
                            break;
                        }
                        Some(message) => {
                            if self.handle(message).await {
                                next_tick = Instant::now();
                            }
                        }
                    }
                }

                _ = tokio::time::sleep_until(next_tick.into()) => {
                    self.tick().await;
                    next_tick = Instant::now()
                        + Duration::from_millis(self.state.poll_interval_ms.max(1));
                }
            }
        }

        tracing::info!(outcome = "completed", "orchestrator stopped");
    }

    /// Handle one message. Returns true when the caller should tick immediately.
    async fn handle(&mut self, message: Msg) -> bool {
        match message {
            Msg::Tick => return true,

            Msg::CodexUpdate { issue_id, event } => {
                self.on_codex_update(&issue_id, *event);
            }

            Msg::WorkerExit { issue_id, outcome } => {
                self.on_worker_exit(issue_id, outcome).await;
            }

            Msg::RetryTimer { issue_id } => {
                self.on_retry_timer(issue_id).await;
            }

            Msg::Snapshot(reply) => {
                let _ = reply.send(self.snapshot());
            }

            Msg::IssueDetail { identifier, reply } => {
                let _ = reply.send(self.issue_detail(&identifier));
            }

            Msg::RefreshNow(reply) => {
                // Best-effort trigger: repeated requests fold into the same upcoming cycle.
                let coalesced = self.state.poll_interval_ms <= REFRESH_COALESCE_WINDOW_MS;
                let _ = reply.send(RefreshAck {
                    queued: true,
                    coalesced,
                    requested_at: Utc::now(),
                    operations: vec!["poll", "reconcile"],
                });
                return true;
            }

            Msg::WorkflowChanged => {
                self.reload_workflow();
            }

            Msg::Shutdown => unreachable!("handled by the caller"),
        }
        false
    }

    // --- poll tick -------------------------------------------------------------------------

    /// One poll-and-dispatch cycle (SPEC.md section 16.2).
    async fn tick(&mut self) {
        // Reconciliation always runs first, even when dispatch is going to be skipped.
        self.reconcile().await;

        if !self.reload_workflow() {
            return;
        }

        let active_states = self.effective.config.tracker.active_states.clone();
        let mut issues = match self
            .effective
            .adapter
            .fetch_issues_by_states(&active_states)
            .await
        {
            Ok(issues) => issues,
            Err(e) => {
                tracing::error!(
                    outcome = "failed",
                    category = e.category(),
                    reason = %e,
                    "candidate fetch failed; skipping dispatch for this tick"
                );
                return;
            }
        };

        sort_for_dispatch(&mut issues);

        for issue in issues {
            if self.state.available_slots() == 0 {
                break;
            }
            if self.should_dispatch(&issue) {
                self.dispatch(issue, None);
            }
        }
    }

    /// Re-read and re-apply `WORKFLOW.md`. Returns false when dispatch must be skipped.
    ///
    /// An invalid reload never crashes the service: the last known good effective configuration
    /// stays in force and the error is made operator-visible (SPEC.md section 6.2).
    fn reload_workflow(&mut self) -> bool {
        match Effective::load(&self.workflow_path) {
            Ok(effective) => {
                let changed = self.state.poll_interval_ms != effective.config.polling.interval_ms
                    || self.state.max_concurrent_agents
                        != effective.config.agent.max_concurrent_agents;

                self.state.poll_interval_ms = effective.config.polling.interval_ms;
                self.state.max_concurrent_agents = effective.config.agent.max_concurrent_agents;
                self.effective = effective;

                if self.state.last_validation_error.take().is_some() {
                    tracing::info!(
                        outcome = "completed",
                        "workflow configuration is valid again"
                    );
                }
                if changed {
                    tracing::info!(
                        poll_interval_ms = self.state.poll_interval_ms,
                        max_concurrent_agents = self.state.max_concurrent_agents,
                        outcome = "completed",
                        "workflow configuration re-applied"
                    );
                }
                true
            }
            Err(e) => {
                let message = e.to_string();
                if self.state.last_validation_error.as_deref() != Some(message.as_str()) {
                    tracing::error!(
                        outcome = "failed",
                        category = e.category(),
                        reason = %message,
                        "dispatch validation failed; keeping last known good configuration"
                    );
                }
                self.state.last_validation_error = Some(message);
                false
            }
        }
    }

    /// Candidate selection rules (SPEC.md section 8.2).
    fn should_dispatch(&self, issue: &Issue) -> bool {
        let config = &self.effective.config;

        if issue.id.is_empty()
            || issue.identifier.is_empty()
            || issue.title.is_empty()
            || issue.state.is_empty()
        {
            return false;
        }
        if !issue.state_matches(&config.tracker.active_states) {
            return false;
        }
        if issue.state_matches(&config.tracker.terminal_states) {
            return false;
        }
        if !issue.is_routable(&config.tracker.required_labels) {
            return false;
        }
        if self.state.running.contains_key(&issue.id) || self.state.claimed.contains(&issue.id) {
            return false;
        }
        if self.is_suspended(issue) {
            return false;
        }
        if self.state.available_slots() == 0 {
            return false;
        }
        self.state.running_in_state(&issue.state) < config.agent.limit_for_state(&issue.state)
    }

    /// Whether the continuation guard is currently holding this issue back.
    ///
    /// The trip is scoped to the state the issue was in: any state change clears it, so an operator
    /// moving the ticket (or the agent finally moving it) resumes work immediately.
    fn is_suspended(&self, issue: &Issue) -> bool {
        self.suspended
            .get(&issue.id)
            .is_some_and(|(_, state)| *state == issue.normalized_state())
    }

    /// Whether a retry may re-dispatch, ignoring this issue's own claim (SPEC.md section 16.6).
    fn retry_dispatch_allowed(&self, issue: &Issue) -> bool {
        if self.is_suspended(issue) {
            return false;
        }
        let config = &self.effective.config;
        issue.state_matches(&config.tracker.active_states)
            && !issue.state_matches(&config.tracker.terminal_states)
            && issue.is_routable(&config.tracker.required_labels)
            && !self.state.running.contains_key(&issue.id)
    }

    /// Whether per-state and global concurrency allow another run in this state.
    fn has_slot_for(&self, issue: &Issue) -> bool {
        self.state.available_slots() > 0
            && self.state.running_in_state(&issue.state)
                < self.effective.config.agent.limit_for_state(&issue.state)
    }

    // --- dispatch --------------------------------------------------------------------------

    /// Spawn a worker for one issue (SPEC.md section 16.4).
    fn dispatch(&mut self, issue: Issue, attempt: Option<u32>) {
        let issue_id = issue.id.clone();
        let identifier = issue.identifier.clone();

        let workspace_path = match self.effective.workspace_manager.path_for(&identifier) {
            Ok(path) => path,
            Err(e) => {
                // A workspace path that violates the safety invariants can never be dispatched;
                // retrying would fail identically, so the claim is simply not taken.
                tracing::error!(
                    issue_id = %issue_id,
                    issue_identifier = %identifier,
                    outcome = "failed",
                    category = e.category(),
                    reason = %e,
                    "dispatch rejected by workspace safety invariants"
                );
                self.last_errors.insert(issue_id, e.to_string());
                return;
            }
        };

        let (cancel_handle, mut cancel) = cancel_pair();
        let effective = self.effective.clone();

        let event_tx = self.tx.clone();
        let event_issue_id = issue_id.clone();
        let on_event = Arc::new(move |event: AgentEvent| {
            let _ = event_tx.send(Msg::CodexUpdate {
                issue_id: event_issue_id.clone(),
                event: Box::new(event),
            });
        });

        let request = AttemptRequest {
            issue: issue.clone(),
            attempt,
            config: Arc::clone(&effective.config),
            prompt_template: effective.prompt_template.clone(),
            adapter: Arc::clone(&effective.adapter),
            workspace_manager: effective.workspace_manager.clone(),
            on_event,
        };

        let exit_tx = self.tx.clone();
        let exit_issue_id = issue_id.clone();
        let join = tokio::spawn(async move {
            let outcome = match agent::run_attempt(request, &mut cancel).await {
                Ok(summary) => WorkerOutcome::Normal {
                    turns: summary.turns,
                },
                Err(e) if e.is_cancellation() => WorkerOutcome::Cancelled,
                Err(e) => WorkerOutcome::Failed {
                    category: e.category(),
                    message: e.to_string(),
                },
            };
            let _ = exit_tx.send(Msg::WorkerExit {
                issue_id: exit_issue_id,
                outcome,
            });
        });

        let restart_count = self.dispatch_counts.entry(issue_id.clone()).or_insert(0);
        *restart_count += 1;
        // Dispatching means the issue moved on from whatever tripped the guard.
        self.suspended.remove(&issue_id);

        tracing::info!(
            issue_id = %issue_id,
            issue_identifier = %identifier,
            attempt = attempt.unwrap_or(0),
            state = %issue.state,
            workspace = %workspace_path.display(),
            outcome = "dispatched",
            "issue dispatched"
        );

        let now = Instant::now();
        self.state.running.insert(
            issue_id.clone(),
            RunningEntry {
                identifier,
                issue,
                cancel: cancel_handle,
                join,
                workspace_path,
                session_id: None,
                codex_app_server_pid: None,
                last_codex_event: None,
                last_codex_timestamp: None,
                last_codex_message: String::new(),
                tokens: TokenCounts::default(),
                last_reported: TokenCounts::default(),
                cost_usd: 0.0,
                turn_count: 0,
                retry_attempt: attempt,
                started_at: Utc::now(),
                started_instant: now,
                termination: None,
                recent_events: VecDeque::new(),
            },
        );

        self.state.claimed.insert(issue_id.clone());
        if let Some(entry) = self.state.retry_attempts.remove(&issue_id) {
            entry.timer.abort();
        }
    }

    // --- reconciliation --------------------------------------------------------------------

    /// Stall detection plus tracker state refresh (SPEC.md sections 8.5 and 16.3).
    async fn reconcile(&mut self) {
        self.reconcile_stalled_runs();

        let running_ids: Vec<String> = self.state.running.keys().cloned().collect();
        if running_ids.is_empty() {
            return;
        }

        let refreshed = match self
            .effective
            .adapter
            .fetch_issues_by_ids(&running_ids)
            .await
        {
            Ok(issues) => issues,
            Err(e) => {
                // Losing the tracker is not evidence about the work; keep the workers running.
                tracing::debug!(
                    outcome = "failed",
                    category = e.category(),
                    reason = %e,
                    "running-state refresh failed; keeping workers running"
                );
                return;
            }
        };

        let config = Arc::clone(&self.effective.config);
        let mut returned: HashSet<String> = HashSet::new();

        for issue in refreshed {
            returned.insert(issue.id.clone());

            if issue.state_matches(&config.tracker.terminal_states) {
                self.terminate(
                    &issue.id,
                    Termination::Reconciliation {
                        cleanup_workspace: true,
                    },
                    "issue reached a terminal state",
                );
            } else if issue.state_matches(&config.tracker.active_states)
                && issue.is_routable(&config.tracker.required_labels)
            {
                if let Some(entry) = self.state.running.get_mut(&issue.id) {
                    entry.issue = issue;
                }
            } else {
                self.terminate(
                    &issue.id,
                    Termination::Reconciliation {
                        cleanup_workspace: false,
                    },
                    "issue is no longer active or routable",
                );
            }
        }

        for issue_id in running_ids {
            if !returned.contains(&issue_id) {
                self.terminate(
                    &issue_id,
                    Termination::Reconciliation {
                        cleanup_workspace: false,
                    },
                    "issue is no longer visible in the configured scope",
                );
            }
        }
    }

    /// Kill sessions with no agent activity inside the backend's stall window.
    fn reconcile_stalled_runs(&mut self) {
        let stall_timeout_ms = self.effective.config.stall_timeout_ms();
        if stall_timeout_ms == 0 {
            return;
        }

        let now = Instant::now();
        let stalled: Vec<String> = self
            .state
            .running
            .iter()
            .filter(|(_, entry)| {
                entry.termination.is_none() && entry.idle_ms(now) > stall_timeout_ms
            })
            .map(|(issue_id, _)| issue_id.clone())
            .collect();

        for issue_id in stalled {
            self.terminate(
                &issue_id,
                Termination::Stall,
                "no agent activity within the stall window",
            );
        }
    }

    /// Ask a running worker to stop. The first reason recorded wins.
    fn terminate(&mut self, issue_id: &str, reason: Termination, detail: &str) {
        let Some(entry) = self.state.running.get_mut(issue_id) else {
            return;
        };
        if entry.termination.is_some() {
            return;
        }
        entry.termination = Some(reason);
        entry.cancel.cancel();

        tracing::info!(
            issue_id = %issue_id,
            issue_identifier = %entry.identifier,
            session_id = entry.session_id.as_deref().unwrap_or("none"),
            outcome = "terminating",
            reason = detail,
            "stopping running agent"
        );
    }

    // --- worker lifecycle ------------------------------------------------------------------

    /// Fold an agent runtime event into orchestrator state (SPEC.md sections 7.3 and 13.5).
    fn on_codex_update(&mut self, issue_id: &str, event: AgentEvent) {
        if let Some(rate_limits) = &event.rate_limits {
            self.state.codex_rate_limits = Some(rate_limits.clone());
        }

        let Some(entry) = self.state.running.get_mut(issue_id) else {
            return;
        };

        if matches!(
            event.event,
            AgentEventKind::SessionStarted | AgentEventKind::TurnStarted
        ) {
            entry.turn_count += 1;
        }

        let delta = entry.apply_event(&event);
        self.state.codex_totals.tokens.add(&delta);
    }

    /// Worker exit handling (SPEC.md section 16.6).
    async fn on_worker_exit(&mut self, issue_id: String, outcome: WorkerOutcome) {
        let Some(entry) = self.state.running.remove(&issue_id) else {
            return;
        };

        self.state.codex_totals.ended_seconds += entry.elapsed_seconds(Instant::now());
        // Roll the ended session's spend into the aggregate before its entry is dropped.
        self.state.codex_totals.cost_usd += entry.cost_usd;

        let identifier = entry.identifier.clone();
        let url = entry.issue.url.clone();
        let session_id = entry.session_id.clone();
        let last_state = entry.issue.normalized_state();
        let next_attempt = entry.retry_attempt.unwrap_or(0).saturating_add(1);

        match entry.termination {
            Some(Termination::Reconciliation { cleanup_workspace }) => {
                if cleanup_workspace {
                    self.effective
                        .workspace_manager
                        .cleanup_for_issue(&identifier)
                        .await;
                }
                self.state.claimed.remove(&issue_id);
                tracing::info!(
                    issue_id = %issue_id,
                    issue_identifier = %identifier,
                    session_id = session_id.as_deref().unwrap_or("none"),
                    outcome = "released",
                    cleanup_workspace,
                    "run stopped by reconciliation"
                );
            }

            Some(Termination::Shutdown) => {
                self.state.claimed.remove(&issue_id);
            }

            Some(Termination::Stall) => {
                let reason = "stalled: no agent activity within the stall window".to_string();
                self.last_errors.insert(issue_id.clone(), reason.clone());
                tracing::warn!(
                    issue_id = %issue_id,
                    issue_identifier = %identifier,
                    session_id = session_id.as_deref().unwrap_or("none"),
                    outcome = "retrying",
                    reason = %reason,
                    "stalled run terminated"
                );
                self.schedule_retry(issue_id, next_attempt, identifier, url, Some(reason), false);
            }

            None => match outcome {
                WorkerOutcome::Normal { turns } => {
                    // A clean exit does not mean the issue is done forever: a short continuation
                    // retry re-checks whether it still needs another worker session.
                    self.state.completed.insert(issue_id.clone());
                    self.last_errors.remove(&issue_id);
                    tracing::info!(
                        issue_id = %issue_id,
                        issue_identifier = %identifier,
                        session_id = session_id.as_deref().unwrap_or("none"),
                        turns,
                        outcome = "completed",
                        "worker exited normally"
                    );
                    if self.record_continuation(&issue_id, &identifier, &last_state) {
                        self.schedule_retry(issue_id, 1, identifier, url, None, true);
                    }
                }

                WorkerOutcome::Cancelled => {
                    self.state.claimed.remove(&issue_id);
                }

                WorkerOutcome::Failed { category, message } => {
                    let reason = format!("{category}: {message}");
                    self.last_errors.insert(issue_id.clone(), reason.clone());
                    tracing::warn!(
                        issue_id = %issue_id,
                        issue_identifier = %identifier,
                        session_id = session_id.as_deref().unwrap_or("none"),
                        attempt = next_attempt,
                        outcome = "retrying",
                        category,
                        reason = %message,
                        "worker exited abnormally"
                    );
                    self.schedule_retry(
                        issue_id,
                        next_attempt,
                        identifier,
                        url,
                        Some(reason),
                        false,
                    );
                }
            },
        }
    }

    /// Count a clean-exit continuation and decide whether to keep looping.
    ///
    /// Returns `false` once an issue has continued `agent.max_continuations_per_issue` times
    /// without leaving its state -- at which point re-dispatching is spinning, not working, and
    /// each pass costs another agent process.
    fn record_continuation(&mut self, issue_id: &str, identifier: &str, state: &str) -> bool {
        let cap = self.effective.config.agent.max_continuations_per_issue;

        let entry = self
            .continuations
            .entry(issue_id.to_string())
            .or_insert_with(|| (0, state.to_string()));
        if entry.1 != state {
            // The issue moved; that is progress, not a loop.
            *entry = (0, state.to_string());
        }
        entry.0 += 1;
        let count = entry.0;

        if cap == 0 {
            return true;
        }

        if count > cap {
            self.continuations.remove(issue_id);
            self.suspended.insert(
                issue_id.to_string(),
                (identifier.to_string(), state.to_string()),
            );
            self.state.claimed.remove(issue_id);
            tracing::error!(
                issue_id = %issue_id,
                issue_identifier = %identifier,
                state = %state,
                continuations = count - 1,
                outcome = "suspended",
                reason = "continuation guard tripped",
                "issue keeps finishing without leaving its state; suspending dispatch until it moves"
            );
            return false;
        }

        if cap >= 4 && count == cap / 2 {
            tracing::warn!(
                issue_id = %issue_id,
                issue_identifier = %identifier,
                state = %state,
                continuations = count,
                cap,
                outcome = "degraded",
                "issue is looping without changing state; it will be suspended at the cap"
            );
        }
        true
    }

    /// Create or replace a retry entry (SPEC.md section 8.4).
    fn schedule_retry(
        &mut self,
        issue_id: String,
        attempt: u32,
        identifier: String,
        url: Option<String>,
        error: Option<String>,
        continuation: bool,
    ) {
        if let Some(existing) = self.state.retry_attempts.remove(&issue_id) {
            existing.timer.abort();
        }

        let delay_ms = if continuation {
            CONTINUATION_RETRY_DELAY_MS
        } else {
            retry_backoff_ms(attempt, self.effective.config.agent.max_retry_backoff_ms)
        };

        let tx = self.tx.clone();
        let timer_issue_id = issue_id.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            let _ = tx.send(Msg::RetryTimer {
                issue_id: timer_issue_id,
            });
        });

        self.state.claimed.insert(issue_id.clone());
        self.state.retry_attempts.insert(
            issue_id,
            RetryEntry {
                workspace_identifier: identifier.clone(),
                identifier,
                attempt,
                due_at: Utc::now() + chrono::Duration::milliseconds(delay_ms as i64),
                timer,
                error,
                url,
            },
        );
    }

    /// Retry timer handling (SPEC.md section 16.6).
    async fn on_retry_timer(&mut self, issue_id: String) {
        let Some(entry) = self.state.retry_attempts.remove(&issue_id) else {
            return;
        };

        let refreshed = match self
            .effective
            .adapter
            .fetch_issues_by_ids(std::slice::from_ref(&issue_id))
            .await
        {
            Ok(issues) => issues,
            Err(e) => {
                tracing::warn!(
                    issue_id = %issue_id,
                    issue_identifier = %entry.identifier,
                    outcome = "retrying",
                    category = e.category(),
                    reason = %e,
                    "retry refresh failed"
                );
                self.schedule_retry(
                    issue_id,
                    entry.attempt.saturating_add(1),
                    entry.identifier,
                    entry.url,
                    Some("retry refresh failed".into()),
                    false,
                );
                return;
            }
        };

        let Some(issue) = refreshed.into_iter().find(|i| i.id == issue_id) else {
            // Not found means no longer visible in scope; release the claim.
            self.state.claimed.remove(&issue_id);
            tracing::info!(
                issue_id = %issue_id,
                issue_identifier = %entry.identifier,
                outcome = "released",
                reason = "issue is no longer visible in the configured scope",
                "retry released"
            );
            return;
        };

        if issue.state_matches(&self.effective.config.tracker.terminal_states) {
            self.effective
                .workspace_manager
                .cleanup_for_issue(&entry.workspace_identifier)
                .await;
            self.state.claimed.remove(&issue_id);
            tracing::info!(
                issue_id = %issue_id,
                issue_identifier = %issue.identifier,
                outcome = "released",
                reason = "issue reached a terminal state",
                "retry released and workspace cleaned"
            );
            return;
        }

        if !self.retry_dispatch_allowed(&issue) {
            self.state.claimed.remove(&issue_id);
            tracing::info!(
                issue_id = %issue_id,
                issue_identifier = %issue.identifier,
                outcome = "released",
                reason = "issue is no longer active or routable",
                "retry released"
            );
            return;
        }

        if !self.has_slot_for(&issue) {
            self.schedule_retry(
                issue_id,
                entry.attempt.saturating_add(1),
                issue.identifier.clone(),
                issue.url.clone(),
                Some("no available orchestrator slots".into()),
                false,
            );
            return;
        }

        self.dispatch(issue, Some(entry.attempt));
    }

    // --- startup and shutdown --------------------------------------------------------------

    /// Remove stale workspaces for issues already in terminal states (SPEC.md section 8.6).
    async fn startup_terminal_workspace_cleanup(&self) {
        let terminal_states = &self.effective.config.tracker.terminal_states;
        match self
            .effective
            .adapter
            .fetch_issues_by_states(terminal_states)
            .await
        {
            Ok(issues) => {
                for issue in issues {
                    self.effective
                        .workspace_manager
                        .cleanup_for_issue(&issue.identifier)
                        .await;
                }
            }
            Err(e) => tracing::warn!(
                outcome = "failed",
                category = e.category(),
                reason = %e,
                "startup terminal workspace cleanup skipped"
            ),
        }
    }

    /// Cancel every worker and timer, then wait briefly for workers to unwind.
    async fn shutdown(&mut self) {
        for entry in self.state.retry_attempts.values() {
            entry.timer.abort();
        }
        self.state.retry_attempts.clear();

        let ids: Vec<String> = self.state.running.keys().cloned().collect();
        for issue_id in &ids {
            self.terminate(issue_id, Termination::Shutdown, "service is shutting down");
        }

        // Give workers a moment to run `after_run` and stop their app-servers cleanly.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.state.running.is_empty() && Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(250), self.rx.recv()).await {
                Ok(Some(Msg::WorkerExit { issue_id, outcome })) => {
                    self.on_worker_exit(issue_id, outcome).await;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }

        for (_, entry) in self.state.running.drain() {
            entry.join.abort();
        }
    }

    // --- observability ----------------------------------------------------------------------

    /// Build a runtime snapshot (SPEC.md section 13.3).
    pub fn snapshot(&self) -> Snapshot {
        let now = Instant::now();

        let mut running: Vec<RunningView> = self
            .state
            .running
            .iter()
            .map(|(issue_id, entry)| running_view(issue_id, entry))
            .collect();
        running.sort_by(|a, b| a.issue_identifier.cmp(&b.issue_identifier));

        let mut retrying: Vec<RetryingView> = self
            .state
            .retry_attempts
            .iter()
            .map(|(issue_id, entry)| retrying_view(issue_id, entry))
            .collect();
        retrying.sort_by_key(|row| row.due_at);

        let mut suspended: Vec<SuspendedView> = self
            .suspended
            .iter()
            .map(|(issue_id, (identifier, state))| SuspendedView {
                issue_id: issue_id.clone(),
                issue_identifier: identifier.clone(),
                state: state.clone(),
            })
            .collect();
        suspended.sort_by(|a, b| a.issue_identifier.cmp(&b.issue_identifier));

        Snapshot {
            generated_at: Utc::now(),
            counts: CountsView {
                running: running.len(),
                retrying: retrying.len(),
                suspended: suspended.len(),
            },
            running,
            retrying,
            suspended,
            codex_totals: TotalsView {
                input_tokens: self.state.codex_totals.tokens.input_tokens,
                output_tokens: self.state.codex_totals.tokens.output_tokens,
                total_tokens: self.state.codex_totals.tokens.total_tokens,
                seconds_running: self.state.seconds_running(now),
                cost_usd: self.state.total_cost_usd(),
            },
            rate_limits: self.state.codex_rate_limits.clone(),
            validation_error: self.state.last_validation_error.clone(),
            poll_interval_ms: self.state.poll_interval_ms,
            max_concurrent_agents: self.state.max_concurrent_agents,
        }
    }

    /// Build issue-specific runtime detail, or `None` when the issue is unknown.
    pub fn issue_detail(&self, identifier: &str) -> Option<IssueDetail> {
        let wanted = identifier.trim();

        let running = self
            .state
            .running
            .iter()
            .find(|(_, entry)| entry.identifier.eq_ignore_ascii_case(wanted));
        let retrying = self
            .state
            .retry_attempts
            .iter()
            .find(|(_, entry)| entry.identifier.eq_ignore_ascii_case(wanted));
        // A suspended issue is in neither map, but it is the one an operator is most likely to
        // look up: the state endpoint just named it as the reason nothing is progressing.
        let suspended = self
            .suspended
            .iter()
            .find(|(_, (identifier, _))| identifier.eq_ignore_ascii_case(wanted));

        let issue_id = running
            .map(|(id, _)| id.clone())
            .or_else(|| retrying.map(|(id, _)| id.clone()))
            .or_else(|| suspended.map(|(id, _)| id.clone()))?;

        let resolved_identifier = running
            .map(|(_, e)| e.identifier.clone())
            .or_else(|| retrying.map(|(_, e)| e.identifier.clone()))
            .or_else(|| suspended.map(|(_, (identifier, _))| identifier.clone()))
            .unwrap_or_else(|| wanted.to_string());

        let workspace_path = running
            .map(|(_, entry)| entry.workspace_path.clone())
            .or_else(|| {
                self.effective
                    .workspace_manager
                    .path_for(&resolved_identifier)
                    .ok()
            })
            .unwrap_or_default();

        Some(IssueDetail {
            issue_identifier: resolved_identifier,
            issue_id: Some(issue_id.clone()),
            status: if running.is_some() {
                "running"
            } else if retrying.is_some() {
                "retrying"
            } else if suspended.is_some() {
                "suspended"
            } else {
                "idle"
            },
            workspace: WorkspaceView {
                path: workspace_path.display().to_string(),
            },
            attempts: AttemptsView {
                restart_count: self.dispatch_counts.get(&issue_id).copied().unwrap_or(0),
                current_retry_attempt: retrying.map(|(_, entry)| entry.attempt),
            },
            running: running.map(|(id, entry)| running_view(id, entry)),
            retry: retrying.map(|(id, entry)| retrying_view(id, entry)),
            recent_events: running
                .map(|(_, entry)| entry.recent_events.iter().cloned().collect())
                .unwrap_or_default(),
            last_error: self.last_errors.get(&issue_id).cloned(),
            tracked: serde_json::Map::new(),
        })
    }
}

fn running_view(issue_id: &str, entry: &RunningEntry) -> RunningView {
    RunningView {
        issue_id: issue_id.to_string(),
        issue_identifier: entry.identifier.clone(),
        issue_url: entry.issue.url.clone(),
        state: entry.issue.state.clone(),
        session_id: entry.session_id.clone(),
        turn_count: entry.turn_count,
        last_event: entry.last_codex_event.clone(),
        last_message: entry.last_codex_message.clone(),
        started_at: entry.started_at,
        last_event_at: entry.last_codex_timestamp,
        tokens: TokensView::from(entry.tokens),
    }
}

fn retrying_view(issue_id: &str, entry: &RetryEntry) -> RetryingView {
    RetryingView {
        issue_id: issue_id.to_string(),
        issue_identifier: entry.identifier.clone(),
        issue_url: entry.url.clone(),
        attempt: entry.attempt,
        due_at: entry.due_at,
        error: entry.error.clone(),
    }
}

/// Failure-driven backoff: `min(10000 * 2^(attempt - 1), agent.max_retry_backoff_ms)`.
pub fn retry_backoff_ms(attempt: u32, max_backoff_ms: u64) -> u64 {
    let exponent = attempt.saturating_sub(1).min(32);
    let scaled = RETRY_BACKOFF_BASE_MS.saturating_mul(1u64 << exponent);
    scaled.min(max_backoff_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially_and_respects_the_cap() {
        assert_eq!(retry_backoff_ms(1, 300_000), 10_000);
        assert_eq!(retry_backoff_ms(2, 300_000), 20_000);
        assert_eq!(retry_backoff_ms(3, 300_000), 40_000);
        assert_eq!(retry_backoff_ms(5, 300_000), 160_000);
        assert_eq!(retry_backoff_ms(6, 300_000), 300_000);
        assert_eq!(retry_backoff_ms(50, 300_000), 300_000);
        // A tighter configured cap wins immediately.
        assert_eq!(retry_backoff_ms(4, 15_000), 15_000);
    }
}
