//! Orchestrator runtime state and the snapshot it exposes (SPEC.md sections 4.1 and 13.3).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value as Json;
use tokio::task::JoinHandle;

use crate::agent::events::{AgentEvent, TokenUsage};
use crate::model::{Issue, TokenCounts};
use crate::util::CancelHandle;

/// How many recent agent events are retained per running issue for debugging.
const RECENT_EVENTS_CAPACITY: usize = 25;

/// Why the orchestrator asked a running worker to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    /// Reconciliation found the issue ineligible. The claim is released without a retry.
    Reconciliation {
        /// Whether the workspace should be removed once the worker exits.
        cleanup_workspace: bool,
    },
    /// No agent activity within `codex.stall_timeout_ms`. A retry is scheduled.
    Stall,
    /// The service is shutting down.
    Shutdown,
}

/// One retained agent event, surfaced through the JSON API.
#[derive(Debug, Clone, Serialize)]
pub struct RecentEvent {
    /// When the event was observed.
    pub at: DateTime<Utc>,
    /// Event class.
    pub event: String,
    /// Humanized summary.
    pub message: String,
}

/// State tracked while a coding-agent subprocess is running (SPEC.md sections 4.1.6 and 16.4).
#[derive(Debug)]
pub struct RunningEntry {
    /// Human-readable ticket key.
    pub identifier: String,
    /// Latest issue snapshot the orchestrator holds.
    pub issue: Issue,
    /// Stops the worker cooperatively.
    pub cancel: CancelHandle,
    /// Worker task handle, aborted only as a shutdown backstop.
    pub join: JoinHandle<()>,
    /// Absolute workspace path for this run.
    pub workspace_path: PathBuf,
    /// `<thread_id>-<turn_id>` once a turn identity exists.
    pub session_id: Option<String>,
    /// OS process ID of the app-server subprocess.
    pub codex_app_server_pid: Option<String>,
    /// Class of the most recent agent event.
    pub last_codex_event: Option<String>,
    /// When the most recent agent event arrived.
    pub last_codex_timestamp: Option<DateTime<Utc>>,
    /// Humanized summary of the most recent agent event.
    pub last_codex_message: String,
    /// Tokens attributed to this session.
    pub tokens: TokenCounts,
    /// Last absolute totals reported, used to derive deltas without double-counting.
    pub last_reported: TokenCounts,
    /// Latest cumulative session spend reported by the backend.
    pub cost_usd: f64,
    /// Coding-agent turns started within this worker lifetime.
    pub turn_count: u32,
    /// Retry/continuation counter this run was dispatched with.
    pub retry_attempt: Option<u32>,
    /// Wall-clock start, reported to operators.
    pub started_at: DateTime<Utc>,
    /// Monotonic start, used for elapsed-time math.
    pub started_instant: Instant,
    /// Set when the orchestrator has asked this worker to stop.
    pub termination: Option<Termination>,
    /// Bounded ring of recent agent events.
    pub recent_events: VecDeque<RecentEvent>,
}

impl RunningEntry {
    /// Milliseconds since the last agent event, or since dispatch when none has arrived.
    pub fn idle_ms(&self, now: Instant) -> u64 {
        match self.last_codex_timestamp {
            Some(ts) => (Utc::now() - ts).num_milliseconds().max(0) as u64,
            None => now
                .saturating_duration_since(self.started_instant)
                .as_millis() as u64,
        }
    }

