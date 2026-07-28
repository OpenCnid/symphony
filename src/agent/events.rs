//! Runtime events emitted upstream to the orchestrator (SPEC.md sections 10.4 and 13.5).

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value as Json;

use crate::util::{json_path, json_u64, single_line, truncate_for_log};

/// Maximum characters of humanized summary retained per event.
const MAX_SUMMARY_CHARS: usize = 300;

/// Classes of agent runtime event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentEventKind {
    /// A thread was created and the first turn identity is known.
    SessionStarted,
    /// The app-server handshake or thread creation failed.
    StartupFailed,
    /// A turn was accepted by the app-server.
    TurnStarted,
    /// The app-server reported `turn/completed`.
    TurnCompleted,
    /// The app-server reported `turn/failed`.
    TurnFailed,
    /// The app-server reported `turn/cancelled`.
    TurnCancelled,
    /// A turn ended because of a client-side protocol or transport error.
    TurnEndedWithError,
    /// The agent asked for operator input.
    TurnInputRequired,
    /// An approval request was auto-approved by policy.
    ApprovalAutoApproved,
    /// An approval request arrived while auto-approval is disabled.
    ApprovalRequired,
    /// A provider-native tool call succeeded.
    ToolCallCompleted,
    /// A provider-native tool call failed.
    ToolCallFailed,
    /// The agent called a tool this runtime does not implement.
    UnsupportedToolCall,
    /// Any other app-server notification.
    Notification,
    /// A protocol message that is valid JSON but not otherwise classified.
    OtherMessage,
    /// A line that could not be parsed as JSON.
    Malformed,
}

impl AgentEventKind {
    /// Stable snake_case name used in logs and the JSON API.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SessionStarted => "session_started",
            Self::StartupFailed => "startup_failed",
            Self::TurnStarted => "turn_started",
            Self::TurnCompleted => "turn_completed",
            Self::TurnFailed => "turn_failed",
            Self::TurnCancelled => "turn_cancelled",
            Self::TurnEndedWithError => "turn_ended_with_error",
            Self::TurnInputRequired => "turn_input_required",
            Self::ApprovalAutoApproved => "approval_auto_approved",
            Self::ApprovalRequired => "approval_required",
            Self::ToolCallCompleted => "tool_call_completed",
            Self::ToolCallFailed => "tool_call_failed",
            Self::UnsupportedToolCall => "unsupported_tool_call",
            Self::Notification => "notification",
            Self::OtherMessage => "other_message",
            Self::Malformed => "malformed",
        }
    }
}

/// Absolute token totals reported by the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct TokenUsage {
    /// Absolute cumulative input tokens, when reported.
    pub input_tokens: Option<u64>,
    /// Absolute cumulative output tokens, when reported.
    pub output_tokens: Option<u64>,
    /// Absolute cumulative total tokens, when reported.
    pub total_tokens: Option<u64>,
}

impl TokenUsage {
    /// True when nothing usable was extracted.
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none() && self.output_tokens.is_none() && self.total_tokens.is_none()
    }
}

/// One structured event forwarded from the app-server client to the orchestrator.
#[derive(Debug, Clone, Serialize)]
pub struct AgentEvent {
    /// Event class.
    pub event: AgentEventKind,
    /// When the client observed the event.
    pub timestamp: DateTime<Utc>,
    /// OS process ID of the app-server subprocess, when known.
    pub codex_app_server_pid: Option<String>,
    /// `<thread_id>-<turn_id>` when a turn identity is established.
    pub session_id: Option<String>,
    /// Humanized one-line summary. Observability only -- never branch on this.
    pub message: String,
    /// Absolute token totals carried by this event, when present.
    pub usage: Option<TokenUsage>,
    /// Latest rate-limit payload carried by this event, when present.
    pub rate_limits: Option<Json>,
    /// Cumulative session spend in USD, when the backend reports it (Claude Code does).
    pub cost_usd: Option<f64>,
}

impl AgentEvent {
    /// Build an event, extracting usage, rate limits and a humanized summary from `payload`.
    pub fn from_payload(
        event: AgentEventKind,
        pid: Option<String>,
        session_id: Option<String>,
        payload: Option<&Json>,
    ) -> Self {
        Self {
            event,
            timestamp: Utc::now(),
            codex_app_server_pid: pid,
            session_id,
            message: payload.map(humanize).unwrap_or_default(),
            usage: payload.and_then(extract_token_usage),
            rate_limits: payload.and_then(extract_rate_limits),
            cost_usd: None,
        }
    }

    /// Build an event with an explicit message and no protocol payload.
    pub fn message(
        event: AgentEventKind,
        pid: Option<String>,
        session_id: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            event,
            timestamp: Utc::now(),
            codex_app_server_pid: pid,
            session_id,
            message: truncate_for_log(&single_line(&message.into()), MAX_SUMMARY_CHARS),
            usage: None,
            rate_limits: None,
            cost_usd: None,
        }
    }
}

/// Absolute-total paths, in priority order (SPEC.md section 13.5).
///
/// Delta-style payloads such as `last_token_usage` are deliberately absent: counting them as
/// totals would double-count every update.
const ABSOLUTE_USAGE_PATHS: &[&[&str]] = &[
    &["params", "msg", "payload", "info", "total_token_usage"],
    &["params", "msg", "info", "total_token_usage"],
    &["params", "tokenUsage", "total"],
    &["params", "total_token_usage"],
    &["tokenUsage", "total"],
    &["total_token_usage"],
];

