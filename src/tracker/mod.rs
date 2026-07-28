//! Issue tracker integration contract (SPEC.md section 11).
//!
//! The boundary is deliberately small: a portable read kernel for scheduling
//! ([`TrackerAdapter::fetch_issues_by_states`] and [`TrackerAdapter::fetch_issues_by_ids`]) plus
//! OPTIONAL provider-native agent tools. The orchestrator never inspects provider payloads and
//! never assumes [`Issue::id`] is the provider's underlying ticket ID.
//!
//! Adapter profiles live in `docs/adapters/`.

pub mod file;
pub mod linear;

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value as Json;

use crate::config::TrackerConfig;
use crate::error::TrackerError;
use crate::model::{normalize_labels, BlockerRef, Issue};

/// Declaration of a provider-native tool advertised to the coding-agent session.
#[derive(Debug, Clone, Serialize)]
pub struct ToolSpec {
    /// Tool name as the agent will call it.
    pub name: String,
    /// Human-readable description shown to the agent.
    pub description: String,
    /// JSON Schema for the tool's arguments.
    #[serde(rename = "inputSchema")]
    pub input_schema: Json,
}

/// Internal execution context handed to a provider-native tool.
///
/// Carries the current normalized issue -- including the opaque `native_ref` -- and never a
/// credential (SPEC.md section 10.5).
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// The issue the current worker run is executing.
    pub issue: Issue,
}

/// Structured result of a provider-native tool call.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    /// Whether the call succeeded.
    pub success: bool,
    /// JSON-safe human/agent-readable output.
    pub output: String,
    /// OPTIONAL structured payload alongside `output`.
    pub data: Option<Json>,
}

impl ToolResult {
    /// Successful result with a plain-text summary.
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            success: true,
            output: output.into(),
            data: None,
        }
    }

    /// Successful result carrying a structured payload.
    pub fn ok_with(output: impl Into<String>, data: Json) -> Self {
        Self {
            success: true,
            output: output.into(),
            data: Some(data),
        }
    }

    /// Failed result. The session continues; the agent sees the failure and can adapt.
    pub fn err(output: impl Into<String>) -> Self {
        Self {
            success: false,
            output: output.into(),
            data: None,
        }
    }

    /// Standard failure for a tool name this adapter does not implement.
    pub fn unsupported(name: &str) -> Self {
        Self::err(format!("unsupported tool: {name}"))
    }
}

/// Operator write operations an adapter supports.
///
/// The console renders controls from this rather than assuming: a tracker that cannot delete
/// tickets should not show a delete button that always fails.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TrackerCapabilities {
    /// The adapter can move an issue to a named state.
    pub set_state: bool,
    /// The adapter can remove an issue from the queue entirely.
    pub remove_issue: bool,
}

/// Read kernel every tracker adapter must implement (SPEC.md section 11.1).
#[async_trait]
pub trait TrackerAdapter: Send + Sync {
    /// The `tracker.kind` value this adapter answers to.
    fn kind(&self) -> &'static str;

    /// Return normalized issues in the configured scope whose state is in `state_names`.
    ///
    /// An empty `state_names` list MUST return an empty result without a provider request. Records
    /// that cannot be normalized are omitted and logged, because they were never safe to dispatch.
    async fn fetch_issues_by_states(
        &self,
        state_names: &[String],
    ) -> Result<Vec<Issue>, TrackerError>;

    /// Return current normalized snapshots for the supplied opaque dispatch IDs.
    ///
    /// An empty `issue_ids` list MUST return an empty result without a provider request. IDs no
    /// longer visible in scope are omitted, but a malformed *requested* record MUST fail the call
    /// rather than being silently dropped, because omission is meaningful to reconciliation.
    async fn fetch_issues_by_ids(&self, issue_ids: &[String]) -> Result<Vec<Issue>, TrackerError>;

    /// Tool specs advertised to the coding-agent session (OPTIONAL extension).
    fn agent_tool_specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    /// Environment variable names the launcher removes from the coding-agent child process.
    fn secret_environment_names(&self) -> Vec<String> {
        Vec::new()
    }

    /// Execute an advertised provider-native tool host-side with the adapter's own credential.
    async fn execute_agent_tool(
        &self,
        name: &str,
        _arguments: &Json,
        _context: &ToolContext,
    ) -> ToolResult {
        ToolResult::unsupported(name)
    }

    /// Write operations this adapter supports on behalf of an operator (OPTIONAL extension).
    fn capabilities(&self) -> TrackerCapabilities {
        TrackerCapabilities::default()
    }