    /// Seconds this run has been alive.
    pub fn elapsed_seconds(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.started_instant)
            .as_secs_f64()
    }

    /// Fold one agent event into the entry, returning the token delta to add to aggregate totals.
    pub fn apply_event(&mut self, event: &AgentEvent) -> TokenCounts {
        self.last_codex_event = Some(event.event.as_str().to_string());
        self.last_codex_timestamp = Some(event.timestamp);
        if !event.message.is_empty() {
            self.last_codex_message = event.message.clone();
        }
        if event.codex_app_server_pid.is_some() {
            self.codex_app_server_pid = event.codex_app_server_pid.clone();
        }
        if event.session_id.is_some() {
            self.session_id = event.session_id.clone();
        }
        if let Some(cost) = event.cost_usd {
            // Backends report cumulative session cost, so this is a replace, not an add.
            self.cost_usd = cost;
        }

        self.recent_events.push_back(RecentEvent {
            at: event.timestamp,
            event: event.event.as_str().to_string(),
            message: event.message.clone(),
        });
        while self.recent_events.len() > RECENT_EVENTS_CAPACITY {
            self.recent_events.pop_front();
        }

        let delta = event
            .usage
            .as_ref()
            .map(|usage| self.token_delta(usage))
            .unwrap_or_default();
        self.tokens.add(&delta);
        delta
    }

    /// Convert absolute reported totals into a non-negative delta and record the new baseline.
    fn token_delta(&mut self, usage: &TokenUsage) -> TokenCounts {
        let mut delta = TokenCounts::default();
        let step = |reported: Option<u64>, last: &mut u64| -> u64 {
            match reported {
                // Totals can only move forward; a lower value means the provider restarted its
                // accounting, so re-baseline instead of emitting a negative delta.
                Some(total) if total >= *last => {
                    let d = total - *last;
                    *last = total;
                    d
                }
                Some(total) => {
                    *last = total;
                    0
                }
                None => 0,
            }
        };
        delta.input_tokens = step(usage.input_tokens, &mut self.last_reported.input_tokens);
        delta.output_tokens = step(usage.output_tokens, &mut self.last_reported.output_tokens);
        delta.total_tokens = step(usage.total_tokens, &mut self.last_reported.total_tokens);
        delta
    }
}

/// Scheduled retry state for an issue (SPEC.md section 4.1.7).
#[derive(Debug)]
pub struct RetryEntry {
    /// Human-readable ticket key, best effort.
    pub identifier: String,
    /// 1-based retry/continuation counter.
    pub attempt: u32,
    /// Wall-clock due time, reported to operators.
    pub due_at: DateTime<Utc>,
    /// Timer task; aborted when the entry is replaced or cancelled.
    pub timer: JoinHandle<()>,
    /// Why the retry was scheduled, when it followed a failure.
    pub error: Option<String>,
    /// Tracker-provided issue URL, when known.
    pub url: Option<String>,
    /// Workspace path, retained so a terminal transition can still be cleaned up.
    pub workspace_identifier: String,
}

/// Aggregate coding-agent totals (SPEC.md section 13.5).
#[derive(Debug, Clone, Copy, Default)]
pub struct AggregateTotals {
    /// Tokens accumulated across every session.
    pub tokens: TokenCounts,
    /// Runtime seconds from sessions that have already ended.
    pub ended_seconds: f64,
    /// Cumulative USD spend, when the backend reports it (Claude Code does; Codex does not).
    pub cost_usd: f64,
}

/// Single authoritative in-memory state owned by the orchestrator (SPEC.md section 4.1.8).
#[derive(Debug, Default)]
pub struct OrchestratorState {
    /// Current effective poll interval.
    pub poll_interval_ms: u64,
    /// Current effective global concurrency limit.
    pub max_concurrent_agents: usize,
    /// Running issues, keyed by opaque dispatch ID.
    pub running: HashMap<String, RunningEntry>,
    /// Issue IDs reserved, running or retrying.
    pub claimed: HashSet<String>,
    /// Scheduled retries, keyed by opaque dispatch ID.
    pub retry_attempts: HashMap<String, RetryEntry>,
    /// Bookkeeping only; never gates dispatch.
    pub completed: HashSet<String>,
    /// Aggregate token and runtime totals.
    pub codex_totals: AggregateTotals,
    /// Latest rate-limit payload seen in any agent update.
    pub codex_rate_limits: Option<Json>,
    /// Most recent operator-visible validation error, when dispatch is blocked.
    pub last_validation_error: Option<String>,
    /// Every issue the last poll returned, keyed by opaque dispatch ID.
    ///
    /// Retained purely so the console can render a board. Scheduling never reads it: dispatch
    /// decisions always use the issue snapshot from the current tick.
    pub board: HashMap<String, Issue>,
}

impl OrchestratorState {
    /// Global slots still available for dispatch.
    pub fn available_slots(&self) -> usize {
        self.max_concurrent_agents
            .saturating_sub(self.running.len())
    }

    /// Number of running issues currently in `state`, compared case-insensitively.
    pub fn running_in_state(&self, state: &str) -> usize {
        let wanted = crate::model::normalize_state(state);
        self.running
            .values()
            .filter(|entry| entry.issue.normalized_state() == wanted)
            .count()
    }

