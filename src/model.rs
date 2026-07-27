//! Core domain model (SPEC.md section 4).
//!
//! These types are the orchestrator's view of the world. Nothing provider-specific may leak in:
//! adapters normalize provider payloads into [`Issue`] and stash anything they still need in the
//! opaque [`Issue::native_ref`].

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Best-effort blocker metadata attached to an [`Issue`] (SPEC.md section 4.1.1).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerRef {
    /// Opaque provider ID of the blocking work item, when known.
    #[serde(default)]
    pub id: Option<String>,
    /// Human-readable key of the blocking work item, when known.
    #[serde(default)]
    pub identifier: Option<String>,
    /// Provider-native state of the blocking work item, when known.
    #[serde(default)]
    pub state: Option<String>,
}

impl BlockerRef {
    /// True when the ref carries no usable information and should be dropped during normalization.
    pub fn is_empty(&self) -> bool {
        self.id.is_none() && self.identifier.is_none() && self.state.is_none()
    }
}

/// Normalized schedulable work item (SPEC.md section 4.1.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    /// REQUIRED stable dispatch identity within the configured tracker scope. Opaque.
    pub id: String,
    /// OPTIONAL non-secret provider identifiers needed by provider-native tools. Opaque.
    #[serde(default)]
    pub native_ref: Option<serde_json::Value>,
    /// REQUIRED human-readable ticket key, unique within the tracker scope. Names the workspace.
    pub identifier: String,
    /// REQUIRED issue title.
    pub title: String,
    /// Issue body.
    #[serde(default)]
    pub description: Option<String>,
    /// Lower numbers are higher priority in dispatch sorting.
    #[serde(default)]
    pub priority: Option<i64>,
    /// REQUIRED current provider-native state name (original spelling preserved).
    pub state: String,
    /// Tracker-provided branch metadata, if available.
    #[serde(default)]
    pub branch_name: Option<String>,
    /// Link to the issue in the provider UI.
    #[serde(default)]
    pub url: Option<String>,
    /// Opaque provider assignee identity.
    #[serde(default)]
    pub assignee_id: Option<String>,
    /// Labels, normalized to trimmed lowercase with blanks and duplicates removed.
    #[serde(default)]
    pub labels: Vec<String>,
    /// Best-effort blocker metadata.
    #[serde(default)]
    pub blocked_by: Vec<BlockerRef>,
    /// REQUIRED adapter-derived eligibility for provider-specific routing rules.
    pub dispatchable: bool,
    /// Creation instant, when the provider supplies a parseable RFC 3339 value.
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    /// Last-update instant, when the provider supplies a parseable RFC 3339 value.
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
}

impl Issue {
    /// Trimmed, lowercased state used for every scheduler comparison (SPEC.md section 4.2).
    pub fn normalized_state(&self) -> String {
        normalize_state(&self.state)
    }

    /// True when the issue's state matches any of `states`, compared case-insensitively.
    pub fn state_matches(&self, states: &[String]) -> bool {
        let normalized = self.normalized_state();
        states.iter().any(|s| normalize_state(s) == normalized)
    }

    /// True when the issue carries every configured required label.
    ///
    /// Matching ignores case and surrounding whitespace, and a blank configured label matches no
    /// issue (SPEC.md section 5.3.1).
    pub fn has_required_labels(&self, required: &[String]) -> bool {
        required.iter().all(|label| {
            let wanted = label.trim().to_lowercase();
            if wanted.is_empty() {
                return false;
            }
            self.labels.iter().any(|l| l == &wanted)
        })
    }

    /// `issue_routable` from SPEC.md section 8.2: adapter dispatchability plus required labels.
    ///
    /// State, claims and concurrency are deliberately *not* checked here; the surrounding
    /// scheduling algorithm owns those.
    pub fn is_routable(&self, required_labels: &[String]) -> bool {
        self.dispatchable && self.has_required_labels(required_labels)
    }

    /// Deterministic, collision-resistant workspace directory name (SPEC.md sections 4.2 / 9.5).
    pub fn workspace_key(&self) -> String {
        workspace_key(&self.identifier)
    }