    /// Move `issue` into `state_name` (OPTIONAL extension).
    ///
    /// This is the operator-facing twin of the adapter's state tool. It exists as its own method
    /// because moving an issue is how the console starts and stops work: state drives dispatch, so
    /// a write here is a control action, not a report.
    async fn set_issue_state(&self, _issue: &Issue, _state_name: &str) -> Result<(), TrackerError> {
        Err(TrackerError::UnsupportedOperation {
            message: format!("`{}` cannot set issue state", self.kind()),
        })
    }

    /// Remove `issue` from the tracker entirely (OPTIONAL extension).
    async fn remove_issue(&self, _issue: &Issue) -> Result<(), TrackerError> {
        Err(TrackerError::UnsupportedOperation {
            message: format!("`{}` cannot remove issues", self.kind()),
        })
    }
}

/// `tracker.kind` values this build supports.
pub fn supported_kinds() -> &'static [&'static str] {
    &[file::KIND, linear::KIND]
}

/// Adapter-documented default active/terminal state lists (SPEC.md section 5.3.1).
pub fn default_states_for_kind(kind: &str) -> Option<(Vec<String>, Vec<String>)> {
    match kind {
        file::KIND => Some(file::default_states()),
        linear::KIND => Some(linear::default_states()),
        _ => None,
    }
}

/// Construct the adapter selected by `tracker.kind` from the current effective configuration.
pub fn build(config: &TrackerConfig) -> Result<Arc<dyn TrackerAdapter>, TrackerError> {
    let kind = config
        .kind
        .as_deref()
        .ok_or_else(|| TrackerError::InvalidTrackerConfig {
            message: "`tracker.kind` is required for dispatch".into(),
        })?;

    match kind {
        file::KIND => Ok(Arc::new(file::FileAdapter::from_provider(
            &config.provider,
            config.base_dir.as_deref(),
        )?)),
        linear::KIND => Ok(Arc::new(linear::LinearAdapter::from_provider(
            &config.provider,
        )?)),
        other => Err(TrackerError::UnsupportedTrackerKind {
            message: format!(
                "`tracker.kind` = `{other}` is not supported; available kinds: {}",
                supported_kinds().join(", ")
            ),
        }),
    }
}

/// Fields an adapter must produce before normalization can succeed (SPEC.md section 11.3).
#[derive(Debug, Clone, Default)]
pub struct RawIssue {
    /// Opaque dispatch identity.
    pub id: Option<String>,
    /// Human-readable ticket key.
    pub identifier: Option<String>,
    /// Issue title.
    pub title: Option<String>,
    /// Provider-native state name.
    pub state: Option<String>,
    /// Provider-specific eligibility. MUST be explicit.
    pub dispatchable: Option<bool>,
    /// Opaque non-secret provider identifiers.
    pub native_ref: Option<Json>,
    /// Issue body.
    pub description: Option<String>,
    /// Dispatch priority; lower is higher.
    pub priority: Option<i64>,
    /// Tracker-provided branch metadata.
    pub branch_name: Option<String>,
    /// Provider UI link.
    pub url: Option<String>,
    /// Opaque assignee identity.
    pub assignee_id: Option<String>,
    /// Raw label names.
    pub labels: Vec<String>,
    /// Best-effort blocker metadata.
    pub blocked_by: Vec<BlockerRef>,
    /// Raw RFC 3339 creation timestamp.
    pub created_at: Option<String>,
    /// Raw RFC 3339 update timestamp.
    pub updated_at: Option<String>,
}

/// Apply the shared normalization rules from SPEC.md section 11.3.
///
/// Returns `Err(reason)` only when a REQUIRED field is unusable. Unusable optional metadata
/// degrades to `null` / empty rather than making the whole record malformed.
pub fn normalize(raw: RawIssue) -> Result<Issue, String> {
    let id = non_empty(raw.id).ok_or("missing or empty `id`")?;
    let identifier = non_empty(raw.identifier).ok_or("missing or empty `identifier`")?;
    let title = non_empty(raw.title).ok_or("missing or empty `title`")?;
    let state = non_empty(raw.state).ok_or("missing or empty `state`")?;
    let dispatchable = raw
        .dispatchable
        .ok_or("missing explicit `dispatchable` value")?;

    // Only JSON objects may be preserved; anything else normalizes to null so provider-specific
    // scalars never masquerade as structured tool context.
    let native_ref = match raw.native_ref {
        Some(Json::Object(map)) if !map.is_empty() => Some(Json::Object(map)),
        _ => None,
    };

    let blocked_by: Vec<BlockerRef> = raw
        .blocked_by
        .into_iter()
        .filter(|b| !b.is_empty())
        .collect();

    Ok(Issue {
        id,
        native_ref,
        identifier,
        title,
        description: raw.description.filter(|d| !d.is_empty()),
        priority: raw.priority,
        state,
        branch_name: non_empty(raw.branch_name),
        url: non_empty(raw.url),
        assignee_id: non_empty(raw.assignee_id),
        labels: normalize_labels(raw.labels),
        blocked_by,
        dispatchable,
        created_at: raw.created_at.as_deref().and_then(parse_timestamp),
        updated_at: raw.updated_at.as_deref().and_then(parse_timestamp),
    })
}