    /// Cumulative spend across ended and active sessions, when the backend reports it.
    ///
    /// Returns `None` for backends that do not report cost (the Codex app-server does not), so the
    /// field is simply absent from the API rather than reported as a misleading zero.
    pub fn total_cost_usd(&self) -> Option<f64> {
        let active: f64 = self.running.values().map(|entry| entry.cost_usd).sum();
        let total = self.codex_totals.cost_usd + active;
        (total > 0.0).then_some(total)
    }

    /// Aggregate runtime seconds, including sessions that are still active.
    pub fn seconds_running(&self, now: Instant) -> f64 {
        self.codex_totals.ended_seconds
            + self
                .running
                .values()
                .map(|entry| entry.elapsed_seconds(now))
                .sum::<f64>()
    }
}

// --- snapshot types ------------------------------------------------------------------------------

/// Token totals as rendered in the JSON API.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct TokensView {
    /// Cumulative input tokens.
    pub input_tokens: u64,
    /// Cumulative output tokens.
    pub output_tokens: u64,
    /// Cumulative total tokens.
    pub total_tokens: u64,
}

impl From<TokenCounts> for TokensView {
    fn from(counts: TokenCounts) -> Self {
        Self {
            input_tokens: counts.input_tokens,
            output_tokens: counts.output_tokens,
            total_tokens: counts.total_tokens,
        }
    }
}

/// One running session row.
#[derive(Debug, Clone, Serialize)]
pub struct RunningView {
    /// Opaque dispatch identity.
    pub issue_id: String,
    /// Human-readable ticket key.
    pub issue_identifier: String,
    /// Tracker-provided issue URL, when available.
    pub issue_url: Option<String>,
    /// Provider-native state name.
    pub state: String,
    /// `<thread_id>-<turn_id>`.
    pub session_id: Option<String>,
    /// Coding-agent turns started in this worker lifetime.
    pub turn_count: u32,
    /// Class of the most recent agent event.
    pub last_event: Option<String>,
    /// Humanized summary of the most recent agent event.
    pub last_message: String,
    /// When the run started.
    pub started_at: DateTime<Utc>,
    /// When the most recent agent event arrived.
    pub last_event_at: Option<DateTime<Utc>>,
    /// Tokens attributed to this session.
    pub tokens: TokensView,
}

/// One retry queue row.
#[derive(Debug, Clone, Serialize)]
pub struct RetryingView {
    /// Opaque dispatch identity.
    pub issue_id: String,
    /// Human-readable ticket key.
    pub issue_identifier: String,
    /// Tracker-provided issue URL, when available.
    pub issue_url: Option<String>,
    /// 1-based retry/continuation counter.
    pub attempt: u32,
    /// When the retry fires.
    pub due_at: DateTime<Utc>,
    /// Why the retry was scheduled.
    pub error: Option<String>,
}

/// One issue held back by the continuation guard.
#[derive(Debug, Clone, Serialize)]
pub struct SuspendedView {
    /// Opaque dispatch identity.
    pub issue_id: String,
    /// Human-readable ticket key.
    pub issue_identifier: String,
    /// Provider-native state the issue was stuck in when the guard tripped.
    pub state: String,
}

/// One card on the operator board.
///
/// Covers every issue the last poll returned, not just the ones Symphony is acting on, so the
/// console can show work waiting in `Todo` and work already finished — the states an operator drags
/// between. `status` is Symphony's view of the issue, which is independent of its tracker state: an
/// issue can sit in an active state and still be `idle` because concurrency is saturated.
#[derive(Debug, Clone, Serialize)]
pub struct BoardCard {
    /// Opaque dispatch identity.
    pub issue_id: String,
    /// Human-readable ticket key.
    pub issue_identifier: String,
    /// Issue title.
    pub title: String,
    /// Tracker-provided issue URL, when available.
    pub issue_url: Option<String>,
    /// Provider-native state name, in its original spelling.
    pub state: String,
    /// `running`, `retrying`, `suspended` or `idle`.
    pub status: &'static str,
    /// Whether the tracker reports this issue as dispatchable.
    pub dispatchable: bool,
    /// Blocker identifiers, when the tracker reports any.
    pub blocked_by: Vec<String>,
    /// Normalized labels.
    pub labels: Vec<String>,
    /// Lower is higher priority.
    pub priority: Option<i64>,
    /// Live session identity, when running.
    pub session_id: Option<String>,
    /// Turns started in the current worker lifetime.
    pub turn_count: Option<u32>,
    /// Humanized summary of the most recent agent event.
    pub last_message: Option<String>,
    /// Tokens attributed to the live session.
    pub tokens: Option<TokensView>,
    /// How many times this issue has been dispatched since startup.
    pub restart_count: u32,
    /// Most recent error recorded for this issue.
    pub last_error: Option<String>,
    /// Why this issue is not being dispatched, when it is not.
    pub ineligible_reason: Option<String>,
}