    /// Sort key implementing SPEC.md section 8.2.
    ///
    /// Priorities `1..=4` form the leading bucket in ascending order; every other integer and
    /// `null` sorts after it. Ties break on oldest `created_at` (nulls last), then `identifier`.
    fn dispatch_sort_key(&self) -> (u8, i64, u8, i64, &str) {
        let (priority_bucket, priority_rank) = match self.priority {
            Some(p) if (1..=4).contains(&p) => (0u8, p),
            _ => (1u8, 0i64),
        };
        let (created_bucket, created_rank) = match self.created_at {
            Some(ts) => (0u8, ts.timestamp_millis()),
            None => (1u8, 0i64),
        };
        (
            priority_bucket,
            priority_rank,
            created_bucket,
            created_rank,
            self.identifier.as_str(),
        )
    }
}

/// Sort issues into dispatch order (SPEC.md section 8.2). Stable, so adapter order breaks full ties.
pub fn sort_for_dispatch(issues: &mut [Issue]) {
    issues.sort_by(|a, b| a.dispatch_sort_key().cmp(&b.dispatch_sort_key()));
}

/// Trim + lowercase, the only normalization the scheduler applies to provider state names.
pub fn normalize_state(state: &str) -> String {
    state.trim().to_lowercase()
}

/// Normalize a raw label list: trim, lowercase, drop blanks, remove duplicates, preserve order.
pub fn normalize_labels<I, S>(labels: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = Vec::new();
    for label in labels {
        let normalized = label.as_ref().trim().to_lowercase();
        if normalized.is_empty() || out.contains(&normalized) {
            continue;
        }
        out.push(normalized);
    }
    out
}

/// Characters permitted in a workspace directory name (SPEC.md section 9.5, invariant 3).
fn is_allowed_workspace_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_'
}

/// Longest sanitized prefix kept before the collision-resistance hash is appended.
///
/// Bounded so deep workspace roots stay inside the host's path length limit; truncation counts as
/// "sanitization changed the identifier", so a hash suffix is always appended when it happens.
const MAX_SANITIZED_LEN: usize = 96;

/// Derive the workspace directory name for an issue identifier (SPEC.md sections 4.2 / 9.5).
///
/// Any character outside `[A-Za-z0-9._-]` becomes `_`. When sanitization (or length truncation)
/// changes the identifier, a stable 80-bit base32 digest of the *original* identifier is appended,
/// so two distinct identifiers that sanitize to the same text still get distinct keys.
pub fn workspace_key(identifier: &str) -> String {
    let sanitized: String = identifier
        .chars()
        .map(|c| if is_allowed_workspace_char(c) { c } else { '_' })
        .collect();

    let truncated: String = sanitized.chars().take(MAX_SANITIZED_LEN).collect();
    let changed = truncated != identifier;

    if !changed {
        return truncated;
    }

    let digest = Sha256::digest(identifier.as_bytes());
    // 10 bytes = 80 bits of entropy, comfortably above the 64-bit floor the spec requires.
    let suffix =
        base32::encode(base32::Alphabet::Rfc4648 { padding: false }, &digest[..10]).to_lowercase();

    if truncated.is_empty() {
        format!("issue-{suffix}")
    } else {
        format!("{truncated}-{suffix}")
    }
}

/// Compose the session identifier reported to operators (SPEC.md section 4.2).
pub fn session_id(thread_id: &str, turn_id: &str) -> String {
    format!("{thread_id}-{turn_id}")
}

/// Phases a single run attempt moves through (SPEC.md section 7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunPhase {
    /// Creating or reusing the per-issue workspace.
    PreparingWorkspace,
    /// Rendering the prompt from `WORKFLOW.md`.
    BuildingPrompt,
    /// Spawning the coding-agent subprocess.
    LaunchingAgentProcess,
    /// Performing the app-server handshake and starting a thread.
    InitializingSession,
    /// Consuming a live turn stream.
    StreamingTurn,
    /// Stopping the session and running `after_run`.
    Finishing,
    /// The attempt ended cleanly.
    Succeeded,
    /// The attempt ended with a fault.
    Failed,
    /// The attempt exceeded a configured timeout.
    TimedOut,
    /// The orchestrator observed no agent activity within `codex.stall_timeout_ms`.
    Stalled,
    /// Reconciliation stopped the run because the issue is no longer eligible.
    CanceledByReconciliation,
}