/// Extract absolute token totals from an app-server payload.
pub fn extract_token_usage(payload: &Json) -> Option<TokenUsage> {
    for path in ABSOLUTE_USAGE_PATHS {
        if let Some(found) = json_path(payload, path).and_then(usage_from_map) {
            return Some(found);
        }
    }

    // `turn/completed` reports the turn's absolute usage under a plain `usage` key. Generic
    // `usage` maps on other events are not treated as cumulative.
    let method = payload.get("method").and_then(|m| m.as_str());
    if method == Some("turn/completed") {
        for path in [&["usage"][..], &["params", "usage"][..]] {
            if let Some(found) = json_path(payload, path).and_then(usage_from_map) {
                return Some(found);
            }
        }
    }

    None
}

/// Read input/output/total counts leniently from one usage map.
fn usage_from_map(value: &Json) -> Option<TokenUsage> {
    let map = value.as_object()?;
    let pick = |names: &[&str]| -> Option<u64> { names.iter().find_map(|n| json_u64(map.get(*n))) };

    let usage = TokenUsage {
        input_tokens: pick(&["input_tokens", "inputTokens", "input", "prompt_tokens"]),
        output_tokens: pick(&[
            "output_tokens",
            "outputTokens",
            "output",
            "completion_tokens",
        ]),
        total_tokens: pick(&["total_tokens", "totalTokens", "total"]),
    };

    if usage.is_empty() {
        None
    } else {
        Some(usage)
    }
}

/// Extract the latest rate-limit payload from an app-server message.
pub fn extract_rate_limits(payload: &Json) -> Option<Json> {
    for path in [
        &["rate_limits"][..],
        &["rateLimits"][..],
        &["params", "rate_limits"][..],
        &["params", "rateLimits"][..],
        &["params", "msg", "rate_limits"][..],
        &["params", "msg", "rateLimits"][..],
    ] {
        if let Some(value) = json_path(payload, path) {
            if value.is_object() || value.is_array() {
                return Some(value.clone());
            }
        }
    }
    None
}

/// Build a short human-readable summary of an app-server message.
///
/// Purely observability output: SPEC.md section 13.6 requires that orchestrator logic never depend
/// on these strings.
pub fn humanize(payload: &Json) -> String {
    let method = payload
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or_default();

    // Assistant/agent text is the most useful thing to surface when it is present.
    let text = ["text", "message", "delta", "content", "summary", "reason"]
        .iter()
        .find_map(|key| {
            for base in [
                &["params"][..],
                &["params", "item"][..],
                &["params", "msg"][..],
                &[][..],
            ] {
                let mut path = base.to_vec();
                path.push(key);
                if let Some(Json::String(s)) = json_path(payload, &path) {
                    if !s.trim().is_empty() {
                        return Some(s.clone());
                    }
                }
            }
            None
        });

    let summary = match (method.is_empty(), text) {
        (false, Some(text)) => format!("{method}: {text}"),
        (false, None) => method.to_string(),
        (true, Some(text)) => text,
        (true, None) => payload.to_string(),
    };

    truncate_for_log(&single_line(&summary), MAX_SUMMARY_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_absolute_totals_from_token_usage_updates() {
        let payload = json!({
            "method": "thread/tokenUsage/updated",
            "params": {"tokenUsage": {"total": {"input_tokens": 10, "output_tokens": 4, "total_tokens": 14}}}
        });
        let usage = extract_token_usage(&payload).unwrap();
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(4));
        assert_eq!(usage.total_tokens, Some(14));
    }

    #[test]
    fn ignores_delta_style_last_token_usage() {
        let payload = json!({
            "method": "thread/tokenUsage/updated",
            "params": {"tokenUsage": {"last_token_usage": {"input_tokens": 5, "total_tokens": 5}}}
        });
        assert!(extract_token_usage(&payload).is_none());
    }

    #[test]
    fn reads_nested_info_totals() {
        let payload = json!({
            "params": {"msg": {"payload": {"info": {"total_token_usage": {"inputTokens": 3, "totalTokens": 9}}}}}
        });
        let usage = extract_token_usage(&payload).unwrap();
        assert_eq!(usage.input_tokens, Some(3));
        assert_eq!(usage.total_tokens, Some(9));
    }

    #[test]
    fn generic_usage_map_only_counts_on_turn_completed() {
        let generic = json!({"method": "item/updated", "usage": {"total_tokens": 99}});
        assert!(extract_token_usage(&generic).is_none());

        let completed = json!({"method": "turn/completed", "usage": {"total_tokens": 99}});
        assert_eq!(
            extract_token_usage(&completed).unwrap().total_tokens,
            Some(99)
        );
    }

    #[test]
    fn extracts_rate_limits_from_several_shapes() {
        let a = json!({"params": {"rate_limits": {"primary": {"used_percent": 12}}}});
        assert!(extract_rate_limits(&a).is_some());
        let b = json!({"rateLimits": [{"window": "5h"}]});
        assert!(extract_rate_limits(&b).is_some());
        assert!(extract_rate_limits(&json!({"params": {}})).is_none());
    }

    #[test]
    fn humanize_prefers_method_and_text() {
        let payload =
            json!({"method": "item/agentMessage", "params": {"text": "Working on  tests"}});
        assert_eq!(humanize(&payload), "item/agentMessage: Working on tests");
        assert_eq!(
            humanize(&json!({"method": "turn/completed"})),
            "turn/completed"
        );
    }
}