/// Trim a value and discard it when nothing is left.
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Parse an RFC 3339 instant, degrading unusable values to `None`.
fn parse_timestamp(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.with_timezone(&chrono::Utc))
}

/// Read a REQUIRED string from an adapter's `tracker.provider` object.
pub(crate) fn provider_string_required(
    provider: &serde_json::Map<String, Json>,
    kind: &str,
    key: &str,
) -> Result<String, TrackerError> {
    match provider.get(key) {
        Some(Json::String(s)) if !s.trim().is_empty() => Ok(s.trim().to_string()),
        Some(Json::String(_)) | None | Some(Json::Null) => {
            Err(TrackerError::InvalidTrackerConfig {
                message: format!("`tracker.provider.{key}` is required by the `{kind}` adapter"),
            })
        }
        Some(other) => Err(TrackerError::InvalidTrackerConfig {
            message: format!(
                "`tracker.provider.{key}` must be a string for the `{kind}` adapter, got {other}"
            ),
        }),
    }
}

/// Read an OPTIONAL string from an adapter's `tracker.provider` object.
pub(crate) fn provider_string_opt(
    provider: &serde_json::Map<String, Json>,
    kind: &str,
    key: &str,
) -> Result<Option<String>, TrackerError> {
    match provider.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Json::String(s)) => Ok(Some(s.trim().to_string())),
        Some(other) => Err(TrackerError::InvalidTrackerConfig {
            message: format!(
                "`tracker.provider.{key}` must be a string for the `{kind}` adapter, got {other}"
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw() -> RawIssue {
        RawIssue {
            id: Some("abc".into()),
            identifier: Some("MT-1".into()),
            title: Some("Title".into()),
            state: Some(" In Progress ".into()),
            dispatchable: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn normalizes_labels_and_preserves_state_spelling() {
        let mut r = raw();
        r.labels = vec!["Ready".into(), " ready ".into(), "".into(), "AUTO".into()];
        let issue = normalize(r).unwrap();
        assert_eq!(issue.labels, vec!["ready", "auto"]);
        assert_eq!(issue.state, "In Progress");
        assert_eq!(issue.normalized_state(), "in progress");
    }

    #[test]
    fn required_fields_are_enforced() {
        for mutate in [
            (|r: &mut RawIssue| r.id = None) as fn(&mut RawIssue),
            |r: &mut RawIssue| r.identifier = Some("   ".into()),
            |r: &mut RawIssue| r.title = None,
            |r: &mut RawIssue| r.state = None,
            |r: &mut RawIssue| r.dispatchable = None,
        ] {
            let mut r = raw();
            mutate(&mut r);
            assert!(normalize(r).is_err());
        }
    }

    #[test]
    fn unusable_optional_metadata_degrades_without_failing() {
        let mut r = raw();
        r.native_ref = Some(serde_json::json!("not-an-object"));
        r.created_at = Some("not-a-timestamp".into());
        r.url = Some("  ".into());
        r.blocked_by = vec![
            BlockerRef::default(),
            BlockerRef {
                id: Some("x".into()),
                ..Default::default()
            },
        ];
        let issue = normalize(r).unwrap();
        assert!(issue.native_ref.is_none());
        assert!(issue.created_at.is_none());
        assert!(issue.url.is_none());
        assert_eq!(issue.blocked_by.len(), 1);
    }

    #[test]
    fn object_native_ref_is_preserved_verbatim() {
        let mut r = raw();
        r.native_ref = Some(serde_json::json!({"ticket_id": "T-9", "board": "b1"}));
        let issue = normalize(r).unwrap();
        assert_eq!(
            issue.native_ref.unwrap()["ticket_id"],
            serde_json::json!("T-9")
        );
    }

    #[test]
    fn unsupported_kind_is_reported() {
        let cfg = TrackerConfig {
            kind: Some("jira".into()),
            provider: Default::default(),
            required_labels: vec![],
            active_states: vec![],
            terminal_states: vec![],
            base_dir: None,
        };
        let err = match build(&cfg) {
            Err(e) => e,
            Ok(_) => panic!("`jira` must not resolve to an adapter in this build"),
        };
        assert_eq!(err.category(), "unsupported_tracker_kind");
    }
}