impl RunPhase {
    /// Stable snake_case name used in logs and the JSON API.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PreparingWorkspace => "preparing_workspace",
            Self::BuildingPrompt => "building_prompt",
            Self::LaunchingAgentProcess => "launching_agent_process",
            Self::InitializingSession => "initializing_session",
            Self::StreamingTurn => "streaming_turn",
            Self::Finishing => "finishing",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Stalled => "stalled",
            Self::CanceledByReconciliation => "canceled_by_reconciliation",
        }
    }
}

/// One execution attempt for one issue (SPEC.md section 4.1.5).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunAttempt {
    /// Opaque dispatch identity.
    pub issue_id: String,
    /// Human-readable ticket key.
    pub issue_identifier: String,
    /// `None` for a first run, `Some(n >= 1)` for retries and continuations.
    pub attempt: Option<u32>,
    /// Absolute workspace path used for this attempt.
    pub workspace_path: String,
    /// When the attempt started.
    pub started_at: DateTime<Utc>,
    /// Current phase.
    pub status: RunPhase,
    /// Failure detail, when the attempt did not succeed.
    #[serde(default)]
    pub error: Option<String>,
}

/// Token counters carried on live sessions and aggregate totals (SPEC.md section 13.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    /// Cumulative input tokens.
    pub input_tokens: u64,
    /// Cumulative output tokens.
    pub output_tokens: u64,
    /// Cumulative total tokens.
    pub total_tokens: u64,
}

impl TokenCounts {
    /// Add a per-event delta into the running totals.
    pub fn add(&mut self, other: &TokenCounts) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.total_tokens += other.total_tokens;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issue(identifier: &str, priority: Option<i64>, created: Option<&str>) -> Issue {
        Issue {
            id: format!("id-{identifier}"),
            native_ref: None,
            identifier: identifier.to_string(),
            title: "t".into(),
            description: None,
            priority,
            state: "Todo".into(),
            branch_name: None,
            url: None,
            assignee_id: None,
            labels: vec![],
            blocked_by: vec![],
            dispatchable: true,
            created_at: created
                .map(|c| DateTime::parse_from_rfc3339(c).unwrap().with_timezone(&Utc)),
            updated_at: None,
        }
    }

    #[test]
    fn workspace_key_is_stable_for_clean_identifiers() {
        assert_eq!(workspace_key("ABC-123"), "ABC-123");
        assert_eq!(workspace_key("a.b_c-1"), "a.b_c-1");
    }

    #[test]
    fn workspace_key_disambiguates_identifiers_that_sanitize_alike() {
        // Both sanitize to "ABC_123" but must not collide.
        let a = workspace_key("ABC/123");
        let b = workspace_key("ABC 123");
        assert!(a.starts_with("ABC_123-"), "unexpected key {a}");
        assert!(b.starts_with("ABC_123-"), "unexpected key {b}");
        assert_ne!(a, b);
        // Stable across calls.
        assert_eq!(a, workspace_key("ABC/123"));
        // Only allowed characters survive.
        assert!(a.chars().all(is_allowed_workspace_char));
    }

    #[test]
    fn dispatch_sort_prefers_priority_then_age_then_identifier() {
        let mut issues = vec![
            issue("D-4", None, Some("2020-01-01T00:00:00Z")),
            issue("C-3", Some(9), Some("2019-01-01T00:00:00Z")),
            issue("B-2", Some(2), Some("2021-01-01T00:00:00Z")),
            issue("A-1", Some(2), Some("2020-01-01T00:00:00Z")),
            issue("E-5", Some(1), None),
        ];
        sort_for_dispatch(&mut issues);
        let order: Vec<&str> = issues.iter().map(|i| i.identifier.as_str()).collect();
        assert_eq!(order, vec!["E-5", "A-1", "B-2", "C-3", "D-4"]);
    }

    #[test]
    fn required_labels_match_case_insensitively_and_reject_blanks() {
        let mut i = issue("A-1", None, None);
        i.labels = normalize_labels(vec!["  Ready ", "AUTO", "ready", ""]);
        assert_eq!(i.labels, vec!["ready", "auto"]);
        assert!(i.has_required_labels(&["Ready".into(), " AUTO ".into()]));
        assert!(!i.has_required_labels(&["missing".into()]));
        assert!(!i.has_required_labels(&["   ".into()]));
    }
}