/// Board layout and the cards on it.
#[derive(Debug, Clone, Serialize)]
pub struct BoardView {
    /// Configured active state names, in workflow order. Dropping a card here starts work.
    pub active_states: Vec<String>,
    /// Configured terminal state names. Dropping a card here stops work.
    pub terminal_states: Vec<String>,
    /// States observed on issues that are in neither configured list (handoff states).
    pub other_states: Vec<String>,
    /// Every issue the last poll returned.
    pub cards: Vec<BoardCard>,
    /// Write operations the configured adapter supports.
    pub capabilities: crate::tracker::TrackerCapabilities,
}

/// Counts summarizing the runtime.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct CountsView {
    /// Running sessions.
    pub running: usize,
    /// Queued retries.
    pub retrying: usize,
    /// Issues suspended by the continuation guard.
    pub suspended: usize,
}

/// Aggregate totals as rendered in the JSON API.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct TotalsView {
    /// Cumulative input tokens.
    pub input_tokens: u64,
    /// Cumulative output tokens.
    pub output_tokens: u64,
    /// Cumulative total tokens.
    pub total_tokens: u64,
    /// Aggregate runtime seconds, including active sessions.
    pub seconds_running: f64,
    /// Cumulative USD spend reported by the backend, when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// Synchronous runtime snapshot (SPEC.md section 13.3).
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    /// When the snapshot was produced.
    pub generated_at: DateTime<Utc>,
    /// Running and retrying counts.
    pub counts: CountsView,
    /// Running session rows.
    pub running: Vec<RunningView>,
    /// Retry queue rows.
    pub retrying: Vec<RetryingView>,
    /// Issues the continuation guard is holding back until their tracker state changes.
    pub suspended: Vec<SuspendedView>,
    /// Every issue in scope, with the board layout to place them on.
    pub board: BoardView,
    /// Aggregate token and runtime totals.
    pub codex_totals: TotalsView,
    /// Latest rate-limit payload, when one has been seen.
    pub rate_limits: Option<Json>,
    /// Operator-visible validation error currently blocking dispatch.
    pub validation_error: Option<String>,
    /// Current effective poll interval.
    pub poll_interval_ms: u64,
    /// Current effective global concurrency limit.
    pub max_concurrent_agents: usize,
}

/// Attempt counters for one issue.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct AttemptsView {
    /// How many times this issue has been dispatched since startup.
    pub restart_count: u32,
    /// Current retry attempt, when one is queued.
    pub current_retry_attempt: Option<u32>,
}

/// Workspace location for one issue.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceView {
    /// Absolute workspace path.
    pub path: String,
}

/// Issue-specific runtime and debug detail (SPEC.md section 13.7.2).
#[derive(Debug, Clone, Serialize)]
pub struct IssueDetail {
    /// Human-readable ticket key.
    pub issue_identifier: String,
    /// Opaque dispatch identity, when known.
    pub issue_id: Option<String>,
    /// `running`, `retrying` or `idle`.
    pub status: &'static str,
    /// Workspace location.
    pub workspace: WorkspaceView,
    /// Attempt counters.
    pub attempts: AttemptsView,
    /// Running session detail, when the issue is running.
    pub running: Option<RunningView>,
    /// Retry queue detail, when a retry is queued.
    pub retry: Option<RetryingView>,
    /// Recently observed agent events.
    pub recent_events: Vec<RecentEvent>,
    /// Most recent failure reason.
    pub last_error: Option<String>,
    /// Reserved for implementation-specific extras; always present for API stability.
    pub tracked: serde_json::Map<String, Json>,
}

/// Acknowledgement for a queued manual refresh (SPEC.md section 13.7.2).
#[derive(Debug, Clone, Serialize)]
pub struct RefreshAck {
    /// Always true; the trigger is best-effort.
    pub queued: bool,
    /// True when a tick was already imminent and this request folded into it.
    pub coalesced: bool,
    /// When the request was received.
    pub requested_at: DateTime<Utc>,
    /// Operations the queued cycle will perform.
    pub operations: Vec<&'static str>,
}
